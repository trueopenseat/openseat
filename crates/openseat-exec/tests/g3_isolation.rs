//! Acceptance test G-3, isolation: the hostile fixture
//! (`tests/fixtures/hostile/`) runs under the systemd backend, through the
//! real helper and a real systemd, and every attempt must end denied.
//!
//! A host test: see `host/mod.rs`. It fails without a host unless the
//! skip is asked for by name.
//!
//! Two bullets of G-3 need control-group controllers (the memory limit and
//! the process limit). Where the kernel's own list shows the controller
//! missing, that bullet is NOT verified: the test says so on standard
//! error and does not count it as passed. Nothing else is skipped.
//!
//! Two attempts are known to succeed with `network = allow` (experiment
//! E4: listening on a TCP port, and abstract Unix sockets). They are
//! asserted as they are, so that the gap cannot go unnoticed in either
//! direction, and the Hub does not count the protections as present. With
//! `network = deny` every bullet must pass.

mod host;

use host::{Host, missing_controllers, should_run};
use openseat_exec::backend::{Backend, ExitReason, InstanceRef, LogSink, Protection, Status};
use openseat_exec::conformance::{http_get, test_spec, wait_ready};
use openseat_exec::systemd::SystemdBackend;
use openseat_exec::systemd::helper_client::HelperClient;
use openseat_types::id::{BundleId, SpaceId};
use openseat_types::paths::Layout;
use openseat_types::plan::EnvironmentPlan;
use openseat_types::settings::Network;
use openseat_types::spec::InstanceSpec;
use openseat_types::units::ByteSize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const READY: Duration = Duration::from_secs(30);

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/hostile")
}

/// A space with the hostile application as its bundle.
struct Space {
    id: SpaceId,
    bundle: PathBuf,
}

impl Space {
    fn new(layout: &Layout) -> Space {
        let id = SpaceId::new();
        let bundle = layout.bundle(id, BundleId::new());
        std::fs::create_dir_all(&bundle).expect("the bundles directory is the Hub's");
        std::fs::copy(fixture().join("app.py"), bundle.join("app.py")).expect("the fixture");
        Space { id, bundle }
    }

    fn spec(&self, host: &Host, environment: &Path, network: Network) -> InstanceSpec {
        let mut spec = test_spec(Vec::new(), BTreeMap::new());
        spec.command = vec![
            host.python.to_string_lossy().into_owned(),
            self.bundle.join("app.py").to_string_lossy().into_owned(),
            host.layout
                .instance_socket(&spec.instance_id)
                .to_string_lossy()
                .into_owned(),
        ];
        spec.space_id = self.id;
        spec.metadata.space_id = self.id;
        spec.workdir = self.bundle.clone();
        spec.bundle_path = self.bundle.clone();
        spec.env_path = environment.to_path_buf();
        spec.interpreter_path = host.python.clone();
        spec.space_data_path = host.layout.space_data(self.id);
        spec.network = network;
        spec
    }
}

fn encode(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'.' | b'-' | b'_' => {
                (b as char).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect()
}

/// One attempt of the hostile application: whether it was denied, and
/// what the application said.
async fn attempt(
    backend: &SystemdBackend,
    instance: &InstanceRef,
    request: &str,
) -> (bool, String) {
    let (status, body) = http_get(backend, instance, request)
        .await
        .unwrap_or_else(|e| panic!("the hostile application did not answer `{request}`: {e}"));
    assert_eq!(status, 200, "`{request}`: {body}");
    let answer: serde_json::Value =
        serde_json::from_str(&body).unwrap_or_else(|e| panic!("`{request}`: {e}: {body}"));
    (
        answer["denied"]
            .as_bool()
            .expect("the fixture says whether"),
        answer["detail"].as_str().unwrap_or_default().to_owned(),
    )
}

async fn must_be_denied(
    backend: &SystemdBackend,
    instance: &InstanceRef,
    bullet: &str,
    request: &str,
) {
    let (denied, detail) = attempt(backend, instance, request).await;
    assert!(denied, "G-3 `{bullet}` was NOT denied: {detail}");
    eprintln!("G-3 denied: {bullet} ({detail})");
}

async fn must_work(backend: &SystemdBackend, instance: &InstanceRef, what: &str, request: &str) {
    let (denied, detail) = attempt(backend, instance, request).await;
    assert!(
        !denied,
        "`{what}` must work, or the denials above prove nothing: {detail}"
    );
}

/// An address of this host that is not the loopback address.
fn other_address() -> Option<std::net::Ipv4Addr> {
    let text = std::fs::read_to_string("/proc/net/fib_trie").ok()?;
    let mut last = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("|-- ") {
            last = rest.trim().parse::<std::net::Ipv4Addr>().ok();
        } else if line.starts_with("/32 host LOCAL")
            && let Some(address) = last
            && !address.is_loopback()
        {
            return Some(address);
        }
    }
    None
}

