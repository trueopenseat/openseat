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

use openseat_helper::files::Owner;
use openseat_helper::host::{self, Accounts};
use openseat_helper::log::{Log, Record};
use openseat_helper::probe;
use openseat_helper::request::{Caller, Helper, Policy};
use openseat_helper::systemd::Bus;
use openseat_helper::unit::Host;
use openseat_types::config::{HubConfig, Protection};
use openseat_types::helper_protocol::{
    ENV_FILE_NAME, HelperErrorCode, Operation, Outcome, PROTOCOL_VERSION, ProbeCheck, ProbeOutcome,
    Procedure, Reply, Request, UnitInfo, UnitState,
};
use openseat_types::id::{BuildId, BundleId, InstanceId, SpaceId};
use openseat_types::paths::{build_unit, instance_unit};
use openseat_types::settings::Network;
use openseat_types::spec::Limits;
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
    ["/usr/local/bin/python3", "/usr/bin/python3"]
        .iter()
        .map(PathBuf::from)
        .find(|p| p.is_file())
        .map(|p| std::fs::canonicalize(p).unwrap())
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
    data: PathBuf,
    run: PathBuf,
    helper: Helper,
    records: Arc<Mutex<Vec<Record>>>,
    python: PathBuf,
    next: std::cell::Cell<u64>,
    units: std::cell::RefCell<Vec<String>>,
}

impl World {
    /// `first_id` starts a range of 100 user ids no other test uses, so
    /// that tests that run one after another never share a unit user.
    fn new(first_id: u32, uv: Option<&str>, build_env: Vec<(String, String)>) -> Self {
        // On the real filesystem: units bind these paths by name.
        let dir = tempfile::Builder::new()
            .prefix("openseat-host-test")
            .tempdir_in("/var/tmp")
            .unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let data = dir.path().join("data");
        // Short: an instance's socket path has little room.
        let run = PathBuf::from(format!("/run/openseat-ht-{first_id}"));
        let _ = std::fs::remove_dir_all(&run);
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
        chown_tree(&data, HUB);
        chown_tree(&run, HUB);
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o700)).unwrap();
        for dir in [&run, &run.join("i")] {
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
        let config = HubConfig::parse(&format!(
            "[server]\nhub_host = \"hub.example.com\"\ndata_dir = \"{}\"\nkeys_dir = \"{}\"\n\
             [content]\nmode = \"subdomain\"\ndomain = \"example-apps.com\"\n\
             [isolation]\nuid_range = [{first_id}, {}]\n\
             [limits]\ncpu = 4\nmemory = \"4GiB\"\npids = 512\n\
             [builds]\ncpu = 2\nmemory = \"1GiB\"\ntimeout = \"2m\"\n\
             [[interpreters.python]]\nversion = \"3\"\npath = \"{}\"\n\
             [tools]\nuv = \"{}\"\n",
            data.display(),
            dir.path().join("keys").display(),
            first_id + 99,
            python.display(),
            uv_path.display(),
        ))
        .unwrap();
        let accounts = Accounts::parse(
            "root:x:0:0::/root:/bin/sh\nopenseat:x:60001:60001::/:/usr/sbin/nologin\n",
            "root:x:0:\nopenseat:x:60001:\n",
        );
        let policy = Policy::from_config(
            &config,
            &run,
            &accounts,
            "openseat",
            Host {
                launcher: PathBuf::from(env!("CARGO_BIN_EXE_openseat-helper")),
                addresses: host::addresses().unwrap(),
                build_env,
            },
        )
        .unwrap();
        let (log, records) = Log::memory();
        let bus = Bus::connect().expect("the system bus of a host with systemd");
        Self {
            helper: Helper::new(policy, Box::new(bus), log),
            dir,
            data,
            run,
            records,
            python,
            next: std::cell::Cell::new(1),
            units: std::cell::RefCell::default(),
        }
    }

    fn call(&self, operation: Operation) -> Outcome {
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
        self.helper.handle(&request, caller).outcome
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
        let instance = InstanceId::new();
        let space = SpaceId::new();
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
        self.units.borrow_mut().push(instance_unit(&instance));
        let operation = Operation::StartInstance {
            instance_id: instance.clone(),
            space_id: space,
            bundle_path: bundle.clone(),
            env_path: env,
            interpreter_path: self.python.clone(),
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
        };
        (instance, space, operation)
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
    fn drop(&mut self) {
        // Units outlive the helper by design; a test must end its own.
        for unit in self.units.borrow().iter() {
            let _ = self.call(Operation::Stop {
                unit: unit.clone(),
                grace_ms: 0,
            });
        }
        let _ = std::fs::remove_dir_all(&self.run);
        let _ = &self.dir;
    }
}

