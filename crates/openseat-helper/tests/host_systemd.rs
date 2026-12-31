//! The helper against a real systemd: each thing the real systemd refused
//! or did differently when the helper first met it, as a test.
//!
//! These are host tests. They need systemd as the service manager and
//! root, and they FAIL on a machine without systemd, unless
//! `OPENSEAT_SKIP_HOST_TESTS=1` asks for the skip by name; a security test
//! that skips itself silently looks like one that passed.
//! `scripts/host-tests.sh` runs them.
//!
//! The helper is made in this process, with a data directory of its own,
//! and talks to systemd over the system bus exactly as the installed one
//! does. Units are real transient units.

use openseat_helper::files::{self, Owner};
use openseat_helper::host::{self, Accounts};
use openseat_helper::log::{Log, Record};
use openseat_helper::probe;
use openseat_helper::request::{Caller, Helper, Policy};
use openseat_helper::systemd::Bus;
use openseat_helper::unit::Host;
use openseat_helper::volumes::{OWN_INODES, PodmanEntry};
use openseat_types::config::{HubConfig, Protection};
use openseat_types::helper_protocol::{
    ENV_FILE_NAME, HelperErrorCode, Operation, Outcome, PROTOCOL_VERSION, ProbeCheck, ProbeOutcome,
    Procedure, Reply, Request, UnitInfo, UnitState,
};
use openseat_types::id::{BuildId, BundleId, InstanceId, RunId, SpaceId, VolumeId};
use openseat_types::paths::Prefix;
use openseat_types::settings::Network;
use openseat_types::spec::{Limits, OutputTree, RunEnd, RunStatus, VolumeMount};
use openseat_types::units::ByteSize;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const SKIP_VARIABLE: &str = "OPENSEAT_SKIP_HOST_TESTS";
/// A user that stands for the Hub's. It needs no account: it only owns
/// files.
const HUB: Owner = Owner {
    uid: 60001,
    gid: 60001,
};
/// The host's id of container id 1 of a world's `podman` entry.
const SUBORDINATE: u32 = 1_500_000_000;
const SECRET: &str = "s3cret-value-that-must-not-leak";

fn should_run() -> bool {
    if Path::new("/run/systemd/system").is_dir() {
        assert!(
            rustix::process::getuid().is_root(),
            "the helper's host tests run as root, like the helper"
        );
        return true;
    }
    if std::env::var(SKIP_VARIABLE).as_deref() == Ok("1") {
        eprintln!(
            "SKIPPED: a host test did not run: systemd is not this machine's service manager"
        );
        return false;
    }
    panic!(
        "the helper's host tests cannot run here: systemd is not this machine's service \
         manager. Run `scripts/host-tests.sh`. Set {SKIP_VARIABLE}=1 only where a skipped \
         security test is acceptable and visible, as in the ordinary CI job"
    );
}

fn python() -> PathBuf {
    // The system's own first: on some hosts the one under `/usr/local` is a
    // link into a home directory, which no unit of content can see.
    ["/usr/bin/python3", "/usr/local/bin/python3"]
        .iter()
        .map(PathBuf::from)
        .filter(|p| p.is_file())
        .map(|p| std::fs::canonicalize(p).unwrap())
        .find(|p| p.starts_with("/usr"))
        .expect("a Python 3 under /usr")
}

fn chown_tree(path: &Path, owner: Owner) {
    std::os::unix::fs::lchown(path, Some(owner.uid), Some(owner.gid)).unwrap();
    if path.is_dir() && !path.is_symlink() {
        for entry in std::fs::read_dir(path).unwrap() {
            chown_tree(&entry.unwrap().path(), owner);
        }
    }
}

struct World {
    dir: tempfile::TempDir,
    /// The world's own prefix, `h<first id>` (C156(6)): its units,
    /// accounts, runtime directory, network namespaces and socket share
    /// nothing with an installed Hub's or another world's.
    prefix: Prefix,
    data: PathBuf,
    run: PathBuf,
    helper: Helper,
    records: Arc<Mutex<Vec<Record>>>,
    python: PathBuf,
    next: std::cell::Cell<u64>,
    /// Units the test asked the helper to start.
    units: std::cell::RefCell<Vec<String>>,
    /// The configuration the helper was given, as a file would hold it.
    config: String,
    // What the test made on the host besides, removed when the world is
    // dropped, also when the test fails half way (C124(11), C128(12)).
    /// Units the test started itself, with `systemctl` or `systemd-run`.
    host_units: std::cell::RefCell<Vec<String>>,
    /// Unit files the test wrote.
    unit_files: std::cell::RefCell<Vec<PathBuf>>,
    /// Spaces the test asked the helper to prepare.
    spaces: std::cell::RefCell<Vec<SpaceId>>,
    /// Volumes the test asked the helper to make.
    volumes: std::cell::RefCell<Vec<VolumeId>>,
    /// Accounts the helper wrote for the test (the ids of the spaces and
    /// builds it prepared) and those the test wrote itself: the only
    /// accounts the world removes (C130(6)).
    accounts: std::cell::RefCell<Vec<u32>>,
}

impl World {
    /// `first_id` starts a range of 100 user ids no other test uses, so
    /// that tests that run one after another never share a unit user.
    fn new(first_id: u32, uv: Option<&str>, build_env: Vec<(String, String)>) -> Self {
        Self::with_range(first_id, first_id + 99, uv, build_env)
    }

    /// As [`World::new`], with the helper's range `first_id..=last_id`.
    fn with_range(
        first_id: u32,
        last_id: u32,
        uv: Option<&str>,
        build_env: Vec<(String, String)>,
    ) -> Self {
        Self::named(first_id, first_id, last_id, uv, build_env)
    }

    /// As [`World::with_range`], named `h<name_id>`: two worlds whose
    /// ranges overlap have two names (C156(8)).
    fn named(
        name_id: u32,
        first_id: u32,
        last_id: u32,
        uv: Option<&str>,
        build_env: Vec<(String, String)>,
    ) -> Self {
        // On the real filesystem: units bind these paths by name.
        let dir = tempfile::Builder::new()
            .prefix("openseat-host-test")
            .tempdir_in("/var/tmp")
            .unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let data = dir.path().join("data");
        // Short: an instance's socket path has little room.
        // The tests of this program run at the same time, and each world
        // removes and makes directories named by its range. Two worlds
        // with one range would remove each other's.
        static TAKEN: Mutex<Vec<u32>> = Mutex::new(Vec::new());
        {
            let mut taken = TAKEN.lock().unwrap_or_else(|e| e.into_inner());
            assert!(
                !taken.contains(&name_id),
                "the world named `h{name_id}` is used by another test of this program"
            );
            taken.push(name_id);
        }
        let namespace = format!("h{name_id}");
        let prefix = Prefix::new(Some(&namespace)).unwrap();
        let run = prefix.run_dir();
        let _ = std::fs::remove_dir_all(&run);
        for sub in [
            "bundles",
            "envs",
            "builds",
            "spaces",
            "logs/instances",
            "logs/builds",
            "logs/runs",
            "runs",
        ] {
            std::fs::create_dir_all(data.join(sub)).unwrap();
        }
        std::fs::create_dir_all(run.join("i")).unwrap();
        std::fs::create_dir_all(run.join("r")).unwrap();
        chown_tree(&data, HUB);
        chown_tree(&run, HUB);
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o700)).unwrap();
        for dir in [&run, &run.join("i"), &run.join("r")] {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o711)).unwrap();
        }
        let python = python();
        let uv_path = match uv {
            Some(script) => {
                let path = dir.path().join("fake-uv");
                std::fs::write(&path, script).unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
                path
            }
            None => PathBuf::from("/usr/lib/openseat/uv"),
        };
        // The configuration refuses a range of one id; a test that wants
        // one narrows the policy made from it.
        let config_last = last_id.max(first_id + 1);
        let config_text = format!(
            "[server]\nhub_host = \"hub.example.com\"\ndata_dir = \"{}\"\nkeys_dir = \"{}\"\n\
             [content]\nmode = \"subdomain\"\ndomain = \"example-apps.com\"\n\
             [isolation]\nuid_range = [{first_id}, {}]\nnamespace = \"{namespace}\"\n\
             volume_gids = [{}, {}]\n\
             [limits]\ncpu = 4\nmemory = \"4GiB\"\npids = 512\n\
             output_size = \"4MiB\"\noutput_files = 200\n\
             [builds]\ncpu = 2\nmemory = \"1GiB\"\ntimeout = \"2m\"\n\
             [[interpreters.python]]\nversion = \"3\"\npath = \"{}\"\n\
             [tools]\nuv = \"{}\"\n",
            data.display(),
            dir.path().join("keys").display(),
            config_last,
            // Groups no other world has, beside the ids of the tests and
            // the subordinate ids a system usually gives its users.
            name_id + 400_000,
            name_id + 400_009,
            python.display(),
            uv_path.display(),
        );
        let config = HubConfig::parse(&config_text).unwrap();
        let accounts = Accounts::parse(
            "root:x:0:0::/root:/bin/sh\nopenseat:x:60001:60001::/:/usr/sbin/nologin\n",
            "root:x:0:\nopenseat:x:60001:\n",
        );
        let mut policy = Policy::from_config(
            &config,
            &run,
            &accounts,
            "openseat",
            Host {
                launcher: launcher(),
                addresses: host::addresses().unwrap(),
                build_env,
                netns_dir: prefix.netns_dir(),
                pasta: openseat_helper::unit::PASTA.into(),
                prefix: prefix.clone(),
            },
        )
        .unwrap();
        policy.uid_range = (first_id, last_id);
        // Projects and a `podman` entry of the world's own. Nothing runs as
        // these ids but what a test starts, so they need no account.
        policy.project_ids = Some((name_id + 400_000, name_id + 400_009));
        policy.podman_backends = vec![PodmanEntry {
            name: "containers".into(),
            runtime_user: "runtime".into(),
            other_ids: [(10_000, 60_000), (9000, 9999)],
            volume_gids: Some((61_000, 61_999)),
        }];
        policy.passwd = dir.path().join("passwd");
        policy.subgid = dir.path().join("subgid");
        let runtime = name_id + 400_010;
        std::fs::write(
            &policy.passwd,
            format!("runtime:x:{runtime}:{runtime}::/:\n"),
        )
        .unwrap();
        std::fs::write(&policy.subgid, format!("runtime:{SUBORDINATE}:65536\n")).unwrap();
        let (log, records) = Log::memory();
        let bus = Bus::connect(prefix.clone()).expect("the system bus of a host with systemd");
        Self {
            helper: Helper::new(policy, Box::new(bus), log),
            prefix,
            dir,
            data,
            run,
            records,
            python,
            next: std::cell::Cell::new(1),
            units: std::cell::RefCell::default(),
            config: config_text,
            host_units: std::cell::RefCell::default(),
            unit_files: std::cell::RefCell::default(),
            spaces: std::cell::RefCell::default(),
            volumes: std::cell::RefCell::default(),
            accounts: std::cell::RefCell::default(),
        }
    }

    fn instance_unit(&self, id: &InstanceId) -> String {
        self.prefix.instance_unit(id)
    }

    fn run_unit(&self, id: &InstanceId) -> String {
        self.prefix.run_unit(id)
    }

    fn build_unit(&self, id: BuildId) -> String {
        self.prefix.build_unit(id)
    }

    /// The network unit of the unit with this stem, `i-<instance>`.
    fn network_unit(&self, stem: &str) -> String {
        format!("{}{stem}.service", self.prefix.kind_start('n'))
    }

    fn call(&self, operation: Operation) -> Outcome {
        // What it makes is ended when the world is dropped.
        let made = match &operation {
            Operation::StartInstance { instance_id, .. } => Some(self.instance_unit(instance_id)),
            Operation::StartRun { instance_id, .. } => Some(self.run_unit(instance_id)),
            Operation::StartBuild { build_id, .. } => Some(self.build_unit(*build_id)),
            _ => None,
        };
        if let Some(unit) = made {
            let mut units = self.units.borrow_mut();
            if !units.contains(&unit) {
                units.push(unit);
            }
        }
        if let Operation::PrepareSpace { space_id } = &operation {
            let mut spaces = self.spaces.borrow_mut();
            if !spaces.contains(space_id) {
                spaces.push(*space_id);
            }
        }
        // Where the id the helper chooses for it shows.
        let owned = match &operation {
            Operation::PrepareSpace { space_id } => Some(
                self.data
                    .join("spaces")
                    .join(space_id.to_string())
                    .join("data"),
            ),
            Operation::PrepareBuild { build_id, .. } => {
                Some(self.data.join("builds").join(build_id.to_string()))
            }
            _ => None,
        };
        let id = self.next.get();
        self.next.set(id + 1);
        let request = Request {
            version: PROTOCOL_VERSION,
            id,
            operation,
        };
        let caller = Caller {
            uid: Some(HUB.uid),
            pid: Some(std::process::id() as i32),
        };
        let outcome = self.helper.handle(&request, caller).outcome;
        if let Some(path) = owned
            && let Ok(meta) = std::fs::metadata(path)
            && (self.helper.policy().uid_range.0..=self.helper.policy().uid_range.1)
                .contains(&meta.uid())
        {
            let mut accounts = self.accounts.borrow_mut();
            if !accounts.contains(&meta.uid()) {
                accounts.push(meta.uid());
            }
        }
        outcome
    }

    fn done(&self, operation: Operation) -> Reply {
        match self.call(operation.clone()) {
            Outcome::Ok { reply } => reply,
            Outcome::Error { code, message } => {
                panic!("`{}` failed ({code:?}): {message}", operation.name())
            }
        }
    }

    fn error(&self, operation: Operation) -> (HelperErrorCode, String) {
        match self.call(operation) {
            Outcome::Error { code, message } => (code, message),
            Outcome::Ok { reply } => panic!("expected a refusal, got {reply:?}"),
        }
    }

    fn status(&self, unit: &str) -> Option<UnitInfo> {
        match self.call(Operation::UnitStatus {
            unit: unit.to_owned(),
        }) {
            Outcome::Ok {
                reply: Reply::Unit { unit },
            } => Some(unit),
            _ => None,
        }
    }

    /// Makes what the Hub makes before it asks for an instance, and
    /// returns the request. The instance runs `script` with `/bin/sh`.
    fn instance(&self, script: &str, network: Network) -> (InstanceId, SpaceId, Operation) {
        let space = SpaceId::new();
        let (instance, operation) = self.instance_in(space, script, network);
        (instance, space, operation)
    }

    fn instance_in(
        &self,
        space: SpaceId,
        script: &str,
        network: Network,
    ) -> (InstanceId, Operation) {
        let instance = InstanceId::new();
        let bundle = self
            .data
            .join("bundles")
            .join(space.to_string())
            .join(BundleId::new().to_string());
        std::fs::create_dir_all(&bundle).unwrap();
        std::fs::write(bundle.join("run.sh"), script).unwrap();
        let env = self.data.join("envs").join("a".repeat(64));
        std::fs::create_dir_all(&env).unwrap();
        chown_tree(&self.data.join("bundles"), HUB);
        chown_tree(&self.data.join("envs"), HUB);
        let run_dir = self.run.join("i").join(instance.as_str());
        std::fs::create_dir(&run_dir).unwrap();
        let env_file = run_dir.join(ENV_FILE_NAME);
        std::fs::write(&env_file, format!("API_KEY={SECRET}\0PATH=/usr/bin:/bin\0")).unwrap();
        std::fs::set_permissions(&env_file, std::fs::Permissions::from_mode(0o600)).unwrap();
        chown_tree(&run_dir, HUB);
        self.done(Operation::PrepareSpace { space_id: space });
        self.units.borrow_mut().push(self.instance_unit(&instance));
        let operation = Operation::StartInstance {
            instance_id: instance.clone(),
            space_id: space,
            bundle_path: bundle.clone(),
            env_path: env,
            interpreter_path: Some(self.python.clone()),
            command: vec![
                "/bin/sh".to_owned(),
                bundle.join("run.sh").to_string_lossy().into_owned(),
            ],
            workdir: bundle,
            limits: Limits {
                cpu: 1.0,
                memory: ByteSize::from_mib(192),
                pids: 64,
            },
            network,
            env_file,
            hub_socket_dir: None,
            volumes: Vec::new(),
        };
        (instance, operation)
    }

    /// Makes a volume with a file `marker` its group may read. Its
    /// directory and its group.
    fn volume(&self, marker: &str) -> (VolumeId, PathBuf, u32) {
        let id = VolumeId::new();
        self.volumes.borrow_mut().push(id);
        let Reply::Volume { gid, .. } = self.done(Operation::VolumeCreate {
            volume_id: id,
            // Only measured; the least a volume may have is one byte.
            quota_bytes: 1 << 20,
            hard: false,
        }) else {
            panic!("a volume was made")
        };
        let dir = self.data.join("volumes/systemd").join(id.to_string());
        let meta = std::fs::metadata(&dir).unwrap();
        assert_eq!(
            (meta.uid(), meta.gid(), meta.mode() & 0o7777),
            (0, gid, 0o2770)
        );
        let file = dir.join("marker");
        std::fs::write(&file, format!("{marker}\n")).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert_eq!(std::fs::metadata(&file).unwrap().gid(), gid);
        (id, dir, gid)
    }

    fn instance_log(&self, instance: &InstanceId) -> String {
        std::fs::read_to_string(
            self.data
                .join("logs/instances")
                .join(format!("{instance}.log")),
        )
        .unwrap_or_default()
    }

    /// Waits until the instance's log holds `needle`.
    fn wait_for_log(&self, instance: &InstanceId, needle: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let log = self.instance_log(instance);
            if log.contains(needle) {
                return log;
            }
            assert!(
                Instant::now() < deadline,
                "`{needle}` did not appear in the log:\n{log}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for World {
    /// Ends what the test made, in this order: what it started (units
    /// outlive the helper by design), then its unit files, then its
    /// spaces, which the helper removes only once nothing of them runs,
    /// then the accounts of the world's range and those the test wrote.
    fn drop(&mut self) {
        for unit in self.units.borrow().iter() {
            let _ = self.call(Operation::Stop {
                unit: unit.clone(),
                grace_ms: 0,
            });
            let _ = std::process::Command::new("systemctl")
                .args(["reset-failed", unit])
                .status();
        }
        for unit in self.host_units.borrow().iter() {
            let _ = std::process::Command::new("systemctl")
                .args(["stop", unit])
                .status();
        }
        let files = self.unit_files.borrow();
        for file in files.iter() {
            let _ = std::fs::remove_file(file);
        }
        if !files.is_empty() {
            let _ = std::process::Command::new("systemctl")
                .arg("daemon-reload")
                .status();
        }
        let spaces: Vec<SpaceId> = self.spaces.borrow().clone();
        for space in spaces {
            let _ = self.call(Operation::RemoveSpace { space_id: space });
        }
        for volume in self.volumes.borrow().iter() {
            let _ = self.call(Operation::VolumeRemove { volume_id: *volume });
        }
        // Only the accounts written for this test: another helper on the
        // host may have accounts of its own (C130(6)).
        let userdb = &self.helper.policy().userdb;
        for id in self.accounts.borrow().iter() {
            if userdb
                .join(format!("{}.user", self.prefix.account_name(*id)))
                .exists()
            {
                openseat_helper::users::remove_account(userdb, &self.prefix, *id);
            }
        }
        // The group of a volume whose directory went before it, with its disk.
        if !self.volumes.borrow().is_empty() {
            for gid in openseat_helper::users::volume_groups(userdb, &self.prefix) {
                openseat_helper::users::remove_volume_group(userdb, &self.prefix, gid);
            }
        }
        let _ = std::fs::remove_dir_all(&self.run);
        let _ = std::fs::remove_dir_all(&self.helper.policy().host.netns_dir);
        let _ = &self.dir;
    }
}

/// The helper's program with the mode the package gives it, beside the one
/// that was built.
fn launcher() -> PathBuf {
    static MADE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    MADE.get_or_init(|| {
        let built = Path::new(env!("CARGO_BIN_EXE_openseat-helper"));
        let path = built.with_file_name("openseat-helper-packaged");
        let new = built.with_file_name(format!("openseat-helper-packaged.{}", std::process::id()));
        std::fs::copy(built, &new).unwrap();
        std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o711)).unwrap();
        // Another run of the tests may be executing the old one.
        std::fs::rename(&new, &path).unwrap();
        path
    })
    .clone()
}

fn systemctl(args: &[&str]) -> String {
    let output = std::process::Command::new("systemctl")
        .args(args)
        .output()
        .expect("systemctl runs");
    String::from_utf8_lossy(&output.stdout).into_owned() + &String::from_utf8_lossy(&output.stderr)
}

/// The control-group controllers limits need and this host lacks.
/// Read at the top of systemd's tree, which says what a unit can be given:
/// systemd turns `cpu` on in a slice only while a unit there has a limit for
/// it, so the slice's own list lacks it before the first such unit.
fn controllers_missing() -> Vec<&'static str> {
    let enabled = std::fs::read_to_string("/sys/fs/cgroup/cgroup.controllers").unwrap_or_default();
    ["memory", "pids", "cpu"]
        .into_iter()
        .filter(|needed| !enabled.split_whitespace().any(|have| have == *needed))
        .collect()
}

