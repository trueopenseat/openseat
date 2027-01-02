//! Experiment E12 as a permanent test: malformed and hostile requests
//! against the helper's validation and file operations. Every one must be
//! refused and logged, and no file outside the Hub's directories may
//! change.
//!
//! systemd is a recording fake here: this machine has none. So these
//! tests show what the helper refuses before systemd is asked, and what it
//! would ask systemd for. They do not show that a started unit is
//! confined; that is experiments E1 to E6.
//!
//! The tests run as root, like the helper: they change owners of files.

use openseat_helper::deadline::{Armed, Budget, TimerHost, TimerPlan};
use openseat_helper::files::Owner;
use openseat_helper::host::Accounts;
use openseat_helper::log::{Event, Log, Record};
use openseat_helper::request::{Caller, Helper, MoveStep, Policy};
use openseat_helper::server::{ServerLimits, check_caller, serve_as, serve_connection};
use openseat_helper::systemd::fake::{Call, FakeSystemd, Started};
use openseat_helper::systemd::{Result as SystemdResult, Systemd, UnitRecord, UnitTimes};
use openseat_helper::unit::{Handles, Host, Unit, Value};
use openseat_helper::volumes::{
    NewProject, PodmanEntry, QuotaTools, STEP_COMMAND, Step, StepQuota, StepVolume, run_step,
};
use openseat_types::config::HubConfig;
use openseat_types::helper_protocol::{
    BuildPhase, DISK_LIMIT_STATUS, ElixirStart, HelperErrorCode, MAX_FRAME, Operation, Outcome,
    PROTOCOL_VERSION, Procedure, Reply, Request, Response, RustCache, RustPhase, RustStart,
    UnitInfo, UnitState, encode_frame, read_frame,
};
use openseat_types::id::{BuildId, BundleId, InstanceId, SpaceId, VolumeId};
use openseat_types::paths::Prefix;
use openseat_types::settings::Network;
use openseat_types::spec::{Limits, VolumeMount};
use openseat_types::units::ByteSize;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The names of the default prefix, as most of these tests use them.
fn instance_unit(id: &InstanceId) -> String {
    Prefix::default().instance_unit(id)
}

fn build_unit(id: BuildId) -> String {
    Prefix::default().build_unit(id)
}

const HUB: Owner = Owner {
    uid: 60001,
    gid: 60001,
};
const FIRST_ID: u32 = 61184;
const LAST_ID: u32 = 61187;
const INTERPRETER: &str = "/usr/bin/python3.12";
const SECRET: &str = "s3cret-value-that-must-not-leak";

fn chown(path: &Path, owner: Owner) {
    std::os::unix::fs::lchown(path, Some(owner.uid), Some(owner.gid)).unwrap();
}

fn chmod(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// What a probe unit does when the fake "starts" it.
enum Played {
    /// It prints this and has ended.
    Ended(String),
    /// It prints this and stays, as a unit that holds its sockets open.
    Stays(String),
    /// systemd could not start it.
    NotStarted,
}

/// What the probe units of a test do, by role and by how often the unit
/// of that role was started before. Without one, the fake runs nothing.
type Script = Arc<Mutex<Option<Box<dyn FnMut(&str, u32, u32) -> Played + Send>>>>;

/// What runs before the next step of a volume; an error fails the step.
type BeforeStep = Box<dyn FnOnce(&Step) -> Result<(), String> + Send>;

/// The part of a step that works on a volume.
fn on_volume(step: &Step) -> &StepVolume {
    match step {
        Step::Volume(step) => step,
        step => panic!("{step:?}"),
    }
}

/// How the fake plays `openseat-helper volume-step`, which systemd would
/// run in a unit of its own: in the test's process, with these tools.
struct Steps {
    tools: QuotaTools,
    before: Mutex<Option<BeforeStep>>,
    /// What runs after the next step that did its work.
    after: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// The next question for a unit's state fails.
    status_fails: std::sync::atomic::AtomicBool,
    /// What runs while the next unit that is no step is being started.
    unit_starts: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Steps start and never end.
    hang: std::sync::atomic::AtomicBool,
}

impl Steps {
    fn play(&self, json: &str) -> Result<(), (u8, String)> {
        if let Some(before) = self.before.lock().unwrap().take() {
            before(&serde_json::from_str(json).unwrap()).map_err(|why| (1, why))?;
        }
        let ended = run_step(json, &self.tools);
        // What stopped the programs went with the unit.
        let _ = std::fs::remove_file(self.tools.chattr.with_file_name("killed"));
        ended?;
        if let Some(after) = self.after.lock().unwrap().take() {
            after();
        }
        Ok(())
    }
}

/// The fake, shared between the helper and the test.
struct Shared(Arc<FakeSystemd>, Script, Starts, Arc<Steps>);

/// How often the probe unit of each role was asked to start.
type Starts = Arc<Mutex<std::collections::BTreeMap<String, u32>>>;

/// The role of a probe unit, from `openseat-p-<run>-<role>.service`.
fn probe_role_of(unit: &str) -> Option<&str> {
    unit.strip_prefix("openseat-p-")?
        .strip_suffix(".service")?
        .split_once('-')
        .map(|(_, role)| role)
}

impl Systemd for Shared {
    fn start(&self, unit: &Unit, handles: Handles<'_>) -> SystemdResult<()> {
        if let Some(Value::Exec(program)) = unit.get("ExecStartEx")
            && let [_, command, json] = program[0].argv.as_slice()
            && command == STEP_COMMAND
        {
            self.0.start(unit, handles)?;
            if self.3.hang.load(std::sync::atomic::Ordering::SeqCst) {
                self.0.set_state(&unit.name, UnitState::Activating, None);
                return Ok(());
            }
            let (state, code) = match self.3.play(json) {
                Ok(()) => (UnitState::Exited, 0),
                Err((code, why)) => {
                    self.0
                        .set_journal(&unit.name, &[&format!("openseat-helper: {why}")]);
                    (UnitState::Failed, code)
                }
            };
            self.0.set_state(&unit.name, state, Some(code.into()));
            return Ok(());
        }
        let hook = self.3.unit_starts.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
        let mut script = self.1.lock().unwrap();
        let (Some(play), Some(role)) = (script.as_mut(), probe_role_of(&unit.name)) else {
            return self.0.start(unit, handles);
        };
        let before = {
            let mut starts = self.2.lock().unwrap();
            let count = starts.entry(role.to_owned()).or_default();
            *count += 1;
            *count - 1
        };
        let uid = match unit.get("User") {
            Some(Value::Str(user)) => user.parse().unwrap(),
            other => panic!("a probe unit has a numeric user: {other:?}"),
        };
        let (output, stays) = match play(role, before, uid) {
            Played::NotStarted => {
                return Err(openseat_helper::systemd::SystemdError::Failed(
                    "the test's systemd starts nothing".to_owned(),
                ));
            }
            Played::Ended(output) => (output, false),
            Played::Stays(output) => (output, true),
        };
        self.0.start(unit, handles)?;
        rustix::io::write(handles.log, output.as_bytes()).unwrap();
        if !stays {
            self.0.set_state(&unit.name, UnitState::Exited, Some(0));
        }
        Ok(())
    }
    fn signal(&self, unit: &str, signal: i32) -> SystemdResult<()> {
        self.0.signal(unit, signal)
    }
    fn stop(&self, unit: &str) -> SystemdResult<()> {
        self.0.stop(unit)
    }
    fn reset_failed(&self, unit: &str) -> SystemdResult<()> {
        self.0.reset_failed(unit)
    }
    fn status(&self, unit: &str) -> SystemdResult<Option<UnitRecord>> {
        if self
            .3
            .status_fails
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(openseat_helper::systemd::SystemdError::Failed(
                "the bus is gone".to_owned(),
            ));
        }
        self.0.status(unit)
    }
    fn list(&self) -> SystemdResult<Vec<UnitRecord>> {
        self.0.list()
    }
    fn every_unit(&self) -> SystemdResult<Vec<UnitRecord>> {
        self.0.every_unit()
    }
    fn control_group(&self, unit: &str) -> SystemdResult<Option<String>> {
        self.0.control_group(unit)
    }
    fn networks(&self) -> SystemdResult<Vec<(String, String)>> {
        self.0.networks()
    }
    fn journal(&self, unit: &str, since: std::time::SystemTime) -> Vec<String> {
        self.0.journal(unit, since)
    }
}

/// A file outside the Hub's directories that nothing may change.
struct Victim {
    file: PathBuf,
    dir: PathBuf,
}

impl Victim {
    fn new(base: &Path) -> Self {
        let dir = base.join("outside");
        std::fs::create_dir(&dir).unwrap();
        let file = dir.join("shadow");
        std::fs::write(&file, b"root:secret-hash\n").unwrap();
        chmod(&file, 0o640);
        Self { file, dir }
    }

    fn assert_untouched(&self) {
        let meta = std::fs::symlink_metadata(&self.file).expect("the victim file is gone");
        assert_eq!(std::fs::read(&self.file).unwrap(), b"root:secret-hash\n");
        assert_eq!(meta.mode() & 0o7777, 0o640, "the victim's mode changed");
        assert_eq!(
            (meta.uid(), meta.gid()),
            (0, 0),
            "the victim's owner changed"
        );
        let names: Vec<_> = std::fs::read_dir(&self.dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["shadow"], "something was made beside the victim");
        let dir = std::fs::metadata(&self.dir).unwrap();
        assert_eq!((dir.uid(), dir.mode() & 0o7777), (0, 0o755));
    }
}

/// The service manager's timers, as a record: what was asked to be armed
/// and stopped, and when the timers' own clock says it is.
#[derive(Default)]
struct Timers {
    armed: Mutex<Vec<TimerPlan>>,
    stopped: Mutex<Vec<(String, String)>>,
    now: Mutex<Duration>,
    next: std::sync::atomic::AtomicU64,
}

struct SharedTimers(Arc<Timers>);

impl TimerHost for SharedTimers {
    fn manager_start(&self, _budget: &Budget) -> Result<Duration, String> {
        Ok(Duration::ZERO)
    }
    fn armed(&self, plan: &TimerPlan, _budget: &Budget) -> Result<Armed, String> {
        Ok(Armed::At(plan.at))
    }
    fn discard(&self, _unit: &str) {}
    fn timer_now(&self) -> Duration {
        *self.0.now.lock().unwrap()
    }
    fn generation(&self, _service: &str) -> u64 {
        self.0
            .next
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1
    }
    fn start_timer(
        &self,
        plan: &TimerPlan,
        _budget: &openseat_helper::deadline::Budget,
    ) -> Result<(), String> {
        self.0.armed.lock().unwrap().push(TimerPlan {
            unit: plan.unit.clone(),
            at: plan.at,
            after_start: plan.after_start,
            service: plan.service.clone(),
            program: plan.program.clone(),
        });
        Ok(())
    }
    fn stop_earlier(
        &self,
        service: &str,
        keep: &str,
        _budget: &openseat_helper::deadline::Budget,
    ) -> Result<(), String> {
        self.0
            .stopped
            .lock()
            .unwrap()
            .push((service.to_owned(), keep.to_owned()));
        Ok(())
    }
}

struct World {
    _dir: tempfile::TempDir,
    timers: Arc<Timers>,
    data: PathBuf,
    run: PathBuf,
    victim: Victim,
    helper: Helper,
    systemd: Arc<FakeSystemd>,
    script: Script,
    probe_starts: Starts,
    steps: Arc<Steps>,
    records: Arc<Mutex<Vec<Record>>>,
    next: std::sync::atomic::AtomicU64,
}

const CONFIG: &str = r#"
[server]
hub_host = "hub.example.com"
data_dir = "DATA"

[content]
mode = "subdomain"
domain = "example-apps.com"

[isolation]
uid_range = [61184, 61187]

[limits]
cpu = 4
memory = "8GiB"
pids = 512

[builds]
cpu = 2
memory = "4GiB"
timeout = "10m"

[[interpreters.python]]
version = "3.12"
path = "/usr/bin/python3.12"
"#;

fn accounts() -> Accounts {
    Accounts::parse(
        "root:x:0:0::/root:/bin/sh\nopenseat:x:60001:60001::/:/usr/sbin/nologin\n",
        "root:x:0:\nopenseat:x:60001:\n",
    )
}

fn host() -> Host {
    Host {
        launcher: "/usr/lib/openseat/openseat-helper".into(),
        addresses: Vec::new(),
        build_env: Vec::new(),
        // Replaced by a directory of the test in `World::new`.
        netns_dir: "/nonexistent/netns".into(),
        // Any program that exists: the fake systemd runs nothing.
        pasta: "/proc/self/exe".into(),
        prefix: Prefix::default(),
    }
}

/// `getent passwd|group <id>...` over the files `passwd` and `group` next
/// to it: prints the entries of the ids it finds, exits 2 when it finds
/// none, as `getent` does. The ids it is asked about are added to `asked`.
const FAKE_GETENT: &str = r#"#!/bin/sh
db="$(dirname "$0")/$1"
shift
echo "$@" >> "$(dirname "$0")/asked"
status=2
for id in "$@"; do
    [ -f "$db" ] || continue
    if grep -E "^[^:]*:[^:]*:$id:" "$db"; then status=0; fi
done
exit $status
"#;

impl World {
    fn new() -> Self {
        Self::with(|_| {})
    }

    /// A world whose helper has a changed policy.
    fn with(change: impl FnOnce(&mut Policy)) -> Self {
        Self::built(None, change)
    }

    /// A world whose helper owns the prefix of `isolation.namespace`
    /// (C156): its fake systemd lists and sweeps that prefix's units.
    fn namespaced(namespace: &str) -> Self {
        Self::built(Some(namespace), |_| {})
    }

    fn built(namespace: Option<&str>, change: impl FnOnce(&mut Policy)) -> Self {
        assert!(
            rustix::process::getuid().is_root(),
            "the helper's hostile tests must run as root: they change the owner of files"
        );
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let run = dir.path().join("run");
        for sub in [
            "bundles",
            "envs",
            "builds",
            "spaces",
            "logs/instances",
            "logs/builds",
        ] {
            std::fs::create_dir_all(data.join(sub)).unwrap();
        }
        std::fs::create_dir_all(run.join("i")).unwrap();
        for path in [&data, &run] {
            for entry in walk(path) {
                chown(&entry, HUB);
            }
        }
        let mut text = CONFIG.replace("DATA", data.to_str().unwrap());
        if let Some(namespace) = namespace {
            text = text.replace(
                "uid_range = [61184, 61187]",
                &format!("uid_range = [61184, 61187]\nnamespace = \"{namespace}\""),
            );
        }
        let config = HubConfig::parse(&text).unwrap();
        let prefix = Prefix::new(namespace).unwrap();
        let mut policy = Policy::from_config(
            &config,
            &run,
            &accounts(),
            "openseat",
            Host {
                prefix: prefix.clone(),
                ..host()
            },
        )
        .unwrap();
        // Accounts of unit users go to the test's directory, not to `/run`.
        policy.userdb = dir.path().join("userdb");
        policy.host.netns_dir = dir.path().join("netns");
        // The host's processes as the test plants them; see `World::process`.
        policy.proc_dir = dir.path().join("proc");
        std::fs::create_dir(&policy.proc_dir).unwrap();
        // The helper sees other users' processes only when pid 1 and its
        // parent are shown (J2); both are root's.
        let parent = rustix::process::getppid().map_or(1, |p| p.as_raw_nonzero().get() as u32);
        for pid in [1, parent] {
            let process = policy.proc_dir.join(pid.to_string());
            std::fs::create_dir_all(&process).unwrap();
            std::fs::write(
                process.join("status"),
                "Name:\tinit\nUid:\t0\t0\t0\t0\nGid:\t0\t0\t0\t0\n",
            )
            .unwrap();
        }
        // systemd's dynamic users and the name service, as the test plants
        // them; see `World::dynamic_user` and `World::foreign_account`.
        policy.dynamic_uid_dir = dir.path().join("dynamic-uid");
        let nss = dir.path().join("nss");
        std::fs::create_dir(&nss).unwrap();
        policy.getent = nss.join("getent");
        std::fs::write(&policy.getent, FAKE_GETENT).unwrap();
        std::fs::set_permissions(&policy.getent, std::fs::Permissions::from_mode(0o755)).unwrap();
        change(&mut policy);
        let systemd = Arc::new(FakeSystemd::with_prefix(prefix));
        let (log, records) = Log::memory();
        let script = Script::default();
        let probe_starts = Starts::default();
        let timers = Arc::new(Timers::default());
        let steps = Arc::new(Steps {
            tools: policy.quota_tools.clone(),
            before: Mutex::default(),
            after: Mutex::default(),
            unit_starts: Mutex::default(),
            hang: false.into(),
            status_fails: false.into(),
        });
        let helper = Helper::new(
            policy,
            Box::new(Shared(
                Arc::clone(&systemd),
                Arc::clone(&script),
                Arc::clone(&probe_starts),
                Arc::clone(&steps),
            )),
            log,
        )
        .with_timers(Box::new(SharedTimers(Arc::clone(&timers))));
        Self {
            timers,
            script,
            probe_starts,
            steps,
            victim: Victim::new(dir.path()),
            _dir: dir,
            data,
            run,
            helper,
            systemd,
            records,
            next: std::sync::atomic::AtomicU64::new(1),
        }
    }

    fn call(&self, operation: Operation) -> Outcome {
        let id = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let request = Request {
            version: PROTOCOL_VERSION,
            id,
            operation,
        };
        let caller = Caller {
            uid: Some(HUB.uid),
            pid: Some(1),
        };
        let response = self.helper.handle(&request, caller);
        assert_eq!((response.version, response.id), (PROTOCOL_VERSION, id));
        response.outcome
    }

    /// As [`World::call`], the walk of a move asking `stop` before each
    /// entry, as it asks whether the Hub is still there.
    fn call_until(&self, operation: Operation, stop: &dyn Fn() -> bool) -> Outcome {
        let id = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let request = Request {
            version: PROTOCOL_VERSION,
            id,
            operation,
        };
        let caller = Caller {
            uid: Some(HUB.uid),
            pid: Some(1),
        };
        self.helper.handle_until(&request, caller, stop).outcome
    }

    fn done(&self, operation: Operation) -> Reply {
        match self.call(operation) {
            Outcome::Ok { reply } => reply,
            Outcome::Error { code, message } => panic!("refused ({code:?}): {message}"),
        }
    }

    /// Fails unless the operation is refused with `code`, the refusal is
    /// in the log, and the message holds `word`.
    fn refused(&self, operation: Operation, code: HelperErrorCode, word: &str) {
        let name = operation.name();
        let before = self.records.lock().unwrap().len();
        match self.call(operation) {
            Outcome::Ok { reply } => panic!("`{name}` was done: {reply:?}"),
            Outcome::Error { code: got, message } => {
                assert_eq!(got, code, "{message}");
                assert!(message.contains(word), "`{word}` is not in: {message}");
                let records = self.records.lock().unwrap();
                let logged = records[before..].iter().any(|r| {
                    r.event == Event::Refused && r.operation == Some(name) && r.message == message
                });
                assert!(logged, "the refusal of `{name}` is not in the log");
            }
        }
    }

    fn events(&self, event: Event) -> Vec<Record> {
        let records = self.records.lock().unwrap();
        records
            .iter()
            .filter(|r| r.event == event)
            .cloned()
            .collect()
    }

    fn started(&self) -> Vec<Started> {
        self.systemd.started()
    }

    fn uid_of(&self, path: &Path) -> u32 {
        std::fs::symlink_metadata(path).unwrap().uid()
    }

    fn prepare_space(&self, space: SpaceId) -> PathBuf {
        match self.done(Operation::PrepareSpace { space_id: space }) {
            Reply::Path { path } => path,
            other => panic!("{other:?}"),
        }
    }
}

fn walk(path: &Path) -> Vec<PathBuf> {
    let mut out = vec![path.to_path_buf()];
    if path.is_dir() && !path.is_symlink() {
        for entry in std::fs::read_dir(path).unwrap() {
            out.extend(walk(&entry.unwrap().path()));
        }
    }
    out
}

/// Everything a `start_instance` needs, laid out as the Hub would.
struct Instance {
    id: InstanceId,
    space: SpaceId,
    bundle: PathBuf,
    env: PathBuf,
    run_dir: PathBuf,
    data_dir: PathBuf,
}

impl Instance {
    fn new(world: &World) -> Self {
        let space = SpaceId::new();
        let data_dir = world.prepare_space(space);
        Self::in_space(world, space, data_dir)
    }

    fn in_space(world: &World, space: SpaceId, data_dir: PathBuf) -> Self {
        let id = InstanceId::new();
        let bundle = world
            .data
            .join("bundles")
            .join(space.to_string())
            .join(BundleId::new().to_string());
        std::fs::create_dir_all(bundle.join("app")).unwrap();
        std::fs::write(bundle.join("app/main.py"), b"print()\n").unwrap();
        let env = world.data.join("envs").join("a".repeat(64));
        std::fs::create_dir_all(env.join("bin")).unwrap();
        let run_dir = world.run.join("i").join(id.as_str());
        std::fs::create_dir(&run_dir).unwrap();
        chmod(&run_dir, 0o700);
        std::fs::write(
            run_dir.join("env"),
            format!("API_KEY={SECRET}\0PORT=1\0").as_bytes(),
        )
        .unwrap();
        chmod(&run_dir.join("env"), 0o600);
        for top in [bundle.parent().unwrap(), &env, &run_dir] {
            for entry in walk(top) {
                chown(&entry, HUB);
            }
        }
        Self {
            id,
            space,
            bundle,
            env,
            run_dir,
            data_dir,
        }
    }

    fn start(&self) -> Operation {
        Operation::StartInstance {
            instance_id: self.id.clone(),
            space_id: self.space,
            bundle_path: self.bundle.clone(),
            env_path: self.env.clone(),
            interpreter_path: Some(INTERPRETER.into()),
            command: vec!["python".into(), "main.py".into()],
            workdir: self.bundle.join("app"),
            limits: Limits {
                cpu: 1.0,
                memory: ByteSize::from_gib(1),
                pids: 64,
            },
            network: Network::Deny,
            env_file: self.run_dir.join("env"),
            hub_socket_dir: None,
            volumes: Vec::new(),
        }
    }

    /// The start request with one thing changed.
    fn with(&self, change: impl FnOnce(&mut StartFields<'_>)) -> Operation {
        let mut operation = self.start();
        let Operation::StartInstance {
            bundle_path,
            env_path,
            interpreter_path,
            command,
            workdir,
            limits,
            env_file,
            ..
        } = &mut operation
        else {
            unreachable!()
        };
        change(&mut StartFields {
            bundle: bundle_path,
            env: env_path,
            interpreter: interpreter_path,
            command,
            workdir,
            limits,
            env_file,
        });
        operation
    }
}

struct StartFields<'a> {
    bundle: &'a mut PathBuf,
    env: &'a mut PathBuf,
    interpreter: &'a mut Option<PathBuf>,
    command: &'a mut Vec<String>,
    workdir: &'a mut PathBuf,
    limits: &'a mut Limits,
    env_file: &'a mut PathBuf,
}

use HelperErrorCode::{Invalid, NotFound, Refused};

type LimitChange = Box<dyn Fn(&mut Limits)>;
/// Puts something in an environment that a build must not leave there.
type Plant = Box<dyn Fn(&World, &Path, Owner)>;

/// The arguments that tell a unit's first program which directories it
/// must find mounted.
fn mounted_list(dirs: &[&Path]) -> Vec<String> {
    dirs.iter()
        .map(|dir| {
            let meta = std::fs::metadata(dir).unwrap();
            format!("{}:{}:{}", meta.dev(), meta.ino(), dir.display())
        })
        .collect()
}

#[test]
fn a_well_formed_start_yields_a_unit_of_the_spaces_user_with_no_secret_in_it() {
    let world = World::new();
    let instance = Instance::new(&world);
    let user = world.uid_of(&instance.data_dir);
    assert!((FIRST_ID..=LAST_ID).contains(&user));
    assert_eq!(world.done(instance.start()), Reply::Done);

    let started = world.started();
    assert_eq!(started.len(), 1);
    let unit = &started[0].unit;
    assert_eq!(unit.name, instance_unit(&instance.id));
    assert_eq!(unit.get("User"), Some(&Value::Str(user.to_string())));
    assert_eq!(unit.get("Group"), Some(&Value::Str(user.to_string())));
    assert_eq!(unit.get("NoNewPrivileges"), Some(&Value::Bool(true)));
    assert_eq!(unit.get("MemoryMax"), Some(&Value::U64(1 << 30)));
    // The secret reaches the unit through the open file only.
    assert!(!format!("{unit:?}").contains(SECRET));
    assert_eq!(
        started[0].environment.as_deref(),
        Some(format!("API_KEY={SECRET}\0PORT=1\0").as_bytes())
    );
    // The unit's first program is told which directories it must find
    // mounted: the four beneath directories of the Hub's user, by the
    // numbers of what the helper opened.
    let Some(Value::Exec(commands)) = unit.get("ExecStartEx") else {
        panic!()
    };
    assert_eq!(commands[0].argv[1], "mounted");
    assert_eq!(
        commands[0].argv[2..6],
        mounted_list(&[
            &instance.bundle,
            &instance.env,
            &instance.data_dir,
            &instance.run_dir
        ])
    );
    assert_eq!(commands[0].argv[6..8], ["--", "launch"]);
    // Output goes to the instance's log file, which is the Hub's.
    let log = world
        .data
        .join(format!("logs/instances/{}.log", instance.id));
    let meta = std::fs::metadata(&log).unwrap();
    assert_eq!((meta.dev(), meta.ino()), started[0].log);
    assert_eq!((meta.uid(), meta.mode() & 0o7777), (HUB.uid, 0o600));
    // The instance may add its socket to the runtime directory.
    let run = std::fs::metadata(&instance.run_dir).unwrap();
    assert_eq!((run.uid(), run.gid()), (HUB.uid, user));
    assert_eq!(run.mode() & 0o7777, 0o1770);
    // Nothing of the request or the answer is in the log but names.
    let done = world.events(Event::Done);
    assert_eq!(done.last().unwrap().operation, Some("start_instance"));
    assert!(!format!("{:?}", world.records.lock().unwrap()).contains(SECRET));
}

/// The Hub socket directory of a unit with its socket, as the Hub makes
/// them before it asks for the unit. The listener keeps the socket one.
fn hub_socket_dir(world: &World, id: &InstanceId) -> (PathBuf, std::os::unix::net::UnixListener) {
    let dir = world.run.join("h").join(id.as_str());
    std::fs::create_dir_all(&dir).unwrap();
    chmod(&dir, 0o700);
    let listener = std::os::unix::net::UnixListener::bind(dir.join("s")).unwrap();
    chmod(&dir.join("s"), 0o666);
    for entry in walk(&world.run.join("h")) {
        chown(&entry, HUB);
    }
    (dir, listener)
}

fn with_hub_socket(operation: Operation, dir: &Path) -> Operation {
    match operation {
        Operation::StartInstance {
            instance_id,
            space_id,
            bundle_path,
            env_path,
            interpreter_path,
            command,
            workdir,
            limits,
            network,
            env_file,
            ..
        } => Operation::StartInstance {
            instance_id,
            space_id,
            bundle_path,
            env_path,
            interpreter_path,
            command,
            workdir,
            limits,
            network,
            env_file,
            hub_socket_dir: Some(dir.to_owned()),
            volumes: Vec::new(),
        },
        _ => unreachable!(),
    }
}

#[test]
fn a_unit_sees_its_own_hub_socket_directory_read_only_and_nothing_else_of_it() {
    let world = World::new();
    let instance = Instance::new(&world);
    let user = world.uid_of(&instance.data_dir);
    let dir = world.run.join("h").join(instance.id.as_str());
    let start = || with_hub_socket(instance.start(), &dir);

    // Only the unit's own directory may be named.
    for other in [
        world.run.join("h").join("zzzzzzzzzzzz"),
        world.run.join("i").join(instance.id.as_str()),
        world.run.join("h"),
        dir.join("s"),
        dir.join(".."),
    ] {
        world.refused(
            with_hub_socket(instance.start(), &other),
            Invalid,
            "Hub socket directory",
        );
    }
    // Not made yet: nothing starts.
    world.refused(start(), Refused, "Hub socket directory is missing");
    std::fs::create_dir_all(world.run.join("h")).unwrap();
    chown(&world.run.join("h"), HUB);
    // A link where the directory should be: refused, its target untouched.
    symlink(&world.victim.dir, &dir).unwrap();
    assert!(matches!(world.call(start()), Outcome::Error { .. }));
    world.victim.assert_untouched();
    std::fs::remove_file(&dir).unwrap();
    // A directory that is not the Hub's.
    std::fs::create_dir(&dir).unwrap();
    world.refused(start(), Refused, "does not belong to the Hub's user");
    chown(&dir, HUB);
    // No socket; a file; a link to a file outside; a socket of root.
    world.refused(start(), NotFound, "no socket");
    std::fs::write(dir.join("s"), b"").unwrap();
    chown(&dir.join("s"), HUB);
    world.refused(start(), Refused, "not a socket of the Hub's user");
    std::fs::remove_file(dir.join("s")).unwrap();
    symlink(&world.victim.file, dir.join("s")).unwrap();
    world.refused(start(), Refused, "not a socket of the Hub's user");
    world.victim.assert_untouched();
    std::fs::remove_file(dir.join("s")).unwrap();
    let foreign = std::os::unix::net::UnixListener::bind(dir.join("s")).unwrap();
    world.refused(start(), Refused, "not a socket of the Hub's user");
    drop(foreign);
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(world.started().is_empty(), "a refused unit started");

    let (dir, _socket) = hub_socket_dir(&world, &instance.id);
    world.done(start());
    let started = world.started();
    let unit = &started[0].unit;
    // The space's user may enter the directory and change nothing in it.
    let shared = std::fs::metadata(&dir).unwrap();
    assert_eq!(
        (shared.uid(), shared.gid(), shared.mode() & 0o7777),
        (HUB.uid, user, 0o750)
    );
    let socket = std::fs::symlink_metadata(dir.join("s")).unwrap();
    assert_eq!((socket.uid(), socket.mode() & 0o7777), (HUB.uid, 0o666));
    let Some(Value::Binds(binds)) = unit.get("BindReadOnlyPaths") else {
        panic!()
    };
    assert!(binds.iter().any(|b| b.source == dir.to_string_lossy()));
    assert!(
        !binds
            .iter()
            .any(|b| Path::new(&b.source) == world.run.join("h"))
    );
    // The directory is among those the unit must find mounted.
    let Some(Value::Exec(commands)) = unit.get("ExecStartEx") else {
        panic!()
    };
    assert_eq!(
        commands[0].argv[2..7],
        mounted_list(&[
            &instance.bundle,
            &instance.env,
            &instance.data_dir,
            &instance.run_dir,
            &dir
        ])
    );
}

#[test]
fn a_request_of_version_one_is_answered_in_version_one_but_cannot_name_a_hub_socket() {
    let world = World::new();
    let instance = Instance::new(&world);
    let (dir, _socket) = hub_socket_dir(&world, &instance.id);
    let caller = Caller {
        uid: Some(HUB.uid),
        pid: Some(1),
    };
    let old = |operation| Request {
        version: 1,
        id: 7,
        operation,
    };
    let response = world
        .helper
        .handle(&old(with_hub_socket(instance.start(), &dir)), caller);
    assert_eq!(response.version, 1);
    assert!(
        matches!(&response.outcome, Outcome::Error { code: Invalid, message } if message.contains("version 1")),
        "{response:?}"
    );
    let response = world.helper.handle(&old(instance.start()), caller);
    assert_eq!(response.version, 1);
    assert!(
        matches!(response.outcome, Outcome::Ok { .. }),
        "{response:?}"
    );
    let response = world.helper.handle(
        &Request {
            version: PROTOCOL_VERSION + 1,
            id: 8,
            operation: Operation::List,
        },
        caller,
    );
    assert!(matches!(response.outcome, Outcome::Error { .. }));
}

#[test]
fn paths_with_dots_or_outside_their_place_are_refused() {
    let world = World::new();
    let instance = Instance::new(&world);
    let other_space = SpaceId::new();
    let data = world.data.clone();
    let cases: Vec<(&str, Operation)> = vec![
        ("bundle", instance.with(|s| *s.bundle = "/etc".into())),
        (
            "bundle",
            instance.with(|s| *s.bundle = s.bundle.join("../../../../../etc")),
        ),
        (
            "bundle",
            instance.with(|s| {
                *s.bundle = data.join(format!("bundles/{other_space}/x"));
            }),
        ),
        (
            "bundle id",
            instance.with(|s| {
                *s.bundle = s.bundle.parent().unwrap().join("not-a-bundle-id");
                *s.workdir = s.bundle.clone();
            }),
        ),
        (
            "bundle id",
            instance.with(|s| {
                *s.bundle = s.bundle.join("app");
                *s.workdir = s.bundle.clone();
            }),
        ),
        (
            "working directory",
            instance.with(|s| *s.workdir = s.bundle.join("app/../..")),
        ),
        (
            "working directory",
            instance.with(|s| *s.workdir = "/".into()),
        ),
        (
            "environment path",
            instance.with(|s| *s.env = "/usr".into()),
        ),
        (
            "environment path",
            instance.with(|s| *s.env = data.join("envs/../spaces")),
        ),
        (
            "environment file",
            instance.with(|s| *s.env_file = "/etc/shadow".into()),
        ),
        (
            "environment file",
            instance.with(|s| *s.env_file = s.env_file.parent().unwrap().join("../x/env")),
        ),
        (
            "interpreter",
            instance.with(|s| *s.interpreter = Some("/bin/sh".into())),
        ),
        (
            "interpreter",
            instance.with(|s| *s.interpreter = Some("/usr/bin/../bin/python3.12".into())),
        ),
        ("command", instance.with(|s| s.command.clear())),
        (
            "command",
            instance.with(|s| *s.command = vec!["a\0b".into()]),
        ),
    ];
    for (word, operation) in cases {
        world.refused(operation, Invalid, word);
    }
    assert!(world.started().is_empty());
    assert!(world.systemd.calls().is_empty());
    world.victim.assert_untouched();
}

#[test]
fn limits_above_the_operators_maximum_are_refused() {
    let world = World::new();
    let instance = Instance::new(&world);
    let changes: Vec<LimitChange> = vec![
        Box::new(|l| l.cpu = 4.5),
        Box::new(|l| l.cpu = f64::INFINITY),
        Box::new(|l| l.cpu = f64::NAN),
        Box::new(|l| l.cpu = 0.0),
        Box::new(|l| l.cpu = -1.0),
        Box::new(|l| l.memory = ByteSize::from_gib(9)),
        Box::new(|l| l.memory = ByteSize::from_gib(1 << 30)),
        Box::new(|l| l.pids = 513),
        Box::new(|l| l.pids = u32::MAX),
        Box::new(|l| l.pids = 0),
    ];
    for change in &changes {
        world.refused(instance.with(|s| change(s.limits)), Invalid, "limits");
    }
    assert!(world.started().is_empty());
    // Exactly the maximum is allowed.
    world.done(instance.with(|s| {
        *s.limits = Limits {
            cpu: 4.0,
            memory: ByteSize::from_gib(8),
            pids: 512,
        };
    }));
}

#[test]
fn links_planted_where_directories_should_be_are_refused() {
    let world = World::new();
    let victim = &world.victim.dir;
    // One space for all cases but the one that swaps the space itself.
    let space = SpaceId::new();
    let shared = world.prepare_space(space);
    let fresh = || Instance::in_space(&world, space, shared.clone());

    // The bundle itself is a link.
    let instance = fresh();
    std::fs::remove_dir_all(&instance.bundle).unwrap();
    symlink(victim, &instance.bundle).unwrap();
    chown(&instance.bundle, HUB);
    world.refused(
        instance.with(|s| *s.workdir = s.bundle.clone()),
        Refused,
        "link",
    );

    // The space's bundle directory is a link.
    let instance = fresh();
    let parent = instance.bundle.parent().unwrap().to_path_buf();
    std::fs::rename(&parent, world.data.join("moved-bundles")).unwrap();
    symlink(world.data.join("moved-bundles"), &parent).unwrap();
    world.refused(instance.start(), Refused, "link");
    std::fs::remove_file(&parent).unwrap();
    std::fs::rename(world.data.join("moved-bundles"), &parent).unwrap();

    // The working directory inside the bundle is a link out of it.
    let instance = fresh();
    std::fs::remove_dir_all(instance.bundle.join("app")).unwrap();
    symlink(victim, instance.bundle.join("app")).unwrap();
    world.refused(instance.start(), Refused, "link");

    // The environment is a link.
    let instance = fresh();
    std::fs::remove_dir_all(&instance.env).unwrap();
    symlink(victim, &instance.env).unwrap();
    world.refused(instance.start(), Refused, "link");
    std::fs::remove_file(&instance.env).unwrap();

    // The runtime directory is a link.
    let instance = fresh();
    std::fs::remove_dir_all(&instance.run_dir).unwrap();
    symlink(victim, &instance.run_dir).unwrap();
    world.refused(instance.start(), Refused, "link");

    // The space's data directory was replaced by the Hub's user.
    let instance = Instance::new(&world);
    let home = instance.data_dir.parent().unwrap().to_path_buf();
    std::fs::rename(&home, world.data.join("moved-space")).unwrap();
    symlink(victim, &home).unwrap();
    world.refused(instance.start(), Refused, "link");

    // The log directory is a link: output must not land elsewhere.
    let instance = fresh();
    std::fs::remove_dir(world.data.join("logs/instances")).unwrap();
    symlink(victim, world.data.join("logs/instances")).unwrap();
    world.refused(instance.start(), Refused, "link");

    assert!(world.started().is_empty());
    assert!(world.systemd.calls().is_empty());
    world.victim.assert_untouched();
}

#[test]
fn an_environment_file_that_is_a_link_to_a_root_file_is_refused() {
    let world = World::new();
    let instance = Instance::new(&world);
    let env = instance.run_dir.join("env");

    std::fs::remove_file(&env).unwrap();
    symlink(&world.victim.file, &env).unwrap();
    chown(&env, HUB);
    world.refused(instance.start(), Refused, "is a link");

    // A hard link to it, which looks like a regular file.
    std::fs::remove_file(&env).unwrap();
    std::fs::hard_link(&world.victim.file, &env).unwrap();
    world.refused(instance.start(), Refused, "");
    std::fs::remove_file(&env).unwrap();

    // A file of another user.
    std::fs::write(&env, b"A=1\0").unwrap();
    world.refused(instance.start(), Refused, "does not belong");

    // A directory.
    std::fs::remove_file(&env).unwrap();
    std::fs::create_dir(&env).unwrap();
    chown(&env, HUB);
    world.refused(instance.start(), Refused, "not a regular file");
    std::fs::remove_dir(&env).unwrap();

    // Damaged content.
    for content in [&b"A=1"[..], b"no-equals\0", b"1BAD=x\0", b"A=1\0A=2\0"] {
        std::fs::write(&env, content).unwrap();
        chown(&env, HUB);
        world.refused(instance.start(), Invalid, "environment");
    }

    // None.
    std::fs::remove_file(&env).unwrap();
    world.refused(instance.start(), NotFound, "env");

    assert!(world.started().is_empty());
    assert!(world.systemd.calls().is_empty());
    world.victim.assert_untouched();
    // The victim's content is in no record.
    assert!(!format!("{:?}", world.records.lock().unwrap()).contains("secret-hash"));
}

#[test]
fn a_log_file_that_is_a_link_is_refused_and_its_target_is_not_written() {
    let world = World::new();
    let instance = Instance::new(&world);
    let log = world
        .data
        .join(format!("logs/instances/{}.log", instance.id));
    symlink(&world.victim.file, &log).unwrap();
    world.refused(instance.start(), Refused, "is a link");
    std::fs::remove_file(&log).unwrap();
    std::fs::hard_link(&world.victim.file, &log).unwrap();
    world.refused(instance.start(), Refused, "hard link");
    std::fs::remove_file(&log).unwrap();
    assert!(world.started().is_empty());
    world.victim.assert_untouched();
}

#[test]
fn a_unit_never_gets_a_user_outside_the_range() {
    let world = World::new();
    // Each of these is what a Hub that was taken over could arrange, or
    // what a mistake could leave: the data directory of a space belonging
    // to someone the helper did not choose.
    let owners = [
        Owner { uid: 0, gid: 0 },
        HUB,
        Owner {
            uid: 1000,
            gid: 1000,
        },
        Owner {
            uid: LAST_ID + 1,
            gid: LAST_ID + 1,
        },
        Owner {
            uid: FIRST_ID - 1,
            gid: FIRST_ID - 1,
        },
        // A user of the range with root's group.
        Owner {
            uid: FIRST_ID,
            gid: 0,
        },
    ];
    for owner in owners {
        let space = SpaceId::new();
        let data_dir = world.data.join(format!("spaces/{space}/data"));
        std::fs::create_dir_all(&data_dir).unwrap();
        chown(&data_dir, owner);
        let instance = Instance::in_space(&world, space, data_dir);
        world.refused(instance.start(), Refused, "isolation.uid_range");
    }
    // A space that was never prepared.
    let space = SpaceId::new();
    let instance = Instance::in_space(&world, space, world.data.join("nowhere"));
    world.refused(instance.start(), Refused, "prepare_space");
    assert!(world.started().is_empty());
    assert!(world.systemd.calls().is_empty());
}

#[test]
fn a_range_that_includes_root_or_an_account_is_refused_at_start() {
    let data = "/var/lib/openseat";
    let config = |range: &str| {
        HubConfig::parse(
            &CONFIG
                .replace("DATA", data)
                .replace("[61184, 61187]", range),
        )
        .unwrap()
    };
    let run = Path::new("/run/openseat");
    let policy = |config: &HubConfig, accounts: &Accounts, user: &str| {
        Policy::from_config(config, run, accounts, user, host())
    };
    let good = config("[61184, 61187]");
    policy(&good, &accounts(), "openseat").unwrap();

    // The configuration itself refuses a range from 0, so the helper's own
    // check is shown on a configuration built in code.
    let mut zero = good.clone();
    zero.isolation.uid_range = [0, 10];
    let err = policy(&zero, &accounts(), "openseat").unwrap_err();
    assert!(err.contains("id 0"), "{err}");
    let mut backwards = good.clone();
    backwards.isolation.uid_range = [61187, 61184];
    assert!(policy(&backwards, &accounts(), "openseat").is_err());

    let err = policy(&config("[60000, 60010]"), &accounts(), "openseat").unwrap_err();
    assert!(err.contains("Hub's own user"), "{err}");

    let with_alice = Accounts::parse(
        "root:x:0:0::/root:/bin/sh\nopenseat:x:60001:60001::/:/bin/false\n\
         alice:x:61185:100::/home/alice:/bin/sh\n",
        "root:x:0:\n",
    );
    let err = policy(&good, &with_alice, "openseat").unwrap_err();
    assert!(err.contains("alice"), "{err}");

    let with_group = Accounts::parse(
        "root:x:0:0::/root:/bin/sh\nopenseat:x:60001:60001::/:/bin/false\n",
        "staff:x:61187:\n",
    );
    let err = policy(&good, &with_group, "openseat").unwrap_err();
    assert!(err.contains("staff"), "{err}");

    let err = policy(&good, &accounts(), "nobody-here").unwrap_err();
    assert!(err.contains("no user"), "{err}");
    let err = policy(&good, &accounts(), "root").unwrap_err();
    assert!(err.contains("is root"), "{err}");
}

/// The helper looks for volumes where the configuration puts them.
#[test]
fn the_helpers_layout_has_the_configured_directory_of_volumes() {
    let volumes_dir = |more: &str| {
        let text = CONFIG.replace("DATA", "/var/lib/openseat") + more;
        let config = HubConfig::parse(&text).unwrap();
        Policy::from_config(
            &config,
            Path::new("/run/openseat"),
            &accounts(),
            "openseat",
            host(),
        )
        .unwrap()
        .layout
        .volumes_dir()
    };
    assert_eq!(volumes_dir(""), Path::new("/var/lib/openseat/volumes"));
    assert_eq!(
        volumes_dir("[storage]\nvolumes_dir = \"/data/volumes\"\n"),
        Path::new("/data/volumes")
    );
}

/// `CONFIG` with the testing backend as its only backend.
fn testing_backend_config(data: &str) -> String {
    format!(
        "{}\n[[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n",
        CONFIG.replace("DATA", data)
    )
}

#[test]
fn a_configuration_with_the_testing_backend_is_refused_at_start() {
    let config = HubConfig::parse(&testing_backend_config("/var/lib/openseat")).unwrap();
    let err = Policy::from_config(
        &config,
        Path::new("/run/openseat"),
        &accounts(),
        "openseat",
        host(),
    )
    .unwrap_err();
    assert!(err.contains("backend `testing`"), "{err}");
    assert!(err.contains("the testing backend"), "{err}");
    assert!(err.contains("`systemd`"), "{err}");
    let err = openseat_helper::request::refuse_testing_backend(&config).unwrap_err();
    assert!(err.contains("kind `process`"), "{err}");
}

#[test]
fn serve_refuses_the_testing_backend_whatever_socket_it_is_given() {
    if !rustix::process::getuid().is_root() {
        eprintln!(
            "SKIPPED: the helper serves only as root, and refuses any other user before it reads \
             its configuration; the refusal itself is shown by \
             a_configuration_with_the_testing_backend_is_refused_at_start"
        );
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("hub.toml");
    std::fs::write(
        &config,
        testing_backend_config(&dir.path().join("data").display().to_string()),
    )
    .unwrap();
    let socket = dir.path().join("helper.sock");
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_openseat-helper"))
        .arg("--config")
        .arg(&config)
        .arg("--socket")
        .arg(&socket)
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{said}");
    assert!(said.contains("the testing backend"), "{said}");
    assert!(!socket.exists(), "the socket was bound");
}

#[test]
fn ids_of_other_units_are_refused() {
    let world = World::new();
    // Units that are there and are not the Hub's.
    for unit in ["sshd.service", "openseat-hub.service"] {
        world.systemd.insert(
            UnitInfo {
                unit: unit.to_owned(),
                state: UnitState::Active,
                exit_code: None,
                signal: None,
                oom_killed: false,
            },
            None,
        );
    }
    let build = BuildId::new();
    for unit in [
        "sshd.service",
        "openseat-hub.service",
        "openseat-helper.service",
        "openseat-helper.socket",
        "dbus.service",
        "-.slice",
        "openseat-i-abcdefghijkl.service.d",
        "openseat-i-ABCDEFGHIJKL.service",
        "openseat-i-abcdefghijkl.socket",
        "openseat-i-../../sshd.service",
        "openseat-i-abcdefghijkl.service\nsshd.service",
        "openseat-i-abcdefghijkl.service sshd.service",
        "openseat-i-*.service",
        "openseat-b-not-a-uuid.service",
        &format!("openseat-b-{build}.service/../sshd.service"),
        "",
    ] {
        let stop = Operation::Stop {
            unit: unit.to_owned(),
            grace_ms: 0,
        };
        world.refused(stop, Invalid, "not one of the Hub's");
        let status = Operation::UnitStatus {
            unit: unit.to_owned(),
        };
        world.refused(status, Invalid, "not one of the Hub's");
    }
    world.refused(
        Operation::Stop {
            unit: "openseat-i-abcdefghijkl.service".into(),
            grace_ms: u64::MAX,
        },
        Invalid,
        "grace",
    );
    assert!(world.systemd.calls().is_empty());
    assert_eq!(
        world.systemd.units(),
        ["openseat-hub.service", "sshd.service"]
    );
    // A hostile unit name does not become a line of the log.
    let records = world.events(Event::Refused);
    assert!(records.iter().all(|r| {
        r.subject
            .as_deref()
            .is_none_or(|s| !s.contains('\n') && !s.contains("sshd"))
    }));
    // Listing returns the Hub's units only.
    assert_eq!(
        world.done(Operation::List),
        Reply::Units { units: Vec::new() }
    );
    // A unit of the right form that does not exist is not found.
    world.refused(
        Operation::UnitStatus {
            unit: build_unit(build),
        },
        NotFound,
        "no unit",
    );
    world.refused(
        Operation::Stop {
            unit: build_unit(build),
            grace_ms: 0,
        },
        NotFound,
        "no unit",
    );
}

fn exchange(world: &World, caller: Caller, bytes: &[u8], limits: ServerLimits) -> Option<Response> {
    let (mut client, server) = UnixStream::pair().unwrap();
    let mut writer = client.try_clone().unwrap();
    let bytes = bytes.to_vec();
    // A large request does not fit the socket's buffer, so it is sent
    // while the helper reads.
    let sender = std::thread::spawn(move || {
        // The helper may stop reading early; that is not the test's error.
        let _ = writer.write_all(&bytes);
        // The caller stops sending; a caller that keeps the connection
        // open and silent is the time-out test below.
        let _ = writer.shutdown(std::net::Shutdown::Write);
    });
    serve_as(&world.helper, server, caller, &limits);
    sender.join().unwrap();
    read_frame(&mut client).ok()
}

fn hub_caller() -> Caller {
    Caller {
        uid: Some(HUB.uid),
        pid: Some(4242),
    }
}

fn frame(body: &[u8]) -> Vec<u8> {
    let mut out = (body.len() as u32).to_be_bytes().to_vec();
    out.extend_from_slice(body);
    out
}

fn assert_error(response: Option<Response>, code: HelperErrorCode) -> String {
    match response.expect("no response was written").outcome {
        Outcome::Error { code: got, message } => {
            assert_eq!(got, code, "{message}");
            message
        }
        Outcome::Ok { reply } => panic!("done: {reply:?}"),
    }
}

#[test]
fn oversize_and_malformed_requests_are_refused_and_logged() {
    let world = World::new();
    let limits = ServerLimits::default();
    let mut refusals = 0;

    // A length above the maximum, with nothing behind it: nothing is
    // allocated for it and nothing is waited for.
    for prefix in [
        (MAX_FRAME as u32 + 1).to_be_bytes(),
        [0xff, 0xff, 0xff, 0xff],
        [0, 0, 0, 0],
    ] {
        let message = assert_error(exchange(&world, hub_caller(), &prefix, limits), Invalid);
        assert!(message.contains("frame"), "{message}");
        refusals += 1;
    }
    // A body as large as allowed that is not a request.
    let big = frame(&vec![b' '; MAX_FRAME]);
    assert_error(exchange(&world, hub_caller(), &big, limits), Invalid);
    refusals += 1;

    for body in [
        &b"{"[..],
        b"null",
        b"[]",
        b"\xff\xfe\x00",
        br#"{"version":1,"id":1}"#,
        // An operation that does not exist.
        br#"{"version":1,"id":1,"operation":{"op":"run","command":["id"]}}"#,
        // A unit property and a user smuggled into a known operation.
        br#"{"version":1,"id":1,"operation":{"op":"stop","unit":"openseat-i-abcdefghijkl.service","grace_ms":1,"User":"root"}}"#,
        br#"{"version":1,"id":1,"operation":{"op":"prepare_space","space_id":"00000000-0000-7000-8000-000000000000","uid":0}}"#,
        br#"{"version":1,"id":1,"operation":{"op":"list"},"uid":0}"#,
        // Ids that are not ids.
        br#"{"version":1,"id":1,"operation":{"op":"prepare_space","space_id":"../../etc"}}"#,
        br#"{"version":1,"id":1,"operation":{"op":"remove_space","space_id":""}}"#,
        br#"{"version":1,"id":1,"operation":{"op":"remove_build","build_id":"..","environment_key":"x"}}"#,
        br#"{"version":1,"id":-1,"operation":{"op":"list"}}"#,
    ] {
        assert_error(exchange(&world, hub_caller(), &frame(body), limits), Invalid);
        refusals += 1;
    }
    // A request cut short.
    let whole = encode_frame(&Request {
        version: PROTOCOL_VERSION,
        id: 9,
        operation: Operation::List,
    })
    .unwrap();
    for cut in [&whole[..2], &whole[..whole.len() - 1], &[][..]] {
        assert_error(exchange(&world, hub_caller(), cut, limits), Invalid);
        refusals += 1;
    }
    // A version the helper does not speak.
    let old = encode_frame(&Request {
        version: PROTOCOL_VERSION + 1,
        id: 9,
        operation: Operation::List,
    })
    .unwrap();
    assert_error(
        exchange(&world, hub_caller(), &old, limits),
        HelperErrorCode::UnsupportedVersion,
    );
    refusals += 1;

    let logged = world.events(Event::Refused);
    assert_eq!(logged.len(), refusals);
    assert!(logged.iter().all(|r| r.peer_uid == Some(HUB.uid)));
    assert!(world.systemd.calls().is_empty());
    assert_eq!(
        std::fs::read_dir(world.data.join("spaces"))
            .unwrap()
            .count(),
        0
    );

    // And the same socket code does a good request.
    let response = exchange(&world, hub_caller(), &whole, limits).unwrap();
    assert_eq!(response.id, 9);
    assert_eq!(
        response.outcome,
        Outcome::Ok {
            reply: Reply::Units { units: Vec::new() }
        }
    );
}

#[test]
fn a_caller_that_sends_nothing_is_cut_off() {
    let world = World::new();
    let limits = ServerLimits {
        read: Duration::from_millis(150),
        ..ServerLimits::default()
    };
    for sent in [&b""[..], &[0, 0, 0, 40][..], &[0, 0, 0, 40, b'{'][..]] {
        let (mut client, server) = UnixStream::pair().unwrap();
        client.write_all(sent).unwrap();
        let before = std::time::Instant::now();
        // The client stays connected and silent.
        serve_as(&world.helper, server, hub_caller(), &limits);
        let took = before.elapsed();
        assert!(took >= Duration::from_millis(140), "{took:?}");
        assert!(took < Duration::from_secs(3), "{took:?}");
        let response: Response = read_frame(&mut client).unwrap();
        assert!(matches!(
            response.outcome,
            Outcome::Error { code: Invalid, .. }
        ));
    }
    assert_eq!(world.events(Event::Refused).len(), 3);
}

#[test]
fn a_caller_that_is_not_the_hubs_user_is_refused_before_its_request_is_read() {
    assert!(check_caller(60001, 60001).is_ok());
    for uid in [0, 1, 1000, 60000, 60002, 65534, u32::MAX] {
        let err = check_caller(uid, 60001).unwrap_err();
        assert!(err.contains("only the Hub's user"), "{err}");
    }
    // A helper that was told the Hub is root trusts nobody.
    assert!(check_caller(0, 0).is_err());

    let world = World::new();
    let space = SpaceId::new();
    let good = encode_frame(&Request {
        version: PROTOCOL_VERSION,
        id: 5,
        operation: Operation::PrepareSpace { space_id: space },
    })
    .unwrap();
    let limits = ServerLimits::default();
    for uid in [Some(0), Some(1000), Some(LAST_ID), None] {
        let caller = Caller { uid, pid: Some(77) };
        let message = assert_error(exchange(&world, caller, &good, limits), Refused);
        assert!(message.contains("user id"), "{message}");
    }
    // With the credentials the kernel really reports: this test runs as
    // root, which is not the Hub's user.
    let (mut client, server) = UnixStream::pair().unwrap();
    client.write_all(&good).unwrap();
    serve_connection(&world.helper, server, &limits);
    let response: Response = read_frame(&mut client).unwrap();
    assert!(matches!(
        response.outcome,
        Outcome::Error { code: Refused, .. }
    ));

    let logged = world.events(Event::Refused);
    assert_eq!(logged.len(), 5);
    assert_eq!(logged[4].peer_uid, Some(0));
    assert_eq!(logged[4].peer_pid, Some(std::process::id() as i32));
    // The request was valid and was not done.
    assert!(!world.data.join(format!("spaces/{space}")).exists());
    assert!(world.events(Event::Done).is_empty());
}

#[test]
fn every_space_gets_a_user_of_its_own_and_keeps_it() {
    let world = World::new();
    let spaces: Vec<SpaceId> = (0..4).map(|_| SpaceId::new()).collect();
    let mut users = Vec::new();
    for space in &spaces {
        let path = world.prepare_space(*space);
        assert_eq!(path, world.data.join(format!("spaces/{space}/data")));
        let meta = std::fs::metadata(&path).unwrap();
        assert_eq!(meta.uid(), meta.gid());
        assert_eq!(meta.mode() & 0o7777, 0o700);
        // The directory around it is root's: the Hub cannot replace `data`.
        assert_eq!(world.uid_of(path.parent().unwrap()), 0);
        users.push(meta.uid());
    }
    let mut distinct = users.clone();
    distinct.sort_unstable();
    distinct.dedup();
    assert_eq!(distinct, [61184, 61185, 61186, 61187]);
    // Asked again, a space keeps its user and its files.
    std::fs::write(
        world.data.join(format!("spaces/{}/data/kept", spaces[0])),
        b"x",
    )
    .unwrap();
    world.prepare_space(spaces[0]);
    assert_eq!(
        world.uid_of(&world.data.join(format!("spaces/{}/data", spaces[0]))),
        users[0]
    );
    assert!(
        world
            .data
            .join(format!("spaces/{}/data/kept", spaces[0]))
            .exists()
    );

    // The range is used up: no fifth user, and none is shared.
    let fifth = SpaceId::new();
    let outcome = world.call(Operation::PrepareSpace { space_id: fifth });
    assert!(matches!(
        outcome,
        Outcome::Error {
            code: HelperErrorCode::Failed,
            ..
        }
    ));
    assert_eq!(world.events(Event::Failed).len(), 1);

    // A removed space frees its id for the next one.
    world.done(Operation::RemoveSpace {
        space_id: spaces[1],
    });
    let path = world.prepare_space(fifth);
    assert_eq!(world.uid_of(&path), users[1]);
}

#[test]
fn a_space_directory_the_helper_did_not_make_is_refused() {
    let world = World::new();
    // The Hub's user made the space's directory itself.
    let space = SpaceId::new();
    let home = world.data.join(format!("spaces/{space}"));
    std::fs::create_dir(&home).unwrap();
    chown(&home, HUB);
    world.refused(
        Operation::PrepareSpace { space_id: space },
        Refused,
        "not made by the helper",
    );
    // A link where the space's directory should be.
    let space = SpaceId::new();
    symlink(
        &world.victim.dir,
        world.data.join(format!("spaces/{space}")),
    )
    .unwrap();
    world.refused(Operation::PrepareSpace { space_id: space }, Refused, "link");
    // `spaces` itself is a link.
    std::fs::rename(world.data.join("spaces"), world.data.join("gone")).unwrap();
    symlink(&world.victim.dir, world.data.join("spaces")).unwrap();
    let space = SpaceId::new();
    world.refused(Operation::PrepareSpace { space_id: space }, Refused, "link");
    world.refused(Operation::RemoveSpace { space_id: space }, Refused, "link");
    world.victim.assert_untouched();
}

#[test]
fn removing_a_space_with_a_planted_tree_changes_nothing_outside_it() {
    let world = World::new();
    let space = SpaceId::new();
    let other = SpaceId::new();
    let data_dir = world.prepare_space(space);
    let other_dir = world.prepare_space(other);
    std::fs::write(other_dir.join("precious"), b"other space").unwrap();
    let user = Owner {
        uid: world.uid_of(&data_dir),
        gid: world.uid_of(&data_dir),
    };

    // What a hostile application could leave behind.
    symlink(&world.victim.file, data_dir.join("to-file")).unwrap();
    symlink(&world.victim.dir, data_dir.join("to-dir")).unwrap();
    symlink(&other_dir, data_dir.join("to-other-space")).unwrap();
    symlink(&world.data, data_dir.join("to-data-dir")).unwrap();
    symlink("/", data_dir.join("to-root")).unwrap();
    std::fs::hard_link(&world.victim.file, data_dir.join("hard")).unwrap();
    std::fs::write(data_dir.join("suid"), b"#!/bin/sh\n").unwrap();
    chown(&data_dir.join("suid"), user);
    chmod(&data_dir.join("suid"), 0o6755);
    std::fs::create_dir_all(data_dir.join("a/b/c")).unwrap();
    symlink("../../..", data_dir.join("a/b/c/up")).unwrap();
    chmod(&data_dir.join("a/b"), 0o000);

    assert_eq!(
        world.done(Operation::RemoveSpace { space_id: space }),
        Reply::Done
    );
    assert!(!world.data.join(format!("spaces/{space}")).exists());
    world.victim.assert_untouched();
    assert_eq!(std::fs::metadata(&world.victim.file).unwrap().nlink(), 1);
    assert_eq!(
        std::fs::read(other_dir.join("precious")).unwrap(),
        b"other space"
    );
    assert!(world.data.join("bundles").is_dir());
    assert_eq!(world.uid_of(&world.data), HUB.uid);
    // What was found is logged.
    let suspicious = world.events(Event::Suspicious);
    assert_eq!(suspicious.len(), 1);
    assert!(suspicious[0].message.contains("1 set-id files"));
    assert!(
        suspicious[0]
            .message
            .contains("1 files with more than one hard link")
    );
    assert_eq!(suspicious[0].subject, Some(format!("space {space}")));

    // Gone is gone.
    world.refused(
        Operation::RemoveSpace { space_id: space },
        NotFound,
        "no data",
    );
}

#[test]
fn a_space_is_not_removed_while_one_of_its_units_is_known() {
    let world = World::new();
    let instance = Instance::new(&world);
    world.done(instance.start());
    world.refused(
        Operation::RemoveSpace {
            space_id: instance.space,
        },
        Refused,
        "stop the space's instances",
    );
    assert!(instance.data_dir.is_dir());

    // The instance left things in its runtime directory; stopping it
    // removes them and keeps the Hub's files.
    let user = world.uid_of(&instance.data_dir);
    let owner = Owner {
        uid: user,
        gid: user,
    };
    std::fs::create_dir_all(instance.run_dir.join("junk/deep")).unwrap();
    for path in ["junk", "junk/deep"] {
        chown(&instance.run_dir.join(path), owner);
    }
    chmod(&instance.run_dir.join("junk"), 0o000);
    symlink(&world.victim.file, instance.run_dir.join("link")).unwrap();
    chown(&instance.run_dir.join("link"), owner);
    // Its own socket is among them: R's httpuv and Streamlit do not remove
    // theirs. That is no incident, and is not logged as one.
    let _socket = std::os::unix::net::UnixListener::bind(instance.run_dir.join("s")).unwrap();
    chown(&instance.run_dir.join("s"), owner);
    let unit = instance_unit(&instance.id);
    world.done(Operation::Stop {
        unit: unit.clone(),
        grace_ms: 50,
    });
    assert_eq!(world.events(Event::Suspicious), []);
    assert!(world.systemd.units().is_empty());
    assert_eq!(
        world.systemd.calls()[1..],
        [
            Call::Signal(unit.clone(), 15),
            Call::Stop(unit.clone()),
            Call::ResetFailed(unit.clone())
        ]
    );
    let mut left: Vec<_> = std::fs::read_dir(&instance.run_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    assert_eq!(left, ["env"]);
    world.victim.assert_untouched();

    world.done(Operation::RemoveSpace {
        space_id: instance.space,
    });
}

/// A build directory as the Hub leaves it before `prepare_build`.
fn hub_build(world: &World, lockfile: &str) -> (BuildId, String, PathBuf) {
    let build = BuildId::new();
    let key = format!("{:064x}", build.to_string().len() as u128 + rand_bits());
    let dir = world.data.join(format!("builds/{build}"));
    for sub in ["project", "cache", "home", "tmp"] {
        std::fs::create_dir_all(dir.join(sub)).unwrap();
    }
    std::fs::write(dir.join("project").join(lockfile), b"lock").unwrap();
    for entry in walk(&dir) {
        chown(&entry, HUB);
    }
    (build, key, dir)
}

/// The runtime directory of a build with the socket of its proxy, as the
/// Hub makes them before it asks for the build. The listener is returned
/// so that the socket stays one.
fn hub_proxy(world: &World, build: BuildId) -> (PathBuf, std::os::unix::net::UnixListener) {
    let dir = world.run.join("b").join(build.to_string());
    std::fs::create_dir_all(&dir).unwrap();
    chmod(&dir, 0o700);
    let listener = std::os::unix::net::UnixListener::bind(dir.join("p")).unwrap();
    chmod(&dir.join("p"), 0o666);
    for entry in walk(&world.run.join("b")) {
        chown(&entry, HUB);
    }
    (dir, listener)
}

fn rand_bits() -> u128 {
    uuid_bits(&SpaceId::new().to_string())
}

fn uuid_bits(text: &str) -> u128 {
    u128::from_str_radix(&text.replace('-', ""), 16).unwrap()
}

/// A toolchain's directory beneath `parent`: `bin/cargo`, and `lib/rustlib`
/// when asked. Returns the directory and its `cargo`.
fn rust_toolchain(parent: &Path, name: &str, rustlib: bool) -> (PathBuf, PathBuf) {
    let root = parent.join(name);
    std::fs::create_dir_all(root.join("bin")).unwrap();
    std::fs::write(root.join("bin/cargo"), b"").unwrap();
    std::fs::create_dir_all(root.join("lib")).unwrap();
    if rustlib {
        std::fs::create_dir(root.join("lib/rustlib")).unwrap();
    }
    let cargo = root.join("bin/cargo");
    (root, cargo)
}

fn rust_start(
    build: BuildId,
    key: &str,
    dir: &Path,
    toolchain: &(PathBuf, PathBuf),
    phase: RustPhase,
) -> Operation {
    Operation::StartBuild {
        steps: Vec::new(),
        bundle_path: None,
        build_id: build,
        lockfile: dir.join("project/Cargo.lock"),
        interpreter_path: toolchain.1.clone(),
        environment_key: key.to_owned(),
        procedure: Procedure::RustCargo,
        proxy_port: 3128,
        elixir: None,
        rust: Some(RustStart {
            phase,
            toolchain_dir: toolchain.0.clone(),
            host: "x86_64-unknown-linux-gnu".into(),
            package: None,
            bin: "hello".into(),
            features: Vec::new(),
            default_features: true,
            profile: "release".into(),
            registry_credentials: Vec::new(),
            cache: None,
        }),
    }
}

#[test]
fn a_rust_build_over_a_directory_with_a_cargo_configuration_is_refused() {
    let tools = tempfile::tempdir().unwrap();
    let good = rust_toolchain(tools.path(), "rust-1.97.0", true);
    let world = World::with(|policy| policy.interpreters.push(good.1.clone()));
    let (build, key, dir) = hub_build(&world, "Cargo.lock");
    world.done(Operation::PrepareBuild {
        build_id: build,
        environment_key: key.clone(),
    });
    let start = || rust_start(build, &key, &dir, &good, RustPhase::Fetch);
    // With one, in the project, it is refused for that, and nothing starts.
    std::fs::create_dir(dir.join("project/.cargo")).unwrap();
    world.refused(start(), Refused, ".cargo");
    std::fs::remove_dir(dir.join("project/.cargo")).unwrap();
    // A link for the Cargo home of the Hub's configuration.
    symlink("/etc", dir.join("cargo-home")).unwrap();
    world.refused(start(), Refused, "cargo-home");
    assert!(world.started().is_empty());
}

#[test]
fn a_rust_build_unit_takes_the_rust_limits_and_the_listed_toolchain() {
    let tools = tempfile::tempdir().unwrap();
    let good = rust_toolchain(tools.path(), "rust-1.97.0", true);
    let other = rust_toolchain(tools.path(), "rust-1.96.0", true);
    let world = World::with(|policy| {
        policy.interpreters.push(good.1.clone());
        policy.rust = openseat_types::config::EffectiveRustBuilds {
            timeout: openseat_types::units::Duration::from_mins(120),
            memory: ByteSize::from_gib(12),
            cpu: 5.5,
            disk: ByteSize::from_gib(7),
            concurrent: 1,
        };
    });
    let (build, key, dir) = hub_build(&world, "Cargo.lock");
    world.done(Operation::PrepareBuild {
        build_id: build,
        environment_key: key.clone(),
    });
    let (_proxy_dir, _proxy) = hub_proxy(&world, build);
    // A `cargo` that is not listed, and the directory of another toolchain.
    let mut unlisted = rust_start(build, &key, &dir, &other, RustPhase::Fetch);
    world.refused(unlisted.clone(), Invalid, "not a configured interpreter");
    if let Operation::StartBuild {
        interpreter_path, ..
    } = &mut unlisted
    {
        *interpreter_path = good.1.clone();
    }
    world.refused(unlisted, Invalid, "directory of the interpreter");
    assert!(world.started().is_empty());

    world.done(rust_start(build, &key, &dir, &good, RustPhase::Fetch));
    let started = world.started();
    let unit = &started[0].unit;
    assert_eq!(unit.name, build_unit(build));
    assert_eq!(unit.get("MemoryMax"), Some(&Value::U64(12 << 30)));
    assert_eq!(unit.get("CPUQuotaPerSecUSec"), Some(&Value::U64(5_500_000)));
    assert_eq!(
        unit.get("TimeoutStartUSec"),
        Some(&Value::U64(7_200_000_000))
    );
    let Some(Value::Binds(binds)) = unit.get("BindReadOnlyPaths") else {
        panic!()
    };
    assert!(
        binds.iter().any(|b| b.source == good.0.to_string_lossy()),
        "the build does not see its toolchain"
    );
    let Some(Value::Exec(commands)) = unit.get("ExecStartEx") else {
        panic!()
    };
    let text = format!("{commands:?}");
    assert!(text.contains("watch-disk") && text.contains(&(7u64 << 30).to_string()));
    assert!(text.contains(&good.1.to_string_lossy().into_owned()));
}

/// A Rust build that was prepared, in a world that lists its toolchain, with
/// what its phases need.
struct RustBuild {
    world: World,
    toolchain: (PathBuf, PathBuf),
    _tools: tempfile::TempDir,
    build: BuildId,
    key: String,
    dir: PathBuf,
    /// The build's user.
    user: Owner,
}

impl RustBuild {
    fn prepared() -> Self {
        let tools = tempfile::tempdir().unwrap();
        let toolchain = rust_toolchain(tools.path(), "rust-1.97.0", true);
        let world = World::with(|policy| policy.interpreters.push(toolchain.1.clone()));
        let (build, key, dir) = hub_build(&world, "Cargo.lock");
        world.done(Operation::PrepareBuild {
            build_id: build,
            environment_key: key.clone(),
        });
        let uid = world.uid_of(&dir);
        Self {
            world,
            toolchain,
            _tools: tools,
            build,
            key,
            dir,
            user: Owner { uid, gid: uid },
        }
    }

    /// Gives everything beneath `path` to the build's user, as if the build
    /// had written it.
    fn by_the_build(&self, path: &Path) {
        for entry in walk(path) {
            chown(&entry, self.user);
        }
    }

    fn start(&self, phase: RustPhase, cache: Option<RustCache>) -> Operation {
        let mut start = rust_start(self.build, &self.key, &self.dir, &self.toolchain, phase);
        if let Operation::StartBuild {
            rust: Some(rust), ..
        } = &mut start
        {
            rust.cache = cache;
        }
        start
    }

    /// The Hub's directory of this build in the cache, with one file.
    fn hub_crates(&self) -> PathBuf {
        let dir = self
            .world
            .data
            .join(format!("cache/cargo/crates/{}", self.build));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.toml"), "").unwrap();
        for entry in walk(&self.world.data.join("cache")) {
            chown(&entry, HUB);
        }
        dir
    }

    fn collect(&self) -> Operation {
        Operation::CollectCrates {
            build_id: self.build,
        }
    }

    fn incoming(&self) -> PathBuf {
        self.world
            .data
            .join(format!("cache/cargo/incoming/{}", self.build))
    }

    /// A `target` directory as Cargo leaves one: a program with two names.
    fn compiled(&self) -> PathBuf {
        let target = self.dir.join("target");
        std::fs::create_dir_all(target.join("release/deps")).unwrap();
        std::fs::write(target.join("release/deps/hello-1"), "program").unwrap();
        chmod(&target.join("release/deps/hello-1"), 0o755);
        std::fs::hard_link(
            target.join("release/deps/hello-1"),
            target.join("release/hello"),
        )
        .unwrap();
        std::fs::write(target.join("release/deps/a.rlib"), "library").unwrap();
        symlink("/etc/shadow", target.join("release/link")).unwrap();
        self.by_the_build(&target);
        target
    }

    fn slot(&self, space: SpaceId, slot: &str) -> PathBuf {
        self.world
            .data
            .join(format!("cache/cargo/targets/{space}/{slot}"))
    }
}

const MOVED: Reply = Reply::Target { moved: true };
const NOT_MOVED: Reply = Reply::Target { moved: false };

fn a_slot() -> String {
    "5e".repeat(32)
}

fn take(build: BuildId, space: SpaceId) -> Operation {
    Operation::TakeTarget {
        build_id: build,
        space_id: space,
        slot: a_slot(),
    }
}

fn keep(build: BuildId, space: SpaceId) -> Operation {
    Operation::KeepTarget {
        build_id: build,
        space_id: space,
        slot: a_slot(),
    }
}

#[test]
fn a_cached_rust_build_is_shown_the_hubs_own_crates_and_no_others() {
    let rust = RustBuild::prepared();
    let (world, build) = (&rust.world, rust.build);
    let (_proxy_dir, _proxy) = hub_proxy(world, build);
    let start = || rust.start(RustPhase::Fetch, Some(RustCache::ScratchAndCrates));
    // None; a link; one that is someone else's.
    world.refused(start(), NotFound, "cache");
    let crates = rust.hub_crates();
    let moved = crates.with_file_name("moved");
    std::fs::rename(&crates, &moved).unwrap();
    symlink(&world.victim.dir, &crates).unwrap();
    world.refused(start(), Refused, "link");
    std::fs::remove_file(&crates).unwrap();
    std::fs::rename(&moved, &crates).unwrap();
    chown(&crates, rust.user);
    world.refused(start(), Refused, "does not belong to the Hub's user");
    chown(&crates, HUB);
    // And a link above it, which leads to the Hub's own directory.
    let all = world.data.join("cache/cargo");
    std::fs::rename(&all, world.data.join("cache/real")).unwrap();
    symlink(world.data.join("cache/real"), &all).unwrap();
    world.refused(start(), Refused, "link");
    std::fs::remove_file(&all).unwrap();
    std::fs::rename(world.data.join("cache/real"), &all).unwrap();
    assert!(world.started().is_empty());

    world.done(start());
    let unit = &world.started()[0].unit;
    let Some(Value::Binds(binds)) = unit.get("BindReadOnlyPaths") else {
        panic!()
    };
    let shown: Vec<_> = binds
        .iter()
        .filter(|b| Path::new(&b.source).starts_with(&world.data))
        .map(|b| (b.source.clone(), b.destination.as_str()))
        .collect();
    assert_eq!(
        shown,
        [(
            crates.to_string_lossy().into_owned(),
            "/openseat-build/crates"
        )]
    );
    let Some(Value::Binds(binds)) = unit.get("BindPaths") else {
        panic!()
    };
    let shown: Vec<_> = binds.iter().map(|b| b.destination.as_str()).collect();
    let env = world.data.join("envs").join(&rust.key);
    assert_eq!(shown, ["/openseat-build/scratch", &env.to_string_lossy()]);
    // The unit's first program compares them by their real numbers.
    let Some(Value::Exec(commands)) = unit.get("ExecStartEx") else {
        panic!()
    };
    for (path, at) in [
        (&rust.dir, "/openseat-build/scratch"),
        (&crates, "/openseat-build/crates"),
    ] {
        let meta = std::fs::metadata(path).unwrap();
        let expected = format!("{}:{}:{at}", meta.dev(), meta.ino());
        assert!(commands[0].argv.contains(&expected), "{expected}");
    }
    world.victim.assert_untouched();
}

#[test]
fn collected_crates_are_plain_files_of_the_scratch() {
    let rust = RustBuild::prepared();
    let world = &rust.world;
    // Nothing was downloaded.
    assert_eq!(world.done(rust.collect()), Reply::Done);
    assert!(!rust.incoming().exists());

    let cache = rust.dir.join("cargo-home/registry/cache");
    let registry = cache.join("index.crates.io-1");
    std::fs::create_dir_all(&registry).unwrap();
    std::fs::create_dir(cache.join("private-2")).unwrap();
    std::fs::write(registry.join("a-1.0.0.crate"), "a").unwrap();
    std::fs::write(cache.join("private-2/b-1.0.0.crate"), "b").unwrap();
    std::fs::write(registry.join("notes.txt"), "not an archive").unwrap();
    // A second name of a file, in the scratch directory itself.
    std::fs::write(rust.dir.join("project/x"), "x").unwrap();
    std::fs::hard_link(rust.dir.join("project/x"), registry.join("hard.crate")).unwrap();
    std::fs::create_dir(registry.join("dir.crate")).unwrap();
    let pipe = registry.join("pipe.crate");
    let status = std::process::Command::new("mkfifo").arg(&pipe).status();
    assert!(status.unwrap().success());
    let large = std::fs::File::create(registry.join("large.crate")).unwrap();
    large.set_len((200 << 20) + 1).unwrap();
    rust.by_the_build(&rust.dir.join("cargo-home"));
    rust.by_the_build(&rust.dir.join("project"));
    // Links to a file and to a directory outside, and a file of someone else.
    symlink(&world.victim.file, registry.join("link.crate")).unwrap();
    std::fs::write(rust.dir.join("project/y"), "linked").unwrap();
    chown(&rust.dir.join("project/y"), rust.user);
    symlink(rust.dir.join("project/y"), registry.join("own.crate")).unwrap();
    symlink(&world.victim.dir, cache.join("linked-3")).unwrap();
    std::fs::write(registry.join("root.crate"), "root's").unwrap();

    // What an earlier request left goes.
    std::fs::create_dir_all(rust.incoming()).unwrap();
    std::fs::write(rust.incoming().join("7"), "old").unwrap();
    for entry in walk(&world.data.join("cache")) {
        chown(&entry, HUB);
    }
    world.done(rust.collect());
    let mut held: Vec<_> = walk(&rust.incoming())
        .into_iter()
        .filter(|path| path.is_file())
        .map(|path| {
            let meta = std::fs::symlink_metadata(&path).unwrap();
            assert_eq!((meta.uid(), meta.mode() & 0o7777), (HUB.uid, 0o600));
            std::fs::read_to_string(&path).unwrap()
        })
        .collect();
    held.sort();
    assert_eq!(held, ["a", "b"]);
    let meta = std::fs::metadata(rust.incoming()).unwrap();
    assert_eq!((meta.uid(), meta.mode() & 0o7777), (HUB.uid, 0o700));
    // The build's own files are as they were.
    assert_eq!(world.uid_of(&registry.join("a-1.0.0.crate")), rust.user.uid);

    // A link for a directory on the way, to one with an archive in it.
    let real = rust.dir.join("cargo-home/registry/real");
    std::fs::rename(&cache, &real).unwrap();
    symlink(&real, &cache).unwrap();
    world.refused(rust.collect(), Refused, "link");
    std::fs::remove_file(&cache).unwrap();
    std::fs::rename(&real, &cache).unwrap();

    // While the unit runs, and for a directory that is the Hub's.
    world.done(rust.start(RustPhase::Compile, None));
    world.refused(rust.collect(), Refused, "still running");
    let (other, _, _) = hub_build(world, "Cargo.lock");
    world.refused(
        Operation::CollectCrates { build_id: other },
        Refused,
        "does not belong to a user",
    );
    // A place in the cache that is a link is not written through.
    world
        .systemd
        .set_state(&build_unit(rust.build), UnitState::Exited, Some(0));
    std::fs::remove_dir_all(world.data.join("cache")).unwrap();
    symlink(&world.victim.dir, world.data.join("cache")).unwrap();
    world.refused(rust.collect(), Refused, "link");
    world.victim.assert_untouched();
}

#[test]
fn a_target_is_taken_once() {
    let rust = RustBuild::prepared();
    let (world, space) = (&rust.world, SpaceId::new());
    let (build, key, dir) = hub_build(world, "Cargo.lock");
    let target = dir.join("target");
    std::fs::create_dir(&target).unwrap();
    chown(&target, HUB);
    // Nothing is kept.
    assert_eq!(world.done(take(build, space)), NOT_MOVED);
    let kept = rust.slot(space, &a_slot());
    std::fs::create_dir_all(kept.join("release")).unwrap();
    std::fs::write(kept.join("release/a"), "a").unwrap();
    for entry in walk(&world.data.join("cache")) {
        chown(&entry, HUB);
    }
    // Another space gets nothing, and a build that was prepared neither.
    assert_eq!(world.done(take(build, SpaceId::new())), NOT_MOVED);
    world.refused(
        take(rust.build, space),
        Refused,
        "does not belong to the Hub's user",
    );
    // One with something in its place, or a link there, loses nothing.
    std::fs::write(target.join("x"), "x").unwrap();
    world.refused(take(build, space), Refused, "not an empty directory");
    std::fs::remove_dir_all(&target).unwrap();
    symlink(&world.victim.dir, &target).unwrap();
    world.refused(take(build, space), Refused, "not an empty directory");
    std::fs::remove_file(&target).unwrap();
    std::fs::create_dir(&target).unwrap();
    assert!(kept.join("release/a").exists());

    assert_eq!(world.done(take(build, space)), MOVED);
    assert!(!kept.exists());
    assert_eq!(std::fs::read(target.join("release/a")).unwrap(), b"a");
    assert_eq!(world.done(take(build, space)), NOT_MOVED);
    // `prepare_build` gives it to the build with the rest.
    world.done(Operation::PrepareBuild {
        build_id: build,
        environment_key: key,
    });
    assert_eq!(
        world.uid_of(&target.join("release/a")),
        world.uid_of(&dir),
        "the build cannot write to what it took"
    );

    // A slot that is a link, or someone else's directory, is not taken.
    let (build, _, _) = hub_build(world, "Cargo.lock");
    symlink(&world.victim.dir, &kept).unwrap();
    world.refused(take(build, space), Refused, "link");
    std::fs::remove_file(&kept).unwrap();
    std::fs::create_dir(&kept).unwrap();
    world.refused(
        take(build, space),
        Refused,
        "does not belong to the Hub's user",
    );
    world.victim.assert_untouched();
}

#[test]
fn a_slot_that_is_a_path_reaches_nothing() {
    let rust = RustBuild::prepared();
    let (world, space) = (&rust.world, SpaceId::new());
    let (build, _, _) = hub_build(world, "Cargo.lock");
    let kept = rust.slot(space, &a_slot());
    std::fs::create_dir_all(&kept).unwrap();
    for entry in walk(&world.data.join("cache")) {
        chown(&entry, HUB);
    }
    rust.compiled();
    for slot in [
        format!("../{space}/{}", a_slot()),
        "../".repeat(8),
        "..".to_owned(),
        String::new(),
        "x".repeat(64),
    ] {
        let take = Operation::TakeTarget {
            build_id: build,
            space_id: space,
            slot: slot.clone(),
        };
        world.refused(take, Invalid, "slot");
        let keep = Operation::KeepTarget {
            build_id: rust.build,
            space_id: space,
            slot,
        };
        world.refused(keep, Invalid, "slot");
    }
    let held = std::fs::read_dir(kept.parent().unwrap()).unwrap().count();
    assert_eq!(held, 1);
}

#[test]
fn a_target_comes_back_whole_and_the_hubs() {
    let rust = RustBuild::prepared();
    let (world, space) = (&rust.world, SpaceId::new());
    let target = rust.compiled();
    // A second name outside `target` keeps the build's file.
    let outside = rust.dir.join("project/also");
    std::fs::hard_link(target.join("release/deps/a.rlib"), &outside).unwrap();
    let then = std::time::UNIX_EPOCH + Duration::new(1_700_000_000, 123_456_789);
    for name in ["release/hello", "release/deps/a.rlib"] {
        let file = std::fs::File::options()
            .write(true)
            .open(target.join(name))
            .unwrap();
        file.set_modified(then).unwrap();
    }
    assert_eq!(world.done(keep(rust.build, space)), MOVED);
    assert!(!target.exists());
    let kept = rust.slot(space, &a_slot());
    for (name, mode, content) in [
        ("release/hello", 0o755, "program"),
        ("release/deps/hello-1", 0o755, "program"),
        ("release/deps/a.rlib", 0o644, "library"),
    ] {
        let meta = std::fs::metadata(kept.join(name)).unwrap();
        assert_eq!((meta.uid(), meta.gid()), (HUB.uid, HUB.gid), "{name}");
        assert_eq!((meta.mode() & 0o7777, meta.nlink()), (mode, 1), "{name}");
        assert_eq!(meta.modified().unwrap(), then, "{name}");
        assert_eq!(std::fs::read_to_string(kept.join(name)).unwrap(), content);
    }
    for entry in walk(&world.data.join("cache")) {
        assert_eq!(world.uid_of(&entry), HUB.uid, "{}", entry.display());
    }
    assert_eq!(
        std::fs::read_link(kept.join("release/link")).unwrap(),
        Path::new("/etc/shadow")
    );
    assert_eq!(world.uid_of(&outside), rust.user.uid);
    // Nobody but the Hub's user gets to any of it.
    let mode = std::fs::metadata(kept.parent().unwrap()).unwrap().mode();
    assert_eq!(mode & 0o7777, 0o700);
    // No temporary name is left.
    let names = |dir: &str| std::fs::read_dir(kept.join(dir)).unwrap().count();
    assert_eq!((names("release"), names("release/deps")), (3, 2));

    // A slot that has one keeps it, and the build's goes with the build.
    let target = rust.compiled();
    std::fs::write(target.join("release/deps/a.rlib"), "other").unwrap();
    assert_eq!(world.done(keep(rust.build, space)), NOT_MOVED);
    assert_eq!(
        std::fs::read_to_string(kept.join("release/deps/a.rlib")).unwrap(),
        "library"
    );
    world.done(Operation::RemoveBuild {
        build_id: rust.build,
        environment_key: rust.key.clone(),
    });
    assert!(!rust.dir.exists() && kept.exists());
}

#[test]
fn a_target_is_not_kept_while_the_unit_runs_or_for_another_users_build() {
    let rust = RustBuild::prepared();
    let (world, space) = (&rust.world, SpaceId::new());
    let target = rust.compiled();
    world.done(rust.start(RustPhase::Compile, Some(RustCache::Scratch)));
    world.refused(keep(rust.build, space), Refused, "still running");
    world
        .systemd
        .set_state(&build_unit(rust.build), UnitState::Exited, Some(0));
    // A build that was not prepared: its directory is the Hub's.
    let (other, _, dir) = hub_build(world, "Cargo.lock");
    std::fs::create_dir(dir.join("target")).unwrap();
    world.refused(keep(other, space), Refused, "does not belong to a user");
    // A file of another user in the tree.
    chown(
        &target.join("release/deps/a.rlib"),
        Owner {
            uid: rust.user.uid + 1,
            gid: rust.user.gid + 1,
        },
    );
    world.refused(
        keep(rust.build, space),
        Refused,
        "does not belong to the build's user",
    );
    assert!(!rust.slot(space, &a_slot()).exists());
    assert!(target.exists(), "what was refused went elsewhere");
}

#[test]
fn a_tree_that_cannot_be_handed_back_leaves_no_slot() {
    type Plant = Box<dyn Fn(&RustBuild, &Path)>;
    let plant: Vec<(&str, Plant)> = vec![
        (
            "set-user-id",
            Box::new(|rust, target| {
                std::fs::write(target.join("suid"), b"x").unwrap();
                chown(&target.join("suid"), rust.user);
                chmod(&target.join("suid"), 0o4755);
            }),
        ),
        (
            "does not belong to the build's user",
            Box::new(|rust, target| {
                std::fs::hard_link(&rust.world.victim.file, target.join("hard")).unwrap();
            }),
        ),
        (
            "pipe",
            Box::new(|_, target| {
                let pipe = target.join("pipe");
                let status = std::process::Command::new("mkfifo").arg(pipe).status();
                assert!(status.unwrap().success());
            }),
        ),
        (
            // Nothing on the disk, and a copy of it would fill the disk.
            "larger than",
            Box::new(|rust, target| {
                let file = std::fs::File::create(target.join("sparse")).unwrap();
                file.set_len(1 << 42).unwrap();
                std::fs::hard_link(target.join("sparse"), target.join("sparse-2")).unwrap();
                rust.by_the_build(target);
            }),
        ),
        (
            "deeper than",
            Box::new(|rust, target| {
                std::fs::create_dir_all(target.join("d/".repeat(130))).unwrap();
                rust.by_the_build(target);
            }),
        ),
        (
            "link",
            Box::new(|rust, target| {
                std::fs::remove_dir_all(target).unwrap();
                symlink(&rust.world.victim.dir, target).unwrap();
            }),
        ),
    ];
    for (word, plant) in plant {
        let rust = RustBuild::prepared();
        let space = SpaceId::new();
        let target = rust.compiled();
        plant(&rust, &target);
        rust.world.refused(keep(rust.build, space), Refused, word);
        let slots = rust.slot(space, "");
        assert_eq!(std::fs::read_dir(slots).unwrap().count(), 0, "{word}");
        rust.world.victim.assert_untouched();
        // The build still ends as it would have.
        rust.world.done(Operation::FinishBuild {
            build_id: rust.build,
            environment_key: rust.key.clone(),
        });
        assert!(!rust.dir.exists());
        rust.world.victim.assert_untouched();
    }
}

/// The files of a build are given to its user without the lock of the helper's
/// files: other requests go on, and none gets the same id or the environment.
#[test]
fn other_requests_go_on_while_a_build_is_prepared() {
    let world = Arc::new(World::new());
    let (build, key, dir) = hub_build(&world, "uv.lock");
    let (second, second_key, second_dir) = hub_build(&world, "uv.lock");
    let prepare = |build_id, environment_key: &str| Operation::PrepareBuild {
        build_id,
        environment_key: environment_key.to_owned(),
    };
    let seen = Arc::new(Mutex::new(0));
    // Inside the first request only.
    let hook = {
        let (seen, weak) = (Arc::clone(&seen), Arc::downgrade(&world));
        let (dir, key) = (dir.clone(), key.clone());
        let (other, same_key) = (prepare(second, &second_key), prepare(second, &key));
        move |step, helper: &Helper| {
            if step != MoveStep::BuildGiven {
                return;
            }
            let mut seen = seen.lock().unwrap();
            *seen += 1;
            if *seen > 1 {
                return;
            }
            drop(seen);
            assert!(!helper.files_locked());
            let world = weak.upgrade().unwrap();
            assert_eq!(world.uid_of(&dir), HUB.uid, "the top is given last");
            let env = world.data.join("envs").join(&key);
            assert!(
                (FIRST_ID..=LAST_ID).contains(&world.uid_of(&env)),
                "the id is not held"
            );
            world.refused(same_key.clone(), Refused, "exists already");
            world.done(other.clone());
        }
    };
    world.helper.on_move_step(hook);
    world.done(prepare(build, &key));
    assert_eq!(*seen.lock().unwrap(), 2);
    let (one, two) = (world.uid_of(&dir), world.uid_of(&second_dir));
    assert!(one != two && one != HUB.uid && two != HUB.uid);

    // The environment goes meanwhile, through a request about another build,
    // and a third build is prepared with it. One id is left, so it gets the
    // id of this one, which must not have it too.
    let (filler, filler_key, _) = hub_build(&world, "uv.lock");
    world.helper.on_move_step(|_, _| {});
    world.done(prepare(filler, &filler_key));
    let (build, key, dir) = hub_build(&world, "uv.lock");
    let (third, _, third_dir) = hub_build(&world, "uv.lock");
    let weak = Arc::downgrade(&world);
    let (remove, again) = (
        Operation::RemoveBuild {
            build_id: BuildId::new(),
            environment_key: key.clone(),
        },
        prepare(third, &key),
    );
    let once = Mutex::new(false);
    world.helper.on_move_step(move |step, _| {
        if step == MoveStep::BuildGiven && !std::mem::replace(&mut once.lock().unwrap(), true) {
            let world = weak.upgrade().unwrap();
            world.done(remove.clone());
            world.done(again.clone());
        }
    });
    world.refused(prepare(build, &key), Refused, "was removed");
    assert_eq!(world.uid_of(&dir), HUB.uid);
    assert_ne!(world.uid_of(&third_dir), HUB.uid);
    for (build_id, environment_key) in [(filler, filler_key), (third, key)] {
        world.done(Operation::RemoveBuild {
            build_id,
            environment_key,
        });
    }

    // A tree that is refused leaves neither the environment nor the id held.
    world.helper.on_move_step(|_, _| {});
    let (build, key, dir) = hub_build(&world, "uv.lock");
    std::fs::hard_link(&world.victim.file, dir.join("project/x")).unwrap();
    world.refused(prepare(build, &key), Refused, "hard link");
    assert!(!world.data.join("envs").join(&key).exists());
    assert_eq!(world.uid_of(&dir), HUB.uid);
    world.victim.assert_untouched();
}

/// The second try of a build: the Hub removes the first one's directories
/// and prepares the same build again.
#[test]
fn one_build_is_prepared_again_after_it_was_removed() {
    let rust = RustBuild::prepared();
    let world = &rust.world;
    world.done(rust.start(RustPhase::Compile, None));
    world
        .systemd
        .set_state(&build_unit(rust.build), UnitState::Failed, Some(101));
    let prepare = || Operation::PrepareBuild {
        build_id: rust.build,
        environment_key: rust.key.clone(),
    };
    world.refused(prepare(), Refused, "");
    // As the Hub discards a build.
    world.done(Operation::Stop {
        unit: build_unit(rust.build),
        grace_ms: 0,
    });
    world.done(Operation::RemoveBuild {
        build_id: rust.build,
        environment_key: rust.key.clone(),
    });
    std::fs::create_dir_all(rust.dir.join("project")).unwrap();
    std::fs::create_dir_all(rust.dir.join("home")).unwrap();
    std::fs::write(rust.dir.join("project/Cargo.lock"), "lock").unwrap();
    for entry in walk(&rust.dir) {
        chown(&entry, HUB);
    }
    world.done(prepare());
    world.done(rust.start(RustPhase::Compile, None));
    assert_eq!(world.started().len(), 2);
}

/// A copy of a large `target` holds neither the helper's lock nor the other
/// builds; the same build's next request waits for it.
#[test]
fn requests_about_one_build_wait_for_each_other() {
    let rust = RustBuild::prepared();
    let space = SpaceId::new();
    rust.compiled();
    let helper = &rust.world.helper;
    let ask = |operation: Operation| {
        let request = Request {
            version: PROTOCOL_VERSION,
            id: 1,
            operation,
        };
        let caller = Caller {
            uid: Some(HUB.uid),
            pid: Some(1),
        };
        helper.handle(&request, caller).outcome
    };
    let remove = Operation::RemoveBuild {
        build_id: rust.build,
        environment_key: rust.key.clone(),
    };
    let (kept, removed) = std::thread::scope(|scope| {
        let kept = scope.spawn(|| ask(keep(rust.build, space)));
        let removed = scope.spawn(|| ask(remove));
        (kept.join().unwrap(), removed.join().unwrap())
    });
    // In either order the whole of one comes before the other.
    assert!(matches!(removed, Outcome::Ok { .. }), "{removed:?}");
    let whole = rust.slot(space, &a_slot()).join("release/hello").exists();
    match kept {
        Outcome::Ok { reply } => assert!(reply == MOVED && whole),
        Outcome::Error { .. } => assert!(!rust.slot(space, &a_slot()).exists()),
    }
    assert!(!rust.dir.exists());
}

#[test]
fn a_registry_token_reaches_the_fetch_unit_as_a_credential_and_unknown_names_are_refused() {
    use std::os::unix::fs::PermissionsExt;
    let tools = tempfile::tempdir().unwrap();
    let good = rust_toolchain(tools.path(), "rust-1.97.0", true);
    let secrets = tempfile::tempdir().unwrap();
    let token = secrets.path().join("corp.token");
    std::fs::write(&token, "secret\n").unwrap();
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
    let world = World::with(|policy| {
        policy.interpreters.push(good.1.clone());
        policy.token_dirs_from = secrets.path().to_path_buf();
        policy.cargo_registries = vec![
            openseat_types::config::CargoRegistryConfig {
                name: "corp".into(),
                index: "sparse+https://crates.example.test/".into(),
                token_file: Some(token.clone()),
            },
            openseat_types::config::CargoRegistryConfig {
                name: "open".into(),
                index: "sparse+https://open.example.test/".into(),
                token_file: None,
            },
        ];
    });
    let (build, key, dir) = hub_build(&world, "Cargo.lock");
    world.done(Operation::PrepareBuild {
        build_id: build,
        environment_key: key.clone(),
    });
    let (_proxy_dir, _proxy) = hub_proxy(&world, build);
    let with = |names: &[&str]| {
        let mut operation = rust_start(build, &key, &dir, &good, RustPhase::Fetch);
        if let Operation::StartBuild {
            rust: Some(rust), ..
        } = &mut operation
        {
            rust.registry_credentials = names.iter().map(|n| (*n).to_owned()).collect();
        }
        operation
    };
    // A name that is not configured, and one that has no token file.
    world.refused(
        with(&["nowhere"]),
        Refused,
        "not in `repositories.cargo_registries`",
    );
    world.refused(with(&["open"]), Refused, "no `token_file`");
    // A file that anyone else can read.
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o644)).unwrap();
    world.refused(with(&["corp"]), Refused, "0600");
    assert!(world.started().is_empty());
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
    world.done(with(&["corp"]));
    let started = world.started();
    let unit = &started[0].unit;
    assert_eq!(
        unit.get("LoadCredential"),
        Some(&Value::Credentials(vec![(
            "cargo-registry-corp".into(),
            token.to_string_lossy().into_owned()
        )]))
    );
    // Both configured names lose their provider variable, named or not.
    let Some(Value::List(unset)) = unit.get("UnsetEnvironment") else {
        panic!()
    };
    assert!(
        unset
            .iter()
            .any(|n| n == "CARGO_REGISTRIES_CORP_CREDENTIAL_PROVIDER")
    );
    assert!(
        unset
            .iter()
            .any(|n| n == "CARGO_REGISTRIES_OPEN_CREDENTIAL_PROVIDER")
    );
}

#[test]
fn the_compile_step_of_a_rust_build_needs_no_proxy_and_has_no_network() {
    let tools = tempfile::tempdir().unwrap();
    let good = rust_toolchain(tools.path(), "rust-1.97.0", true);
    let world = World::with(|policy| {
        policy.interpreters.push(good.1.clone());
        policy.rust = openseat_types::config::EffectiveRustBuilds {
            timeout: openseat_types::units::Duration::from_mins(90),
            memory: ByteSize::from_gib(10),
            cpu: 3.0,
            disk: ByteSize::from_gib(5),
            concurrent: 1,
        };
    });
    let (build, key, dir) = hub_build(&world, "Cargo.lock");
    world.done(Operation::PrepareBuild {
        build_id: build,
        environment_key: key.clone(),
    });
    // No directory of the proxy: the fetch cannot start, the compile can.
    world.refused(
        rust_start(build, &key, &dir, &good, RustPhase::Fetch),
        Refused,
        "proxy's socket",
    );
    assert!(world.started().is_empty());
    world.done(rust_start(build, &key, &dir, &good, RustPhase::Compile));
    let started = world.started();
    let unit = &started[0].unit;
    assert_eq!(unit.get("PrivateNetwork"), Some(&Value::Bool(true)));
    assert!(unit.get("IPAddressAllow").is_none());
    assert_eq!(unit.get("MemoryMax"), Some(&Value::U64(10 << 30)));
    assert_eq!(unit.get("CPUQuotaPerSecUSec"), Some(&Value::U64(3_000_000)));
    assert_eq!(
        unit.get("TimeoutStartUSec"),
        Some(&Value::U64(5_400_000_000))
    );
    let Some(Value::Exec(commands)) = unit.get("ExecStartEx") else {
        panic!()
    };
    let text = format!("{commands:?}");
    assert!(!text.contains("relay"), "{text}");
    assert!(text.contains("watch-disk"));
}

#[test]
fn a_link_in_the_middle_of_a_toolchain_path_is_followed_to_the_real_directory() {
    let tools = tempfile::tempdir().unwrap();
    let real = tools.path().join("real");
    std::fs::create_dir(&real).unwrap();
    let toolchain = rust_toolchain(&real, "rust-1.97.0", true);
    // `<tools>/via/rust-1.97.0` reaches the toolchain through a link.
    symlink(&real, tools.path().join("via")).unwrap();
    let via = (
        tools.path().join("via/rust-1.97.0"),
        tools.path().join("via/rust-1.97.0/bin/cargo"),
    );
    // And a link in the middle that leads to the Hub's data directory.
    let world = World::with(|policy| {
        policy.interpreters.push(toolchain.1.clone());
        policy.interpreters.push(via.1.clone());
        symlink(policy.layout.data_dir(), tools.path().join("hub")).unwrap();
        policy
            .interpreters
            .push(tools.path().join("hub/builds/bin/cargo"));
    });
    let (build, key, dir) = hub_build(&world, "Cargo.lock");
    world.done(Operation::PrepareBuild {
        build_id: build,
        environment_key: key.clone(),
    });
    let (_proxy_dir, _proxy) = hub_proxy(&world, build);
    let hub = (
        tools.path().join("hub/builds"),
        tools.path().join("hub/builds/bin/cargo"),
    );
    world.refused(
        rust_start(build, &key, &dir, &hub, RustPhase::Fetch),
        Refused,
        "Hub's own",
    );
    assert!(world.started().is_empty());
    world.done(rust_start(build, &key, &dir, &via, RustPhase::Fetch));
}

#[test]
fn a_toolchain_directory_is_refused_unless_it_is_one_and_lies_outside_the_hubs() {
    let tools = tempfile::tempdir().unwrap();
    let bare = rust_toolchain(tools.path(), "no-rustlib", false);
    let linked_lib = rust_toolchain(tools.path(), "linked-lib", false);
    std::fs::remove_dir(linked_lib.0.join("lib")).unwrap();
    symlink("/usr/lib", linked_lib.0.join("lib")).unwrap();
    let file_rustlib = rust_toolchain(tools.path(), "file-rustlib", false);
    std::fs::write(file_rustlib.0.join("lib/rustlib"), b"").unwrap();
    let good = rust_toolchain(tools.path(), "rust-1.97.0", true);
    // Links that lead to the Hub's own directories, made once the world's
    // directories are known.
    let world_links = std::cell::RefCell::new(Vec::new());
    let world = World::with(|policy| {
        for entry in [&bare, &linked_lib, &file_rustlib, &good] {
            policy.interpreters.push(entry.1.clone());
        }
        for (name, target) in [
            ("to-data", policy.layout.data_dir().to_path_buf()),
            ("to-run", policy.layout.run_dir().to_path_buf()),
            ("to-inside-data", policy.layout.data_dir().join("builds")),
        ] {
            let link = tools.path().join(name);
            symlink(&target, &link).unwrap();
            let cargo = link.join("bin/cargo");
            policy.interpreters.push(cargo.clone());
            world_links.borrow_mut().push((link, cargo));
        }
    });
    let (build, key, dir) = hub_build(&world, "Cargo.lock");
    world.done(Operation::PrepareBuild {
        build_id: build,
        environment_key: key.clone(),
    });
    let (_proxy_dir, _proxy) = hub_proxy(&world, build);
    let start = |entry: &(PathBuf, PathBuf)| rust_start(build, &key, &dir, entry, RustPhase::Fetch);
    for (entry, word) in [
        (&bare, "lib/rustlib"),
        (&linked_lib, "lib/rustlib"),
        (&file_rustlib, "lib/rustlib"),
    ] {
        world.refused(start(entry), Refused, word);
    }
    // A link to the Hub's directories is the directory it leads to.
    for link in world_links.borrow().iter() {
        world.refused(start(link), Refused, "Hub's own");
    }
    assert!(world.started().is_empty());
    world.done(start(&good));
}

/// An Elixir toolchain beneath `parent`: `elixir`, `erlang` and `mix`, as
/// the operator lists it.
fn elixir_toolchain(parent: &Path) -> openseat_types::config::ElixirInterpreter {
    for dir in [
        "elixir/bin",
        "elixir/lib",
        "erlang/bin",
        "erlang/lib",
        "mix/archives",
        "mix/elixir",
    ] {
        std::fs::create_dir_all(parent.join(dir)).unwrap();
    }
    std::fs::write(parent.join("elixir/bin/elixir"), b"").unwrap();
    std::fs::write(parent.join("erlang/bin/erl"), b"").unwrap();
    openseat_types::config::ElixirInterpreter {
        version: "1.18.4".into(),
        path: parent.join("elixir/bin/elixir"),
        erlang: parent.join("erlang"),
        mix_home: parent.join("mix"),
    }
}

/// The request for a toolchain, by the real places the Hub finds.
fn elixir_start(
    build: BuildId,
    key: &str,
    dir: &Path,
    listed: &openseat_types::config::ElixirInterpreter,
    phase: BuildPhase,
) -> Operation {
    let real = |path: &Path| std::fs::canonicalize(path).unwrap();
    let above = |path: &Path| real(path).ancestors().nth(2).unwrap().to_path_buf();
    Operation::StartBuild {
        steps: Vec::new(),
        bundle_path: None,
        build_id: build,
        lockfile: dir.join("project/mix.lock"),
        interpreter_path: real(&listed.path),
        environment_key: key.to_owned(),
        procedure: Procedure::ElixirMix,
        proxy_port: 3128,
        rust: None,
        elixir: Some(ElixirStart {
            phase,
            elixir_dir: above(&listed.path),
            erlang_dir: above(&listed.erlang.join("bin/erl")),
            mix_home: real(&listed.mix_home),
            release: None,
            assets: None,
        }),
    }
}

fn change_elixir(mut operation: Operation, change: impl FnOnce(&mut ElixirStart)) -> Operation {
    if let Operation::StartBuild {
        elixir: Some(start),
        interpreter_path,
        ..
    } = &mut operation
    {
        change(start);
        *interpreter_path = start.elixir_dir.join("bin/elixir");
    }
    operation
}

/// A prepared Elixir build in a world whose helper lists `toolchains`.
fn elixir_build(
    toolchains: Vec<openseat_types::config::ElixirInterpreter>,
) -> (World, BuildId, String, PathBuf) {
    let world = World::with(|policy| {
        policy.elixir = toolchains;
        policy.elixir_builds = openseat_types::config::ElixirBuildsConfig {
            timeout: openseat_types::units::Duration::from_mins(20),
            memory: ByteSize::from_gib(3),
            cpu: 1.5,
            disk: ByteSize::from_gib(6),
            concurrent: 1,
        };
    });
    let (build, key, dir) = hub_build(&world, "mix.lock");
    world.done(Operation::PrepareBuild {
        build_id: build,
        environment_key: key.clone(),
    });
    (world, build, key, dir)
}

#[test]
fn an_elixir_build_takes_its_own_limits_and_its_compile_no_proxy() {
    let tools = tempfile::tempdir().unwrap();
    let listed = elixir_toolchain(tools.path());
    let (world, build, key, dir) = elixir_build(vec![listed.clone()]);
    let start = |phase| elixir_start(build, &key, &dir, &listed, phase);
    world.refused(start(BuildPhase::Fetch), Refused, "proxy's socket");
    let (_proxy_dir, _proxy) = hub_proxy(&world, build);
    world.done(start(BuildPhase::Fetch));
    // The Hub releases the first unit, and the proxy's directory goes.
    world.done(Operation::Stop {
        unit: build_unit(build),
        grace_ms: 0,
    });
    std::fs::remove_dir_all(world.run.join("b")).unwrap();
    world.done(start(BuildPhase::Compile));

    let started = world.started();
    assert_eq!(started.len(), 2);
    for started in &started {
        let unit = &started.unit;
        assert_eq!(unit.name, build_unit(build));
        assert_eq!(unit.get("MemoryMax"), Some(&Value::U64(3 << 30)));
        assert_eq!(unit.get("CPUQuotaPerSecUSec"), Some(&Value::U64(1_500_000)));
        assert_eq!(
            unit.get("TimeoutStartUSec"),
            Some(&Value::U64(1_200_000_000))
        );
        let text = format!("{:?}", unit.get("ExecStartEx"));
        assert!(text.contains(&(6u64 << 30).to_string()), "{text}");
    }
    // The first program of each command of the compile looks for the very
    // directories the helper opened; the fetch is not shown them.
    let text = |n: usize| format!("{:?}", started[n].unit.properties);
    for name in ["elixir", "erlang", "mix"] {
        let path = std::fs::canonicalize(tools.path().join(name)).unwrap();
        let argument = &mounted_list(&[&path])[0];
        assert_eq!(text(1).matches(argument.as_str()).count(), 4, "{argument}");
        assert!(!text(0).contains(path.to_str().unwrap()));
    }
}

#[test]
fn the_helper_refuses_a_toolchain_it_does_not_list() {
    let tools = tempfile::tempdir().unwrap();
    let place = |name: &str| {
        let parent = tools.path().join(name);
        std::fs::create_dir(&parent).unwrap();
        elixir_toolchain(&parent)
    };
    let (one, two, unlisted) = (place("one"), place("two"), place("unlisted"));
    let gone = openseat_types::config::ElixirInterpreter {
        path: tools.path().join("gone/bin/elixir"),
        ..place("rest")
    };
    let (world, build, key, dir) = elixir_build(vec![gone, one.clone(), two.clone()]);
    let start = |listed| elixir_start(build, &key, &dir, listed, BuildPhase::Compile);
    let word = "[[interpreters.elixir]]";
    world.refused(start(&unlisted), Refused, word);
    // Each part alone, and the parts of two entries mixed.
    for other in [&unlisted, &two] {
        let from = |start: &Operation| match start {
            Operation::StartBuild {
                elixir: Some(start),
                ..
            } => start.clone(),
            _ => unreachable!(),
        };
        let other = from(&start(other));
        let change = |change: &dyn Fn(&mut ElixirStart)| {
            world.refused(change_elixir(start(&one), change), Refused, word);
        };
        change(&|e| e.elixir_dir = other.elixir_dir.clone());
        change(&|e| e.erlang_dir = other.erlang_dir.clone());
        change(&|e| e.mix_home = other.mix_home.clone());
    }
    // A directory whose program is a listed one under a second name.
    std::fs::remove_file(&unlisted.path).unwrap();
    std::fs::hard_link(&one.path, &unlisted.path).unwrap();
    let hard = change_elixir(start(&unlisted), |e| {
        e.erlang_dir = one.erlang.canonicalize().unwrap();
        e.mix_home = one.mix_home.canonicalize().unwrap();
    });
    world.refused(hard, Refused, word);
    // By another program of the listed directory, and by a name that is
    // refused before the disk is looked at.
    let mut program = start(&one);
    if let Operation::StartBuild {
        interpreter_path, ..
    } = &mut program
    {
        interpreter_path.set_file_name("mix");
    }
    world.refused(program, Invalid, "bin/elixir");
    for name in ["--eval", "a b", "A", "a\n"] {
        world.refused(
            change_elixir(start(&one), |e| e.release = Some(name.into())),
            Invalid,
            "`release`",
        );
        world.refused(
            change_elixir(start(&one), |e| e.assets = Some(name.into())),
            Invalid,
            "`assets`",
        );
    }
    let data = world.data.join("builds");
    world.refused(
        change_elixir(start(&one), |e| e.mix_home = data.clone()),
        Invalid,
        "Hub's own",
    );
    // Not one of the interpreters of the other kinds either.
    let mut python = start_build(&world, build, &key, &dir, "mix.lock");
    if let Operation::StartBuild {
        interpreter_path, ..
    } = &mut python
    {
        *interpreter_path = std::fs::canonicalize(&one.path).unwrap();
    }
    world.refused(python, Invalid, "not a configured interpreter");
    assert!(world.started().is_empty());
    world.done(start(&two));
}

/// The configuration may name links, as `/usr/bin/elixir` is one; the
/// request names where they lead.
#[test]
fn a_linked_elixir_is_taken_at_its_real_place_only() {
    let tools = tempfile::tempdir().unwrap();
    let real = tools.path().join("real");
    std::fs::create_dir(&real).unwrap();
    let toolchain = elixir_toolchain(&real);
    let usr = tools.path().join("usr");
    std::fs::create_dir_all(usr.join("bin")).unwrap();
    symlink(&toolchain.path, usr.join("bin/elixir")).unwrap();
    symlink("../../real/erlang/bin/erl", usr.join("bin/erl")).unwrap();
    symlink(&toolchain.mix_home, usr.join("mix")).unwrap();
    let listed = openseat_types::config::ElixirInterpreter {
        version: "1.18".into(),
        path: usr.join("bin/elixir"),
        erlang: usr.clone(),
        mix_home: usr.join("mix"),
    };
    let (world, build, key, dir) = elixir_build(vec![listed.clone()]);
    let start = || elixir_start(build, &key, &dir, &listed, BuildPhase::Compile);
    // By the link's name nothing is mounted: what it leads to can change.
    for change in [
        (|e, usr| e.elixir_dir = usr) as fn(&mut ElixirStart, PathBuf),
        |e, usr| e.erlang_dir = usr,
        |e, usr| e.mix_home = usr.join("mix"),
    ] {
        world.refused(
            change_elixir(start(), |e| change(e, usr.clone())),
            Refused,
            "[[interpreters.elixir]]",
        );
    }
    assert!(world.started().is_empty());
    world.done(start());
    // The entry leads elsewhere now, and the request does not follow it.
    let earlier = start();
    let other = tools.path().join("other");
    std::fs::create_dir(&other).unwrap();
    let other = elixir_toolchain(&other);
    std::fs::remove_file(usr.join("bin/elixir")).unwrap();
    symlink(&other.path, usr.join("bin/elixir")).unwrap();
    world.refused(earlier, Refused, "[[interpreters.elixir]]");
}

#[test]
fn an_elixir_toolchain_is_one_and_lies_outside_the_hubs() {
    let tools = tempfile::tempdir().unwrap();
    let place = |name: &str| {
        let parent = tools.path().join(name);
        std::fs::create_dir(&parent).unwrap();
        elixir_toolchain(&parent)
    };
    // A home with a program in `~/bin` is no installation.
    let bare = place("bare");
    std::fs::remove_dir(tools.path().join("bare/elixir/lib")).unwrap();
    let no_erlang = place("no-erlang");
    std::fs::remove_dir(tools.path().join("no-erlang/erlang/lib")).unwrap();
    let linked = place("linked");
    std::fs::remove_dir(tools.path().join("linked/mix/archives")).unwrap();
    symlink("/etc", tools.path().join("linked/mix/archives")).unwrap();
    let good = place("good");
    let keys = tools.path().join("keys");
    std::fs::create_dir(&keys).unwrap();
    let in_keys = elixir_toolchain(&keys);
    let list = vec![
        bare.clone(),
        no_erlang.clone(),
        linked.clone(),
        in_keys.clone(),
        good.clone(),
    ];
    let world = World::with(|policy| {
        policy.elixir = list;
        policy.keys_dir = keys.clone();
    });
    let (build, key, dir) = hub_build(&world, "mix.lock");
    world.done(Operation::PrepareBuild {
        build_id: build,
        environment_key: key.clone(),
    });
    let start = |listed| elixir_start(build, &key, &dir, listed, BuildPhase::Compile);
    for (listed, word) in [
        (&bare, "has no directory `lib`, or it is a link"),
        (&no_erlang, "has no directory `lib`, or it is a link"),
        (&linked, "has no directory `archives`, or it is a link"),
        (&in_keys, "Hub's own"),
    ] {
        world.refused(start(listed), Refused, word);
    }
    assert!(world.started().is_empty());
    world.done(start(&good));
}

fn start_build(world: &World, build: BuildId, key: &str, dir: &Path, lockfile: &str) -> Operation {
    let _ = world;
    Operation::StartBuild {
        steps: Vec::new(),
        bundle_path: None,
        build_id: build,
        lockfile: dir.join("project").join(lockfile),
        interpreter_path: INTERPRETER.into(),
        environment_key: key.to_owned(),
        procedure: Procedure::PythonUvLock,
        proxy_port: 3128,
        rust: None,
        elixir: None,
    }
}

#[test]
fn a_build_runs_as_its_own_user_and_its_environment_is_handed_over_read_only() {
    let world = World::new();
    let (build, key, dir) = hub_build(&world, "uv.lock");
    let env = world.data.join("envs").join(&key);
    let ids = || Operation::PrepareBuild {
        build_id: build,
        environment_key: key.clone(),
    };

    // Before it is prepared, a build cannot start.
    world.refused(
        start_build(&world, build, &key, &dir, "uv.lock"),
        Refused,
        "prepare_build",
    );

    world.done(ids());
    let user = world.uid_of(&dir);
    assert!((FIRST_ID..=LAST_ID).contains(&user));
    for path in [dir.join("project/uv.lock"), dir.join("cache"), env.clone()] {
        assert_eq!(world.uid_of(&path), user, "{}", path.display());
    }
    // Prepared once only.
    world.refused(ids(), Refused, "");

    // The lockfile is the procedure's own, and nothing else.
    for lockfile in ["pylock.toml", "../../../hub.db", "uv.lock/x"] {
        world.refused(
            start_build(&world, build, &key, &dir, lockfile),
            Invalid,
            "lockfile",
        );
    }
    // A build's only way out is the socket of its proxy. Without the
    // directory the Hub makes for it, nothing starts.
    let start = || start_build(&world, build, &key, &dir, "uv.lock");
    world.refused(start(), Refused, "proxy's socket");
    let proxy_dir = world.run.join("b").join(build.to_string());
    std::fs::create_dir_all(world.run.join("b")).unwrap();
    chown(&world.run.join("b"), HUB);
    // A link where the directory should be: refused, and what it points
    // at is not given to the build.
    symlink(&world.victim.dir, &proxy_dir).unwrap();
    assert!(matches!(world.call(start()), Outcome::Error { .. }));
    world.victim.assert_untouched();
    std::fs::remove_file(&proxy_dir).unwrap();
    // A directory that is not the Hub's.
    std::fs::create_dir(&proxy_dir).unwrap();
    world.refused(start(), Refused, "does not belong to the Hub's user");
    chown(&proxy_dir, HUB);
    // No socket in it; then a file; then a link to a file outside.
    world.refused(start(), NotFound, "no socket");
    std::fs::write(proxy_dir.join("p"), b"").unwrap();
    chown(&proxy_dir.join("p"), HUB);
    world.refused(start(), Refused, "is not a socket");
    std::fs::remove_file(proxy_dir.join("p")).unwrap();
    symlink(&world.victim.file, proxy_dir.join("p")).unwrap();
    world.refused(start(), Refused, "is not a socket");
    world.victim.assert_untouched();
    std::fs::remove_file(proxy_dir.join("p")).unwrap();
    // A socket of someone else is not the Hub's proxy.
    let foreign = std::os::unix::net::UnixListener::bind(proxy_dir.join("p")).unwrap();
    world.refused(start(), Refused, "is not a socket of the Hub's user");
    drop(foreign);
    std::fs::remove_dir_all(&proxy_dir).unwrap();
    assert!(world.started().is_empty(), "a refused build started");

    let (proxy_dir, _proxy) = hub_proxy(&world, build);
    world.done(start());
    let started = world.started();
    let unit = &started[0].unit;
    assert_eq!(unit.name, build_unit(build));
    assert_eq!(unit.get("User"), Some(&Value::Str(user.to_string())));
    // The build's user may enter the directory and change nothing in it;
    // the socket itself is left as the Hub made it.
    let shared = std::fs::metadata(&proxy_dir).unwrap();
    assert_eq!(
        (shared.uid(), shared.gid(), shared.mode() & 0o7777),
        (HUB.uid, user, 0o750)
    );
    let socket = std::fs::symlink_metadata(proxy_dir.join("p")).unwrap();
    assert_eq!(
        (socket.uid(), socket.gid(), socket.mode() & 0o7777),
        (HUB.uid, HUB.gid, 0o666)
    );
    // No network but a namespace of its own, and every command under
    // the relay to that socket.
    assert_eq!(unit.get("PrivateNetwork"), Some(&Value::Bool(true)));
    let Some(Value::Exec(commands)) = unit.get("ExecStartEx") else {
        panic!()
    };
    // Every command is first told which directories it must find mounted:
    // the three the helper opened, by their real numbers.
    let must_find = mounted_list(&[&dir, &env, &proxy_dir]);
    for command in commands {
        assert_eq!(command.argv[1], "mounted");
        assert_eq!(command.argv[2..5], must_find);
        assert_eq!(command.argv[5..8], ["--", "relay", "3128"]);
        assert_eq!(command.argv[8], proxy_dir.join("p").to_string_lossy());
    }
    // They stay open in the helper while the build may run.
    assert_eq!(world.helper.held_units(), 1);
    let Some(Value::Binds(binds)) = unit.get("BindReadOnlyPaths") else {
        panic!()
    };
    assert!(
        binds
            .iter()
            .any(|b| b.source == proxy_dir.to_string_lossy()),
        "the build does not see its proxy's socket"
    );
    assert!(
        !binds.iter().any(|b| Path::new(&b.source) == world.run),
        "the build sees the whole runtime directory"
    );
    // Limits are `[builds]`, which the request cannot name.
    assert_eq!(unit.get("CPUQuotaPerSecUSec"), Some(&Value::U64(2_000_000)));
    assert_eq!(unit.get("MemoryMax"), Some(&Value::U64(4 << 30)));
    assert_eq!(unit.get("TimeoutStartUSec"), Some(&Value::U64(600_000_000)));
    assert_eq!(started[0].environment, None);

    let finish = || Operation::FinishBuild {
        build_id: build,
        environment_key: key.clone(),
    };
    // While the build runs, nothing is handed over or removed.
    world.refused(finish(), Refused, "still running");
    world.refused(
        Operation::RemoveBuild {
            build_id: build,
            environment_key: key.clone(),
        },
        Refused,
        "still running",
    );
    assert_eq!(world.uid_of(&env), user);
    assert_eq!(
        world.helper.held_units(),
        1,
        "a running build's directories were let go"
    );

    // The build wrote an environment, with a link as environments have.
    std::fs::create_dir(env.join("bin")).unwrap();
    std::fs::write(env.join("bin/tool"), b"#!/bin/sh\n").unwrap();
    chmod(&env.join("bin/tool"), 0o755);
    symlink(&world.victim.file, env.join("bin/python")).unwrap();
    for path in ["bin", "bin/tool", "bin/python"] {
        chown(
            &env.join(path),
            Owner {
                uid: user,
                gid: user,
            },
        );
    }
    world
        .systemd
        .set_state(&build_unit(build), UnitState::Exited, Some(0));
    world.done(finish());
    assert!(!dir.exists());
    assert_eq!(
        world.helper.held_units(),
        0,
        "an ended build's directories are kept open"
    );
    for (path, mode) in [("", 0o555), ("bin", 0o555), ("bin/tool", 0o555)] {
        let meta = std::fs::metadata(env.join(path)).unwrap();
        assert_eq!((meta.uid(), meta.gid()), (HUB.uid, HUB.gid), "{path}");
        assert_eq!(meta.mode() & 0o7777, mode, "{path}");
    }
    world.victim.assert_untouched();

    // A finished environment is never given to a build again, and a
    // build's removal does not take it.
    let (second, _, _) = hub_build(&world, "uv.lock");
    world.refused(
        Operation::PrepareBuild {
            build_id: second,
            environment_key: key.clone(),
        },
        Refused,
        "exists already",
    );
    world.done(Operation::RemoveBuild {
        build_id: second,
        environment_key: key.clone(),
    });
    assert_eq!(world.uid_of(&env), HUB.uid);
    assert!(env.join("bin/tool").exists());
}

#[test]
fn an_environment_with_planted_files_is_not_handed_over() {
    let plant: Vec<(&str, Plant)> = vec![
        (
            "set-user-id",
            Box::new(|_, env, user| {
                std::fs::write(env.join("suid"), b"x").unwrap();
                chown(&env.join("suid"), user);
                chmod(&env.join("suid"), 0o4755);
            }),
        ),
        (
            "hard link",
            Box::new(|world, env, _| {
                std::fs::hard_link(&world.victim.file, env.join("hard")).unwrap();
            }),
        ),
        (
            "pipe",
            Box::new(|_, env, _| {
                let status = std::process::Command::new("mkfifo")
                    .arg(env.join("pipe"))
                    .status()
                    .unwrap();
                assert!(status.success());
            }),
        ),
    ];
    for (word, plant) in plant {
        let world = World::new();
        let (build, key, dir) = hub_build(&world, "uv.lock");
        let env = world.data.join("envs").join(&key);
        world.done(Operation::PrepareBuild {
            build_id: build,
            environment_key: key.clone(),
        });
        let user = world.uid_of(&env);
        std::fs::create_dir(env.join("lib")).unwrap();
        chown(
            &env.join("lib"),
            Owner {
                uid: user,
                gid: user,
            },
        );
        plant(
            &world,
            &env.join("lib"),
            Owner {
                uid: user,
                gid: user,
            },
        );
        world.refused(
            Operation::FinishBuild {
                build_id: build,
                environment_key: key.clone(),
            },
            Refused,
            word,
        );
        // The refused environment is gone, not left half handed over.
        assert!(!env.exists(), "{word}");
        assert!(!dir.exists(), "{word}");
        world.victim.assert_untouched();
        assert_eq!(std::fs::metadata(&world.victim.file).unwrap().nlink(), 1);
    }
}

#[test]
fn a_build_directory_with_a_hard_link_to_an_outside_file_is_not_given_to_a_build() {
    let world = World::new();
    let (build, key, dir) = hub_build(&world, "uv.lock");
    std::fs::hard_link(&world.victim.file, dir.join("project/hard")).unwrap();
    world.refused(
        Operation::PrepareBuild {
            build_id: build,
            environment_key: key.clone(),
        },
        Refused,
        "hard link",
    );
    std::fs::remove_file(dir.join("project/hard")).unwrap();
    world.victim.assert_untouched();
    assert!(!world.data.join("envs").join(&key).exists());

    // A build directory that is a link, and one the Hub does not own.
    let (linked, key, dir) = hub_build(&world, "uv.lock");
    std::fs::remove_dir_all(&dir).unwrap();
    symlink(&world.victim.dir, &dir).unwrap();
    for operation in [
        Operation::PrepareBuild {
            build_id: linked,
            environment_key: key.clone(),
        },
        Operation::FinishBuild {
            build_id: linked,
            environment_key: key.clone(),
        },
    ] {
        world.refused(operation, Refused, "link");
    }
    world.refused(
        start_build(&world, linked, &key, &dir, "uv.lock"),
        Refused,
        "link",
    );
    // Removing it removes the link, and nothing behind it.
    world.done(Operation::RemoveBuild {
        build_id: linked,
        environment_key: key,
    });
    assert!(std::fs::symlink_metadata(&dir).is_err());
    world.victim.assert_untouched();
    assert!(world.started().is_empty());
}

#[test]
fn an_instance_cannot_start_from_an_environment_that_is_still_being_built() {
    let world = World::new();
    let instance = Instance::new(&world);
    let (build, key, _) = hub_build(&world, "uv.lock");
    world.done(Operation::PrepareBuild {
        build_id: build,
        environment_key: key.clone(),
    });
    let unfinished = world.data.join("envs").join(&key);
    world.refused(
        instance.with(|s| *s.env = unfinished.clone()),
        Refused,
        "not finished",
    );
    assert!(world.started().is_empty());
    // An unfinished environment goes with its build.
    world.done(Operation::RemoveBuild {
        build_id: build,
        environment_key: key,
    });
    assert!(!unfinished.exists());
}

#[test]
fn a_start_that_systemd_refuses_is_reported_and_logged_as_failed() {
    let world = World::new();
    let instance = Instance::new(&world);
    world.systemd.fail_next_start("unit properties are invalid");
    let outcome = world.call(instance.start());
    assert_eq!(
        outcome,
        Outcome::Error {
            code: HelperErrorCode::Failed,
            message: "unit properties are invalid".into()
        }
    );
    assert_eq!(world.events(Event::Failed).len(), 1);
    // The same instance id cannot be started twice.
    world.done(instance.start());
    let outcome = world.call(instance.start());
    assert!(matches!(
        outcome,
        Outcome::Error {
            code: HelperErrorCode::Failed,
            ..
        }
    ));
}

fn allow(instance: &Instance) -> Operation {
    let mut operation = instance.start();
    let Operation::StartInstance { network, .. } = &mut operation else {
        unreachable!()
    };
    *network = Network::Allow;
    operation
}

fn network_unit_of(instance: &Instance) -> String {
    format!("openseat-n-i-{}.service", instance.id)
}

#[test]
fn an_instance_with_network_access_gets_its_own_namespace_before_it_starts() {
    let world = World::new();
    let instance = Instance::new(&world);
    let unit = instance_unit(&instance.id);
    let network = network_unit_of(&instance);
    world.done(allow(&instance));

    // The network unit first, then the instance, which joins exactly the
    // namespace that unit made and ends with it.
    let started = world.started();
    assert_eq!(
        started
            .iter()
            .map(|s| s.unit.name.clone())
            .collect::<Vec<_>>(),
        [network.clone(), unit.clone()]
    );
    let netns = world.helper.policy().host.netns_dir.clone();
    let path = netns.join(format!("i-{}", instance.id));
    assert_eq!(
        started[1].unit.get("NetworkNamespacePath"),
        Some(&Value::Str(path.to_string_lossy().into_owned()))
    );
    assert_eq!(
        started[1].unit.get("BindsTo"),
        Some(&Value::List(vec![network.clone()]))
    );
    assert_eq!(started[1].unit.get("PrivateNetwork"), None);
    let Some(Value::Exec(before)) = started[0].unit.get("ExecStartPreEx") else {
        panic!()
    };
    assert_eq!(before[2].argv[1], format!("--net={}", path.display()));
    // Nothing of the request is in the network unit: not the command,
    // not the secret.
    let text = format!("{:?}", started[0].unit);
    assert!(
        !text.contains(SECRET) && !text.contains("main.py"),
        "{text}"
    );
    // The directory of the namespaces is root's, with the resolver file
    // instances are shown.
    let meta = std::fs::metadata(&netns).unwrap();
    assert_eq!((meta.uid(), meta.mode() & 0o7777), (0, 0o755));
    assert!(netns.join("resolv.conf").is_file());

    // The Hub lists and stops instances; network units are not its own.
    let Reply::Units { units } = world.done(Operation::List) else {
        panic!()
    };
    assert_eq!(
        units.iter().map(|u| u.unit.as_str()).collect::<Vec<_>>(),
        [unit.as_str()]
    );
    for operation in [
        Operation::Stop {
            unit: network.clone(),
            grace_ms: 0,
        },
        Operation::UnitStatus {
            unit: network.clone(),
        },
    ] {
        world.refused(operation, Invalid, "not one of the Hub's");
    }

    // A second start of the same instance is refused and touches nothing.
    let calls = world.systemd.calls().len();
    world.refused(allow(&instance), Refused, "exists already");
    assert_eq!(world.systemd.calls().len(), calls);

    // Stopping the instance stops its network.
    world.done(Operation::Stop {
        unit: unit.clone(),
        grace_ms: 0,
    });
    assert!(
        world.systemd.units().is_empty(),
        "{:?}",
        world.systemd.units()
    );
    let calls = world.systemd.calls();
    let at = |call: &Call| calls.iter().position(|c| c == call).unwrap();
    assert!(at(&Call::Stop(unit)) < at(&Call::Stop(network)));
}

#[test]
fn a_network_is_not_left_behind_when_its_instance_does_not_start() {
    let world = World::new();
    let instance = Instance::new(&world);
    // The network unit starts; the instance's unit does not.
    world.done(allow(&instance));
    world.done(Operation::Stop {
        unit: instance_unit(&instance.id),
        grace_ms: 0,
    });
    let again = Instance::in_space(&world, instance.space, instance.data_dir.clone());
    let network = network_unit_of(&again);
    // The fake fails the next start, which is the network unit's: then
    // nothing of the instance is started at all.
    world.systemd.fail_next_start("no default route");
    let before = world.started().len();
    match world.call(allow(&again)) {
        Outcome::Error { code, message } => {
            assert_eq!(code, HelperErrorCode::Failed);
            assert!(message.contains("no default route"), "{message}");
            assert!(message.contains("passt"), "{message}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(world.started().len(), before);
    assert!(world.systemd.units().is_empty());

    let _ = network;

    // The network unit starts and the instance's unit does not: the
    // network is stopped again.
    let third = Instance::in_space(&world, instance.space, instance.data_dir.clone());
    world
        .systemd
        .fail_start_of(&instance_unit(&third.id), "the sandbox cannot be made");
    match world.call(allow(&third)) {
        Outcome::Error { code, message } => {
            assert_eq!(code, HelperErrorCode::Failed);
            assert!(message.contains("the sandbox cannot be made"), "{message}");
        }
        other => panic!("{other:?}"),
    }
    let calls = world.systemd.calls();
    let network = network_unit_of(&third);
    let started = calls
        .iter()
        .position(|c| *c == Call::Start(network.clone()))
        .expect("the network was made first");
    let stopped = calls
        .iter()
        .position(|c| *c == Call::Stop(network.clone()))
        .expect("the network was stopped again");
    assert!(started < stopped);
    assert!(
        world.systemd.units().is_empty(),
        "{:?}",
        world.systemd.units()
    );

    // A request that is refused before any unit starts makes no network.
    let fourth = Instance::in_space(&world, instance.space, instance.data_dir.clone());
    std::fs::remove_file(fourth.run_dir.join("env")).unwrap();
    assert!(matches!(world.call(allow(&fourth)), Outcome::Error { .. }));
    assert!(
        !world
            .systemd
            .calls()
            .contains(&Call::Start(network_unit_of(&fourth))),
        "a network was made for an instance that was refused"
    );
}

#[test]
fn without_pasta_an_instance_with_network_access_is_refused_and_one_without_starts() {
    let world = World::with(|policy| policy.host.pasta = "/nonexistent/pasta".into());
    let instance = Instance::new(&world);
    match world.call(allow(&instance)) {
        Outcome::Error { code, message } => {
            assert_eq!(code, HelperErrorCode::Failed);
            assert!(
                message.contains("install the package `passt`"),
                "the operator is not told what to install: {message}"
            );
        }
        other => panic!("{other:?}"),
    }
    // Never the host's network instead.
    assert!(world.started().is_empty());
    world.done(instance.start());
    assert_eq!(
        world.started()[0].unit.get("PrivateNetwork"),
        Some(&Value::Bool(true))
    );
}

#[test]
fn a_starting_helper_stops_the_networks_whose_instances_are_gone_and_no_others() {
    let world = World::new();
    let kept = Instance::new(&world);
    let gone = Instance::in_space(&world, kept.space, kept.data_dir.clone());
    world.done(allow(&kept));
    world.done(allow(&gone));
    // The instance's unit vanishes behind the helper's back.
    world
        .systemd
        .reset_failed(&instance_unit(&gone.id))
        .unwrap();
    // A network unit of another helper (another directory), and a unit
    // that only looks like one.
    let foreign = "openseat-n-i-zzzzzzzzzzzz.service";
    for name in [foreign, "openseat-n-not a unit.service"] {
        world.systemd.insert(
            UnitInfo {
                unit: name.to_owned(),
                state: UnitState::Active,
                exit_code: None,
                signal: None,
                oom_killed: false,
            },
            None,
        );
    }
    assert_eq!(world.helper.sweep_networks(), 1);
    let mut left = world.systemd.units();
    left.sort();
    let mut expected = vec![
        instance_unit(&kept.id),
        network_unit_of(&kept),
        foreign.to_owned(),
        "openseat-n-not a unit.service".to_owned(),
    ];
    expected.sort();
    assert_eq!(left, expected);
    // Again: nothing more to do.
    assert_eq!(world.helper.sweep_networks(), 0);
}

#[test]
fn a_namespace_its_network_unit_left_behind_is_removed_and_no_other_file_is() {
    let world = World::new();
    let running = Instance::new(&world);
    let ended = Instance::in_space(&world, running.space, running.data_dir.clone());
    world.done(allow(&running));
    world.done(allow(&ended));
    let netns = world.helper.policy().host.netns_dir.clone();
    let file = |instance: &Instance| netns.join(format!("i-{}", instance.id));
    // What the real network units make.
    std::fs::write(file(&running), "").unwrap();
    std::fs::write(file(&ended), "").unwrap();

    // The network unit of one ends without removing its namespace (its
    // commands for that never ran), and systemd forgets it.
    world
        .systemd
        .reset_failed(&network_unit_of(&ended))
        .unwrap();
    world.done(Operation::Stop {
        unit: instance_unit(&ended.id),
        grace_ms: 0,
    });
    assert!(!file(&ended).exists(), "the namespace was left");
    // By a unit of the network unit's name, in which nothing of a
    // request is.
    let started = world.started();
    let removal = &started.last().unwrap().unit;
    assert_eq!(removal.name, network_unit_of(&ended));
    assert_eq!(
        removal.get("Description"),
        Some(&Value::Str(format!(
            "True Open Seat removal of the network namespace {}",
            file(&ended).display()
        )))
    );
    let text = format!("{removal:?}");
    assert!(
        !text.contains(SECRET) && !text.contains("main.py"),
        "{text}"
    );
    assert!(
        world
            .records
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.message.contains("which its unit had left behind")),
        "the log does not say that a namespace was left"
    );
    // The namespace of the running instance is not touched.
    assert!(file(&running).exists());

    // What a starting helper finds: a namespace without any unit, the
    // running instance's, the resolver file, and names that are not the
    // helper's. Only the first goes.
    let orphan = netns.join("i-orphan000000");
    std::fs::write(&orphan, "").unwrap();
    for other in ["n-i-abc", "Upper", "with space", ".hidden"] {
        std::fs::write(netns.join(other), "").unwrap();
    }
    let starts = world.started().len();
    assert_eq!(world.helper.sweep_networks(), 1);
    assert!(!orphan.exists());
    // One unit was started for it, and none for any other name.
    assert_eq!(world.started().len(), starts + 1);
    for kept in ["resolv.conf", "n-i-abc", "Upper", "with space", ".hidden"] {
        assert!(netns.join(kept).exists(), "{kept} was removed");
    }
    assert!(file(&running).exists());
    assert_eq!(world.helper.sweep_networks(), 0);
}

// ---------------------------------------------------------------------
// The probe, with probe units that the test plays.

/// Everything the unit of `role` prints when it makes all its attempts
/// and each is refused.
fn all_refused(role: &str, uid: u32) -> String {
    let mut text = format!("uid {uid}\n");
    for (of, name, ..) in openseat_helper::probe::EXPECTED {
        if of.name() == role {
            text.push_str(&format!(
                "check {name} refused the test's unit was refused\n"
            ));
        }
    }
    text.push_str("done\n");
    text
}

/// A unit that makes every attempt. The first unit and the build stay,
/// as the real ones do; the others end.
fn plays_well(role: &str, uid: u32) -> Played {
    let output = all_refused(role, uid);
    if matches!(role, "first" | "build") {
        Played::Stays(output.replace("done\n", "ready\n"))
    } else {
        Played::Ended(output)
    }
}

/// A world for the probe: users for five probe units, and no `pasta`, so
/// that the probe needs no network and its network checks are, on every
/// machine, not attempted.
fn probe_world(play: impl FnMut(&str, u32, u32) -> Played + Send + 'static) -> World {
    let world = World::with(|policy| {
        policy.uid_range = (FIRST_ID, FIRST_ID + 15);
        policy.host.pasta = "/nonexistent/pasta".into();
    });
    *world.script.lock().unwrap() = Some(Box::new(play));
    world
}

fn probe(world: &World) -> Vec<openseat_types::helper_protocol::ProbeCheck> {
    match world.done(Operation::Probe {}) {
        Reply::Probes { checks } => checks,
        other => panic!("a probe answers with its checks: {other:?}"),
    }
}

/// The checks of the instances' network. Without `pasta` none is made.
const NETWORK_CHECKS: [&str; 7] = [
    "connect-loopback",
    "connect-host-address",
    "listen-tcp",
    "abstract-socket-host",
    "abstract-socket-from-host",
    "peer-abstract-socket",
    "peer-tcp-port",
];

fn checks_of_role<'a>(
    checks: &'a [openseat_types::helper_protocol::ProbeCheck],
    role: &str,
) -> Vec<&'a openseat_types::helper_protocol::ProbeCheck> {
    let names: Vec<&str> = openseat_helper::probe::EXPECTED
        .iter()
        .filter(|(of, ..)| of.name() == role)
        .map(|(_, name, ..)| *name)
        .filter(|name| !NETWORK_CHECKS.contains(name))
        .collect();
    let found: Vec<_> = checks
        .iter()
        .filter(|c| names.contains(&c.name.as_str()))
        .collect();
    assert_eq!(
        found.len(),
        names.len(),
        "every check of `{role}` is reported"
    );
    found
}

#[test]
fn a_probe_unit_that_did_not_get_to_its_attempts_is_started_again_and_then_counts() {
    use openseat_types::helper_protocol::ProbeOutcome;
    // The unit of the memory attempt ends at once the first time, as a
    // unit does that a busy machine cut short. The second time it runs.
    let world = probe_world(|role, before, uid| match (role, before) {
        ("memory", 0) => Played::Ended(String::new()),
        _ => plays_well(role, uid),
    });
    let checks = probe(&world);
    let starts = world.probe_starts.lock().unwrap().clone();
    assert_eq!(starts["memory"], 2, "{starts:?}");
    for role in ["first", "second", "denied", "build"] {
        assert_eq!(starts[role], 1, "a unit that made its attempts runs once");
    }
    for role in ["first", "second", "denied", "memory", "build"] {
        for check in checks_of_role(&checks, role) {
            assert_eq!(
                check.outcome,
                ProbeOutcome::Refused,
                "`{}`: {}",
                check.name,
                check.detail
            );
        }
    }
    // What the missing `pasta` kept from being tried is said to be not
    // attempted, however the units answered.
    for name in NETWORK_CHECKS {
        let check = checks.iter().find(|c| c.name == name).unwrap();
        assert_eq!(check.outcome, ProbeOutcome::NotAttempted, "{name}");
        assert!(
            check.detail.starts_with("not attempted: "),
            "{}",
            check.detail
        );
        assert!(check.detail.contains("pasta"), "{}", check.detail);
    }
    // Nothing of the probe is left: no unit, no directory, no account.
    assert_eq!(world.systemd.units(), Vec::<String>::new());
    assert_eq!(
        std::fs::read_dir(world.data.join("probes"))
            .unwrap()
            .count(),
        0
    );
    assert_eq!(std::fs::read_dir(world.run.join("p")).unwrap().count(), 0);
    world.victim.assert_untouched();
}

/// What `pasta` wrote to the journal on Ubuntu 26.04, where its AppArmor
/// profile does not let it open the namespace.
const PASTA_REFUSED: &str =
    "Couldn't open network namespace /run/openseat-netns/p-0: Permission denied";

/// A probe whose network units fail as `at_start` says, with `pasta`'s
/// line of Ubuntu 26.04 in their journal. The units bound to them end
/// without printing anything, as systemd stops them with their network.
fn probe_with_failing_network(at_start: bool) -> World {
    let world = World::with(|policy| policy.uid_range = (FIRST_ID, FIRST_ID + 15));
    world
        .systemd
        .fail_networks(openseat_helper::systemd::fake::NetworkFails {
            at_start,
            journal: vec![
                "umount: /run/openseat-netns/p-0: not mounted.".to_owned(),
                PASTA_REFUSED.to_owned(),
            ],
        });
    *world.script.lock().unwrap() = Some(Box::new(|role: &str, _, uid| match role {
        "first" | "second" => Played::Ended(String::new()),
        _ => plays_well(role, uid),
    }));
    world
}

/// What the probe says of the checks of the units with a network, when
/// that network could not be made: the namespace, `pasta`'s own line, and
/// the same in the helper's log.
fn assert_network_failure_said(
    world: &World,
    checks: &[openseat_types::helper_protocol::ProbeCheck],
    how: &str,
) {
    use openseat_types::helper_protocol::ProbeOutcome;
    for role in ["first", "second"] {
        for check in checks_of_role(checks, role) {
            assert_eq!(check.outcome, ProbeOutcome::NotAttempted, "{}", check.name);
            for wanted in [
                "the network namespace of `openseat-p-",
                "could not be made: ",
                how,
                &format!("pasta said: \"{PASTA_REFUSED}\""),
            ] {
                assert!(
                    check.detail.contains(wanted),
                    "`{wanted}`: {}",
                    check.detail
                );
            }
            // What the commands that make the namespace said is not
            // pasta's.
            assert!(!check.detail.contains("umount"), "{}", check.detail);
        }
    }
    let logged = world.events(Event::Failed);
    assert!(
        logged.iter().any(|r| {
            r.subject
                .as_deref()
                .is_some_and(|s| s.starts_with("openseat-n-p-"))
                && r.message.contains(PASTA_REFUSED)
        }),
        "{logged:?}"
    );
    // The units without a network made their attempts.
    for check in checks_of_role(checks, "denied") {
        assert_eq!(check.outcome, ProbeOutcome::Refused, "{}", check.name);
    }
}

#[test]
fn a_network_unit_that_fails_at_start_is_named_with_what_pasta_said() {
    let world = probe_with_failing_network(true);
    let checks = probe(&world);
    assert_network_failure_said(&world, &checks, "did not start");
    // Nothing of the probe is left, and no network unit.
    assert_eq!(world.systemd.units(), Vec::<String>::new());
}

#[test]
fn a_network_unit_that_fails_after_it_started_is_named_with_what_pasta_said() {
    // As seen on Ubuntu 26.04: the probe unit started, and ended with its
    // network before it made its attempts.
    let world = probe_with_failing_network(false);
    let checks = probe(&world);
    assert_network_failure_said(&world, &checks, "ended with status 1");
    assert!(
        !checks.iter().any(|c| c.detail.contains("ran out of time")),
        "the cause is known and named"
    );
    assert_eq!(world.systemd.units(), Vec::<String>::new());
}

#[test]
fn attempts_a_probe_unit_never_made_are_not_attempted_and_never_refused() {
    use openseat_types::helper_protocol::ProbeOutcome;
    let world = probe_world(|role, _, uid| match role {
        // Ends before it prints anything, every time.
        "denied" => Played::Ended(String::new()),
        // Gets to one attempt of seven, every time.
        "second" => Played::Ended(format!(
            "uid {uid}\ncheck peer-processes refused only its own\n"
        )),
        // Cannot be started at all.
        "build" => Played::NotStarted,
        _ => plays_well(role, uid),
    });
    let checks = probe(&world);
    let starts = world.probe_starts.lock().unwrap().clone();
    // A small, fixed number of further starts, then the helper answers.
    for role in ["denied", "second", "build"] {
        assert_eq!(starts[role], 3, "{starts:?}");
    }
    assert_eq!((starts["first"], starts["memory"]), (1, 1), "{starts:?}");

    for check in checks_of_role(&checks, "denied") {
        assert_eq!(check.outcome, ProbeOutcome::NotAttempted, "{}", check.name);
        assert!(
            check
                .detail
                .contains("ended, or ran out of time, before it made this attempt"),
            "{}",
            check.detail
        );
    }
    for check in checks_of_role(&checks, "second") {
        let expected = if check.name == "peer-processes" {
            ProbeOutcome::Refused
        } else {
            ProbeOutcome::NotAttempted
        };
        assert_eq!(check.outcome, expected, "{}", check.name);
    }
    for check in checks_of_role(&checks, "build") {
        assert_eq!(check.outcome, ProbeOutcome::NotAttempted, "{}", check.name);
        assert!(check.detail.contains("did not run"), "{}", check.detail);
    }
    // The build's user was never seen, so it was compared with nobody's.
    let users = checks
        .iter()
        .find(|c| c.name == "build-distinct-user")
        .unwrap();
    assert_eq!(
        users.outcome,
        ProbeOutcome::NotAttempted,
        "{}",
        users.detail
    );
    // Nor was a control group of a unit that never ran looked at.
    let group = checks
        .iter()
        .find(|c| c.name == "build-own-control-group")
        .unwrap();
    assert_eq!(
        group.outcome,
        ProbeOutcome::NotAttempted,
        "{}",
        group.detail
    );

    // The helper's own log does not call the host fit, and names what
    // was not attempted apart from what succeeded.
    let done = world.events(Event::Done);
    let summary = &done
        .iter()
        .find(|r| r.operation == Some("probe"))
        .expect("the probe's result is in the log")
        .message;
    assert!(summary.starts_with("WARNING: NOT FIT"), "{summary}");
    assert!(
        summary.contains("not attempted, so nothing is known"),
        "{summary}"
    );
    assert!(!summary.contains("not refused or not judged"), "{summary}");
    assert_eq!(world.systemd.units(), Vec::<String>::new());
}

#[test]
fn an_action_that_succeeded_at_one_start_stays_allowed_when_the_unit_is_started_again() {
    use openseat_types::helper_protocol::ProbeOutcome;
    // A unit that reaches its peer's socket and then ends early must not
    // be able to wash that away by behaving at its second start.
    let world = probe_world(|role, before, uid| match (role, before) {
        ("second", 0) => Played::Ended(format!(
            "uid {uid}\ncheck peer-socket allowed connected to the peer\n"
        )),
        _ => plays_well(role, uid),
    });
    let checks = probe(&world);
    assert_eq!(world.probe_starts.lock().unwrap()["second"], 2);
    for check in checks_of_role(&checks, "second") {
        if check.name == "peer-socket" {
            assert_eq!(check.outcome, ProbeOutcome::Allowed);
            assert_eq!(check.detail, "connected to the peer");
        } else {
            assert_eq!(check.outcome, ProbeOutcome::Refused, "{}", check.name);
        }
    }
}

#[test]
fn an_attack_on_a_peer_that_is_gone_was_not_made() {
    use openseat_types::helper_protocol::ProbeOutcome;
    // The first unit makes its attempts and ends instead of staying.
    // Whatever the second unit and the build then fail to reach shows
    // nothing: there was nothing to reach.
    let world = probe_world(|role, _, uid| match role {
        "first" => Played::Ended(all_refused(role, uid).replace("done\n", "ready\n")),
        _ => plays_well(role, uid),
    });
    let checks = probe(&world);
    for check in checks_of_role(&checks, "second") {
        // What the second unit sees of other users' processes does not
        // depend on the peer.
        let expected = if check.name == "peer-processes" {
            ProbeOutcome::Refused
        } else {
            ProbeOutcome::NotAttempted
        };
        assert_eq!(
            check.outcome, expected,
            "`{}`: {}",
            check.name, check.detail
        );
    }
    let build = checks
        .iter()
        .find(|c| c.name == "build-peer-socket")
        .unwrap();
    assert_eq!(
        build.outcome,
        ProbeOutcome::NotAttempted,
        "{}",
        build.detail
    );
    // The first unit's own attempts were made, and count.
    for check in checks_of_role(&checks, "first") {
        assert_eq!(check.outcome, ProbeOutcome::Refused, "{}", check.name);
    }
}

#[test]
fn a_pipe_left_where_an_instance_s_socket_belongs_is_logged_as_suspicious() {
    let world = World::new();
    let instance = Instance::new(&world);
    world.done(instance.start());
    let user = world.uid_of(&instance.data_dir);
    let pipe = instance.run_dir.join("s");
    let made = std::process::Command::new("mkfifo").arg(&pipe).status();
    assert!(made.unwrap().success());
    chown(
        &pipe,
        Owner {
            uid: user,
            gid: user,
        },
    );
    world.done(Operation::Stop {
        unit: instance_unit(&instance.id),
        grace_ms: 0,
    });
    assert!(!pipe.exists());
    let suspicious = world.events(Event::Suspicious);
    assert_eq!(suspicious.len(), 1, "{suspicious:?}");
    assert!(
        suspicious[0]
            .message
            .contains("1 sockets, pipes or devices"),
        "{}",
        suspicious[0].message
    );
    world.victim.assert_untouched();
}

#[test]
fn stopping_an_instance_whose_unit_is_gone_still_clears_what_it_left_behind() {
    use openseat_helper::systemd::Systemd as _;
    let world = World::new();
    let instance = Instance::new(&world);
    world.done(instance.start());
    let user = world.uid_of(&instance.data_dir);
    let owner = Owner {
        uid: user,
        gid: user,
    };
    // What only root can remove: a directory of the instance's user that
    // nobody else may enter, with something inside.
    std::fs::create_dir_all(instance.run_dir.join("litter/deep")).unwrap();
    for path in ["litter", "litter/deep"] {
        chown(&instance.run_dir.join(path), owner);
    }
    chmod(&instance.run_dir.join("litter"), 0o700);
    // The unit ends behind the helper's back, as when an operator stops it.
    let unit = instance_unit(&instance.id);
    world.systemd.stop(&unit).unwrap();
    assert!(world.systemd.units().is_empty());

    world.refused(
        Operation::Stop { unit, grace_ms: 0 },
        HelperErrorCode::NotFound,
        "no unit",
    );
    // Only the Hub's own file is left, for the Hub to remove.
    let left: Vec<_> = std::fs::read_dir(&instance.run_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(left, ["env"]);
    world.victim.assert_untouched();
}

/// Runs the helper's binary as a unit would: as an unprivileged user,
/// with the list of directories in front of `launch`.
fn launch_checked(list: &[String]) -> std::process::Output {
    use std::os::unix::process::CommandExt;
    std::process::Command::new(env!("CARGO_BIN_EXE_openseat-helper"))
        .arg("mounted")
        .args(list)
        .args(["--", "launch", "--", "/bin/echo", "the-application-ran"])
        .stdin(std::process::Stdio::null())
        .uid(HUB.uid)
        .gid(HUB.gid)
        .output()
        .unwrap()
}

#[test]
fn the_first_program_of_a_unit_runs_nothing_where_a_directory_is_not_the_one_checked() {
    let dir = tempfile::tempdir().unwrap();
    chmod(dir.path(), 0o755);
    let (bundle, other) = (dir.path().join("bundle"), dir.path().join("other"));
    std::fs::create_dir(&bundle).unwrap();
    std::fs::create_dir(&other).unwrap();
    let list = mounted_list(&[&bundle]);

    let ran = launch_checked(&list);
    assert_eq!(ran.status.code(), Some(0), "{ran:?}");
    assert_eq!(ran.stdout, b"the-application-ran\n");

    // The name now belongs to another directory, as when systemd followed
    // a link that took the place of the checked one.
    std::fs::rename(&bundle, dir.path().join("moved")).unwrap();
    std::fs::rename(&other, &bundle).unwrap();
    let refused = launch_checked(&list);
    assert_eq!(refused.status.code(), Some(126), "{refused:?}");
    assert!(refused.stdout.is_empty(), "{refused:?}");
    let said = String::from_utf8_lossy(&refused.stderr);
    assert!(
        said.contains("is not the directory the helper checked"),
        "{said}"
    );
    assert!(said.contains("Nothing was run"), "{said}");

    // A list that cannot be read, and a list followed by anything but a
    // unit's program: nothing runs either, and requests are not served.
    for list in [vec!["1:2".to_owned()], vec!["1:2:relative".to_owned()]] {
        let refused = launch_checked(&list);
        assert_eq!(refused.status.code(), Some(126), "{refused:?}");
        assert!(refused.stdout.is_empty(), "{refused:?}");
    }
    let other_program = std::process::Command::new(env!("CARGO_BIN_EXE_openseat-helper"))
        .args(["mounted", "--", "--config", "/dev/null"])
        .output()
        .unwrap();
    assert_eq!(other_program.status.code(), Some(2), "{other_program:?}");
}

/// GX-29: whatever the first program of a unit is, the calls that change
/// the project of a file are refused to what it runs, with and without a
/// list of directories.
#[test]
fn a_program_of_a_unit_cannot_change_the_project_of_a_file() {
    use std::os::unix::process::CommandExt;
    let dir = tempfile::tempdir().unwrap();
    chmod(dir.path(), 0o755);
    let file = dir.path().join("file");
    std::fs::write(&file, "").unwrap();
    chown(&file, HUB);
    // 1 is EPERM; without the filter, the file system's own answer. An
    // empty filter for `seccomp` and for `prctl` is 14, EFAULT, where the
    // call is not refused: only `seccomp` is.
    let script = "import ctypes, os, sys\n\
        libc = ctypes.CDLL(None, use_errno=True)\n\
        libc.syscall.restype = ctypes.c_long\n\
        file = open(sys.argv[1])\n\
        fd = file.fileno()\n\
        area = ctypes.create_string_buffer(64)\n\
        def tried(request):\n\
        \x20   ctypes.set_errno(0)\n\
        \x20   libc.ioctl(fd, ctypes.c_ulong(request), area)\n\
        \x20   return ctypes.get_errno()\n\
        print('get', tried(0x801c581f) == 1, 'project', tried(0x401c5820), \
        'flags', tried(0x40086602))\n\
        libc.syscall(ctypes.c_long(469), fd, b'', None, ctypes.c_size_t(0), 0)\n\
        print('setattr', ctypes.get_errno())\n\
        libc.syscall(ctypes.c_long({'x86_64': 317, 'aarch64': 277}[os.uname().machine]), 1, 0, None)\n\
        print('seccomp', ctypes.get_errno())\n\
        libc.prctl(22, 2, None)\n\
        print('prctl', ctypes.get_errno())\n";
    let command = ["python3", "-c", script, file.to_str().unwrap()];
    let limit = u64::MAX.to_string();
    let watched = dir.path().to_str().unwrap();
    let run = |front: &[&str]| {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_openseat-helper"))
            .args(front)
            .args(command)
            .stdin(std::process::Stdio::null())
            .uid(HUB.uid)
            .gid(HUB.gid)
            .output()
            .unwrap();
        (
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    };
    let list = mounted_list(&[dir.path()]);
    for front in [
        vec!["launch", "--"],
        vec!["mounted", &list[0], "--", "launch", "--"],
        vec!["watch-disk", &limit, watched, "--"],
        // One under another, as in the units of builds: the inner one
        // cannot install the filter again and need not.
        vec![
            "watch-disk",
            &limit,
            watched,
            "--",
            env!("CARGO_BIN_EXE_openseat-helper"),
            "launch",
            "--",
        ],
    ] {
        let (out, err) = run(&front);
        assert_eq!(
            out, "get False project 1 flags 1\nsetattr 1\nseccomp 1\nprctl 14\n",
            "{front:?}: {err}"
        );
    }
}

/// Whether another process of the Hub's user may look into the process
/// `pid` and write its memory. The first needs the kernel's lesser right,
/// which no setting of `kernel.yama.ptrace_scope` takes away.
fn a_peer_reaches(pid: u32) -> (bool, bool) {
    use std::os::unix::process::CommandExt;
    let opens = |file: &str, mode: &str| {
        std::process::Command::new("python3")
            .args([
                "-c",
                "import os, sys; os.open(sys.argv[1], getattr(os, sys.argv[2]))",
            ])
            .args([&format!("/proc/{pid}/{file}"), mode])
            .stderr(std::process::Stdio::null())
            .uid(HUB.uid)
            .gid(HUB.gid)
            .status()
            .unwrap()
            .success()
    };
    (opens("environ", "O_RDONLY"), opens("mem", "O_RDWR"))
}

/// Whether the kernel leaves the memory of a process to its own user.
fn peers_may_write() -> bool {
    std::fs::read_to_string("/proc/sys/kernel/yama/ptrace_scope")
        .map_or(true, |scope| scope.trim() == "0")
}

/// GX-29: before it has its filter, the first program of a unit could be
/// stopped and given other code by a program of the same user. From its
/// start, its mode prevents that, and from its first statement on, it
/// does so itself.
#[test]
fn a_starting_unit_is_out_of_reach_of_its_own_user() {
    use std::os::unix::process::CommandExt;
    use std::time::Instant;
    let dir = tempfile::tempdir().unwrap();
    chmod(dir.path(), 0o755);
    let copy = |name: &str, mode: u32| {
        let path = dir.path().join(name);
        std::fs::copy(env!("CARGO_BIN_EXE_openseat-helper"), &path).unwrap();
        chmod(&path, mode);
        path
    };
    let (readable, packaged) = (copy("readable", 0o755), copy("packaged", 0o711));

    // The mode alone, in a process that makes no such statement: serving
    // begins with a notice, and here nobody reads it.
    for (program, reached) in [(&readable, true), (&packaged, false)] {
        let (_reader, writer) = std::io::pipe().unwrap();
        rustix::io::ioctl_fionbio(&writer, true).unwrap();
        while rustix::io::write(&writer, &[b' '; 4096]).is_ok() {}
        rustix::io::ioctl_fionbio(&writer, false).unwrap();
        let mut child = std::process::Command::new(program)
            .stderr(writer)
            .uid(HUB.uid)
            .gid(HUB.gid)
            .spawn()
            .unwrap();
        // `spawn` returns once the program is executed.
        let found = a_peer_reaches(child.id());
        assert!(child.try_wait().unwrap().is_none(), "it waits");
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(found.0, reached, "{}", program.display());
        if peers_may_write() {
            assert_eq!(found.1, reached, "{}", program.display());
        }
    }

    // The statement alone: a program everybody may read.
    let mut child = std::process::Command::new(&readable)
        .args(["launch", "--", "/bin/true"])
        .stdin(std::process::Stdio::piped())
        .uid(HUB.uid)
        .gid(HUB.gid)
        .spawn()
        .unwrap();
    // It waits for its environment. Its files in /proc are root's once it
    // is out of reach.
    let deadline = Instant::now() + Duration::from_secs(20);
    let environ = format!("/proc/{}/environ", child.id());
    while std::fs::metadata(&environ).unwrap().uid() != 0 {
        assert!(Instant::now() < deadline, "it stays within reach");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(a_peer_reaches(child.id()), (false, false));
    child.stdin.take();
    assert!(child.wait().unwrap().success());
}

// ---------------------------------------------------------------------
// Runs (stage 2a).
// ---------------------------------------------------------------------

use openseat_types::id::RunId;
fn run_unit(id: &InstanceId) -> String {
    Prefix::default().run_unit(id)
}
use openseat_types::spec::{OutputTree, RunEnd, RunStatus};

const TOOL: &str = "/opt/quarto/1.11.9/bin";

struct Run {
    id: RunId,
    instance: InstanceId,
    space: SpaceId,
    bundle: PathBuf,
    env: PathBuf,
    data_dir: PathBuf,
    scratch: PathBuf,
    run_dir: PathBuf,
}

fn run_world() -> World {
    run_world_with(|_| {})
}

fn run_world_with(change: impl FnOnce(&mut Policy)) -> World {
    let world = World::with(|policy| {
        policy.tools = vec![TOOL.into()];
        change(policy);
    });
    for dir in [
        world.data.join("runs"),
        world.data.join("logs/runs"),
        world.run.join("r"),
    ] {
        std::fs::create_dir_all(&dir).unwrap();
        chown(&dir, HUB);
    }
    world
}

impl Run {
    fn new(world: &World) -> Self {
        let space = SpaceId::new();
        let data_dir = world.prepare_space(space);
        let id = RunId::new();
        let instance = InstanceId::new();
        let bundle = world
            .data
            .join("bundles")
            .join(space.to_string())
            .join(BundleId::new().to_string());
        std::fs::create_dir_all(bundle.join("doc")).unwrap();
        std::fs::write(bundle.join("doc/report.qmd"), b"# Report\n").unwrap();
        let env = world.data.join("envs").join("b".repeat(64));
        std::fs::create_dir_all(env.join("bin")).unwrap();
        let scratch = world.data.join("runs").join(id.to_string());
        std::fs::create_dir_all(scratch.join("work/doc")).unwrap();
        std::fs::write(scratch.join("work/doc/report.qmd"), b"# Report\n").unwrap();
        std::fs::create_dir(scratch.join("output")).unwrap();
        let run_dir = world.run.join("r").join(instance.as_str());
        std::fs::create_dir(&run_dir).unwrap();
        chmod(&run_dir, 0o700);
        std::fs::write(run_dir.join("env"), b"HOME=/tmp/home\0").unwrap();
        chmod(&run_dir.join("env"), 0o600);
        for top in [bundle.parent().unwrap(), &env, &scratch, &run_dir] {
            for entry in walk(top) {
                chown(&entry, HUB);
            }
        }
        Self {
            id,
            instance,
            space,
            bundle,
            env,
            data_dir,
            scratch,
            run_dir,
        }
    }

    fn start(&self) -> Operation {
        Operation::StartRun {
            run_id: self.id,
            instance_id: self.instance.clone(),
            space_id: self.space,
            bundle_path: self.bundle.clone(),
            env_path: Some(self.env.clone()),
            interpreter_path: Some(INTERPRETER.into()),
            tool_paths: vec![TOOL.into()],
            command: vec!["quarto".into(), "render".into()],
            workdir: self.scratch.join("work/doc"),
            limits: Limits {
                cpu: 1.0,
                memory: ByteSize::from_gib(1),
                pids: 64,
            },
            network: Network::Deny,
            loopback: true,
            timeout_ms: 90_000,
            copy: true,
            output: true,
            env_file: self.run_dir.join("env"),
            hub_socket_dir: None,
            volumes: Vec::new(),
        }
    }

    fn unit(&self) -> String {
        run_unit(&self.instance)
    }

    /// The runtime directory as the Hub makes it before a start, again.
    fn runtime_dir_again(&self) {
        std::fs::create_dir(&self.run_dir).unwrap();
        chmod(&self.run_dir, 0o700);
        std::fs::write(self.run_dir.join("env"), b"HOME=/tmp/home\0").unwrap();
        chmod(&self.run_dir.join("env"), 0o600);
        for entry in walk(&self.run_dir) {
            chown(&entry, HUB);
        }
    }

    /// What the unit's last program does when the run ends.
    fn end(&self, world: &World, result: &str, code: &str, status: &str) {
        let dir = self.run_dir.join("result");
        std::fs::write(
            dir.join("result"),
            openseat_helper::run::result_text(result, code, status),
        )
        .unwrap();
        world.systemd.stop(&self.unit()).unwrap();
    }

    fn status(&self, world: &World) -> RunStatus {
        match world.done(Operation::RunStatus {
            run_id: self.id,
            instance_id: self.instance.clone(),
        }) {
            Reply::Run { status } => status,
            other => panic!("{other:?}"),
        }
    }

    fn finish(&self, world: &World, keep_output: bool) -> (RunStatus, OutputTree) {
        match world.done(Operation::FinishRun {
            run_id: self.id,
            instance_id: self.instance.clone(),
            keep_output,
        }) {
            Reply::RunFinished { finished } => (finished.status, finished.output),
            other => panic!("{other:?}"),
        }
    }

    fn remove(&self) -> Operation {
        Operation::RemoveRun {
            run_id: self.id,
            instance_id: self.instance.clone(),
        }
    }
}

fn owner_and_mode(path: &Path) -> (u32, u32) {
    let meta = std::fs::symlink_metadata(path).unwrap();
    (meta.uid(), meta.mode() & 0o7777)
}

#[test]
fn a_run_is_a_unit_of_the_spaces_user_with_a_time_limit_and_a_result_only_root_can_write() {
    let world = run_world();
    let run = Run::new(&world);
    let user = world.uid_of(&run.data_dir);
    assert_eq!(world.done(run.start()), Reply::Done);

    let started = world.started();
    let unit = &started[0].unit;
    assert_eq!(unit.name, run.unit());
    assert_eq!(unit.get("User"), Some(&Value::Str(user.to_string())));
    assert_eq!(unit.get("NoNewPrivileges"), Some(&Value::Bool(true)));
    // The time limit is the unit's own, and a unit that ended is gone.
    assert_eq!(unit.get("RuntimeMaxUSec"), Some(&Value::U64(90_000_000)));
    assert_eq!(unit.get("RemainAfterExit"), Some(&Value::Bool(false)));
    assert_eq!(unit.get("PrivateNetwork"), Some(&Value::Bool(true)));
    // The result is written by a program of the helper, as root.
    let Some(Value::Exec(post)) = unit.get("ExecStopPostEx") else {
        panic!()
    };
    let result_dir = run.run_dir.join("result");
    assert_eq!(
        post[0].argv[1..],
        [
            "run-ended".to_owned(),
            result_dir.to_str().unwrap().to_owned()
        ]
    );
    assert!(post[0].flags.contains(&"privileged".to_owned()));
    assert_eq!(owner_and_mode(&result_dir), (0, 0o700));
    // The run's user got the working copy and the output directory, and
    // nothing else of the Hub's.
    assert_eq!(world.uid_of(&run.scratch.join("work")), user);
    assert_eq!(world.uid_of(&run.scratch.join("work/doc/report.qmd")), user);
    assert_eq!(world.uid_of(&run.scratch.join("output")), user);
    assert_eq!(world.uid_of(&run.scratch), HUB.uid);
    assert_eq!(world.uid_of(&run.bundle), HUB.uid);
    let Some(Value::Binds(writable)) = unit.get("BindPaths") else {
        panic!()
    };
    let writable: Vec<&str> = writable.iter().map(|b| b.source.as_str()).collect();
    for path in [
        &run.data_dir,
        &result_dir,
        &run.scratch.join("work"),
        &run.scratch.join("output"),
    ] {
        assert!(writable.contains(&path.to_str().unwrap()), "{path:?}");
    }
    assert_eq!(writable.len(), 4);
    let Some(Value::Binds(read_only)) = unit.get("BindReadOnlyPaths") else {
        panic!()
    };
    assert!(read_only.iter().any(|b| b.source == "/opt/quarto/1.11.9"));
    // The bundle is read-only for the run.
    assert!(read_only.iter().any(|b| Path::new(&b.source) == run.bundle));
    let log = world.data.join(format!("logs/runs/{}.log", run.id));
    assert_eq!(owner_and_mode(&log), (HUB.uid, 0o600));
    // A run is started once.
    world.refused(run.start(), HelperErrorCode::Refused, "exists already");
    world.victim.assert_untouched();
}

#[test]
fn the_status_of_a_run_has_four_answers() {
    let world = run_world();
    let run = Run::new(&world);
    // Never started: neither a result nor a unit.
    assert_eq!(run.status(&world), RunStatus::Lost);
    world.done(run.start());
    assert_eq!(run.status(&world), RunStatus::Running);
    // The unit failed before it left a result.
    world
        .systemd
        .set_state(&run.unit(), UnitState::Failed, None);
    assert!(matches!(run.status(&world), RunStatus::SetupFailed { .. }));
    // That answer is written as the run's result too (C128(2)); the next
    // case starts without it.
    assert!(run.run_dir.join("result/result").exists());
    std::fs::remove_file(run.run_dir.join("result/result")).unwrap();
    // Both answers without a result are logged with what systemd said of
    // the unit, so that a run lost on a host can be explained.
    let noted: Vec<String> = world
        .records
        .lock()
        .unwrap()
        .iter()
        .filter(|record| record.subject.as_deref() == Some(run.unit().as_str()))
        .map(|record| record.message.clone())
        .filter(|message| message.contains("left no result"))
        .collect();
    assert_eq!(noted.len(), 2, "{noted:?}");
    assert!(noted[0].contains("answered lost"), "{noted:?}");
    assert!(noted[0].contains("systemd knows no such unit"), "{noted:?}");
    assert!(noted[1].contains("not set up"), "{noted:?}");
    assert!(noted[1].contains("state Failed"), "{noted:?}");
    // Killed for its memory before the result was written: systemd's own
    // record says so.
    world.systemd.set_oom_killed(&run.unit());
    assert_eq!(
        run.status(&world),
        RunStatus::Ended {
            end: RunEnd::OomKilled,
            exit_code: None
        }
    );
    // The result file wins over whatever systemd still says.
    run.end(&world, "exit-code", "exited", "3");
    assert_eq!(
        run.status(&world),
        RunStatus::Ended {
            end: RunEnd::Failed,
            exit_code: Some(3)
        }
    );
    // Removing the run removes the result; the Hub can remove the rest.
    assert_eq!(world.done(run.remove()), Reply::Done);
    assert!(!run.run_dir.join("result").exists());
    assert!(!run.scratch.join("work").exists());
    assert!(!run.scratch.join("output").exists());
    assert_eq!(run.status(&world), RunStatus::Lost);
    world.victim.assert_untouched();
}

/// A run whose unit ended with no result is answered from systemd's own
/// record of the unit's program (C123(2)): an exit status is a failure
/// with that status, a signal a failure without one, and only a status
/// systemd gives for one of its set-up steps (200 to 243), or none at
/// all, is a run that was not set up. Each answer is logged with
/// systemd's own `Result` word and how the stop-post step ended.
#[test]
fn a_run_that_left_no_result_is_answered_from_systemds_record_of_its_program() {
    let world = run_world();
    let run = Run::new(&world);
    world.done(run.start());
    let failed = |status| RunStatus::Ended {
        end: RunEnd::Failed,
        exit_code: status,
    };
    // Each answer is recorded as the run's result; each case starts
    // without one.
    let ended = |status, signal, result: &str, stop_post| {
        let _ = std::fs::remove_file(run.run_dir.join("result/result"));
        world
            .systemd
            .set_ended(&run.unit(), status, signal, result, stop_post);
        run.status(&world)
    };
    let last_note = || {
        world
            .records
            .lock()
            .unwrap()
            .iter()
            .rev()
            .filter(|record| record.subject.as_deref() == Some(run.unit().as_str()))
            .map(|record| record.message.clone())
            .find(|message| message.contains("left no result"))
            .unwrap()
    };
    // The program exited with 1; the step that writes the result was
    // cut off by systemd's stop time.
    assert_eq!(
        ended(Some(1), None, "exit-code", Some((2, 9))),
        failed(Some(1))
    );
    let note = last_note();
    assert!(note.contains("failed with exit status 1"), "{note}");
    assert!(note.contains(r#"result "exit-code""#), "{note}");
    assert!(note.contains("stop-post step killed by signal 9"), "{note}");
    // A program's own status, also next to systemd's range.
    assert_eq!(
        ended(Some(2), None, "exit-code", Some((1, 1))),
        failed(Some(2))
    );
    assert!(last_note().contains("stop-post step exited with 1"));
    assert_eq!(ended(Some(199), None, "exit-code", None), failed(Some(199)));
    assert_eq!(ended(Some(244), None, "exit-code", None), failed(Some(244)));
    // Ended by a signal: failed, with no status.
    assert_eq!(ended(None, Some(9), "signal", None), failed(None));
    let note = last_note();
    assert!(note.contains("ended by signal 9"), "{note}");
    assert!(note.contains(r#"result "signal""#), "{note}");
    assert!(note.contains("stop-post step not ended"), "{note}");
    // systemd's own statuses for its set-up steps: not set up, and the
    // message names the step.
    for status in [200, 203, 243] {
        match ended(Some(status), None, "exit-code", None) {
            RunStatus::SetupFailed { message } => {
                assert!(
                    message.contains(&format!("exit status {status}")),
                    "{message}"
                )
            }
            other => panic!("{status}: {other:?}"),
        }
        assert!(last_note().contains("not set up"));
    }
    match ended(Some(203), None, "exit-code", None) {
        RunStatus::SetupFailed { message } => {
            assert!(message.contains("running the program"), "{message}")
        }
        other => panic!("{other:?}"),
    }
    // No status at all: not set up.
    assert!(matches!(
        ended(None, None, "resources", None),
        RunStatus::SetupFailed { .. }
    ));
    assert!(last_note().contains(r#"result "resources""#));
    // A result written after all wins over systemd's record.
    run.end(&world, "success", "exited", "0");
    assert_eq!(
        run.status(&world),
        RunStatus::Ended {
            end: RunEnd::Success,
            exit_code: Some(0)
        }
    );
    world.victim.assert_untouched();
}

/// Whether a run's time limit ended a program that left no result is read
/// from systemd's own times of the unit (when it became active, when its
/// program exited, and the run-time limit the helper set) together with
/// systemd's word for the end. An exit at or after the limit with the word
/// `timeout` is `timed_out` whatever its status or signal, a status of
/// systemd's set-up range included (C128(1)); that is the end systemd made
/// for the limit, and the word `run-ended` writes for it. Any other end is
/// read as `run-ended` would have written it (C136(4)): before the limit,
/// or after it with another word, an exit status of 0 is `succeeded` and
/// any other a failure with it. Where systemd does not give the times, the
/// word of the limit is not believed and the status decides: an exit 0 is
/// a success (C139(6)), and the log says which time is missing.
#[test]
fn the_time_limit_of_a_run_that_left_no_result_is_read_from_systemds_times() {
    let world = run_world();
    let run = Run::new(&world);
    world.done(run.start());
    let failed = |status| RunStatus::Ended {
        end: RunEnd::Failed,
        exit_code: status,
    };
    let timed_out = RunStatus::Ended {
        end: RunEnd::TimedOut,
        exit_code: None,
    };
    // Active at 1 s, a limit of 2 s: the limit is at 3 s.
    let ended = |status, signal, result: &str, main_exit, runtime_max| {
        let _ = std::fs::remove_file(run.run_dir.join("result/result"));
        world
            .systemd
            .set_ended(&run.unit(), status, signal, result, None);
        world.systemd.set_times(
            &run.unit(),
            UnitTimes {
                active_enter: 1_000_000,
                main_exit,
                runtime_max,
            },
        );
        run.status(&world)
    };
    let last_note = || {
        world
            .records
            .lock()
            .unwrap()
            .iter()
            .rev()
            .filter(|record| record.subject.as_deref() == Some(run.unit().as_str()))
            .map(|record| record.message.clone())
            .find(|message| message.contains("left no result"))
            .unwrap()
    };
    const LIMIT: u64 = 2_000_000;
    // Exit 0 at the limit and after it, with systemd's word for the
    // limit: the limit ended the program.
    assert_eq!(ended(Some(0), None, "timeout", 3_000_000, LIMIT), timed_out);
    assert!(last_note().contains("time limit ended it"));
    assert_eq!(ended(Some(0), None, "timeout", 4_000_000, LIMIT), timed_out);
    // After the limit with another word: the program ended by itself
    // before systemd's timer fired, and `run-ended` would have written
    // `success` (C136(4)).
    assert_eq!(
        ended(Some(0), None, "success", 3_000_001, LIMIT),
        RunStatus::Ended {
            end: RunEnd::Success,
            exit_code: Some(0),
        }
    );
    assert!(
        last_note().contains("so not by the limit"),
        "{}",
        last_note()
    );
    assert_eq!(
        ended(Some(1), None, "exit-code", 3_000_001, LIMIT),
        failed(Some(1))
    );
    // Exit 0 before the limit is the program's success, also when
    // systemd's word is `timeout`, and with no limit at all.
    let succeeded = RunStatus::Ended {
        end: RunEnd::Success,
        exit_code: Some(0),
    };
    assert_eq!(ended(Some(0), None, "timeout", 2_999_999, LIMIT), succeeded);
    assert!(last_note().contains("that it succeeded"));
    assert_eq!(
        ended(Some(0), None, "success", 9_000_000, u64::MAX),
        succeeded
    );
    // A signal before the limit is a failure, also when systemd's word
    // is `timeout`; at the limit it is the limit's.
    assert_eq!(
        ended(None, Some(15), "timeout", 2_999_999, LIMIT),
        failed(None)
    );
    assert!(last_note().contains("before its time limit"));
    assert_eq!(
        ended(None, Some(15), "timeout", 3_000_000, LIMIT),
        timed_out
    );
    // Any status at the limit's end is the limit's: a program that turns
    // the limit's SIGTERM into an exit with a status of its own, or one of
    // systemd's set-up range (C128(1)). systemd keeps its first word,
    // `timeout`. Before the limit, a non-zero status is a failure with it.
    assert_eq!(ended(Some(1), None, "timeout", 3_000_000, LIMIT), timed_out);
    assert!(
        last_note().contains("time limit ended it (exit status 1 at the limit)"),
        "{}",
        last_note()
    );
    assert_eq!(
        ended(Some(143), None, "timeout", 3_500_000, LIMIT),
        timed_out
    );
    assert_eq!(
        ended(Some(203), None, "timeout", 3_000_000, LIMIT),
        timed_out
    );
    assert_eq!(
        ended(Some(1), None, "exit-code", 2_999_999, LIMIT),
        failed(Some(1))
    );
    assert!(matches!(
        ended(Some(203), None, "exit-code", 2_999_999, LIMIT),
        RunStatus::SetupFailed { .. }
    ));
    // Times systemd did not give: the status decides (C139(6)), so an
    // exit 0 is a success and a signal a failure, and the note says which
    // time is missing.
    assert_eq!(ended(Some(0), None, "success", 0, LIMIT), succeeded);
    let note = last_note();
    assert!(note.contains("cannot be told"), "{note}");
    assert!(
        note.contains("no time at which the program exited"),
        "{note}"
    );
    assert_eq!(ended(Some(0), None, "success", 3_000_000, 0), succeeded);
    assert!(last_note().contains("no run-time limit"));
    let _ = std::fs::remove_file(run.run_dir.join("result/result"));
    world.systemd.set_times(&run.unit(), UnitTimes::default());
    assert_eq!(run.status(&world), succeeded);
    assert!(last_note().contains("no time at which the unit became active"));
    assert_eq!(ended(None, Some(15), "signal", 0, LIMIT), failed(None));
    assert!(last_note().contains("cannot be told"));
    world.victim.assert_untouched();
}

/// A run whose unit failed after its program exited, before it wrote
/// its result, ending one way or the other.
fn ended_without_a_result(world: &World, status: i32) -> Run {
    let run = Run::new(world);
    world.done(run.start());
    let user = world.uid_of(&run.data_dir);
    let output = run.scratch.join("output");
    std::fs::write(output.join("index.html"), b"<p>report</p>").unwrap();
    for entry in walk(&output) {
        chown(
            &entry,
            Owner {
                uid: user,
                gid: user,
            },
        );
    }
    world
        .systemd
        .set_ended(&run.unit(), Some(status), None, "exit-code", Some((2, 9)));
    world.systemd.set_times(
        &run.unit(),
        UnitTimes {
            active_enter: 1_000_000,
            main_exit: 2_000_000,
            runtime_max: 90_000_000,
        },
    );
    run
}

/// An end answered from systemd's record is written as the run's result
/// before it is given, so it outlives the unit, which `finish_run`
/// resets. A Hub that stopped between `finish_run` and recording the end
/// asks again and gets the same end and the same output; so does a
/// `finish_run` asked again after its answer was not heard.
#[test]
fn an_end_answered_without_a_result_is_the_same_after_the_unit_is_reset() {
    let world = run_world();
    for (status, end) in [(0, RunEnd::Success), (1, RunEnd::Failed)] {
        let answer = RunStatus::Ended {
            end,
            exit_code: Some(status),
        };
        let keep = end == RunEnd::Success;
        let kept = |tree: &OutputTree| match tree {
            OutputTree::Accepted { files, .. } => *files == 1,
            OutputTree::None => !keep,
            _ => false,
        };

        // The Hub stops between `finish_run` and recording the end; the
        // next one looks and finishes again.
        let run = ended_without_a_result(&world, status);
        assert_eq!(run.status(&world), answer);
        let result = run.run_dir.join("result/result");
        assert_eq!(owner_and_mode(&result), (0, 0o600));
        let (first, tree) = run.finish(&world, keep);
        assert_eq!(first, answer);
        assert!(kept(&tree), "{tree:?}");
        assert!(
            world.systemd.status(&run.unit()).unwrap().is_none(),
            "reset"
        );
        assert_eq!(run.status(&world), answer, "the next Hub's look");
        let (again, tree_again) = run.finish(&world, keep);
        assert_eq!(again, answer);
        assert_eq!(tree_again, tree);
        if keep {
            assert!(run.scratch.join("output/index.html").exists());
        }

        // `finish_run` asked again after its answer was not heard.
        let run = ended_without_a_result(&world, status);
        let (first, tree) = run.finish(&world, keep);
        assert_eq!(first, answer);
        assert!(kept(&tree), "{tree:?}");
        let (again, tree_again) = run.finish(&world, keep);
        assert_eq!(again, answer);
        assert_eq!(tree_again, tree);
    }
    world.victim.assert_untouched();
}

/// A result that cannot be written does not keep the end from being
/// answered, and it does not cost the record the answer came from: the
/// unit is not reset, so the next look reads systemd's record again and
/// answers the same (C128(3)). A result directory that is not closed to
/// everyone but root gets nothing written into it. A file left at a name
/// another call used is no obstacle: each call writes under a name of its
/// own (C128(4)).
#[test]
fn an_end_whose_result_cannot_be_written_is_answered_all_the_same() {
    let world = run_world();
    let answer = RunStatus::Ended {
        end: RunEnd::Failed,
        exit_code: Some(1),
    };
    let note = |run: &Run| {
        world
            .records
            .lock()
            .unwrap()
            .iter()
            .rev()
            .filter(|record| record.subject.as_deref() == Some(run.unit().as_str()))
            .map(|record| record.message.clone())
            .find(|message| message.contains("left no result"))
            .unwrap()
    };
    // What an earlier helper left under the name every call once shared.
    let run = ended_without_a_result(&world, 1);
    std::fs::create_dir(run.run_dir.join("result/result.helper.tmp")).unwrap();
    assert_eq!(run.status(&world), answer);
    assert!(run.run_dir.join("result/result").exists());

    // A result directory open to others.
    let run = ended_without_a_result(&world, 1);
    chmod(&run.run_dir.join("result"), 0o755);
    assert_eq!(run.status(&world), answer);
    let said = note(&run);
    assert!(said.contains("not root's own"), "{said}");
    assert!(said.contains("the unit is kept"), "{said}");
    assert!(!run.run_dir.join("result/result").exists());
    // Finished: the same answer, and the unit stays.
    let (first, tree) = run.finish(&world, false);
    assert_eq!(first, answer);
    assert_eq!(tree, OutputTree::None);
    assert!(
        world.systemd.status(&run.unit()).unwrap().is_some(),
        "the unit is kept"
    );
    // A Hub that did not hear the answer asks again, and gets it again.
    assert_eq!(run.status(&world), answer);
    let (again, tree_again) = run.finish(&world, false);
    assert_eq!(again, answer);
    assert_eq!(tree_again, tree);
    // Once the result can be written, it is, and the unit goes.
    chmod(&run.run_dir.join("result"), 0o700);
    let (last, _) = run.finish(&world, false);
    assert_eq!(last, answer);
    assert!(run.run_dir.join("result/result").exists());
    assert!(world.systemd.status(&run.unit()).unwrap().is_none());
    assert_eq!(run.status(&world), answer);
    world.victim.assert_untouched();
}

/// "Not set up" is written as the run's result too, with the step
/// systemd named, so it is the same answer after the unit is reset
/// (C128(2)). So is "not set up" with no status at all.
#[test]
fn a_not_set_up_answer_is_the_same_after_the_unit_is_reset() {
    let world = run_world();
    for (status, step) in [
        (Some(226), Some("making the filesystem view")),
        (None, None),
    ] {
        let run = Run::new(&world);
        world.done(run.start());
        world
            .systemd
            .set_ended(&run.unit(), status, None, "exit-code", Some((2, 9)));
        let (first, _) = run.finish(&world, false);
        let RunStatus::SetupFailed { message } = &first else {
            panic!("{first:?}")
        };
        if let (Some(status), Some(step)) = (status, step) {
            assert!(message.contains(step), "{message}");
            assert!(
                message.contains(&format!("exit status {status}")),
                "{message}"
            );
        }
        assert!(
            world.systemd.status(&run.unit()).unwrap().is_none(),
            "reset"
        );
        assert_eq!(run.status(&world), first, "the next Hub's look");
        let (again, _) = run.finish(&world, false);
        assert_eq!(again, first);
    }
    world.victim.assert_untouched();
}

/// The result directory must be root's: one that is not is refused, and
/// nothing is written into it, also when it is closed to everyone else.
#[test]
fn nothing_is_written_into_a_result_directory_that_is_not_roots() {
    let world = run_world();
    let run = ended_without_a_result(&world, 1);
    let user = world.uid_of(&run.data_dir);
    let dir = run.run_dir.join("result");
    chown(
        &dir,
        Owner {
            uid: user,
            gid: user,
        },
    );
    assert_eq!(owner_and_mode(&dir), (user, 0o700));
    world.refused(
        Operation::RunStatus {
            run_id: run.id,
            instance_id: run.instance.clone(),
        },
        HelperErrorCode::Refused,
        "does not belong to root",
    );
    assert!(!dir.join("result").exists());
    world.victim.assert_untouched();
}

/// The Hub's user owns the directory around a run's result directory, and
/// can put another run's result directory in its place after the helper
/// checked the run. The run's id is read again on the directory written
/// into, so nothing is written for one run into another's.
#[test]
fn a_result_is_never_written_into_another_runs_directory() {
    let world = run_world();
    let run = ended_without_a_result(&world, 1);
    let other = Run::new(&world);
    world.done(other.start());
    let (ours, theirs) = (run.run_dir.join("result"), other.run_dir.join("result"));
    let swap = (ours.clone(), theirs.clone());
    world.systemd.on_next_status(&run.unit(), move || {
        let (ours, theirs) = swap;
        std::fs::rename(&ours, ours.with_file_name("result.away")).unwrap();
        std::fs::rename(&theirs, &ours).unwrap();
    });
    assert_eq!(
        run.status(&world),
        RunStatus::Ended {
            end: RunEnd::Failed,
            exit_code: Some(1)
        }
    );
    // The other run's directory, now in this run's place, got nothing.
    assert!(!ours.join("result").exists());
    assert_eq!(
        std::fs::read_to_string(ours.join("run")).unwrap(),
        other.id.to_string()
    );
    let said = world
        .records
        .lock()
        .unwrap()
        .iter()
        .rev()
        .map(|record| record.message.clone())
        .find(|message| message.contains("left no result"))
        .unwrap();
    assert!(said.contains("not this run's"), "{said}");
    world.victim.assert_untouched();
}

/// A stop of a run's unit that already failed, before the Hub read its
/// end, keeps systemd's record of the end (C128(3)): the run is answered
/// with its program's status, not as lost.
#[test]
fn a_stop_keeps_the_end_of_a_run_unit_that_failed() {
    let world = run_world();
    let run = ended_without_a_result(&world, 1);
    world.done(Operation::Stop {
        unit: run.unit(),
        grace_ms: 0,
    });
    assert!(world.systemd.status(&run.unit()).unwrap().is_some());
    assert_eq!(
        run.status(&world),
        RunStatus::Ended {
            end: RunEnd::Failed,
            exit_code: Some(1)
        }
    );
    // Removing the run resets the unit.
    world.done(run.remove());
    assert!(world.systemd.status(&run.unit()).unwrap().is_none());
    world.victim.assert_untouched();
}

#[test]
fn a_run_cannot_forge_its_result() {
    let world = run_world();
    let run = Run::new(&world);
    world.done(run.start());
    let user = world.uid_of(&run.data_dir);
    // A result directory that is not root's is not believed: here the
    // Hub's user, or a run, replaced it.
    let dir = run.run_dir.join("result");
    std::fs::remove_dir_all(&dir).unwrap();
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(
        dir.join("result"),
        openseat_helper::run::result_text("success", "exited", "0"),
    )
    .unwrap();
    chown(
        &dir,
        Owner {
            uid: user,
            gid: user,
        },
    );
    world.refused(
        Operation::RunStatus {
            run_id: run.id,
            instance_id: run.instance.clone(),
        },
        HelperErrorCode::Refused,
        "does not belong to root",
    );
    // A result file that is a link to another file is not read. The
    // directory, made anew, holds no record of the run either: it is not
    // this run's.
    chown(&dir, Owner { uid: 0, gid: 0 });
    std::fs::remove_file(dir.join("result")).unwrap();
    symlink(&world.victim.file, dir.join("result")).unwrap();
    world.refused(
        Operation::RunStatus {
            run_id: run.id,
            instance_id: run.instance.clone(),
        },
        HelperErrorCode::OtherRun,
        "was not started for this run",
    );
    world.victim.assert_untouched();
}

/// A run is named by two ids, and the helper checks that they belong
/// together: the scratch directory is found by the run's id, the unit and
/// the result by the instance id. A request that pairs one run's id with
/// the instance id of another is refused, and neither run changes.
#[test]
fn the_two_ids_of_a_run_must_be_the_ones_it_was_started_with() {
    let world = run_world();
    let first = Run::new(&world);
    let second = Run::new(&world);
    world.done(first.start());
    world.done(second.start());
    first.end(&world, "success", "exited", "0");
    second.end(&world, "exit-code", "exited", "3");
    std::fs::write(first.scratch.join("output/index.html"), b"<p>one</p>").unwrap();
    let user = world.uid_of(&first.data_dir);
    chown(
        &first.scratch.join("output/index.html"),
        Owner {
            uid: user,
            gid: user,
        },
    );
    let never = InstanceId::new();
    let before = owner_and_mode(&first.scratch.join("output"));

    for (run_id, instance_id) in [
        (first.id, second.instance.clone()),
        (second.id, first.instance.clone()),
    ] {
        for operation in [
            Operation::RunStatus {
                run_id,
                instance_id: instance_id.clone(),
            },
            Operation::FinishRun {
                run_id,
                instance_id: instance_id.clone(),
                keep_output: true,
            },
            Operation::RemoveRun {
                run_id,
                instance_id: instance_id.clone(),
            },
        ] {
            world.refused(
                operation,
                HelperErrorCode::OtherRun,
                "this instance id was not started for this run",
            );
        }
    }
    // An instance id under which nothing was started, with the id of a
    // run that was: its directories are not removed under that name.
    world.refused(
        Operation::RemoveRun {
            run_id: first.id,
            instance_id: never,
        },
        HelperErrorCode::OtherRun,
        "this instance id was not started for this run",
    );

    // Nothing changed: the first run's result was not taken for the
    // second's, and each is still there under its own ids.
    assert_eq!(owner_and_mode(&first.scratch.join("output")), before);
    assert!(first.scratch.join("work").exists());
    assert!(second.scratch.join("work").exists());
    assert_eq!(
        second.status(&world),
        RunStatus::Ended {
            end: RunEnd::Failed,
            exit_code: Some(3)
        }
    );
    let (status, output) = first.finish(&world, true);
    assert_eq!(
        status,
        RunStatus::Ended {
            end: RunEnd::Success,
            exit_code: Some(0)
        }
    );
    assert!(matches!(output, OutputTree::Accepted { .. }), "{output:?}");
    assert_eq!(world.done(first.remove()), Reply::Done);
    assert_eq!(world.done(second.remove()), Reply::Done);
    world.victim.assert_untouched();
}

/// After a restart of the host there is no unit and nothing in `/run`:
/// the result directory, with the run's id in it, is gone. The run's
/// directory on the disk still says under which instance id it was
/// started, so the run can be finished, as lost, and removed, and a
/// request with another instance id is still refused.
#[test]
fn a_run_that_was_going_when_the_host_restarted_is_finished_as_lost_and_removed() {
    let world = run_world();
    let run = Run::new(&world);
    world.done(run.start());
    let user = world.uid_of(&run.data_dir);
    let started = run.scratch.join("started");
    assert_eq!(owner_and_mode(&started), (0, 0o644));
    // The run's id and the instance id, and a line end: the file is
    // whole. Nothing is left of the name it was written under.
    assert_eq!(
        std::fs::read_to_string(&started).unwrap(),
        format!("{} {}\n", run.id, run.instance)
    );
    assert!(!run.scratch.join("started.tmp").exists());
    std::fs::write(run.scratch.join("output/index.html"), b"<p>half</p>").unwrap();
    chown(
        &run.scratch.join("output/index.html"),
        Owner {
            uid: user,
            gid: user,
        },
    );
    assert_eq!(world.uid_of(&run.scratch.join("work")), user);

    // The restart: the unit is gone, and so is everything below `/run`.
    world.systemd.stop(&run.unit()).unwrap();
    std::fs::remove_dir_all(&run.run_dir).unwrap();

    // Another instance id does not get at the run's directories.
    let other = InstanceId::new();
    for operation in [
        Operation::RunStatus {
            run_id: run.id,
            instance_id: other.clone(),
        },
        Operation::FinishRun {
            run_id: run.id,
            instance_id: other.clone(),
            keep_output: true,
        },
        Operation::RemoveRun {
            run_id: run.id,
            instance_id: other.clone(),
        },
    ] {
        world.refused(
            operation,
            HelperErrorCode::OtherRun,
            "this instance id was not started for this run",
        );
    }
    assert!(run.scratch.join("work").exists());

    assert_eq!(run.status(&world), RunStatus::Lost);
    let (status, output) = run.finish(&world, true);
    assert_eq!(status, RunStatus::Lost);
    assert_eq!(output, OutputTree::None, "a lost run publishes nothing");
    assert!(!run.scratch.join("work").exists());
    assert!(!run.scratch.join("output").exists());
    // Finishing again, and removing, also when it is asked twice.
    assert_eq!(run.finish(&world, true).0, RunStatus::Lost);
    assert_eq!(world.done(run.remove()), Reply::Done);
    assert!(!started.exists());
    assert_eq!(world.done(run.remove()), Reply::Done);
    // Nothing is left that the Hub's user cannot remove.
    assert_eq!(std::fs::read_dir(&run.scratch).unwrap().count(), 0);

    // Removed without being finished first, as the Hub does when it
    // cannot finish a run.
    let run = Run::new(&world);
    world.done(run.start());
    world.systemd.stop(&run.unit()).unwrap();
    std::fs::remove_dir_all(&run.run_dir).unwrap();
    assert_eq!(world.done(run.remove()), Reply::Done);
    assert_eq!(std::fs::read_dir(&run.scratch).unwrap().count(), 0);

    // The record of the start is root's: one the Hub's user wrote is not
    // believed.
    let run = Run::new(&world);
    world.done(run.start());
    world.systemd.stop(&run.unit()).unwrap();
    std::fs::remove_dir_all(&run.run_dir).unwrap();
    let forged = run.scratch.join("started");
    std::fs::remove_file(&forged).unwrap();
    std::fs::write(&forged, other.as_str()).unwrap();
    chown(&forged, HUB);
    world.refused(
        Operation::RemoveRun {
            run_id: run.id,
            instance_id: other,
        },
        HelperErrorCode::Refused,
        "",
    );
    assert!(run.scratch.join("work").exists());
    world.victim.assert_untouched();
}

/// A record of the start as only root can leave it: a file of root's.
fn root_writes(path: &Path, content: &str) {
    let _ = std::fs::remove_file(path);
    std::fs::write(path, content).unwrap();
    chown(path, Owner { uid: 0, gid: 0 });
    chmod(path, 0o644);
}

/// A power failure between the creation of the record and its content
/// left an empty record, when the record was written in place. Nothing
/// had been given to the space's user then. Such a run is not refused
/// for ever: it was not started, and it can be asked about, finished,
/// removed, and started.
#[test]
fn a_record_of_the_start_that_says_nothing_does_not_hold_a_run_that_was_given_nothing() {
    // Empty; cut off; of the form that held the instance id alone; the
    // record of another run.
    let other = RunId::new();
    let records = |run: &Run| {
        let whole = format!("{} {}\n", run.id, run.instance);
        vec![
            String::new(),
            whole[..whole.len() - 1].to_owned(),
            whole[..30].to_owned(),
            run.instance.to_string(),
            format!("{}\n", run.instance),
            format!("{other} {}\n", run.instance),
        ]
    };
    const FORMS: usize = 6;
    for at in 0..FORMS {
        // A world each: a world has few users for spaces.
        let world = run_world();
        let run = Run::new(&world);
        assert_eq!(records(&run).len(), FORMS);
        let record = records(&run).swap_remove(at);
        // After the restart of the host: nothing in `/run`.
        std::fs::remove_dir_all(&run.run_dir).unwrap();
        root_writes(&run.scratch.join("started"), &record);
        assert_eq!(run.status(&world), RunStatus::Lost, "{record:?}");
        let (status, output) = run.finish(&world, true);
        assert_eq!((status, output), (RunStatus::Lost, OutputTree::None));
        assert_eq!(world.done(run.remove()), Reply::Done, "{record:?}");
        assert!(!run.scratch.join("started").exists(), "{record:?}");
        world.victim.assert_untouched();
    }
    for at in 0..FORMS {
        let world = run_world();
        let run = Run::new(&world);
        let record = records(&run).swap_remove(at);
        root_writes(&run.scratch.join("started"), &record);
        // What an earlier start that was cut off left under the other
        // name is no obstacle either.
        root_writes(&run.scratch.join("started.tmp"), "half a rec");
        assert_eq!(world.done(run.start()), Reply::Done, "{record:?}");
        assert_eq!(
            std::fs::read_to_string(run.scratch.join("started")).unwrap(),
            format!("{} {}\n", run.id, run.instance),
            "{record:?}"
        );
        assert_eq!(owner_and_mode(&run.scratch.join("started")), (0, 0o644));
        assert!(!run.scratch.join("started.tmp").exists());
        assert_eq!(run.status(&world), RunStatus::Running);
    }
    // A record that is not a file of root's says nothing either.
    let world = run_world();
    let run = Run::new(&world);
    std::fs::create_dir(run.scratch.join("started")).unwrap();
    std::fs::remove_dir_all(&run.run_dir).unwrap();
    assert_eq!(run.status(&world), RunStatus::Lost);
    world.victim.assert_untouched();
}

/// Where a directory of the run's is in the hands of a space's user, the
/// run was started, and a record that says nothing leaves nobody able to
/// say under which instance id: a unit of that id may still write there.
/// The run is reported as lost, which lets the Hub end it, and its
/// directories are not touched under an id that cannot be checked.
#[test]
fn a_record_that_says_nothing_beside_directories_given_away_reports_the_run_lost_and_touches_nothing()
 {
    let other = RunId::new();
    for form in 0..4 {
        let world = run_world();
        let run = Run::new(&world);
        world.done(run.start());
        let user = world.uid_of(&run.data_dir);
        assert_eq!(world.uid_of(&run.scratch.join("work")), user);
        world.systemd.stop(&run.unit()).unwrap();
        std::fs::remove_dir_all(&run.run_dir).unwrap();
        let whole = std::fs::read_to_string(run.scratch.join("started")).unwrap();
        let record = match form {
            0 => String::new(),
            // The form of before: it is not taken for a match.
            1 => run.instance.to_string(),
            2 => whole[..whole.len() - 1].to_owned(),
            _ => format!("{other} {}\n", run.instance),
        };
        root_writes(&run.scratch.join("started"), &record);

        assert_eq!(run.status(&world), RunStatus::Lost, "{record:?}");
        for operation in [
            Operation::FinishRun {
                run_id: run.id,
                instance_id: run.instance.clone(),
                keep_output: true,
            },
            run.remove(),
        ] {
            world.refused(
                operation,
                HelperErrorCode::Refused,
                "this run was started under another instance id",
            );
        }
        // Nor is the run started again over what was given away, and
        // the attempt leaves nothing that would pass for a start.
        run.runtime_dir_again();
        world.refused(
            run.start(),
            HelperErrorCode::Refused,
            "this run was started under another instance id",
        );
        assert!(!run.run_dir.join("result").exists());
        world.refused(
            run.remove(),
            HelperErrorCode::Refused,
            "this run was started under another instance id",
        );
        assert_eq!(world.uid_of(&run.scratch.join("work")), user);
        assert!(run.scratch.join("work/doc/report.qmd").exists());
        assert_eq!(
            std::fs::read_to_string(run.scratch.join("started")).unwrap(),
            record
        );

        // With its record the run is removed as any other.
        root_writes(&run.scratch.join("started"), &whole);
        assert_eq!(world.done(run.remove()), Reply::Done);
        assert_eq!(std::fs::read_dir(&run.scratch).unwrap().count(), 0);
        world.victim.assert_untouched();
    }
}

/// A start of a run that is going, under a second instance id, is
/// refused before it leaves anything: a result directory with the run's
/// id in it would make later requests take the second id for the run's.
#[test]
fn a_refused_second_start_leaves_nothing_that_binds_the_run_to_its_instance_id() {
    let world = run_world();
    let run = Run::new(&world);
    world.done(run.start());
    let user = world.uid_of(&run.data_dir);
    let again = Run {
        id: run.id,
        instance: InstanceId::new(),
        space: run.space,
        bundle: run.bundle.clone(),
        env: run.env.clone(),
        data_dir: run.data_dir.clone(),
        scratch: run.scratch.clone(),
        run_dir: PathBuf::new(),
    };
    let again = Run {
        run_dir: world.run.join("r").join(again.instance.as_str()),
        ..again
    };
    again.runtime_dir_again();
    world.refused(
        again.start(),
        HelperErrorCode::Refused,
        "this run was started under another instance id",
    );
    assert!(!again.run_dir.join("result").exists());
    for operation in [
        Operation::RunStatus {
            run_id: again.id,
            instance_id: again.instance.clone(),
        },
        Operation::FinishRun {
            run_id: again.id,
            instance_id: again.instance.clone(),
            keep_output: true,
        },
        again.remove(),
    ] {
        world.refused(
            operation,
            HelperErrorCode::OtherRun,
            "this instance id was not started for this run",
        );
    }
    // The run is as it was.
    assert_eq!(run.status(&world), RunStatus::Running);
    assert_eq!(world.uid_of(&run.scratch.join("work")), user);
    world.victim.assert_untouched();
}

/// The directory around the record belongs to the Hub's user, who can
/// move the record of one run into the directory of another. The record
/// names its run, so it binds no other: the second run does not pass for
/// one that was started under the first one's instance id.
#[test]
fn the_record_of_one_runs_start_moved_to_another_run_does_not_bind_that_run() {
    let world = run_world();
    let first = Run::new(&world);
    let second = Run::new(&world);
    world.done(first.start());
    world.done(second.start());
    let user = world.uid_of(&second.data_dir);
    // The restart of the host, and the move.
    for run in [&first, &second] {
        world.systemd.stop(&run.unit()).unwrap();
        std::fs::remove_dir_all(&run.run_dir).unwrap();
    }
    std::fs::rename(
        first.scratch.join("started"),
        second.scratch.join("started"),
    )
    .unwrap();

    // The second run under the first one's instance id: its directories,
    // which a unit of another id was given, are not finished or removed
    // under that name.
    for operation in [
        Operation::FinishRun {
            run_id: second.id,
            instance_id: first.instance.clone(),
            keep_output: true,
        },
        Operation::RemoveRun {
            run_id: second.id,
            instance_id: first.instance.clone(),
        },
    ] {
        world.refused(
            operation,
            HelperErrorCode::Refused,
            "this run was started under another instance id",
        );
    }
    assert_eq!(world.uid_of(&second.scratch.join("work")), user);
    assert!(second.scratch.join("work/doc/report.qmd").exists());
    world.victim.assert_untouched();
}

#[test]
fn a_successful_run_hands_its_output_to_the_hub_read_only() {
    let world = run_world();
    let run = Run::new(&world);
    world.done(run.start());
    let user = world.uid_of(&run.data_dir);
    let output = run.scratch.join("output");
    std::fs::create_dir(output.join("site_libs")).unwrap();
    std::fs::write(output.join("index.html"), b"<p>report</p>").unwrap();
    std::fs::write(output.join("site_libs/q.js"), b"1;").unwrap();
    for entry in walk(&output) {
        chown(
            &entry,
            Owner {
                uid: user,
                gid: user,
            },
        );
    }
    chmod(&output.join("index.html"), 0o777);
    run.end(&world, "success", "exited", "0");

    let (status, tree) = run.finish(&world, true);
    assert_eq!(
        status,
        RunStatus::Ended {
            end: RunEnd::Success,
            exit_code: Some(0)
        }
    );
    assert_eq!(
        tree,
        OutputTree::Accepted {
            path: output.clone(),
            size: 15,
            files: 2
        }
    );
    assert_eq!(owner_and_mode(&output), (HUB.uid, 0o700));
    assert_eq!(owner_and_mode(&output.join("index.html")), (HUB.uid, 0o400));
    assert_eq!(owner_and_mode(&output.join("site_libs")), (HUB.uid, 0o500));
    // The working copy is gone.
    assert!(!run.scratch.join("work").exists());
    // Asked again, after an answer the Hub did not hear: the same answer.
    let (_, again) = run.finish(&world, true);
    assert_eq!(again, tree);
    world.victim.assert_untouched();
}

/// Runs `work` in a thread for which the system answers `calls` with
/// `errno`.
fn while_failing<T: Send>(
    calls: &[i64],
    errno: rustix::io::Errno,
    work: impl FnOnce() -> T + Send,
) -> T {
    use seccompiler::{BpfProgram, SeccompAction, SeccompFilter, TargetArch};
    let filter: BpfProgram = SeccompFilter::new(
        calls.iter().map(|call| (*call, Vec::new())).collect(),
        SeccompAction::Allow,
        SeccompAction::Errno(errno.raw_os_error().unsigned_abs()),
        TargetArch::try_from(std::env::consts::ARCH).unwrap(),
    )
    .unwrap()
    .try_into()
    .unwrap();
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                seccompiler::apply_filter(&filter).unwrap();
                work()
            })
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}

/// The numbers of `renameat` and `renameat2`, and of `mkdirat`.
const RENAMES: [i64; 2] = if cfg!(target_arch = "x86_64") {
    [264, 316]
} else {
    [38, 276]
};
const MKDIRAT: i64 = if cfg!(target_arch = "x86_64") {
    258
} else {
    34
};

/// A run that ended well and left one page.
fn ended_with_a_page(world: &World) -> Run {
    let run = Run::new(world);
    world.done(run.start());
    let user = world.uid_of(&run.data_dir);
    let page = run.scratch.join("output/index.html");
    std::fs::write(&page, b"<p>report</p>").unwrap();
    chown(
        &page,
        Owner {
            uid: user,
            gid: user,
        },
    );
    run.end(world, "success", "exited", "0");
    run
}

/// The run cannot be finished, for a fault of the system that is named.
fn cannot_finish(world: &World, run: &Run, word: &str) {
    match world.call(Operation::FinishRun {
        run_id: run.id,
        instance_id: run.instance.clone(),
        keep_output: true,
    }) {
        Outcome::Error { code, message } => {
            assert_eq!(code, HelperErrorCode::Failed, "{message}");
            assert!(message.contains(word), "{message}");
        }
        other => panic!("{other:?}"),
    }
}

/// A fault of the system while an output is taken over is an error, and the
/// output is still there: the next call takes it over. It was removed, and
/// the next call said that the run had left none.
#[test]
fn an_output_that_could_not_be_taken_over_is_taken_over_by_the_next_call() {
    // Before the copy, and when the finished copy is put in its place.
    for (calls, word) in [
        (&[MKDIRAT][..], "create the copy of the output"),
        (&RENAMES[..], "move the run's output aside"),
    ] {
        let world = run_world();
        let run = ended_with_a_page(&world);
        let (world, run) = while_failing(calls, rustix::io::Errno::IO, move || {
            for _ in 0..2 {
                cannot_finish(&world, &run, word);
            }
            (world, run)
        });
        let (_, tree) = run.finish(&world, true);
        let output = run.scratch.join("output");
        assert_eq!(
            tree,
            OutputTree::Accepted {
                path: output.clone(),
                size: 13,
                files: 1
            },
            "{word}"
        );
        assert_eq!(
            std::fs::read(output.join("index.html")).unwrap(),
            b"<p>report</p>"
        );
        assert!(!run.scratch.join("output.handed").exists());
        assert!(!run.scratch.join("output.replaced").exists());
    }
}

/// A helper that was killed between the two renames left the finished copy
/// under its own name and no output. A next call that cannot look at the
/// copy does not say that there was none.
#[test]
fn a_copy_that_waits_and_cannot_be_looked_at_is_not_no_output() {
    let world = run_world();
    let run = ended_with_a_page(&world);
    let (world, run) = while_failing(&RENAMES, rustix::io::Errno::IO, move || {
        cannot_finish(&world, &run, "Input/output error");
        (world, run)
    });
    let output = run.scratch.join("output");
    std::fs::rename(&output, run.scratch.join("output.replaced")).unwrap();
    assert!(run.scratch.join("output.handed/index.html").exists());
    let (world, run) = while_failing(&RENAMES, rustix::io::Errno::IO, move || {
        cannot_finish(&world, &run, "Input/output error");
        (world, run)
    });
    let (_, tree) = run.finish(&world, true);
    assert!(matches!(tree, OutputTree::Accepted { .. }), "{tree:?}");
    assert!(output.join("index.html").exists());
}

/// The answer to a call that refused an output may not reach the Hub. Asked
/// again, the helper gives the same refusal, though the output is gone; it
/// said that there had been none. A refusal that cannot be recorded removes
/// nothing.
#[test]
fn a_refusal_whose_answer_was_not_heard_is_given_again() {
    let world = run_world();
    let run = ended_with_a_page(&world);
    let output = run.scratch.join("output");
    symlink("/etc/passwd", output.join("link.html")).unwrap();
    let (world, run) = while_failing(&RENAMES, rustix::io::Errno::IO, move || {
        cannot_finish(&world, &run, "cannot record a refusal");
        (world, run)
    });
    assert!(output.join("index.html").exists());
    let (_, first) = run.finish(&world, true);
    assert!(
        matches!(&first, OutputTree::Refused { reason } if reason.contains("a symbolic link")),
        "{first:?}"
    );
    assert!(!output.exists());
    assert_eq!(run.finish(&world, true).1, first);
    // Asked not to keep it, there is nothing to say of it.
    assert_eq!(run.finish(&world, false).1, OutputTree::None);
    world.done(run.remove());
    assert!(!run.run_dir.join("result").exists());
}

#[test]
fn an_output_that_holds_anything_but_files_and_directories_is_refused_and_removed() {
    type Plant = Box<dyn Fn(&Path, &Victim)>;
    let cases: Vec<(&str, Plant)> = vec![
        (
            "a symbolic link",
            Box::new(|out, victim| symlink(&victim.file, out.join("shadow.html")).unwrap()),
        ),
        (
            "a symbolic link",
            Box::new(|out, victim| symlink(&victim.dir, out.join("assets")).unwrap()),
        ),
        (
            "hard link",
            Box::new(|out, victim| std::fs::hard_link(&victim.file, out.join("shadow")).unwrap()),
        ),
        (
            "set-user-id",
            Box::new(|out, _| {
                std::fs::write(out.join("sh"), b"#!/bin/sh\n").unwrap();
                chmod(&out.join("sh"), 0o4755);
            }),
        ),
        (
            "a named pipe",
            Box::new(|out, _| {
                rustix::fs::mknodat(
                    rustix::fs::CWD,
                    out.join("pipe"),
                    rustix::fs::FileType::Fifo,
                    rustix::fs::Mode::from_bits_truncate(0o644),
                    0,
                )
                .unwrap();
            }),
        ),
        (
            "a socket",
            Box::new(|out, _| {
                std::os::unix::net::UnixListener::bind(out.join("s")).unwrap();
            }),
        ),
        (
            "belongs to user",
            Box::new(|out, _| std::fs::write(out.join("roots.html"), b"x").unwrap()),
        ),
    ];
    for (n, (word, plant)) in cases.iter().enumerate() {
        let world = run_world();
        let run = Run::new(&world);
        world.done(run.start());
        let user = world.uid_of(&run.data_dir);
        let output = run.scratch.join("output");
        std::fs::write(output.join("index.html"), b"<p>report</p>").unwrap();
        chown(
            &output.join("index.html"),
            Owner {
                uid: user,
                gid: user,
            },
        );
        plant(&output, &world.victim);
        // The planted entry belongs to the run's user, as if the run
        // had made it; the last case stays root's.
        if *word != "belongs to user" {
            for entry in walk(&output).into_iter().skip(1) {
                if entry.file_name().is_some_and(|n| n != "shadow") {
                    chown(
                        &entry,
                        Owner {
                            uid: user,
                            gid: user,
                        },
                    );
                }
            }
        }
        // Changing the owner clears the bit: set it as the run would.
        if output.join("sh").exists() {
            chmod(&output.join("sh"), 0o4755);
        }
        run.end(&world, "success", "exited", "0");
        let (_, tree) = run.finish(&world, true);
        match &tree {
            OutputTree::Refused { reason } => {
                assert!(reason.contains(word), "case {n}: {reason}");
            }
            other => panic!("case {n}: {other:?}"),
        }
        assert!(
            !output.exists(),
            "case {n}: the refused output is still there"
        );
        // A hard link to the victim raised its link count while it
        // existed; nothing else about it may have changed.
        world.victim.assert_untouched();
    }
}

#[test]
fn an_output_over_the_operators_limit_is_too_large_and_removed() {
    let world = run_world_with(|policy| {
        policy.output_limits = openseat_helper::output::OutputLimits {
            files: 3,
            bytes: 100,
        };
    });
    for (word, files, bytes) in [("output_files", 5, 1), ("output_size", 1, 500)] {
        let run = Run::new(&world);
        world.done(run.start());
        let user = world.uid_of(&run.data_dir);
        let output = run.scratch.join("output");
        for n in 0..files {
            let file = output.join(format!("{n}.html"));
            std::fs::write(&file, vec![b'x'; bytes]).unwrap();
            chown(
                &file,
                Owner {
                    uid: user,
                    gid: user,
                },
            );
        }
        run.end(&world, "success", "exited", "0");
        let (_, tree) = run.finish(&world, true);
        assert!(
            matches!(&tree, OutputTree::TooLarge { reason } if reason.contains(word)),
            "{tree:?}"
        );
        assert!(!output.exists());
    }
}

#[test]
fn the_output_of_a_run_that_did_not_succeed_is_removed() {
    let world = run_world();
    for (result, keep) in [("exit-code", true), ("timeout", true), ("success", false)] {
        let run = Run::new(&world);
        world.done(run.start());
        let user = world.uid_of(&run.data_dir);
        let file = run.scratch.join("output/index.html");
        std::fs::write(&file, b"half").unwrap();
        chown(
            &file,
            Owner {
                uid: user,
                gid: user,
            },
        );
        let status = if result == "success" { "0" } else { "1" };
        run.end(&world, result, "exited", status);
        let (_, tree) = run.finish(&world, keep);
        assert_eq!(tree, OutputTree::None, "{result}");
        assert!(!run.scratch.join("output").exists());
        assert!(!run.scratch.join("work").exists());
    }
}

#[test]
fn a_run_with_a_value_the_helper_did_not_prepare_is_refused() {
    type Change = Box<dyn Fn(&World, &Run, &mut Operation)>;
    macro_rules! set {
        ($field:ident, $value:expr) => {
            Box::new(|world: &World, run: &Run, op: &mut Operation| {
                let _ = (world, run);
                if let Operation::StartRun { $field, .. } = op {
                    *$field = $value(world, run);
                }
            }) as Change
        };
    }
    let cases: Vec<(HelperErrorCode, &str, Change)> = vec![
        (
            HelperErrorCode::Invalid,
            "not a configured tool",
            set!(tool_paths, |_: &World, _: &Run| vec!["/usr/bin".into()]),
        ),
        (
            HelperErrorCode::Invalid,
            "not a configured tool",
            set!(tool_paths, |w: &World, _: &Run| vec![w.victim.dir.clone()]),
        ),
        (
            HelperErrorCode::Invalid,
            "time limit",
            set!(timeout_ms, |_: &World, _: &Run| 7 * 3_600_000),
        ),
        (
            HelperErrorCode::Invalid,
            "working copy",
            set!(workdir, |w: &World, _: &Run| w.victim.dir.clone()),
        ),
        (
            HelperErrorCode::Invalid,
            "bundle",
            set!(bundle_path, |w: &World, _: &Run| w.victim.dir.clone()),
        ),
        (
            HelperErrorCode::Invalid,
            "environment file",
            set!(env_file, |w: &World, _: &Run| w.victim.file.clone()),
        ),
        // The working copy was swapped for a link to another directory.
        (
            HelperErrorCode::Refused,
            "link",
            Box::new(|world, run, _| {
                std::fs::remove_dir_all(run.scratch.join("work")).unwrap();
                symlink(&world.victim.dir, run.scratch.join("work")).unwrap();
            }),
        ),
        // The output directory was swapped for a link.
        (
            HelperErrorCode::Refused,
            "link",
            Box::new(|world, run, _| {
                std::fs::remove_dir(run.scratch.join("output")).unwrap();
                symlink(&world.victim.dir, run.scratch.join("output")).unwrap();
            }),
        ),
        // A file inside the working copy is a hard link to a root file.
        (
            HelperErrorCode::Refused,
            "hard link",
            Box::new(|world, run, _| {
                std::fs::hard_link(&world.victim.file, run.scratch.join("work/doc/x")).unwrap();
            }),
        ),
        // The output directory already holds something.
        (
            HelperErrorCode::Refused,
            "not empty",
            Box::new(|_, run, _| {
                std::fs::write(run.scratch.join("output/index.html"), b"old").unwrap();
                chown(&run.scratch.join("output/index.html"), HUB);
            }),
        ),
        // The result directory was made by someone else.
        (
            HelperErrorCode::Refused,
            "result directory",
            Box::new(|_, run, _| {
                std::fs::create_dir(run.run_dir.join("result")).unwrap();
                chown(&run.run_dir.join("result"), HUB);
            }),
        ),
        // The runtime directory is a link.
        (
            HelperErrorCode::Refused,
            "link",
            Box::new(|world, run, _| {
                std::fs::remove_dir_all(&run.run_dir).unwrap();
                symlink(&world.victim.dir, &run.run_dir).unwrap();
            }),
        ),
    ];
    for (n, (code, word, change)) in cases.iter().enumerate() {
        let world = run_world();
        let run = Run::new(&world);
        let mut operation = run.start();
        change(&world, &run, &mut operation);
        match world.call(operation) {
            Outcome::Ok { reply } => panic!("case {n} was done: {reply:?}"),
            Outcome::Error { code: got, message } => {
                assert_eq!(got, *code, "case {n}: {message}");
                assert!(message.contains(word), "case {n}: {message}");
            }
        }
        assert!(world.started().is_empty(), "case {n}: a unit was started");
        world.victim.assert_untouched();
    }
}

#[test]
fn a_run_that_is_still_going_is_not_removed() {
    let world = run_world();
    let run = Run::new(&world);
    world.done(run.start());
    world.refused(run.remove(), HelperErrorCode::Refused, "still running");
    assert!(run.scratch.join("work").exists());
    // Stopping it is the ordinary `stop`, by the run's unit name.
    world.done(Operation::Stop {
        unit: run.unit(),
        grace_ms: 0,
    });
    assert_eq!(world.done(run.remove()), Reply::Done);
    assert!(!run.scratch.join("work").exists());
}

fn start_resolve(build: BuildId, key: &str, dir: &Path, version: &str) -> Operation {
    Operation::StartResolve {
        resolve_id: build,
        environment_key: key.to_owned(),
        package_file: dir.join("project/requirements.txt"),
        python_version: version.to_owned(),
        interpreter_path: INTERPRETER.into(),
        proxy_port: 3128,
    }
}

#[test]
fn a_resolution_reads_only_requirement_lines_and_runs_in_a_build_sandbox() {
    let world = World::new();
    let (build, key, dir) = hub_build(&world, "requirements.txt");
    let out = world.data.join("envs").join(&key);
    let package_file = dir.join("project/requirements.txt");
    let start = |version: &str| start_resolve(build, &key, &dir, version);

    // Not before `prepare_build`.
    world.refused(start("3.12"), Refused, "prepare_build");
    world.done(Operation::PrepareBuild {
        build_id: build,
        environment_key: key.clone(),
    });
    let user = world.uid_of(&dir);
    assert_eq!(world.uid_of(&out), user);
    let (_proxy_dir, _proxy) = hub_proxy(&world, build);

    // A version that is not one, and the package file anywhere else.
    world.refused(start("3.12 --index-url x"), Invalid, "Python version");
    let mut elsewhere = start("3.12");
    if let Operation::StartResolve { package_file, .. } = &mut elsewhere {
        *package_file = world.data.join("hub.db");
    }
    world.refused(elsewhere, Invalid, "package file");

    // A package file with an option, a link, or of another owner: refused,
    // and nothing starts.
    std::fs::write(
        &package_file,
        "fastapi\n--index-url https://evil.example/simple\n",
    )
    .unwrap();
    chown(
        &package_file,
        Owner {
            uid: user,
            gid: user,
        },
    );
    world.refused(start("3.12"), Refused, "line 2");
    std::fs::remove_file(&package_file).unwrap();
    symlink(&world.victim.file, &package_file).unwrap();
    world.refused(start("3.12"), Refused, "link");
    std::fs::remove_file(&package_file).unwrap();
    std::fs::write(&package_file, "fastapi==0.115.0\n").unwrap();
    chown(&package_file, HUB);
    world.refused(start("3.12"), Refused, "");
    assert!(world.started().is_empty(), "a refused resolution started");
    world.victim.assert_untouched();

    // A file of requirement lines starts the unit of a build with one
    // command, `uv pip compile`, under the relay.
    chown(
        &package_file,
        Owner {
            uid: user,
            gid: user,
        },
    );
    world.done(start("3.12"));
    let started = world.started();
    let unit = &started[0].unit;
    assert_eq!(unit.name, build_unit(build));
    assert_eq!(unit.get("User"), Some(&Value::Str(user.to_string())));
    assert_eq!(unit.get("PrivateNetwork"), Some(&Value::Bool(true)));
    let Some(Value::Exec(commands)) = unit.get("ExecStartEx") else {
        panic!()
    };
    assert_eq!(commands.len(), 1);
    let argv = &commands[0].argv;
    assert_eq!(argv[5..8], ["--", "relay", "3128"]);
    let compile = argv.iter().position(|a| a == "compile").unwrap();
    assert_eq!(argv[compile + 1], "requirements.txt");
    assert!(!argv.contains(&"--no-build".to_owned()));
    // The lockfile goes to the output file only, not into the log.
    assert!(argv.contains(&"--quiet".to_owned()));
    // What uv reads is the helper's copy of the checked bytes: root's,
    // read-only, not the build user's file any more.
    let meta = std::fs::symlink_metadata(&package_file).unwrap();
    assert_eq!(meta.uid(), rustix::process::geteuid().as_raw());
    assert_eq!(meta.mode() & 0o7777, 0o444);
    assert_eq!(meta.nlink(), 1);
    assert_eq!(
        std::fs::read_to_string(&package_file).unwrap(),
        "fastapi==0.115.0\n"
    );
    assert!(argv.contains(&out.join("pylock.toml").to_string_lossy().into_owned()));

    // A request of version 2 cannot name it.
    let request = Request {
        version: 2,
        id: 99,
        operation: start("3.12"),
    };
    let response = world.helper.handle(
        &request,
        Caller {
            uid: Some(HUB.uid),
            pid: Some(1),
        },
    );
    match response.outcome {
        Outcome::Error { code, message } => {
            assert_eq!(code, Invalid);
            assert!(message.contains("version 3"), "{message}");
        }
        other => panic!("{other:?}"),
    }
}

// ---- Protocol 4: the three operations of a move (C78, C99) ----

/// The neutral form of a space in the world's data directory.
fn neutral(world: &World, space: SpaceId) -> PathBuf {
    world.data.join("moving").join(space.to_string())
}

/// The target prepared the space before the neutral form came: as a kind
/// does whose `moving` is filled after its `prepare_space`. One helper
/// plays both ends, and `prepare_space` refuses while a neutral form is
/// there (J9), so the form is put aside meanwhile.
fn prepare_before_the_neutral_form(world: &World, space: SpaceId) -> PathBuf {
    let moving = neutral(world, space);
    let aside = moving.with_file_name("aside");
    std::fs::rename(&moving, &aside).unwrap();
    let prepared = world.prepare_space(space);
    std::fs::rename(&aside, &moving).unwrap();
    prepared
}

/// What every request of another kind than the move's own answers while
/// a move of the space is not finished (J9).
const UNFINISHED: &str = "a move of this space is not finished";

/// Gives every entry of `path`, links as links, to `owner`, and keeps
/// every mode (a change of owner clears set-id bits).
fn chown_tree(path: &Path, owner: Owner) {
    for entry in walk(path) {
        chown_keeping_mode(&entry, owner);
    }
}

fn chown_keeping_mode(path: &Path, owner: Owner) {
    let meta = std::fs::symlink_metadata(path).unwrap();
    chown(path, owner);
    if !meta.file_type().is_symlink() {
        chmod(path, meta.mode() & 0o7777);
    }
}

/// A space's data as its unit would leave it: modes 0600 and 0755, a link
/// leading out to the victim, a link to a directory outside, an empty
/// directory and a nested file. Everything is the space's user's.
fn fill_space(world: &World, data: &Path) -> Owner {
    let uid = world.uid_of(data);
    let user = Owner { uid, gid: uid };
    std::fs::write(data.join("private"), b"only the owner reads this").unwrap();
    chmod(&data.join("private"), 0o600);
    std::fs::write(data.join("tool"), b"#!/bin/sh\n").unwrap();
    chmod(&data.join("tool"), 0o755);
    symlink(&world.victim.file, data.join("out")).unwrap();
    symlink(&world.victim.dir, data.join("outdir")).unwrap();
    std::fs::create_dir(data.join("empty")).unwrap();
    std::fs::create_dir_all(data.join("a/b")).unwrap();
    std::fs::write(data.join("a/b/deep"), b"deep").unwrap();
    chmod(&data.join("a/b/deep"), 0o640);
    chown_tree(data, user);
    user
}

/// Every entry of the tree, by its path relative to the tree: its kind,
/// its mode and what a file holds or a link points to.
fn shape(tree: &Path) -> Vec<(PathBuf, u32, Vec<u8>)> {
    let mut out: Vec<_> = walk(tree)
        .into_iter()
        .skip(1)
        .map(|path| {
            let meta = std::fs::symlink_metadata(&path).unwrap();
            let what = if meta.file_type().is_symlink() {
                std::fs::read_link(&path)
                    .unwrap()
                    .into_os_string()
                    .into_encoded_bytes()
            } else if meta.is_file() {
                std::fs::read(&path).unwrap()
            } else {
                Vec::new()
            };
            let relative = path.strip_prefix(tree).unwrap().to_path_buf();
            (relative, meta.mode(), what)
        })
        .collect();
    out.sort();
    out
}

/// The owners of every entry of the tree, the top included.
fn owners(tree: &Path) -> std::collections::BTreeSet<(u32, u32)> {
    walk(tree)
        .iter()
        .map(|p| {
            let meta = std::fs::symlink_metadata(p).unwrap();
            (meta.uid(), meta.gid())
        })
        .collect()
}

fn path_of(reply: Reply) -> PathBuf {
    match reply {
        Reply::Path { path } => path,
        other => panic!("not a path: {other:?}"),
    }
}

fn empty_of(world: &World, space: SpaceId) -> bool {
    match world.done(Operation::SpaceDataEmpty { space_id: space }) {
        Reply::Empty { empty } => empty,
        other => panic!("not an answer about emptiness: {other:?}"),
    }
}

#[test]
fn a_space_is_handed_over_and_taken_back_unchanged() {
    let world = World::new();
    let space = SpaceId::new();
    let data = world.prepare_space(space);
    assert!(empty_of(&world, space), "a new space's data is empty");
    let user = fill_space(&world, &data);
    assert!(!empty_of(&world, space));
    let before = shape(&data);

    let moving = path_of(world.done(Operation::HandOverSpace { space_id: space }));
    assert_eq!(moving, neutral(&world, space));
    assert!(!data.exists(), "no data is left with the kind");
    assert!(
        !data.parent().unwrap().exists(),
        "the space's directory is gone with it"
    );
    assert_eq!(shape(&moving), before, "modes, links and content are kept");
    assert_eq!(
        owners(&moving),
        [(HUB.uid, HUB.gid)].into(),
        "every entry, links included, is the Hub's user's"
    );
    world.victim.assert_untouched();
    // Nothing of the space is left here, but the data is not gone: it is
    // not answered "empty" while it is in `moving` (J9).
    world.refused(
        Operation::SpaceDataEmpty { space_id: space },
        HelperErrorCode::Refused,
        UNFINISHED,
    );
    // A second call confirms.
    assert_eq!(
        path_of(world.done(Operation::HandOverSpace { space_id: space })),
        moving
    );

    let taken = path_of(world.done(Operation::TakeSpace { space_id: space }));
    assert_eq!(taken, data);
    assert!(!moving.exists(), "the neutral form is gone");
    assert_eq!(shape(&data), before);
    let given = owners(&data);
    assert_eq!(given.len(), 1, "{given:?}");
    let (uid, gid) = given.into_iter().next().unwrap();
    assert!(
        (FIRST_ID..=LAST_ID).contains(&uid) && gid == uid,
        "{uid}:{gid}"
    );
    // The id is the space's again: a later space gets another one.
    let other = world.prepare_space(SpaceId::new());
    assert_ne!(world.uid_of(&other), uid);
    let _ = user;
    // A second take confirms, and the space is not empty.
    assert_eq!(
        path_of(world.done(Operation::TakeSpace { space_id: space })),
        data
    );
    assert!(!empty_of(&world, space));
    world.victim.assert_untouched();
}

#[test]
fn a_link_leading_out_is_given_as_a_link_and_its_target_is_untouched() {
    let world = World::new();
    let space = SpaceId::new();
    let data = world.prepare_space(space);
    fill_space(&world, &data);
    let moving = path_of(world.done(Operation::HandOverSpace { space_id: space }));
    for link in ["out", "outdir"] {
        let meta = std::fs::symlink_metadata(moving.join(link)).unwrap();
        assert!(meta.file_type().is_symlink());
        assert_eq!((meta.uid(), meta.gid()), (HUB.uid, HUB.gid));
    }
    world.victim.assert_untouched();
    world.done(Operation::TakeSpace { space_id: space });
    let meta = std::fs::symlink_metadata(data.join("out")).unwrap();
    assert!(meta.file_type().is_symlink());
    assert_eq!(meta.uid(), world.uid_of(&data));
    world.victim.assert_untouched();
}

/// What one hostile entry is, and how it is planted in a space's data.
type Hostile = Box<dyn Fn(&Path, &Victim)>;

/// A hard link whose names all lie in the tree is given; one with a name
/// outside it is not (C117(5), below).
#[test]
fn a_fifo_a_device_a_set_id_file_a_hard_link_or_a_stranger_s_file_stop_the_walk() {
    let mut cases: Vec<(&str, Hostile)> = vec![
        (
            "a socket, a pipe or a device",
            Box::new(|data, _| {
                rustix::fs::mknodat(
                    rustix::fs::CWD,
                    data.join("pipe"),
                    rustix::fs::FileType::Fifo,
                    rustix::fs::Mode::from_bits_truncate(0o644),
                    0,
                )
                .unwrap();
            }),
        ),
        (
            "set-user-id",
            Box::new(|data, _| {
                std::fs::write(data.join("sh"), b"#!/bin/sh\n").unwrap();
                chmod(&data.join("sh"), 0o4755);
            }),
        ),
        (
            "set-user-id",
            Box::new(|data, _| {
                std::fs::create_dir(data.join("shared")).unwrap();
                chmod(&data.join("shared"), 0o2775);
            }),
        ),
        (
            "outside the tree",
            Box::new(|data, victim| {
                std::fs::create_dir(data.join("deep")).unwrap();
                std::fs::hard_link(&victim.file, data.join("deep/shadow")).unwrap();
            }),
        ),
        (
            "control character",
            Box::new(|data, _| std::fs::write(data.join("a\nb"), b"").unwrap()),
        ),
    ];
    // A device, where this machine lets root make one.
    let probe = tempfile::tempdir().unwrap();
    let device = rustix::fs::mknodat(
        rustix::fs::CWD,
        probe.path().join("null"),
        rustix::fs::FileType::CharacterDevice,
        rustix::fs::Mode::from_bits_truncate(0o666),
        rustix::fs::makedev(1, 3),
    );
    if device.is_ok() {
        cases.push((
            "a socket, a pipe or a device",
            Box::new(|data, _| {
                rustix::fs::mknodat(
                    rustix::fs::CWD,
                    data.join("null"),
                    rustix::fs::FileType::CharacterDevice,
                    rustix::fs::Mode::from_bits_truncate(0o666),
                    rustix::fs::makedev(1, 3),
                )
                .unwrap();
            }),
        ));
    } else {
        eprintln!("NOT TRIED HERE: a device in the tree; this machine refuses mknod: {device:?}");
    }
    for (n, (word, plant)) in cases.iter().enumerate() {
        let world = World::new();
        let space = SpaceId::new();
        let data = world.prepare_space(space);
        let user = fill_space(&world, &data);
        plant(&data, &world.victim);
        // Everything planted is the space's user's, but the victim's own
        // name, which keeps its owner through its other name.
        for entry in walk(&data) {
            if std::fs::symlink_metadata(&entry).unwrap().ino()
                != std::fs::metadata(&world.victim.file).unwrap().ino()
            {
                chown_keeping_mode(&entry, user);
            }
        }
        let before = (shape(&data), owners(&data));
        world.refused(
            Operation::HandOverSpace { space_id: space },
            HelperErrorCode::Refused,
            word,
        );
        // Checked before anything changed: the data is where it was, as
        // it was, and nothing is in `moving`.
        assert_eq!((shape(&data), owners(&data)), before, "case {n}");
        assert!(!neutral(&world, space).exists(), "case {n}");
        world.victim.assert_untouched();

        // The same entry in a neutral form stops a take, and the neutral
        // form stays the Hub's.
        let moving = neutral(&world, space);
        std::fs::remove_dir_all(&data).unwrap();
        std::fs::create_dir_all(&moving).unwrap();
        fill_space(&world, &moving);
        plant(&moving, &world.victim);
        for entry in walk(&moving) {
            if std::fs::symlink_metadata(&entry).unwrap().ino()
                != std::fs::metadata(&world.victim.file).unwrap().ino()
            {
                chown_keeping_mode(&entry, HUB);
            }
        }
        chmod(&moving, 0o700);
        world.refused(
            Operation::TakeSpace { space_id: space },
            HelperErrorCode::Refused,
            word,
        );
        assert!(moving.exists() && !data.exists(), "case {n}");
        assert_eq!(world.uid_of(&moving), HUB.uid, "case {n}");
        world.victim.assert_untouched();
    }
}

#[test]
fn an_entry_of_another_user_stops_the_walk_and_root_s_files_are_never_given() {
    let world = World::new();
    let space = SpaceId::new();
    let data = world.prepare_space(space);
    fill_space(&world, &data);
    std::fs::write(data.join("roots"), b"x").unwrap();
    world.refused(
        Operation::HandOverSpace { space_id: space },
        HelperErrorCode::Refused,
        "belongs to user 0",
    );
    assert_eq!(world.uid_of(&data.join("roots")), 0);
    // A link of another user too, though it is only a link.
    std::fs::remove_file(data.join("roots")).unwrap();
    symlink("/etc/passwd", data.join("strange")).unwrap();
    chown(&data.join("strange"), HUB);
    std::fs::write(data.join("hubs"), b"x").unwrap();
    // Another user of the range, never the space's own: the helper
    // chooses the space's id from the same four, and a stranger that is
    // the giver is no stranger (the test failed one run in four when it
    // named 61186 whatever the space's id was).
    let space_uid = world.uid_of(&data);
    let stranger = (FIRST_ID..=LAST_ID).find(|id| *id != space_uid).unwrap();
    chown(
        &data.join("hubs"),
        Owner {
            uid: stranger,
            gid: stranger,
        },
    );
    world.refused(
        Operation::HandOverSpace { space_id: space },
        HelperErrorCode::Refused,
        "neither the giver nor the receiver",
    );
}

#[test]
fn an_extended_attribute_stops_the_walk_and_an_acl_is_stripped() {
    let world = World::new();
    let space = SpaceId::new();
    let data = world.prepare_space(space);
    let user = fill_space(&world, &data);
    // An ACL that lets user 61186 read a file: version 2, then entries
    // of a tag, permissions and an id. USER_OBJ rw, USER 61186 r,
    // GROUP_OBJ none, MASK r, OTHER none.
    let mut acl = 2u32.to_le_bytes().to_vec();
    for (tag, perm, id) in [
        (0x01u16, 6u16, u32::MAX),
        (0x02, 4, 61186),
        (0x04, 0, u32::MAX),
        (0x10, 4, u32::MAX),
        (0x20, 0, u32::MAX),
    ] {
        acl.extend_from_slice(&tag.to_le_bytes());
        acl.extend_from_slice(&perm.to_le_bytes());
        acl.extend_from_slice(&id.to_le_bytes());
    }
    let acl_set = rustix::fs::setxattr(
        data.join("private"),
        "system.posix_acl_access",
        &acl,
        rustix::fs::XattrFlags::empty(),
    );
    let user_set = rustix::fs::setxattr(
        data.join("tool"),
        "user.origin",
        b"x",
        rustix::fs::XattrFlags::empty(),
    );
    if user_set.is_ok() {
        world.refused(
            Operation::HandOverSpace { space_id: space },
            HelperErrorCode::Refused,
            "extended attribute",
        );
        rustix::fs::removexattr(data.join("tool"), "user.origin").unwrap();
    } else {
        eprintln!("NOT TRIED HERE: a `user.` attribute; this file system refuses it: {user_set:?}");
    }
    let _ = user;
    let moving = path_of(world.done(Operation::HandOverSpace { space_id: space }));
    match acl_set {
        Ok(()) => {
            let mut buf = [0u8; 256];
            let left = rustix::fs::getxattr(
                moving.join("private"),
                "system.posix_acl_access",
                &mut buf[..],
            );
            assert_eq!(left, Err(rustix::io::Errno::NODATA), "the ACL is stripped");
        }
        Err(e) => eprintln!("NOT TRIED HERE: an ACL; this file system refuses it: {e}"),
    }
}

#[test]
fn an_interrupted_hand_over_is_finished_by_a_second_call() {
    let world = World::new();
    let space = SpaceId::new();
    let data = world.prepare_space(space);
    let user = fill_space(&world, &data);
    let before = shape(&data);
    // What a hand-over stopped halfway leaves: the data renamed, some
    // entries the Hub's, the top still the space's user's.
    let moving = neutral(&world, space);
    std::fs::create_dir_all(moving.parent().unwrap()).unwrap();
    chown(moving.parent().unwrap(), HUB);
    chmod(moving.parent().unwrap(), 0o700);
    std::fs::rename(&data, &moving).unwrap();
    for half in ["private", "out", "a/b/deep", "a/b"] {
        chown(&moving.join(half), HUB);
    }
    assert_eq!(owners(&moving).len(), 2);
    assert_eq!(world.uid_of(&moving), user.uid);
    // Nothing of the space starts meanwhile? It has no data directory.
    let again = path_of(world.done(Operation::HandOverSpace { space_id: space }));
    assert_eq!(again, moving);
    assert_eq!(owners(&moving), [(HUB.uid, HUB.gid)].into());
    assert_eq!(shape(&moving), before);
    world.victim.assert_untouched();
}

#[test]
fn an_interrupted_take_is_finished_by_a_second_call() {
    for top_given in [true, false] {
        let world = World::new();
        let space = SpaceId::new();
        let data = world.prepare_space(space);
        fill_space(&world, &data);
        let before = shape(&data);
        world.done(Operation::HandOverSpace { space_id: space });
        let moving = neutral(&world, space);
        // What a take stopped halfway leaves: the neutral form renamed
        // into place, and, if it got that far, the top and some entries
        // given to a user of the range.
        let home = data.parent().unwrap();
        std::fs::create_dir(home).unwrap();
        chmod(home, 0o755);
        std::fs::rename(&moving, &data).unwrap();
        let user = Owner {
            uid: 61185,
            gid: 61185,
        };
        if top_given {
            chown(&data, user);
            for half in ["tool", "outdir", "a"] {
                chown(&data.join(half), user);
            }
        }
        let taken = path_of(world.done(Operation::TakeSpace { space_id: space }));
        assert_eq!(taken, data);
        assert_eq!(shape(&data), before, "top given: {top_given}");
        let given = owners(&data);
        assert_eq!(given.len(), 1, "{given:?}");
        let (uid, _) = given.into_iter().next().unwrap();
        if top_given {
            assert_eq!(uid, user.uid, "the user that the first call chose");
        }
        assert!((FIRST_ID..=LAST_ID).contains(&uid));
        world.victim.assert_untouched();
    }
}

#[test]
fn a_move_is_refused_while_a_unit_of_the_space_runs_and_nothing_of_it_starts_meanwhile() {
    let world = World::new();
    let instance = Instance::new(&world);
    let uid = world.uid_of(&instance.data_dir);
    let unit = instance_unit(&instance.id);
    world.systemd.insert(
        UnitInfo {
            unit: unit.clone(),
            state: UnitState::Active,
            exit_code: None,
            signal: None,
            oom_killed: false,
        },
        Some(uid),
    );
    for operation in [
        Operation::SpaceDataEmpty {
            space_id: instance.space,
        },
        Operation::HandOverSpace {
            space_id: instance.space,
        },
    ] {
        world.refused(operation, HelperErrorCode::Refused, "known to systemd");
    }
    assert!(instance.data_dir.exists());
    // Ended, and still known to systemd: it still counts (C117(1)).
    world.systemd.set_state(&unit, UnitState::Failed, Some(1));
    world.refused(
        Operation::HandOverSpace {
            space_id: instance.space,
        },
        HelperErrorCode::Refused,
        "known to systemd",
    );
    // Forgotten: nothing of the space's user is left.
    world.systemd.reset_failed(&unit).unwrap();
    assert!(empty_of(&world, instance.space));
    world.done(Operation::HandOverSpace {
        space_id: instance.space,
    });
    // With the data handed over, nothing of the space starts (J9).
    world.refused(instance.start(), HelperErrorCode::Refused, UNFINISHED);
}

#[test]
fn a_take_needs_an_absent_or_empty_data_directory_and_keeps_an_empty_one_s_user() {
    let world = World::new();
    let space = SpaceId::new();
    let data = world.prepare_space(space);
    fill_space(&world, &data);
    world.done(Operation::HandOverSpace { space_id: space });
    // The target prepared the space and something wrote to it.
    let prepared = prepare_before_the_neutral_form(&world, space);
    let user = world.uid_of(&prepared);
    std::fs::write(prepared.join("new"), b"x").unwrap();
    chown(
        &prepared.join("new"),
        Owner {
            uid: user,
            gid: user,
        },
    );
    world.refused(
        Operation::TakeSpace { space_id: space },
        HelperErrorCode::Refused,
        "not empty",
    );
    assert!(neutral(&world, space).exists());
    std::fs::remove_file(prepared.join("new")).unwrap();
    world.done(Operation::TakeSpace { space_id: space });
    assert_eq!(owners(&data), [(user, user)].into());
    // Nothing to take, and nothing to hand over, are said as such.
    let other = SpaceId::new();
    world.refused(
        Operation::TakeSpace { space_id: other },
        HelperErrorCode::NotFound,
        "nothing",
    );
    world.refused(
        Operation::HandOverSpace { space_id: other },
        HelperErrorCode::NotFound,
        "no data directory",
    );
    assert!(empty_of(&world, other), "an absent directory is empty");
}

#[test]
fn a_neutral_form_planted_as_a_link_or_of_another_owner_is_refused() {
    let world = World::new();
    let space = SpaceId::new();
    let moving = neutral(&world, space);
    std::fs::create_dir_all(moving.parent().unwrap()).unwrap();
    chown(moving.parent().unwrap(), HUB);
    // A link where the neutral form should be.
    symlink(&world.victim.dir, &moving).unwrap();
    world.refused(
        Operation::TakeSpace { space_id: space },
        HelperErrorCode::Refused,
        "link",
    );
    std::fs::remove_file(&moving).unwrap();
    // A neutral form of root's: not handed over by anyone.
    std::fs::create_dir(&moving).unwrap();
    world.refused(
        Operation::TakeSpace { space_id: space },
        HelperErrorCode::Refused,
        "",
    );
    world.victim.assert_untouched();
}

#[test]
fn every_existing_operation_is_still_read_in_protocol_one_and_the_new_ones_only_in_four() {
    let world = World::new();
    let caller = Caller {
        uid: Some(HUB.uid),
        pid: Some(1),
    };
    let space = SpaceId::new();
    let build = BuildId::new();
    let run = openseat_types::id::RunId::new();
    let instance = Instance::new(&world);
    let key = "b".repeat(64);
    let existing = vec![
        instance.start(),
        Operation::Stop {
            unit: instance_unit(&instance.id),
            grace_ms: 0,
        },
        Operation::List,
        Operation::UnitStatus {
            unit: instance_unit(&instance.id),
        },
        Operation::PrepareSpace { space_id: space },
        Operation::RemoveSpace { space_id: space },
        Operation::PrepareBuild {
            build_id: build,
            environment_key: key.clone(),
        },
        Operation::RemoveBuild {
            build_id: build,
            environment_key: key.clone(),
        },
        Operation::FinishBuild {
            build_id: build,
            environment_key: key,
        },
        Operation::RunStatus {
            run_id: run,
            instance_id: instance.id.clone(),
        },
        Operation::FinishRun {
            run_id: run,
            instance_id: instance.id.clone(),
            keep_output: false,
        },
        Operation::RemoveRun {
            run_id: run,
            instance_id: instance.id.clone(),
        },
    ];
    for operation in existing {
        let name = operation.name();
        assert_eq!(operation.introduced_in(), 1, "{name}");
        assert_eq!(operation.version(), 2, "{name}");
        let response = world.helper.handle(
            &Request {
                version: 1,
                id: 9,
                operation,
            },
            caller,
        );
        assert_eq!(response.version, 1, "{name}");
        if let Outcome::Error { code, message } = &response.outcome {
            // Refused or not found for what is on the disk, never for
            // its version.
            assert_ne!(*code, HelperErrorCode::UnsupportedVersion, "{name}");
            assert!(!message.contains("protocol version"), "{name}: {message}");
        }
    }
    // The three of a move need version 4.
    for operation in [
        Operation::SpaceDataEmpty { space_id: space },
        Operation::HandOverSpace { space_id: space },
        Operation::TakeSpace { space_id: space },
    ] {
        let name = operation.name();
        for version in 1..4 {
            let response = world.helper.handle(
                &Request {
                    version,
                    id: 10,
                    operation: operation.clone(),
                },
                caller,
            );
            assert!(
                matches!(&response.outcome, Outcome::Error { code: HelperErrorCode::Invalid, message } if message.contains("protocol version 4")),
                "{name} in {version}: {response:?}"
            );
        }
    }
}

// ---- Protocol 4, after its root review (C117) ----

/// Puts a unit there as systemd would know it, running as `uid`.
fn known_unit(world: &World, unit: &str, state: UnitState, uid: u32) {
    world.systemd.insert(
        UnitInfo {
            unit: unit.to_owned(),
            state,
            exit_code: None,
            signal: None,
            oom_killed: false,
        },
        Some(uid),
    );
}

/// A process of the host as `/proc` shows it: its effective user `uid`.
fn plant_process(world: &World, pid: u32, uid: u32) -> PathBuf {
    let dir = world.helper.policy().proc_dir.join(pid.to_string());
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(
        dir.join("status"),
        format!("Name:\tpython\nUid:\t0\t{uid}\t0\t0\nGid:\t0\t0\t0\t0\n"),
    )
    .unwrap();
    set_state(&dir, 'S');
    dir
}

/// The state of a planted process (`S` sleeping, `Z` a zombie), in its
/// `/proc/<pid>/stat`, with the same start time.
fn set_state(process: &Path, state: char) {
    let pid = process.file_name().unwrap().to_str().unwrap();
    std::fs::write(
        process.join("stat"),
        format!("{pid} (python) {state} 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 777 0 0\n"),
    )
    .unwrap();
}

/// Puts a planted process into `unit`'s control group, as
/// `/proc/<pid>/cgroup` shows it.
fn in_unit(process: &Path, unit: &str) {
    std::fs::write(process.join("cgroup"), format!("0::/system.slice/{unit}\n")).unwrap();
}

#[test]
fn a_move_is_refused_while_any_unit_or_process_of_the_space_s_user_is_there() {
    let world = World::new();
    let space = SpaceId::new();
    let data = world.prepare_space(space);
    fill_space(&world, &data);
    let uid = world.uid_of(&data);
    let instance = InstanceId::new();
    // A run, a unit of a kind no name pattern of the helper knows, an
    // instance that exited and remains (`RemainAfterExit`, children left
    // in its control group), a failed build: each is the space's user's.
    let units = [
        (run_unit(&instance), UnitState::Active),
        (
            "openseat-zz-a-later-kind.service".to_owned(),
            UnitState::Active,
        ),
        (instance_unit(&instance), UnitState::Exited),
        (build_unit(BuildId::new()), UnitState::Failed),
    ];
    for (unit, state) in &units {
        known_unit(&world, unit, *state, uid);
        for operation in [
            Operation::SpaceDataEmpty { space_id: space },
            Operation::HandOverSpace { space_id: space },
        ] {
            world.refused(operation, HelperErrorCode::Refused, unit);
        }
        assert!(data.join("private").exists(), "{unit}");
        assert!(!neutral(&world, space).exists(), "{unit}");
        world.systemd.reset_failed(unit).unwrap();
    }
    // A process of the user that no unit holds.
    let process = plant_process(&world, 4242, uid);
    world.refused(
        Operation::HandOverSpace { space_id: space },
        HelperErrorCode::Refused,
        "process 4242",
    );
    std::fs::remove_dir_all(process).unwrap();
    world.done(Operation::HandOverSpace { space_id: space });
    // A take into an empty data directory keeps its user, and a unit of
    // that user refuses it.
    let prepared = prepare_before_the_neutral_form(&world, space);
    let target = world.uid_of(&prepared);
    known_unit(&world, &run_unit(&instance), UnitState::Active, target);
    world.refused(
        Operation::TakeSpace { space_id: space },
        HelperErrorCode::Refused,
        "known to systemd",
    );
    assert!(neutral(&world, space).exists());
    world.systemd.reset_failed(&run_unit(&instance)).unwrap();
    world.done(Operation::TakeSpace { space_id: space });
    world.victim.assert_untouched();
}

#[test]
fn the_id_of_a_run_or_of_any_unit_systemd_knows_is_given_to_no_other_space() {
    let world = World::new();
    let instance = InstanceId::new();
    known_unit(&world, &run_unit(&instance), UnitState::Active, FIRST_ID);
    known_unit(
        &world,
        "openseat-zz-a-later-kind.service",
        UnitState::Exited,
        FIRST_ID + 1,
    );
    known_unit(
        &world,
        &instance_unit(&instance),
        UnitState::Failed,
        FIRST_ID + 2,
    );
    let data = world.prepare_space(SpaceId::new());
    assert_eq!(world.uid_of(&data), LAST_ID);
    match world.call(Operation::PrepareSpace {
        space_id: SpaceId::new(),
    }) {
        Outcome::Error { message, .. } => assert!(message.contains("in use"), "{message}"),
        Outcome::Ok { reply } => panic!("an id of a unit was given again: {reply:?}"),
    }
}

#[test]
fn a_neutral_form_swapped_right_before_a_take_renames_it_is_put_back_and_nothing_is_given() {
    let world = World::new();
    let space = SpaceId::new();
    let data = world.prepare_space(space);
    fill_space(&world, &data);
    let moving = path_of(world.done(Operation::HandOverSpace { space_id: space }));
    let aside = moving.with_extension("aside");
    let (m, a) = (moving.clone(), aside.clone());
    world.helper.on_move_step(move |step, _| {
        if step == MoveStep::BeforeTakeRename {
            // The Hub's user owns `moving` and renames in it at will.
            std::fs::rename(&m, &a).unwrap();
            std::fs::create_dir(&m).unwrap();
            std::fs::write(m.join("impostor"), b"x").unwrap();
            chown_tree(&m, HUB);
        }
    });
    world.refused(
        Operation::TakeSpace { space_id: space },
        HelperErrorCode::Refused,
        "replaced meanwhile",
    );
    assert!(moving.join("impostor").exists(), "what replaced it is back");
    assert!(!data.exists(), "nothing was taken");
    assert_eq!(
        owners(&aside),
        [(HUB.uid, HUB.gid)].into(),
        "the tree that was walked was not given"
    );
    assert_eq!(owners(&moving), [(HUB.uid, HUB.gid)].into());
    world.victim.assert_untouched();
}

#[test]
fn a_hand_over_removes_the_account_before_it_frees_the_id_and_under_the_lock() {
    let world = World::new();
    let space = SpaceId::new();
    let data = world.prepare_space(space);
    fill_space(&world, &data);
    let uid = world.uid_of(&data);
    let userdb = world.helper.policy().userdb.clone();
    openseat_helper::users::ensure_account(&userdb, &Prefix::default(), uid).unwrap();
    let account = userdb.join(format!("{uid}.user"));
    assert!(account.exists());
    let seen = Arc::new(Mutex::new(None));
    let (s, a) = (Arc::clone(&seen), account.clone());
    world.helper.on_move_step(move |step, helper| {
        if step == MoveStep::HandOverIdFreed {
            *s.lock().unwrap() = Some((a.exists(), helper.files_locked()));
        }
    });
    world.done(Operation::HandOverSpace { space_id: space });
    assert_eq!(
        *seen.lock().unwrap(),
        Some((false, true)),
        "(the account was there, the lock was held) when the id became free"
    );
    assert!(!account.exists());
}

#[test]
fn a_half_given_neutral_form_goes_with_its_space_and_a_take_of_nothing_makes_nothing() {
    let world = World::new();
    let space = SpaceId::new();
    let data = world.prepare_space(space);
    fill_space(&world, &data);
    let uid = world.uid_of(&data);
    let userdb = world.helper.policy().userdb.clone();
    openseat_helper::users::ensure_account(&userdb, &Prefix::default(), uid).unwrap();
    // The Hub's time is over part way through the walk.
    let moving = neutral(&world, space);
    let m = moving.clone();
    let asked = std::cell::Cell::new(0);
    let stop = || {
        if m.exists() {
            asked.set(asked.get() + 1);
        }
        asked.get() > 2
    };
    match world.call_until(Operation::HandOverSpace { space_id: space }, &stop) {
        Outcome::Error { code, message } => {
            assert_eq!(code, HelperErrorCode::Failed, "{message}");
            assert!(message.contains("asked again"), "{message}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        world.uid_of(&moving),
        uid,
        "half given: the top is the user's"
    );
    // The id is the half-given tree's until the space is removed.
    known_unit(
        &world,
        &run_unit(&InstanceId::new()),
        UnitState::Exited,
        uid,
    );
    world.refused(
        Operation::RemoveSpace { space_id: space },
        HelperErrorCode::Refused,
        "known to systemd",
    );
    assert!(moving.exists());
    for unit in world.systemd.units() {
        world.systemd.reset_failed(&unit).unwrap();
    }
    world.done(Operation::RemoveSpace { space_id: space });
    assert!(!moving.exists(), "the half-given tree went with its space");
    assert!(!data.parent().unwrap().exists());
    assert!(!userdb.join(format!("{uid}.user")).exists());
    world.victim.assert_untouched();

    // A take with nothing to take makes nothing.
    let fresh = World::new();
    let other = SpaceId::new();
    fresh.refused(
        Operation::TakeSpace { space_id: other },
        HelperErrorCode::NotFound,
        "nothing",
    );
    assert!(!fresh.data.join("spaces").join(other.to_string()).exists());
    assert!(!fresh.data.join("moving").exists());
}

#[test]
fn a_busy_space_is_answered_busy_and_a_walk_whose_caller_left_is_finished_when_asked_again() {
    let world = World::new();
    let space = SpaceId::new();
    let data = world.prepare_space(space);
    let user = fill_space(&world, &data);
    let userdb = world.helper.policy().userdb.clone();
    openseat_helper::users::ensure_account(&userdb, &Prefix::default(), user.uid).unwrap();
    let before = shape(&data);

    // The Hub's time is over part way through a hand-over: the walk stops
    // at the next entry, and the tree is left partly given.
    let moving = neutral(&world, space);
    let m = moving.clone();
    let stop = || m.exists() && owners(&m).contains(&(HUB.uid, HUB.gid));
    let Outcome::Error { code, message } =
        world.call_until(Operation::HandOverSpace { space_id: space }, &stop)
    else {
        panic!("the walk did not stop");
    };
    assert_eq!(code, HelperErrorCode::Failed, "{message}");
    let partly = owners(&moving);
    assert!(
        partly.contains(&(user.uid, user.gid)) && partly.contains(&(HUB.uid, HUB.gid)),
        "{partly:?}"
    );
    assert!(
        userdb.join(format!("{}.user", user.uid)).exists(),
        "the id is still the space's, and so is the account"
    );
    world.done(Operation::HandOverSpace { space_id: space });
    assert_eq!(owners(&moving), [(HUB.uid, HUB.gid)].into());
    assert_eq!(shape(&moving), before);
    assert!(
        !userdb.join(format!("{}.user", user.uid)).exists(),
        "no account is left"
    );

    // While a take works on the space, another move of it is busy, not
    // refused: the same request asked again later can succeed.
    let answers = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&answers);
    world.helper.on_move_step(move |step, helper| {
        if step == MoveStep::BeforeTakeRename {
            for operation in [
                Operation::HandOverSpace { space_id: space },
                Operation::TakeSpace { space_id: space },
                Operation::SpaceDataEmpty { space_id: space },
            ] {
                let request = Request {
                    version: PROTOCOL_VERSION,
                    id: 7,
                    operation,
                };
                let caller = Caller {
                    uid: Some(HUB.uid),
                    pid: Some(1),
                };
                seen.lock()
                    .unwrap()
                    .push(helper.handle(&request, caller).outcome);
            }
        }
    });
    // The take stopped too, and finished when asked again.
    let d = data.clone();
    // Once an entry beneath the top is the space's user's.
    let stop = || d.exists() && owners(&d).len() > 1 && walk(&d).len() > 1;
    let Outcome::Error { code, .. } =
        world.call_until(Operation::TakeSpace { space_id: space }, &stop)
    else {
        panic!("the take did not stop");
    };
    assert_eq!(code, HelperErrorCode::Failed);
    for outcome in answers.lock().unwrap().iter() {
        match outcome {
            Outcome::Error { code, message } => {
                assert_eq!(*code, HelperErrorCode::Busy, "{message}");
            }
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(answers.lock().unwrap().len(), 3);
    world.done(Operation::TakeSpace { space_id: space });
    assert_eq!(shape(&data), before);
    let taken = owners(&data);
    assert_eq!(taken.len(), 1, "{taken:?}");
    world.victim.assert_untouched();
}

#[test]
fn hard_links_inside_the_tree_and_a_socket_are_moved_with_it() {
    let world = World::new();
    let space = SpaceId::new();
    let data = world.prepare_space(space);
    let user = fill_space(&world, &data);
    std::fs::write(data.join("one"), b"1").unwrap();
    std::fs::hard_link(data.join("one"), data.join("a/two")).unwrap();
    std::fs::hard_link(data.join("one"), data.join("a/b/three")).unwrap();
    drop(std::os::unix::net::UnixListener::bind(data.join("sock")).unwrap());
    chown_tree(&data, user);
    let before = shape(&data);
    let moving = path_of(world.done(Operation::HandOverSpace { space_id: space }));
    assert_eq!(owners(&moving), [(HUB.uid, HUB.gid)].into());
    assert_eq!(shape(&moving), before);
    world.done(Operation::TakeSpace { space_id: space });
    assert_eq!(shape(&data), before);
    assert_eq!(owners(&data).len(), 1);
    let ino = |p: &str| std::fs::metadata(data.join(p)).unwrap().ino();
    assert_eq!(ino("one"), ino("a/two"));
    assert_eq!(ino("one"), ino("a/b/three"));
    assert_eq!(std::fs::metadata(data.join("one")).unwrap().nlink(), 3);
    assert!(std::os::unix::fs::FileTypeExt::is_socket(
        &std::fs::symlink_metadata(data.join("sock"))
            .unwrap()
            .file_type()
    ));
    world.victim.assert_untouched();
}

/// Whether the account of `uid` is in the test's user database.
fn has_account(world: &World, uid: u32) -> bool {
    let userdb = &world.helper.policy().userdb;
    userdb.join(format!("openseat-u{uid}.user")).exists()
        && userdb.join(format!("{uid}.user")).exists()
}

/// An id systemd gave to a dynamic user, an id the name service resolves
/// to an account the helper did not make, and an id a live process holds
/// are never chosen; the id that is chosen has its account from then on
/// (J1).
#[test]
fn an_id_of_a_dynamic_user_a_foreign_account_or_a_live_process_is_never_chosen() {
    let world = World::new();
    let policy = world.helper.policy();
    std::fs::create_dir(&policy.dynamic_uid_dir).unwrap();
    std::fs::write(policy.dynamic_uid_dir.join(FIRST_ID.to_string()), b"").unwrap();
    std::fs::write(
        policy.getent.with_file_name("passwd"),
        format!(
            "someone:x:{}:{}::/:/bin/false\n",
            FIRST_ID + 1,
            FIRST_ID + 1
        ),
    )
    .unwrap();
    plant_process(&world, 4242, FIRST_ID + 2);
    let data = world.prepare_space(SpaceId::new());
    assert_eq!(world.uid_of(&data), LAST_ID);
    // What systemd or a process holds is not even a candidate: the name
    // service is not asked about it, and no account of it is written.
    let asked = std::fs::read_to_string(policy.getent.with_file_name("asked")).unwrap();
    for held in [FIRST_ID, FIRST_ID + 2] {
        assert!(
            !asked.contains(&held.to_string()),
            "{held} was asked: {asked}"
        );
    }
    assert!(
        has_account(&world, LAST_ID),
        "the chosen id has its account"
    );
    for id in FIRST_ID..LAST_ID {
        assert!(!has_account(&world, id), "{id}");
    }
    match world.call(Operation::PrepareSpace {
        space_id: SpaceId::new(),
    }) {
        Outcome::Error { message, .. } => assert!(message.contains("in use"), "{message}"),
        Outcome::Ok { reply } => panic!("a held id was chosen: {reply:?}"),
    }
}

/// A group of the name service holds its id as a user does.
#[test]
fn an_id_of_a_foreign_group_is_never_chosen() {
    let world = World::new();
    let nss = world.helper.policy().getent.with_file_name("group");
    let lines: String = (FIRST_ID..LAST_ID)
        .map(|id| format!("team{id}:x:{id}:\n"))
        .collect();
    std::fs::write(nss, lines).unwrap();
    let data = world.prepare_space(SpaceId::new());
    assert_eq!(world.uid_of(&data), LAST_ID);
    match world.call(Operation::PrepareSpace {
        space_id: SpaceId::new(),
    }) {
        Outcome::Error { message, .. } => assert!(message.contains("in use"), "{message}"),
        Outcome::Ok { reply } => panic!("an id of a group was chosen: {reply:?}"),
    }
}

/// An account the helper made itself (a space removed before its id was
/// given out again) does not hold the id; an account of another name for
/// the same kind of id does.
#[test]
fn an_account_of_the_helper_s_own_does_not_hold_its_id() {
    let world = World::new();
    let lines: String = (FIRST_ID..=LAST_ID)
        .map(|id| {
            let name = if id == FIRST_ID {
                format!("someone-u{id}")
            } else {
                format!("openseat-u{id}")
            };
            format!("{name}:x:{id}:{id}::/:/usr/sbin/nologin\n")
        })
        .collect();
    std::fs::write(world.helper.policy().getent.with_file_name("passwd"), lines).unwrap();
    let chosen: std::collections::BTreeSet<u32> = (FIRST_ID + 1..=LAST_ID)
        .map(|_| world.uid_of(&world.prepare_space(SpaceId::new())))
        .collect();
    assert_eq!(chosen, (FIRST_ID + 1..=LAST_ID).collect());
    match world.call(Operation::PrepareSpace {
        space_id: SpaceId::new(),
    }) {
        Outcome::Error { message, .. } => assert!(message.contains("in use"), "{message}"),
        Outcome::Ok { reply } => panic!("the foreign account's id was chosen: {reply:?}"),
    }
}

/// A space busy longer than the policy's time says since when and what
/// holds it (C121 (5)).
#[test]
fn a_space_busy_for_long_says_since_when_and_what_holds_it() {
    let world = World::with(|policy| policy.busy_report_after = Duration::ZERO);
    let space = SpaceId::new();
    let data = world.prepare_space(space);
    let uid = world.uid_of(&data);
    let unit = instance_unit(&InstanceId::new());
    known_unit(&world, &unit, UnitState::Active, uid);
    world.systemd.set_active_state(&unit, "deactivating", true);
    let since = || match world.call(Operation::HandOverSpace { space_id: space }) {
        Outcome::Error { code, message } => {
            assert_eq!(code, HelperErrorCode::Busy, "{message}");
            assert!(message.contains(&format!("`{unit}`")), "{message}");
            let (_, since) = message
                .split_once("; busy since ")
                .unwrap_or_else(|| panic!("no time in: {message}"));
            since.split_once(" (").unwrap().0.to_owned()
        }
        other => panic!("{other:?}"),
    };
    let first = since();
    assert!(first.starts_with("20") && first.ends_with('Z'), "{first}");
    // Asked again a second later: since the same time.
    std::thread::sleep(Duration::from_millis(1100));
    assert_eq!(since(), first);
    // Within the time, nothing more is said.
    let quiet = World::new();
    let space = SpaceId::new();
    let data = quiet.prepare_space(space);
    known_unit(&quiet, &unit, UnitState::Active, quiet.uid_of(&data));
    quiet.systemd.set_active_state(&unit, "deactivating", true);
    match quiet.call(Operation::HandOverSpace { space_id: space }) {
        Outcome::Error { code, message } => {
            assert_eq!(code, HelperErrorCode::Busy, "{message}");
            assert!(!message.contains("busy since"), "{message}");
        }
        other => panic!("{other:?}"),
    }
}

/// systemd takes an id between the helper's look and its choice: the
/// helper writes the account first and looks again, and takes another id
/// (J1).
#[test]
fn an_id_systemd_takes_while_it_is_chosen_is_left_to_systemd() {
    let dynamic = std::cell::RefCell::new(PathBuf::new());
    let world = World::with(|policy| {
        // The name service is asked right before the account is written:
        // systemd takes the first id it is asked about.
        let script = format!(
            "#!/bin/sh\nshift\nmkdir -p '{dir}'\n: > '{dir}'/\"$1\"\nexit 2\n",
            dir = policy.dynamic_uid_dir.display()
        );
        std::fs::write(&policy.getent, script).unwrap();
        *dynamic.borrow_mut() = policy.dynamic_uid_dir.clone();
    });
    let data = world.prepare_space(SpaceId::new());
    let chosen = world.uid_of(&data);
    let taken: Vec<u32> = std::fs::read_dir(&*dynamic.borrow())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_str().unwrap().parse().unwrap())
        .collect();
    assert!(!taken.is_empty());
    assert!(!taken.contains(&chosen), "{chosen} is also systemd's");
    for id in taken {
        assert!(!has_account(&world, id), "the account of {id} was left");
    }
    assert!(has_account(&world, chosen));
}

/// Hostile names in systemd's directory count as their numbers at most:
/// a link is not followed, and a name that is not an id is nothing (J1).
#[test]
fn a_hostile_entry_of_the_dynamic_user_directory_changes_nothing_else() {
    let world = World::new();
    let dir = world.helper.policy().dynamic_uid_dir.clone();
    std::fs::create_dir(&dir).unwrap();
    symlink(&world.victim.dir, dir.join(FIRST_ID.to_string())).unwrap();
    symlink("/nonexistent", dir.join(format!("direct:{}", FIRST_ID + 1))).unwrap();
    for name in [
        "abc",
        "direct:",
        "direct:x",
        "61186junk",
        "-61187",
        "+61187",
        " 61187",
    ] {
        std::fs::write(dir.join(name), b"").unwrap();
    }
    let mut chosen: Vec<u32> = (0..2)
        .map(|_| world.uid_of(&world.prepare_space(SpaceId::new())))
        .collect();
    chosen.sort();
    assert_eq!(chosen, [FIRST_ID + 2, LAST_ID]);
    match world.call(Operation::PrepareSpace {
        space_id: SpaceId::new(),
    }) {
        Outcome::Error { message, .. } => assert!(message.contains("in use"), "{message}"),
        Outcome::Ok { reply } => panic!("a held id was chosen: {reply:?}"),
    }
    world.victim.assert_untouched();
}

/// When `/proc` hides the processes of other users, nothing that needs
/// them is done: a move, a choice of an id and a removal refuse and say
/// what to change (J2).
#[test]
fn a_proc_that_hides_other_users_processes_stops_moves_choices_and_removals() {
    let parent = rustix::process::getppid().map_or(1, |p| p.as_raw_nonzero().get() as u32);
    for hidden in [1, parent] {
        let world = World::new();
        let space = SpaceId::new();
        let data = world.prepare_space(space);
        fill_space(&world, &data);
        let before = shape(&data);
        std::fs::remove_dir_all(world.helper.policy().proc_dir.join(hidden.to_string())).unwrap();
        for operation in [
            Operation::SpaceDataEmpty { space_id: space },
            Operation::HandOverSpace { space_id: space },
            Operation::RemoveSpace { space_id: space },
            Operation::PrepareSpace {
                space_id: SpaceId::new(),
            },
        ] {
            world.refused(operation, HelperErrorCode::Refused, "hidepid");
        }
        assert_eq!(shape(&data), before, "nothing changed");
        assert!(!neutral(&world, space).exists());
        assert_eq!(
            std::fs::read_dir(world.data.join("spaces"))
                .unwrap()
                .count(),
            1,
            "no other space was prepared"
        );
        // A status without its `Uid:` line is not a process shown.
        let shown = world.helper.policy().proc_dir.join(hidden.to_string());
        std::fs::create_dir_all(&shown).unwrap();
        std::fs::write(shown.join("status"), "Name:\tinit\n").unwrap();
        world.refused(
            Operation::HandOverSpace { space_id: space },
            HelperErrorCode::Refused,
            "hidepid",
        );
    }
}

/// A take's undo puts back a substitute that is not a directory too: a
/// link or a file, put in place of the neutral form right before the take
/// renames it (J7).
#[test]
fn a_substitute_that_is_not_a_directory_is_put_back_by_a_take() {
    for kind in ["link", "file"] {
        let world = World::new();
        let space = SpaceId::new();
        let data = world.prepare_space(space);
        fill_space(&world, &data);
        let moving = path_of(world.done(Operation::HandOverSpace { space_id: space }));
        let aside = moving.with_extension("aside");
        let (m, a, target) = (moving.clone(), aside.clone(), world.victim.dir.clone());
        world.helper.on_move_step(move |step, _| {
            if step == MoveStep::BeforeTakeRename {
                std::fs::rename(&m, &a).unwrap();
                if kind == "link" {
                    symlink(&target, &m).unwrap();
                } else {
                    std::fs::write(&m, b"x").unwrap();
                }
                std::os::unix::fs::lchown(&m, Some(HUB.uid), Some(HUB.gid)).unwrap();
            }
        });
        world.refused(
            Operation::TakeSpace { space_id: space },
            HelperErrorCode::Refused,
            "put back",
        );
        let back = std::fs::symlink_metadata(&moving).unwrap();
        assert_eq!(back.file_type().is_symlink(), kind == "link", "{kind}");
        assert!(
            std::fs::symlink_metadata(&data).is_err(),
            "{kind}: nothing was taken"
        );
        assert!(
            !data.parent().unwrap().join("taking").exists(),
            "{kind}: the mark of the take went with the undo"
        );
        assert_eq!(owners(&aside), [(HUB.uid, HUB.gid)].into(), "{kind}");
        world.victim.assert_untouched();
    }
}

/// A unit or a process of the space's user that comes while the walk of
/// a hand-over runs stops the id from being freed: the last look is right
/// before the account goes (J8). The data was renamed by then, so the
/// answer is "failed", never "refused" (C121 (6)).
#[test]
fn a_unit_that_comes_during_a_hand_over_keeps_the_id_from_being_freed() {
    let world = World::new();
    let space = SpaceId::new();
    let data = world.prepare_space(space);
    fill_space(&world, &data);
    let uid = world.uid_of(&data);
    assert!(has_account(&world, uid));
    let moving = neutral(&world, space);
    let unit = run_unit(&InstanceId::new());
    let started = std::cell::Cell::new(false);
    // The walk asks `stop` for each entry; the unit comes once the data
    // has been renamed into `moving`.
    let stop = || {
        if moving.exists() && !started.get() {
            started.set(true);
            known_unit(&world, &unit, UnitState::Active, uid);
        }
        false
    };
    match world.call_until(Operation::HandOverSpace { space_id: space }, &stop) {
        Outcome::Error { code, message } => {
            assert_eq!(code, HelperErrorCode::Failed, "{message}");
            assert!(message.contains("known to systemd"), "{message}");
            assert!(message.contains("already renamed"), "{message}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(world.uid_of(&moving), uid, "the top is still the user's");
    assert!(has_account(&world, uid), "the account is kept");
    // Asked again while the unit is there: the data is half given, renamed
    // by the call before, and the answer is "failed" again.
    match world.call(Operation::HandOverSpace { space_id: space }) {
        Outcome::Error { code, message } => {
            assert_eq!(code, HelperErrorCode::Failed, "{message}");
            assert!(message.contains("known to systemd"), "{message}");
        }
        other => panic!("{other:?}"),
    }
    world.systemd.reset_failed(&unit).unwrap();
    world.done(Operation::HandOverSpace { space_id: space });
    assert_eq!(world.uid_of(&moving), HUB.uid);
    assert!(!has_account(&world, uid));
}

/// What a move left is not taken for an empty or a fresh space, and
/// nothing of the space starts on it: a hand-over that stopped half way,
/// and a take that stopped half way (J9).
#[test]
fn what_a_move_left_is_not_empty_is_not_prepared_again_and_starts_nothing() {
    let world = World::new();
    let instance = Instance::new(&world);
    let space = instance.space;
    fill_space(&world, &instance.data_dir);
    let home = instance.data_dir.parent().unwrap().to_path_buf();
    let moving = neutral(&world, space);
    let other_requests = |world: &World| {
        for operation in [
            Operation::SpaceDataEmpty { space_id: space },
            Operation::PrepareSpace { space_id: space },
            instance.start(),
        ] {
            world.refused(operation, HelperErrorCode::Refused, UNFINISHED);
        }
        assert!(world.systemd.started().is_empty(), "nothing was started");
    };

    // A hand-over stopped half way.
    let m = moving.clone();
    let asked = std::cell::Cell::new(0);
    let stop = || {
        if m.exists() {
            asked.set(asked.get() + 1);
        }
        asked.get() > 2
    };
    assert!(matches!(
        world.call_until(Operation::HandOverSpace { space_id: space }, &stop),
        Outcome::Error { .. }
    ));
    other_requests(&world);
    assert!(
        !instance.data_dir.exists(),
        "no new data directory was made"
    );
    world.done(Operation::HandOverSpace { space_id: space });
    other_requests(&world);

    // A take stopped half way: the top is the space's, entries are still
    // the Hub's.
    let d = instance.data_dir.clone();
    let stop = || d.exists() && owners(&d).len() > 1;
    assert!(matches!(
        world.call_until(Operation::TakeSpace { space_id: space }, &stop),
        Outcome::Error { .. }
    ));
    assert!(home.join("taking").exists(), "the take is marked");
    other_requests(&world);
    // The take repeated: the mark goes, and the space is the space's.
    world.done(Operation::TakeSpace { space_id: space });
    assert!(!home.join("taking").exists());
    assert!(!empty_of(&world, space));
    world.done(instance.start());
}

/// A take that stopped half way, asked again while a unit of the space's
/// user is there, is answered "failed": the data was renamed by the first
/// call (C121 (6)). A take refused before anything was renamed stays
/// "refused".
#[test]
fn a_take_that_renamed_the_data_is_never_answered_refused() {
    let world = World::new();
    let space = SpaceId::new();
    let data = world.prepare_space(space);
    fill_space(&world, &data);
    world.done(Operation::HandOverSpace { space_id: space });
    // Before the rename: the neutral form is not the Hub's.
    let moving = neutral(&world, space);
    chown(
        &moving,
        Owner {
            uid: 4321,
            gid: 4321,
        },
    );
    world.refused(
        Operation::TakeSpace { space_id: space },
        HelperErrorCode::Refused,
        "neutral form of the space does not belong",
    );
    chown(&moving, HUB);
    // Stopped half way: renamed, the top the space's, the mark there.
    let d = data.clone();
    let stop = || d.exists() && owners(&d).len() > 1;
    assert!(matches!(
        world.call_until(Operation::TakeSpace { space_id: space }, &stop),
        Outcome::Error { .. }
    ));
    let uid = world.uid_of(&data);
    let unit = run_unit(&InstanceId::new());
    known_unit(&world, &unit, UnitState::Active, uid);
    match world.call(Operation::TakeSpace { space_id: space }) {
        Outcome::Error { code, message } => {
            assert_eq!(code, HelperErrorCode::Failed, "{message}");
            assert!(message.contains("already renamed"), "{message}");
            assert!(message.contains("known to systemd"), "{message}");
        }
        other => panic!("{other:?}"),
    }
    world.systemd.reset_failed(&unit).unwrap();
    world.done(Operation::TakeSpace { space_id: space });
    assert!(!empty_of(&world, space));
}

/// A take that stopped half way is handed over by a hand-over, as a frame's
/// undo does; the mark goes with the data (J9).
#[test]
fn a_half_taken_space_can_be_handed_over() {
    let world = World::new();
    let space = SpaceId::new();
    let data = world.prepare_space(space);
    fill_space(&world, &data);
    let before = shape(&data);
    world.done(Operation::HandOverSpace { space_id: space });
    let d = data.clone();
    let stop = || d.exists() && owners(&d).len() > 1;
    assert!(matches!(
        world.call_until(Operation::TakeSpace { space_id: space }, &stop),
        Outcome::Error { .. }
    ));
    let moving = path_of(world.done(Operation::HandOverSpace { space_id: space }));
    assert_eq!(owners(&moving), [(HUB.uid, HUB.gid)].into());
    assert_eq!(shape(&moving), before);
    assert!(
        !data.parent().unwrap().exists(),
        "nothing of the space is left"
    );
}

/// A transient state is answered busy, a final one refused (J10): a
/// removal or a preparation while a move works on the space, in whatever
/// protocol version it is asked, and a unit stopped a moment ago that
/// systemd still knows.
#[test]
fn transient_states_are_busy_and_final_ones_refused() {
    let world = World::new();
    let space = SpaceId::new();
    let data = world.prepare_space(space);
    fill_space(&world, &data);
    let uid = world.uid_of(&data);

    // A unit stopped a moment ago: busy.
    let unit = instance_unit(&InstanceId::new());
    known_unit(&world, &unit, UnitState::Active, uid);
    world.systemd.set_active_state(&unit, "inactive", false);
    for operation in [
        Operation::SpaceDataEmpty { space_id: space },
        Operation::HandOverSpace { space_id: space },
    ] {
        world.refused(operation, HelperErrorCode::Busy, "a moment ago");
    }
    // A live process of the user in no unit, or in a unit that is not the
    // stopping one: refused, and named.
    let process = plant_process(&world, 4242, uid);
    world.refused(
        Operation::HandOverSpace { space_id: space },
        HelperErrorCode::Refused,
        "process 4242 (in no unit)",
    );
    in_unit(&process, "elsewhere.service");
    world.refused(
        Operation::HandOverSpace { space_id: space },
        HelperErrorCode::Refused,
        "unit `elsewhere.service`",
    );
    // The unit is stopping, its stop job shown, and the process is still
    // in it: busy, with what is left (C121 (5)).
    in_unit(&process, &unit);
    world.systemd.set_active_state(&unit, "deactivating", true);
    world.refused(
        Operation::HandOverSpace { space_id: space },
        HelperErrorCode::Busy,
        "stopping, with process 4242 left",
    );
    // A start queued after the unit stopped: it comes back, refused.
    world.systemd.set_active_state(&unit, "inactive", true);
    world.refused(
        Operation::HandOverSpace { space_id: space },
        HelperErrorCode::Refused,
        "known to systemd",
    );
    std::fs::remove_dir_all(process).unwrap();
    // A failed unit is final.
    world.systemd.set_state(&unit, UnitState::Failed, Some(1));
    world.refused(
        Operation::HandOverSpace { space_id: space },
        HelperErrorCode::Refused,
        "known to systemd",
    );
    world.systemd.reset_failed(&unit).unwrap();

    // While a hand-over works on the space, its removal and its
    // preparation are busy in protocol version 4, in which the Hub sends
    // both; a request of an older version, which cannot be told "busy", is
    // refused (C121 (5)).
    let answers = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&answers);
    let d = data.clone();
    let asked = std::cell::Cell::new(false);
    let stop = || {
        if !d.exists() && !asked.get() {
            asked.set(true);
            for version in [1, PROTOCOL_VERSION] {
                for operation in [
                    Operation::RemoveSpace { space_id: space },
                    Operation::PrepareSpace { space_id: space },
                ] {
                    let request = Request {
                        version,
                        id: 9,
                        operation,
                    };
                    let caller = Caller {
                        uid: Some(HUB.uid),
                        pid: Some(1),
                    };
                    seen.lock()
                        .unwrap()
                        .push(world.helper.handle(&request, caller).outcome);
                }
            }
        }
        false
    };
    world.call_until(Operation::HandOverSpace { space_id: space }, &stop);
    let answers = answers.lock().unwrap();
    assert_eq!(answers.len(), 4);
    for (n, outcome) in answers.iter().enumerate() {
        let expected = if n < 2 {
            HelperErrorCode::Refused
        } else {
            HelperErrorCode::Busy
        };
        match outcome {
            Outcome::Error { code, message } => {
                assert_eq!(*code, expected, "{message}");
                assert!(message.contains("works on this space's data"), "{message}");
            }
            other => panic!("{other:?}"),
        }
    }
    assert!(neutral(&world, space).exists(), "the removal did nothing");
}

/// A start of a space's unit is refused while its id is a dynamic user's
/// of systemd, or a process outside the space's own units runs as it; the
/// refusal names the id and what holds it. A process in one of the
/// space's own units holds nothing (C121 (2)).
#[test]
fn a_start_is_refused_while_the_space_s_id_is_held_elsewhere() {
    let world = World::new();
    let instance = Instance::new(&world);
    let uid = world.uid_of(&instance.data_dir);
    let dynamic = world.helper.policy().dynamic_uid_dir.clone();
    std::fs::create_dir(&dynamic).unwrap();
    std::fs::write(dynamic.join(uid.to_string()), b"").unwrap();
    world.refused(
        instance.start(),
        HelperErrorCode::Refused,
        &format!("id {uid} of this space is held by a dynamic user"),
    );
    std::fs::remove_file(dynamic.join(uid.to_string())).unwrap();
    let process = plant_process(&world, 4242, uid);
    world.refused(
        instance.start(),
        HelperErrorCode::Refused,
        &format!("process 4242 (in no unit) runs as id {uid}"),
    );
    in_unit(&process, "elsewhere.service");
    world.refused(
        instance.start(),
        HelperErrorCode::Refused,
        "process 4242 (unit `elsewhere.service`)",
    );
    assert!(world.systemd.started().is_empty(), "nothing was started");
    // In a unit of the space's own, as systemd knows it: the start goes on.
    let own = run_unit(&InstanceId::new());
    known_unit(&world, &own, UnitState::Active, uid);
    in_unit(&process, &own);
    world.done(instance.start());
}

/// The early unit's `restore-accounts` and the serving helper write
/// accounts one after the other: each waits for the lock file the other
/// holds (C124(9)).
#[test]
fn restoring_the_accounts_waits_for_the_helper_and_the_helper_for_it() {
    let world = World::new();
    world.prepare_space(SpaceId::new());
    let policy = world.helper.policy();
    let wait = |what: &dyn Fn()| {
        let held = openseat_helper::users::lock_accounts(
            &policy.userdb,
            policy.accounts_lock_wait,
            "a test",
        )
        .unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(400));
                drop(held);
            });
            // Only the call is timed: the scope itself waits for the
            // thread that lets go of the lock.
            let started = std::time::Instant::now();
            what();
            started.elapsed()
        })
    };
    let took = wait(&|| {
        assert_eq!(
            openseat_helper::request::restore_accounts(policy),
            Vec::<String>::new()
        );
    });
    assert!(took >= Duration::from_millis(350), "{took:?}");
    let took = wait(&|| {
        world.prepare_space(SpaceId::new());
    });
    assert!(took >= Duration::from_millis(350), "{took:?}");
}

/// A zombie of the space's id runs nothing: it neither refuses a start nor
/// turns a stopping unit's "busy" into a refusal, whatever its control
/// group shows (C124(7)).
#[test]
fn a_zombie_of_the_space_s_id_holds_nothing() {
    let world = World::new();
    let instance = Instance::new(&world);
    let uid = world.uid_of(&instance.data_dir);
    let process = plant_process(&world, 4242, uid);
    world.refused(
        instance.start(),
        HelperErrorCode::Refused,
        "process 4242 (in no unit)",
    );
    set_state(&process, 'Z');
    world.done(instance.start());

    let space = SpaceId::new();
    let data = world.prepare_space(space);
    let uid = world.uid_of(&data);
    let unit = run_unit(&InstanceId::new());
    known_unit(&world, &unit, UnitState::Active, uid);
    world.systemd.set_active_state(&unit, "deactivating", true);
    let zombie = plant_process(&world, 4343, uid);
    in_unit(&zombie, "elsewhere.service");
    world.refused(
        Operation::HandOverSpace { space_id: space },
        HelperErrorCode::Refused,
        "process 4343",
    );
    set_state(&zombie, 'Z');
    world.refused(
        Operation::HandOverSpace { space_id: space },
        HelperErrorCode::Busy,
        "held by the unit",
    );
}

/// A process whose first thread ended while another thread runs is live:
/// it holds the space's id, and the control group is the live thread's
/// (C128(8)). Its sibling above is a real zombie, which holds nothing.
#[test]
fn a_process_whose_first_thread_ended_and_another_runs_holds_the_id() {
    let world = World::new();
    let instance = Instance::new(&world);
    let uid = world.uid_of(&instance.data_dir);
    let process = plant_process(&world, 4444, uid);
    set_state(&process, 'Z');
    in_unit(&process, "old.service");
    let thread = process.join("task/4445");
    std::fs::create_dir_all(&thread).unwrap();
    std::fs::create_dir_all(process.join("task/4444")).unwrap();
    set_state(&process.join("task/4444"), 'Z');
    std::fs::write(
        thread.join("stat"),
        "4445 (python) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 2 0 778 0 0\n",
    )
    .unwrap();
    in_unit(&thread, "elsewhere.service");
    world.refused(
        instance.start(),
        HelperErrorCode::Refused,
        "process 4444 (unit `elsewhere.service`)",
    );
    // The second thread ends too: nothing of it runs.
    std::fs::write(
        thread.join("stat"),
        "4445 (python) Z 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 2 0 778 0 0\n",
    )
    .unwrap();
    world.done(instance.start());
}

/// A process whose state cannot be read for a reason other than that it
/// is gone is not skipped: the start and the hand-over refuse and name it
/// (C128(9)). Here its first thread ended and the `stat` of its other
/// thread cannot be read.
#[test]
fn a_process_whose_state_cannot_be_read_refuses() {
    let world = World::new();
    let unreadable = |process: &Path| {
        set_state(process, 'Z');
        let thread = process.join("task/9");
        std::fs::create_dir_all(thread.join("stat")).unwrap();
    };
    let instance = Instance::new(&world);
    let uid = world.uid_of(&instance.data_dir);
    let process = plant_process(&world, 4747, uid);
    unreadable(&process);
    world.refused(
        instance.start(),
        HelperErrorCode::Refused,
        "process 4747 (whose place cannot be read",
    );

    let space = SpaceId::new();
    let data = world.prepare_space(space);
    let uid = world.uid_of(&data);
    let unit = run_unit(&InstanceId::new());
    known_unit(&world, &unit, UnitState::Active, uid);
    world.systemd.set_active_state(&unit, "deactivating", true);
    let process = plant_process(&world, 4848, uid);
    unreadable(&process);
    world.refused(
        Operation::HandOverSpace { space_id: space },
        HelperErrorCode::Refused,
        "process 4848 (whose place cannot be read",
    );
}

/// A process whose name is not text is seen, and holds the space's id
/// (C128(9)).
#[test]
fn a_process_whose_name_is_not_text_holds_the_id() {
    let world = World::new();
    let instance = Instance::new(&world);
    let uid = world.uid_of(&instance.data_dir);
    let process = plant_process(&world, 4646, uid);
    let mut status = b"Name:\t\xff\n".to_vec();
    status.extend_from_slice(format!("Uid:\t0\t{uid}\t0\t0\nGid:\t0\t0\t0\t0\n").as_bytes());
    std::fs::write(process.join("status"), status).unwrap();
    std::fs::write(
        process.join("stat"),
        b"4646 (\xff) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 777 0 0\n",
    )
    .unwrap();
    world.refused(
        instance.start(),
        HelperErrorCode::Refused,
        "process 4646 (in no unit)",
    );
}

/// The start paths write accounts under their lock too, and wait for it
/// with a limit, after which the request answers busy (C128(11)).
#[test]
fn a_start_waits_for_the_lock_on_the_accounts_and_then_answers_busy() {
    let world = World::with(|policy| policy.accounts_lock_wait = Duration::from_millis(300));
    let instance = Instance::new(&world);
    let policy = world.helper.policy();
    let held = openseat_helper::users::lock_accounts(
        &policy.userdb,
        Duration::from_secs(10),
        "a hostile test",
    )
    .unwrap();
    let started = std::time::Instant::now();
    // It says that the accounts are locked, and what its holder noted.
    world.refused(
        instance.start(),
        HelperErrorCode::Busy,
        "are locked: another writer of the accounts held their lock",
    );
    assert!(started.elapsed() >= Duration::from_millis(300));
    world.refused(
        instance.start(),
        HelperErrorCode::Busy,
        "its holder: a hostile test",
    );
    drop(held);
    world.done(instance.start());
}

/// The lock file on the accounts is held only while accounts are written:
/// a long step under the helper's lock, here the removal of another space
/// that waits on its look at the processes, does not make a start answer
/// "busy" (C130(4)). The stand-in `status` of a process is a pipe, so the
/// removal waits there, holding the helper's lock, until the test writes.
#[test]
fn a_start_during_a_long_removal_of_another_space_is_not_busy() {
    let world = World::with(|policy| policy.accounts_lock_wait = Duration::from_millis(300));
    let (build, key, dir) = hub_build(&world, "uv.lock");
    world.done(Operation::PrepareBuild {
        build_id: build,
        environment_key: key.clone(),
    });
    let (_proxy_dir, _proxy) = hub_proxy(&world, build);
    let other = SpaceId::new();
    world.prepare_space(other);
    // Planted last: every earlier request reads the processes too.
    let process = world.helper.policy().proc_dir.join("5151");
    std::fs::create_dir(&process).unwrap();
    set_state(&process, 'S');
    rustix::fs::mknodat(
        rustix::fs::CWD,
        process.join("status"),
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::from_bits_truncate(0o600),
        0,
    )
    .unwrap();
    let (opened, removal_waits) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        // On a thread of its own, as the server's threads do.
        let helper = &world.helper;
        let removal = scope.spawn(move || {
            let request = Request {
                version: PROTOCOL_VERSION,
                id: 9_999,
                operation: Operation::RemoveSpace { space_id: other },
            };
            let caller = Caller {
                uid: Some(HUB.uid),
                pid: Some(1),
            };
            helper.handle(&request, caller).outcome
        });
        scope.spawn(|| {
            // Opens once the removal opened it to read: it then waits
            // in the read, under the helper's lock.
            let mut pipe = std::fs::OpenOptions::new()
                .write(true)
                .open(process.join("status"))
                .unwrap();
            opened.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(1500));
            pipe.write_all(b"Name:\tpython\nUid:\t0\t0\t0\t0\nGid:\t0\t0\t0\t0\n")
                .unwrap();
        });
        removal_waits
            .recv_timeout(Duration::from_secs(10))
            .expect("the removal did not read the processes");
        let started = std::time::Instant::now();
        let answer = world.call(start_build(&world, build, &key, &dir, "uv.lock"));
        assert!(
            matches!(answer, Outcome::Ok { .. }),
            "{answer:?} after {:?}",
            started.elapsed()
        );
        assert!(matches!(removal.join().unwrap(), Outcome::Ok { .. }));
    });
}

/// A thread of a process that runs as the space's id holds it, whatever
/// the first thread runs as (C130(3)): the start is refused.
#[test]
fn a_thread_that_runs_as_the_space_s_id_holds_it() {
    let world = World::new();
    let instance = Instance::new(&world);
    let uid = world.uid_of(&instance.data_dir);
    let process = plant_process(&world, 4949, 0);
    std::fs::write(
        process.join("status"),
        "Name:\tserver\nUid:\t0\t0\t0\t0\nGid:\t0\t0\t0\t0\nThreads:\t2\n",
    )
    .unwrap();
    in_unit(&process, "elsewhere.service");
    let thread = process.join("task/4950");
    std::fs::create_dir_all(&thread).unwrap();
    std::fs::write(
        thread.join("status"),
        format!("Name:\tworker\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\nGid:\t0\t0\t0\t0\n"),
    )
    .unwrap();
    world.refused(
        instance.start(),
        HelperErrorCode::Refused,
        "process 4949 (unit `elsewhere.service`)",
    );
    // The thread ended: nothing of the process runs as the id.
    std::fs::remove_file(thread.join("status")).unwrap();
    world.done(instance.start());
}

/// A space whose id systemd gave to a dynamic user before the accounts
/// were written again is held back: nothing of it starts until the
/// operator removes the mark (C121 (1)).
#[test]
fn a_collision_found_when_the_accounts_are_written_again_holds_the_space_back() {
    let world = World::new();
    let instance = Instance::new(&world);
    let uid = world.uid_of(&instance.data_dir);
    let other = Instance::new(&world);
    let dynamic = world.helper.policy().dynamic_uid_dir.clone();
    std::fs::create_dir(&dynamic).unwrap();
    std::fs::write(dynamic.join(uid.to_string()), b"").unwrap();
    let problems = world.helper.restore_accounts();
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(
        problems[0].contains(&format!("space {}", instance.space)),
        "{problems:?}"
    );
    assert!(
        problems[0].contains("docs/troubleshooting.md"),
        "{problems:?}"
    );
    // systemd lets the id go; the space stays held all the same.
    std::fs::remove_file(dynamic.join(uid.to_string())).unwrap();
    let held = instance.data_dir.parent().unwrap().join("held");
    assert!(held.exists());
    world.refused(
        instance.start(),
        HelperErrorCode::Refused,
        "until an operator has acted",
    );
    // Another space is not held.
    world.done(other.start());
    std::fs::remove_file(&held).unwrap();
    world.done(instance.start());
}

/// The accounts of the ids the helper's data holds are written again at
/// the helper's start: they are in `/run`, and a reboot removes them (J1).
#[test]
fn the_accounts_of_the_helper_s_ids_are_written_again_at_its_start() {
    let world = World::new();
    let first = world.uid_of(&world.prepare_space(SpaceId::new()));
    let second = world.uid_of(&world.prepare_space(SpaceId::new()));
    let userdb = world.helper.policy().userdb.clone();
    std::fs::remove_dir_all(&userdb).unwrap();
    assert_eq!(world.helper.restore_accounts(), Vec::<String>::new());
    assert!(has_account(&world, first) && has_account(&world, second));
    // An id systemd gave to a dynamic user meanwhile is said.
    let dynamic = world.helper.policy().dynamic_uid_dir.clone();
    std::fs::create_dir(&dynamic).unwrap();
    std::fs::write(dynamic.join(first.to_string()), b"").unwrap();
    let problems = world.helper.restore_accounts();
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].contains(&first.to_string()), "{problems:?}");
}

// ---------------------------------------------------------------------
// Stage 5, piece 5.2b1: putting in place without the no-replace rename
// (C70), and the trial as root on the data directory (C68).

/// On a file system without the no-replace rename a space's data is
/// moved and moved back, and a target that holds a file makes the
/// request fail with nothing removed.
#[test]
fn a_space_is_moved_and_moved_back_without_the_no_replace_rename() {
    let world = World::new();
    world.helper.without_noreplace_rename();
    let space = SpaceId::new();
    let data = world.prepare_space(space);
    fill_space(&world, &data);
    let before = shape(&data);

    let moving = path_of(world.done(Operation::HandOverSpace { space_id: space }));
    assert_eq!(moving, neutral(&world, space));
    assert!(!data.exists(), "no data is left with the kind");
    assert_eq!(shape(&moving), before);
    assert_eq!(owners(&moving), [(HUB.uid, HUB.gid)].into());

    // A take whose target holds a file, planted right before the
    // rename: the request fails, and neither side loses anything.
    let home = data.parent().unwrap().to_path_buf();
    let planted = data.clone();
    world.helper.on_move_step(move |step, _| {
        if step == MoveStep::BeforeTakeRename && !planted.exists() {
            std::fs::create_dir(&planted).unwrap();
            std::fs::write(planted.join("theirs"), b"theirs").unwrap();
        }
    });
    world.refused(
        Operation::TakeSpace { space_id: space },
        HelperErrorCode::Refused,
        "exists already",
    );
    assert_eq!(std::fs::read(data.join("theirs")).unwrap(), b"theirs");
    assert_eq!(shape(&moving), before, "the neutral form is whole");
    assert_eq!(owners(&moving), [(HUB.uid, HUB.gid)].into());
    world.victim.assert_untouched();

    // With the name free again the data is moved back.
    std::fs::remove_dir_all(&data).unwrap();
    assert!(home.exists());
    world.helper.on_move_step(|_, _| {});
    let taken = path_of(world.done(Operation::TakeSpace { space_id: space }));
    assert_eq!(taken, data);
    assert!(!moving.exists(), "the neutral form is gone");
    assert_eq!(shape(&data), before);
    assert_eq!(owners(&data).len(), 1);
    world.victim.assert_untouched();
}

/// The trial as root passes on a local file system, with and without the
/// no-replace rename, and leaves nothing behind.
#[test]
fn the_trial_as_root_on_the_data_directory_passes_and_leaves_nothing() {
    for without in [false, true] {
        let world = World::new();
        if without {
            world.helper.without_noreplace_rename();
        }
        let userdb = world.helper.policy().userdb.clone();
        let accounts = |dir: &Path| {
            std::fs::read_dir(dir).map_or(0, |entries| {
                entries
                    .filter(|e| {
                        e.as_ref()
                            .unwrap()
                            .file_name()
                            .to_string_lossy()
                            .ends_with(".user")
                    })
                    .count()
            })
        };
        let before = accounts(&userdb);
        assert_eq!(
            world.done(Operation::ProbeShared {
                scratch: "t1".into()
            }),
            Reply::Done
        );
        let probes = world.data.join("probes");
        assert_eq!(std::fs::metadata(&probes).unwrap().uid(), 0);
        assert_eq!(
            std::fs::read_dir(&probes).unwrap().count(),
            0,
            "the trial's directory is removed"
        );
        assert_eq!(accounts(&userdb), before, "no account is left");
        // The same name again: nothing of the first trial is in the way.
        world.done(Operation::ProbeShared {
            scratch: "t1".into(),
        });
        world.victim.assert_untouched();
    }
}

/// The trial is of protocol version 5: a request of an older version
/// cannot name it, and its name is one plain word.
#[test]
fn the_trial_as_root_is_refused_in_an_older_version_and_with_a_name_that_leads_out() {
    let world = World::new();
    let caller = Caller {
        uid: Some(HUB.uid),
        pid: Some(1),
    };
    let request = Request {
        version: 4,
        id: 1,
        operation: Operation::ProbeShared {
            scratch: "t1".into(),
        },
    };
    let response = world.helper.handle(&request, caller);
    assert_eq!(response.version, 4);
    match response.outcome {
        Outcome::Error { code, message } => {
            assert_eq!(code, HelperErrorCode::Invalid);
            assert!(message.contains("protocol version 5"), "{message}");
        }
        other => panic!("{other:?}"),
    }
    for scratch in ["../x", "a/b", "", "UPPER"] {
        world.refused(
            Operation::ProbeShared {
                scratch: scratch.into(),
            },
            HelperErrorCode::Invalid,
            "scratch name",
        );
    }
    assert!(!world.data.join("probes").exists(), "nothing was made");
    world.victim.assert_untouched();
}

/// A start with volumes `mounts`, of an instance or a run.
fn mounting(mut start: Operation, mounts: Vec<VolumeMount>) -> Operation {
    match &mut start {
        Operation::StartInstance { volumes, .. } | Operation::StartRun { volumes, .. } => {
            *volumes = mounts;
        }
        other => panic!("`{}` has no volumes", other.name()),
    }
    start
}

fn mount(volume_id: VolumeId, target: &str, read_only: bool) -> VolumeMount {
    VolumeMount {
        volume_id,
        target: target.into(),
        read_only,
    }
}

/// A world for runs whose helper may make volumes, with room for the
/// users of many spaces.
fn run_volume_world() -> World {
    run_world_with(|policy| {
        policy.volume_gids = Some((FIRST_GID, LAST_GID));
        policy.uid_range = (FIRST_ID, FIRST_ID + 60);
    })
}

/// GX-25: the volumes a start names are bound from the helper's own
/// directory, with their groups, and are among what the unit's first
/// program compares.
#[test]
fn a_start_mounts_its_volumes() {
    let world = run_volume_world();
    let (one, two) = (VolumeId::new(), VolumeId::new());
    let (first, gid) = made(&world, one);
    let (second, other_gid) = made(&world, two);
    // As on a node of a cluster that did not make the volume.
    openseat_helper::users::remove_volume_group(
        &world.helper.policy().userdb,
        &Prefix::default(),
        gid,
    );
    let mounts = || {
        vec![
            mount(one, "/mnt/shared", false),
            mount(two, "/mnt/tables", true),
        ]
    };
    let steps = world.started().len();
    world.done(mounting(Instance::new(&world).start(), mounts()));
    assert!(records_of(&world).contains(&format!("openseat-v{gid}.group")));
    world.done(mounting(Run::new(&world).start(), mounts()));
    let started = world.started();
    assert_eq!(started.len(), steps + 2);
    let numbers = |dir: &Path, target: &str| {
        let meta = std::fs::metadata(dir).unwrap();
        format!("{}:{}:{target}", meta.dev(), meta.ino())
    };
    for unit in started[steps..].iter().map(|s| &s.unit) {
        assert_eq!(
            unit.get("SupplementaryGroups"),
            Some(&Value::List(vec![gid.to_string(), other_gid.to_string()]))
        );
        for (property, dir, target) in [
            ("BindPaths", &first, "/mnt/shared"),
            ("BindReadOnlyPaths", &second, "/mnt/tables"),
        ] {
            let Some(Value::Binds(binds)) = unit.get(property) else {
                panic!("{property}")
            };
            let found: Vec<_> = binds
                .iter()
                .filter(|b| b.destination.starts_with("/mnt"))
                .map(|b| (b.source.as_str(), b.destination.as_str(), b.optional))
                .collect();
            assert_eq!(found, [(dir.to_str().unwrap(), target, false)]);
        }
        let Some(Value::Exec(commands)) = unit.get("ExecStartEx") else {
            panic!()
        };
        let argv = &commands[0].argv;
        let end = argv.iter().position(|a| a == "--").unwrap();
        assert_eq!(
            argv[end - 2..end],
            [
                numbers(&first, "/mnt/shared"),
                numbers(&second, "/mnt/tables")
            ]
        );
    }
}

/// Fails unless both starts are refused with `code` and nothing was made
/// or started.
fn start_refused(world: &World, mounts: &[VolumeMount], code: HelperErrorCode, word: &str) {
    let before = world.started().len();
    for start in [Instance::new(world).start(), Run::new(world).start()] {
        world.refused(mounting(start, mounts.to_vec()), code, word);
    }
    assert_eq!(world.started().len(), before, "a refused unit started");
}

/// GX-24, GX-65: the helper checks each target itself, whatever the Hub
/// checked, and answers with the codes of volumes.
#[test]
fn a_target_is_checked_again_by_the_helper() {
    use HelperErrorCode::{VolumeTargetInvalid, VolumeTooMany, VolumeUnknown};
    let world = run_volume_world();
    let id = VolumeId::new();
    let (dir, gid) = made(&world, id);
    for target in ["/etc", "/mnt/../x", "/mnt", "/usr/bin", "mnt/x"] {
        let mounts = [mount(id, target, false)];
        start_refused(&world, &mounts, VolumeTargetInvalid, "under `/mnt`");
    }
    let twice = [mount(id, "/mnt/a", false), mount(id, "/mnt/b", true)];
    start_refused(&world, &twice, VolumeTargetInvalid, "mounted twice");
    let inside = [
        mount(id, "/mnt/a", false),
        mount(VolumeId::new(), "/mnt/a/b", true),
    ];
    start_refused(&world, &inside, VolumeTargetInvalid, "inside the other");
    let nine: Vec<VolumeMount> = (0..9)
        .map(|n| mount(VolumeId::new(), &format!("/mnt/v{n}"), false))
        .collect();
    start_refused(&world, &nine, VolumeTooMany, "at most 8");

    // Not made by this helper: one good volume beside it does not help.
    let good = mount(id, "/mnt/a", false);
    let stranger = [good.clone(), mount(VolumeId::new(), "/mnt/b", false)];
    start_refused(&world, &stranger, VolumeUnknown, "has no directory");
    chown(&dir, Owner { uid: HUB.uid, gid });
    start_refused(
        &world,
        std::slice::from_ref(&good),
        VolumeUnknown,
        "not root's",
    );
    chown(&dir, Owner { uid: 0, gid });
    chmod(&dir, 0o2770);
    world.done(mounting(Instance::new(&world).start(), vec![good.clone()]));

    // An older version cannot carry one at all.
    let request = Request {
        version: 8,
        id: 1,
        operation: mounting(Instance::new(&world).start(), vec![good]),
    };
    match world.helper.handle(&request, Caller::default()).outcome {
        Outcome::Error { code, message } => {
            assert_eq!(code, Invalid);
            assert!(message.contains("protocol version 9"), "{message}");
        }
        other => panic!("{other:?}"),
    }
    world.victim.assert_untouched();
}

/// No volume covers, holds or lies in a directory of the Hub or of a
/// program units are shown.
#[test]
fn a_volume_covers_nothing_the_hub_or_a_program_uses() {
    let start = {
        let world = run_volume_world();
        [Instance::new(&world).start(), Run::new(&world).start()]
    };
    let layout = |data: &str, run: &str, volumes: &str| {
        openseat_types::paths::Layout::new(data, run).with_volumes_dir(volumes)
    };
    type Change = Box<dyn FnOnce(&mut Policy)>;
    let away = "/var/lib/other";
    let cases: [(&str, Change); 6] = [
        (
            "data directory",
            Box::new(move |p| p.layout = layout("/mnt/hub/own", away, away)),
        ),
        (
            "run directory",
            Box::new(move |p| p.layout = layout(away, "/mnt/hub/own", away)),
        ),
        (
            "volumes",
            Box::new(move |p| p.layout = layout(away, away, "/mnt/hub/own")),
        ),
        (
            "interpreter",
            Box::new(|p| p.interpreters = vec!["/mnt/hub/own/bin/python3".into()]),
        ),
        (
            "tool",
            Box::new(|p| p.tools = vec!["/mnt/hub/own/bin".into()]),
        ),
        (
            "helper",
            Box::new(|p| p.host.launcher = "/mnt/hub/own".into()),
        ),
    ];
    for (what, change) in cases {
        let world = World::with(change);
        for target in ["/mnt/hub/own", "/mnt/hub", "/mnt/hub/own/in"] {
            for start in &start {
                let mounts = vec![mount(VolumeId::new(), target, true)];
                match world.call(mounting(start.clone(), mounts)) {
                    Outcome::Error { code, message } => {
                        assert_eq!(
                            code,
                            HelperErrorCode::VolumeTargetInvalid,
                            "{what}: {message}"
                        );
                        assert!(
                            message.contains("meets `/mnt/hub/own`"),
                            "{what}: {message}"
                        );
                    }
                    other => panic!("{what}, {target}: {other:?}"),
                }
            }
        }
        // Beside them is allowed: it fails later, for other reasons.
        let mounts = vec![mount(VolumeId::new(), "/mnt/hub/other", true)];
        match world.call(mounting(start[0].clone(), mounts)) {
            Outcome::Error { code, message } => {
                assert_ne!(
                    code,
                    HelperErrorCode::VolumeTargetInvalid,
                    "{what}: {message}"
                );
            }
            other => panic!("{what}: {other:?}"),
        }
        assert!(world.started().is_empty());
    }
}

/// A start has its volumes until the unit's process holds their groups: no
/// removal gives a group to other files in between. Two starts do not
/// wait for each other.
#[test]
fn a_volume_is_not_removed_while_a_unit_that_mounts_it_starts() {
    let world = run_volume_world();
    let id = VolumeId::new();
    let (dir, gid) = made(&world, id);
    let start = |start| mounting(start, vec![mount(id, "/mnt/shared", false)]);
    let remove = || Operation::VolumeRemove { volume_id: id };
    let resize = Operation::VolumeResize {
        volume_id: id,
        quota_bytes: 1,
    };
    let requests = [
        start(Instance::new(&world).start()),
        start(Run::new(&world).start()),
    ];
    for operation in requests {
        let second = start(Instance::new(&world).start());
        let (reached, at_start) = std::sync::mpsc::channel();
        let (go_on, wait) = std::sync::mpsc::channel::<()>();
        *world.steps.unit_starts.lock().unwrap() = Some(Box::new(move || {
            reached.send(()).unwrap();
            let _ = wait.recv_timeout(Duration::from_secs(20));
        }));
        let helper = &world.helper;
        std::thread::scope(|scope| {
            let starting = scope.spawn(move || {
                let request = Request {
                    version: PROTOCOL_VERSION,
                    id: 1,
                    operation,
                };
                helper.handle(&request, Caller::default()).outcome
            });
            at_start.recv_timeout(Duration::from_secs(20)).unwrap();
            world.refused(remove(), HelperErrorCode::Busy, "another request");
            // Another start has it too, and is done first.
            world.done(second);
            world.refused(remove(), HelperErrorCode::Busy, "another request");
            world.refused(resize.clone(), HelperErrorCode::Busy, "another request");
            go_on.send(()).unwrap();
            assert_eq!(starting.join().unwrap(), Outcome::Ok { reply: Reply::Done });
        });
    }
    assert!(dir.exists());

    // Then the unit's process holds the group, which is what a removal
    // looks for.
    let process = plant_process(&world, 4242, 5);
    std::fs::write(
        process.join("status"),
        format!("Name:\tx\nUid:\t5\t5\t5\t5\nGid:\t5\t5\t5\t5\nGroups:\t{gid} \n"),
    )
    .unwrap();
    world.refused(remove(), HelperErrorCode::Busy, "holds group");
    std::fs::remove_dir_all(&process).unwrap();

    // A start that failed leaves no unit that could still get the group,
    // and lets the volume go.
    for operation in [Instance::new(&world).start(), Run::new(&world).start()] {
        let unit = match &operation {
            Operation::StartInstance { instance_id, .. } => instance_unit(instance_id),
            Operation::StartRun { instance_id, .. } => run_unit(instance_id),
            _ => unreachable!(),
        };
        world.systemd.fail_next_start("no unit today");
        match world.call(start(operation)) {
            Outcome::Error { message, .. } => assert!(message.contains("no unit today")),
            other => panic!("{other:?}"),
        }
        assert!(world.systemd.calls().contains(&Call::Stop(unit)));
    }
    assert_eq!(world.done(remove()), Reply::Removed { removed: true });
    // And while a request changes a volume, nothing starts with it.
    let slow = VolumeId::new();
    let (reached, at_step) = std::sync::mpsc::channel();
    let (go_on, wait) = std::sync::mpsc::channel::<()>();
    *world.steps.before.lock().unwrap() = Some(Box::new(move |_| {
        reached.send(()).unwrap();
        let _ = wait.recv_timeout(Duration::from_secs(20));
        Ok(())
    }));
    let helper = &world.helper;
    std::thread::scope(|scope| {
        let making = scope.spawn(move || helper.volumes().unwrap().create(slow, 1, false));
        at_step.recv_timeout(Duration::from_secs(20)).unwrap();
        let mounts = vec![mount(slow, "/mnt/shared", false)];
        world.refused(
            mounting(Instance::new(&world).start(), mounts),
            HelperErrorCode::Busy,
            "another request",
        );
        go_on.send(()).unwrap();
        assert!(making.join().unwrap().is_ok());
    });
}

/// [`quota_world`] for runs too, with a program of the units in `tools`
/// that has `mode`; a hard volume and one without a quota.
fn hard_world(tools: &Path, mode: u32) -> (World, VolumeId, VolumeId) {
    let launcher = tools.join("openseat-helper");
    std::fs::write(&launcher, "").unwrap();
    chmod(&launcher, mode);
    let world = run_world_with(|policy| {
        policy.volume_gids = Some((FIRST_GID, LAST_GID));
        policy.project_ids = Some((500_000, 500_002));
        policy.quota_tools = quota_tools(tools, policy.layout.data_dir());
        policy.uid_range = (FIRST_ID, FIRST_ID + 60);
        policy.host.launcher = launcher;
        policy.cgroup_dir = tools.join("cgroup");
    });
    let (hard, soft) = (VolumeId::new(), VolumeId::new());
    world.done(create(hard, true));
    made(&world, soft);
    (world, hard, soft)
}

/// GX-29: with a program of the units that others may read, a unit that is
/// starting can be taken over, so none starts with a hard quota.
#[test]
fn no_unit_with_a_hard_quota_starts_from_a_program_others_may_read() {
    let tools = tempfile::tempdir().unwrap();
    let (world, hard, soft) = hard_world(tools.path(), 0o755);
    let steps = world.started().len();
    let starts = |id| {
        [Instance::new(&world).start(), Run::new(&world).start()]
            .map(|start| mounting(start, vec![mount(id, "/mnt/shared", true)]))
    };
    for start in starts(hard) {
        world.refused(start, Refused, "chmod 0711");
    }
    assert_eq!(world.started().len(), steps, "a refused unit started");
    for start in starts(soft) {
        world.done(start);
    }
    chmod(&world.helper.policy().host.launcher, 0o711);
    for start in starts(hard) {
        world.done(start);
    }

    // Whether a volume has a hard quota must be known, whatever the range
    // of projects is now.
    let project = project_file(tools.path(), &volume_dir(&world, hard));
    std::fs::write(project, "7\n").unwrap();
    chmod(&world.helper.policy().host.launcher, 0o755);
    for start in starts(hard) {
        world.refused(start, Refused, "chmod 0711");
    }
    // Nor do the options its file system is mounted with now, on both
    // kinds that keep projects.
    let mountinfo = tools.path().join("mountinfo");
    let mounts = std::fs::read_to_string(&mountinfo).unwrap();
    for kind in ["ext4", "xfs"] {
        let without = mounts
            .replace("- ext4 ", &format!("- {kind} "))
            .replace(",prjquota", "");
        std::fs::write(&mountinfo, without).unwrap();
        for start in starts(hard) {
            world.refused(start, Refused, "chmod 0711");
        }
        for start in starts(soft) {
            world.done(start);
        }
    }
    std::fs::write(&mountinfo, mounts).unwrap();
    // A program of another owner, who can read it whatever its mode is.
    let launcher = world.helper.policy().host.launcher.clone();
    chown(&launcher, HUB);
    chmod(&launcher, 0o711);
    for start in starts(hard) {
        world.refused(start, Refused, "chown root:root");
    }
    let unknown = |start, word: &str| match world.call(start) {
        Outcome::Error { code, message } => {
            assert_eq!(code, HelperErrorCode::Failed);
            assert!(message.contains("cannot be read"), "{message}");
            assert!(message.contains(word), "{message}");
        }
        other => panic!("{other:?}"),
    };
    std::fs::write(tools.path().join("lsattr-fails"), "").unwrap();
    for start in starts(hard) {
        unknown(start, "does not tell the project id");
    }
    // A host without the program: what to install is said, for a volume
    // whose quota is only measured as well.
    std::fs::remove_file(tools.path().join("lsattr")).unwrap();
    for start in starts(hard).into_iter().chain(starts(soft)) {
        unknown(start, "install the package `e2fsprogs`");
    }
}

/// GX-29: a unit of a helper from before the filter goes on without it
/// after an upgrade. While one of the space is there, nothing of the space
/// starts with a hard quota.
#[test]
fn a_unit_of_an_earlier_helper_holds_a_hard_quota_back() {
    let tools = tempfile::tempdir().unwrap();
    let (world, hard, soft) = hard_world(tools.path(), 0o711);
    let earlier = Instance::new(&world);
    let uid = std::fs::metadata(&earlier.data_dir).unwrap().uid();
    let unit = instance_unit(&earlier.id);
    let starts = |id| {
        let instance = Instance::in_space(&world, earlier.space, earlier.data_dir.clone());
        mounting(instance.start(), vec![mount(id, "/mnt/shared", false)])
    };
    let put = |uid| {
        world.systemd.insert(
            openseat_types::helper_protocol::UnitInfo {
                unit: unit.clone(),
                state: UnitState::Active,
                exit_code: None,
                signal: None,
                oom_killed: false,
            },
            Some(uid),
        );
    };
    let named = || world.helper.units_without_the_project_filter();
    assert_eq!(named(), Vec::<String>::new());
    // Another space's is none of this one's, but the log names it.
    put(uid + 1);
    let warnings = named();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains(&unit), "{warnings:?}");
    assert!(warnings[0].contains("hard quota"), "{warnings:?}");
    world.done(starts(hard));
    put(uid);
    for state in [
        UnitState::Activating,
        UnitState::Active,
        // Its program ended; what that started may not have.
        UnitState::Exited,
    ] {
        world.systemd.set_state(&unit, state, None);
        world.refused(starts(hard), Refused, "restart the space's instances");
        world.refused(starts(hard), Refused, &unit);
    }
    // A failed one, until the kernel says that no process of it is left.
    world.systemd.set_state(&unit, UnitState::Failed, None);
    let cgroup = tools.path().join("cgroup");
    let group = cgroup.join("system.slice").join(&unit);
    std::fs::create_dir_all(&group).unwrap();
    let events = group.join("cgroup.events");
    std::fs::write(&events, "populated 0\nfrozen 0\n").unwrap();
    // Without the unified hierarchy nothing is known of it.
    world.refused(starts(hard), Refused, &unit);
    std::fs::write(cgroup.join("cgroup.controllers"), "memory pids\n").unwrap();
    world.done(starts(hard));
    std::fs::write(&events, "populated 1\nfrozen 0\n").unwrap();
    world.refused(starts(hard), Refused, &unit);
    // systemd removed its group.
    std::fs::remove_dir_all(&group).unwrap();
    world.done(starts(hard));
    world.systemd.set_state(&unit, UnitState::Active, None);
    // A quota that is only measured asks for nothing of it.
    world.done(starts(soft));
    world.done(Operation::Stop {
        unit: unit.clone(),
        grace_ms: 0,
    });
    world.done(starts(hard));
    // The units this helper starts, of every kind, do not hold it back.
    world.done(earlier.start());
    world.done(starts(hard));
    assert_eq!(named(), Vec::<String>::new());
}

/// Two starts of one unit at the same time: the second is refused, and its
/// failure ends nothing of the first, neither the unit nor its network.
#[test]
fn two_starts_of_one_unit_do_not_end_each_other() {
    let world = run_volume_world();
    let id = VolumeId::new();
    made(&world, id);
    let instance = Instance::new(&world);
    let mut online = Instance::new(&world).start();
    if let Operation::StartInstance { network, .. } = &mut online {
        *network = Network::Allow;
    }
    for start in [instance.start(), Run::new(&world).start(), online] {
        let start = mounting(start, vec![mount(id, "/mnt/shared", false)]);
        let before = world.systemd.calls().len();
        let (reached, at_start) = std::sync::mpsc::channel();
        let (go_on, wait) = std::sync::mpsc::channel::<()>();
        // The network unit is started first, where there is one.
        *world.steps.unit_starts.lock().unwrap() = Some(Box::new(move || {
            reached.send(()).unwrap();
            let _ = wait.recv_timeout(Duration::from_secs(20));
        }));
        let (helper, first) = (&world.helper, start.clone());
        std::thread::scope(|scope| {
            let starting = scope.spawn(move || {
                let request = Request {
                    version: PROTOCOL_VERSION,
                    id: 1,
                    operation: first,
                };
                helper.handle(&request, Caller::default()).outcome
            });
            at_start.recv_timeout(Duration::from_secs(20)).unwrap();
            world.refused(start, HelperErrorCode::Busy, "is starting the unit");
            go_on.send(()).unwrap();
            assert_eq!(starting.join().unwrap(), Outcome::Ok { reply: Reply::Done });
        });
        let calls = world.systemd.calls();
        assert!(
            calls[before..].iter().all(|c| matches!(c, Call::Start(_))),
            "{:?}",
            &calls[before..]
        );
    }
    assert!(world.systemd.units().contains(&instance_unit(&instance.id)));
}

/// A unit that is there already is not ended by the failure of a second
/// start of the same name.
#[test]
fn a_second_start_with_a_volume_does_not_end_the_first() {
    let world = run_volume_world();
    let id = VolumeId::new();
    made(&world, id);
    let instance = Instance::new(&world);
    let start = || mounting(instance.start(), vec![mount(id, "/mnt/shared", false)]);
    world.done(start());
    world.refused(start(), Refused, "exists already");
    assert_eq!(world.systemd.units(), [instance_unit(&instance.id)]);
}

fn going(world: &World, unit: &str, state: UnitState) {
    world.systemd.insert(
        UnitInfo {
            unit: unit.to_owned(),
            state,
            exit_code: None,
            signal: None,
            oom_killed: false,
        },
        None,
    );
}

fn now_ms() -> u64 {
    u64::try_from(openseat_helper::deadline::boot_now().as_millis()).unwrap()
}

/// C91: the Hub gives a time on the clock that counts from boot; the
/// helper reads that clock itself and arms the timer for what is left, on
/// the timer's own clock. The two clocks are given ten minutes' difference
/// here, and a deadline 30 s ahead is armed 30 s ahead of the timer's now.
/// A helper that armed with the time it was given fails this.
#[test]
fn a_deadline_is_armed_for_what_is_left_on_the_timers_own_clock() {
    let world = World::new();
    let instance = InstanceId::new();
    let unit = run_unit(&instance);
    going(&world, &unit, UnitState::Active);
    *world.timers.now.lock().unwrap() = Duration::from_secs(10_000);
    let deadline_ms = now_ms() + 30_000;
    world.done(Operation::SetDeadline {
        unit: unit.clone(),
        deadline_ms,
        grace_ms: 120_000,
    });
    let armed = world.timers.armed.lock().unwrap();
    assert_eq!(armed.len(), 1);
    // 30 s left on the boot clock, within the time the call took; rounded
    // up to a whole second.
    assert!(
        (10_029..=10_031).contains(&armed[0].at.as_secs()),
        "{}",
        armed[0].at.as_secs()
    );
    assert_ne!(armed[0].at.as_secs(), deadline_ms / 1000);
    assert_eq!(armed[0].service, unit);
    // The program the timer starts makes the mark and stops the unit.
    let program = &armed[0].program;
    assert_eq!(program[0], "/usr/lib/openseat/openseat-helper");
    assert_eq!(program[1], "deadline");
    assert_eq!(program[2], unit);
    let result = world
        .run
        .join(format!("r/{instance}"))
        .join(openseat_types::paths::RUN_RESULT_DIR_NAME);
    assert_eq!(program[3], result.to_str().unwrap());
}

/// C101: the next arming leaves the timer made, and the earlier ones of
/// the unit are stopped after it.
#[test]
fn a_second_deadline_of_a_unit_stops_the_earlier_timers() {
    let world = World::new();
    let unit = run_unit(&InstanceId::new());
    going(&world, &unit, UnitState::Active);
    for _ in 0..2 {
        world.done(Operation::SetDeadline {
            unit: unit.clone(),
            deadline_ms: now_ms() + 30_000,
            grace_ms: 120_000,
        });
    }
    let armed = world.timers.armed.lock().unwrap();
    let stopped = world.timers.stopped.lock().unwrap();
    assert_eq!(armed.len(), 2);
    assert_ne!(armed[0].unit, armed[1].unit);
    assert_eq!(
        *stopped,
        [
            (unit.clone(), armed[0].unit.clone()),
            (unit.clone(), armed[1].unit.clone())
        ],
        "after each arming the earlier timers are stopped, the new one kept"
    );
}

/// The helper arms nothing for a deadline further away than the grace,
/// for a unit that is not the Hub's or not a run, build or instance, or
/// for a unit that is not going.
#[test]
fn a_deadline_is_refused_beyond_the_grace_for_a_foreign_unit_and_for_a_unit_not_going() {
    let world = World::new();
    let unit = run_unit(&InstanceId::new());
    going(&world, &unit, UnitState::Active);
    world.refused(
        Operation::SetDeadline {
            unit: unit.clone(),
            deadline_ms: now_ms() + 3_600_000,
            grace_ms: 120_000,
        },
        Invalid,
        "further ahead",
    );
    world.refused(
        Operation::SetDeadline {
            unit: unit.clone(),
            deadline_ms: now_ms(),
            grace_ms: 1_000,
        },
        Invalid,
        "grace",
    );
    for name in [
        "sshd.service",
        "openseat-hub.service",
        "openseat-r-x.service",
        "",
    ] {
        going(&world, name, UnitState::Active);
        world.refused(
            Operation::SetDeadline {
                unit: name.to_owned(),
                deadline_ms: now_ms(),
                grace_ms: 120_000,
            },
            Invalid,
            "not a run",
        );
    }
    // A unit of the right form that was never there, and one that ended:
    // there is nothing to stop, and no timer is made for it.
    let never = run_unit(&InstanceId::new());
    let ended = run_unit(&InstanceId::new());
    going(&world, &ended, UnitState::Exited);
    for unit in [never, ended] {
        world.refused(
            Operation::SetDeadline {
                unit,
                deadline_ms: now_ms(),
                grace_ms: 120_000,
            },
            NotFound,
            "not going",
        );
    }
    assert!(world.timers.armed.lock().unwrap().is_empty());
}

/// A service manager that keeps the timers that are live, and is slow
/// between the start of a timer and the stop of the earlier ones, so that
/// two armings overlap if nothing keeps them apart.
#[derive(Default)]
struct LiveTimers {
    live: Mutex<Vec<String>>,
    next: std::sync::atomic::AtomicU64,
}

impl TimerHost for LiveTimers {
    fn manager_start(&self, _budget: &Budget) -> Result<Duration, String> {
        Ok(Duration::ZERO)
    }
    fn armed(&self, plan: &TimerPlan, _budget: &Budget) -> Result<Armed, String> {
        Ok(Armed::At(plan.at))
    }
    fn discard(&self, _unit: &str) {}
    fn timer_now(&self) -> Duration {
        Duration::from_secs(1_000)
    }
    fn generation(&self, _service: &str) -> u64 {
        self.next.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1
    }
    fn start_timer(
        &self,
        plan: &TimerPlan,
        _budget: &openseat_helper::deadline::Budget,
    ) -> Result<(), String> {
        std::thread::sleep(Duration::from_millis(30));
        self.live.lock().unwrap().push(plan.unit.clone());
        std::thread::sleep(Duration::from_millis(30));
        Ok(())
    }
    fn stop_earlier(
        &self,
        service: &str,
        keep: &str,
        _budget: &openseat_helper::deadline::Budget,
    ) -> Result<(), String> {
        std::thread::sleep(Duration::from_millis(30));
        let prefix = format!(
            "dl-{}-",
            service.strip_suffix(".service").unwrap_or(service)
        );
        self.live
            .lock()
            .unwrap()
            .retain(|name| !openseat_helper::deadline::is_older_timer(&prefix, name, keep));
        Ok(())
    }
}

/// [C151(3)] Two requests for the deadline of one unit at once leave one
/// timer, the newer: neither stops the other's and leaves none.
#[test]
fn two_deadlines_of_one_unit_at_once_leave_exactly_one_timer_the_newer() {
    let host = LiveTimers::default();
    let unit = "openseat-r-1-7.service";
    for _ in 0..5 {
        host.live.lock().unwrap().clear();
        std::thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    openseat_helper::deadline::arm_deadline(
                        &host,
                        unit,
                        boot_ms() + 30_000,
                        vec!["/bin/true".to_owned()],
                    )
                    .unwrap();
                });
            }
        });
        let live = host.live.lock().unwrap().clone();
        assert_eq!(live.len(), 1, "{live:?}");
        let newest = host.next.load(std::sync::atomic::Ordering::SeqCst);
        assert!(live[0].ends_with(&format!("-{newest}.timer")), "{live:?}");
        host.next.store(0, std::sync::atomic::Ordering::SeqCst);
    }
}

/// A service manager whose start of a timer waits until another unit's
/// start is there too.
struct Meeting {
    inside: std::sync::atomic::AtomicUsize,
    met: std::sync::atomic::AtomicUsize,
}

impl TimerHost for Meeting {
    fn manager_start(&self, _budget: &Budget) -> Result<Duration, String> {
        Ok(Duration::ZERO)
    }
    fn armed(&self, plan: &TimerPlan, _budget: &Budget) -> Result<Armed, String> {
        Ok(Armed::At(plan.at))
    }
    fn discard(&self, _unit: &str) {}
    fn timer_now(&self) -> Duration {
        Duration::from_secs(1_000)
    }
    fn generation(&self, _service: &str) -> u64 {
        1
    }
    fn start_timer(
        &self,
        _plan: &TimerPlan,
        _budget: &openseat_helper::deadline::Budget,
    ) -> Result<(), String> {
        use std::sync::atomic::Ordering;
        self.inside.fetch_add(1, Ordering::SeqCst);
        let waited = std::time::Instant::now();
        while self.inside.load(Ordering::SeqCst) < 2 && waited.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(5));
        }
        if self.inside.load(Ordering::SeqCst) >= 2 {
            self.met.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    }
    fn stop_earlier(
        &self,
        _service: &str,
        _keep: &str,
        _budget: &openseat_helper::deadline::Budget,
    ) -> Result<(), String> {
        Ok(())
    }
}

/// [C153(3)] The armings of two units are at work at the same time: one
/// does not wait for the other's commands.
#[test]
fn the_deadlines_of_two_units_are_armed_at_the_same_time() {
    let host = Meeting {
        inside: Default::default(),
        met: Default::default(),
    };
    std::thread::scope(|scope| {
        for unit in ["openseat-r-1-1.service", "openseat-r-1-2.service"] {
            let host = &host;
            scope.spawn(move || {
                openseat_helper::deadline::arm_deadline(
                    host,
                    unit,
                    boot_ms() + 30_000,
                    vec!["/bin/true".to_owned()],
                )
                .unwrap();
            });
        }
    });
    assert_eq!(
        host.met.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "each saw the other inside its start"
    );
}

/// The boot clock in milliseconds, as the helper reads it.
fn boot_ms() -> u64 {
    u64::try_from(openseat_helper::deadline::boot_now().as_millis()).unwrap()
}

/// A service manager whose first start of a timer is slow, and which
/// remembers for what time each timer was made on the boot clock.
struct Slow {
    started: std::sync::atomic::AtomicU64,
    first_delay: Duration,
    plans: Mutex<Vec<u64>>,
    clock: std::time::Instant,
    boot0: Duration,
}

impl TimerHost for Slow {
    fn manager_start(&self, _budget: &Budget) -> Result<Duration, String> {
        Ok(Duration::ZERO)
    }
    fn armed(&self, plan: &TimerPlan, _budget: &Budget) -> Result<Armed, String> {
        Ok(Armed::At(plan.at))
    }
    fn discard(&self, _unit: &str) {}
    fn timer_now(&self) -> Duration {
        self.boot0 + self.clock.elapsed()
    }
    fn boot_now(&self) -> Duration {
        self.boot0 + self.clock.elapsed()
    }
    fn generation(&self, _service: &str) -> u64 {
        self.started
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1
    }
    fn start_timer(
        &self,
        plan: &TimerPlan,
        _budget: &openseat_helper::deadline::Budget,
    ) -> Result<(), String> {
        self.plans.lock().unwrap().push(plan.at.as_secs());
        if plan.unit.ends_with("-1.timer") {
            std::thread::sleep(self.first_delay);
        }
        Ok(())
    }
    fn stop_earlier(
        &self,
        _service: &str,
        _keep: &str,
        _budget: &openseat_helper::deadline::Budget,
    ) -> Result<(), String> {
        Ok(())
    }
}

fn slow(first_delay: Duration) -> Slow {
    Slow {
        started: Default::default(),
        first_delay,
        plans: Default::default(),
        clock: std::time::Instant::now(),
        boot0: Duration::from_secs(10_000),
    }
}

/// Waits until `done` holds, for up to 20 s.
fn until(what: &str, mut done: impl FnMut() -> bool) {
    let began = std::time::Instant::now();
    while !done() {
        assert!(began.elapsed() < Duration::from_secs(20), "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// [C154(1)] An arming that waited behind another of its unit arms for the
/// deadline it was given, not for that deadline and the wait.
#[test]
fn an_arming_that_waited_behind_another_arms_for_the_original_deadline() {
    let host = slow(Duration::from_secs(2));
    let unit = "openseat-r-3-1.service";
    let deadline_ms = 10_000_000 + 30_000; // 30 s after the boot clock's start
    std::thread::scope(|scope| {
        scope.spawn(|| {
            openseat_helper::deadline::arm_deadline(&host, unit, deadline_ms, vec![]).unwrap();
        });
        // The second request comes while the first is slow, and waits.
        until("the first to be at work", || {
            !host.plans.lock().unwrap().is_empty()
        });
        scope.spawn(|| {
            openseat_helper::deadline::arm_deadline(&host, unit, deadline_ms, vec![]).unwrap();
        });
    });
    let plans = host.plans.lock().unwrap().clone();
    assert_eq!(plans.len(), 2);
    // Whole seconds, rounded up: a few milliseconds may carry over.
    assert!((10_030..=10_031).contains(&plans[0]), "{plans:?}");
    assert!(
        (10_030..=10_031).contains(&plans[1]),
        "the second waited about 2 s and still arms for the deadline: {plans:?}"
    );
}

/// [C154(2)] A unit takes one arming at work and one waiting. A third
/// request is refused at once as busy, and a wait has a limit.
#[test]
fn a_unit_takes_no_second_waiting_request_and_a_wait_has_a_limit() {
    use openseat_helper::deadline::{ArmError, arm_deadline_waiting, unit_waiting};
    let host = slow(Duration::from_secs(6));
    let unit = "openseat-r-4-1.service";
    let deadline_ms = 10_000_000 + 30_000;
    let arm = |wait: Duration| {
        arm_deadline_waiting(
            &host,
            unit,
            deadline_ms,
            vec![],
            wait,
            Duration::from_secs(60),
        )
    };
    let (waiter_answer, third_answer, third_took) = std::thread::scope(|scope| {
        scope.spawn(|| arm(Duration::from_secs(30)));
        until("the first to be at work", || {
            !host.plans.lock().unwrap().is_empty()
        });
        // One waits, with a limit shorter than the first's work.
        let waiter = scope.spawn(|| arm(Duration::from_secs(2)));
        until("the waiter to wait", || unit_waiting(unit));
        // A third is refused at once.
        let began = std::time::Instant::now();
        let third = arm(Duration::from_secs(30));
        let took = began.elapsed();
        (waiter.join().unwrap(), third, took)
    });
    assert!(
        matches!(third_answer, Err(ArmError::Busy(_))),
        "{third_answer:?}"
    );
    assert!(third_took < Duration::from_secs(1), "{third_took:?}");
    assert!(
        matches!(waiter_answer, Err(ArmError::Failed(ref m)) if m.contains("waited")),
        "{waiter_answer:?}"
    );
    assert_eq!(
        host.plans.lock().unwrap().len(),
        1,
        "the waiter armed nothing"
    );
    // After all that no unit is kept.
    assert_eq!(
        openseat_helper::deadline::unit_locks_kept("openseat-r-4-"),
        0,
        "the slots are given back"
    );
}

/// [C154 round 3, 1] The waiter goes before a newcomer that arrives when
/// the holder lets go: a newcomer is refused as busy while a waiter has
/// not taken the free slot, and is not let past it. Many newcomers try at
/// once and over again; the waiter's timer is made second, and none of
/// the newcomers' is made before it.
#[test]
fn a_newcomer_does_not_take_the_slot_from_the_waiter_that_came_first() {
    use openseat_helper::deadline::{ArmError, arm_deadline_waiting, unit_waiting};
    let host = slow(Duration::from_millis(400));
    let unit = "openseat-r-6-1.service";
    let arm = |deadline_ms: u64| {
        arm_deadline_waiting(
            &host,
            unit,
            deadline_ms,
            vec![],
            Duration::from_secs(10),
            Duration::from_secs(60),
        )
    };
    let stop = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        // The holder, for the deadline of second 30, then the waiter, for 40.
        scope.spawn(|| arm(10_000_000 + 30_000).unwrap());
        until("the holder to be at work", || {
            !host.plans.lock().unwrap().is_empty()
        });
        let waiter = scope.spawn(|| arm(10_000_000 + 40_000).unwrap());
        until("the waiter to wait", || unit_waiting(unit));
        // Newcomers for the deadline of second 50, over and over, until
        // the waiter is done.
        let newcomers: Vec<_> = (0..3)
            .map(|_| {
                scope.spawn(|| {
                    while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                        match arm(10_000_000 + 50_000) {
                            Ok(()) | Err(ArmError::Busy(_)) => {}
                            Err(other) => panic!("{other:?}"),
                        }
                        std::thread::yield_now();
                    }
                })
            })
            .collect();
        waiter.join().unwrap();
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        for newcomer in newcomers {
            newcomer.join().unwrap();
        }
    });
    let plans = host.plans.lock().unwrap().clone();
    assert!((10_030..=10_031).contains(&plans[0]), "{plans:?}");
    assert!(
        (10_040..=10_041).contains(&plans[1]),
        "the waiter, which came first, goes next: {plans:?}"
    );
}

/// [C154 round 3, 2] One request has one budget: a request whose budget
/// runs out while it waits for the unit fails, and the host is not asked.
#[test]
fn a_request_whose_budget_is_spent_waiting_fails_before_it_asks_the_host() {
    use openseat_helper::deadline::{ArmError, arm_deadline_waiting, unit_waiting};
    let host = slow(Duration::from_secs(4));
    let unit = "openseat-r-7-1.service";
    let answer = std::thread::scope(|scope| {
        scope.spawn(|| {
            arm_deadline_waiting(
                &host,
                unit,
                10_000_000 + 30_000,
                vec![],
                Duration::from_secs(30),
                Duration::from_secs(60),
            )
        });
        until("the first to be at work", || {
            !host.plans.lock().unwrap().is_empty()
        });
        let _ = unit_waiting(unit);
        // The wait is allowed 30 s, the whole request only 1 s.
        arm_deadline_waiting(
            &host,
            unit,
            10_000_000 + 30_000,
            vec![],
            Duration::from_secs(30),
            Duration::from_secs(1),
        )
    });
    assert!(
        matches!(answer, Err(ArmError::Failed(ref m)) if m.contains("waited")),
        "{answer:?}"
    );
    assert_eq!(host.plans.lock().unwrap().len(), 1);
}

/// [C154(3, 6)] Many armings of many units, with waits and refusals at
/// once, leave no slot behind; a panic in an arming gives its slot back.
#[test]
fn the_slots_of_units_are_empty_after_concurrent_armings_and_after_a_panic() {
    use openseat_helper::deadline::arm_deadline_waiting;
    struct Panics;
    impl TimerHost for Panics {
        fn manager_start(&self, _budget: &Budget) -> Result<Duration, String> {
            Ok(Duration::ZERO)
        }
        fn armed(&self, plan: &TimerPlan, _budget: &Budget) -> Result<Armed, String> {
            Ok(Armed::At(plan.at))
        }
        fn discard(&self, _unit: &str) {}
        fn timer_now(&self) -> Duration {
            Duration::from_secs(1)
        }
        fn generation(&self, _service: &str) -> u64 {
            1
        }
        fn start_timer(
            &self,
            _plan: &TimerPlan,
            _budget: &openseat_helper::deadline::Budget,
        ) -> Result<(), String> {
            panic!("scripted fault: the arming panics");
        }
        fn stop_earlier(
            &self,
            _service: &str,
            _keep: &str,
            _budget: &openseat_helper::deadline::Budget,
        ) -> Result<(), String> {
            Ok(())
        }
    }
    let host = LiveTimers::default();
    std::thread::scope(|scope| {
        for n in 0..16 {
            let host = &host;
            scope.spawn(move || {
                let unit = format!("openseat-r-5-{}.service", n % 3);
                let _ = arm_deadline_waiting(
                    host,
                    &unit,
                    boot_ms() + 30_000,
                    vec![],
                    Duration::from_secs(5),
                    Duration::from_secs(30),
                );
            });
        }
    });
    let panicked = std::thread::spawn(|| {
        let _ = arm_deadline_waiting(
            &Panics,
            "openseat-r-5-9.service",
            boot_ms() + 30_000,
            vec![],
            Duration::from_secs(1),
            Duration::from_secs(30),
        );
    })
    .join();
    assert!(panicked.is_err(), "the arming panicked");
    // The unit is free again.
    arm_deadline_waiting(
        &LiveTimers::default(),
        "openseat-r-5-9.service",
        boot_ms() + 30_000,
        vec![],
        Duration::from_secs(1),
        Duration::from_secs(30),
    )
    .unwrap();
    assert_eq!(
        openseat_helper::deadline::unit_locks_kept("openseat-r-5-"),
        0
    );
}

// ---------------------------------------------------------------------
// One prefix per helper (C156).

fn unit_info(name: &str) -> UnitInfo {
    UnitInfo {
        unit: name.to_owned(),
        state: UnitState::Active,
        exit_code: None,
        signal: None,
        oom_killed: false,
    }
}

/// The units of three installations on one host, as systemd holds them.
fn plant_three_prefixes(world: &World) -> (Vec<String>, Vec<String>) {
    let mine = world.helper.policy().layout.prefix().clone();
    let (default, other) = (Prefix::default(), Prefix::new(Some("hostile")).unwrap());
    let id = InstanceId::new();
    let build = BuildId::new();
    let own = vec![mine.instance_unit(&id), mine.build_unit(build)];
    let foreign = vec![
        default.instance_unit(&id),
        default.build_unit(build),
        other.instance_unit(&id),
        other.build_unit(build),
        other.run_unit(&id),
        "openseat-ns-hostile-n-i-abcdefghijkl.service".to_owned(),
    ];
    for name in own.iter().chain(&foreign) {
        world.systemd.insert(unit_info(name), None);
    }
    (own, foreign)
}

#[test]
fn a_helper_lists_only_the_units_of_its_own_prefix() {
    for namespace in ["t", "hostile"] {
        let world = World::namespaced(namespace);
        let (own, _) = plant_three_prefixes(&world);
        let Reply::Units { units } = world.done(Operation::List) else {
            panic!()
        };
        let mut got: Vec<String> = units.into_iter().map(|u| u.unit).collect();
        got.sort();
        let mut want = own;
        want.sort();
        assert_eq!(got, want, "{namespace}");
    }
    // The default helper lists the default prefix's units, and a
    // namespace's units are none of its own.
    let world = World::new();
    let (own, _) = plant_three_prefixes(&world);
    let Reply::Units { units } = world.done(Operation::List) else {
        panic!()
    };
    assert_eq!(units.len(), own.len());
    assert!(units.iter().all(|u| !u.unit.contains("-ns-")));
}

#[test]
fn a_unit_of_another_prefix_is_refused_as_a_name_and_nothing_is_asked_of_systemd() {
    let world = World::namespaced("t");
    let (own, foreign) = plant_three_prefixes(&world);
    let calls = world.systemd.calls().len();
    for name in foreign.iter().filter(|n| !n.contains("-n-")) {
        world.refused(
            Operation::Stop {
                unit: name.clone(),
                grace_ms: 0,
            },
            Invalid,
            "not one of the Hub's",
        );
        world.refused(
            Operation::UnitStatus { unit: name.clone() },
            Invalid,
            "not one of the Hub's",
        );
        world.refused(
            Operation::SetDeadline {
                unit: name.clone(),
                deadline_ms: 1,
                grace_ms: 120_000,
            },
            Invalid,
            "not a run, a build or an instance",
        );
    }
    // Neither stopped, nor looked at, nor armed.
    assert_eq!(world.systemd.calls().len(), calls);
    assert!(world.timers.armed.lock().unwrap().is_empty());
    let mut left = world.systemd.units();
    left.sort();
    let mut all: Vec<String> = own.iter().chain(&foreign).cloned().collect();
    all.sort();
    assert_eq!(left, all);
    // Its own units answer.
    let Reply::Unit { unit } = world.done(Operation::UnitStatus {
        unit: own[0].clone(),
    }) else {
        panic!()
    };
    assert_eq!(unit.unit, own[0]);
    world.done(Operation::Stop {
        unit: own[1].clone(),
        grace_ms: 0,
    });
    assert!(!world.systemd.units().contains(&own[1]));
    // The default helper refuses a namespace's name the same way.
    let world = World::new();
    let id = InstanceId::new();
    world.refused(
        Operation::Stop {
            unit: Prefix::new(Some("t")).unwrap().instance_unit(&id),
            grace_ms: 0,
        },
        Invalid,
        "not one of the Hub's",
    );
}

#[test]
fn an_instance_of_a_namespace_is_named_by_its_prefix_in_every_unit_and_path() {
    let world = World::namespaced("t");
    let instance = Instance::new(&world);
    world.done(allow(&instance));
    let names: Vec<String> = world
        .started()
        .iter()
        .map(|s| s.unit.name.clone())
        .collect();
    assert_eq!(
        names,
        [
            format!("openseat-ns-t-n-i-{}.service", instance.id),
            format!("openseat-ns-t-i-{}.service", instance.id),
        ]
    );
    // A deadline is armed for it, by a timer of that prefix that tells
    // the program the namespace.
    world.systemd.set_active_state(&names[1], "active", false);
    world.done(Operation::SetDeadline {
        unit: names[1].clone(),
        deadline_ms: u64::try_from(openseat_helper::deadline::boot_now().as_millis()).unwrap()
            + 10_000,
        grace_ms: 120_000,
    });
    let armed = world.timers.armed.lock().unwrap();
    assert_eq!(armed.len(), 1);
    assert!(
        armed[0].unit.starts_with("dl-openseat-ns-t-i-"),
        "{}",
        armed[0].unit
    );
    assert_eq!(armed[0].program.last().map(String::as_str), Some("t"));
    drop(armed);
    world.done(Operation::Stop {
        unit: names[1].clone(),
        grace_ms: 0,
    });
    assert!(world.systemd.units().is_empty());
}

#[test]
fn the_sweep_of_networks_leaves_another_prefixs_units_and_namespaces_alone() {
    let world = World::namespaced("t");
    let netns = world.helper.policy().host.netns_dir.clone();
    std::fs::create_dir_all(&netns).unwrap();
    // Network units of the other installations, whose instances are
    // unknown to this systemd view, and a namespace file of each kind.
    let foreign = [
        "openseat-n-i-abcdefghijkl.service",
        "openseat-ns-hostile-n-i-abcdefghijkl.service",
    ];
    for name in foreign {
        world.systemd.insert(unit_info(name), None);
    }
    // In this helper's own directory: an orphan of its own, which goes,
    // and a name whose stem is another prefix's, which stays.
    let orphan = netns.join("i-orphan000000");
    std::fs::write(&orphan, "").unwrap();
    for other in ["ns-hostile-i-abcdefghijkl", "n-i-abc"] {
        std::fs::write(netns.join(other), "").unwrap();
    }
    assert_eq!(world.helper.sweep_networks(), 1);
    assert!(!orphan.exists());
    for kept in ["ns-hostile-i-abcdefghijkl", "n-i-abc"] {
        assert!(netns.join(kept).exists(), "{kept}");
    }
    let mut left = world.systemd.units();
    left.sort();
    assert_eq!(left, foreign);
    assert_eq!(world.helper.sweep_networks(), 0);
    // The default helper does not take a namespace's name for a stem.
    let world = World::new();
    let netns = world.helper.policy().host.netns_dir.clone();
    std::fs::create_dir_all(&netns).unwrap();
    std::fs::write(netns.join("ns-t-i-abcdefghijkl"), "").unwrap();
    assert_eq!(world.helper.sweep_networks(), 0);
    assert!(netns.join("ns-t-i-abcdefghijkl").exists());
}

/// C156(3): the helper's configuration and the prefix it was given are
/// one; a mismatch is a start that does not happen.
#[test]
fn a_prefix_that_is_not_the_configurations_is_refused() {
    let config = HubConfig::parse(
        &CONFIG
            .replace("DATA", "/var/lib/openseat")
            .replace("[isolation]", "[isolation]\nnamespace = \"t\""),
    )
    .unwrap();
    let err = Policy::from_config(
        &config,
        Path::new("/run/x"),
        &accounts(),
        "openseat",
        host(),
    )
    .unwrap_err();
    assert!(err.contains("openseat-ns-t"), "{err}");
}

/// C156(4): the account of another installation is foreign by the rule
/// that exists, whatever the two ranges: its id is never chosen, by the
/// default helper or by a namespace's.
#[test]
fn an_id_another_installations_account_holds_is_never_chosen() {
    for (namespace, theirs) in [
        (None, "openseat-ns-t-u"),
        (Some("t"), "openseat-u"),
        (Some("t"), "openseat-ns-hostile-u"),
    ] {
        let world = World::built(namespace, |_| {});
        let lines: String = (FIRST_ID..=LAST_ID - 1)
            .map(|id| format!("{theirs}{id}:x:{id}:{id}::/:/usr/sbin/nologin\n"))
            .collect();
        std::fs::write(world.helper.policy().getent.with_file_name("passwd"), lines).unwrap();
        let data = world.prepare_space(SpaceId::new());
        assert_eq!(world.uid_of(&data), LAST_ID, "{namespace:?} {theirs}");
        match world.call(Operation::PrepareSpace {
            space_id: SpaceId::new(),
        }) {
            Outcome::Error { message, .. } => assert!(message.contains("in use"), "{message}"),
            Outcome::Ok { reply } => panic!("another installation's id was chosen: {reply:?}"),
        }
    }
}

/// C156(4): `restore-accounts` holds the space whose id another
/// installation's record holds, and writes nothing over that record.
#[test]
fn restoring_the_accounts_holds_a_space_whose_id_another_installation_s_record_holds() {
    let world = World::new();
    let instance = Instance::new(&world);
    let other = Instance::new(&world);
    let uid = world.uid_of(&instance.data_dir);
    let userdb = world.helper.policy().userdb.clone();
    // The accounts are gone, as after a reboot; another installation's
    // helper wrote its own for the same id first.
    std::fs::remove_dir_all(&userdb).unwrap();
    let theirs = Prefix::new(Some("t")).unwrap();
    openseat_helper::users::ensure_account(&userdb, &theirs, uid).unwrap();
    let problems = world.helper.restore_accounts();
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].contains("another installation"), "{problems:?}");
    assert!(
        problems[0].contains(&format!("space {}", instance.space)),
        "{problems:?}"
    );
    // Their links are as they were; the helper wrote none of its own for
    // that id, and wrote the other space's.
    assert_eq!(
        std::fs::read_link(userdb.join(format!("{uid}.user"))).unwrap(),
        Path::new(&format!("openseat-ns-t-u{uid}.user"))
    );
    assert!(!userdb.join(format!("openseat-u{uid}.user")).exists());
    assert!(has_account(&world, world.uid_of(&other.data_dir)));
    // Held until an operator has acted.
    world.refused(
        instance.start(),
        HelperErrorCode::Refused,
        "until an operator has acted",
    );
    world.done(other.start());
    // The other installation's links survive the helper's own removals.
    openseat_helper::users::remove_account(&userdb, &Prefix::default(), uid);
    assert!(userdb.join(format!("{uid}.user")).exists());
}

const FIRST_GID: u32 = 70000;
const LAST_GID: u32 = 70006;

/// A world whose helper may make volumes.
fn volume_world() -> World {
    World::with(|policy| policy.volume_gids = Some((FIRST_GID, LAST_GID)))
}

fn create(id: VolumeId, hard: bool) -> Operation {
    Operation::VolumeCreate {
        volume_id: id,
        quota_bytes: 1_000_000,
        hard,
    }
}

/// Makes a volume; its directory and its group.
fn made(world: &World, id: VolumeId) -> (PathBuf, u32) {
    match world.done(create(id, false)) {
        Reply::Volume {
            gid,
            project_id: None,
        } => (volume_dir(world, id), gid),
        other => panic!("{other:?}"),
    }
}

fn volume_dir(world: &World, id: VolumeId) -> PathBuf {
    world.data.join("volumes/systemd").join(id.to_string())
}

fn owner_group_mode(path: &Path) -> (u32, u32, u32) {
    let meta = std::fs::symlink_metadata(path).unwrap();
    (meta.uid(), meta.gid(), meta.mode() & 0o7777)
}

/// Runs `work` while the entries `0` to `199` of `dir` and of `spare` are
/// swapped, as a program in the volume could.
fn while_swapped(dir: &Path, spare: &Path, work: impl FnOnce()) {
    let names: Vec<String> = (0..200).map(|n| n.to_string()).collect();
    while_names_swapped(dir, spare, &names, work);
}

fn while_names_swapped(dir: &Path, spare: &Path, names: &[String], work: impl FnOnce()) {
    /// Stops the swaps, also when `work` fails.
    struct Stop<'a>(&'a std::sync::atomic::AtomicBool);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
    let stop = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                for n in names {
                    let _ = rustix::fs::renameat_with(
                        rustix::fs::CWD,
                        dir.join(n),
                        rustix::fs::CWD,
                        spare.join(n),
                        rustix::fs::RenameFlags::EXCHANGE,
                    );
                }
            }
        });
        std::thread::sleep(Duration::from_millis(5));
        let _stop = Stop(&stop);
        work();
    });
}

/// The names in the records' directory, but for the lock's file.
fn records_of(world: &World) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(&world.helper.policy().userdb)
        .map(|entries| {
            entries
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .filter(|name| !name.starts_with('.'))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

#[test]
fn a_volume_is_made_for_a_group_of_its_own() {
    let world = volume_world();
    let (id, second) = (VolumeId::new(), VolumeId::new());
    let (dir, gid) = made(&world, id);
    assert_eq!(gid, FIRST_GID);
    assert_eq!(owner_group_mode(&dir), (0, gid, 0o2770));
    assert_eq!(owner_group_mode(dir.parent().unwrap()), (0, 0, 0o700));
    assert_eq!(
        owner_group_mode(&world.data.join("volumes")),
        (HUB.uid, HUB.gid, 0o700)
    );
    // A group and no user, by its name and by its number.
    let userdb = world.helper.policy().userdb.clone();
    let record = format!("openseat-v{gid}.group");
    assert_eq!(records_of(&world), [format!("{gid}.group"), record.clone()]);
    assert_eq!(
        std::fs::read_to_string(userdb.join(format!("{gid}.group"))).unwrap(),
        format!("{{\"groupName\":\"openseat-v{gid}\",\"gid\":{gid},\"disposition\":\"system\"}}\n")
    );
    assert_eq!(owner_group_mode(&userdb.join(record)), (0, 0, 0o644));

    let (other, other_gid) = made(&world, second);
    assert_ne!(gid, other_gid);
    assert_eq!(owner_group_mode(&other), (0, other_gid, 0o2770));
    world.refused(create(id, false), HelperErrorCode::VolumeExists, "already");
    assert_eq!(owner_group_mode(&dir), (0, gid, 0o2770));

    // The step ran in a unit of its own that is gone, with these rights
    // and no more.
    assert_eq!(world.systemd.units(), Vec::<String>::new());
    let started = world.started();
    assert_eq!(started.len(), 2);
    let unit = &started[0].unit;
    assert_eq!(unit.name, format!("openseat-v-{id}.service"));
    assert_eq!(
        unit.get("CapabilityBoundingSet"),
        Some(&Value::U64(0b10_0000_0000_0000_0001_1011))
    );
    assert_eq!(unit.get("RestrictSUIDSGID"), None);
    assert_eq!(unit.get("PrivateNetwork"), Some(&Value::Bool(true)));
    assert_eq!(
        unit.get("ProtectSystem"),
        Some(&Value::Str("strict".into()))
    );
    assert_eq!(
        unit.get("ReadWritePaths"),
        Some(&Value::List(vec![
            world.data.join("volumes").to_str().unwrap().to_owned()
        ]))
    );
    for path in ["BindPaths", "BindReadOnlyPaths", "User"] {
        assert_eq!(unit.get(path), None, "{path}");
    }

    // Without the range there are no volumes, and nothing is made.
    let world = World::new();
    world.refused(
        create(id, false),
        HelperErrorCode::VolumeNoGid,
        "isolation.volume_gids",
    );
    assert!(!world.data.join("volumes").exists());
}

#[test]
fn a_group_someone_has_is_not_taken() {
    let world = volume_world();
    let policy = world.helper.policy();
    // A group of the host.
    std::fs::write(
        policy.getent.with_file_name("group"),
        format!("staff:x:{FIRST_GID}:\n"),
    )
    .unwrap();
    // A process's own group, and one it holds besides.
    let process = plant_process(&world, 4242, 1);
    std::fs::write(
        process.join("status"),
        format!(
            "Name:\tx\nUid:\t1\t1\t1\t1\nGid:\t{0}\t{0}\t{0}\t{0}\nGroups:\t4 {1} \n",
            FIRST_GID + 1,
            FIRST_GID + 2
        ),
    )
    .unwrap();
    // Another prefix's volume, and one of its accounts.
    let theirs = Prefix::new(Some("t")).unwrap();
    let volumes = openseat_helper::users::ensure_volume_group;
    volumes(&policy.userdb, &theirs, FIRST_GID + 3).unwrap();
    openseat_helper::users::ensure_account(&policy.userdb, &theirs, FIRST_GID + 4).unwrap();
    // A dynamic user of systemd.
    std::fs::create_dir(&policy.dynamic_uid_dir).unwrap();
    std::fs::write(
        policy.dynamic_uid_dir.join((FIRST_GID + 5).to_string()),
        b"",
    )
    .unwrap();
    let before = records_of(&world);

    let first = VolumeId::new();
    assert_eq!(made(&world, first).1, LAST_GID);
    let second = VolumeId::new();
    world.refused(
        create(second, false),
        HelperErrorCode::VolumeNoGid,
        "every group",
    );
    assert!(!volume_dir(&world, second).exists());
    // Theirs are as they were, and are theirs to remove.
    world.done(Operation::VolumeRemove { volume_id: first });
    assert_eq!(records_of(&world), before);
    let problem = volumes(&policy.userdb, &Prefix::default(), FIRST_GID + 3).unwrap_err();
    assert!(problem.contains("another record"), "{problem}");
    openseat_helper::users::remove_volume_group(&policy.userdb, &Prefix::default(), FIRST_GID + 3);
    assert_eq!(records_of(&world), before);
}

#[test]
fn what_the_helper_did_not_make_is_unknown() {
    let world = volume_world();
    let unknown = |id: VolumeId| {
        for operation in [
            Operation::VolumeMeasure { volume_id: id },
            Operation::VolumeResize {
                volume_id: id,
                quota_bytes: 1,
            },
        ] {
            world.refused(
                operation,
                HelperErrorCode::VolumeUnknown,
                "not one this helper",
            );
        }
    };
    // Before there is any volume.
    unknown(VolumeId::new());
    assert_eq!(
        world.done(Operation::VolumeRemove {
            volume_id: VolumeId::new()
        }),
        Reply::Removed { removed: false }
    );
    assert!(!world.data.join("volumes").exists(), "a look makes nothing");

    let id = VolumeId::new();
    let (dir, gid) = made(&world, id);
    unknown(VolumeId::new());
    let measured = || world.done(Operation::VolumeMeasure { volume_id: id });
    measured();
    let give = |uid, gid, mode| {
        chown(&dir, Owner { uid, gid });
        chmod(&dir, mode);
    };
    for (uid, group, mode) in [
        (HUB.uid, gid, 0o2770),
        (0, FIRST_GID - 1, 0o2770),
        (0, LAST_GID + 1, 0o2770),
        (0, gid, 0o770),
        (0, gid, 0o2775),
    ] {
        give(uid, group, mode);
        unknown(id);
    }
    give(0, gid, 0o2770);
    measured();
    // A link, even to a directory that is all a volume's is.
    let elsewhere = world.data.join("elsewhere");
    std::fs::rename(&dir, &elsewhere).unwrap();
    symlink(&elsewhere, &dir).unwrap();
    unknown(id);
    std::fs::remove_file(&dir).unwrap();
    std::fs::write(&dir, b"").unwrap();
    unknown(id);

    // The directory around them must be root's alone.
    let kind = world.data.join("volumes/systemd");
    chown(&kind, HUB);
    world.refused(
        create(VolumeId::new(), false),
        HelperErrorCode::Refused,
        "only root can write",
    );
}

#[test]
fn removing_follows_no_link() {
    let world = volume_world();
    let id = VolumeId::new();
    let dir = volume_dir(&world, id);
    // Directories the content swaps for links to the outside, and back,
    // while the removal runs; often, for the moment that counts is short.
    let spare = world.data.join("spare");
    for _ in 0..20 {
        made(&world, id);
        symlink(&world.victim.file, dir.join("file")).unwrap();
        symlink(&world.victim.dir, dir.join("dir")).unwrap();
        std::fs::create_dir(&spare).unwrap();
        for n in 0..200 {
            std::fs::create_dir(dir.join(n.to_string())).unwrap();
            std::fs::write(dir.join(n.to_string()).join("shadow"), b"x").unwrap();
            symlink(&world.victim.dir, spare.join(n.to_string())).unwrap();
        }
        while_swapped(&dir, &spare, || {
            // It may stop at what was swapped; it may not follow it.
            let _ = world.call(Operation::VolumeRemove { volume_id: id });
        });
        world.victim.assert_untouched();
        if dir.exists() {
            world.done(Operation::VolumeRemove { volume_id: id });
        }
        world.victim.assert_untouched();
        assert!(!dir.exists());
        assert_eq!(records_of(&world), Vec::<String>::new());
        std::fs::remove_dir_all(&spare).unwrap();
    }

    // A link in a volume's place is removed itself, and what a failure
    // left of one too.
    symlink(&world.victim.dir, &dir).unwrap();
    let removed = Reply::Removed { removed: true };
    let remove = || world.done(Operation::VolumeRemove { volume_id: id });
    assert_eq!(remove(), removed);
    std::fs::create_dir(&dir).unwrap();
    assert_eq!(remove(), removed);
    assert_eq!(remove(), Reply::Removed { removed: false });
    world.victim.assert_untouched();
    // Its group can be given again.
    assert_eq!(made(&world, VolumeId::new()).1, FIRST_GID);
}

#[test]
fn the_measure_counts_what_the_group_cannot_use() {
    let world = volume_world();
    let id = VolumeId::new();
    let (dir, gid) = made(&world, id);
    let file = |name: &str, group: u32, mode: u32| {
        let path = dir.join(name);
        std::fs::write(&path, SECRET).unwrap();
        chown(&path, Owner { uid: 5, gid: group });
        chmod(&path, mode);
        path
    };
    let shared = file("shared", gid, 0o660);
    file("read", gid, 0o640);
    file("write", gid, 0o620);
    file("everyone", 5, 0o604);
    file("own\nline", gid, 0o600);
    file("others", 5, 0o660);
    std::fs::hard_link(&shared, dir.join("again")).unwrap();
    std::fs::create_dir(dir.join("closed")).unwrap();
    file("closed/inside", gid, 0o660);
    chown(&dir.join("closed"), Owner { uid: 5, gid });
    chmod(&dir.join("closed"), 0o700);
    // Its links are not followed and its target is not named.
    symlink(&world.victim.dir, dir.join("link")).unwrap();
    let measure = || match world.done(Operation::VolumeMeasure { volume_id: id }) {
        Reply::VolumeSize {
            bytes,
            files,
            unshared,
            mut unshared_paths,
        } => {
            unshared_paths.sort();
            (bytes, files, unshared, unshared_paths)
        }
        other => panic!("{other:?}"),
    };
    let blocks = |names: &[&str]| -> u64 {
        names
            .iter()
            .map(|name| std::fs::symlink_metadata(dir.join(name)).unwrap().blocks() * 512)
            .sum()
    };
    let (bytes, files, unshared, paths) = measure();
    assert_eq!(files, 8, "a file with two names is one, a directory none");
    assert_eq!(
        bytes,
        blocks(&[
            "shared",
            "read",
            "write",
            "everyone",
            "own\nline",
            "others",
            "closed",
            "closed/inside",
            "link"
        ])
    );
    assert_eq!(unshared, 3);
    assert_eq!(paths, ["closed", "others", "own\u{fffd}line"]);

    // Twenty paths at most, and all are counted.
    for n in 0..30 {
        file(&format!("private{n}"), gid, 0o600);
    }
    let (_, _, unshared, paths) = measure();
    assert_eq!((unshared, paths.len()), (33, 20));

    // What is swapped for a link while the walk runs is not followed:
    // the file at the links' target would be counted as unshared.
    let swapped = VolumeId::new();
    let (busy, gid) = made(&world, swapped);
    let spare = world.data.join("spare");
    std::fs::create_dir(&spare).unwrap();
    for n in 0..200 {
        let inside = busy.join(n.to_string());
        std::fs::create_dir(&inside).unwrap();
        chown(&inside, Owner { uid: 5, gid });
        chmod(&inside, 0o770);
        symlink(&world.victim.dir, spare.join(n.to_string())).unwrap();
    }
    while_swapped(&busy, &spare, || {
        for _ in 0..300 {
            match world.done(Operation::VolumeMeasure { volume_id: swapped }) {
                Reply::VolumeSize { unshared, .. } => assert_eq!(unshared, 0),
                other => panic!("{other:?}"),
            }
        }
    });

    // It ends with the caller's time, and only one runs.
    let outcome = world.call_until(Operation::VolumeMeasure { volume_id: id }, &|| true);
    assert!(
        matches!(&outcome, Outcome::Error { code: HelperErrorCode::Failed, message }
            if message.contains("stopped")),
        "{outcome:?}"
    );
    let second = std::cell::RefCell::new(None);
    world.call_until(Operation::VolumeMeasure { volume_id: id }, &|| {
        second
            .borrow_mut()
            .get_or_insert_with(|| world.call(Operation::VolumeMeasure { volume_id: id }));
        false
    });
    let second = second.into_inner().unwrap();
    assert!(
        matches!(
            second,
            Outcome::Error {
                code: HelperErrorCode::Busy,
                ..
            }
        ),
        "{second:?}"
    );

    // A tree too deep for the walk is refused, not followed to its end.
    let deep = VolumeId::new();
    let mut at = rustix::fs::open(
        made(&world, deep).0,
        rustix::fs::OFlags::DIRECTORY,
        rustix::fs::Mode::empty(),
    )
    .unwrap();
    for _ in 0..600 {
        rustix::fs::mkdirat(&at, "d", 0o770.into()).unwrap();
        at = rustix::fs::openat(
            &at,
            "d",
            rustix::fs::OFlags::DIRECTORY,
            rustix::fs::Mode::empty(),
        )
        .unwrap();
    }
    world.refused(
        Operation::VolumeMeasure { volume_id: deep },
        HelperErrorCode::Refused,
        "levels deep",
    );
}

#[test]
fn a_failed_step_leaves_nothing() {
    let world = volume_world();
    let id = VolumeId::new();
    let nothing = |why: &str| {
        assert!(!volume_dir(&world, id).exists(), "{why}");
        assert_eq!(records_of(&world), Vec::<String>::new(), "{why}");
        assert_eq!(world.systemd.units(), Vec::<String>::new(), "{why}");
    };
    let fails = |word: &str| {
        match world.call(create(id, false)) {
            Outcome::Error { message, .. } => assert!(message.contains(word), "{message}"),
            Outcome::Ok { reply } => panic!("{reply:?}"),
        }
        nothing(word);
    };
    let before = |hook: BeforeStep| *world.steps.before.lock().unwrap() = Some(hook);
    world.systemd.fail_next_start("no unit today");
    fails("no unit today");
    // The step's own words reach the caller.
    before(Box::new(|_| Err("the disk is gone".into())));
    fails("the disk is gone");
    // The directory the helper opened is swapped for another: the step
    // touches neither.
    let victim = world.victim.dir.clone();
    before(Box::new(move |step| {
        let step = on_volume(step);
        let dir = step.root.join(step.volume_id.to_string());
        std::fs::remove_dir(&dir).unwrap();
        symlink(victim, &dir).unwrap();
        Ok(())
    }));
    fails("step of volume");
    world.victim.assert_untouched();
    before(Box::new(|step| {
        let step = on_volume(step);
        let dir = step.root.join(step.volume_id.to_string());
        std::fs::rename(&dir, step.root.join("aside")).unwrap();
        std::fs::create_dir(&dir).unwrap();
        Ok(())
    }));
    fails("not the one the helper opened");
    std::fs::remove_dir(world.data.join("volumes/systemd/aside")).unwrap();
    // Another node gives the same group to its volume at the same moment.
    before(Box::new(|step| {
        let step = on_volume(step);
        let other = step.root.join("other-node");
        std::fs::create_dir(&other).unwrap();
        std::os::unix::fs::chown(&other, Some(0), step.gid).unwrap();
        Ok(())
    }));
    fails("same moment");
    std::fs::remove_dir(world.data.join("volumes/systemd/other-node")).unwrap();
    made(&world, id);

    // While one request makes a volume, another does not remove it.
    let slow = VolumeId::new();
    let (reached, at_step) = std::sync::mpsc::channel();
    let (go_on, wait) = std::sync::mpsc::channel::<()>();
    before(Box::new(move |_| {
        reached.send(()).unwrap();
        let _ = wait.recv_timeout(Duration::from_secs(20));
        Ok(())
    }));
    let helper = &world.helper;
    std::thread::scope(|scope| {
        let making = scope.spawn(move || helper.volumes().unwrap().create(slow, 1, false));
        at_step.recv_timeout(Duration::from_secs(20)).unwrap();
        world.refused(
            Operation::VolumeRemove { volume_id: slow },
            HelperErrorCode::Busy,
            "another request",
        );
        go_on.send(()).unwrap();
        assert!(making.join().unwrap().is_ok());
    });
}

/// After a reboot `/run/userdb` is empty: the groups come from the
/// directories, whatever else fails.
#[test]
fn groups_come_back_at_boot() {
    let world = volume_world();
    let (_, first) = made(&world, VolumeId::new());
    let (_, second) = made(&world, VolumeId::new());
    let before = records_of(&world);
    assert_eq!(before.len(), 4);
    // What is no volume gets no group.
    let stray = volume_dir(&world, VolumeId::new());
    std::fs::create_dir(&stray).unwrap();
    chown(
        &stray,
        Owner {
            uid: 0,
            gid: LAST_GID,
        },
    );
    let userdb = world.helper.policy().userdb.clone();
    std::fs::remove_dir_all(&userdb).unwrap();
    assert_eq!(world.helper.restore_accounts(), Vec::<String>::new());
    assert_eq!(records_of(&world), before);
    // Again changes nothing.
    assert_eq!(world.helper.restore_accounts(), Vec::<String>::new());
    assert_eq!(records_of(&world), before);

    // Another installation was first, and systemd too: both are said, and
    // the other record stays.
    std::fs::remove_dir_all(&userdb).unwrap();
    let theirs = Prefix::new(Some("t")).unwrap();
    openseat_helper::users::ensure_volume_group(&userdb, &theirs, first).unwrap();
    let dynamic = world.helper.policy().dynamic_uid_dir.clone();
    std::fs::create_dir(&dynamic).unwrap();
    std::fs::write(dynamic.join(second.to_string()), b"").unwrap();
    let mut problems = world.helper.restore_accounts();
    problems.sort();
    assert_eq!(problems.len(), 2, "{problems:?}");
    assert!(
        problems[0].contains(&format!("given id {second}")),
        "{problems:?}"
    );
    assert!(problems[1].contains("another record"), "{problems:?}");
    assert_eq!(
        std::fs::read_link(userdb.join(format!("{first}.group"))).unwrap(),
        Path::new(&format!("openseat-ns-t-v{first}.group"))
    );
}

/// Writes a program of a test. Another process writes it: were it this
/// one, a child of another test could hold it open for writing, and it
/// could not be started then.
fn write_program(path: &Path, text: &str) {
    let mut child = std::process::Command::new("/bin/sh")
        .args(["-c", "cat > \"$0\" && chmod 755 \"$0\""])
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success());
}

/// How [`quota_tools`] name a directory: by its inode and when it was made,
/// for another directory can get the inode later.
const KEY: &str = "stat -c '%i-%w'";

/// Programs that keep project ids by directory and limits in files of
/// `dir`, and a `mountinfo` in which `dir`'s file system has project
/// quotas. `data` is the world's, whose volumes `repquota` counts.
///
/// `<program>-fails` in `dir` lets every call of the program fail, and
/// `<program>-idle` lets it do nothing, with success; so too for the one
/// that takes a project away. `killed` stops them all, as the end of a
/// step's unit does.
fn quota_tools(dir: &Path, data: &Path) -> QuotaTools {
    let tools = QuotaTools {
        mountinfo: dir.join("mountinfo"),
        chattr: dir.join("chattr"),
        lsattr: dir.join("lsattr"),
        setquota: dir.join("setquota"),
        repquota: dir.join("repquota"),
        until: None,
    };
    let device = std::fs::metadata(dir).unwrap().dev();
    std::fs::write(
        &tools.mountinfo,
        format!(
            "28 1 {}:{} / / rw shared:1 - ext4 /dev/vda rw,prjquota\n",
            rustix::fs::major(device),
            rustix::fs::minor(device)
        ),
    )
    .unwrap();
    let head = |name: &str| {
        let dir = dir.display();
        format!(
            "#!/bin/sh\nPATH=/usr/bin:/bin\nT={dir}\n\
             key() {{ {KEY} \"$1\" | tr -c '0-9\\n' -; }}\n\
             [ ! -e $T/killed ] || exit 9\n\
             [ ! -e $T/{name}-fails ] || exit 1\n\
             [ ! -e $T/{name}-idle ] || exit 0\n"
        )
    };
    // The project of a directory is in `project-<key>`, with `-` behind it
    // when it has not the flag. No directory gets a project whose limit of
    // files is reached, as on ext4, unless `chattr-lenient` is there; `chattr-taken` lets another file take the
    // last one, once. `chattr-late` makes a file right before a
    // project is given, `chattr-slow` waits there, `chattr-shares` lets another file count for it from
    // then on, `chattr-once` does so once, and `chattr-dies` ends all right
    // after it.
    write_program(
        &tools.chattr,
        &(head("chattr")
            + r##"[ "$1 $4" = '-p .' ] || exit 9
case $3 in
+P) flag=
    [ ! -e $T/chattr-slow ] || sleep 12
    [ ! -e $T/chattr-late ] || echo x > late
    [ ! -e $T/chattr-taken ] || { rm $T/chattr-taken; echo 1 > $T/extra-$2; }
    [ -e $T/chattr-lenient ] || $T/repquota -P -n -v -p -O csv /dev/vda | awk -F, -v p="#$2" '
        $1 == p && $10 > 0 && $8 + 1 > $10 { exit 1 }' || exit 1 ;;
-P) flag=-
    [ ! -e $T/undo-fails ] || exit 1 ;;
*) exit 9 ;;
esac
file=$T/project-$(key .)
if [ "$2$flag" = 0- ]; then rm -f $file; else echo $2 $flag > $file; fi
[ $3 = +P ] || exit 0
[ ! -e $T/chattr-shares ] || echo 1 > $T/extra-$2
[ ! -e $T/chattr-once ] || { rm $T/chattr-once; echo 1 > $T/extra-$2; }
[ ! -e $T/chattr-dies ] || mv $T/chattr-dies $T/killed
"##),
    );
    // As the real one: a name that starts with `-` is an option, unless
    // `--` came before; each path is printed as it is.
    write_program(
        &tools.lsattr,
        &(head("lsattr")
            + r##"[ "$1 $2" = '-dp --' ] || exit 9
shift 2
printf '%s\n' "$@" >> $T/asked
for name in "$@"; do
    id= flag=-
    [ ! -e $T/project-$(key "$name") ] || read id flag < $T/project-$(key "$name")
    flags=---P----
    [ -z "$flag" ] && [ ! -e $T/no-flag ] || flags=--------
    printf '%5s %s %s\n' "${id:-0}" $flags "$name"
    [ ! -e $T/twice ] || echo "500002 $flags $name"
done
"##),
    );
    // `setquota-taken` lets another file count for the project, once, as soon
    // as it has a limit.
    write_program(
        &tools.setquota,
        &(head("setquota")
            + r##"echo "$@" >> $T/limits
echo "#$2,ok,ok,0,$3,$4,0,0,$5,$6,0" > $T/limit-$2
[ ! -e $T/setquota-taken ] || { rm $T/setquota-taken; echo 1 > $T/extra-$2; }
"##),
    );
    // `repquota-taken` holds a number of calls and a project that another
    // file counts for after them.
    //
    // Each directory in `volumes`, whatever its name, counts for the
    // project it has (unless `uncounted` is there), and so many files more as `extra-<project>` says. A
    // name in `mounted` is not looked at.
    let count = r##"[ "$*" = '-P -n -v -p -O csv /dev/vda' ] || exit 9
echo Project,BlockStatus,FileStatus,BlockUsed,BlockSoftLimit,BlockHardLimit,BlockGrace,FileUsed,FileSoftLimit,FileHardLimit,FileGrace
cd DATA/volumes || exit 0
skip=$(cat $T/mounted 2>/dev/null)
{
    for d in */* */*/*; do [ "${d##*/}" = "$skip" ] || printf '%s\n' "$d"; done |
        xargs -d '\n' stat -c '%i-%w' 2>/dev/null | tr -c '0-9\n' - | sed 's/^/D /'
    cd $T
    for f in project-*; do
        [ ! -e $f ] || [ -e $T/uncounted ] || { read id flag < $f; echo "P ${f#project-} $id"; }
    done
    for f in extra-*; do [ ! -e $f ] || echo "E ${f#extra-} $(cat $f)"; done
    cat limit-* 2>/dev/null | sed 's/^#/L /;s/,/ /g'
} | awk '
$1 == "D" { live[$2] = 1 }
$1 == "P" && ($2 in live) && $3 ~ /^[0-9]+$/ { all[$3] = 1; files[$3]++ }
$1 == "E" { all[$2] = 1; files[$2] += $3 }
$1 == "L" { all[$2] = 1; blocks[$2] = $7; inodes[$2] = $11 }
END { for (p in all) printf "#%s,ok,ok,%d,0,%s,0,%d,0,%s,0\n", p, files[p] * 4, blocks[p] + 0, files[p], inodes[p] + 0 }'
[ -e $T/repquota-taken ] || exit 0
read left project < $T/repquota-taken
[ $left -gt 1 ] || { rm $T/repquota-taken; echo 1 > $T/extra-$project; exit 0; }
echo $((left - 1)) $project > $T/repquota-taken
"##;
    write_program(
        &tools.repquota,
        &(head("repquota") + &count.replace("DATA", data.to_str().unwrap())),
    );
    tools
}

/// A world whose helper may set quotas, with the programs of
/// [`quota_tools`] in `tools`.
fn quota_world(tools: &Path) -> World {
    quota_world_with(tools, |_| {})
}

fn quota_world_with(tools: &Path, change: impl FnOnce(&mut Policy)) -> World {
    World::with(|policy| {
        policy.volume_gids = Some((FIRST_GID, LAST_GID));
        policy.project_ids = Some((500_000, 500_002));
        policy.quota_tools = quota_tools(tools, policy.layout.data_dir());
        policy.podman_backends = vec![PodmanEntry {
            name: "containers".into(),
            runtime_user: "openseat-runtime".into(),
            other_ids: [(10_000, 60_000), (9000, 9999)],
            volume_gids: Some((61_000, 61_999)),
        }];
        policy.passwd = tools.join("passwd");
        policy.subgid = tools.join("subgid");
        std::fs::write(
            &policy.passwd,
            format!("root:x:0:0::/:/bin/sh\nopenseat-runtime:x:{RUNTIME}:{RUNTIME}::/:/bin/sh\n"),
        )
        .unwrap();
        std::fs::write(
            &policy.subgid,
            format!("user:100000:65536\nopenseat-runtime:{SUBORDINATE}:65536\n"),
        )
        .unwrap();
        change(policy);
    })
}

/// The user that runs Podman in [`quota_world`], and the host's id of its
/// containers' id 1.
const RUNTIME: u32 = 60_010;
const SUBORDINATE: u32 = 1_000_000;

/// The host's id of the group a volume of that entry has: container id
/// 61000.
const PODMAN_GROUP: Owner = Owner {
    uid: RUNTIME,
    gid: SUBORDINATE + 60_999,
};

/// Makes the directory of a volume as the maintenance container of the
/// entry does.
fn podman_volume(world: &World, id: VolumeId) -> PathBuf {
    let around = world.data.join("volumes/podman/containers");
    let dir = around.join(id.to_string());
    std::fs::create_dir_all(&dir).unwrap();
    chown(&world.data.join("volumes"), HUB);
    let runtime = Owner {
        uid: RUNTIME,
        gid: RUNTIME,
    };
    chown(&around, runtime);
    chmod(&around, 0o700);
    chown(&dir, PODMAN_GROUP);
    chmod(&dir, 0o2770);
    dir
}

fn quota_of(volume_id: VolumeId, quota_bytes: u64) -> Operation {
    Operation::VolumeQuota {
        backend: "containers".into(),
        volume_id,
        quota_bytes,
    }
}

/// Where [`quota_tools`] keep the project of a directory.
fn project_file(tools: &Path, dir: &Path) -> PathBuf {
    let output = std::process::Command::new("/bin/sh")
        .args(["-c", &format!("{KEY} \"$0\" | tr -c '0-9\\n' -")])
        .arg(dir)
        .output()
        .unwrap();
    let key = String::from_utf8(output.stdout).unwrap();
    assert!(!key.trim().is_empty(), "{}", dir.display());
    tools.join(format!("project-{}", key.trim()))
}

fn project_of(tools: &Path, dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(project_file(tools, dir)).ok()?;
    text.split_whitespace().next().map(str::to_owned)
}

/// What the stand-ins were told to limit so far.
fn limits_of(tools: &Path) -> String {
    std::fs::read_to_string(tools.join("limits")).unwrap_or_default()
}

/// DL-17. No project is given twice, whichever kind is first; the owner
/// and the mode stay.
#[test]
fn a_podman_volume_gets_a_project_of_its_own_and_a_limit() {
    let tools = tempfile::tempdir().unwrap();
    let world = quota_world(tools.path());
    // Before any volume of `systemd` was made.
    let id = VolumeId::new();
    let dir = podman_volume(&world, id);
    let untouched = || assert_eq!(owner_group_mode(&dir), (RUNTIME, PODMAN_GROUP.gid, 0o2770));
    assert_eq!(world.done(quota_of(id, 1_000_000)), Reply::Done);
    assert_eq!(project_of(tools.path(), &dir).unwrap(), "500000");
    assert_eq!(
        limits_of(tools.path()),
        "-P 500000 0 0 0 1 /dev/vda\n-P 500000 0 977 0 1024 /dev/vda\n"
    );
    untouched();
    // Changed, with files in it and used: the project it has.
    std::fs::write(dir.join("file"), b"x").unwrap();
    std::fs::write(tools.path().join("extra-500000"), "1").unwrap();
    assert_eq!(world.done(quota_of(id, 1 << 30)), Reply::Done);
    assert!(limits_of(tools.path()).ends_with("\n-P 500000 0 1048576 0 65536 /dev/vda\n"));
    assert_eq!(project_of(tools.path(), &dir).unwrap(), "500000");
    untouched();
    assert_eq!(std::fs::read(dir.join("file")).unwrap(), b"x");

    assert!(matches!(
        world.done(create(VolumeId::new(), true)),
        Reply::Volume {
            project_id: Some(500_001),
            ..
        }
    ));
    let third = VolumeId::new();
    let last = podman_volume(&world, third);
    world.done(quota_of(third, 1));
    assert_eq!(project_of(tools.path(), &last).unwrap(), "500002");
    let fourth = VolumeId::new();
    let none = podman_volume(&world, fourth);
    let quota = HelperErrorCode::VolumeQuotaUnavailable;
    world.refused(quota_of(fourth, 1), quota, "in use");
    assert_eq!(project_of(tools.path(), &none), None);
    assert_eq!(world.systemd.units(), Vec::<String>::new());
}

/// The helper takes the groups of an entry's volumes as the Hub does: from
/// the key, or the default; and none when the Hub has no volumes there.
/// Mutation caught: a range of the helper's own.
#[test]
fn the_groups_of_the_podman_entry_are_the_hubs() {
    let groups = |podman: &str| {
        let text = CONFIG.replace("DATA", "/var/lib/openseat")
            + "[[images]]\nname = \"default\"\nreference = \"localhost/r-python:1\"\n"
            + "[[backends]]\nname = \"containers\"\nkind = \"podman\"\ndefault = true\n"
            + "[backends.podman]\n"
            + podman;
        let config = HubConfig::parse(&text).unwrap();
        let policy = Policy::from_config(
            &config,
            Path::new("/run/openseat"),
            &accounts(),
            "openseat",
            host(),
        )
        .unwrap();
        policy.podman_backends[0].volume_gids
    };
    assert_eq!(groups(""), Some((61_000, 61_999)));
    assert_eq!(
        groups("volume_gids = [62000, 62999]"),
        Some((62_000, 62_999))
    );
    assert_eq!(groups("space_uids = [20000, 61500]"), None);
}

/// Where the Hub has no volumes on the entry, because the range of their
/// groups meets another, nothing is one. Mutation caught: no range taken as
/// every group.
#[test]
fn a_podman_entry_without_groups_for_volumes_has_none() {
    let tools = tempfile::tempdir().unwrap();
    let world = quota_world_with(tools.path(), |policy| {
        policy.podman_backends[0].volume_gids = None;
    });
    let id = VolumeId::new();
    podman_volume(&world, id);
    world.refused(quota_of(id, 1), HelperErrorCode::VolumeUnknown, "");
}

/// Whatever is not a volume of the entry is unknown, by one answer that
/// does not say what is there, and nothing is asked of it or done to it.
#[test]
fn what_is_no_volume_of_the_podman_entry_is_unknown() {
    let tools = tempfile::tempdir().unwrap();
    let world = quota_world(tools.path());
    let id = VolumeId::new();
    let dir = podman_volume(&world, id);
    let mut answers = std::collections::BTreeSet::new();
    let mut unknown = |what: &str| match world.call(quota_of(id, 1)) {
        Outcome::Error {
            code: HelperErrorCode::VolumeUnknown,
            message,
        } => {
            answers.insert(message);
        }
        other => panic!("{what}: {other:?}"),
    };
    let give = |uid, gid, mode| {
        chown(&dir, Owner { uid, gid });
        chmod(&dir, mode);
    };
    let (own, group) = (RUNTIME, PODMAN_GROUP.gid);
    for (uid, gid, mode) in [
        (0, group, 0o2770),
        (HUB.uid, group, 0o2770),
        (group, group, 0o2770),
        // The runtime user's own group, a space's, a build's, nobody's, a
        // reserved one, one before and one after the range.
        (own, RUNTIME, 0o2770),
        (own, SUBORDINATE + 9999, 0o2770),
        (own, SUBORDINATE + 8999, 0o2770),
        (own, SUBORDINATE + 65_533, 0o2770),
        (own, SUBORDINATE + 998, 0o2770),
        (own, SUBORDINATE - 1, 0o2770),
        (own, SUBORDINATE + 65_535, 0o2770),
        // No other's, but beside the groups of the entry's volumes.
        (own, SUBORDINATE + 60_998, 0o2770),
        (own, SUBORDINATE + 61_999, 0o2770),
        (own, SUBORDINATE + 7999, 0o2770),
        (own, FIRST_GID, 0o2770),
        (own, group, 0o770),
        (own, group, 0o2775),
    ] {
        give(uid, gid, mode);
        unknown(&format!("{uid} {gid} {mode:o}"));
    }
    give(own, group, 0o2770);

    // A link in the place of each part, to what would be a volume; a file.
    let elsewhere = world.data.join("elsewhere");
    for part in [
        dir.clone(),
        dir.parent().unwrap().to_owned(),
        world.data.join("volumes/podman"),
    ] {
        std::fs::rename(&part, &elsewhere).unwrap();
        unknown("nothing");
        symlink(&elsewhere, &part).unwrap();
        unknown("a link");
        std::fs::remove_file(&part).unwrap();
        std::fs::write(&part, b"").unwrap();
        unknown("a file");
        std::fs::remove_file(&part).unwrap();
        std::fs::rename(&elsewhere, &part).unwrap();
    }
    // The directory of the backend is another's, or others write to it.
    let around = dir.parent().unwrap();
    chown(around, HUB);
    unknown("the Hub's");
    chown(around, PODMAN_GROUP);
    chmod(around, 0o770);
    unknown("the group's");
    chmod(around, 0o700);
    assert_eq!(answers.len(), 1, "{answers:?}");
    let not_configured = Operation::VolumeQuota {
        backend: "default".into(),
        volume_id: id,
        quota_bytes: 1,
    };
    world.refused(not_configured, HelperErrorCode::VolumeUnknown, "default");
    assert!(!tools.path().join("asked").exists());
    assert_eq!(limits_of(tools.path()), "");
    assert_eq!(world.done(quota_of(id, 1)), Reply::Done);
}

/// Without the runtime user or its one range of ids, no directory is known
/// to be the entry's.
#[test]
fn a_podman_entry_without_its_ids_has_no_quotas() {
    let tools = tempfile::tempdir().unwrap();
    let world = quota_world(tools.path());
    let id = VolumeId::new();
    podman_volume(&world, id);
    let (passwd, subgid) = (tools.path().join("passwd"), tools.path().join("subgid"));
    let good = std::fs::read_to_string(&subgid).unwrap();
    for text in [
        String::new(),
        format!("other:{SUBORDINATE}:65536\n"),
        format!("openseat-runtime:{SUBORDINATE}:65535\n"),
        format!("openseat-runtime:{SUBORDINATE}\n"),
        "openseat-runtime:0:65536\n".to_owned(),
        "openseat-runtime:4294967000:65536\n".to_owned(),
        format!("{good}{RUNTIME}:3000000:65536\n"),
    ] {
        std::fs::write(&subgid, &text).unwrap();
        world.refused(quota_of(id, 1), HelperErrorCode::Refused, "65536");
    }
    // By the number of the user, as the file may name it.
    std::fs::write(&subgid, format!("{RUNTIME}:{SUBORDINATE}:65536\n")).unwrap();
    assert_eq!(world.done(quota_of(id, 1)), Reply::Done);
    for text in ["", "openseat-runtime:x:0:0::/:/bin/sh\n"] {
        std::fs::write(&passwd, text).unwrap();
        world.refused(quota_of(id, 1), HelperErrorCode::Refused, "no user");
    }
}

/// What is in a volume before it has a project would count for nobody.
#[test]
fn only_an_empty_podman_volume_gets_a_project() {
    let tools = tempfile::tempdir().unwrap();
    let world = quota_world(tools.path());
    let id = VolumeId::new();
    let dir = podman_volume(&world, id);
    let refused = |what: &str| {
        world.refused(quota_of(id, 1), HelperErrorCode::Refused, "holds files");
        assert_eq!(world.systemd.units(), Vec::<String>::new(), "{what}");
    };
    std::fs::write(dir.join(".hidden"), b"x").unwrap();
    refused("a file");
    // A project of another range is none, nor is one whose flag is missing.
    std::fs::write(project_file(tools.path(), &dir), "7\n").unwrap();
    refused("another project");
    std::fs::write(project_file(tools.path(), &dir), "500001\n").unwrap();
    std::fs::write(tools.path().join("no-flag"), b"").unwrap();
    refused("no flag");
    std::fs::remove_file(tools.path().join("no-flag")).unwrap();
    std::fs::remove_file(project_file(tools.path(), &dir)).unwrap();
    assert_eq!(limits_of(tools.path()), "");
    std::fs::remove_file(dir.join(".hidden")).unwrap();

    // A file made while the step runs: once before it looks, and once after
    // it looked, when the directory loses its project and the limit again.
    let late = dir.join("late");
    let made = late.clone();
    *world.steps.before.lock().unwrap() = Some(Box::new(move |_| {
        std::fs::write(made, b"x").map_err(|e| e.to_string())
    }));
    refused("before the step looks");
    assert_eq!(limits_of(tools.path()), "");
    std::fs::remove_file(&late).unwrap();
    std::fs::write(tools.path().join("chattr-late"), b"").unwrap();
    refused("after the step looked");
    assert!(late.exists());
    assert_eq!(project_of(tools.path(), &dir), None);
    assert!(limits_of(tools.path()).ends_with("-P 500000 0 0 0 0 /dev/vda\n"));
    std::fs::remove_file(tools.path().join("chattr-late")).unwrap();
    std::fs::remove_file(&late).unwrap();
    assert_eq!(world.done(quota_of(id, 1)), Reply::Done);
}

/// Each way in which the host cannot do it says so, and leaves the volume
/// as it was.
#[test]
fn a_podman_quota_the_host_cannot_set_is_unavailable() {
    let quota = HelperErrorCode::VolumeQuotaUnavailable;
    let tools = tempfile::tempdir().unwrap();
    let world = quota_world(tools.path());
    let id = VolumeId::new();
    let dir = podman_volume(&world, id);
    let mounts = std::fs::read_to_string(tools.path().join("mountinfo")).unwrap();
    for (text, word) in [
        (mounts.replace(",prjquota", ""), "mount it with `prjquota`"),
        (mounts.replace("ext4", "btrfs"), "XFS or ext4"),
    ] {
        std::fs::write(tools.path().join("mountinfo"), text).unwrap();
        world.refused(quota_of(id, 1), quota, word);
    }
    std::fs::write(tools.path().join("mountinfo"), mounts).unwrap();
    for (part, word) in [
        ("setquota-fails", "setquota"),
        ("setquota-idle", "ended well and the limits"),
        ("chattr-fails", "chattr"),
        ("chattr-idle", "ended well and the directory"),
        ("no-flag", "ended well and the directory"),
        ("lsattr-fails", "does not tell the project id"),
        ("twice", "does not tell the project id"),
    ] {
        std::fs::write(tools.path().join(part), b"").unwrap();
        world.refused(quota_of(id, 1), quota, word);
        assert_eq!(project_of(tools.path(), &dir), None, "{part}");
        let limit = std::fs::read_to_string(tools.path().join("limit-500000")).unwrap_or_default();
        assert!(
            ["", "#500000,ok,ok,0,0,0,0,0,0,0,0\n"].contains(&&*limit),
            "{part}: {limit}"
        );
        std::fs::remove_file(tools.path().join(part)).unwrap();
    }
    // The helper reads the project itself, whatever the step said.
    let project = project_file(tools.path(), &dir);
    *world.steps.after.lock().unwrap() = Some(Box::new(move || {
        std::fs::write(project, "7\n").unwrap();
    }));
    world.refused(quota_of(id, 1), quota, "ended and its directory");

    let world = quota_world_without_projects(tools.path());
    podman_volume(&world, id);
    world.refused(quota_of(id, 1), quota, "storage.project_ids");
}

/// [`quota_world`] without `storage.project_ids`.
fn quota_world_without_projects(tools: &Path) -> World {
    quota_world_with(tools, |policy| policy.project_ids = None)
}

/// Whoever owns a directory can give it the project of another volume, or
/// hide the volume that has one.
#[test]
fn the_project_of_another_volume_is_neither_limited_nor_given() {
    let tools = tempfile::tempdir().unwrap();
    let world = quota_world(tools.path());
    let own = VolumeId::new();
    let id = VolumeId::new();
    world.done(create(own, true));
    let dir = podman_volume(&world, id);
    let before = limits_of(tools.path());
    std::fs::write(project_file(tools.path(), &dir), "500000\n").unwrap();
    world.refused(
        quota_of(id, 1 << 40),
        HelperErrorCode::Refused,
        "not its own",
    );
    assert_eq!(limits_of(tools.path()), before);
    // Of another volume of the same entry too.
    std::fs::write(project_file(tools.path(), &dir), "500001\n").unwrap();
    let copy = VolumeId::new();
    let twin = podman_volume(&world, copy);
    std::fs::write(project_file(tools.path(), &twin), "500001\n").unwrap();
    world.refused(
        quota_of(copy, 1 << 40),
        HelperErrorCode::Refused,
        "not its own",
    );
    assert_eq!(limits_of(tools.path()), before);
    std::fs::remove_dir(&twin).unwrap();

    // Its project is changed after the helper read it.
    std::fs::remove_file(project_file(tools.path(), &dir)).unwrap();
    world.done(quota_of(id, 1 << 30));
    let before = limits_of(tools.path());
    let project = project_file(tools.path(), &dir);
    *world.steps.before.lock().unwrap() = Some(Box::new(move |_| {
        std::fs::write(project, "500000\n").map_err(|e| e.to_string())
    }));
    let Outcome::Error { code, message } = world.call(quota_of(id, 1)) else {
        panic!("the limit of a project was changed that the directory has not");
    };
    assert_eq!(code, HelperErrorCode::Failed);
    assert!(message.contains("another project"), "{message}");
    assert_eq!(limits_of(tools.path()), before);
    std::fs::write(project_file(tools.path(), &dir), "500001\n").unwrap();

    // The volume with 500001 is hidden, by the runtime user or by the Hub:
    // its files are still counted, so neither kind is given its project.
    world.done(quota_of(id, 1 << 30));
    let limit = tools.path().join("limit-500001");
    let used = std::fs::read_to_string(&limit).unwrap();
    assert!(used.contains(",1048576,"), "{used}");
    let hidden = world.data.join("volumes/hidden");
    std::fs::rename(world.data.join("volumes/podman"), &hidden).unwrap();
    let hard = VolumeId::new();
    assert!(matches!(
        world.done(create(hard, true)),
        Reply::Volume {
            project_id: Some(500_002),
            ..
        }
    ));
    let last = VolumeId::new();
    let quota = HelperErrorCode::VolumeQuotaUnavailable;
    world.refused(create(last, true), quota, "in use");
    assert!(!volume_dir(&world, last).exists());
    // What a removed volume leaves, as a file a program still has open.
    world.done(Operation::VolumeRemove { volume_id: hard });
    let left = tools.path().join("extra-500002");
    std::fs::write(&left, "1").unwrap();
    let next = podman_volume(&world, last);
    world.refused(quota_of(last, 1), quota, "in use");
    assert_eq!(project_of(tools.path(), &next), None);
    assert_eq!(
        std::fs::read_to_string(&limit).unwrap(),
        used,
        "the limit of the hidden volume stays"
    );
    // The volumes of `systemd` are hidden: none of their projects either.
    std::fs::rename(
        world.data.join("volumes/systemd"),
        world.data.join("volumes/hidden-too"),
    )
    .unwrap();
    std::fs::remove_file(&left).unwrap();
    world.done(quota_of(last, 1));
    assert_eq!(project_of(tools.path(), &next).unwrap(), "500002");
}

/// Whatever the runtime user puts into its directory, the volumes of both
/// kinds get their quotas, in time.
#[test]
fn no_podman_directory_stops_the_quotas_of_others() {
    let hard = |tools: &Path, world: &World, what: &str| {
        let started = Instant::now();
        assert!(
            matches!(
                world.done(create(VolumeId::new(), true)),
                Reply::Volume {
                    project_id: Some(_),
                    ..
                }
            ),
            "{what}"
        );
        let id = VolumeId::new();
        let dir = podman_volume(world, id);
        assert_eq!(world.done(quota_of(id, 1)), Reply::Done, "{what}");
        assert!(project_of(tools, &dir).is_some(), "{what}");
        let took = started.elapsed();
        assert!(took < Duration::from_secs(12), "{what}: {took:?}");
    };
    // A volume whose project cannot be read.
    let tools = tempfile::tempdir().unwrap();
    let world = quota_world(tools.path());
    let bad = podman_volume(&world, VolumeId::new());
    std::fs::write(project_file(tools.path(), &bad), "x y\n").unwrap();
    hard(tools.path(), &world, "unreadable");
    let said = world.events(Event::Failed);
    assert!(
        said.iter().any(|r| r.message.contains("not looked at")),
        "{said:?}"
    );

    // Directories and links that change places all the time.
    let tools = tempfile::tempdir().unwrap();
    let world = quota_world(tools.path());
    let around = podman_volume(&world, VolumeId::new())
        .parent()
        .unwrap()
        .to_owned();
    let spare = world.data.join("spare");
    std::fs::create_dir(&spare).unwrap();
    let names: Vec<String> = (0..100).map(|_| VolumeId::new().to_string()).collect();
    for name in &names {
        std::fs::create_dir(around.join(name)).unwrap();
        symlink(&world.victim.dir, spare.join(name)).unwrap();
    }
    while_names_swapped(&around, &spare, &names, || {
        hard(tools.path(), &world, "flipping")
    });

    // Very many, and more than there is time for.
    for (scanned, scan, word) in [
        (50, Duration::from_secs(3), "50 names or more"),
        (4096, Duration::ZERO, "took too long"),
    ] {
        let tools = tempfile::tempdir().unwrap();
        let world = quota_world_with(tools.path(), |policy| {
            policy.volume_limits.scanned = scanned;
            policy.volume_limits.scan = scan;
        });
        let first = podman_volume(&world, VolumeId::new());
        for _ in 0..200 {
            std::fs::create_dir(around_of(&first).join(VolumeId::new().to_string())).unwrap();
        }
        hard(tools.path(), &world, word);
        let said = world.events(Event::Failed);
        assert!(said.iter().any(|r| r.message.contains(word)), "{said:?}");
    }
}

/// A file system that does not count the directory of a volume for its
/// project cannot say either who else has one.
#[test]
fn a_file_system_that_counts_no_directory_gets_no_quota() {
    let tools = tempfile::tempdir().unwrap();
    let world = quota_world(tools.path());
    let first = VolumeId::new();
    podman_volume(&world, first);
    world.done(quota_of(first, 1));
    std::fs::write(tools.path().join("uncounted"), b"").unwrap();
    let quota = HelperErrorCode::VolumeQuotaUnavailable;
    let id = VolumeId::new();
    let dir = podman_volume(&world, id);
    let word = "does not count the directory";
    world.refused(quota_of(id, 1), quota, word);
    assert_eq!(project_of(tools.path(), &dir), None);
    assert!(!is_limited(tools.path(), 500_001));
    world.refused(create(VolumeId::new(), true), quota, word);
    // The project of a volume that was found is not even tried.
    let given = std::fs::read_to_string(tools.path().join("limit-500000")).unwrap();
    assert!(given.ends_with(",1024,0\n"), "{given}");
    // While the directory keeps the project its limit stays, whatever the
    // file system counts.
    std::fs::write(tools.path().join("undo-fails"), b"").unwrap();
    world.refused(quota_of(id, 1), quota, word);
    assert_eq!(project_of(tools.path(), &dir).unwrap(), "500001");
    assert!(is_limited(tools.path(), 500_001));
}

/// The programs of a step share a time that leaves some to undo what they
/// did, before systemd ends the unit.
#[test]
fn a_program_that_hangs_leaves_time_to_undo() {
    let tools = tempfile::tempdir().unwrap();
    let world = quota_world(tools.path());
    let id = VolumeId::new();
    let dir = podman_volume(&world, id);
    std::fs::write(tools.path().join("chattr-slow"), b"").unwrap();
    let started = Instant::now();
    let quota = HelperErrorCode::VolumeQuotaUnavailable;
    world.refused(quota_of(id, 1), quota, "did not answer");
    let took = started.elapsed();
    assert!(took < Duration::from_secs(8), "{took:?}");
    assert_eq!(project_of(tools.path(), &dir), None);
    assert!(!is_limited(tools.path(), 500_000));
}

/// A project that something else gets after the step looked, before the
/// volume has it or right after: it keeps the limit it had, and the volume gets the next.
#[test]
fn a_project_taken_at_the_last_moment_keeps_its_limit() {
    // A file system that lets root pass every limit must not matter.
    for (when, lenient) in [
        ("setquota-taken", false),
        ("setquota-taken", true),
        ("chattr-taken", false),
        ("chattr-once", false),
    ] {
        for systemd in [false, true] {
            for had in ["0,0,0,0,0,0,0,0", "0,0,5000,0,0,0,2000,0"] {
                let what = format!("{when} {lenient} {systemd} {had}");
                let tools = tempfile::tempdir().unwrap();
                let world = quota_world(tools.path());
                let limit = tools.path().join("limit-500000");
                std::fs::write(&limit, format!("#500000,ok,ok,{had}\n")).unwrap();
                std::fs::write(tools.path().join(when), b"").unwrap();
                if lenient {
                    std::fs::write(tools.path().join("chattr-lenient"), b"").unwrap();
                }
                if systemd {
                    let made = world.done(create(VolumeId::new(), true));
                    assert!(
                        matches!(
                            made,
                            Reply::Volume {
                                project_id: Some(500_001),
                                ..
                            }
                        ),
                        "{what}: {made:?}"
                    );
                } else {
                    let id = VolumeId::new();
                    let dir = podman_volume(&world, id);
                    assert_eq!(world.done(quota_of(id, 1)), Reply::Done, "{what}");
                    assert_eq!(project_of(tools.path(), &dir).unwrap(), "500001", "{what}");
                }
                let now = std::fs::read_to_string(&limit).unwrap();
                assert_eq!(now, format!("#500000,ok,ok,{had}\n"), "{what}");
            }
        }
    }
}

/// A limit that no step sets is an administrator's, or was lost. The answer
/// says so, and the limit stays as it is.
#[test]
fn a_limit_changed_outside_the_helper_is_told_and_not_changed() {
    let tools = tempfile::tempdir().unwrap();
    let world = quota_world(tools.path());
    let id = VolumeId::new();
    let dir = podman_volume(&world, id);
    world.done(quota_of(id, 1 << 30));
    let limit = tools.path().join("limit-500000");
    for with_files in [true, false] {
        if with_files {
            std::fs::write(dir.join("file"), b"x").unwrap();
            std::fs::write(tools.path().join("extra-500000"), "1").unwrap();
        } else {
            std::fs::remove_file(dir.join("file")).unwrap();
            std::fs::remove_file(tools.path().join("extra-500000")).unwrap();
        }
        for (blocks, inodes) in [(0, 0), (977, 500), (0, 500), (977, 1), (977, 0), (0, 1023)] {
            let line = format!("#500000,ok,ok,0,0,{blocks},0,0,0,{inodes},0\n");
            std::fs::write(&limit, &line).unwrap();
            let Outcome::Error { code, message } = world.call(quota_of(id, 1 << 30)) else {
                panic!("{blocks} {inodes}: the limit was changed");
            };
            assert_eq!(code, HelperErrorCode::VolumeQuotaUnavailable, "{message}");
            for word in ["project 500000", "outside the helper", "setquota"] {
                assert!(message.contains(word), "{blocks} {inodes}: {message}");
            }
            assert_eq!(std::fs::read_to_string(&limit).unwrap(), line);
        }
    }
}

/// The other `podman` entry of [`two_entries`], and its user.
const OTHER: &str = "elsewhere";
const OTHER_RUNTIME: u32 = 60_011;

/// [`quota_world`] with two `podman` entries of different users.
fn two_entries(tools: &Path, change: impl FnOnce(&mut Policy)) -> World {
    quota_world_with(tools, |policy| {
        let mut other = policy.podman_backends[0].clone();
        other.name = OTHER.into();
        other.runtime_user = "openseat-other".into();
        policy.podman_backends.push(other);
        for (file, line) in [
            (
                &policy.passwd,
                format!("openseat-other:x:{OTHER_RUNTIME}:{OTHER_RUNTIME}::/:/bin/sh\n"),
            ),
            (&policy.subgid, "openseat-other:2000000:65536\n".to_owned()),
        ] {
            let text = std::fs::read_to_string(file).unwrap() + &line;
            std::fs::write(file, text).unwrap();
        }
        change(policy);
    })
}

/// Makes the directory of a volume of [`OTHER`].
fn other_volume(world: &World, id: VolumeId) -> PathBuf {
    let around = world.data.join("volumes/podman").join(OTHER);
    let dir = around.join(id.to_string());
    std::fs::create_dir_all(&dir).unwrap();
    chown(
        &around,
        Owner {
            uid: OTHER_RUNTIME,
            gid: OTHER_RUNTIME,
        },
    );
    chmod(&around, 0o700);
    chown(
        &dir,
        Owner {
            uid: OTHER_RUNTIME,
            gid: 2_060_999,
        },
    );
    chmod(&dir, 0o2770);
    dir
}

fn quota_in(backend: &str, volume_id: VolumeId, quota_bytes: u64) -> Operation {
    Operation::VolumeQuota {
        backend: backend.into(),
        volume_id,
        quota_bytes,
    }
}

/// Names of volumes, more than the helper looks at in [`two_entries`]' tests.
fn crowd(around: &Path) {
    crowd_by(around, 80);
}

fn crowd_by(around: &Path, count: usize) {
    for _ in 0..count {
        std::fs::create_dir(around.join(VolumeId::new().to_string())).unwrap();
    }
}

/// The user of one entry cannot have the limit of another entry's volume
/// changed: with a borrowed project, and more names than are looked at.
/// Each entry in turn, for the order in which they are read is any.
#[test]
fn a_crowded_entry_hides_no_volume_of_another() {
    for (own, other) in [("containers", OTHER), (OTHER, "containers")] {
        let tools = tempfile::tempdir().unwrap();
        let world = two_entries(tools.path(), |policy| policy.volume_limits.scanned = 50);
        let (id, victim) = (VolumeId::new(), VolumeId::new());
        let (dir, _) = match own {
            OTHER => (other_volume(&world, id), podman_volume(&world, victim)),
            _ => (podman_volume(&world, id), other_volume(&world, victim)),
        };
        world.done(quota_in(other, victim, 1 << 30));
        world.done(quota_in(own, id, 1));
        crowd(around_of(&dir));
        // Each other entry may have as many names as are looked at.
        crowd_by(&world.data.join("volumes/podman").join(other), 30);
        let third = world.data.join("volumes/podman/third");
        std::fs::create_dir(&third).unwrap();
        crowd_by(&third, 30);
        // Its own project: what is in its own directory stops nothing.
        assert_eq!(world.done(quota_in(own, id, 1 << 20)), Reply::Done);
        let before = limits_of(tools.path());
        std::fs::write(project_file(tools.path(), &dir), "500000\n").unwrap();
        world.refused(
            quota_in(own, id, 1 << 40),
            HelperErrorCode::Refused,
            "not its own",
        );
        assert_eq!(limits_of(tools.path()), before);
    }
}

/// The volumes as the maintenance container of an entry makes them, by its
/// own code: beside one that waits for its quota lies a file that says so.
/// Neither that file nor one left without its volume is taken for a volume,
/// and an entry with them is read whole.
#[test]
fn the_files_that_maintenance_makes_are_no_volumes() {
    use openseat_shim::volume::{self, Found};
    use std::ffi::OsStr;
    use std::os::fd::AsFd;
    let tools = tempfile::tempdir().unwrap();
    let world = two_entries(tools.path(), |_| {});
    // The entries' directories, as the set-up makes them.
    for made in [
        podman_volume(&world, VolumeId::new()),
        other_volume(&world, VolumeId::new()),
    ] {
        std::fs::remove_dir(made).unwrap();
    }
    let entries = [
        ("containers", PODMAN_GROUP.uid, PODMAN_GROUP.gid),
        (OTHER, OTHER_RUNTIME, 2_060_999),
    ];
    let mut volumes = Vec::new();
    for (entry, uid, gid) in entries {
        let around = world.data.join("volumes/podman").join(entry);
        let dir = std::fs::File::open(&around).unwrap();
        let id = VolumeId::new();
        let name = id.to_string();
        assert!(volume::make(dir.as_fd(), OsStr::new(&name), uid, gid, true).unwrap());
        std::fs::write(
            around.join(format!("{}{}", VolumeId::new(), volume::UNCONFIRMED)),
            "",
        )
        .unwrap();
        volumes.push((entry, uid, gid, id, name, dir));
    }
    for (entry, uid, gid, id, name, dir) in &volumes {
        let look = || volume::look(dir.as_fd(), OsStr::new(name), *uid, *gid).unwrap();
        // The first quota, and before it is confirmed another.
        for bytes in [1, 1 << 30] {
            assert_eq!(world.done(quota_in(entry, *id, bytes)), Reply::Done);
            assert_eq!(look(), Found::Unconfirmed, "{entry}");
        }
        volume::confirm(dir.as_fd(), OsStr::new(name)).unwrap();
        assert_eq!(look(), Found::Volume, "{entry}");
        assert_eq!(world.done(quota_in(entry, *id, 1 << 31)), Reply::Done);
    }
    assert_eq!(world.events(Event::Failed), []);
}

/// What could not all be read may have the project: no quota is changed
/// then. A new one is given all the same.
#[test]
fn no_quota_is_changed_when_another_entry_cannot_be_read() {
    for what in ["names", "entries", "time", "project", "link"] {
        let tools = tempfile::tempdir().unwrap();
        let world = two_entries(tools.path(), |policy| match what {
            "names" | "entries" => policy.volume_limits.scanned = 50,
            "time" => policy.volume_limits.scan = Duration::ZERO,
            _ => {}
        });
        let id = VolumeId::new();
        podman_volume(&world, id);
        let bad = other_volume(&world, VolumeId::new());
        let word = match what {
            "names" => {
                crowd(around_of(&bad));
                "50 names or more"
            }
            "entries" => {
                crowd(around_of(around_of(&bad)));
                "50 names or more"
            }
            "time" => "took too long",
            "link" => {
                symlink(&bad, around_of(&bad).join(VolumeId::new().to_string())).unwrap();
                "is a link"
            }
            _ => {
                std::fs::write(project_file(tools.path(), &bad), "x y\n").unwrap();
                "does not tell the project id"
            }
        };
        assert_eq!(world.done(quota_of(id, 1)), Reply::Done, "{what}");
        let before = limits_of(tools.path());
        world.refused(
            quota_of(id, 1 << 30),
            HelperErrorCode::VolumeQuotaUnavailable,
            "another `podman` backend could not all be read",
        );
        assert_eq!(limits_of(tools.path()), before, "{what}");
        let said = world.events(Event::Failed);
        assert!(
            said.iter()
                .any(|r| r.message.contains(word)
                    && (what == "entries" || r.message.contains(OTHER))),
            "{what}: {said:?}"
        );
    }
}

/// Runs the test `name` again in a process of its own, with `wrapper` before
/// it, and lets it do what the test does with [`AGAIN`] set.
fn run_again(name: &str, wrapper: &[&str]) {
    let own = std::env::current_exe().unwrap();
    let mut words: Vec<&std::ffi::OsStr> = wrapper.iter().map(std::ffi::OsStr::new).collect();
    words.push(own.as_os_str());
    let output = std::process::Command::new(words[0])
        .args(&words[1..])
        .args(["--exact", name, "--nocapture"])
        .env(AGAIN, "1")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && text.contains("1 passed"),
        "{text}{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

const AGAIN: &str = "OPENSEAT_TEST_AGAIN";

/// The helper's unit has `RestrictSUIDSGID=yes`, with which systemd answers
/// `openat2` with ENOSYS. The quotas of both kinds work all the same.
#[test]
fn quotas_need_no_openat2() {
    if std::env::var_os(AGAIN).is_none() {
        return run_again("quotas_need_no_openat2", &[]);
    }
    let arch = std::env::consts::ARCH.try_into().unwrap();
    let filter = seccompiler::SeccompFilter::new(
        // `openat2`, the same number everywhere.
        [(437, Vec::new())].into_iter().collect(),
        seccompiler::SeccompAction::Allow,
        seccompiler::SeccompAction::Errno(38),
        arch,
    )
    .unwrap();
    let program: seccompiler::BpfProgram = filter.try_into().unwrap();
    seccompiler::apply_filter(&program).unwrap();
    assert_eq!(
        rustix::fs::openat2(
            rustix::fs::CWD,
            "/",
            rustix::fs::OFlags::PATH,
            rustix::fs::Mode::empty(),
            rustix::fs::ResolveFlags::empty(),
        )
        .unwrap_err(),
        rustix::io::Errno::NOSYS
    );
    let tools = tempfile::tempdir().unwrap();
    let world = two_entries(tools.path(), |_| {});
    let id = VolumeId::new();
    let dir = podman_volume(&world, id);
    std::fs::write(
        project_file(tools.path(), &other_volume(&world, VolumeId::new())),
        "500000\n",
    )
    .unwrap();
    assert_eq!(world.done(quota_of(id, 1)), Reply::Done);
    assert_eq!(project_of(tools.path(), &dir).unwrap(), "500001");
    assert_eq!(world.done(quota_of(id, 1 << 30)), Reply::Done);
    assert!(matches!(
        world.done(create(VolumeId::new(), true)),
        Reply::Volume {
            project_id: Some(500_002),
            ..
        }
    ));
    assert_eq!(world.events(Event::Failed), []);
}

/// Only `storage.volumes_dir` itself may be a mount. The answer names one
/// beneath it; a mount in the place of a volume is no volume. One of
/// another entry stops nothing.
#[test]
fn a_mount_beneath_the_directory_of_volumes_is_named() {
    if std::env::var_os(AGAIN).is_none() {
        // In a mount namespace of its own, so that the machine's stay.
        let wrapper = ["/usr/bin/unshare", "--mount", "--propagation", "private"];
        let status = std::process::Command::new(wrapper[0])
            .args(&wrapper[1..])
            .arg("/bin/true")
            .status();
        if !status.is_ok_and(|status| status.success()) {
            eprintln!("SKIPPED: this host gives the test no mount namespace of its own");
            return;
        }
        return run_again(
            "a_mount_beneath_the_directory_of_volumes_is_named",
            &wrapper,
        );
    }
    let run = |program: &str, args: &[&std::ffi::OsStr]| {
        let status = std::process::Command::new(program).args(args).status();
        assert!(status.unwrap().success(), "{program} {args:?}");
    };
    let tools = tempfile::tempdir().unwrap();
    let world = two_entries(tools.path(), |_| {});
    let id = VolumeId::new();
    let dir = podman_volume(&world, id);
    let other = other_volume(&world, VolumeId::new());
    world.done(quota_of(id, 1));
    let podman = world.data.join("volumes/podman");
    // The same directory on itself: the same file system, another mount.
    for (place, name) in [
        (podman.clone(), Some("podman")),
        (podman.join("containers"), Some("podman/containers")),
        (dir.clone(), None),
    ] {
        run(
            "mount",
            &["--bind".as_ref(), place.as_ref(), place.as_ref()],
        );
        let before = limits_of(tools.path());
        match (world.call(quota_of(id, 1 << 30)), name) {
            (Outcome::Error { code, message }, Some(name)) => {
                assert_eq!(code, HelperErrorCode::VolumeQuotaUnavailable, "{message}");
                assert!(message.contains(&format!("`{name}`")), "{message}");
                assert!(message.contains("mount"), "{message}");
            }
            (Outcome::Error { code, message }, None) => {
                assert_eq!(code, HelperErrorCode::VolumeUnknown, "{message}");
            }
            other => panic!("{name:?}: {other:?}"),
        }
        assert_eq!(limits_of(tools.path()), before);
        assert!(matches!(
            world.call(create(VolumeId::new(), false)),
            Outcome::Ok { .. }
        ));
        run("umount", &[place.as_ref()]);
    }
    // One that comes and goes while the directory is opened.
    let (around, name) = (around_of(&dir), dir.file_name().unwrap());
    let device = std::fs::metadata(&dir).unwrap().dev();
    let mut child = std::process::Command::new("/bin/sh")
        .args([
            "-c",
            "for n in $(seq 100); do mount -t tmpfs none \"$0\" && umount -l \"$0\"; done",
        ])
        .arg(&dir)
        .spawn()
        .unwrap();
    let parent = openseat_helper::files::open_root(around).unwrap();
    let (mut opened, mut mounts) = (0, 0);
    while child.try_wait().unwrap().is_none() {
        for _ in 0..200 {
            match openseat_helper::files::open_dir_here(&parent, name).unwrap() {
                Some(dir) => {
                    opened += 1;
                    let stat = openseat_helper::files::stat_fd(&dir).unwrap();
                    assert_eq!(stat.st_dev, device);
                }
                None => mounts += 1,
            }
        }
    }
    assert!(opened > 0 && mounts > 0, "{opened} {mounts}");
    // Others' mounts: of the whole entry, and of one volume.
    for place in [around_of(&other), &other] {
        run(
            "mount",
            &["-t", "tmpfs", "none"]
                .map(AsRef::as_ref)
                .into_iter()
                .chain([place.as_ref()])
                .collect::<Vec<_>>(),
        );
        assert_eq!(world.done(quota_of(id, 1 << 30)), Reply::Done);
        run("umount", &[place.as_ref()]);
    }
}

/// A file system of the runtime user that answers nothing: whoever looks
/// at it waits in the kernel, and cannot be killed there. The helper does
/// not look at it, neither among the others nor as the volume asked for.
#[test]
fn a_file_system_that_never_answers_holds_nothing_up() {
    let tools = tempfile::tempdir().unwrap();
    let world = quota_world(tools.path());
    let mute = VolumeId::new();
    let dir = podman_volume(&world, mute);
    std::fs::write(tools.path().join("mounted"), mute.to_string()).unwrap();
    // It ends with this child, and then lets go who waits.
    let mut child = std::process::Command::new("/bin/bash")
        .args([
            "-c",
            "exec 3<>/dev/fuse && mount -i -t fuse \
             -o fd=3,rootmode=40000,user_id=0,group_id=0 none \"$0\" && exec sleep 15",
        ])
        .arg(&dir)
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mounted = || {
        std::fs::read_to_string("/proc/self/mountinfo")
            .unwrap()
            .contains(&mute.to_string())
    };
    while !mounted() {
        if child.try_wait().unwrap().is_some() {
            eprintln!("SKIPPED: this host does not let the test mount a FUSE file system");
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let started = Instant::now();
    let made = world.call(create(VolumeId::new(), true));
    let unknown = world.call(quota_of(mute, 1));
    let id = VolumeId::new();
    let beside = around_of(&dir).join(id.to_string());
    std::fs::create_dir(&beside).unwrap();
    chown(&beside, PODMAN_GROUP);
    chmod(&beside, 0o2770);
    let given = world.call(quota_of(id, 1));
    let took = started.elapsed();
    child.kill().unwrap();
    child.wait().unwrap();
    std::process::Command::new("/usr/bin/umount")
        .arg("-l")
        .arg(&dir)
        .status()
        .unwrap();
    assert!(took < Duration::from_secs(10), "{took:?}");
    assert!(matches!(made, Outcome::Ok { .. }), "{made:?}");
    assert!(
        matches!(
            unknown,
            Outcome::Error {
                code: HelperErrorCode::VolumeUnknown,
                ..
            }
        ),
        "{unknown:?}"
    );
    assert!(matches!(given, Outcome::Ok { .. }), "{given:?}");
}

fn around_of(dir: &Path) -> &Path {
    dir.parent().unwrap()
}

/// Whether the limit of `project` is still there.
fn is_limited(tools: &Path, project: u32) -> bool {
    let line = std::fs::read_to_string(tools.join(format!("limit-{project}"))).unwrap();
    line != format!("#{project},ok,ok,0,0,0,0,0,0,0,0\n")
}

/// The limit of a project goes only when nothing has the project any more.
#[test]
fn a_limit_is_lifted_only_from_a_project_without_files() {
    let tools = tempfile::tempdir().unwrap();
    let world = quota_world(tools.path());
    let id = VolumeId::new();
    let dir = podman_volume(&world, id);
    let switch = |name: &str| std::fs::write(tools.path().join(name), b"").unwrap();
    let clear = |name: &str| std::fs::remove_file(tools.path().join(name)).unwrap();
    // The directory keeps the project: its limit stays.
    switch("chattr-late");
    switch("undo-fails");
    world.refused(quota_of(id, 1), HelperErrorCode::Refused, "holds files");
    assert_eq!(project_of(tools.path(), &dir).unwrap(), "500000");
    assert!(is_limited(tools.path(), 500_000));
    clear("undo-fails");
    // A file that was made in between keeps it.
    std::fs::remove_file(project_file(tools.path(), &dir)).unwrap();
    std::fs::remove_file(dir.join("late")).unwrap();
    switch("chattr-shares");
    world.refused(
        quota_of(id, 1),
        HelperErrorCode::VolumeQuotaUnavailable,
        "at the same moment",
    );
    assert_eq!(project_of(tools.path(), &dir), None);
    assert!(is_limited(tools.path(), 500_000));

    // The volume was not empty: another's limit is not looked for then, and
    // the one that is there stays with what is still counted.
    let tools = tempfile::tempdir().unwrap();
    let world = quota_world(tools.path());
    let id = VolumeId::new();
    let dir = podman_volume(&world, id);
    let write = |name: &str, text: &str| std::fs::write(tools.path().join(name), text).unwrap();
    let limit = || std::fs::read_to_string(tools.path().join("limit-500000")).unwrap();
    write("chattr-late", "");
    write("chattr-lenient", "");
    // Its report, the limit it reads back, and whether it is alone.
    write("repquota-taken", "3 500000\n");
    world.refused(quota_of(id, 1), HelperErrorCode::Refused, "holds files");
    assert!(!tools.path().join("repquota-taken").exists());
    assert_eq!(project_of(tools.path(), &dir), None);
    assert_eq!(limit(), "#500000,ok,ok,0,0,0,0,0,0,1,0\n");

    // The project is another's too, and the directory keeps it: the limit it
    // had does not come back.
    let tools = tempfile::tempdir().unwrap();
    let world = quota_world(tools.path());
    let id = VolumeId::new();
    let dir = podman_volume(&world, id);
    for name in ["chattr-once", "undo-fails"] {
        std::fs::write(tools.path().join(name), b"").unwrap();
    }
    let quota = HelperErrorCode::VolumeQuotaUnavailable;
    world.refused(quota_of(id, 1), quota, "stays");
    assert_eq!(project_of(tools.path(), &dir).unwrap(), "500000");
    let limit = std::fs::read_to_string(tools.path().join("limit-500000")).unwrap();
    assert_eq!(limit, "#500000,ok,ok,0,0,0,0,0,0,1,0\n");

    // Of a removed volume a file is still open, or was moved elsewhere.
    let tools = tempfile::tempdir().unwrap();
    let world = quota_world(tools.path());
    for left in [true, false] {
        let id = VolumeId::new();
        world.done(create(id, true));
        assert!(is_limited(tools.path(), 500_000));
        let extra = tools.path().join("extra-500000");
        if left {
            std::fs::write(&extra, "1").unwrap();
        }
        world.done(Operation::VolumeRemove { volume_id: id });
        assert_eq!(is_limited(tools.path(), 500_000), left);
        let _ = std::fs::remove_file(extra);
    }
}

/// A project that something else is counted for once it is given is not
/// this volume's: it gets another one. That ends after a few.
#[test]
fn a_project_that_turns_out_to_be_shared_is_not_kept() {
    for podman in [true, false] {
        let tools = tempfile::tempdir().unwrap();
        let world = quota_world_with(tools.path(), |policy| {
            policy.project_ids = Some((500_000, 500_099));
        });
        let give = |id: VolumeId| match podman {
            true => {
                let dir = podman_volume(&world, id);
                (world.call(quota_of(id, 1 << 30)), dir)
            }
            false => (world.call(create(id, true)), volume_dir(&world, id)),
        };
        std::fs::write(tools.path().join("chattr-once"), b"").unwrap();
        let (outcome, dir) = give(VolumeId::new());
        assert!(matches!(outcome, Outcome::Ok { .. }), "{outcome:?}");
        assert_eq!(project_of(tools.path(), &dir).unwrap(), "500001");

        std::fs::write(tools.path().join("chattr-shares"), b"").unwrap();
        let (outcome, dir) = give(VolumeId::new());
        let Outcome::Error { code, .. } = outcome else {
            panic!("{outcome:?}")
        };
        assert_eq!(code, HelperErrorCode::VolumeQuotaUnavailable);
        assert!(!dir.exists() || project_of(tools.path(), &dir).is_none());
        let tried = std::fs::read_dir(tools.path())
            .unwrap()
            .filter(|e| {
                let name = e.as_ref().unwrap().file_name();
                name.to_str().unwrap().starts_with("extra-")
            })
            .count();
        assert_eq!(tried, 1 + 3, "podman: {podman}");
    }
}

/// Files that no volume has can be counted for many projects, as whoever
/// owns them likes: each is passed over, and the log says how many.
#[test]
fn projects_in_use_without_a_volume_are_passed_over() {
    let tools = tempfile::tempdir().unwrap();
    let world = quota_world_with(tools.path(), |policy| {
        policy.project_ids = Some((500_000, 500_019));
    });
    let tag = |project: u32| {
        std::fs::write(tools.path().join(format!("extra-{project}")), "1").unwrap();
    };
    (500_000..500_012).for_each(tag);
    let id = VolumeId::new();
    let dir = podman_volume(&world, id);
    assert_eq!(world.done(quota_of(id, 1)), Reply::Done);
    assert_eq!(project_of(tools.path(), &dir).unwrap(), "500012");
    assert!(matches!(
        world.done(create(VolumeId::new(), true)),
        Reply::Volume {
            project_id: Some(500_013),
            ..
        }
    ));
    (500_014..500_020).for_each(tag);
    let quota = HelperErrorCode::VolumeQuotaUnavailable;
    world.refused(create(VolumeId::new(), true), quota, "in use");
    let said = world.events(Event::Failed);
    assert!(
        said.iter()
            .any(|r| r.message.contains("18 of them without a volume")),
        "{said:?}"
    );
}

/// The step takes away only what it gave, and puts back what was there.
#[test]
fn a_project_from_before_is_put_back() {
    let tools = tempfile::tempdir().unwrap();
    let world = quota_world(tools.path());
    let id = VolumeId::new();
    let dir = podman_volume(&world, id);
    let file = project_file(tools.path(), &dir);
    let switch = |name: &str| std::fs::write(tools.path().join(name), b"").unwrap();
    let clear = |name: &str| std::fs::remove_file(tools.path().join(name)).unwrap();
    for before in ["7", "7 -", "500001 -"] {
        std::fs::write(&file, format!("{before}\n")).unwrap();
        let now = || {
            let text = std::fs::read_to_string(&file).unwrap();
            assert_eq!(text.trim(), before);
        };
        // No project was given yet.
        switch("setquota-fails");
        let quota = HelperErrorCode::VolumeQuotaUnavailable;
        world.refused(quota_of(id, 1), quota, "setquota");
        clear("setquota-fails");
        now();
        switch("chattr-late");
        world.refused(quota_of(id, 1), HelperErrorCode::Refused, "holds files");
        clear("chattr-late");
        std::fs::remove_file(dir.join("late")).unwrap();
        now();
        // The step is ended after it gave one.
        switch("chattr-dies");
        assert!(matches!(world.call(quota_of(id, 1)), Outcome::Error { .. }));
        now();
    }
    assert_eq!(world.done(quota_of(id, 1)), Reply::Done);
}

/// A step that is ended right after it gave the project has not looked
/// again whether the volume is empty: nobody takes that for done.
#[test]
fn a_step_ended_in_the_middle_is_not_taken_for_done() {
    for undo_works in [true, false] {
        let tools = tempfile::tempdir().unwrap();
        let world = quota_world(tools.path());
        let id = VolumeId::new();
        let dir = podman_volume(&world, id);
        let switch = |name: &str| std::fs::write(tools.path().join(name), b"").unwrap();
        switch("chattr-dies");
        switch("chattr-late");
        if !undo_works {
            switch("undo-fails");
        }
        assert!(matches!(world.call(quota_of(id, 1)), Outcome::Error { .. }));
        assert_eq!(world.systemd.units(), Vec::<String>::new());
        assert_eq!(project_of(tools.path(), &dir).is_none(), undo_works);
        std::fs::remove_file(tools.path().join("chattr-late")).unwrap();
        for _ in 0..2 {
            world.refused(quota_of(id, 1), HelperErrorCode::Refused, "holds files");
        }
        // Empty, it can have what it asks for.
        std::fs::remove_file(dir.join("late")).unwrap();
        if !undo_works {
            let extra = tools.path().join("extra-500000");
            std::fs::write(&extra, "1").unwrap();
            let quota = HelperErrorCode::VolumeQuotaUnavailable;
            world.refused(quota_of(id, 1), quota, "another's too");
            std::fs::remove_file(extra).unwrap();
        }
        assert_eq!(world.done(quota_of(id, 1 << 30)), Reply::Done);
        assert!(limits_of(tools.path()).ends_with("-P 500000 0 1048576 0 65536 /dev/vda\n"));
    }
}

/// While a volume gets a project no other one does, of either kind.
#[test]
fn two_volumes_do_not_get_projects_at_once() {
    let tools = tempfile::tempdir().unwrap();
    let world = quota_world(tools.path());
    let id = VolumeId::new();
    let dir = podman_volume(&world, id);
    let (reached, at_step) = std::sync::mpsc::channel();
    let (go_on, wait) = std::sync::mpsc::channel::<()>();
    *world.steps.before.lock().unwrap() = Some(Box::new(move |_| {
        reached.send(()).unwrap();
        let _ = wait.recv_timeout(Duration::from_secs(20));
        Ok(())
    }));
    let helper = &world.helper;
    std::thread::scope(|scope| {
        let first = scope.spawn(move || {
            let volumes = helper.volumes().unwrap();
            volumes.quota_of("containers", id, 1)
        });
        at_step.recv_timeout(Duration::from_secs(20)).unwrap();
        let second =
            scope.spawn(move || helper.volumes().unwrap().create(VolumeId::new(), 1, true));
        std::thread::sleep(Duration::from_millis(300));
        assert!(!second.is_finished());
        go_on.send(()).unwrap();
        first.join().unwrap().unwrap();
        let made = second.join().unwrap().unwrap();
        assert_eq!(made.project_id, Some(500_001));
    });
    assert_eq!(project_of(tools.path(), &dir).unwrap(), "500000");
}

/// The runtime user puts something else in the place of the volume after
/// the helper opened it: the step does nothing to that.
#[test]
fn a_podman_volume_swapped_before_the_step_is_not_touched() {
    let tools = tempfile::tempdir().unwrap();
    let world = quota_world(tools.path());
    let id = VolumeId::new();
    let dir = podman_volume(&world, id);
    let away = dir.with_file_name("away");
    let other = podman_volume(&world, VolumeId::new());
    let (moved, group) = (away.clone(), PODMAN_GROUP.gid);
    type Swap = Box<dyn Fn(&Path) + Send>;
    let swaps: Vec<(&str, Swap)> = vec![
        ("another volume", {
            let other = other.clone();
            Box::new(move |dir| {
                std::fs::rename(dir, &moved).unwrap();
                std::fs::rename(&other, dir).unwrap();
            })
        }),
        ("a link", {
            let away = away.clone();
            Box::new(move |dir| {
                std::fs::rename(dir, dir.with_file_name("other")).unwrap();
                symlink(&away, dir).unwrap();
            })
        }),
        ("the group", {
            Box::new(move |dir| {
                chown(
                    dir,
                    Owner {
                        uid: RUNTIME,
                        gid: group + 1,
                    },
                )
            })
        }),
        ("the owner", {
            Box::new(move |dir| chown(dir, Owner { uid: 0, gid: group }))
        }),
        ("the mode", Box::new(|dir| chmod(dir, 0o770))),
    ];
    for (n, (what, swap)) in swaps.into_iter().enumerate() {
        if n == 2 {
            std::fs::remove_file(&dir).unwrap();
            std::fs::rename(&away, &dir).unwrap();
        }
        if n > 2 {
            chown(&dir, PODMAN_GROUP);
            chmod(&dir, 0o2770);
        }
        let place = dir.clone();
        *world.steps.before.lock().unwrap() = Some(Box::new(move |_| {
            swap(&place);
            Ok(())
        }));
        match world.call(quota_of(id, 1)) {
            Outcome::Error {
                code: HelperErrorCode::Failed,
                message,
            } => assert!(message.contains("the step of volume"), "{what}: {message}"),
            other => panic!("{what}: {other:?}"),
        }
        assert_eq!(limits_of(tools.path()), "", "{what}");
        let given = std::fs::read_dir(tools.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .any(|name| name.to_str().unwrap().starts_with("project-"));
        assert!(!given, "{what}");
    }
}

/// Stand-ins for the host's quota programs: this shows what they are asked
/// and never that a file system enforces it.
#[test]
fn a_hard_quota_is_a_project_of_its_own_with_a_limit() {
    let tools = tempfile::tempdir().unwrap();
    let world = quota_world(tools.path());
    let limits = || std::fs::read_to_string(tools.path().join("limits")).unwrap_or_default();
    // A project of a volume of another kind is not taken.
    let podman = world
        .data
        .join("volumes/podman/containers")
        .join(VolumeId::new().to_string());
    std::fs::create_dir_all(&podman).unwrap();
    for dir in ["volumes", "volumes/podman", "volumes/podman/containers"] {
        chown(&world.data.join(dir), HUB);
    }
    std::fs::write(project_file(tools.path(), &podman), "500000\n").unwrap();

    let id = VolumeId::new();
    let resize = |id, quota_bytes| Operation::VolumeResize {
        volume_id: id,
        quota_bytes,
    };
    assert_eq!(
        world.done(create(id, true)),
        Reply::Volume {
            gid: FIRST_GID,
            project_id: Some(500_001)
        }
    );
    // Rounded up to a KiB, with a limit of files; before that, nothing could
    // be made.
    assert_eq!(
        limits(),
        "-P 500001 0 0 0 1 /dev/vda\n-P 500001 0 977 0 1024 /dev/vda\n"
    );
    let project = project_file(tools.path(), &volume_dir(&world, id));
    assert_eq!(std::fs::read_to_string(&project).unwrap(), "500001\n");
    assert_eq!(world.done(resize(id, 1 << 30)), Reply::Done);
    assert!(limits().ends_with("-P 500001 0 1048576 0 65536 /dev/vda\n"));

    // A quota that cannot be set makes no volume.
    let quota = HelperErrorCode::VolumeQuotaUnavailable;
    std::fs::write(tools.path().join("setquota-fails"), b"").unwrap();
    let second = VolumeId::new();
    world.refused(create(second, true), quota, "setquota");
    assert!(!volume_dir(&world, second).exists());
    assert_eq!(records_of(&world).len(), 2, "the first volume's only");
    std::fs::remove_file(tools.path().join("setquota-fails")).unwrap();

    // A volume without a project has no limit to change, nor has one whose
    // project is not of the range: nobody else's limit is changed.
    let (_, gid) = made(&world, second);
    assert_ne!(gid, FIRST_GID);
    world.refused(resize(second, 1), quota, "only measured");
    std::fs::write(&project, "499999\n").unwrap();
    world.refused(resize(id, 1), quota, "only measured");
    std::fs::write(&project, "500001\n").unwrap();

    // The range runs out.
    assert!(matches!(
        world.done(create(VolumeId::new(), true)),
        Reply::Volume {
            project_id: Some(500_002),
            ..
        }
    ));
    world.refused(create(VolumeId::new(), true), quota, "in use");

    // Every host without project quotas says what is missing.
    let mounts = std::fs::read_to_string(tools.path().join("mountinfo")).unwrap();
    for (text, word) in [
        (mounts.replace(",prjquota", ""), "mount it with `prjquota`"),
        (mounts.replace("ext4", "btrfs"), "XFS or ext4"),
        (String::new(), "not among the mounts"),
    ] {
        std::fs::write(tools.path().join("mountinfo"), text).unwrap();
        world.refused(create(VolumeId::new(), true), quota, word);
    }
    std::fs::write(tools.path().join("mountinfo"), mounts).unwrap();
    std::fs::remove_file(tools.path().join("setquota")).unwrap();
    world.refused(create(VolumeId::new(), true), quota, "package `quota`");
    let world = volume_world();
    world.refused(create(id, true), quota, "storage.project_ids");
}

/// What makes a directory a volume, its owner and mode, comes last: a step
/// that dies after any other part leaves nothing `open` accepts.
#[test]
fn a_step_that_ends_early_leaves_no_volume() {
    let tools = tempfile::tempdir().unwrap();
    let world = quota_world(tools.path());
    made(&world, VolumeId::new());
    let id = VolumeId::new();
    let dir = volume_dir(&world, id);
    std::fs::create_dir(&dir).unwrap();
    chmod(&dir, 0o700);
    let meta = std::fs::metadata(&dir).unwrap();
    let step = Step::Volume(StepVolume {
        root: dir.parent().unwrap().to_path_buf(),
        volume_id: id,
        device: meta.dev(),
        inode: meta.ino(),
        gid: Some(LAST_GID),
        quota: Some(StepQuota::New(NewProject {
            first: 500_000,
            last: 500_002,
            taken: Vec::new(),
            bytes: 1,
        })),
    });
    let run = || {
        run_step(
            &serde_json::to_string(&step).unwrap(),
            &world.helper.policy().quota_tools,
        )
    };
    let open = || {
        world
            .helper
            .volumes()
            .unwrap()
            .open(id)
            .map_err(|refusal| refusal.code)
    };
    // The step itself puts back the project the directory had.
    let project = project_file(tools.path(), &dir);
    std::fs::write(&project, "7\n").unwrap();
    for (part, status) in [
        ("setquota-fails", 3),
        ("setquota-idle", 3),
        ("chattr-fails", 3),
        ("chattr-idle", 3),
        ("chattr-late", 5),
        ("no-flag", 3),
    ] {
        std::fs::write(tools.path().join(part), b"").unwrap();
        assert_eq!(run().unwrap_err().0, status, "{part}");
        assert_eq!(project_of(tools.path(), &dir).unwrap(), "7", "{part}");
        let _ = std::fs::remove_file(dir.join("late"));
        assert_eq!(owner_group_mode(&dir), (0, 0, 0o700), "{part}");
        assert_eq!(open().unwrap_err(), HelperErrorCode::VolumeUnknown);
        std::fs::remove_file(tools.path().join(part)).unwrap();
    }
    run().unwrap();
    assert_eq!(open().unwrap().1, LAST_GID);
}

/// A program that ends well and does nothing makes no hard quota, and what
/// was set before a later part failed is taken back.
#[test]
fn a_quota_is_read_back_and_taken_back() {
    let tools = tempfile::tempdir().unwrap();
    let world = quota_world(tools.path());
    let quota = HelperErrorCode::VolumeQuotaUnavailable;
    let limit = || std::fs::read_to_string(tools.path().join("limit-500000")).unwrap_or_default();
    let none = "#500000,ok,ok,0,0,0,0,0,0,0,0\n";
    let with = |name: &str, word: &str| {
        std::fs::write(tools.path().join(name), b"").unwrap();
        let id = VolumeId::new();
        world.refused(create(id, true), quota, word);
        assert!(!volume_dir(&world, id).exists(), "{name}");
        assert_eq!(records_of(&world), Vec::<String>::new(), "{name}");
        assert_eq!(world.systemd.units(), Vec::<String>::new(), "{name}");
        std::fs::remove_file(tools.path().join(name)).unwrap();
    };
    with("setquota-idle", "ended well and the limits");
    with("chattr-idle", "ended well and the directory");
    assert_eq!(limit(), none);
    with("no-flag", "ended well and the directory");
    with("lsattr-fails", "does not tell the project id");
    with("twice", "does not tell the project id");
    // `chattr` fails after `setquota` worked.
    std::fs::remove_file(tools.path().join("limit-500000")).unwrap();
    with("chattr-fails", "chattr");
    assert_eq!(limit(), none);

    // The helper reads the project itself, whatever the step said.
    let taken = tools.path().to_path_buf();
    *world.steps.after.lock().unwrap() = Some(Box::new(move || {
        for entry in std::fs::read_dir(taken).unwrap() {
            let path = entry.unwrap().path();
            if path.to_str().unwrap().contains("/project-") {
                std::fs::write(path, "7\n").unwrap();
            }
        }
    }));
    let id = VolumeId::new();
    world.refused(create(id, true), quota, "ended and its directory");
    assert!(!volume_dir(&world, id).exists());

    // A removal takes the limit away, unless another volume has the
    // project.
    let (first, second) = (VolumeId::new(), VolumeId::new());
    world.done(create(first, true));
    assert_eq!(limit(), "#500000,ok,ok,0,0,977,0,0,0,1024,0\n");
    let (other, _) = made(&world, second);
    let project = project_file(tools.path(), &other);
    std::fs::write(&project, "500000\n").unwrap();
    world.done(Operation::VolumeRemove { volume_id: first });
    assert_eq!(limit(), "#500000,ok,ok,0,0,977,0,0,0,1024,0\n");
    world.done(Operation::VolumeRemove { volume_id: second });
    assert_eq!(limit(), none);
}

/// Names in the directory of a `podman` backend are chosen by others: none
/// but a volume's id reaches a program, as an option or as a line of its
/// answer.
#[test]
fn a_name_that_is_no_volume_is_not_given_to_a_program() {
    let tools = tempfile::tempdir().unwrap();
    let world = quota_world(tools.path());
    let backend = world.data.join("volumes/podman/containers");
    let theirs = VolumeId::new();
    for name in [
        "-R".to_owned(),
        "a b".to_owned(),
        format!("x\n 0 ---P---- {theirs}"),
        theirs.to_string().to_uppercase(),
        theirs.to_string(),
    ] {
        std::fs::create_dir_all(backend.join(name)).unwrap();
    }
    for dir in ["volumes", "volumes/podman", "volumes/podman/containers"] {
        chown(&world.data.join(dir), HUB);
    }
    let project = project_file(tools.path(), &backend.join(theirs.to_string()));
    std::fs::write(project, "500000\n").unwrap();
    let id = VolumeId::new();
    assert_eq!(
        world.done(create(id, true)),
        Reply::Volume {
            gid: FIRST_GID,
            project_id: Some(500_001)
        }
    );
    let asked = std::fs::read_to_string(tools.path().join("asked")).unwrap();
    for name in asked.lines() {
        assert!(
            [".", &theirs.to_string(), &id.to_string()].contains(&name),
            "{name}"
        );
    }
}

/// While a process holds the volume's group, as its own or as another one,
/// the volume is in use; a removal ends in time whatever its content does.
#[test]
fn a_removal_waits_for_no_app() {
    let world = World::with(|policy| {
        policy.volume_gids = Some((FIRST_GID, LAST_GID));
        policy.volume_limits.walk = Duration::from_millis(300);
    });
    let id = VolumeId::new();
    let (dir, gid) = made(&world, id);
    std::fs::write(dir.join("file"), b"x").unwrap();
    let remove = Operation::VolumeRemove { volume_id: id };
    let process = plant_process(&world, 4242, 5);
    in_unit(&process, "openseat-i-abcdefghijkl.service");
    for (own, more) in [(gid, 4), (4, gid)] {
        std::fs::write(
            process.join("status"),
            format!(
                "Name:\tx\nUid:\t5\t5\t5\t5\nGid:\t{own}\t{own}\t{own}\t{own}\nGroups:\t9 {more} \n"
            ),
        )
        .unwrap();
        world.refused(
            remove.clone(),
            HelperErrorCode::Busy,
            "openseat-i-abcdefghijkl.service",
        );
        assert!(dir.join("file").exists());
    }
    // One that ended holds nothing, though it is still listed.
    std::fs::create_dir(process.join("task")).unwrap();
    set_state(&process, 'Z');

    // Something makes a new file each time the removal looks.
    let made_files = std::cell::Cell::new(0u64);
    let started = std::time::Instant::now();
    let outcome = world.call_until(remove.clone(), &|| {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "the removal has no end of its own"
        );
        made_files.set(made_files.get() + 1);
        let _ = std::fs::write(dir.join(made_files.get().to_string()), b"");
        false
    });
    assert!(
        matches!(&outcome, Outcome::Error { code: HelperErrorCode::Failed, message }
            if message.contains("stopped before its end")),
        "{outcome:?}"
    );
    // The caller going away ends it as well.
    let outcome = world.call_until(remove.clone(), &|| true);
    assert!(matches!(outcome, Outcome::Error { .. }), "{outcome:?}");
    assert_eq!(owner_group_mode(&dir), (0, gid, 0o2770));
    assert_eq!(world.done(remove), Reply::Removed { removed: true });
    assert!(!dir.exists());
}

/// The measure has an end of its own too, and a limit to what it keeps in
/// mind.
#[test]
fn a_measure_has_limits_of_its_own() {
    let world = World::with(|policy| {
        policy.volume_gids = Some((FIRST_GID, LAST_GID));
        policy.volume_limits.walk = Duration::from_millis(200);
        policy.volume_limits.linked = 2;
    });
    let id = VolumeId::new();
    let (dir, _) = made(&world, id);
    let measure = Operation::VolumeMeasure { volume_id: id };
    for n in 0..100 {
        std::fs::write(dir.join(n.to_string()), b"").unwrap();
    }
    let outcome = world.call_until(measure.clone(), &|| {
        std::thread::sleep(Duration::from_millis(10));
        false
    });
    assert!(
        matches!(&outcome, Outcome::Error { code: HelperErrorCode::Failed, message }
            if message.contains("stopped before its end")),
        "{outcome:?}"
    );
    for n in 0..2 {
        for name in ["a", "b"] {
            std::fs::hard_link(dir.join(n.to_string()), dir.join(format!("{name}{n}"))).unwrap();
        }
    }
    assert!(matches!(
        world.done(measure.clone()),
        Reply::VolumeSize { files: 100, .. }
    ));
    std::fs::hard_link(dir.join("2"), dir.join("a2")).unwrap();
    world.refused(measure, HelperErrorCode::Refused, "cannot be measured");
}

/// However a step ends, its unit is stopped before what it did is undone.
#[test]
fn no_unit_of_a_step_is_left() {
    let world = World::with(|policy| {
        policy.volume_gids = Some((FIRST_GID, LAST_GID));
        policy.volume_limits.step = Duration::from_millis(100);
    });
    let id = VolumeId::new();
    let unit = format!("openseat-v-{id}.service");
    let gone = || {
        assert_eq!(world.systemd.units(), Vec::<String>::new());
        assert!(world.systemd.calls().contains(&Call::Stop(unit.clone())));
        assert!(!volume_dir(&world, id).exists());
        assert_eq!(records_of(&world), Vec::<String>::new());
    };
    let failed = |word: &str| match world.call(create(id, false)) {
        Outcome::Error { message, .. } => assert!(message.contains(word), "{message}"),
        Outcome::Ok { reply } => panic!("{reply:?}"),
    };
    let set = |flag: &std::sync::atomic::AtomicBool, on| {
        flag.store(on, std::sync::atomic::Ordering::SeqCst);
    };
    set(&world.steps.hang, true);
    let started = std::time::Instant::now();
    failed("did not end within");
    assert!(started.elapsed() < Duration::from_secs(10));
    gone();
    set(&world.steps.hang, false);

    // systemd does not answer while the step runs.
    let steps = Arc::clone(&world.steps);
    *world.steps.before.lock().unwrap() = Some(Box::new(move |_| {
        steps
            .status_fails
            .store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }));
    failed("the bus is gone");
    gone();
    made(&world, id);
}

/// The group of a removed volume is given back while no volume is made, and
/// not when another volume has it.
#[test]
fn a_removal_leaves_the_record_of_another_volume() {
    let world = volume_world();
    let (first, second) = (VolumeId::new(), VolumeId::new());
    let (dir, gid) = made(&world, first);
    let record = format!("openseat-v{gid}.group");
    // Another node gave the same group to a volume of its own.
    let theirs = volume_dir(&world, VolumeId::new());
    std::fs::create_dir(&theirs).unwrap();
    chown(&theirs, Owner { uid: 0, gid });
    chmod(&theirs, 0o2770);
    let remove = |volume_id| world.done(Operation::VolumeRemove { volume_id });
    remove(first);
    assert!(records_of(&world).contains(&record), "{gid} was forgotten");
    std::fs::remove_dir(&theirs).unwrap();

    // While a volume is made, the removal of another waits before it
    // gives anything back.
    made(&world, first);
    assert!(records_of(&world).contains(&record));
    let (reached, at_step) = std::sync::mpsc::channel();
    let (go_on, wait) = std::sync::mpsc::channel::<()>();
    *world.steps.before.lock().unwrap() = Some(Box::new(move |_| {
        reached.send(()).unwrap();
        let _ = wait.recv_timeout(Duration::from_secs(20));
        Ok(())
    }));
    let helper = &world.helper;
    std::thread::scope(|scope| {
        let making = scope.spawn(move || helper.volumes().unwrap().create(second, 1, false));
        at_step.recv_timeout(Duration::from_secs(20)).unwrap();
        let removing = scope.spawn(move || helper.volumes().unwrap().remove(first, &|| false));
        let end = std::time::Instant::now() + Duration::from_secs(20);
        while dir.exists() && std::time::Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(200));
        let kept = records_of(&world).contains(&record);
        go_on.send(()).unwrap();
        assert!(making.join().unwrap().is_ok());
        assert_eq!(removing.join().unwrap(), Ok(true));
        assert!(kept, "the record went while a volume was made");
    });
    assert!(!records_of(&world).contains(&record));
}

/// A helper that was ended while it waited for a step leaves the step's
/// unit: the next one stops it, and no unit of another kind or prefix.
#[test]
fn the_steps_an_earlier_helper_left_are_stopped() {
    let world = volume_world();
    let id = VolumeId::new();
    let instance = InstanceId::new();
    let step = format!("openseat-v-{id}.service");
    let others = [
        instance_unit(&instance),
        format!("openseat-ns-t-v-{id}.service"),
        "openseat-v-other.service".to_owned(),
    ];
    for unit in std::iter::once(&step).chain(&others) {
        going(&world, unit, UnitState::Active);
    }
    assert_eq!(world.helper.sweep_volume_steps(), 1);
    let mut left = world.systemd.units();
    left.sort();
    let mut kept = others.to_vec();
    kept.sort();
    assert_eq!(left, kept);
    assert!(world.systemd.calls().contains(&Call::Stop(step.clone())));
    assert!(
        world
            .events(Event::Done)
            .iter()
            .any(|r| r.subject.as_deref() == Some(step.as_str()))
    );
    assert_eq!(world.helper.sweep_volume_steps(), 0);
}

/// A record that no volume and no process holds, as a helper that was
/// killed leaves it, does not use up the range.
#[test]
fn a_left_record_of_a_group_is_dropped() {
    let world = World::with(|policy| policy.volume_gids = Some((FIRST_GID, FIRST_GID + 2)));
    let userdb = world.helper.policy().userdb.clone();
    let record = |prefix: &Prefix, gid| {
        openseat_helper::users::ensure_volume_group(&userdb, prefix, gid).unwrap();
    };
    let own = Prefix::default();
    let theirs = Prefix::new(Some("t")).unwrap();
    // Before there is a directory of volumes (it may not be mounted yet)
    // nothing says that a record is a left one.
    record(&own, FIRST_GID);
    assert_eq!(world.helper.restore_accounts(), Vec::<String>::new());
    assert_eq!(records_of(&world).len(), 2);

    // One is another installation's, one a process still holds.
    record(&theirs, FIRST_GID + 1);
    record(&own, FIRST_GID + 2);
    let process = plant_process(&world, 4242, 5);
    std::fs::write(
        process.join("status"),
        format!(
            "Name:\tx\nUid:\t5\t5\t5\t5\nGid:\t5\t5\t5\t5\nGroups:\t{} \n",
            FIRST_GID + 2
        ),
    )
    .unwrap();
    // A request that makes the directory of volumes itself knows no more:
    // what was there may be on a file system that is not mounted.
    let id = VolumeId::new();
    world.refused(
        create(id, false),
        HelperErrorCode::VolumeNoGid,
        "every group",
    );
    assert_eq!(records_of(&world).len(), 6, "a record was dropped");
    // Now the directory was there before the request.
    assert_eq!(made(&world, id).1, FIRST_GID);
    assert_eq!(records_of(&world).len(), 6);

    // At a start of the helper too.
    std::fs::remove_dir(volume_dir(&world, id)).unwrap();
    assert_eq!(world.helper.restore_accounts(), Vec::<String>::new());
    assert_eq!(
        records_of(&world),
        [
            "70001.group",
            "70002.group",
            "openseat-ns-t-v70001.group",
            "openseat-v70002.group"
        ]
    );
    std::fs::create_dir(process.join("task")).unwrap();
    set_state(&process, 'Z');
    world.helper.restore_accounts();
    assert_eq!(
        records_of(&world),
        ["70001.group", "openseat-ns-t-v70001.group"]
    );
}

/// The Hub's user can write to the data directory and to `volumes`: a link
/// there leads nowhere. Outside the data directory no part of the path may
/// be a link either.
#[test]
fn no_link_on_the_way_to_the_volumes_is_followed() {
    let world = volume_world();
    let outside = world.data.parent().unwrap().join("trap");
    std::fs::create_dir_all(outside.join("systemd")).unwrap();
    chmod(&outside.join("systemd"), 0o700);
    let empty = || {
        assert_eq!(walk(&outside).len(), 2, "{:?}", walk(&outside));
    };
    let refused = || {
        world.refused(
            create(VolumeId::new(), false),
            HelperErrorCode::Refused,
            "is a link",
        );
        empty();
    };
    let volumes = world.data.join("volumes");
    symlink(&outside, &volumes).unwrap();
    refused();
    std::fs::remove_file(&volumes).unwrap();
    std::fs::create_dir(&volumes).unwrap();
    chown(&volumes, HUB);
    symlink(outside.join("systemd"), volumes.join("systemd")).unwrap();
    refused();

    let place = tempfile::tempdir().unwrap();
    let real = std::fs::canonicalize(place.path()).unwrap();
    std::fs::create_dir_all(real.join("disk/volumes")).unwrap();
    symlink(real.join("disk"), real.join("link")).unwrap();
    let at = |dir: PathBuf| {
        World::with(|policy| {
            policy.volume_gids = Some((FIRST_GID, LAST_GID));
            policy.layout = policy.layout.clone().with_volumes_dir(dir);
        })
    };
    let id = VolumeId::new();
    at(real.join("link/volumes")).refused(
        create(id, false),
        HelperErrorCode::Refused,
        "storage.volumes_dir",
    );
    assert!(!real.join("disk/volumes/systemd").exists());
    at(real.join("disk/volumes")).done(create(id, false));
    assert!(
        real.join("disk/volumes/systemd")
            .join(id.to_string())
            .exists()
    );
    match at(real.join("disk/none")).call(create(id, false)) {
        Outcome::Error { message, .. } => assert!(message.contains("ReadWritePaths"), "{message}"),
        Outcome::Ok { reply } => panic!("{reply:?}"),
    }
}

/// Another file system inside a volume is neither measured nor emptied.
/// It needs the right to mount; without it the test says so and shows
/// nothing.
#[test]
fn another_file_system_in_a_volume_is_not_entered() {
    let world = volume_world();
    let id = VolumeId::new();
    let (dir, _) = made(&world, id);
    let inner = dir.join("mounted");
    std::fs::create_dir(&inner).unwrap();
    let mounted = std::process::Command::new("/usr/bin/mount")
        .args(["-t", "tmpfs", "-o", "size=64k,mode=700", "none"])
        .arg(&inner)
        .status()
        .is_ok_and(|status| status.success());
    if !mounted {
        eprintln!("SKIPPED: this host does not let the test mount a tmpfs");
        return;
    }
    struct Unmount(PathBuf);
    impl Drop for Unmount {
        fn drop(&mut self) {
            let _ = std::process::Command::new("/usr/bin/umount")
                .arg(&self.0)
                .status();
        }
    }
    let mount = Unmount(inner.clone());
    std::fs::write(inner.join("file"), b"x").unwrap();
    assert!(matches!(
        world.done(Operation::VolumeMeasure { volume_id: id }),
        Reply::VolumeSize {
            bytes: 0,
            files: 0,
            unshared: 0,
            ..
        }
    ));
    let remove = Operation::VolumeRemove { volume_id: id };
    match world.call(remove.clone()) {
        Outcome::Error { .. } => {}
        Outcome::Ok { reply } => panic!("{reply:?}"),
    }
    assert!(inner.join("file").exists());
    drop(mount);
    world.done(remove);
}

/// `watch-disk` as a command of an Elixir build's unit runs it.
fn watch_elixir(kind: &str, limit: u64, dir: &Path, script: &str) -> std::process::Output {
    use std::os::unix::process::CommandExt;
    std::process::Command::new(env!("CARGO_BIN_EXE_openseat-helper"))
        .args(["watch-disk", kind, &limit.to_string()])
        .arg(dir)
        .args(["--", "/bin/sh", "-c", script])
        .arg(dir)
        .stdin(std::process::Stdio::null())
        .uid(HUB.uid)
        .gid(HUB.gid)
        .output()
        .unwrap()
}

/// What a command of an Elixir build started and left running would still
/// run beside the next one, and beside `openseat-mix finish` last of all.
#[test]
fn nothing_a_command_of_an_elixir_build_started_outlives_it() {
    let dir = tempfile::tempdir().unwrap();
    chown(dir.path(), HUB);
    // In a session of its own, its parent gone, deaf to every signal it can
    // refuse, and with a child of its own.
    let script = "setsid sh -c 'trap \"\" TERM HUP INT; echo $$ >> \"$0/pids\"; \
                  sh -c \"echo \\$\\$ >> $0/pids; while :; do sleep 0.05; done\" & \
                  while :; do sleep 0.05; done' \"$0\" > /dev/null 2>&1 & \
                  while [ \"$(wc -l < \"$0/pids\" 2>/dev/null || echo 0)\" -lt 2 ]; do sleep 0.02; done";
    let output = watch_elixir("elixir-1", 1 << 30, dir.path(), script);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let pids = std::fs::read_to_string(dir.path().join("pids")).unwrap();
    assert_eq!(pids.lines().count(), 2, "{pids}");
    for pid in pids.lines() {
        assert!(!Path::new("/proc").join(pid).exists(), "{pid} still runs");
    }
}

/// What a command left is measured once more when all of it has ended: the
/// next command does not start on a build that is over its limit.
#[test]
fn what_a_command_of_an_elixir_build_left_counts_against_the_limit() {
    let dir = tempfile::tempdir().unwrap();
    chown(dir.path(), HUB);
    let script = "setsid sh -c 'head -c 4000000 /dev/zero > \"$0/big\"; touch \"$0/done\"; \
                  sleep 60' \"$0\" > /dev/null 2>&1 & \
                  while [ ! -e \"$0/done\" ]; do sleep 0.02; done";
    let output = watch_elixir("elixir-1", 1 << 20, dir.path(), script);
    let said = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(i32::from(DISK_LIMIT_STATUS)),
        "{said}"
    );
    assert!(
        said.contains("(builds.elixir.disk); it is stopped"),
        "{said}"
    );
    assert!(said.contains("openseat: peak scratch "), "{said}");
    // Within the limit it is the command's own status.
    let output = watch_elixir("elixir-1", 1 << 30, dir.path(), script);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
}

/// While the watch ends what a command left it goes on measuring, and does
/// not wait for the end of it, which programs that start others can put off.
///
/// Here each of 300 processes is the child of the one before, so the watch
/// needs as many rounds of a millisecond and more. The last one writes past
/// the limit once the command has ended, and takes that away again before
/// its turn comes: a measure after the rounds alone would not see it. The
/// interval of the installed program is too long for this, so the watch runs
/// in this test's own program, started once more: it takes the end of every
/// child of its process.
#[test]
fn what_a_command_left_is_measured_while_it_is_ended() {
    const PLACE: &str = "OPENSEAT_TEST_WATCHED";
    let name = "what_a_command_left_is_measured_while_it_is_ended";
    if let Some(dir) = std::env::var_os(PLACE).map(PathBuf::from) {
        let script = "setsid sh \"$0/chain\" \"$0\" 300 > /dev/null 2>&1 & \
                      while [ ! -e \"$0/ready\" ]; do sleep 0.01; done";
        std::process::exit(i32::from(openseat_helper::watch::watch_disk(
            openseat_helper::watch::Kind::Elixir(1),
            std::slice::from_ref(&dir),
            4 << 20,
            0,
            Duration::from_millis(10),
            &[
                "/bin/sh".into(),
                "-c".into(),
                script.into(),
                dir.clone().into_os_string(),
            ],
        )));
    }
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("chain"),
        "if [ \"$2\" -gt 0 ]; then sh \"$0\" \"$1\" $(($2 - 1)); exit; fi\n\
         touch \"$1/ready\"; sleep 0.05\n\
         head -c 8000000 /dev/zero > \"$1/big\"; sleep 0.15; : > \"$1/big\"\n\
         touch \"$1/emptied\"; sleep 60\n",
    )
    .unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env(PLACE, dir.path())
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(i32::from(DISK_LIMIT_STATUS)),
        "emptied before the end: {}: {said}",
        dir.path().join("emptied").exists()
    );
    assert!(
        said.contains("(builds.elixir.disk); it is stopped"),
        "{said}"
    );
}

#[test]
fn a_failed_command_of_an_elixir_build_is_named_and_so_is_its_limit() {
    let dir = tempfile::tempdir().unwrap();
    chown(dir.path(), HUB);
    let run = |kind: &str, script: &str| {
        let output = watch_elixir(kind, 1 << 30, dir.path(), script);
        let said = String::from_utf8_lossy(&output.stderr).into_owned();
        (output.status.code(), said)
    };
    for step in 1..=5 {
        let kind = format!("elixir-{step}");
        assert_eq!(run(&kind, "exit 0").0, Some(0));
        for script in ["exit 1", "exit 89", "exit 93", "kill -KILL $$"] {
            assert_eq!(run(&kind, script).0, Some(90 + step), "{kind}: {script}");
        }
    }
    // The fetch is one command and says itself what failed.
    assert_eq!(run("elixir-fetch", "exit 1").0, Some(1));
    let said = run("elixir-1", "exit 0").1;
    assert!(said.contains("openseat: peak scratch "), "{said}");
    assert!(!said.contains("crates"), "{said}");
    for kind in ["elixir-0", "elixir-6", "elixir", "rust"] {
        assert_eq!(run(kind, "exit 0").0, Some(2), "{kind}");
    }
}

/// A process that lost its parent counts against the unit's process limit
/// until the watch has taken its end, so that is done while the command runs.
#[test]
fn what_ends_beside_a_command_of_an_elixir_build_leaves_no_zombie() {
    let dir = tempfile::tempdir().unwrap();
    chown(dir.path(), HUB);
    // `$PPID` is the watch: it waits here for no zombie to be left, and
    // counts what was started.
    let script = "i=0; while [ $i -lt 200 ]; do \
                  (sh -c 'echo x >> \"$0/ran\"' \"$0\" &); i=$((i+1)); done; \
                  t=0; while [ \"$(wc -l < \"$0/ran\")\" -lt 200 ] || \
                  cat /proc/[0-9]*/stat 2>/dev/null | grep -q \") Z $PPID \"; do \
                  t=$((t+1)); [ $t -lt 100 ] || exit 3; sleep 0.05; done; exit 7";
    // Its own status is still the command's.
    let output = watch_elixir("elixir-fetch", 1 << 30, dir.path(), script);
    assert_eq!(output.status.code(), Some(7), "{output:?}");
}

/// The project's code runs as the user of the watch, and as its child. It
/// can end it, but not read it or write its own code into it.
#[test]
fn a_command_of_an_elixir_build_cannot_reach_into_its_watch() {
    let dir = tempfile::tempdir().unwrap();
    chown(dir.path(), HUB);
    let script = "try() { if (exec 3<\"$2\") 2>/dev/null; then echo \"$1 read\"; fi; \
                  if (exec 3<>\"$2\") 2>/dev/null; then echo \"$1 written\"; fi; }; \
                  try own /proc/$$/environ; try watch /proc/$PPID/mem; \
                  try watch /proc/$PPID/environ; echo end";
    let output = watch_elixir("elixir-1", 1 << 30, dir.path(), script);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let said = String::from_utf8_lossy(&output.stdout);
    assert!(!said.contains("watch"), "{said}");
    assert!(said.ends_with("end\n"), "{said}");
    // The attempt is one that succeeds where nothing forbids it. It reads the
    // environment: with Yama no process may open the memory of its parent.
    assert!(said.contains("own read"), "{said}");
}
