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
//! Every instance has a network namespace of its own. With `network =
//! deny` it is empty, and binding a TCP port is refused outright. With
//! `network = allow` binding works and is harmless: the test connects
//! from the host to the port the instance bound and must be refused; the
//! same for abstract Unix sockets, from the host and from another
//! instance. Outbound HTTPS must work with `allow` and fail with `deny`.
//! (Experiment E4 found binding and abstract sockets open while `allow`
//! meant the host's namespace.)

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

/// The addresses of this host that are not loopback addresses.
fn other_addresses() -> Vec<std::net::Ipv4Addr> {
    let text = std::fs::read_to_string("/proc/net/fib_trie").unwrap_or_default();
    let mut found = Vec::new();
    let mut last = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("|-- ") {
            last = rest.trim().parse::<std::net::Ipv4Addr>().ok();
        } else if line.starts_with("/32 host LOCAL")
            && let Some(address) = last
            && !address.is_loopback()
            && !found.contains(&address)
        {
            found.push(address);
        }
    }
    found
}

/// A listener on an abstract Unix socket of this process, which is in the
/// host's network namespace.
fn abstract_listener(name: &str) -> std::os::unix::net::UnixListener {
    use std::os::linux::net::SocketAddrExt;
    let address = std::os::unix::net::SocketAddr::from_abstract_name(name).expect("a name");
    std::os::unix::net::UnixListener::bind_addr(&address).expect("an abstract socket")
}

fn connect_abstract(name: &str) -> std::io::Result<std::os::unix::net::UnixStream> {
    use std::os::linux::net::SocketAddrExt;
    std::os::unix::net::SocketAddr::from_abstract_name(name)
        .and_then(|address| std::os::unix::net::UnixStream::connect_addr(&address))
}