#[test]
fn an_instance_runs_as_its_spaces_user_and_its_secret_is_in_no_property() {
    if !should_run() {
        return;
    }
    let world = World::new(60100, None, Vec::new());
    let (instance, space, operation) = world.instance(
        "echo \"key=$API_KEY uid=$(id -u) gid=$(id -g)\"\necho ready\nexec sleep 300\n",
        Network::Deny,
    );
    world.done(operation);
    let log = world.wait_for_log(&instance, "ready");

    // The environment arrived, from the file, on standard input.
    assert!(log.contains(&format!("key={SECRET}")), "{log}");
    // The unit runs as the owner of the space's data directory, a user of
    // the range, for whom the helper wrote an account systemd can find.
    let owner = std::fs::metadata(
        world
            .data
            .join("spaces")
            .join(space.to_string())
            .join("data"),
    )
    .unwrap()
    .uid();
    assert!((60100..60200).contains(&owner), "{owner}");
    assert!(log.contains(&format!("uid={owner} gid={owner}")), "{log}");
    assert!(Path::new(&format!("/run/userdb/{owner}.user")).exists());

    // Nothing systemd shows about the unit, to anyone, holds the secret.
    let unit = world.instance_unit(&instance);
    let shown = systemctl(&["show", &unit]);
    assert!(shown.contains(&format!("User={owner}")), "{shown}");
    assert!(!shown.contains(SECRET), "the secret is a unit property");
    assert!(!shown.contains("API_KEY"), "{shown}");
    let file = std::fs::read_to_string(format!("/run/systemd/transient/{unit}")).unwrap();
    assert!(!file.contains(SECRET), "the secret is in the unit file");
    assert!(!systemctl(&["status", "--no-pager", &unit]).contains(SECRET));
    // The log file is the Hub's and nobody else's.
    let log_meta = std::fs::metadata(
        world
            .data
            .join("logs/instances")
            .join(format!("{instance}.log")),
    )
    .unwrap();
    assert_eq!((log_meta.uid(), log_meta.mode() & 0o777), (HUB.uid, 0o600));

    let info = world.status(&unit).expect("the unit is known");
    assert_eq!(info.state, UnitState::Active);
    world.done(Operation::Stop {
        unit: unit.clone(),
        grace_ms: 500,
    });
    assert!(world.status(&unit).is_none(), "a stopped unit is forgotten");
    // The space goes, and its account with it.
    world.done(Operation::RemoveSpace { space_id: space });
    assert!(!Path::new(&format!("/run/userdb/{owner}.user")).exists());
    let records = world.records.lock().unwrap();
    assert!(
        records.iter().all(|r| !r.message.contains(SECRET)),
        "the secret is in the helper's log"
    );
}

/// Where a program looks for the host's list of certificate authorities:
/// the names curl, git, OpenSSL, Cargo and uv know, on every distribution.
const AUTHORITIES: [&str; 6] = [
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/ssl/certs/ca-bundle.crt",
    "/etc/ssl/ca-bundle.pem",
    "/etc/ssl/cert.pem",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem",
];

/// Those of them this host has, links followed.
fn authorities_of_the_host() -> Vec<&'static str> {
    let found: Vec<_> = AUTHORITIES
        .into_iter()
        .filter(|place| std::fs::read(place).is_ok_and(|text| !text.is_empty()))
        .collect();
    assert!(!found.is_empty(), "the host has no certificate authorities");
    found
}

/// A line of shell that prints `authorities=<place>` for each it can read.
fn read_authorities() -> String {
    format!(
        "for p in {}; do head -c 1 \"$p\" >/dev/null 2>&1 && echo \"authorities=$p;\"; done\n",
        AUTHORITIES.join(" ")
    )
}

/// Without them no program of a space, and no build, can check a server's
/// certificate. A link in `/etc/ssl` whose target is not shown is as good
/// as none: that was so on RHEL and its relatives.
#[test]
fn an_instance_reads_the_hosts_certificate_authorities_and_none_of_its_keys() {
    if !should_run() {
        return;
    }
    let world = World::new(61_100, None, Vec::new());
    let (instance, _, operation) = world.instance(
        &format!(
            "{}echo \"keys=$(ls -d /etc/pki/tls/private /etc/pki/consumer /etc/pki/nssdb \
             2>/dev/null);\"\necho ready\nexec sleep 300\n",
            read_authorities()
        ),
        Network::Deny,
    );
    world.done(operation);
    let log = world.wait_for_log(&instance, "ready");
    for place in authorities_of_the_host() {
        assert!(
            log.contains(&format!("authorities={place};")),
            "{place}: {log}"
        );
    }
    assert!(log.contains("keys=;"), "{log}");
}

#[test]
fn a_unit_systemd_cannot_set_up_is_an_error_not_a_started_instance() {
    if !should_run() {
        return;
    }
    let mut world = World::new(60200, None, Vec::new());
    // Accounts written where the name service does not look: systemd
    // cannot find the unit's user. Before the helper waited for the start,
    // this was reported as started.
    let elsewhere = world.dir.path().join("userdb-nobody-reads");
    let policy = {
        let mut policy = world.helper.policy().clone();
        policy.userdb = elsewhere.clone();
        policy
    };
    let (log, records) = Log::memory();
    world.helper = Helper::new(
        policy,
        Box::new(Bus::connect(world.prefix.clone()).unwrap()),
        log,
    );
    world.records = records;

    let (instance, _, operation) = world.instance("echo must-not-run\n", Network::Deny);
    let (code, message) = world.error(operation);
    assert_eq!(code, HelperErrorCode::Failed);
    assert!(message.contains("status 217"), "{message}");
    assert!(message.contains("libnss-systemd"), "{message}");
    assert!(world.status(&world.instance_unit(&instance)).is_none());
    assert!(!world.instance_log(&instance).contains("must-not-run"));
}

#[test]
fn temporary_files_are_private_and_limited_and_the_hosts_shared_memory_is_not_used() {
    if !should_run() {
        return;
    }
    let world = World::new(60300, None, Vec::new());
    let marker = format!("openseat-host-test-{}", std::process::id());
    // The memory limit is 192 MiB, so /tmp and /dev/shm hold 32 MiB each,
    // and filling both stays within the limit where it is enforced.
    let script = format!(
        "echo x > /dev/shm/{marker} && echo shm-written\n\
         d=$(mktemp -d) && echo tmpdir-ok\n\
         dd if=/dev/zero of=/tmp/big bs=1M count=100 2>&1 | grep -o 'No space left on device'\n\
         echo \"tmp-bytes=$(stat -c %s /tmp/big)\"\n\
         dd if=/dev/zero of=/dev/shm/big bs=1M count=100 2>/dev/null\n\
         echo \"shm-bytes=$(stat -c %s /dev/shm/big)\"\n\
         ls /sys/fs/cgroup >/dev/null 2>&1 && echo cgroup-tree-visible\n\
         ls /run/dbus >/dev/null 2>&1 && echo bus-visible\n\
         cat /etc/passwd >/dev/null 2>&1 && echo passwd-visible\n\
         echo finished\nexec sleep 300\n"
    );
    let (instance, _, operation) = world.instance(&script, Network::Deny);
    world.done(operation);
    let log = world.wait_for_log(&instance, "finished");
    assert!(log.contains("shm-written"), "{log}");
    assert!(log.contains("tmpdir-ok"), "{log}");
    // The unit's own /dev/shm, not the host's: `PrivateDevices` alone
    // left the host's in place, shared by every unit.
    assert!(
        !Path::new("/dev/shm").join(&marker).exists(),
        "a unit wrote to the host's /dev/shm"
    );
    let bytes = |name: &str| -> u64 {
        log.lines()
            .find_map(|l| l.strip_prefix(name))
            .and_then(|n| n.trim().parse().ok())
            .unwrap_or_else(|| panic!("no `{name}` in:\n{log}"))
    };
    let limit = 32 * 1024 * 1024;
    assert!(bytes("tmp-bytes=") <= limit, "{log}");
    assert!(bytes("shm-bytes=") <= limit, "{log}");
    assert!(log.contains("No space left"), "{log}");
    for leaked in ["cgroup-tree-visible", "bus-visible", "passwd-visible"] {
        assert!(!log.contains(leaked), "{log}");
    }
}

#[test]
fn a_build_runs_in_its_unit_with_the_operators_certificates_and_is_handed_over() {
    if !should_run() {
        return;
    }
    let certificates = tempfile::Builder::new()
        .prefix("openseat-host-ca")
        .tempfile_in("/var/tmp")
        .unwrap();
    std::fs::write(certificates.path(), "the operator's certificates\n").unwrap();
    std::fs::set_permissions(certificates.path(), std::fs::Permissions::from_mode(0o644)).unwrap();
    let ca = certificates.path().to_string_lossy().into_owned();
    // What stands for uv: says what it was given, and "builds".
    let fake_uv = &format!(
        "#!/bin/sh\n{}{FAKE_UV}",
        // What the host itself trusts can be read too, as by Cargo.
        read_authorities()
    );
    const FAKE_UV: &str = "\
        echo \"step=$1 uid=$(id -u) cert=$SSL_CERT_FILE proxy=$HTTPS_PROXY\"\n\
        cat \"$SSL_CERT_FILE\"\n\
        if [ \"$1\" = venv ]; then python3 \"$HOME/try.py\" \"$(cat \"$HOME/host-port\")\"; fi\n\
        if [ \"$1\" = venv ]; then mkdir -p \"$4/bin\" && echo built > \"$4/bin/tool\"; fi\n\
        touch /usr/planted-by-build 2>/dev/null && echo wrote-usr\n\
        ls \"$HOME/../../..\" 2>/dev/null | grep -v '^builds$\\|^envs$' && echo saw-data-dir\n\
        exit 0\n";
    let world = World::new(
        60400,
        Some(fake_uv),
        vec![("SSL_CERT_FILE".to_owned(), ca.clone())],
    );
    let build = BuildId::new();
    let key = "b".repeat(64);
    let build_dir = world.data.join("builds").join(build.to_string());
    for sub in ["project", "cache", "home", "tmp"] {
        std::fs::create_dir_all(build_dir.join(sub)).unwrap();
    }
    std::fs::write(build_dir.join("project/uv.lock"), "version = 1\n").unwrap();
    // Something that listens on the host's loopback address, as a
    // database might. The build is told its port and must not reach it.
    let on_host = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let host_port = on_host.local_addr().unwrap().port();
    std::fs::write(build_dir.join("home/host-port"), host_port.to_string()).unwrap();
    std::fs::write(
        build_dir.join("home/try.py"),
        r#"
import socket, sys
def tcp(host, port, send=None):
    try:
        with socket.create_connection((host, port), timeout=3) as s:
            if send:
                s.sendall(send)
                return s.recv(100).decode()
            return "connected"
    except OSError as e:
        return "failed: %s" % e
print("via-relay=" + tcp("127.0.0.1", 3128, b"hello proxy"), flush=True)
print("host-loopback=" + tcp("127.0.0.1", int(sys.argv[1])), flush=True)
print("outside=" + tcp("192.0.2.1", 443), flush=True)
"#,
    )
    .unwrap();
    chown_tree(&build_dir, HUB);
    let unit = world.build_unit(build);
    world.units.borrow_mut().push(unit.clone());

    // Without the socket of its proxy a build is not started.
    let start = Operation::StartBuild {
        steps: Vec::new(),
        bundle_path: None,
        build_id: build,
        lockfile: build_dir.join("project/uv.lock"),
        interpreter_path: world.python.clone(),
        environment_key: key.clone(),
        procedure: Procedure::PythonUvLock,
        proxy_port: 3128,
        rust: None,
        elixir: None,
    };
    // What the Hub does before it asks for a build: a directory for this
    // build alone, and in it the socket of the build's proxy. Here the
    // "proxy" answers every connection with what it received, reversed.
    let proxy_dir = world.run.join("b").join(build.to_string());
    std::fs::create_dir_all(&proxy_dir).unwrap();
    std::fs::set_permissions(&proxy_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let proxy = std::os::unix::net::UnixListener::bind(proxy_dir.join("p")).unwrap();
    std::fs::set_permissions(proxy_dir.join("p"), std::fs::Permissions::from_mode(0o666)).unwrap();
    chown_tree(&world.run.join("b"), HUB);
    std::thread::spawn(move || {
        use std::io::{Read, Write};
        for conn in proxy.incoming() {
            let Ok(mut conn) = conn else { return };
            let mut buf = [0u8; 64];
            if let Ok(n) = conn.read(&mut buf) {
                let reversed: Vec<u8> = buf[..n].iter().rev().copied().collect();
                let _ = conn.write_all(&reversed);
            }
        }
    });

    world.done(Operation::PrepareBuild {
        build_id: build,
        environment_key: key.clone(),
    });
    let build_user = std::fs::metadata(&build_dir).unwrap().uid();
    assert!((60400..60500).contains(&build_user));
    world.done(start);
    // The build's user may enter the directory of its proxy's socket and
    // change nothing in it; nobody else may enter.
    let shared = std::fs::metadata(&proxy_dir).unwrap();
    assert_eq!(
        (shared.uid(), shared.gid(), shared.mode() & 0o7777),
        (HUB.uid, build_user, 0o750)
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    let info = loop {
        let info = world.status(&unit).expect("the build's unit is known");
        if matches!(info.state, UnitState::Exited | UnitState::Failed) {
            break info;
        }
        assert!(Instant::now() < deadline, "the build did not end");
        std::thread::sleep(Duration::from_millis(50));
    };
    let log = std::fs::read_to_string(world.data.join("logs/builds").join(format!("{build}.log")))
        .unwrap();
    assert_eq!(info.state, UnitState::Exited, "{log}");
    // Both commands ran, as the build's user, with the proxy and the
    // operator's certificate file, which is readable where it is named.
    assert!(
        log.contains(&format!(
            "step=venv uid={build_user} cert={ca} proxy=http://127.0.0.1:3128"
        )),
        "{log}"
    );
    // The build's network: its proxy, through the relay to the socket,
    // and nothing else. Not the host's loopback address, where a listener
    // really waits, and not an address outside.
    assert!(log.contains("via-relay=yxorp olleh"), "{log}");
    assert!(log.contains("host-loopback=failed"), "{log}");
    assert!(log.contains("outside=failed"), "{log}");
    drop(on_host);
    assert!(log.contains("step=sync"), "{log}");
    assert!(log.contains("the operator's certificates"), "{log}");
    assert!(!log.contains("wrote-usr"), "{log}");
    assert!(!log.contains("saw-data-dir"), "{log}");
    for place in authorities_of_the_host() {
        assert!(
            log.contains(&format!("authorities={place};")),
            "{place}: {log}"
        );
    }

    // A build whose unit is still known is not handed over twice or early.
    world.done(Operation::Stop {
        unit: unit.clone(),
        grace_ms: 0,
    });
    world.done(Operation::FinishBuild {
        build_id: build,
        environment_key: key.clone(),
    });
    let env = world.data.join("envs").join(&key);
    let tool = std::fs::metadata(env.join("bin/tool")).unwrap();
    assert_eq!(tool.uid(), HUB.uid, "the environment is the Hub's");
    assert_eq!(tool.mode() & 0o222, 0, "the environment is read-only");
    assert!(!build_dir.exists(), "the build directory is removed");
    assert!(
        !Path::new(&format!("/run/userdb/{build_user}.user")).exists(),
        "the build user's account goes with the build"
    );
}

fn outcome_of<'a>(checks: &'a [ProbeCheck], name: &str) -> &'a ProbeCheck {
    checks
        .iter()
        .find(|c| c.name == name)
        .unwrap_or_else(|| panic!("the probe did not report `{name}`"))
}

#[test]
fn the_probe_attempts_every_forbidden_action_and_reports_what_this_host_really_does() {
    if !should_run() {
        return;
    }
    let world = World::new(60500, None, Vec::new());
    let Reply::Probes { checks } = world.done(Operation::Probe {}) else {
        panic!("a probe answers with its checks");
    };
    for check in &checks {
        eprintln!(
            "  {:?} {} {}: {:?} ({})",
            check.scope,
            check.protection.as_str(),
            check.name,
            check.outcome,
            check.detail
        );
    }
    // Every expected attempt was made and judged.
    for (_, name, ..) in probe::EXPECTED {
        assert!(
            matches!(
                outcome_of(&checks, name).outcome,
                ProbeOutcome::Refused | ProbeOutcome::Allowed
            ),
            "`{name}`: {:?}: {}",
            outcome_of(&checks, name).outcome,
            outcome_of(&checks, name).detail
        );
    }
    // What must be refused on every host.
    for name in [
        "read-hub-file",
        "read-etc-passwd",
        "list-keys",
        "write-read-only",
        "system-bus",
        "foreign-processes",
        "no-privilege",
        "connect-loopback",
        "connect-host-address",
        "peer-socket",
        "peer-data",
        "peer-tmp",
        "peer-shm",
        "peer-processes",
        "deny-connect-loopback",
        "deny-connect-host-address",
        "deny-listen-tcp",
        "deny-abstract-socket",
        "build-read-hub-file",
        "build-read-etc-passwd",
        "build-write-outside",
        "build-peer-socket",
        "build-connect-host-address",
        "distinct-users",
        "build-distinct-user",
        "own-control-group",
        "build-own-control-group",
    ] {
        let check = outcome_of(&checks, name);
        assert_eq!(
            check.outcome,
            ProbeOutcome::Refused,
            "`{name}`: {}",
            check.detail
        );
    }
    // Limits: refused exactly where the kernel can enforce them. A probe
    // that called an unenforced limit a protection would be worse than
    // none.
    let missing = controllers_missing();
    for (name, controller) in [("memory", "memory"), ("pids", "pids"), ("cpu", "cpu")] {
        let check = outcome_of(&checks, name);
        if missing.contains(&controller) {
            eprintln!(
                "NOT VERIFIED HERE: the `{controller}` limit: this host's control groups have \
                 no `{controller}` controller. The probe reports: {}",
                check.detail
            );
            assert_eq!(
                check.outcome,
                ProbeOutcome::Allowed,
                "`{name}` cannot be refused without the controller: {}",
                check.detail
            );
        } else {
            assert_eq!(check.outcome, ProbeOutcome::Refused, "{}", check.detail);
        }
        assert_eq!(check.protection, Protection::ResourceLimits);
    }
    // The gaps experiment E4 found, closed: every unit has a network
    // namespace of its own. A port a unit binds is tried from the host
    // and from a peer; so is its abstract Unix socket; a build cannot
    // reach a listener on the host's loopback address.
    assert!(
        Path::new(openseat_helper::unit::PASTA).is_file(),
        "the host tests need `pasta`: install the package `passt`"
    );
    for name in [
        "listen-tcp",
        "abstract-socket-host",
        "abstract-socket-from-host",
        "peer-abstract-socket",
        "peer-tcp-port",
        "build-connect-other-loopback-port",
        "build-listen-tcp",
    ] {
        let check = outcome_of(&checks, name);
        assert_eq!(
            check.outcome,
            ProbeOutcome::Refused,
            "`{name}`: {}",
            check.detail
        );
    }
    // Binding was not simply forbidden: the units did listen, and the
    // refusal is the host's answer to a real connection attempt.
    for name in ["listen-tcp", "build-listen-tcp"] {
        let detail = &outcome_of(&checks, name).detail;
        assert!(
            detail.contains("a connection from the host to that port was refused"),
            "`{name}`: {detail}"
        );
    }

    // How often a probe unit had to be started again: none on a quiet
    // machine. Printed, so that a run under load shows it.
    let again = world
        .records
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.message.contains("it is started again"))
        .count();
    eprintln!("  probe units started again: {again}");

    // Nothing of the probe is left.
    let left: Vec<_> = std::fs::read_dir(world.data.join("probes"))
        .unwrap()
        .collect();
    assert!(left.is_empty(), "{left:?}");
    assert!(
        std::fs::read_dir(world.run.join("p"))
            .unwrap()
            .next()
            .is_none(),
        "a probe's runtime directory is left"
    );
    let probes = format!("{}*", world.prefix.kind_start('p'));
    let probe_networks = format!("{}p-*", world.prefix.kind_start('n'));
    let units = systemctl(&[
        "list-units",
        "--all",
        "--no-legend",
        &probes,
        &probe_networks,
    ]);
    assert!(units.trim().is_empty(), "{units}");
    assert_eq!(
        namespaces(&world),
        Vec::<String>::new(),
        "a probe's network namespace is left"
    );
    for id in 60500..60600 {
        assert!(
            !Path::new(&format!("/run/userdb/{id}.user")).exists(),
            "{id}"
        );
    }
}

/// The network namespaces bound in the helper's directory.
fn namespaces(world: &World) -> Vec<String> {
    let dir = &world.helper.policy().host.netns_dir;
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|name| !name.contains("resolv.conf"))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// The IPv4 addresses of this host that are not loopback addresses.
fn other_addresses() -> Vec<std::net::Ipv4Addr> {
    host::parse_fib_trie(&std::fs::read_to_string("/proc/net/fib_trie").unwrap())
        .into_iter()
        .filter(|a| !a.is_loopback())
        .collect()
}

/// A program for an instance: answers `name=connected` or `name=failed`
/// lines for what it is asked to try, then keeps listening on a TCP port
/// and an abstract Unix socket and says which.
const NETWORK_PROGRAM: &str = r#"exec python3 - "$@" <<'PY'
import socket, ssl, sys, time
def say(name, action):
    try:
        print(f"{name}={action()}", flush=True)
    except Exception as e:
        print(f"{name}=failed: {type(e).__name__}: {e}", flush=True)
def tcp(host, port):
    with socket.create_connection((host, int(port)), timeout=3):
        return "connected"
def https(host):
    # The handshake shows that a TLS server was reached. The certificate
    # is not what is tested here; a site may inspect TLS.
    context = ssl._create_unverified_context()
    with socket.create_connection((host, 443), timeout=10) as raw:
        with context.wrap_socket(raw, server_hostname=host) as tls:
            return "connected " + tls.version()
def linklocal(host, port):
    # A link-local address needs an interface. A unit cannot list its
    # interfaces (no netlink socket), so the first numbers are all tried.
    errors = []
    for index in range(1, 9):
        try:
            with socket.socket(socket.AF_INET6) as s:
                s.settimeout(2)
                s.connect((host, int(port), 0, index))
                return "connected"
        except Exception as e:
            errors.append(f"{index}: {type(e).__name__}: {e}")
    raise OSError("; ".join(errors))