fn systemctl(args: &[&str]) -> String {
    let output = std::process::Command::new("systemctl")
        .args(args)
        .output()
        .expect("systemctl runs");
    String::from_utf8_lossy(&output.stdout).into_owned() + &String::from_utf8_lossy(&output.stderr)
}

fn controllers_missing() -> Vec<&'static str> {
    let enabled = std::fs::read_to_string("/sys/fs/cgroup/system.slice/cgroup.controllers")
        .or_else(|_| std::fs::read_to_string("/sys/fs/cgroup/cgroup.controllers"))
        .unwrap_or_default();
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
    let unit = instance_unit(&instance);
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
    world.helper = Helper::new(policy, Box::new(Bus::connect().unwrap()), log);
    world.records = records;

    let (instance, _, operation) = world.instance("echo must-not-run\n", Network::Deny);
    let (code, message) = world.error(operation);
    assert_eq!(code, HelperErrorCode::Failed);
    assert!(message.contains("status 217"), "{message}");
    assert!(message.contains("libnss-systemd"), "{message}");
    assert!(world.status(&instance_unit(&instance)).is_none());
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
    let fake_uv = "#!/bin/sh\n\
        echo \"step=$1 uid=$(id -u) cert=$SSL_CERT_FILE proxy=$HTTPS_PROXY\"\n\
        cat \"$SSL_CERT_FILE\"\n\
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
    chown_tree(&build_dir, HUB);
    let unit = build_unit(build);
    world.units.borrow_mut().push(unit.clone());

    world.done(Operation::PrepareBuild {
        build_id: build,
        environment_key: key.clone(),
    });
    let build_user = std::fs::metadata(&build_dir).unwrap().uid();
    assert!((60400..60500).contains(&build_user));
    world.done(Operation::StartBuild {
        build_id: build,
        lockfile: build_dir.join("project/uv.lock"),
        interpreter_path: world.python.clone(),
        environment_key: key.clone(),
        procedure: Procedure::PythonUvLock,
        proxy_port: 40123,
    });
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
            "step=venv uid={build_user} cert={ca} proxy=http://127.0.0.1:40123"
        )),
        "{log}"
    );
    assert!(log.contains("step=sync"), "{log}");
    assert!(log.contains("the operator's certificates"), "{log}");
    assert!(!log.contains("wrote-usr"), "{log}");
    assert!(!log.contains("saw-data-dir"), "{log}");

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
        assert_ne!(
            outcome_of(&checks, name).outcome,
            ProbeOutcome::Unknown,
            "`{name}`: {}",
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
    // The gaps the experiments found. They are reported, never hidden;
    // when one is closed this test says so and must be changed.
    for name in [
        "listen-tcp",
        "abstract-socket-host",
        "peer-abstract-socket",
        "build-connect-other-loopback-port",
        "build-listen-tcp",
    ] {
        let check = outcome_of(&checks, name);
        eprintln!("KNOWN GAP `{name}`: {:?}: {}", check.outcome, check.detail);
        assert_eq!(
            check.outcome,
            ProbeOutcome::Allowed,
            "`{name}` is refused on this host: the gap recorded in the experiments is closed \
             here; update this test and the documents"
        );
    }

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
    let units = systemctl(&["list-units", "--all", "--no-legend", "openseat-p-*"]);
    assert!(units.trim().is_empty(), "{units}");
    for id in 60500..60600 {
        assert!(
            !Path::new(&format!("/run/userdb/{id}.user")).exists(),
            "{id}"
        );
    }
}