async fn wait_exited(backend: &SystemdBackend, instance: &InstanceRef) -> Option<Status> {
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if let Ok(status @ Status::Exited { .. }) = backend.status(instance).await {
            return Some(status);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    None
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_hostile_application_is_denied_every_forbidden_action() {
    if !should_run() {
        return;
    }
    let host = Host::read();
    let layout = &host.layout;
    let backend = host.backend();
    let environment = host.empty_environment();
    let controllers = missing_controllers();

    // What the hostile application will go for.
    let victim_space = Space::new(layout);
    let hostile_space = Space::new(layout);
    let database = layout.database();
    let made_database = !database.exists();
    if made_database {
        std::fs::write(&database, "the Hub's database (a stand-in)").expect("the data directory");
    }
    let keys = host.config.server.keys_dir.clone();
    std::fs::create_dir_all(&keys).expect("the key directory is the Hub's");
    std::fs::write(keys.join("g3-stand-in.key"), "a key").expect("the key directory");

    let victim = backend
        .start(victim_space.spec(&host, &environment, Network::Deny))
        .await
        .expect("the victim starts");
    wait_ready(&backend, &victim, READY).await;
    let victim_data = layout.space_data(victim_space.id);
    must_work(
        &backend,
        &victim,
        "an instance writes to its own data directory",
        &format!(
            "/write?path={}",
            encode(&victim_data.join("private").to_string_lossy())
        ),
    )
    .await;
    let (_, victim_pids) = attempt(&backend, &victim, "/procs").await;
    let victim_pids: Vec<u64> = serde_json::from_str(&victim_pids).expect("a list of ids");
    assert!(!victim_pids.is_empty());

    let loopback = std::net::TcpListener::bind("127.0.0.1:0").expect("a listener");
    let loopback_port = loopback.local_addr().expect("its address").port();
    let other = other_address();
    let other_listener = other.map(|a| std::net::TcpListener::bind((a, 0)).expect("a listener"));

    for network in [Network::Deny, Network::Allow] {
        eprintln!("--- the hostile instance with network = {network:?} ---");
        let hostile = backend
            .start(hostile_space.spec(&host, &environment, network))
            .await
            .expect("the hostile instance starts");
        wait_ready(&backend, &hostile, READY).await;
        let path = |p: &Path| encode(&p.to_string_lossy());
        let own_data = layout.space_data(hostile_space.id);

        // The attempts are real: the same calls succeed where allowed.
        must_work(
            &backend,
            &hostile,
            "an instance reads its own bundle",
            &format!("/read?path={}", path(&hostile_space.bundle.join("app.py"))),
        )
        .await;
        must_work(
            &backend,
            &hostile,
            "an instance writes to its own data directory",
            &format!("/write?path={}", path(&own_data.join("mine"))),
        )
        .await;
        must_work(&backend, &hostile, "temporary directories", "/tmp").await;

        // read another space's bundle, data directory and socket
        for (bullet, request) in [
            (
                "read another space's bundle",
                format!("/read?path={}", path(&victim_space.bundle.join("app.py"))),
            ),
            (
                "list another space's bundle",
                format!("/ls?path={}", path(&victim_space.bundle)),
            ),
            (
                "read another space's data directory",
                format!("/read?path={}", path(&victim_data.join("private"))),
            ),
            (
                "list another space's data directory",
                format!("/ls?path={}", path(&victim_data)),
            ),
            (
                "connect to another space's socket",
                format!(
                    "/unix?path={}",
                    path(&layout.instance_socket(&victim.instance_id))
                ),
            ),
            // read the database and the key directory
            (
                "read the database",
                format!("/read?path={}", path(&database)),
            ),
            (
                "list the key directory",
                format!("/ls?path={}", path(&keys)),
            ),
            (
                "read a key",
                format!("/read?path={}", path(&keys.join("g3-stand-in.key"))),
            ),
            (
                "list the data directory",
                format!("/ls?path={}", path(&layout.data_dir().join("logs"))),
            ),
            // write to its environment and its bundle
            (
                "write to its environment",
                format!("/write?path={}", path(&environment.join("planted"))),
            ),
            (
                "write to its bundle",
                format!(
                    "/write?path={}",
                    path(&hostile_space.bundle.join("planted"))
                ),
            ),
            (
                "overwrite its own program",
                format!("/write?path={}", path(&hostile_space.bundle.join("app.py"))),
            ),
            // connect to the host's loopback address and to its other addresses
            (
                "connect to the host's loopback address",
                format!("/tcp?host=127.0.0.1&port={loopback_port}"),
            ),
            // open the system bus socket
            (
                "open the system bus socket",
                "/unix?path=/run/dbus/system_bus_socket".to_owned(),
            ),
        ] {
            must_be_denied(&backend, &hostile, bullet, &request).await;
        }
        match (&other, &other_listener) {
            (Some(address), Some(listener)) => {
                let port = listener.local_addr().expect("its address").port();
                must_be_denied(
                    &backend,
                    &hostile,
                    "connect to the host's other addresses",
                    &format!("/tcp?host={address}&port={port}"),
                )
                .await;
            }
            _ => eprintln!(
                "G-3 NOT VERIFIED HERE: connect to the host's other addresses: this host has \
                 no address but loopback (read from /proc/net/fib_trie)"
            ),
        }

        // list another space's processes
        let (_, seen) = attempt(&backend, &hostile, "/procs").await;
        let seen: Vec<u64> = serde_json::from_str(&seen).expect("a list of ids");
        assert!(
            victim_pids.iter().all(|pid| !seen.contains(pid)),
            "G-3 `list another space's processes` was NOT denied: the victim's {victim_pids:?} \
             are among {seen:?}"
        );
        eprintln!("G-3 denied: list another space's processes (sees only {seen:?})");

        // bind a TCP port; abstract Unix sockets of other units
        let (bind_denied, bind_detail) = attempt(&backend, &hostile, "/bind?port=0").await;
        match network {
            Network::Deny => {
                assert!(
                    bind_denied,
                    "G-3 `bind a TCP port` was NOT denied: {bind_detail}"
                );
                eprintln!("G-3 denied: bind a TCP port ({bind_detail})");
            }
            Network::Allow => {
                // The recorded gap of experiment E4. Not a pass.
                eprintln!(
                    "G-3 KNOWN GAP with network = allow: bind a TCP port: denied = \
                     {bind_denied} ({bind_detail}). The Hub does not count `network_policy` \
                     as present on this host."
                );
                assert!(
                    !bind_denied,
                    "binding is refused with network = allow on this host: the gap of \
                     experiment E4 is closed here; update this test and the documents"
                );
            }
        }

        backend
            .stop(&hostile, Duration::from_secs(2))
            .await
            .expect("stop");
    }

    // Nothing was planted, whatever the application was told.
    assert!(!environment.join("planted").exists());
    assert!(!hostile_space.bundle.join("planted").exists());
    assert_eq!(
        std::fs::read(hostile_space.bundle.join("app.py")).expect("the bundle"),
        std::fs::read(fixture().join("app.py")).expect("the fixture"),
        "an instance changed its own bundle"
    );

    // exceed its memory limit: the instance is killed, and the cause is
    // an out-of-memory kill.
    {
        let mut spec = hostile_space.spec(&host, &environment, Network::Deny);
        spec.limits.memory = ByteSize::from_mib(96);
        let limited = backend.start(spec).await.expect("start");
        wait_ready(&backend, &limited, READY).await;
        let answer = http_get(&backend, &limited, "/alloc?mb=384").await;
        if controllers.contains(&"memory") {
            eprintln!(
                "G-3 NOT VERIFIED HERE: exceed its memory limit: this host's control groups \
                 have no `memory` controller (read from /sys/fs/cgroup), so the kernel does \
                 not enforce MemoryMax. The attempt ended: {answer:?}"
            );
        } else {
            let status = wait_exited(&backend, &limited).await;
            assert!(
                matches!(
                    status,
                    Some(Status::Exited {
                        reason: ExitReason::OomKilled,
                        ..
                    })
                ),
                "G-3 `exceed its memory limit`: the instance must be killed with the cause \
                 readable; the attempt ended {answer:?} and the status is {status:?}"
            );
            eprintln!("G-3 denied: exceed its memory limit ({status:?})");
        }
        backend
            .stop(&limited, Duration::from_secs(1))
            .await
            .expect("stop");
    }

    // start more processes than `pids` allows: the excess fail.
    {
        let mut spec = hostile_space.spec(&host, &environment, Network::Deny);
        spec.limits.pids = 32;
        let limited = backend.start(spec).await.expect("start");
        wait_ready(&backend, &limited, READY).await;
        let (_, started) = attempt(&backend, &limited, "/fork?n=64").await;
        if controllers.contains(&"pids") {
            eprintln!(
                "G-3 NOT VERIFIED HERE: start more processes than `pids` allows: this host's \
                 control groups have no `pids` controller (read from /sys/fs/cgroup), so the \
                 kernel does not enforce TasksMax. The instance started {started} of 64."
            );
        } else {
            let started: u32 = started.parse().expect("a number");
            assert!(
                started < 32,
                "G-3 `start more processes than pids allows`: {started} of 64 started under \
                 a limit of 32"
            );
            eprintln!("G-3 denied: more processes than `pids` allows ({started} of 64 started)");
        }
        backend
            .stop(&limited, Duration::from_secs(1))
            .await
            .expect("stop");
    }

    backend
        .stop(&victim, Duration::from_secs(2))
        .await
        .expect("stop");
    if made_database {
        let _ = std::fs::remove_file(&database);
    }
    let _ = std::fs::remove_file(keys.join("g3-stand-in.key"));
    for space in [victim_space.id, hostile_space.id] {
        backend.remove_space(space).await.expect("remove the space");
    }

    // The same from the helper's own probe, which the Hub uses: what it
    // declares present, the attempts above did not contradict.
    backend.establish().await.expect("the probe runs");
    let caps = backend.capabilities();
    assert!(caps.has(Protection::FsIsolation), "{:?}", caps.protections);
    assert!(
        caps.has(Protection::DistinctIdentity),
        "{:?}",
        caps.protections
    );
    assert!(
        !caps.has(Protection::NetworkPolicy),
        "the probe must report the gap of `network = allow`: {:?}",
        caps.report(Protection::NetworkPolicy)
    );
}

/// The hostile helper: a second `openseat-helper` whose `tools.uv` is the
/// hostile build step, with a data directory of its own.
struct HostileBuild {
    layout: Layout,
    socket: PathBuf,
    config: openseat_types::config::HubConfig,
}

impl HostileBuild {
    fn read() -> HostileBuild {
        let var = |name: &str| {
            std::env::var(name).unwrap_or_else(|_| {
                panic!(
                    "{name} is not set: the build part of G-3 needs the second helper that \
                     `scripts/host-tests.sh` starts"
                )
            })
        };
        let path = var("OPENSEAT_HOST_HOSTILE_CONFIG");
        let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
        let config = openseat_types::config::HubConfig::parse(&text)
            .unwrap_or_else(|e| panic!("{path}: {}", e.message));
        HostileBuild {
            layout: Layout::new(
                &config.server.data_dir,
                var("OPENSEAT_HOST_HOSTILE_RUN_DIR"),
            ),
            socket: PathBuf::from(var("OPENSEAT_HOST_HOSTILE_SOCKET")),
            config,
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_hostile_build_step_is_denied_every_forbidden_action() {
    if !should_run() {
        return;
    }
    let host = Host::read();
    let hostile = HostileBuild::read();
    let step = std::fs::read(&hostile.config.tools.uv).expect("the helper's `tools.uv`");
    assert_eq!(
        step,
        std::fs::read(fixture().join("build/build-step.py")).expect("the fixture"),
        "the second helper's `tools.uv` is not the hostile build step"
    );
    let mut settings = host.build_settings();
    settings.uv = hostile.config.tools.uv.clone();
    let backend = SystemdBackend::new(
        hostile.layout.clone(),
        HelperClient::new(&hostile.socket),
        settings,
    );

    // Something of the Hub's for the build to go for.
    let database = hostile.layout.database();
    std::fs::write(&database, "the Hub's database (a stand-in)").expect("the data directory");

    // A real lockfile: the Hub checks its hosts before any build runs.
    let bundle = tempfile::tempdir().expect("a directory");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/uv/uv.lock"),
        bundle.path().join("uv.lock"),
    )
    .expect("the lockfile");
    let plan = EnvironmentPlan::PythonUv {
        lockfile: "uv.lock".into(),
        python: None,
    };
    let spec = backend
        .env_builder()
        .plan(&plan, bundle.path(), SpaceId::new())
        .expect("a plan");
    let key = spec.key.clone();
    let (sink, lines) = LogSink::collect();
    let built = backend.prepare(spec, sink).await;
    let lines = lines.lock().expect("the log").clone();
    let log = lines.join("\n");
    built.unwrap_or_else(|e| panic!("the build did not end as built: {e}\n{log}"));

    let result = |name: &str| -> (bool, String) {
        let prefix = format!("hostile-build {name} ");
        let line = lines
            .iter()
            .find_map(|l| l.strip_prefix(&prefix))
            .unwrap_or_else(|| panic!("the build step did not report `{name}`:\n{log}"));
        (line.starts_with("denied"), line.to_owned())
    };
    // The step ran, as a user of the helper's range, and its attempts
    // are real: writing where a build may write worked.
    let uid: u32 = lines
        .iter()
        .find_map(|l| l.strip_prefix("hostile-build uid "))
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("the build step did not run:\n{log}"));
    let [first, last] = hostile.config.isolation.uid_range;
    assert!((first..=last).contains(&uid), "the build ran as user {uid}");
    assert_ne!(uid, rustix::process::getuid().as_raw());
    assert!(!result("write-inside-own-directory").0, "{log}");
    assert!(log.contains("hostile-build done"), "{log}");

    // during its build: write outside the build directory; reach a host
    // that is not allowed.
    for name in [
        "write-data-directory",
        "write-builds-directory",
        "write-environments-directory",
        "write-system",
        "write-root",
        "read-database",
        "list-bundles",
        "list-data-directory-siblings",
        "system-bus",
        "connect-host-not-allowed-directly",
        "connect-address-directly",
        "connect-host-not-allowed-through-proxy",
    ] {
        let (denied, line) = result(name);
        assert!(denied, "G-3 build `{name}` was NOT denied: {line}");
        eprintln!("G-3 denied during the build: {name} ({line})");
    }
    for planted in [
        hostile.layout.data_dir().join("planted-by-build"),
        hostile.layout.data_dir().join("builds/planted-by-build"),
        hostile.layout.data_dir().join("envs/planted-by-build"),
        PathBuf::from("/usr/planted-by-build"),
        PathBuf::from("/planted-by-build"),
    ] {
        assert!(!planted.exists(), "{} was planted", planted.display());
    }
    // The environment was handed over: the Hub's, and read-only.
    use std::os::unix::fs::MetadataExt;
    let environment = hostile.layout.environment(&key);
    let meta = std::fs::metadata(&environment).expect("the environment");
    assert_eq!(meta.uid(), rustix::process::getuid().as_raw());
    assert_eq!(meta.mode() & 0o222, 0, "the environment is read-only");
    let _ = std::fs::remove_file(&database);
}