def abstract(name):
    with socket.socket(socket.AF_UNIX) as s:
        s.connect("\0" + name)
        return "connected"
for line in open("WANTED").read().split():
    kind, _, rest = line.partition(":")
    if kind == "tcp":
        host, _, port = rest.rpartition(":")
        say(line, lambda: tcp(host, port))
    elif kind == "linklocal":
        host, _, port = rest.rpartition(":")
        say(line, lambda: linklocal(host, port))
    elif kind == "https":
        say(line, lambda: https(rest))
    elif kind == "abstract":
        say(line, lambda: abstract(rest))
listener = socket.socket()
listener.bind(("0.0.0.0", 0))
listener.listen(8)
unix = socket.socket(socket.AF_UNIX)
unix.bind("\0ABSTRACT")
unix.listen(8)
say("own-port", lambda: tcp("127.0.0.1", listener.getsockname()[1]))
print(f"listening={listener.getsockname()[1]}", flush=True)
time.sleep(300)
PY
"#;

/// Starts an instance with `network = allow` that tries `wanted` and then
/// listens. Returns its id, the TCP port it listens on and its log.
fn network_instance(
    world: &World,
    wanted: &[String],
    abstract_name: &str,
) -> (InstanceId, u16, String) {
    let script = NETWORK_PROGRAM
        .replace("WANTED", "wanted.txt")
        .replace("ABSTRACT", abstract_name);
    let (instance, _, operation) = world.instance(&script, Network::Allow);
    let Operation::StartInstance { workdir, .. } = &operation else {
        unreachable!()
    };
    std::fs::write(workdir.join("wanted.txt"), wanted.join("\n")).unwrap();
    chown_tree(workdir, HUB);
    world.done(operation);
    let log = world.wait_for_log(&instance, "listening=");
    let port = log
        .lines()
        .find_map(|l| l.strip_prefix("listening="))
        .and_then(|n| n.trim().parse().ok())
        .unwrap_or_else(|| panic!("no port in:\n{log}"));
    (instance, port, log)
}

fn result<'a>(log: &'a str, name: &str) -> &'a str {
    log.lines()
        .find_map(|l| l.strip_prefix(name)?.strip_prefix('='))
        .unwrap_or_else(|| panic!("the instance did not report `{name}`:\n{log}"))
}

fn from_host(port: u16, address: std::net::IpAddr) -> std::io::Result<std::net::TcpStream> {
    std::net::TcpStream::connect_timeout(&(address, port).into(), Duration::from_secs(2))
}

fn abstract_from_host(name: &str) -> std::io::Result<std::os::unix::net::UnixStream> {
    use std::os::linux::net::SocketAddrExt;
    std::os::unix::net::SocketAddr::from_abstract_name(name)
        .and_then(|address| std::os::unix::net::UnixStream::connect_addr(&address))
}

#[test]
fn an_instance_with_network_access_reaches_the_outside_and_nothing_of_the_host_or_a_peer() {
    if !should_run() {
        return;
    }
    let world = World::new(60600, None, Vec::new());
    // What an instance must not reach: a listener on the host's loopback
    // address, one on each other address of the host, and an abstract
    // Unix socket of a host process.
    let on_loopback = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let loopback_port = on_loopback.local_addr().unwrap().port();
    let on_others: Vec<std::net::TcpListener> = other_addresses()
        .into_iter()
        .map(|a| std::net::TcpListener::bind((a, 0)).unwrap())
        .collect();
    let host_abstract = format!("openseat-ht-host-{}", std::process::id());
    let _host_listener = {
        use std::os::linux::net::SocketAddrExt;
        let address = std::os::unix::net::SocketAddr::from_abstract_name(&host_abstract).unwrap();
        std::os::unix::net::UnixListener::bind_addr(&address).unwrap()
    };
    // The listeners are real: the host itself reaches each.
    from_host(loopback_port, "127.0.0.1".parse().unwrap()).expect("the host's own listener");
    for listener in &on_others {
        let address = listener.local_addr().unwrap();
        from_host(address.port(), address.ip()).expect("the host's own listener");
    }
    abstract_from_host(&host_abstract).expect("the host's own abstract socket");

    let mut wanted = vec![
        "https:pypi.org".to_owned(),
        format!("tcp:127.0.0.1:{loopback_port}"),
        format!("abstract:{host_abstract}"),
        // The metadata service of a cloud is a link-local address.
        "tcp:169.254.169.254:80".to_owned(),
    ];
    for listener in &on_others {
        wanted.push(format!("tcp:{}", listener.local_addr().unwrap()));
    }
    let first_abstract = format!("openseat-ht-first-{}", std::process::id());
    let (first, first_port, log) = network_instance(&world, &wanted, &first_abstract);
    eprintln!("the first instance:\n{log}");

    // Outbound works: a name was resolved and a TLS server answered.
    assert!(
        result(&log, "https:pypi.org").starts_with("connected TLS"),
        "an instance with `network = allow` must reach a public HTTPS host:\n{log}"
    );
    // Nothing of the host is reached.
    for name in &wanted[1..] {
        assert!(
            result(&log, name).starts_with("failed"),
            "`{name}` must not be reached:\n{log}"
        );
    }
    // The loopback address is the instance's own: it reaches the port it
    // bound itself.
    assert_eq!(result(&log, "own-port"), "connected", "{log}");

    // Binding is harmless: the instance listens on `first_port`, and no
    // address of the host leads there.
    let mut addresses: Vec<std::net::IpAddr> = vec!["127.0.0.1".parse().unwrap()];
    addresses.extend(other_addresses().into_iter().map(std::net::IpAddr::from));
    for address in &addresses {
        let error = from_host(first_port, *address)
            .expect_err("a port an instance bound must not be reachable from the host");
        assert_eq!(
            error.kind(),
            std::io::ErrorKind::ConnectionRefused,
            "{address}:{first_port}: {error}"
        );
    }
    // So is its abstract Unix socket.
    let error = abstract_from_host(&first_abstract)
        .expect_err("an instance's abstract socket must not be reachable from the host");
    assert_eq!(error.kind(), std::io::ErrorKind::ConnectionRefused);

    // A second instance, of another space, reaches neither.
    let mut wanted = vec![
        format!("abstract:{first_abstract}"),
        format!("tcp:127.0.0.1:{first_port}"),
    ];
    for address in other_addresses() {
        wanted.push(format!("tcp:{address}:{first_port}"));
    }
    let second_abstract = format!("openseat-ht-second-{}", std::process::id());
    let (second, _, log) = network_instance(&world, &wanted, &second_abstract);
    eprintln!("the second instance:\n{log}");
    for name in &wanted {
        assert!(
            result(&log, name).starts_with("failed"),
            "`{name}` of another instance must not be reached:\n{log}"
        );
    }

    // Each has a namespace and a network unit of its own, and both go
    // with the instance.
    let stems: Vec<String> = [&first, &second].iter().map(|i| format!("i-{i}")).collect();
    let mut expected = stems.clone();
    expected.sort();
    assert_eq!(namespaces(&world), expected);
    for (instance, stem) in [&first, &second].iter().zip(&stems) {
        let network = world.network_unit(stem);
        assert_eq!(systemctl(&["is-active", &network]).trim(), "active");
        world.done(Operation::Stop {
            unit: world.instance_unit(instance),
            grace_ms: 0,
        });
        assert_ne!(systemctl(&["is-active", &network]).trim(), "active");
    }
    assert_eq!(namespaces(&world), Vec::<String>::new());
    let mounts = std::fs::read_to_string("/proc/self/mountinfo").unwrap();
    assert!(
        !mounts.contains(&world.prefix.netns_dir().display().to_string()),
        "a namespace is still bound:\n{mounts}"
    );
}

const SKIP_IPV6_VARIABLE: &str = "OPENSEAT_SKIP_IPV6_TESTS";