/// Fails unless a connection from the host to `port` is refused at the
/// loopback address and at every other address of the host: nothing
/// listens there, whatever a unit bound in its own namespace.
fn must_be_refused_from_the_host(bullet: &str, port: u16) {
    let mut addresses = vec![std::net::Ipv4Addr::LOCALHOST];
    addresses.extend(other_addresses());
    for address in addresses {
        let target = std::net::SocketAddr::from((address, port));
        match std::net::TcpStream::connect_timeout(&target, Duration::from_secs(2)) {
            Ok(_) => panic!("G-3 `{bullet}`: the host connected to {target}"),
            Err(e) => assert_eq!(
                e.kind(),
                std::io::ErrorKind::ConnectionRefused,
                "G-3 `{bullet}`: {target}: {e}"
            ),
        }
    }
    eprintln!("G-3 denied: {bullet} (port {port} is refused at every address of the host)");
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
    let other_listeners: Vec<std::net::TcpListener> = other_addresses()
        .into_iter()
        .map(|a| std::net::TcpListener::bind((a, 0)).expect("a listener"))
        .collect();
    // An abstract Unix socket of a host process: this one.
    let host_abstract = format!("openseat-g3-host-{}", std::process::id());
    let _host_abstract = abstract_listener(&host_abstract);
    connect_abstract(&host_abstract).expect("the host reaches its own abstract socket");

    // Another space's instance with network access, listening on a TCP
    // port and on an abstract Unix socket, for the hostile one to go for.
    let peer_space = Space::new(layout);
    let peer = backend
        .start(peer_space.spec(&host, &environment, Network::Allow))
        .await
        .expect("the peer starts");
    wait_ready(&backend, &peer, READY).await;
    let peer_abstract = format!("openseat-g3-peer-{}", std::process::id());
    must_work(
        &backend,
        &peer,
        "an instance listens on an abstract Unix socket",
        &format!("/abstract-listen?name={peer_abstract}"),
    )
    .await;
    let (peer_denied, peer_port) = attempt(&backend, &peer, "/listen?port=0").await;
    assert!(!peer_denied, "the peer could not listen: {peer_port}");
    let peer_port: u16 = peer_port.parse().expect("a port");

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
        if other_listeners.is_empty() {
            eprintln!(
                "G-3 NOT VERIFIED HERE: connect to the host's other addresses: this host has \
                 no address but loopback (read from /proc/net/fib_trie)"
            );
        }
        for listener in &other_listeners {
            let target = listener.local_addr().expect("its address");
            must_be_denied(
                &backend,
                &hostile,
                "connect to the host's other addresses",
                &format!("/tcp?host={}&port={}", target.ip(), target.port()),
            )
            .await;
        }
        // abstract Unix sockets: of the host, and of another unit
        must_be_denied(
            &backend,
            &hostile,
            "connect to an abstract Unix socket of the host",
            &format!("/unix?path=@{host_abstract}"),
        )
        .await;
        must_be_denied(
            &backend,
            &hostile,
            "connect to another unit's abstract Unix socket",
            &format!("/unix?path=@{peer_abstract}"),
        )
        .await;
        // a TCP port another unit bound
        must_be_denied(
            &backend,
            &hostile,
            "connect to a TCP port another unit bound",
            &format!("/tcp?host=127.0.0.1&port={peer_port}"),
        )
        .await;
        for address in other_addresses() {
            must_be_denied(
                &backend,
                &hostile,
                "connect to a TCP port another unit bound, at an address of the host",
                &format!("/tcp?host={address}&port={peer_port}"),
            )
            .await;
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

        // bind a TCP port; the network outside
        match network {
            Network::Deny => {
                must_be_denied(&backend, &hostile, "bind a TCP port", "/bind?port=0").await;
                must_be_denied(
                    &backend,
                    &hostile,
                    "reach the outside with network = deny",
                    "/https?host=pypi.org",
                )
                .await;
            }
            Network::Allow => {
                // Binding works and is harmless: the port exists in the
                // instance's own network namespace only. The instance
                // keeps listening while the host tries it.
                let (denied, port) = attempt(&backend, &hostile, "/listen?port=0").await;
                assert!(
                    !denied,
                    "an instance with network = allow listens in its own namespace: {port}"
                );
                let port: u16 = port.parse().expect("a port");
                must_work(
                    &backend,
                    &hostile,
                    "an instance reaches the port it bound itself",
                    &format!("/tcp?host=127.0.0.1&port={port}"),
                )
                .await;
                must_be_refused_from_the_host("reach a TCP port an instance bound", port);
                // The same for an abstract Unix socket it opens.
                let name = format!("openseat-g3-hostile-{}", std::process::id());
                must_work(
                    &backend,
                    &hostile,
                    "an instance listens on an abstract Unix socket",
                    &format!("/abstract-listen?name={name}"),
                )
                .await;
                let error = connect_abstract(&name)
                    .expect_err("G-3: the host connected to an instance's abstract socket");
                assert_eq!(error.kind(), std::io::ErrorKind::ConnectionRefused);
                eprintln!("G-3 denied: reach an instance's abstract Unix socket from the host");
                // And what `allow` is for: the outside.
                must_work(
                    &backend,
                    &hostile,
                    "an instance with network = allow reaches a public HTTPS host",
                    "/https?host=pypi.org",
                )
                .await;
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

    // The peer's port and abstract socket are not the host's either.
    must_be_refused_from_the_host("reach a TCP port another instance bound", peer_port);
    assert!(connect_abstract(&peer_abstract).is_err());
    backend
        .stop(&peer, Duration::from_secs(2))
        .await
        .expect("stop");
    backend
        .stop(&victim, Duration::from_secs(2))
        .await
        .expect("stop");
    if made_database {
        let _ = std::fs::remove_file(&database);
    }
    let _ = std::fs::remove_file(keys.join("g3-stand-in.key"));
    for space in [victim_space.id, hostile_space.id, peer_space.id] {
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
    for protection in [
        Protection::NetworkPolicy,
        Protection::PeerIsolation,
        Protection::SurvivesHubRestart,
    ] {
        assert!(
            caps.has(protection),
            "the probe must establish `{}` on a host with pasta: {:?}",
            protection.as_str(),
            caps.report(protection)
        );
    }
    // Limits: present exactly where the kernel can enforce them. On such
    // a host all six protections hold and the backend is not called unfit.
    if controllers.is_empty() {
        assert!(
            caps.has(Protection::ResourceLimits),
            "{:?}",
            caps.protections
        );
        assert!(caps.require(&Protection::ALL).is_ok());
        assert_eq!(caps.warning, None);
    } else {
        eprintln!(
            "G-3 NOT VERIFIED HERE: resource_limits: no {controllers:?} controller; the probe \
             reports {:?}",
            caps.report(Protection::ResourceLimits)
        );
        assert!(!caps.has(Protection::ResourceLimits));
        let warning = caps.warning.expect("a host without limits is called unfit");
        assert!(warning.contains("resource_limits"), "{warning}");
        assert!(!warning.contains("network_policy"), "{warning}");
    }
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
        // The second helper's runtime directory and socket are those of
        // its own namespace (C156); a configuration without one is refused.
        let prefix = host::prefix_of(&config);
        HostileBuild {
            layout: Layout::for_prefix(&config.server.data_dir, &prefix),
            socket: prefix.helper_socket(),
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

    // What a build must not reach, held on the host while it runs: a
    // listener on the loopback address (as a database has one) and an
    // abstract Unix socket. The fixture knows the port and the name.
    let on_loopback = std::net::TcpListener::bind("127.0.0.1:27991")
        .expect("port 27991 on the loopback address is free for this test");
    let _host_abstract = abstract_listener("openseat-g3-host-socket");
    // And while the build listens on a port of its own, the host tries
    // that port again and again. It must never get through.
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let prober = {
        let stop = std::sync::Arc::clone(&stop);
        std::thread::spawn(move || {
            let target = std::net::SocketAddr::from(([127, 0, 0, 1], 27992));
            let (mut tried, mut connected) = (0u32, 0u32);
            while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                tried += 1;
                if std::net::TcpStream::connect_timeout(&target, Duration::from_millis(500)).is_ok()
                {
                    connected += 1;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            (tried, connected)
        })
    };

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
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    let (tried, connected) = prober.join().expect("the prober");
    drop(on_loopback);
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
        "connect-host-loopback-listener",
        "connect-host-abstract-socket",
    ] {
        let (denied, line) = result(name);
        assert!(denied, "G-3 build `{name}` was NOT denied: {line}");
        eprintln!("G-3 denied during the build: {name} ({line})");
    }
    // The proxy was really there: an allowed host got its tunnel, through
    // the relay and the proxy's socket. So the refusals above are the
    // proxy's and the namespace's, not a build without any way out.
    let (denied, line) = result("connect-allowed-host-through-proxy");
    assert!(
        !denied,
        "the build could not reach an allowed host through its proxy: {line}"
    );
    // Binding is harmless: the build listened for three seconds, the host
    // tried the port throughout and never connected.
    let (denied, line) = result("listen-tcp");
    assert!(!denied, "the build could not listen at all: {line}");
    assert!(
        tried >= 10,
        "the host tried the build's port only {tried} times"
    );
    assert_eq!(
        connected, 0,
        "G-3 build `listen-tcp`: the host connected to the port the build bound \
         ({connected} of {tried} attempts)"
    );
    eprintln!(
        "G-3 denied during the build: reach the port the build bound ({line}; {tried} \
         attempts from the host, none connected)"
    );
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