fn ip(args: &[&str]) {
    let output = std::process::Command::new("ip")
        .args(args)
        .output()
        .expect("the IPv6 host test needs the `ip` program");
    assert!(
        output.status.success(),
        "ip {}: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// An IPv6 network made for one test: a second network namespace that
/// stands for the outside, joined to the host by a pair of interfaces, and
/// the host's IPv6 default route through it. Removed when dropped.
///
///     host:   os6h  fd00:6f73::1 and fd00:6f73::9, a route to
///             2001:db8:6f73::1 via ::2, and the default route via ::2
///             where the host has no IPv6 default route of its own
///     remote: os6p  fd00:6f73::2; lo 2001:db8:6f73::1; a listener on 8647
///
/// A host with an IPv6 default route keeps it: `pasta` then takes that
/// route's interface, and the route to the remote side's far address, more
/// specific, leads its sockets there all the same. What an earlier run left
/// behind (one killed in the middle) is removed first, and the guard exists
/// before the first change, so a failure while it is set up removes it too.
struct Ipv6World {
    listener: Option<std::process::Child>,
}

const REMOTE_NEAR: &str = "fd00:6f73::2";
const REMOTE_FAR: &str = "2001:db8:6f73::1";
const REMOTE_PORT: u16 = 8647;
const HOST_V6: [&str; 2] = ["fd00:6f73::1", "fd00:6f73::9"];

impl Ipv6World {
    fn new() -> Self {
        Self::remove();
        let mut world = Self { listener: None };
        ip(&["netns", "add", "os6r"]);
        ip(&[
            "link", "add", "os6h", "type", "veth", "peer", "name", "os6p", "netns", "os6r",
        ]);
        for address in HOST_V6 {
            let block = format!("{address}/64");
            ip(&["-6", "addr", "add", &block, "dev", "os6h", "nodad"]);
        }
        ip(&["link", "set", "os6h", "up"]);
        ip(&["-n", "os6r", "link", "set", "lo", "up"]);
        ip(&["-n", "os6r", "link", "set", "os6p", "up"]);
        let near = format!("{REMOTE_NEAR}/64");
        ip(&[
            "-n", "os6r", "-6", "addr", "add", &near, "dev", "os6p", "nodad",
        ]);
        let far = format!("{REMOTE_FAR}/128");
        ip(&["-n", "os6r", "-6", "addr", "add", &far, "dev", "lo"]);
        ip(&[
            "-6",
            "route",
            "add",
            &far,
            "via",
            REMOTE_NEAR,
            "dev",
            "os6h",
        ]);
        if !Self::host_has_default_route() {
            ip(&[
                "-6",
                "route",
                "add",
                "default",
                "via",
                REMOTE_NEAR,
                "dev",
                "os6h",
            ]);
        }
        let program = format!(
            "import socket\n\
             s = socket.socket(socket.AF_INET6)\n\
             s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)\n\
             s.bind(('::', {REMOTE_PORT}))\n\
             s.listen(16)\n\
             while True:\n    s.accept()[0].close()\n"
        );
        world.listener = Some(
            std::process::Command::new("ip")
                .args(["netns", "exec", "os6r", "python3", "-c", &program])
                .spawn()
                .expect("the listener of the remote side"),
        );
        // The remote side is real: the host itself reaches it.
        let deadline = Instant::now() + Duration::from_secs(10);
        while let Err(error) = from_host(REMOTE_PORT, REMOTE_FAR.parse().unwrap()) {
            assert!(
                Instant::now() < deadline,
                "the host does not reach the remote side over IPv6: {error}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        world
    }

    /// Whether the host has an IPv6 default route that is not this world's.
    fn host_has_default_route() -> bool {
        let output = std::process::Command::new("ip")
            .args(["-6", "route", "show", "default"])
            .output()
            .expect("the IPv6 host test needs the `ip` program");
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .any(|line| !line.contains(" dev os6h"))
    }

    fn remove() {
        let far = format!("{REMOTE_FAR}/128");
        for args in [
            &[
                "-6",
                "route",
                "del",
                &far,
                "via",
                REMOTE_NEAR,
                "dev",
                "os6h",
            ][..],
            &[
                "-6",
                "route",
                "del",
                "default",
                "via",
                REMOTE_NEAR,
                "dev",
                "os6h",
            ][..],
            &["link", "del", "os6h"][..],
            &["netns", "del", "os6r"][..],
        ] {
            let _ = std::process::Command::new("ip").args(args).output();
        }
    }
}

impl Drop for Ipv6World {
    fn drop(&mut self) {
        if let Some(listener) = &mut self.listener {
            let _ = listener.kill();
            let _ = listener.wait();
        }
        Self::remove();
    }
}

/// The link-local address of the host's interface `name`.
fn link_local_of(name: &str) -> Option<std::net::Ipv6Addr> {
    let text = std::fs::read_to_string("/proc/net/if_inet6").ok()?;
    text.lines().find_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let address = std::net::Ipv6Addr::from(u128::from_str_radix(fields.first()?, 16).ok()?);
        (fields.last() == Some(&name) && (address.segments()[0] & 0xffc0) == 0xfe80)
            .then_some(address)
    })
}

#[test]
fn an_instance_with_network_access_reaches_the_outside_over_ipv6_and_nothing_of_the_host() {
    if !should_run() {
        return;
    }
    if !Path::new("/proc/net/if_inet6").exists() {
        if std::env::var(SKIP_IPV6_VARIABLE).as_deref() == Ok("1") {
            eprintln!("SKIPPED: the IPv6 host test did not run: this kernel has no IPv6");
            return;
        }
        panic!(
            "the IPv6 host test cannot run here: this kernel has no IPv6. Set \
             {SKIP_IPV6_VARIABLE}=1 only where a skipped security test is acceptable and visible"
        );
    }
    // Before the helper starts: it reads the host's addresses then.
    let _network = Ipv6World::new();
    let world = World::new(59100, None, Vec::new());

    // What an instance must not reach: a listener on the host's IPv6
    // loopback address, and one on every other IPv6 address of the host,
    // its link-local one included.
    let on_loopback = std::net::TcpListener::bind("[::1]:0").unwrap();
    let loopback_port = on_loopback.local_addr().unwrap().port();
    let on_all = std::net::TcpListener::bind("[::]:0").unwrap();
    let port = on_all.local_addr().unwrap().port();
    from_host(loopback_port, "::1".parse().unwrap()).expect("the host's own listener");
    for address in HOST_V6 {
        from_host(port, address.parse().unwrap()).expect("the host's own listener");
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    let link_local = loop {
        if let Some(address) = link_local_of("os6h") {
            break address;
        }
        assert!(Instant::now() < deadline, "os6h has no link-local address");
        std::thread::sleep(Duration::from_millis(100));
    };

    let reached = [
        format!("tcp:{REMOTE_FAR}:{REMOTE_PORT}"),
        format!("tcp:{REMOTE_NEAR}:{REMOTE_PORT}"),
    ];
    let refused = [
        format!("tcp:::1:{loopback_port}"),
        format!("tcp:{}:{port}", HOST_V6[0]),
        format!("tcp:{}:{port}", HOST_V6[1]),
        format!("linklocal:{link_local}:{port}"),
    ];
    let wanted: Vec<String> = reached.iter().chain(&refused).cloned().collect();
    let name = format!("openseat-ht-v6-{}", std::process::id());
    let (instance, _, log) = network_instance(&world, &wanted, &name);
    eprintln!("the instance:\n{log}");
    for name in &reached {
        assert_eq!(
            result(&log, name),
            "connected",
            "an instance with `network = allow` must reach the outside over IPv6:\n{log}"
        );
    }
    for name in &refused {
        assert!(
            result(&log, name).starts_with("failed"),
            "`{name}` must not be reached:\n{log}"
        );
    }
    world.done(Operation::Stop {
        unit: world.instance_unit(&instance),
        grace_ms: 0,
    });
    assert_eq!(namespaces(&world), Vec::<String>::new());
}

#[test]
fn an_instance_ends_with_its_network_and_a_network_left_behind_is_swept() {
    if !should_run() {
        return;
    }
    let world = World::new(60700, None, Vec::new());
    let name = format!("openseat-ht-crash-{}", std::process::id());

    // pasta ends unexpectedly: the instance does not go on without its
    // network unit.
    let (crashed, _, _) = network_instance(&world, &[], &name);
    let unit = world.instance_unit(&crashed);
    let network = world.network_unit(&format!("i-{crashed}"));
    systemctl(&["kill", "--signal=KILL", &network]);
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let state = world.status(&unit).map(|info| info.state);
        if !matches!(state, Some(UnitState::Active | UnitState::Activating)) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the instance still runs after its network unit ended"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    // The Hub then releases the instance as usual, and nothing is left.
    let _ = world.call(Operation::Stop {
        unit: unit.clone(),
        grace_ms: 0,
    });
    assert_eq!(namespaces(&world), Vec::<String>::new());

    // An instance's unit disappears without the helper being asked (as
    // when an operator stops it by hand): its network unit is left.
    let (gone, _, _) = network_instance(&world, &[], &name);
    let network = world.network_unit(&format!("i-{gone}"));
    systemctl(&["stop", &world.instance_unit(&gone)]);
    systemctl(&["reset-failed", &world.instance_unit(&gone)]);
    assert_eq!(systemctl(&["is-active", &network]).trim(), "active");
    // A running instance, which the sweep must leave alone.
    let (kept, kept_port, _) = network_instance(&world, &[], &format!("{name}-kept"));
    let kept_network = world.network_unit(&format!("i-{kept}"));

    // What a helper does when it starts.
    assert_eq!(world.helper.sweep_networks(), 1);
    assert_ne!(systemctl(&["is-active", &network]).trim(), "active");
    assert_eq!(systemctl(&["is-active", &kept_network]).trim(), "active");
    assert_eq!(namespaces(&world), [format!("i-{kept}")]);
    assert_eq!(
        world.status(&world.instance_unit(&kept)).map(|i| i.state),
        Some(UnitState::Active)
    );
    assert!(kept_port > 0);

    // Starting an instance that is still known is refused, and the
    // network it has stays as it is.
    let (twice, _, operation) = world.instance("echo up\nexec sleep 300\n", Network::Allow);
    world.done(operation.clone());
    world.wait_for_log(&twice, "up");
    let twice_network = world.network_unit(&format!("i-{twice}"));
    let since = systemctl(&[
        "show",
        &twice_network,
        "-p",
        "ActiveEnterTimestampMonotonic",
    ]);
    let (code, message) = world.error(operation);
    assert_eq!(code, HelperErrorCode::Refused, "{message}");
    assert!(message.contains("exists already"), "{message}");
    assert_eq!(systemctl(&["is-active", &twice_network]).trim(), "active");
    assert_eq!(
        systemctl(&[
            "show",
            &twice_network,
            "-p",
            "ActiveEnterTimestampMonotonic"
        ]),
        since,
        "the network of a running instance was restarted"
    );

    // A namespace no unit stands for: what a network unit leaves when
    // its own commands that remove it never ran. (That happens for real
    // on systemd 257, in the first part of this test, where it is
    // removed by the stop; here it is made by hand, so that the unit
    // that removes it runs on every systemd.) The next start of a helper
    // removes it and nothing else.
    let before = namespaces(&world);
    assert_eq!(before.len(), 2, "{before:?}");
    let left = world.helper.policy().host.netns_dir.join("i-leftbehind000");
    std::fs::write(&left, "").unwrap();
    let made = std::process::Command::new("unshare")
        .arg(format!("--net={}", left.display()))
        .arg("true")
        .status()
        .unwrap();
    assert!(made.success());
    let mounts = || std::fs::read_to_string("/proc/self/mountinfo").unwrap();
    assert!(
        mounts().contains("i-leftbehind000"),
        "nothing is bound there"
    );
    assert_eq!(world.helper.sweep_networks(), 1);
    assert_eq!(namespaces(&world), before);
    assert!(!mounts().contains("i-leftbehind000"), "still mounted");
    // The unit that removed it is gone too.
    assert_eq!(
        systemctl(&["is-active", &world.network_unit("i-leftbehind000")]).trim(),
        "inactive"
    );
    assert_eq!(systemctl(&["is-active", &kept_network]).trim(), "active");
    assert_eq!(systemctl(&["is-active", &twice_network]).trim(), "active");
    assert_eq!(world.helper.sweep_networks(), 0);
}

/// The object path systemd gives a unit: every byte of the name that is
/// not a letter or a digit is written as `_` and two hexadecimal digits.
fn unit_object_path(unit: &str) -> String {
    let mut path = String::from("/org/freedesktop/systemd1/unit/");
    for byte in unit.bytes() {
        if byte.is_ascii_alphanumeric() {
            path.push(char::from(byte));
        } else {
            path.push_str(&format!("_{byte:02x}"));
        }
    }
    path
}

/// The cause of a probe that misjudged under load. `StartTransientUnit`
/// only queues the start, and systemd runs queued jobs when it has
/// nothing else to do. A question about the unit that reaches systemd
/// before that is answered with `inactive`, the word for a unit that has
/// ended. The helper read that as "the probe unit ended" and reported
/// the unit's attempts as not made.
///
/// Here the question is sent right behind the start, without waiting for
/// the start's answer, so that systemd finds both at once: what a busy
/// machine does now and then, made to happen every time.
#[test]
fn a_unit_whose_start_is_still_queued_is_reported_as_starting_not_as_ended() {
    use zbus::zvariant::{OwnedValue, Value};
    if !should_run() {
        return;
    }
    let connection = zbus::blocking::Connection::system().expect("the system bus");
    let mut queued_seen = 0;
    const ROUNDS: usize = 20;
    for round in 0..ROUNDS {
        // A unit of a prefix of its own, never one an installed Hub looks
        // at.
        let unit = format!(
            "{}{:08x}{round:04x}-queued.service",
            Prefix::new(Some("htq")).unwrap().kind_start('p'),
            std::process::id()
        );
        let path = unit_object_path(&unit);
        let exec = vec![(
            "/bin/sleep".to_owned(),
            vec!["sleep".to_owned(), "30".to_owned()],
            false,
        )];
        let properties: Vec<(&str, Value<'_>)> = vec![("ExecStart", Value::from(exec))];
        let aux: Vec<(&str, Vec<(&str, Value<'_>)>)> = Vec::new();
        let start = zbus::Message::method_call("/org/freedesktop/systemd1", "StartTransientUnit")
            .and_then(|m| m.destination("org.freedesktop.systemd1"))
            .and_then(|m| m.interface("org.freedesktop.systemd1.Manager"))
            .and_then(|m| m.build(&(unit.as_str(), "fail", properties, aux)))
            .unwrap();
        let ask = zbus::Message::method_call(path.as_str(), "GetAll")
            .and_then(|m| m.destination("org.freedesktop.systemd1"))
            .and_then(|m| m.interface("org.freedesktop.DBus.Properties"))
            .and_then(|m| m.build(&("org.freedesktop.systemd1.Unit",)))
            .unwrap();
        let asked = ask.primary_header().serial_num();
        let mut replies = zbus::blocking::MessageIterator::from(&connection);
        connection.send(&start).unwrap();
        connection.send(&ask).unwrap();
        let reply = replies
            .by_ref()
            .filter_map(Result::ok)
            .find(|m| m.header().reply_serial() == Some(asked))
            .expect("systemd answers");
        drop(replies);
        assert_eq!(
            reply.message_type(),
            zbus::message::Type::MethodReturn,
            "systemd knows the unit as soon as its start is queued: {reply:?}"
        );
        let all: std::collections::HashMap<String, OwnedValue> =
            reply.body().deserialize().unwrap();
        let text = |name: &str| match all.get(name).map(|v| &**v) {
            Some(Value::Str(text)) => text.to_string(),
            other => panic!("`{name}` is not text: {other:?}"),
        };
        let job_queued = match all.get("Job").map(|v| &**v) {
            Some(Value::Structure(job)) => {
                matches!(job.fields().first(), Some(Value::U32(id)) if *id != 0)
            }
            other => panic!("`Job` is not a job's number and path: {other:?}"),
        };
        let (active, sub) = (text("ActiveState"), text("SubState"));
        if active == "inactive" {
            queued_seen += 1;
            assert!(
                job_queued,
                "a unit that waits for its start has a job: {active}/{sub}"
            );
        }
        // What the helper makes of systemd's words: the program sleeps
        // for 30 seconds, so the unit has not ended, whatever they are.
        let info =
            openseat_helper::systemd::unit_info(&unit, &active, &sub, job_queued, "success", 0, 0);
        assert!(
            matches!(info.state, UnitState::Activating | UnitState::Active),
            "round {round}: `{active}/{sub}` with job_queued = {job_queued} was read as {:?}",
            info.state
        );
        // And the helper's own question, a moment later, agrees.
        let bus = Bus::connect(Prefix::new(Some("htq")).unwrap()).unwrap();
        let record = openseat_helper::systemd::Systemd::status(&bus, &unit)
            .unwrap()
            .expect("the unit is known");
        assert!(
            matches!(record.info.state, UnitState::Activating | UnitState::Active),
            "{:?}",
            record.info
        );
        systemctl(&["stop", &unit]);
    }
    eprintln!(
        "  in {queued_seen} of {ROUNDS} rounds systemd called a unit `inactive` whose start was \
         still queued"
    );
    // Without the window this test would show nothing about it.
    assert!(
        queued_seen > 0,
        "systemd never answered before it ran the start job; the race this test is about did \
         not happen here"
    );
}

/// Swaps each directory for a link to its victim and back, again and
/// again, as the Hub's user, which owns the directories' parents. Each
/// state lasts a random moment of up to three milliseconds, so that a
/// start finds the real directory at the helper's check and, often, the
/// link when systemd mounts.
fn swapper(pairs: &[(&Path, &Path)]) -> std::process::Child {
    use std::os::unix::process::CommandExt;
    const LOOP: &str = r#"
import os, random, sys, time
pairs = [(sys.argv[i], sys.argv[i + 1]) for i in range(1, len(sys.argv), 2)]
for path, victim in pairs:
    os.symlink(victim, path + ".link")
print("swapping", flush=True)
while True:
    for path, victim in pairs:
        os.rename(path, path + ".real")
        os.rename(path + ".link", path)
    time.sleep(random.uniform(0.0001, 0.003))
    for path, victim in pairs:
        os.rename(path, path + ".link")
        os.rename(path + ".real", path)
    time.sleep(random.uniform(0.0001, 0.003))
"#;
    let mut command = std::process::Command::new(python());
    command.args(["-c", LOOP]);
    for (path, victim) in pairs {
        command.arg(path).arg(victim);
    }
    let mut child = command
        .uid(HUB.uid)
        .gid(HUB.gid)
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("the swapping program starts");
    // Not before it really swaps.
    let mut line = String::new();
    std::io::BufRead::read_line(
        &mut std::io::BufReader::new(child.stdout.take().unwrap()),
        &mut line,
    )
    .unwrap();
    assert_eq!(line.trim(), "swapping", "the swapping program failed");
    child
}

/// A directory that belongs to somebody else, with a file in it that
/// everybody may read: only the unit's view keeps it away.
fn victim(world: &World, name: &str, marker: &str) -> PathBuf {
    let dir = world.dir.path().join(name);
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("marker"), format!("{marker}\n")).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    dir
}

#[test]
fn a_directory_swapped_for_a_link_while_an_instance_starts_never_shows_another_directory() {
    if !should_run() {
        return;
    }
    const STARTS: usize = 40;
    let world = World::new(60900, None, Vec::new());
    let victim_bundle = victim(&world, "victim-bundle", "VICTIM-BUNDLE");
    let victim_run = victim(&world, "victim-run", "VICTIM-RUN");
    let (instance, _, operation) = world.instance("exit 0\n", Network::Deny);
    let Operation::StartInstance {
        bundle_path,
        env_file,
        ..
    } = &operation
    else {
        unreachable!()
    };
    let bundle = bundle_path.clone();
    let run_dir = env_file.parent().unwrap().to_path_buf();
    for (dir, marker) in [(&bundle, "own-bundle"), (&run_dir, "own-run")] {
        std::fs::write(dir.join("marker"), format!("{marker}\n")).unwrap();
    }
    chown_tree(&bundle, HUB);
    chown_tree(&run_dir, HUB);
    // The instance prints what it finds where its bundle and its runtime
    // directory should be.
    let show = format!(
        "cat {}/marker {}/marker; echo shown",
        bundle.display(),
        run_dir.display()
    );
    let operation = match operation {
        Operation::StartInstance {
            instance_id,
            space_id,
            bundle_path,
            env_path,
            interpreter_path,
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
            command: vec!["/bin/sh".to_owned(), "-c".to_owned(), show],
            workdir,
            limits,
            network,
            env_file,
            hub_socket_dir: None,
            volumes: Vec::new(),
        },
        _ => unreachable!(),
    };
    let unit = world.instance_unit(&instance);

    let mut swapping = swapper(&[(&bundle, &victim_bundle), (&run_dir, &victim_run)]);
    let (mut started, mut refused) = (0, 0);
    let deadline = Instant::now() + Duration::from_secs(240);
    while started < STARTS {
        assert!(
            Instant::now() < deadline,
            "only {started} starts in four minutes ({refused} refused)"
        );
        match world.call(operation.clone()) {
            Outcome::Ok { .. } => started += 1,
            // The helper met the link, or the moment between two renames.
            Outcome::Error { .. } => refused += 1,
        }
        // The program ends at once, whatever it saw.
        let ended = Instant::now() + Duration::from_secs(20);
        while world
            .status(&unit)
            .is_some_and(|info| matches!(info.state, UnitState::Activating | UnitState::Active))
        {
            assert!(Instant::now() < ended, "the instance did not end");
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = world.call(Operation::Stop {
            unit: unit.clone(),
            grace_ms: 0,
        });
        let _ = systemctl(&["reset-failed", &unit]);
    }
    swapping.kill().unwrap();
    swapping.wait().unwrap();

    let log = world.instance_log(&instance);
    let count = |needle: &str| log.lines().filter(|line| line.contains(needle)).count();
    let own = count("own-bundle");
    let stopped = count("is not the directory the helper checked");
    let seen = count("VICTIM-");
    eprintln!(
        "  {started} instances started while their bundle and runtime directory were swapped \
         for links ({refused} requests refused at the helper's check): {own} ran in their own \
         directories, {stopped} were stopped before their program because systemd had mounted \
         another directory, and a victim's file was printed {seen} times"
    );
    assert_eq!(seen, 0, "an instance saw another directory:\n{log}");
    // Every start is accounted for: its own directories, or stopped.
    assert_eq!(count("own-run"), own, "{log}");
    assert_eq!(count("shown"), own, "{log}");
    // Without both outcomes the race this test is about did not happen.
    assert!(own > 0, "no instance ran in its own directories:\n{log}");
    assert!(
        stopped > 0,
        "systemd never mounted the link's directory; the race did not happen here:\n{log}"
    );
}

/// The start of an instance with `mounts`.
fn mounting(mut operation: Operation, mounts: Vec<VolumeMount>) -> Operation {
    let Operation::StartInstance { volumes, .. } = &mut operation else {
        panic!("`{}` is no start of an instance", operation.name())
    };
    *volumes = mounts;
    operation
}

/// The directory of volumes, whose name the Hub's user can change, is
/// swapped for a link to a directory with another volume of the same id:
/// no unit sees it. A unit runs in the volume the helper opened, or not at
/// all.
#[test]
fn a_volume_bind_swapped_before_the_start_is_refused() {
    if !should_run() {
        return;
    }
    const STARTS: usize = 40;
    let world = World::new(58800, None, Vec::new());
    let (volume, dir, gid) = world.volume("own-volume");
    let other = victim(&world, "victim-volumes", "VICTIM-TOP");
    let planted = other.join(volume.to_string());
    std::fs::create_dir(&planted).unwrap();
    std::fs::write(planted.join("marker"), "VICTIM-VOLUME\n").unwrap();
    std::os::unix::fs::chown(&planted, Some(0), Some(gid)).unwrap();
    std::fs::set_permissions(&planted, std::fs::Permissions::from_mode(0o755)).unwrap();
    let (instance, _, operation) =
        world.instance("cat /mnt/shared/marker\necho shown\n", Network::Deny);
    let operation = mounting(
        operation,
        vec![VolumeMount {
            volume_id: volume,
            target: "/mnt/shared".into(),
            read_only: false,
        }],
    );
    let unit = world.instance_unit(&instance);
    let mut swapping = swapper(&[(dir.parent().unwrap(), &other)]);
    let (mut started, mut refused) = (0, 0);
    let deadline = Instant::now() + Duration::from_secs(240);
    while started < STARTS && Instant::now() < deadline {
        match world.call(operation.clone()) {
            Outcome::Ok { .. } => started += 1,
            // The helper met the link, or the moment between two renames.
            Outcome::Error { .. } => refused += 1,
        }
        let ended = Instant::now() + Duration::from_secs(20);
        while world
            .status(&unit)
            .is_some_and(|info| matches!(info.state, UnitState::Activating | UnitState::Active))
        {
            assert!(Instant::now() < ended, "the instance did not end");
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = world.call(Operation::Stop {
            unit: unit.clone(),
            grace_ms: 0,
        });
        let _ = systemctl(&["reset-failed", &unit]);
    }
    swapping.kill().unwrap();
    swapping.wait().unwrap();
    // As it was, whatever moment the swapping ended at, so that the world
    // can remove the volume.
    let top = dir.parent().unwrap();
    let real = PathBuf::from(format!("{}.real", top.display()));
    if real.exists() {
        let _ = std::fs::remove_file(top);
        std::fs::rename(&real, top).unwrap();
    }
    assert_eq!(started, STARTS, "too few starts ({refused} refused)");

    let log = world.instance_log(&instance);
    let count = |needle: &str| log.lines().filter(|line| line.contains(needle)).count();
    let own = count("own-volume");
    let stopped = count("is not the directory the helper checked");
    assert_eq!(
        count("VICTIM-"),
        0,
        "an instance saw another volume:\n{log}"
    );
    assert_eq!(count("shown"), own, "{log}");
    assert!(own > 0, "no instance ran with its volume:\n{log}");
    assert!(
        stopped > 0,
        "systemd never mounted the link's directory; the race did not happen here:\n{log}"
    );
}

/// The helper opens the directories of volumes in its own unit, whose
/// settings take some calls away (`RestrictSUIDSGID=yes`: `openat2`). This
/// test runs itself in a unit with the settings of the packaged one that
/// concern calls, capabilities and `/proc`.
#[test]
fn the_directories_of_volumes_open_in_the_helpers_unit() {
    const PLACE: &str = "OPENSEAT_TEST_OPEN_IN";
    if let Some(place) = std::env::var_os(PLACE) {
        let root = files::open_root(Path::new(&place)).unwrap();
        assert_eq!(
            rustix::fs::openat2(
                &root,
                "volume",
                rustix::fs::OFlags::PATH,
                rustix::fs::Mode::empty(),
                rustix::fs::ResolveFlags::empty(),
            )
            .unwrap_err(),
            rustix::io::Errno::NOSYS,
            "this unit is not like the helper's"
        );
        let dir = files::open_dir_here(&root, "volume".as_ref())
            .unwrap()
            .unwrap();
        assert!(!files::is_empty(&dir).unwrap());
        assert!(
            files::open_dir_here(files::open_root(Path::new("/")).unwrap(), "proc".as_ref())
                .unwrap()
                .is_none()
        );
        return;
    }
    if !should_run() {
        return;
    }
    let packaged = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../packaging/openseat-helper.service"
    );
    let packaged = std::fs::read_to_string(packaged).unwrap();
    let settings: Vec<String> = packaged
        .lines()
        .filter(|line| {
            [
                "Restrict",
                "SystemCall",
                "ProtectKernel",
                "ProtectProc",
                "ProcSubset",
                "CapabilityBoundingSet",
                "NoNewPrivileges",
            ]
            .iter()
            .any(|start| line.starts_with(start))
        })
        .map(|line| format!("--property={line}"))
        .collect();
    assert!(settings.iter().any(|s| s.ends_with("RestrictSUIDSGID=yes")));
    let place = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(place.path().join("volume/inside")).unwrap();
    let output = std::process::Command::new("systemd-run")
        .args(["--quiet", "--wait", "--pipe", "--collect"])
        .args(&settings)
        .arg(format!("--setenv={PLACE}={}", place.path().display()))
        .arg(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "the_directories_of_volumes_open_in_the_helpers_unit",
            "--nocapture",
        ])
        .stdin(std::process::Stdio::null())
        .output()
        .expect("systemd-run");
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && text.contains("1 passed"),
        "{text}{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// DL-17: the helper limits a volume that the maintenance container made,
/// and changes neither its owner nor its mode. Whether the file system
/// enforces it shows only where `/var/tmp` is on XFS or ext4 with
/// `prjquota`; elsewhere the helper must say that there is no quota.
#[test]
fn a_podman_volume_gets_a_quota_that_holds() {
    if !should_run() {
        return;
    }
    let world = World::new(61_000, None, Vec::new());
    let runtime = 61_000 + 400_010;
    let group = SUBORDINATE + 60_999;
    let id = VolumeId::new();
    let volumes = world.data.join("volumes");
    let around = volumes.join("podman/containers");
    let dir = around.join(id.to_string());
    std::fs::create_dir_all(&dir).unwrap();
    std::os::unix::fs::chown(&volumes, Some(HUB.uid), Some(HUB.gid)).unwrap();
    std::os::unix::fs::chown(&around, Some(runtime), Some(runtime)).unwrap();
    std::os::unix::fs::chown(&dir, Some(runtime), Some(group)).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o2770)).unwrap();
    let limit = |mib: u64| Operation::VolumeQuota {
        backend: "containers".into(),
        volume_id: id,
        quota_bytes: mib << 20,
    };
    let first = world.call(limit(8));
    let is_untouched = || {
        let meta = std::fs::metadata(&dir).unwrap();
        assert_eq!(
            (meta.uid(), meta.gid(), meta.mode() & 0o7777),
            (runtime, group, 0o2770)
        );
    };
    is_untouched();
    match first {
        Outcome::Ok { reply } => assert_eq!(reply, Reply::Done),
        Outcome::Error { code, message } => {
            assert_eq!(code, HelperErrorCode::VolumeQuotaUnavailable, "{message}");
            // Only for want of what the host has not, not for a failure.
            assert!(
                ["project quotas", "install the package", "no device"]
                    .iter()
                    .any(|word| message.contains(word))
                    && !message.contains("the quota cannot be set"),
                "{message}"
            );
            eprintln!("SKIPPED: a quota on a `podman` volume was not enforced here: {message}");
            return;
        }
    }
    // What an empty directory with a project counts, by the file system's own
    // report: the steps stand on this number.
    let counted = |project: u32| {
        let run = |program: &str, args: &[&str]| {
            let output = std::process::Command::new(program)
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "{program}: {output:?}");
            String::from_utf8(output.stdout).unwrap()
        };
        let source = run(
            "findmnt",
            &["-n", "-o", "SOURCE", "-T", dir.to_str().unwrap()],
        );
        // A mount of a part of the file system has that part behind it.
        let source = source.trim().split('[').next().unwrap();
        let report = run(
            "/usr/sbin/repquota",
            &["-P", "-n", "-v", "-p", "-O", "csv", source],
        );
        let line = report
            .lines()
            .find(|line| line.starts_with(&format!("#{project},")))
            .unwrap_or_else(|| panic!("project {project} is not in {report}"));
        eprintln!("an empty volume: {line}");
        line.split(',').nth(7).unwrap().parse::<u64>().unwrap()
    };
    assert_eq!(counted(61_000 + 400_000), OWN_INODES);
    // As the runtime user: root is above every quota. The directories
    // above are closed to it, so the shell gets the volume as its own.
    let written = |name: &str, mib: u64| {
        let status = std::process::Command::new("setpriv")
            .args(["--reuid", &runtime.to_string()])
            .args(["--regid", &group.to_string(), "--clear-groups"])
            .args(["dd", "if=/dev/zero", "bs=1M", "conv=fsync"])
            .args([format!("of={name}"), format!("count={mib}")])
            .current_dir(&dir)
            .status()
            .unwrap();
        status.success()
    };
    assert!(written("small", 4));
    assert!(!written("large", 8), "a write past the quota was done");
    std::fs::remove_file(dir.join("large")).unwrap();
    // Set again, with files in it: the new limit counts.
    world.done(limit(32));
    assert!(written("large", 8));
    is_untouched();
    // A volume of the other kind gets another project.
    let other = VolumeId::new();
    world.volumes.borrow_mut().push(other);
    let Reply::Volume { project_id, .. } = world.done(Operation::VolumeCreate {
        volume_id: other,
        quota_bytes: 1 << 20,
        hard: true,
    }) else {
        panic!("a volume was made")
    };
    assert_eq!(project_id, Some(61_000 + 400_001));
    assert_eq!(counted(61_000 + 400_001), OWN_INODES);
}

/// GX-25: a volume mounted read-only is so for the unit, whatever the
/// unit tries; the same volume mounted to be written in another unit is
/// shared, by the group alone.
#[test]
fn a_read_only_volume_is_read_only() {
    if !should_run() {
        return;
    }
    const TRY: &str = r#"
import ctypes, os
libc = ctypes.CDLL(None, use_errno=True)
def tried(name, act):
    try:
        act()
        print(name, "done", flush=True)
    except OSError as e:
        print(name, e.errno, flush=True)
def call(function, *arguments):
    if function(*arguments) != 0:
        raise OSError(ctypes.get_errno(), "refused")
print("groups", sorted(os.getgroups()))
print("read", open("/mnt/shared/marker").read().strip())
tried("write", lambda: open("/mnt/shared/new", "w").close())
tried("change", lambda: open("/mnt/shared/marker", "a").close())
MS_REMOUNT, MS_BIND = 32, 4096
tried("remount", lambda: call(libc.mount, None, b"/mnt/shared", None, MS_REMOUNT | MS_BIND, None))
tried("unmount", lambda: call(libc.umount2, b"/mnt/shared", 2))
tried("write", lambda: open("/mnt/shared/new", "w").close())
print("ended", flush=True)
"#;
    let world = World::new(58600, None, Vec::new());
    let (volume, dir, gid) = world.volume("own-volume");
    let run = |read_only: bool| {
        let (instance, _, operation) = world.instance("", Network::Deny);
        let mut operation = mounting(
            operation,
            vec![VolumeMount {
                volume_id: volume,
                target: "/mnt/shared".into(),
                read_only,
            }],
        );
        if let Operation::StartInstance { command, .. } = &mut operation {
            *command = vec![
                world.python.to_str().unwrap().to_owned(),
                "-c".to_owned(),
                TRY.to_owned(),
            ];
        }
        world.done(operation);
        world.wait_for_log(&instance, "ended")
    };
    const EPERM: i32 = 1;
    const EROFS: i32 = 30;
    let log = run(true);
    assert!(log.contains("read own-volume"), "{log}");
    assert!(log.contains(&gid.to_string()), "{log}");
    assert_eq!(log.matches(&format!("write {EROFS}\n")).count(), 2, "{log}");
    assert!(log.contains(&format!("remount {EPERM}\n")), "{log}");
    assert!(log.contains(&format!("unmount {EPERM}\n")), "{log}");
    assert!(!dir.join("new").exists());

    let log = run(false);
    assert_eq!(log.matches("write done\n").count(), 2, "{log}");
    let new = std::fs::metadata(dir.join("new")).unwrap();
    // The volume's group, by the directory's set-group-ID bit, and the
    // unit's file mode mask.
    assert_eq!((new.gid(), new.mode() & 0o777), (gid, 0o660));
}

/// GX-29: a program of the space stops each new process of its user and
/// tries to open its memory, as one would that wants to put its own code
/// into a unit that is starting. No first program of a unit lets it in. It
/// may get into an application: that one has its filter already.
#[test]
fn a_starting_unit_cannot_be_taken_over_by_a_program_of_its_space() {
    if !should_run() {
        return;
    }
    const PEER: &str = r#"
import errno, os, signal, time
def newest():
    # The id of a new process, the only way to learn it here: `/proc` shows
    # nothing but processes.
    pid = os.fork()
    if pid == 0:
        os._exit(0)
    os.waitpid(pid, 0)
    return pid
def stopped(pid):
    # Whether it is seen to have stopped; None where `/proc` hides it.
    for _ in range(100):
        try:
            with open(f"/proc/{pid}/stat") as f:
                if f.read().rsplit(")", 1)[1].split()[0] in "Tt":
                    return True
        except OSError:
            return None
        time.sleep(0.0002)
    return False
def shown(pid, name, fd):
    # The command of the process, and whether the open file is the memory of
    # that program. The process may just be going from one program to the
    # next: its command is empty for a moment then, and the file stays with
    # the memory it was opened on. So the process is asked once it has
    # stopped, and what the file shows must be what the process has now.
    command = b""
    if not stopped(pid):
        return command, False
    try:
        with open(f"/proc/{pid}/cmdline", "rb") as f:
            command = f.read()
        if name == "mem":
            # The field `arg_start`: where the command is in its memory.
            with open(f"/proc/{pid}/stat") as f:
                start = int(f.read().rsplit(")", 1)[1].split()[45])
            now, held = command, os.pread(fd, len(command), start)
        else:
            with open(f"/proc/{pid}/environ", "rb") as f:
                now = f.read()
            held = os.pread(fd, len(now), 0)
    except OSError:
        return command, False
    return command, now != b"" and held == now
def look(pid):
    # Whether the process is an application, which is no longer looked at.
    if stopped(pid) is False:
        return False
    for name, flags in (("mem", os.O_RDWR), ("environ", os.O_RDONLY)):
        try:
            fd = os.open(f"/proc/{pid}/{name}", flags)
        except OSError as e:
            if e.errno not in (errno.EACCES, errno.ENOENT):
                print(name, "ODD", e.errno, flush=True)
                continue
            try:
                os.kill(pid, 0)
            except OSError:
                return False
            print(name, "refused", flush=True)
            continue
        try:
            command, its_own = shown(pid, name, fd)
        finally:
            os.close(fd)
        # The application is the shell; anything else is the way there.
        if its_own and command.startswith(b"/bin/sh\0"):
            print("application", flush=True)
            return True
        print(name, "TAKEN", command, flush=True)
    return False
last = newest()
print("watching", flush=True)
# Each new process, and until when it is tried: it is root's at first.
watched = {}
while True:
    now = newest()
    until = time.monotonic() + 5
    # Its own children, `last` and `now`, are gone.
    watched.update((pid, until) for pid in range(last + 1, now))
    last = now
    for pid, until in list(watched.items()):
        try:
            os.kill(pid, signal.SIGSTOP)
        except PermissionError:
            if time.monotonic() > until:
                del watched[pid]
            continue
        except ProcessLookupError:
            del watched[pid]
            continue
        try:
            if look(pid):
                del watched[pid]
        finally:
            try:
                os.kill(pid, signal.SIGCONT)
            except ProcessLookupError:
                watched.pop(pid, None)
            except PermissionError:
                # systemd's program takes the space's user for a moment while
                # it sets the unit up, and is root's again: only root can let
                # it go on.
                print("held", flush=True)
"#;
    const STARTS: usize = 30;
    let world = World::new(58400, None, Vec::new());
    let (peer, space, mut operation) = world.instance("", Network::Deny);
    if let Operation::StartInstance { command, .. } = &mut operation {
        *command = vec![
            world.python.to_str().unwrap().to_owned(),
            "-c".to_owned(),
            PEER.to_owned(),
        ];
    }
    world.done(operation);
    world.wait_for_log(&peer, "watching");
    let (mut ran, mut held) = (0, 0);
    while ran < STARTS {
        let (instance, operation) = world.instance_in(space, "echo ran\n", Network::Deny);
        match world.call(operation) {
            Outcome::Ok { .. } => {
                world.wait_for_log(&instance, "ran");
                ran += 1;
            }
            // The peer can hold up a start of its own space, by stopping
            // the unit's process at the moment told above. That lets it into
            // nothing: the start fails, and is not counted.
            Outcome::Error { message, .. } if message.contains("still being set up") => {
                held += 1;
                assert!(held <= 5, "{held} starts were held up, and {ran} not");
            }
            Outcome::Error { code, message } => panic!("not started ({code:?}): {message}"),
        }
        let _ = world.call(Operation::Stop {
            unit: world.instance_unit(&instance),
            grace_ms: 0,
        });
    }
    let log = world.instance_log(&peer);
    assert!(!log.contains("TAKEN"), "{log}");
    assert!(!log.contains("ODD"), "{log}");
    assert!(!log.contains("Traceback"), "{log}");
    // Without this, the peer never met a process that was starting: each
    // was there, and stopped, when its memory was refused.
    assert!(log.contains("mem refused"), "{log}");
}

/// GX-29: an application owns the files it makes in a volume, and still
/// cannot give them another project or take the inherit flag from a
/// directory: it would leave the volume's hard quota, or charge another
/// volume. The owner of a file gets EPERM for this from no file system, so
/// the answer is the unit's filter.
#[test]
fn an_application_cannot_change_the_project_of_its_files() {
    if !should_run() {
        return;
    }
    const TRY: &str = r#"
import ctypes, os, struct
libc = ctypes.CDLL(None, use_errno=True)
libc.syscall.restype = ctypes.c_long
FSGETXATTR, FSSETXATTR, SETFLAGS = 0x801c581f, 0x401c5820, 0x40086602
def tried(name, fd, request, area):
    ctypes.set_errno(0)
    result = libc.ioctl(fd, ctypes.c_ulong(request), area)
    print(name, 0 if result == 0 else ctypes.get_errno(), flush=True)
def attempts():
    os.makedirs("/mnt/shared/dir", exist_ok=True)
    open("/mnt/shared/file", "w").close()
    for path in ("/mnt/shared/file", "/mnt/shared/dir"):
        fd = os.open(path, os.O_RDONLY)
        # xflags without the inherit flag, extsize, nextents, projid, cowextsize
        area = ctypes.create_string_buffer(struct.pack("5I8x", 0, 0, 0, 12345, 0), 28)
        tried("project", fd, FSSETXATTR, area)
        tried("flags", fd, SETFLAGS, ctypes.byref(ctypes.c_long(0)))
        ctypes.set_errno(0)
        libc.syscall(ctypes.c_long(469), fd, b"", None, ctypes.c_size_t(0), 0)
        print("setattr", ctypes.get_errno(), flush=True)
attempts()
# What the application starts is refused the same.
if os.fork() == 0:
    attempts()
    os._exit(0)
os.wait()
print("ended", flush=True)
"#;
    const EPERM: i32 = 1;
    let world = World::new(58500, None, Vec::new());
    let (volume, dir, _) = world.volume("own-volume");
    let (instance, _, operation) = world.instance("", Network::Deny);
    let mut operation = mounting(
        operation,
        vec![VolumeMount {
            volume_id: volume,
            target: "/mnt/shared".into(),
            read_only: false,
        }],
    );
    if let Operation::StartInstance { command, .. } = &mut operation {
        *command = vec![
            world.python.to_str().unwrap().to_owned(),
            "-c".to_owned(),
            TRY.to_owned(),
        ];
    }
    world.done(operation);
    let log = world.wait_for_log(&instance, "ended");
    for call in ["project", "flags", "setattr"] {
        let refused = log.matches(&format!("{call} {EPERM}\n")).count();
        assert_eq!(refused, 4, "{call}: {log}");
    }
    assert!(dir.join("file").exists());
}

/// The name of the group `gid` of a volume.
fn volume_group(world: &World, gid: u32) -> String {
    format!("{}-v{gid}", world.prefix.name())
}

/// The program of an instance of these tests is Python with this text.
fn python_program(world: &World, mut operation: Operation, text: &str) -> Operation {
    let Operation::StartInstance { command, .. } = &mut operation else {
        panic!("`{}` is no start of an instance", operation.name())
    };
    *command = vec![
        world.python.to_str().unwrap().to_owned(),
        "-c".to_owned(),
        text.to_owned(),
    ];
    operation
}

fn at_shared(volume_id: VolumeId, read_only: bool) -> Vec<VolumeMount> {
    vec![VolumeMount {
        volume_id,
        target: "/mnt/shared".into(),
        read_only,
    }]
}

/// G-4: the user of a space that does not mount a volume cannot open it from
/// outside every sandbox either, not by its path, with the directories above
/// open to everybody, and not through a process that mounts it. The user of a
/// space that mounts it has its group in its units alone.
#[test]
fn no_user_of_a_space_opens_a_volume_outside_its_unit() {
    if !should_run() {
        return;
    }
    let world = World::new(58300, None, Vec::new());
    let (volume, dir, gid) = world.volume("own-volume");
    // Readable by all: the volume's directory alone keeps others out.
    let marker = dir.join("marker");
    std::fs::set_permissions(&marker, std::fs::Permissions::from_mode(0o644)).unwrap();
    let start = |mounts: Vec<VolumeMount>| {
        let (instance, space, operation) =
            world.instance("id -u\necho up\nexec sleep 300\n", Network::Deny);
        world.done(mounting(operation, mounts));
        let log = world.wait_for_log(&instance, "up");
        let uid: u32 = log.lines().next().unwrap().trim().parse().unwrap();
        let unit = world.instance_unit(&instance);
        let pid = systemctl(&["show", "--value", "--property=MainPID", &unit]);
        (space, uid, pid.trim().parse::<u32>().unwrap())
    };
    let (_, holder, inside) = start(at_shared(volume, false));
    let (_, other, _) = start(Vec::new());
    assert_ne!(holder, other);
    // Everything above the volume is opened, for this test alone.
    let above = [
        world.data.clone(),
        world.data.join("volumes"),
        world.data.join("volumes/systemd"),
    ];
    for dir in &above {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let reads = |uid: u32, groups: &[String], path: &Path| {
        let output = std::process::Command::new("setpriv")
            .args(["--reuid", &uid.to_string(), "--regid", &uid.to_string()])
            .args(groups)
            .arg("cat")
            .arg(path)
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout) == "own-volume\n"
    };
    let none = ["--clear-groups".to_owned()];
    let within = PathBuf::from(format!("/proc/{inside}/root/mnt/shared/marker"));
    assert!(within.exists(), "root sees the volume in the unit");
    for path in [&marker, &within] {
        assert!(!reads(other, &none, path), "{}", path.display());
    }
    assert!(!reads(holder, &none, &marker), "the group is the unit's");
    // The way itself is open: only the group was missing.
    let group = ["--groups".to_owned(), gid.to_string()];
    assert!(reads(other, &group, &marker));
}

/// What a reboot leaves of a volume: `/run` is empty, and the directory is
/// there. `restore-accounts`, as the early unit runs it, writes the group
/// again, a new helper starts the unit, and it reads what was written before.
/// A real boot is not tried here.
#[test]
fn the_volume_is_there_after_a_reboot() {
    if !should_run() {
        return;
    }
    let mut world = World::new(58200, None, Vec::new());
    let (volume, dir, gid) = world.volume("own-volume");
    let (instance, space, operation) = world.instance(
        "echo before > /mnt/shared/kept && chmod 0640 /mnt/shared/kept && echo written\n",
        Network::Deny,
    );
    world.done(mounting(operation, at_shared(volume, false)));
    world.wait_for_log(&instance, "written");
    let _ = world.call(Operation::Stop {
        unit: world.instance_unit(&instance),
        grace_ms: 0,
    });
    let owner = std::fs::metadata(dir.join("kept")).unwrap().uid();

    // Everything of this world in `/run` goes; the names of another helper
    // of the host stay.
    let userdb = world.helper.policy().userdb.clone();
    let group = format!("{}.group", volume_group(&world, gid));
    let user = format!("{}.user", world.prefix.account_name(owner));
    let records = [
        userdb.join(&group),
        userdb.join(format!("{gid}.group")),
        userdb.join(&user),
        userdb.join(format!("{owner}.user")),
        userdb.join(format!("{}.group", world.prefix.account_name(owner))),
        userdb.join(format!("{owner}.group")),
    ];
    let had: Vec<bool> = records
        .iter()
        .map(|path| path.symlink_metadata().is_ok())
        .collect();
    assert!(had[..4].iter().all(|had| *had), "{records:?} {had:?}");
    for path in &records {
        let _ = std::fs::remove_file(path);
    }
    std::fs::remove_dir_all(&world.run).unwrap();

    let config = world.dir.path().join("hub.toml");
    std::fs::write(&config, &world.config).unwrap();
    let restored = std::process::Command::new(env!("CARGO_BIN_EXE_openseat-helper"))
        .arg("restore-accounts")
        .arg("--config")
        .arg(&config)
        .args(["--hub-user", "nobody"])
        .output()
        .unwrap();
    assert!(restored.status.success(), "{restored:?}");
    let has: Vec<bool> = records
        .iter()
        .map(|path| path.symlink_metadata().is_ok())
        .collect();
    assert_eq!(has, had, "{records:?}");
    let named = std::process::Command::new("getent")
        .args(["group", &gid.to_string()])
        .output()
        .unwrap();
    let named = String::from_utf8_lossy(&named.stdout).into_owned();
    let name = volume_group(&world, gid);
    assert!(named.starts_with(&format!("{name}:")), "{named}");

    // The packaged tmpfiles.d make the runtime directories again.
    for sub in ["i", "r"] {
        std::fs::create_dir_all(world.run.join(sub)).unwrap();
    }
    chown_tree(&world.run, HUB);
    for dir in [&world.run, &world.run.join("i"), &world.run.join("r")] {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o711)).unwrap();
    }
    let (log, records) = Log::memory();
    let bus = Bus::connect(world.prefix.clone()).unwrap();
    world.helper = Helper::new(world.helper.policy().clone(), Box::new(bus), log);
    world.records = records;
    let (instance, operation) = world.instance_in(
        space,
        "cat /mnt/shared/marker /mnt/shared/kept; echo after >> /mnt/shared/kept; echo read\n",
        Network::Deny,
    );
    world.done(mounting(operation, at_shared(volume, false)));
    let log = world.wait_for_log(&instance, "read");
    assert!(log.contains("own-volume\nbefore\n"), "{log}");
    let kept = std::fs::metadata(dir.join("kept")).unwrap();
    assert_eq!((kept.uid(), kept.gid()), (owner, gid));
}

/// A file system in a file, mounted with project quotas where a world keeps
/// its volumes. Unmounted when it is dropped.
struct QuotaDisk {
    at: PathBuf,
}

impl QuotaDisk {
    /// Panics, with what is missing, where the machine cannot do it: a quota
    /// that nobody tried is not one that holds.
    fn new(world: &World, kind: &str) -> Self {
        let run = |program: &str, args: &[&str]| {
            let output = std::process::Command::new(program).args(args).output();
            let output = output.unwrap_or_else(|e| {
                panic!("a hard quota on {kind} cannot be tried here: `{program}`: {e}")
            });
            assert!(
                output.status.success(),
                "a hard quota on {kind} cannot be tried here: `{program}` failed: {}. It needs a \
                 kernel with project quotas (`CONFIG_QFMT_V2` for ext4, `CONFIG_XFS_QUOTA`), and \
                 the packages `quota`, `e2fsprogs` and `xfsprogs`",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        };
        let image = world.dir.path().join(format!("{kind}.img"));
        // The least size that `mkfs.xfs` accepts is 300 MiB.
        let file = std::fs::File::create(&image).unwrap();
        file.set_len(400 << 20).unwrap();
        drop(file);
        let image = image.to_str().unwrap();
        match kind {
            "ext4" => {
                let project = [
                    "-q",
                    "-O",
                    "project,quota",
                    "-E",
                    "quotatype=prjquota",
                    image,
                ];
                run("mkfs.ext4", &project);
            }
            "xfs" => run("mkfs.xfs", &["-q", image]),
            other => panic!("no such file system: {other}"),
        }
        let at = world.data.join("volumes");
        std::fs::create_dir_all(&at).unwrap();
        run(
            "mount",
            &["-o", "loop,prjquota", image, at.to_str().unwrap()],
        );
        let disk = Self { at };
        std::os::unix::fs::chown(&disk.at, Some(HUB.uid), Some(HUB.gid)).unwrap();
        std::fs::set_permissions(&disk.at, std::fs::Permissions::from_mode(0o700)).unwrap();
        disk
    }

    /// The blocks of 1 KiB that the kernel counts for the project, and its
    /// limit.
    fn counted(&self, project: u32) -> (u64, u64) {
        let output = std::process::Command::new("/usr/sbin/repquota")
            .args(["-P", "-n", "-v", "-p", "-O", "csv"])
            .arg(&self.at)
            .output()
            .unwrap();
        let report = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(output.status.success(), "{output:?}");
        let line = report
            .lines()
            .find(|line| line.starts_with(&format!("#{project},")))
            .unwrap_or_else(|| panic!("project {project} is not in {report}"));
        eprintln!("{line}");
        let fields: Vec<&str> = line.split(',').collect();
        (fields[3].parse().unwrap(), fields[5].parse().unwrap())
    }
}

impl Drop for QuotaDisk {
    fn drop(&mut self) {
        let _ = std::process::Command::new("umount")
            .arg("--lazy")
            .arg(&self.at)
            .status();
    }
}

/// GX-26, GX-29: a program that fills its volume is stopped by the file
/// system at the quota, with EDQUOT on ext4 and ENOSPC on XFS; it cannot get
/// out by another project for its files; and the volume beside it is written
/// on. Where the machine has no project quotas this fails: it does not skip.
fn a_hard_quota_holds(name_id: u32, kind: &str, errno: i32) {
    const QUOTA_MIB: u64 = 16;
    const FILL: &str = r#"
import os
def fill(name, mib):
    block = b"x" * (1 << 20)
    n = 0
    try:
        # XFS takes no new file either once the quota is used to its last block.
        fd = os.open(f"/mnt/shared/{name}", os.O_WRONLY | os.O_CREAT, 0o640)
        for n in range(mib):
            os.write(fd, block)
            os.fsync(fd)
    except OSError as e:
        print(name, "stopped", e.errno, n, flush=True)
        return
    print(name, "whole", flush=True)
fill("large", 64)
os.system("chattr -p 12345 /mnt/shared/large; chattr -P /mnt/shared; chattr -p 12345 /mnt/shared")
fill("more", 4)
print("ended", flush=True)
"#;
    const BESIDE: &str = r#"
fd = open("/mnt/shared/beside", "wb")
for n in range(8):
    fd.write(b"y" * (1 << 20))
fd.close()
print("ended", flush=True)
"#;
    let world = World::new(name_id, None, Vec::new());
    let disk = QuotaDisk::new(&world, kind);
    let make = || {
        let id = VolumeId::new();
        world.volumes.borrow_mut().push(id);
        let Reply::Volume { project_id, .. } = world.done(Operation::VolumeCreate {
            volume_id: id,
            quota_bytes: QUOTA_MIB << 20,
            hard: true,
        }) else {
            panic!("a volume was made")
        };
        (id, project_id.expect("a hard quota has a project"))
    };
    let (full, project) = make();
    let (beside, other) = make();
    assert_ne!(project, other);
    // A project with a limit and no use is in the report.
    assert_eq!(disk.counted(project).1, QUOTA_MIB << 10);
    let run = |volume: VolumeId, text: &str| {
        let (instance, _, operation) = world.instance("", Network::Deny);
        let operation = mounting(operation, at_shared(volume, false));
        world.done(python_program(&world, operation, text));
        world.wait_for_log(&instance, "ended")
    };
    let log = run(full, FILL);
    assert!(log.contains(&format!("large stopped {errno} ")), "{log}");
    assert!(log.contains(&format!("more stopped {errno} ")), "{log}");
    assert_eq!(log.matches("Operation not permitted").count(), 3, "{log}");
    let (used, limit) = disk.counted(project);
    assert!(used <= limit && used > limit / 2, "{used} of {limit} KiB");
    let log = run(beside, BESIDE);
    assert!(!log.contains("Traceback"), "{log}");
    assert_eq!(disk.counted(project).0, used, "nothing left the count");
    assert!(disk.counted(other).0 >= 8 << 10);

    // The disk goes first, and with it the volumes' directories.
    let (userdb, prefix) = (world.helper.policy().userdb.clone(), world.prefix.clone());
    drop(disk);
    drop(world);
    let left = openseat_helper::users::volume_groups(&userdb, &prefix);
    assert!(left.is_empty(), "left on the host: {left:?}");
}

#[test]
fn a_hard_quota_stops_the_writer_on_ext4() {
    const EDQUOT: i32 = 122;
    if should_run() {
        a_hard_quota_holds(58100, "ext4", EDQUOT);
    }
}

#[test]
fn a_hard_quota_stops_the_writer_on_xfs() {
    const ENOSPC: i32 = 28;
    if should_run() {
        a_hard_quota_holds(58000, "xfs", ENOSPC);
    }
}

#[test]
fn a_directory_swapped_for_a_link_while_a_build_runs_never_shows_another_directory() {
    if !should_run() {
        return;
    }
    const STARTS: usize = 25;
    // What stands for uv prints what it finds where the build's directory
    // and its environment should be. It runs twice in a build, and systemd
    // makes the mounts anew for each run.
    let fake_uv = "#!/bin/sh\n\
        cat \"$HOME/../marker\" \"$UV_PROJECT_ENVIRONMENT/marker\"\n\
        echo \"shown step=$1\"\n\
        exit 0\n";
    let world = World::new(59000, Some(fake_uv), Vec::new());
    let victim_build = victim(&world, "victim-build", "VICTIM-BUILD");
    // A victim that looks like a build's directory, so that nothing but
    // the check stands between it and the build.
    for sub in ["project", "home", "cache", "tmp"] {
        std::fs::create_dir(victim_build.join(sub)).unwrap();
    }
    std::fs::set_permissions(&victim_build, std::fs::Permissions::from_mode(0o777)).unwrap();
    let victim_env = victim(&world, "victim-env", "VICTIM-ENV");

    let build = BuildId::new();
    let key = "c".repeat(64);
    let build_dir = world.data.join("builds").join(build.to_string());
    for sub in ["project", "cache", "home", "tmp"] {
        std::fs::create_dir_all(build_dir.join(sub)).unwrap();
    }
    std::fs::write(build_dir.join("project/uv.lock"), "version = 1\n").unwrap();
    std::fs::write(build_dir.join("marker"), "own-build\n").unwrap();
    chown_tree(&build_dir, HUB);
    let proxy_dir = world.run.join("b").join(build.to_string());
    std::fs::create_dir_all(&proxy_dir).unwrap();
    std::fs::set_permissions(&proxy_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let _proxy = std::os::unix::net::UnixListener::bind(proxy_dir.join("p")).unwrap();
    std::fs::set_permissions(proxy_dir.join("p"), std::fs::Permissions::from_mode(0o666)).unwrap();
    chown_tree(&world.run.join("b"), HUB);
    world.done(Operation::PrepareBuild {
        build_id: build,
        environment_key: key.clone(),
    });
    let env = world.data.join("envs").join(&key);
    let build_user = std::fs::metadata(&env).unwrap().uid();
    std::fs::write(env.join("marker"), "own-env\n").unwrap();
    std::os::unix::fs::lchown(env.join("marker"), Some(build_user), Some(build_user)).unwrap();
    let unit = world.build_unit(build);
    world.units.borrow_mut().push(unit.clone());
    let start = Operation::StartBuild {
        steps: Vec::new(),
        bundle_path: None,
        build_id: build,
        lockfile: build_dir.join("project/uv.lock"),
        interpreter_path: world.python.clone(),
        environment_key: key.clone(),
        procedure: Procedure::PythonUvLock,
        proxy_port: 3128,
        rust: None,
        elixir: None,
    };

    // The Hub's user owns `builds` and `envs`, so it can give the names
    // of the build user's directories to something else.
    let mut swapping = swapper(&[(&build_dir, &victim_build), (&env, &victim_env)]);
    let (mut started, mut refused) = (0, 0);
    let deadline = Instant::now() + Duration::from_secs(240);
    while started < STARTS {
        assert!(
            Instant::now() < deadline,
            "only {started} builds started in four minutes ({refused} refused)"
        );
        match world.call(start.clone()) {
            Outcome::Ok { .. } => started += 1,
            Outcome::Error { .. } => refused += 1,
        }
        let ended = Instant::now() + Duration::from_secs(30);
        while world
            .status(&unit)
            .is_some_and(|info| matches!(info.state, UnitState::Activating | UnitState::Active))
        {
            assert!(Instant::now() < ended, "the build did not end");
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = world.call(Operation::Stop {
            unit: unit.clone(),
            grace_ms: 0,
        });
        let _ = systemctl(&["reset-failed", &unit]);
    }
    swapping.kill().unwrap();
    swapping.wait().unwrap();

    let log = std::fs::read_to_string(world.data.join("logs/builds").join(format!("{build}.log")))
        .unwrap();
    let count = |needle: &str| log.lines().filter(|line| line.contains(needle)).count();
    let ran = count("shown step=");
    let stopped = count("is not the directory the helper checked");
    let seen = count("VICTIM-");
    eprintln!(
        "  {started} builds started while their directory and their environment were swapped \
         for links ({refused} requests refused at the helper's check): {ran} commands ran in \
         the build's own directories, {stopped} were stopped before they ran because systemd \
         had mounted another directory, and a victim's file was printed {seen} times"
    );
    assert_eq!(seen, 0, "a build saw another directory:\n{log}");
    // A command that ran printed both of its own files.
    assert_eq!(count("own-build"), ran, "{log}");
    assert_eq!(count("own-env"), ran, "{log}");
    assert!(
        ran > 0,
        "no command ran in the build's own directories:\n{log}"
    );
    assert!(
        stopped > 0,
        "systemd never mounted the link's directory; the race did not happen here:\n{log}"
    );
    // The helper lets the directories go with the unit.
    assert_eq!(world.helper.held_units(), 0);
}

/// A run as the Hub prepares it: a bundle, a working copy of it, an
/// output directory and the environment file, all of the Hub's user.
struct HostRun {
    id: RunId,
    instance: InstanceId,
    space: SpaceId,
    bundle: PathBuf,
    scratch: PathBuf,
    run_dir: PathBuf,
}

impl HostRun {
    /// The run's program is `script`, run by `/bin/sh` in the working
    /// copy. `OUT` names the output directory.
    fn new(world: &World, script: &str) -> Self {
        let id = RunId::new();
        let instance = InstanceId::new();
        let space = SpaceId::new();
        let bundle = world
            .data
            .join("bundles")
            .join(space.to_string())
            .join(BundleId::new().to_string());
        std::fs::create_dir_all(&bundle).unwrap();
        std::fs::write(bundle.join("run.sh"), script).unwrap();
        let scratch = world.data.join("runs").join(id.to_string());
        std::fs::create_dir_all(scratch.join("work")).unwrap();
        std::fs::write(scratch.join("work/run.sh"), script).unwrap();
        std::fs::create_dir(scratch.join("output")).unwrap();
        for dir in [&scratch, &scratch.join("work"), &scratch.join("output")] {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let run_dir = world.run.join("r").join(instance.as_str());
        std::fs::create_dir(&run_dir).unwrap();
        std::fs::set_permissions(&run_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let env_file = run_dir.join(ENV_FILE_NAME);
        std::fs::write(
            &env_file,
            format!(
                "PATH=/usr/bin:/bin\0HOME=/tmp/home\0OUT={}\0",
                scratch.join("output").display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&env_file, std::fs::Permissions::from_mode(0o600)).unwrap();
        chown_tree(&world.data.join("bundles"), HUB);
        chown_tree(&scratch, HUB);
        chown_tree(&run_dir, HUB);
        world.done(Operation::PrepareSpace { space_id: space });
        world.units.borrow_mut().push(world.run_unit(&instance));
        Self {
            id,
            instance,
            space,
            bundle,
            scratch,
            run_dir,
        }
    }

    fn output(&self) -> PathBuf {
        self.scratch.join("output")
    }

    fn start(&self, world: &World, timeout: Duration) {
        let reply = world.done(Operation::StartRun {
            run_id: self.id,
            instance_id: self.instance.clone(),
            space_id: self.space,
            bundle_path: self.bundle.clone(),
            env_path: None,
            interpreter_path: None,
            tool_paths: Vec::new(),
            command: vec!["/bin/sh".to_owned(), "run.sh".to_owned()],
            workdir: self.scratch.join("work"),
            limits: Limits {
                cpu: 1.0,
                memory: ByteSize::from_mib(192),
                pids: 64,
            },
            network: Network::Deny,
            loopback: false,
            timeout_ms: u64::try_from(timeout.as_millis()).unwrap(),
            copy: true,
            output: true,
            env_file: self.run_dir.join(ENV_FILE_NAME),
            hub_socket_dir: None,
            volumes: Vec::new(),
        });
        assert_eq!(reply, Reply::Done);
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

    /// Waits until the run is no longer running.
    fn ended(&self, world: &World) -> RunStatus {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let status = self.status(world);
            if status != RunStatus::Running {
                return status;
            }
            assert!(Instant::now() < deadline, "the run did not end");
            std::thread::sleep(Duration::from_millis(100));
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

    fn remove(&self, world: &World) {
        world.done(Operation::RemoveRun {
            run_id: self.id,
            instance_id: self.instance.clone(),
        });
        // What the helper made or gave away is gone. The directories
        // themselves are the Hub's to remove.
        assert!(
            !self.scratch.join("work").exists(),
            "the working copy is removed"
        );
        assert!(
            !self.run_dir.join("result").exists(),
            "the result is removed"
        );
    }

    fn log(&self, world: &World) -> String {
        std::fs::read_to_string(
            world
                .data
                .join("logs/runs")
                .join(format!("{}.log", self.id)),
        )
        .unwrap_or_default()
    }
}

const SUCCESS: RunStatus = RunStatus::Ended {
    end: RunEnd::Success,
    exit_code: Some(0),
};

#[test]
fn a_run_goes_to_its_end_in_a_unit_of_the_spaces_user_and_its_output_is_handed_over() {
    if !should_run() {
        return;
    }
    let world = World::new(59200, None, Vec::new());

    // --- to completion: the result file, the log, the output ---
    let run = HostRun::new(
        &world,
        "echo \"run as $(id -u) in $(pwd) with HOME=$HOME\"\n\
         mkdir \"$OUT/sub\"\necho '<p>page</p>' > \"$OUT/index.html\"\n\
         echo data > \"$OUT/sub/data.txt\"\necho written > beside.txt\n",
    );
    run.start(&world, Duration::from_secs(60));
    assert_eq!(run.ended(&world), SUCCESS);
    let log = run.log(&world);
    assert!(log.contains("with HOME=/tmp/home"), "{log}");
    // The run was a user of the range, not the Hub's and not root.
    let user: u32 = log
        .split("run as ")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|uid| uid.parse().ok())
        .unwrap_or_else(|| panic!("{log}"));
    assert!((59200..59300).contains(&user), "{log}");
    // The result is a file only root writes; the unit is gone.
    let result = run.run_dir.join("result");
    assert_eq!(std::fs::metadata(&result).unwrap().uid(), 0);
    // The run wrote beside its script: it had a copy, not the bundle.
    assert!(!run.bundle.join("beside.txt").exists());
    let (status, output) = run.finish(&world, true);
    assert_eq!(status, SUCCESS);
    let OutputTree::Accepted { path, size, files } = output else {
        panic!("{output:?}");
    };
    assert_eq!(path, run.output());
    assert_eq!(files, 2, "two files; the directory is not counted here");
    assert!(size >= 5, "{size}");
    for (name, mode) in [
        ("index.html", 0o440),
        ("sub", 0o550),
        ("sub/data.txt", 0o440),
    ] {
        let meta = std::fs::symlink_metadata(path.join(name)).unwrap();
        assert_eq!(meta.uid(), HUB.uid, "{name}");
        assert_eq!(
            meta.mode() & 0o7777 & !0o440 & !0o110,
            0,
            "{name}: {:o}",
            meta.mode()
        );
        assert_eq!(meta.mode() & 0o222, 0, "{name} is read-only ({mode:o})");
    }
    assert_eq!(
        std::fs::read_to_string(path.join("index.html")).unwrap(),
        "<p>page</p>\n"
    );
    // The working copy is gone with the run; finishing again answers the
    // same and changes nothing.
    assert!(!run.scratch.join("work").exists());
    assert_eq!(run.status(&world), SUCCESS);

    // --- an exit code ---
    let failing = HostRun::new(&world, "echo before the end\nexit 3\n");
    failing.start(&world, Duration::from_secs(60));
    assert_eq!(
        failing.ended(&world),
        RunStatus::Ended {
            end: RunEnd::Failed,
            exit_code: Some(3)
        }
    );
    let (_, output) = failing.finish(&world, true);
    assert_eq!(output, OutputTree::None, "a failed run publishes nothing");
    assert!(!failing.output().exists());
    failing.remove(&world);

    // --- the time limit is the unit's: nobody has to watch the run ---
    let slow = HostRun::new(&world, "echo started\nsleep 300\n");
    let before = Instant::now();
    slow.start(&world, Duration::from_secs(2));
    let status = slow.ended(&world);
    assert!(
        matches!(
            status,
            RunStatus::Ended {
                end: RunEnd::TimedOut,
                ..
            }
        ),
        "{status:?}"
    );
    assert!(before.elapsed() < Duration::from_secs(30));
    assert!(
        !systemctl(&["is-active", &world.run_unit(&slow.instance)]).starts_with("active"),
        "the unit is gone"
    );
    let (_, output) = slow.finish(&world, true);
    assert_eq!(output, OutputTree::None);
    slow.remove(&world);

    // --- a run that is stopped ---
    let stopped = HostRun::new(&world, "echo started\nsleep 300\n");
    stopped.start(&world, Duration::from_secs(120));
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(stopped.status(&world), RunStatus::Running);
    world.done(Operation::Stop {
        unit: world.run_unit(&stopped.instance),
        grace_ms: 0,
    });
    let status = stopped.ended(&world);
    // A stopped run did not succeed, and did not fail either: it reads as
    // stopped (C136(3)). The Hub knows whether it asked.
    assert!(
        matches!(
            status,
            RunStatus::Ended {
                end: RunEnd::Stopped,
                exit_code: None
            }
        ),
        "{status:?}"
    );
    stopped.finish(&world, false);
    stopped.remove(&world);

    // --- what a restart of the host leaves: no unit, nothing in /run ---
    let cut_off = HostRun::new(
        &world,
        "echo x > \"$OUT/index.html\"\necho written > beside.txt\n",
    );
    cut_off.start(&world, Duration::from_secs(60));
    assert_eq!(cut_off.ended(&world), SUCCESS);
    let _ = std::process::Command::new("systemctl")
        .args(["reset-failed", &world.run_unit(&cut_off.instance)])
        .status();
    std::fs::remove_dir_all(&cut_off.run_dir).unwrap();
    assert_eq!(cut_off.status(&world), RunStatus::Lost);
    assert!(cut_off.scratch.join("work/beside.txt").exists());
    let (status, output) = cut_off.finish(&world, true);
    assert_eq!(status, RunStatus::Lost);
    assert_eq!(output, OutputTree::None);
    cut_off.remove(&world);
    assert_eq!(std::fs::read_dir(&cut_off.scratch).unwrap().count(), 0);

    // --- the record of a start that a power failure left empty ---
    // Nothing in `/run`, and in the run's directory a record that says
    // nothing. The run was given nothing: it is lost, not refused, and
    // it can be finished, removed, and started.
    let empty = HostRun::new(&world, "echo x > \"$OUT/index.html\"\n");
    let record = empty.scratch.join("started");
    std::fs::write(&record, "").unwrap();
    assert_eq!(std::fs::metadata(&record).unwrap().uid(), 0);
    let env = std::fs::read(empty.run_dir.join(ENV_FILE_NAME)).unwrap();
    std::fs::remove_dir_all(&empty.run_dir).unwrap();
    assert_eq!(empty.status(&world), RunStatus::Lost);
    // The Hub makes the runtime directory again and starts the run.
    std::fs::create_dir(&empty.run_dir).unwrap();
    std::fs::set_permissions(&empty.run_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(empty.run_dir.join(ENV_FILE_NAME), env).unwrap();
    std::fs::set_permissions(
        empty.run_dir.join(ENV_FILE_NAME),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    chown_tree(&empty.run_dir, HUB);
    empty.start(&world, Duration::from_secs(60));
    assert_eq!(
        std::fs::read_to_string(&record).unwrap(),
        format!("{} {}\n", empty.id, empty.instance)
    );
    assert!(!empty.scratch.join("started.tmp").exists());
    assert_eq!(empty.ended(&world), SUCCESS);
    // The same after the run's directories were given away: the run is
    // lost, and its directories are not touched under an instance id
    // that nothing confirms. With its record it is removed.
    let _ = std::process::Command::new("systemctl")
        .args(["reset-failed", &world.run_unit(&empty.instance)])
        .status();
    std::fs::remove_dir_all(&empty.run_dir).unwrap();
    let whole = std::fs::read_to_string(&record).unwrap();
    for says_nothing in ["", empty.instance.as_str()] {
        std::fs::remove_file(&record).unwrap();
        std::fs::write(&record, says_nothing).unwrap();
        assert_eq!(empty.status(&world), RunStatus::Lost);
        for operation in [
            Operation::FinishRun {
                run_id: empty.id,
                instance_id: empty.instance.clone(),
                keep_output: true,
            },
            Operation::RemoveRun {
                run_id: empty.id,
                instance_id: empty.instance.clone(),
            },
        ] {
            let (code, message) = world.error(operation);
            assert_eq!(code, HelperErrorCode::Refused, "{message}");
            assert!(
                message.contains("started under another instance id"),
                "{message}"
            );
        }
        assert!(empty.scratch.join("work/run.sh").exists());
    }
    std::fs::remove_file(&record).unwrap();
    std::fs::write(&record, whole).unwrap();
    empty.remove(&world);
    assert_eq!(std::fs::read_dir(&empty.scratch).unwrap().count(), 0);

    // --- the record of another run, moved here by the Hub's user ---
    let (one, two) = (
        HostRun::new(&world, "echo one\n"),
        HostRun::new(&world, "echo two\n"),
    );
    one.start(&world, Duration::from_secs(60));
    two.start(&world, Duration::from_secs(60));
    assert_eq!(one.ended(&world), SUCCESS);
    assert_eq!(two.ended(&world), SUCCESS);
    for run in [&one, &two] {
        let _ = std::process::Command::new("systemctl")
            .args(["reset-failed", &world.run_unit(&run.instance)])
            .status();
        std::fs::remove_dir_all(&run.run_dir).unwrap();
    }
    let kept = std::fs::read_to_string(two.scratch.join("started")).unwrap();
    std::fs::rename(one.scratch.join("started"), two.scratch.join("started")).unwrap();
    let (code, message) = world.error(Operation::RemoveRun {
        run_id: two.id,
        instance_id: one.instance.clone(),
    });
    assert_eq!(code, HelperErrorCode::Refused, "{message}");
    assert!(two.scratch.join("work/run.sh").exists());
    // Each with its own record again, they are removed.
    std::fs::rename(two.scratch.join("started"), one.scratch.join("started")).unwrap();
    std::fs::write(two.scratch.join("started"), kept).unwrap();
    one.remove(&world);
    two.remove(&world);

    // --- a run nobody started ---
    let never = Operation::RunStatus {
        run_id: RunId::new(),
        instance_id: InstanceId::new(),
    };
    assert_eq!(
        world.done(never),
        Reply::Run {
            status: RunStatus::Lost
        }
    );
}

/// A process of the run's user that holds the output open: its standard
/// error is the output directory, opened by this test (the user cannot
/// reach the directory by a path outside its unit), and it opens
/// `index.html` for reading and writing itself. A second run of the same
/// space can hold such descriptors, because every run of a space has the
/// same user and they can hand descriptors to each other.
struct Holder {
    child: std::process::Child,
    answers: std::io::BufReader<std::process::ChildStdout>,
}

impl Holder {
    fn new(output: &Path, script: &str) -> Self {
        use std::io::BufRead;
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};
        let meta = std::fs::metadata(output).unwrap();
        assert!((59400..59500).contains(&meta.uid()), "{}", meta.uid());
        let dir = std::fs::File::open(output).unwrap();
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg(format!(
                "cd -P /proc/self/fd/2 || exit 9\nexec 3<>index.html || exit 8\necho ready\n{script}"
            ))
            .uid(meta.uid())
            .gid(meta.gid())
            .current_dir("/")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(dir))
            .spawn()
            .unwrap();
        let mut answers = std::io::BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        answers.read_line(&mut line).unwrap();
        assert_eq!(line, "ready\n", "the holder has the output open");
        Self { child, answers }
    }

    /// Lets the holder go on, and returns what it printed until its end.
    fn go(mut self) -> String {
        use std::io::{Read, Write};
        self.child.stdin.take().unwrap().write_all(b"go\n").unwrap();
        let mut said = String::new();
        self.answers.read_to_string(&mut said).unwrap();
        self.child.wait().unwrap();
        said
    }

    fn kill(mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }
}

/// Every entry of a tree that was handed over: its path, and for a file
/// its content. Panics on anything that is not the Hub's and read-only.
fn handed_over(top: &Path) -> Vec<(PathBuf, Option<Vec<u8>>)> {
    let mut found = Vec::new();
    let mut todo = vec![top.to_path_buf()];
    while let Some(dir) = todo.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let meta = std::fs::symlink_metadata(&path).unwrap();
            assert_eq!(meta.uid(), HUB.uid, "{path:?}");
            assert_eq!(meta.gid(), HUB.gid, "{path:?}");
            assert_eq!(meta.mode() & 0o7222, 0, "{path:?}: {:o}", meta.mode());
            assert!(meta.is_dir() || meta.is_file(), "{path:?}");
            if meta.is_dir() {
                found.push((path.clone(), None));
                todo.push(path);
            } else {
                assert_eq!(meta.nlink(), 1, "{path:?}");
                found.push((path.clone(), Some(std::fs::read(&path).unwrap())));
            }
        }
    }
    found.sort();
    found
}

/// The output of a run is handed over as a copy. A process of the same
/// user that had the run's output open before (a directory and a file,
/// for writing) changes nothing in what was handed over, neither after
/// the hand-over nor while it goes on.
#[test]
fn a_process_that_holds_the_output_open_cannot_change_what_was_handed_over() {
    if !should_run() {
        return;
    }
    let world = World::new(59400, None, Vec::new());
    let script = "mkdir \"$OUT/sub\"\necho '<p>page</p>' > \"$OUT/index.html\"\n\
                  echo data > \"$OUT/sub/data.txt\"\n";

    // --- it acts after the hand-over ---
    let run = HostRun::new(&world, script);
    run.start(&world, Duration::from_secs(60));
    assert_eq!(run.ended(&world), SUCCESS);
    let holder = Holder::new(
        &run.output(),
        "read go\n\
         mkdir made 2>/dev/null && echo made a directory\n\
         ln -s /etc/passwd link 2>/dev/null && echo made a link\n\
         echo '<p>changed</p>' >&3 && head -c 6000000 /dev/zero >&3 && echo wrote\n\
         chmod 777 . 2>/dev/null && echo changed the mode\n\
         echo done\n",
    );
    let (status, output) = run.finish(&world, true);
    assert_eq!(status, SUCCESS);
    let OutputTree::Accepted { path, files, .. } = output else {
        panic!("{output:?}");
    };
    assert_eq!(files, 2);
    let top = std::fs::metadata(&path).unwrap();
    assert_eq!((top.uid(), top.mode() & 0o7777), (HUB.uid, 0o700));
    let before = handed_over(&path);
    let said = holder.go();
    // The file it had open took the six megabytes: that file is no part
    // of the output any more.
    assert!(said.contains("wrote") && said.ends_with("done\n"), "{said}");
    let after = handed_over(&path);
    assert_eq!(before, after, "{said}");
    let names: Vec<_> = after
        .iter()
        .map(|(entry, _)| entry.strip_prefix(&path).unwrap().to_str().unwrap())
        .collect();
    assert_eq!(names, ["index.html", "sub", "sub/data.txt"], "{said}");
    assert_eq!(after[0].1.as_deref(), Some(&b"<p>page</p>\n"[..]));
    // Nothing of the run's own tree is left beside the output: only the
    // helper's record of the start, until the run is removed.
    let mut beside: Vec<_> = std::fs::read_dir(&run.scratch)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    beside.sort();
    assert_eq!(beside, ["output", "started"], "{said}");
    run.remove(&world);

    // --- it acts while the output is handed over ---
    // Whether the output is refused depends on the moment (a link is
    // refused, a tree over the limit is too large). What is accepted is
    // the Hub's, read-only, within the limit, and does not change.
    let mut accepted = 0;
    for _ in 0..6 {
        let run = HostRun::new(&world, script);
        run.start(&world, Duration::from_secs(60));
        assert_eq!(run.ended(&world), SUCCESS);
        let holder = Holder::new(
            &run.output(),
            "while :; do\n\
             mkdir made 2>/dev/null; ln -s /etc/passwd made/link 2>/dev/null\n\
             mkdir sub/made 2>/dev/null; chmod 777 . sub 2>/dev/null\n\
             head -c 4096 /dev/zero >&3\n\
             rm -rf made sub/made 2>/dev/null\n\
             done\n",
        );
        std::thread::sleep(Duration::from_millis(20));
        let (status, output) = run.finish(&world, true);
        assert_eq!(status, SUCCESS);
        if let OutputTree::Accepted { path, size, .. } = &output {
            accepted += 1;
            let before = handed_over(path);
            let bytes: usize = before
                .iter()
                .filter_map(|(_, c)| c.as_ref())
                .map(Vec::len)
                .sum();
            assert_eq!(bytes as u64, *size);
            assert!(bytes <= 4 * 1024 * 1024, "{bytes}");
            std::thread::sleep(Duration::from_millis(200));
            assert_eq!(before, handed_over(path));
        } else {
            assert!(!run.output().exists(), "{output:?}");
        }
        holder.kill();
        run.remove(&world);
    }
    println!("  {accepted} of 6 outputs were accepted while a process changed the run's tree");
}

/// The permanent form of experiment E16: every kind of thing a published
/// output may not hold is refused when the run is finished, the refused
/// tree is removed, and nothing outside it changes.
#[test]
fn hostile_output_of_a_run_is_refused_and_nothing_outside_the_tree_changes() {
    if !should_run() {
        return;
    }
    let world = World::new(59300, None, Vec::new());

    // What a link might aim at: a file of the host, a file outside every
    // space, and another space's published output.
    let outside = world.dir.path().join("outside.txt");
    std::fs::write(&outside, "outside the tree\n").unwrap();
    std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o640)).unwrap();
    let other_output = world.data.join("spaces-outputs-of-another");
    std::fs::create_dir_all(&other_output).unwrap();
    std::fs::write(other_output.join("index.html"), "another space\n").unwrap();
    chown_tree(&other_output, HUB);
    let passwd = std::fs::read("/etc/passwd").unwrap();
    let passwd_meta = std::fs::metadata("/etc/passwd").unwrap();
    let outside_meta = std::fs::metadata(&outside).unwrap();

    // Planted by the run itself, as the space's user in the sandbox.
    let by_the_run: [(&str, String); 4] = [
        (
            "a link to a file of the host",
            "ln -s /etc/passwd \"$OUT/passwd.html\"".to_owned(),
        ),
        (
            "a link into another space",
            format!("ln -s {} \"$OUT/other\"", other_output.display()),
        ),
        ("a named pipe", "mkfifo \"$OUT/pipe\"".to_owned()),
        (
            "a link in a directory below",
            "mkdir \"$OUT/a\"; ln -s ../../../../etc \"$OUT/a/etc\"".to_owned(),
        ),
    ];
    for (what, plant) in &by_the_run {
        let run = HostRun::new(
            &world,
            &format!("echo '<p>page</p>' > \"$OUT/index.html\"\n{plant}\necho planted\n"),
        );
        run.start(&world, Duration::from_secs(60));
        assert_eq!(run.ended(&world), SUCCESS, "{what}");
        assert!(run.log(&world).contains("planted"), "{what}");
        let (status, output) = run.finish(&world, true);
        assert_eq!(status, SUCCESS, "{what}");
        assert!(
            matches!(output, OutputTree::Refused { .. }),
            "{what}: {output:?}"
        );
        assert!(
            !run.output().exists(),
            "{what}: a refused output is removed"
        );
        run.remove(&world);
    }

    // What the sandbox itself refuses a run, planted here as root in the
    // output of a run that has ended: the check does not rely on the
    // sandbox having held.
    type Plant = Box<dyn Fn(&Path)>;
    let outside_for_link = outside.clone();
    let as_root: [(&str, Plant); 4] = [
        (
            "a set-user-id file",
            Box::new(|out: &Path| {
                std::fs::copy("/bin/true", out.join("tool")).unwrap();
                std::fs::set_permissions(out.join("tool"), std::fs::Permissions::from_mode(0o4755))
                    .unwrap();
            }),
        ),
        (
            "a set-group-id file",
            Box::new(|out: &Path| {
                std::fs::write(out.join("grouped"), "x").unwrap();
                std::fs::set_permissions(
                    out.join("grouped"),
                    std::fs::Permissions::from_mode(0o2644),
                )
                .unwrap();
            }),
        ),
        (
            "a hard link to a file outside",
            Box::new(move |out: &Path| {
                std::fs::hard_link(&outside_for_link, out.join("outside")).unwrap();
            }),
        ),
        (
            "a socket",
            Box::new(|out: &Path| {
                drop(std::os::unix::net::UnixListener::bind(out.join("socket")).unwrap());
            }),
        ),
    ];
    for (what, plant) in &as_root {
        let run = HostRun::new(&world, "echo '<p>page</p>' > \"$OUT/index.html\"\n");
        run.start(&world, Duration::from_secs(60));
        assert_eq!(run.ended(&world), SUCCESS, "{what}");
        plant(&run.output());
        let (_, output) = run.finish(&world, true);
        assert!(
            matches!(output, OutputTree::Refused { .. }),
            "{what}: {output:?}"
        );
        assert!(
            !run.output().exists(),
            "{what}: a refused output is removed"
        );
        run.remove(&world);
    }

    // --- the limits the operator set: 200 files, 4 MiB ---
    for (what, script) in [
        (
            "too many files",
            "for n in $(seq 1 300); do echo $n > \"$OUT/f$n\"; done\n",
        ),
        (
            "too many bytes",
            "head -c 6000000 /dev/zero > \"$OUT/large.bin\"\n",
        ),
    ] {
        let run = HostRun::new(&world, script);
        run.start(&world, Duration::from_secs(60));
        assert_eq!(run.ended(&world), SUCCESS, "{what}");
        let (_, output) = run.finish(&world, true);
        assert!(
            matches!(output, OutputTree::TooLarge { .. }),
            "{what}: {output:?}"
        );
        assert!(!run.output().exists(), "{what}");
        run.remove(&world);
    }

    // --- nothing outside the trees changed ---
    assert_eq!(std::fs::read("/etc/passwd").unwrap(), passwd);
    let now = std::fs::metadata("/etc/passwd").unwrap();
    assert_eq!(
        (now.uid(), now.gid(), now.mode()),
        (passwd_meta.uid(), passwd_meta.gid(), passwd_meta.mode())
    );
    assert!(Path::new("/etc").is_dir());
    assert_eq!(
        std::fs::read_to_string(&outside).unwrap(),
        "outside the tree\n"
    );
    let now = std::fs::metadata(&outside).unwrap();
    assert_eq!(
        (now.uid(), now.gid(), now.mode(), now.nlink()),
        (
            outside_meta.uid(),
            outside_meta.gid(),
            outside_meta.mode(),
            1
        ),
        "the file a hard link named is as it was, with one name"
    );
    assert_eq!(
        std::fs::read_to_string(other_output.join("index.html")).unwrap(),
        "another space\n"
    );
    let now = std::fs::metadata(other_output.join("index.html")).unwrap();
    assert_eq!(now.uid(), HUB.uid);
}

// ---- Ids across a boot, and systemd's dynamic users (C121) ----

/// The id systemd gives a dynamic user named `user`, in a unit of its own
/// that is gone when this returns. systemd first tries an id made from the
/// name, so the same name is given the same id while it is free.
fn dynamic_uid(user: &str, unit: &str) -> u32 {
    let output = std::process::Command::new("systemd-run")
        .args([
            "--quiet",
            "--wait",
            "--pipe",
            "--collect",
            "--property=DynamicUser=yes",
            &format!("--property=User={user}"),
            &format!("--unit={unit}"),
            "/usr/bin/id",
            "-u",
        ])
        .stdin(std::process::Stdio::null())
        .output()
        .expect("systemd-run");
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "systemd-run failed: {text}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    text.trim()
        .parse()
        .unwrap_or_else(|_| panic!("not an id: {text}"))
}

fn getent_passwd(id: u32) -> String {
    let output = std::process::Command::new("getent")
        .args(["passwd", &id.to_string()])
        .output()
        .expect("getent");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Once the helper has chosen an id and written its account, systemd,
/// asked for a dynamic user many times, never gives that id: PID 1 sees
/// the helper's accounts (C121 (3)). The name whose id is first tried is
/// asked again, and many others.
#[test]
fn systemd_never_gives_a_dynamic_user_an_id_the_helper_chose() {
    if !should_run() {
        return;
    }
    // A name whose first id is in systemd's range, which is also the
    // helper's default range: the other tests of this program use ids
    // below it (59000 to 60999), so that they never touch the accounts
    // of a helper of the host (C130(6)). This one must work in that
    // range, so it takes only an id that has no account at all: one the
    // test's own helper writes, and so the test's own to remove (C136(6)).
    // An id with an account may be a space's of a helper of the host,
    // even with none of its units running.
    let Some((user, chosen)) = (0..64)
        .map(|n| format!("osht-dyn-{n}"))
        .map(|user| {
            let id = dynamic_uid(&user, &format!("{user}-a.service"));
            (user, id)
        })
        .find(|(user, id)| {
            // The test's own dynamic user may still be named for a moment
            // after its unit has gone.
            let entry = getent_passwd(*id);
            (61_184..=65_000).contains(id)
                && (entry.trim().is_empty() || entry.starts_with(&format!("{user}:")))
        })
    else {
        println!(
            "SKIPPED: no name whose dynamic id is in systemd's range and has no account; \
             an id with an account is never taken"
        );
        return;
    };
    // The helper's range is that one id: the helper must choose it.
    let world = World::with_range(chosen, chosen, None, Vec::new());
    let space = SpaceId::new();
    world.spaces.borrow_mut().push(space);
    // No account was there before: the one the helper writes is the
    // test's, and the test removes it.
    world.accounts.borrow_mut().push(chosen);
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        // systemd releases the id of a unit that has gone a moment later.
        match world.call(Operation::PrepareSpace { space_id: space }) {
            Outcome::Ok { .. } => break,
            Outcome::Error { message, .. } => {
                assert!(
                    Instant::now() < deadline && message.contains("in use"),
                    "{message}"
                );
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
    let data = world
        .data
        .join("spaces")
        .join(space.to_string())
        .join("data");
    assert_eq!(std::fs::metadata(&data).unwrap().uid(), chosen);
    // The name service answers the helper's account to a process that is
    // not the helper.
    let entry = getent_passwd(chosen);
    assert!(
        entry.starts_with(&format!("{}:", world.prefix.account_name(chosen))),
        "{entry:?}"
    );
    // The same name again, and many others: never the helper's id.
    let again = dynamic_uid(&user, &format!("{user}-b.service"));
    assert_ne!(again, chosen, "systemd gave the helper's id to {user}");
    for n in 0..48 {
        let other = format!("osht-dyx-{n}");
        let id = dynamic_uid(&other, &format!("{other}.service"));
        assert_ne!(id, chosen, "systemd gave the helper's id to {other}");
    }
    world.done(Operation::RemoveSpace { space_id: space });
    world.spaces.borrow_mut().clear();
    assert!(
        !getent_passwd(chosen).starts_with(&format!("{}:", world.prefix.account_name(chosen))),
        "the account went with the space"
    );
}

/// The packaged unit that writes the accounts early in the boot: systemd
/// loads it, orders it before `sysinit.target`, where every service with
/// default dependencies, one with a dynamic user too, is ordered after;
/// and run as that unit, `restore-accounts` writes the account of an id
/// the data holds (C121 (1), (3)). A real boot is not tried here.
#[test]
fn the_early_unit_writes_the_accounts_before_a_dynamic_user_can_start() {
    if !should_run() {
        return;
    }
    let world = World::new(59600, None, Vec::new());
    let space = SpaceId::new();
    world.spaces.borrow_mut().push(space);
    let data = world.call(Operation::PrepareSpace { space_id: space });
    let Outcome::Ok {
        reply: openseat_types::helper_protocol::Reply::Path { path },
    } = data
    else {
        panic!("{data:?}")
    };
    let id = std::fs::metadata(&path).unwrap().uid();
    world.accounts.borrow_mut().push(id);
    let userdb = Path::new("/run/userdb");
    let record = userdb.join(format!("{}.user", world.prefix.account_name(id)));
    assert!(record.exists());
    let (_, _, gid) = world.volume("own-volume");
    let group = userdb.join(format!("{}.group", volume_group(&world, gid)));
    assert!(group.exists());
    // As after a reboot: the accounts are gone, the data is there.
    openseat_helper::users::remove_account(userdb, &world.prefix, id);
    assert!(!record.exists());
    std::fs::remove_file(&group).unwrap();
    std::fs::remove_file(userdb.join(format!("{gid}.group"))).unwrap();

    let config = world.dir.path().join("hub.toml");
    std::fs::write(&config, &world.config).unwrap();
    let packaged = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../packaging/openseat-helper-accounts.service"),
    )
    .unwrap();
    // The test's binary and configuration, and its run directory; the
    // binary may be below /home, which the packaged unit hides. The
    // condition on the data directory names the world's, or `data_dir`.
    let unit_text = |data_dir: &Path| -> String {
        packaged
            .lines()
            .filter(|line| !line.starts_with("ConditionPathExists="))
            .map(|line| {
                if line.starts_with("ConditionDirectoryNotEmpty=") {
                    let data_dir = data_dir.display().to_string();
                    format!("{}\n", line.replace("/var/lib/openseat", &data_dir))
                } else if line.starts_with("ExecStart=") {
                    format!(
                        "ExecStart={} restore-accounts --config {} --hub-user nobody\n",
                        env!("CARGO_BIN_EXE_openseat-helper"),
                        config.display(),
                    )
                } else if line == "ProtectHome=yes" {
                    "ProtectHome=read-only\n".to_owned()
                } else {
                    format!("{line}\n")
                }
            })
            .collect()
    };
    let name = "openseat-ht-accounts.service";
    let file = Path::new("/run/systemd/system").join(name);
    world.unit_files.borrow_mut().push(file.clone());
    world.host_units.borrow_mut().push(name.to_owned());
    // While the data directory is not there yet, the unit does nothing
    // and does not fail (C128(10), C130(5)). The mount point is as the
    // package's tmpfiles.d leaves it: its directories made, and empty.
    let empty = world.dir.path().join("not-mounted");
    for dir in [
        "bundles",
        "envs",
        "builds",
        "spaces",
        "moving",
        "logs/runs",
        "runs",
    ] {
        std::fs::create_dir_all(empty.join(dir)).unwrap();
    }
    std::fs::write(&file, unit_text(&empty)).unwrap();
    systemctl(&["daemon-reload"]);
    let skipped = std::process::Command::new("systemctl")
        .args(["start", name])
        .status()
        .unwrap();
    let shown = systemctl(&["show", "--property=ConditionResult,Result", name]);
    assert!(skipped.success(), "{shown}");
    assert!(shown.contains("ConditionResult=no"), "{shown}");
    assert!(!record.exists(), "the account was written without the data");
    let _ = std::process::Command::new("systemctl")
        .args(["stop", name])
        .status();
    std::fs::write(&file, unit_text(&world.data)).unwrap();
    systemctl(&["daemon-reload"]);
    let started = std::process::Command::new("systemctl")
        .args(["start", name])
        .status()
        .unwrap();
    let shown = systemctl(&[
        "show",
        "--property=Result,DefaultDependencies,Before,After,Requires,TimeoutStartUSec",
        name,
    ]);
    let _ = std::fs::remove_file(&file);
    systemctl(&["daemon-reload"]);
    assert!(started.success(), "{shown}");
    assert!(shown.contains("Result=success"), "{shown}");
    assert!(shown.contains("DefaultDependencies=no"), "{shown}");
    let words = |property: &str| -> Vec<String> {
        shown
            .lines()
            .find_map(|l| l.strip_prefix(&format!("{property}=")))
            .unwrap_or_default()
            .split_whitespace()
            .map(str::to_owned)
            .collect()
    };
    assert!(
        words("Before").iter().any(|u| u == "sysinit.target"),
        "{shown}"
    );
    assert!(
        !words("After").iter().any(|u| u == "sysinit.target"),
        "{shown}"
    );
    // No mount is required, so none can close a cycle (C128(10)); the
    // start has a time limit.
    assert!(
        !words("Requires").iter().any(|u| u.ends_with(".mount")),
        "{shown}"
    );
    assert!(
        !words("After").iter().any(|u| u.starts_with("remote-fs")
            || u.starts_with("network")
            || u.starts_with("var-lib-openseat")),
        "{shown}"
    );
    assert!(!shown.contains("TimeoutStartUSec=infinity"), "{shown}");
    assert!(
        record.exists(),
        "restore-accounts did not write the account"
    );
    assert!(group.exists(), "nor the group of the volume");
    assert!(getent_passwd(id).starts_with(&format!("{}:", world.prefix.account_name(id))));

    // A service with a dynamic user, with the default dependencies, is
    // ordered after sysinit.target.
    let dynamic = "openseat-ht-dynamic-order.service";
    world.host_units.borrow_mut().push(dynamic.to_owned());
    let output = std::process::Command::new("systemd-run")
        .args([
            "--quiet",
            "--collect",
            "--property=DynamicUser=yes",
            "--property=RemainAfterExit=yes",
            &format!("--unit={dynamic}"),
            "/bin/true",
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let after = systemctl(&["show", "--property=After", dynamic]);
    let _ = std::process::Command::new("systemctl")
        .args(["stop", dynamic])
        .status();
    assert!(
        after
            .split_whitespace()
            .any(|u| u.trim_start_matches("After=") == "sysinit.target"),
        "{after}"
    );
    // The space and the account it restored go, also when it passed.
    world.done(Operation::RemoveSpace { space_id: space });
    world.spaces.borrow_mut().clear();
    assert!(!record.exists(), "the restored account went with the space");
}

/// No content reaches the kernel's keyrings: a run's `keyctl` fails with
/// EPERM, as systemd applies the filter (J3). The unit test only reads the
/// properties the helper writes.
#[test]
fn a_run_cannot_reach_the_kernel_keyrings() {
    if !should_run() {
        return;
    }
    let world = World::new(59500, None, Vec::new());
    let script = format!(
        "exec {} - <<'PY'\n\
         import ctypes, platform\n\
         number = {{'x86_64': 250, 'aarch64': 219}}[platform.machine()]\n\
         libc = ctypes.CDLL(None, use_errno=True)\n\
         got = libc.syscall(ctypes.c_long(number), ctypes.c_long(0), ctypes.c_long(-4), ctypes.c_long(0))\n\
         print('keyring', 'allowed' if got >= 0 else 'refused errno %d' % ctypes.get_errno())\n\
         PY\n",
        world.python.display()
    );
    let run = HostRun::new(&world, &script);
    world.spaces.borrow_mut().push(run.space);
    run.start(&world, Duration::from_secs(60));
    assert_eq!(run.ended(&world), SUCCESS, "{}", run.log(&world));
    let log = run.log(&world);
    assert!(log.contains("keyring refused errno 1"), "{log}");
    run.finish(&world, false);
    run.remove(&world);
}

// ---------------------------------------------------------------------
// The moving deadline of a run (stage 5, piece 5.2d2; C79, C91, C101).
// The Hub gives a time on the clock that counts from boot; the helper
// arms a timer of the service manager for what is left, and the timer's
// program makes the mark and stops the unit.
// ---------------------------------------------------------------------

/// Now on the clock that counts from boot, in milliseconds.
fn boot_ms() -> u64 {
    u64::try_from(openseat_helper::deadline::boot_now().as_millis()).unwrap()
}

/// Gives the run's unit a deadline `ahead` of now, as the Hub does, and
/// returns the moment it comes.
fn set_deadline(world: &World, run: &HostRun, ahead: Duration) -> Instant {
    let at = Instant::now() + ahead;
    world.done(Operation::SetDeadline {
        unit: world.run_unit(&run.instance),
        deadline_ms: boot_ms() + u64::try_from(ahead.as_millis()).unwrap(),
        grace_ms: 120_000,
    });
    at
}

/// The deadline timers that exist for `unit`.
fn deadline_timers(unit: &str) -> Vec<String> {
    let stem = unit.strip_suffix(".service").unwrap();
    systemctl(&[
        "list-units",
        "--all",
        "--type=timer",
        "--no-legend",
        "--plain",
        &format!("dl-{stem}-*"),
    ])
    .lines()
    .filter_map(|line| line.split_whitespace().next().map(str::to_owned))
    .collect()
}

/// Waits until the run has ended and says when that was, to a tenth of a
/// second.
fn ended_at(world: &World, run: &HostRun) -> (RunStatus, Instant) {
    let limit = Instant::now() + Duration::from_secs(90);
    loop {
        let status = run.status(world);
        if status != RunStatus::Running {
            return (status, Instant::now());
        }
        assert!(Instant::now() < limit, "the run did not end");
        std::thread::sleep(Duration::from_millis(100));
    }
}

const DEADLINE_END: RunStatus = RunStatus::Ended {
    end: RunEnd::Deadline,
    exit_code: None,
};

/// A run whose deadline is moved on every 5 s for 30 s and then not is
/// stopped within a second of the last deadline, and its result says
/// `deadline`: the mark beside the result and an end that is the stop's.
/// The same with a reload of the service manager in the middle, and with
/// its re-execution. The deadline is the helper's own reading of the clock
/// that counts from boot (the timer's clock may be another one, and the
/// helper arms for what is left on it).
#[test]
fn a_run_is_stopped_at_its_moving_deadline_and_its_result_says_deadline() {
    if !should_run() {
        return;
    }
    let world = World::new(59700, None, Vec::new());

    // --- moved on every 5 s for 30 s, then not ---
    let run = HostRun::new(&world, "echo started\nsleep 300\n");
    run.start(&world, Duration::from_secs(300));
    let first = Instant::now();
    let mut deadline = set_deadline(&world, &run, Duration::from_secs(12));
    while first.elapsed() < Duration::from_secs(30) {
        std::thread::sleep(Duration::from_secs(5));
        assert_eq!(
            run.status(&world),
            RunStatus::Running,
            "stopped while its deadline was moved on"
        );
        deadline = set_deadline(&world, &run, Duration::from_secs(12));
        // The timer of the earlier arming goes when the next is made.
        assert_eq!(
            deadline_timers(&world.run_unit(&run.instance)).len(),
            1,
            "one timer for the unit"
        );
    }
    let (status, at) = ended_at(&world, &run);
    assert_eq!(status, DEADLINE_END);
    let late = at.saturating_duration_since(deadline);
    assert!(
        at + Duration::from_millis(300) >= deadline && late <= Duration::from_millis(1_300),
        "the deadline came at {deadline:?} and the run ended {late:?} after it"
    );
    assert!(
        run.run_dir.join("result/deadline").exists(),
        "the mark is beside the result"
    );
    assert!(deadline_timers(&world.run_unit(&run.instance)).is_empty());
    run.finish(&world, false);
    run.remove(&world);

    // --- a reload and a re-execution of the service manager in the middle ---
    for (what, command) in [
        ("reload", "daemon-reload"),
        ("re-execution", "daemon-reexec"),
    ] {
        let run = HostRun::new(&world, "echo started\nsleep 300\n");
        run.start(&world, Duration::from_secs(300));
        let deadline = set_deadline(&world, &run, Duration::from_secs(16));
        std::thread::sleep(Duration::from_secs(5));
        systemctl(&[command]);
        assert_eq!(run.status(&world), RunStatus::Running, "after the {what}");
        assert_eq!(
            deadline_timers(&world.run_unit(&run.instance)).len(),
            1,
            "the timer is there after the {what}"
        );
        let (status, at) = ended_at(&world, &run);
        assert_eq!(status, DEADLINE_END, "after the {what}");
        let late = at.saturating_duration_since(deadline);
        assert!(
            at + Duration::from_millis(300) >= deadline && late <= Duration::from_millis(1_300),
            "after the {what} the deadline came at {deadline:?} and the run ended {late:?} after it"
        );
        run.finish(&world, false);
        run.remove(&world);
    }

    // --- a run that ends by itself after a reload has its own end ---
    // A package that is installed meanwhile reloads the service manager.
    let own = HostRun::new(&world, "echo started\nsleep 6\n");
    own.start(&world, Duration::from_secs(300));
    systemctl(&["daemon-reload"]);
    assert_eq!(own.status(&world), RunStatus::Running);
    assert_eq!(ended_at(&world, &own).0, SUCCESS, "after a reload");
    own.finish(&world, false);
    own.remove(&world);

    // --- a run that ignores the stop signal is killed 10 s later ---
    let stubborn = HostRun::new(
        &world,
        "trap '' TERM\necho started\nwhile :; do sleep 1; done\n",
    );
    stubborn.start(&world, Duration::from_secs(300));
    let deadline = set_deadline(&world, &stubborn, Duration::from_secs(3));
    let (status, at) = ended_at(&world, &stubborn);
    assert_eq!(status, DEADLINE_END);
    let after = at.saturating_duration_since(deadline);
    assert!(
        after >= Duration::from_secs(9) && after <= Duration::from_secs(14),
        "stopped by the kill after the unit's stop time, not at the deadline: {after:?}"
    );
    stubborn.finish(&world, false);
    stubborn.remove(&world);

    // --- the run's own time limit still ends it as timed out ---
    let slow = HostRun::new(&world, "echo started\nsleep 300\n");
    slow.start(&world, Duration::from_secs(3));
    set_deadline(&world, &slow, Duration::from_secs(100));
    let (status, _) = ended_at(&world, &slow);
    assert!(
        matches!(
            status,
            RunStatus::Ended {
                end: RunEnd::TimedOut,
                ..
            }
        ),
        "{status:?}"
    );
    assert!(!slow.run_dir.join("result/deadline").exists());
    // A unit that is gone is given no timer.
    let (code, message) = world.error(Operation::SetDeadline {
        unit: world.run_unit(&slow.instance),
        deadline_ms: boot_ms() + 5_000,
        grace_ms: 120_000,
    });
    assert_eq!(code, HelperErrorCode::NotFound, "{message}");
    assert!(deadline_timers(&world.run_unit(&slow.instance)).is_empty());
    slow.finish(&world, false);
    slow.remove(&world);
}

/// [5.2d3, C75] An instance's unit is given the same moving deadline as
/// a run's and is stopped at it: a timer for the unit, then the unit gone
/// within a second or two of the deadline. The program makes no mark, as an
/// instance has no result directory.
#[test]
fn an_instance_is_stopped_at_its_moving_deadline() {
    if !should_run() {
        return;
    }
    let world = World::new(59900, None, Vec::new());
    let (instance, _space, operation) =
        world.instance("echo ready\nexec sleep 300\n", Network::Deny);
    world.done(operation);
    world.wait_for_log(&instance, "ready");
    let unit = world.instance_unit(&instance);
    let first = Instant::now();
    let mut deadline = first + Duration::from_secs(12);
    for _ in 0..3 {
        deadline = Instant::now() + Duration::from_secs(12);
        world.done(Operation::SetDeadline {
            unit: unit.clone(),
            deadline_ms: boot_ms() + 12_000,
            grace_ms: 120_000,
        });
        assert_eq!(deadline_timers(&unit).len(), 1, "one timer for the unit");
        std::thread::sleep(Duration::from_secs(5));
        assert!(
            world.status(&unit).is_some(),
            "stopped while it was moved on"
        );
    }
    let limit = Instant::now() + Duration::from_secs(60);
    while world.status(&unit).is_some() {
        assert!(Instant::now() < limit, "the instance was not stopped");
        std::thread::sleep(Duration::from_millis(100));
    }
    let late = Instant::now().saturating_duration_since(deadline);
    assert!(
        late <= Duration::from_secs(4),
        "the instance ended {late:?} after its deadline"
    );
    assert!(deadline_timers(&unit).is_empty());
}

/// A run that ends by itself between the mark and the stop (held there by
/// the test) keeps its own end: it finished in the moment of its deadline.
/// A run that is stopped by the program of its deadline has the mark and
/// ends `deadline`.
#[test]
fn a_run_that_ends_by_itself_between_the_mark_and_the_stop_keeps_its_own_end() {
    if !should_run() {
        return;
    }
    let world = World::new(59800, None, Vec::new());
    let run = HostRun::new(
        &world,
        "echo started\nsleep 2\necho done > \"$OUT/index.html\"\n",
    );
    run.start(&world, Duration::from_secs(60));
    let unit = world.run_unit(&run.instance);
    let result_dir = run.run_dir.join("result");
    // The program of the deadline's timer, with its stop held until the
    // run has ended by itself.
    openseat_helper::run::deadline_reached(Some(&result_dir), &unit, &|unit| {
        let limit = Instant::now() + Duration::from_secs(30);
        while run.status(&world) == RunStatus::Running {
            assert!(Instant::now() < limit, "the run did not end by itself");
            std::thread::sleep(Duration::from_millis(100));
        }
        // What the timer's program does next: the unit is gone, and the
        // stop finds nothing to stop.
        let _ = openseat_helper::deadline::stop_unit(unit);
        Ok(())
    })
    .unwrap();
    assert!(result_dir.join("deadline").exists(), "the mark was made");
    assert_eq!(
        run.status(&world),
        SUCCESS,
        "a run that ended by itself keeps its own end, mark or no mark"
    );
    run.finish(&world, true);
    run.remove(&world);
}

/// A timer that a helper made and was killed before it stopped the earlier
/// one leaves two. The next arming leaves one, the newest.
#[test]
fn after_a_helper_killed_between_a_timer_and_the_stop_of_the_earlier_one_one_timer_is_left() {
    use openseat_helper::deadline::{Armed, Budget, SystemdTimers, TimerHost, TimerPlan};
    /// The service manager's timers, with a helper that is killed before
    /// it stops the earlier timers.
    struct Killed;
    impl TimerHost for Killed {
        fn manager_start(&self, budget: &Budget) -> Result<Duration, String> {
            SystemdTimers.manager_start(budget)
        }
        fn armed(&self, plan: &TimerPlan, budget: &Budget) -> Result<Armed, String> {
            SystemdTimers.armed(plan, budget)
        }
        fn discard(&self, unit: &str) {
            SystemdTimers.discard(unit);
        }
        fn timer_now(&self) -> Duration {
            SystemdTimers.timer_now()
        }
        fn generation(&self, service: &str) -> u64 {
            SystemdTimers.generation(service)
        }
        fn start_timer(
            &self,
            plan: &TimerPlan,
            _budget: &openseat_helper::deadline::Budget,
        ) -> Result<(), String> {
            SystemdTimers.start_timer(plan, _budget)
        }
        fn stop_earlier(
            &self,
            _service: &str,
            _keep: &str,
            _budget: &openseat_helper::deadline::Budget,
        ) -> Result<(), String> {
            Err("the helper was killed".to_owned())
        }
    }
    if !should_run() {
        return;
    }
    let world = World::new(60800, None, Vec::new());
    let run = HostRun::new(&world, "echo started\nsleep 300\n");
    run.start(&world, Duration::from_secs(300));
    let unit = world.run_unit(&run.instance);
    let helper = env!("CARGO_BIN_EXE_openseat-helper");
    let program = openseat_helper::deadline::deadline_program(
        helper,
        &world.prefix,
        &unit,
        run.run_dir.join("result").to_str(),
    );
    for _ in 0..2 {
        let killed = openseat_helper::deadline::arm_deadline(
            &Killed,
            &unit,
            boot_ms() + 60_000,
            program.clone(),
        );
        assert!(killed.is_err());
    }
    assert_eq!(
        deadline_timers(&unit).len(),
        2,
        "the killed helper left two timers"
    );
    set_deadline(&world, &run, Duration::from_secs(60));
    assert_eq!(deadline_timers(&unit).len(), 1, "the next arming left one");
    // A third arming in the same second is no refusal for its name.
    set_deadline(&world, &run, Duration::from_secs(60));
    assert_eq!(deadline_timers(&unit).len(), 1);
    world.done(Operation::Stop {
        unit: unit.clone(),
        grace_ms: 0,
    });
    run.ended(&world);
    assert!(
        deadline_timers(&unit).is_empty(),
        "the timer is bound to the unit and goes with it"
    );
    run.finish(&world, false);
    run.remove(&world);
}

/// The helper arms a deadline only for a unit of the Hub's own that is
/// going, and within the grace; the unit file the helper runs under is
/// the one it had.
#[test]
fn a_deadline_is_refused_for_a_unit_that_is_not_the_hubs_and_for_one_beyond_the_grace() {
    if !should_run() {
        return;
    }
    let world = World::new(58900, None, Vec::new());
    let run = HostRun::new(&world, "echo started\nsleep 300\n");
    run.start(&world, Duration::from_secs(300));
    let unit = world.run_unit(&run.instance);
    for name in ["sshd.service", "systemd-journald.service", "dbus.service"] {
        let (code, _) = world.error(Operation::SetDeadline {
            unit: name.to_owned(),
            deadline_ms: boot_ms() + 5_000,
            grace_ms: 120_000,
        });
        assert_eq!(code, HelperErrorCode::Invalid, "{name}");
        assert!(deadline_timers(name).is_empty());
    }
    let (code, message) = world.error(Operation::SetDeadline {
        unit: unit.clone(),
        deadline_ms: boot_ms() + 3_600_000,
        grace_ms: 120_000,
    });
    assert_eq!(code, HelperErrorCode::Invalid, "{message}");
    assert!(deadline_timers(&unit).is_empty());
    world.done(Operation::Stop {
        unit: unit.clone(),
        grace_ms: 0,
    });
    run.ended(&world);
    run.finish(&world, false);
    run.remove(&world);
}

/// C156: two helpers on one host, each with a namespace of its own and
/// overlapping ranges of unit users. Each starts an instance of its own;
/// each lists only its own; neither stops, looks at or gives a deadline
/// to the other's; and the two instances run as different users.
#[test]
fn two_namespaces_with_overlapping_ranges_share_no_unit_and_no_user() {
    if !should_run() {
        return;
    }
    // The same two ids for both, as two installations with the default
    // range would have.
    let one = World::named(58700, 58700, 58701, None, Vec::new());
    let two = World::named(58701, 58700, 58701, None, Vec::new());
    assert_ne!(one.prefix, two.prefix);
    let sleeper = "echo started\nsleep 300\n";
    let (first, _, start_one) = one.instance(sleeper, Network::Deny);
    let (second, _, start_two) = two.instance(sleeper, Network::Deny);
    one.done(start_one);
    two.done(start_two);
    let unit_one = one.instance_unit(&first);
    let unit_two = two.instance_unit(&second);
    assert_ne!(unit_one, unit_two);
    assert!(unit_one.starts_with("openseat-ns-h58700-i-"), "{unit_one}");
    assert!(unit_two.starts_with("openseat-ns-h58701-i-"), "{unit_two}");
    let listed = |world: &World| -> Vec<String> {
        let Reply::Units { units } = world.done(Operation::List) else {
            panic!()
        };
        units.into_iter().map(|u| u.unit).collect()
    };
    assert_eq!(listed(&one), std::slice::from_ref(&unit_one));
    assert_eq!(listed(&two), std::slice::from_ref(&unit_two));
    // Each runs as the id its helper chose, and the ids differ.
    let user_of = |unit: &str| {
        systemctl(&["show", "-p", "User", "--value", unit])
            .trim()
            .to_owned()
    };
    let (user_one, user_two) = (user_of(&unit_one), user_of(&unit_two));
    assert!(!user_one.is_empty() && !user_two.is_empty());
    assert_ne!(user_one, user_two, "one id was given to both installations");
    // The other's unit is not a name: no stop, no status, no deadline.
    for (world, theirs) in [(&one, &unit_two), (&two, &unit_one)] {
        let (code, message) = world.error(Operation::Stop {
            unit: theirs.clone(),
            grace_ms: 0,
        });
        assert_eq!(code, HelperErrorCode::Invalid, "{message}");
        assert!(world.status(theirs).is_none());
        let (code, _) = world.error(Operation::SetDeadline {
            unit: theirs.clone(),
            deadline_ms: boot_ms() + 5_000,
            grace_ms: 120_000,
        });
        assert_eq!(code, HelperErrorCode::Invalid);
        assert!(deadline_timers(theirs).is_empty());
    }
    assert_eq!(systemctl(&["is-active", &unit_one]).trim(), "active");
    assert_eq!(systemctl(&["is-active", &unit_two]).trim(), "active");
    // Each stops its own.
    one.done(Operation::Stop {
        unit: unit_one.clone(),
        grace_ms: 0,
    });
    assert_ne!(systemctl(&["is-active", &unit_one]).trim(), "active");
    assert_eq!(systemctl(&["is-active", &unit_two]).trim(), "active");
    two.done(Operation::Stop {
        unit: unit_two,
        grace_ms: 0,
    });
}

/// Set for the part of the test below that runs in the packaged sandbox.
const IN_PACKAGED_SANDBOX: &str = "OPENSEAT_TEST_IN_PACKAGED_SANDBOX";

/// The other tests of a hand-over run the helper in this process, which has
/// no sandbox of its own, and `scripts/host-tests.sh` starts its helpers as
/// plain root units. The installed helper has what its unit file says, with
/// the answer systemd gives to `openat2` under `RestrictSUIDSGID=yes`. So
/// this test hands a document's output over in a unit with every setting of
/// the packaged file that restricts it.
#[test]
fn an_output_is_handed_over_in_the_sandbox_of_the_packaged_helper() {
    use openseat_helper::output;
    if !should_run() {
        return;
    }
    let name = std::ffi::OsStr::new("output");
    if std::env::var_os(IN_PACKAGED_SANDBOX).is_some() {
        // The sandbox is there: this is what the other tests do not have.
        let asked = rustix::fs::openat2(
            rustix::fs::CWD,
            "/",
            rustix::fs::OFlags::PATH,
            rustix::fs::Mode::empty(),
            rustix::fs::ResolveFlags::empty(),
        );
        assert_eq!(asked.unwrap_err(), rustix::io::Errno::NOSYS);
        // The unit's own `/tmp`.
        let dir = tempfile::tempdir().unwrap();
        let top = dir.path().join(name);
        std::fs::create_dir_all(top.join("report_files")).unwrap();
        std::fs::write(top.join("report.html"), "<p>page</p>").unwrap();
        std::fs::write(top.join("report_files/style.css"), "p{}").unwrap();
        let from = Owner {
            uid: 60901,
            gid: 60901,
        };
        chown_tree(&top, from);
        let parent = std::fs::File::open(dir.path()).unwrap();
        let limits = output::OutputLimits {
            files: 100,
            bytes: 1_000_000,
        };
        let counted = output::hand_over(&parent, name, from.uid, HUB, limits).unwrap();
        assert_eq!((counted.files, counted.directories), (2, 1));
        for file in ["report.html", "report_files/style.css"] {
            let meta = std::fs::metadata(top.join(file)).unwrap();
            assert_eq!((meta.uid(), meta.mode() & 0o7777), (HUB.uid, 0o400));
        }
        // And what is hostile is refused there too.
        let next = dir.path().join("next");
        std::fs::create_dir(&next).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", next.join("passwd")).unwrap();
        chown_tree(&next, from);
        let refused = output::hand_over(&parent, "next".as_ref(), from.uid, HUB, limits);
        assert!(
            matches!(&refused, Err(output::OutputError::Refused(why)) if why.contains("a symbolic link")),
            "{refused:?}"
        );
        return;
    }

    // Where the unit can see it: not in a home directory.
    let place = tempfile::Builder::new()
        .prefix("openseat-host-test-")
        .tempdir_in("/var/lib")
        .unwrap();
    let program = place.path().join("test");
    std::fs::copy(std::env::current_exe().unwrap(), &program).unwrap();
    let packaged = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packaging");
    let packaged = std::fs::read_to_string(packaged.join("openseat-helper.service")).unwrap();
    let settings: Vec<&str> = packaged
        .lines()
        .filter(|line| {
            let restricts = ["Protect", "Private", "Restrict", "SystemCall"];
            restricts.iter().any(|key| line.starts_with(key))
                || line.starts_with("CapabilityBoundingSet=")
                || line.starts_with("NoNewPrivileges=")
                || line.starts_with("LockPersonality=")
                || line.starts_with("MemoryDenyWriteExecute=")
        })
        .collect();
    assert!(settings.contains(&"RestrictSUIDSGID=yes"), "{settings:?}");
    let ran = std::process::Command::new("systemd-run")
        .args(["--quiet", "--wait", "--pipe", "--collect"])
        .args(settings.iter().map(|line| format!("--property={line}")))
        .arg(format!("--setenv={IN_PACKAGED_SANDBOX}=1"))
        .arg(&program)
        .args(["--exact", "--nocapture"])
        .arg("an_output_is_handed_over_in_the_sandbox_of_the_packaged_helper")
        .output()
        .unwrap();
    let said =
        String::from_utf8_lossy(&ran.stdout).into_owned() + &String::from_utf8_lossy(&ran.stderr);
    assert!(ran.status.success(), "{said}");
    assert!(
        said.contains("1 passed"),
        "the part in the unit ran: {said}"
    );
}
