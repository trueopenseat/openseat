//! Elixir builds on the `systemd` backend, through the real helper and a
//! real systemd: a fetch unit with the build's proxy and a compile unit
//! with no network at all. See `host/mod.rs` for what a host test needs.
//! The helper's configuration must list an Elixir (`OPENSEAT_TEST_ELIXIR`
//! of `scripts/host-tests.sh`).
//!
//! The packages come from a stand-in repository on this machine. The
//! helper gives its builds the certificates of its own `SSL_CERT_FILE`, so
//! these tests use the second helper of the script, whose file they may
//! write: `OPENSEAT_HOST_CA_FILE`.

#[path = "support/elixir_project.rs"]
mod elixir_project;
mod host;
#[path = "../../openseat-mix/tests/stand_in/mod.rs"]
mod stand_in;

use elixir_project::{Started, copy, fixture, lockfile, packages, plan, put, small_project};
use host::should_run;
use openseat_exec::backend::{Backend, EnvironmentRef, EnvironmentSpec, Environments, LogSink};
use openseat_exec::env::{BuildSettings, ElixirLimits};
use openseat_exec::systemd::SystemdBackend;
use openseat_exec::systemd::helper_client::HelperClient;
use openseat_types::config::HubConfig;
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::id::{BuildId, BundleId, InstanceId, SpaceId};
use openseat_types::paths::{BUILD_RELAY_PORT, Layout};
use openseat_types::plan::EnvironmentPlan;
use stand_in::{Package, Repository};
use std::io::Write;
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The second helper, and a repository that its builds trust.
struct Server {
    tmp: tempfile::TempDir,
    config: HubConfig,
    config_path: PathBuf,
    layout: Layout,
    repository: Repository,
    packages: Vec<(&'static str, Package)>,
    settings: BuildSettings,
}

impl Server {
    /// `None` where the host tests or those of Elixir are left out by name.
    fn new(more: &[(&'static str, Package)]) -> Option<Server> {
        if !should_run() {
            return None;
        }
        let path = |name: &str| {
            PathBuf::from(std::env::var_os(name).unwrap_or_else(|| {
                panic!("{name} is not set; run these tests with scripts/host-tests.sh")
            }))
        };
        let config_path = path("OPENSEAT_HOST_HOSTILE_CONFIG");
        let config = HubConfig::parse(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
        if config.interpreters.elixir.is_empty() {
            if std::env::var("OPENSEAT_SKIP_ELIXIR_TESTS").as_deref() == Ok("1") {
                eprintln!("SKIPPED: the configuration lists no Elixir");
                return None;
            }
            panic!(
                "the helper's configuration lists no Elixir; set OPENSEAT_TEST_ELIXIR, \
                 OPENSEAT_TEST_ERLANG and OPENSEAT_TEST_MIX_HOME for scripts/host-tests.sh, or \
                 OPENSEAT_SKIP_ELIXIR_TESTS=1 to skip these tests"
            );
        }
        let mut packages = packages();
        packages.extend(more.iter().cloned());
        let archives: Vec<Package> = packages.iter().map(|(_, p)| p.clone()).collect();
        let repository = Repository::start(&archives);
        // The authority of this test beside those that are there.
        let ca = std::fs::read(repository.ca_file()).unwrap();
        std::fs::OpenOptions::new()
            .append(true)
            .open(path("OPENSEAT_HOST_CA_FILE"))
            .and_then(|mut file| file.write_all(&ca))
            .unwrap();
        let settings = BuildSettings {
            elixir: config.interpreters.elixir.clone(),
            // Beside the helper, as the package installs it.
            mix_program: config.tools.uv.with_file_name("openseat-mix"),
            hex_repository: repository.url(),
            allowed_hosts: vec!["localhost".into()],
            proxy_ports: vec![repository.port()],
            elixir_limits: ElixirLimits {
                timeout: config.builds.elixir.timeout.as_std(),
                cpu: config.builds.elixir.cpu,
                memory: config.builds.elixir.memory.as_bytes(),
                disk: config.builds.elixir.disk.as_bytes(),
            },
            ..BuildSettings::default()
        };
        Some(Server {
            tmp: tempfile::tempdir().unwrap(),
            layout: Layout::for_prefix(&config.server.data_dir, &host::prefix_of(&config)),
            config,
            config_path,
            repository,
            packages,
            settings,
        })
    }

    fn backend(&self) -> SystemdBackend {
        SystemdBackend::new(
            self.layout.clone(),
            HelperClient::for_prefix(self.layout.prefix()),
            self.settings.clone(),
        )
    }

    fn lock(&self, bundle: &Path, apps: &[&str]) {
        put(bundle, "mix.lock", &lockfile(&self.packages, apps, ""));
    }

    /// A project of one file and `mix.exs` with these entries.
    fn small(&self, name: &str, entries: &str, code: &str) -> PathBuf {
        let bundle = self.tmp.path().join(name);
        put(&bundle, "mix.exs", &small_project(entries));
        put(&bundle, "lib/small.ex", code);
        self.lock(&bundle, &[]);
        bundle
    }

    async fn build(&self, spec: EnvironmentSpec) -> (Result<EnvironmentRef>, Vec<String>) {
        let (build, key) = (spec.build_id, spec.key.clone());
        let (sink, lines) = LogSink::collect();
        let built = self.backend().prepare(spec, sink).await;
        let log = lines.lock().unwrap().clone();
        self.nothing_is_left(build, built.is_err().then_some(key.as_str()))
            .await;
        (built, log)
    }

    async fn failed(&self, plan: &EnvironmentPlan, bundle: &Path) -> Error {
        let spec = self.backend().plan(plan, bundle, SpaceId::new()).unwrap();
        let (built, log) = self.build(spec).await;
        match built {
            Ok(_) => panic!("it was built\n{}", log.join("\n")),
            Err(e) => e,
        }
    }

    /// Neither the unit, and with it each process of the build, nor its
    /// scratch directory, nor the socket of its proxy; nor, of a build that
    /// did not succeed, the environment `failed`.
    async fn nothing_is_left(&self, build: BuildId, failed: Option<&str>) {
        let unit = self.layout.prefix().build_unit(build);
        let since = Instant::now();
        loop {
            let known = std::process::Command::new("systemctl")
                .args(["show", "--property=LoadState", "--value", &unit])
                .output()
                .unwrap();
            let state = String::from_utf8_lossy(&known.stdout).trim().to_owned();
            let left: Vec<PathBuf> = [self.layout.build(build), self.layout.build_run_dir(build)]
                .into_iter()
                .chain(failed.map(|key| self.layout.environment(key)))
                .filter(|path| path.exists())
                .collect();
            if state == "not-found" && left.is_empty() {
                return;
            }
            assert!(
                since.elapsed() < Duration::from_secs(20),
                "left: {left:?}, the unit is {state}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

/// What a test wrote into the helper's data directory. It goes with the test,
/// and the database is again as it was.
struct Planted {
    made: Vec<PathBuf>,
    database: (PathBuf, Option<Vec<u8>>),
}

impl Drop for Planted {
    fn drop(&mut self) {
        for path in &self.made {
            let _ = if path.is_dir() {
                std::fs::remove_dir_all(path)
            } else {
                std::fs::remove_file(path)
            };
        }
        let _ = match &self.database {
            (path, Some(before)) => std::fs::write(path, before),
            (path, None) => std::fs::remove_file(path),
        };
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plug_project_is_built_in_two_units_and_starts() {
    let Some(server) = Server::new(&[]) else {
        return;
    };
    let bundle = server.tmp.path().join("bundle");
    copy(&fixture("elixir-plug"), &bundle);
    // A lockfile may name a Git address on port 443 alone, and a test cannot
    // listen there: the project has the file that it takes from Git.
    let project = std::fs::read_to_string(bundle.join("mix.exs")).unwrap();
    let (before, rest) = project
        .split_once("      # As Phoenix takes its icons.")
        .unwrap();
    let (_, after) = rest.split_once("depth: 1}\n").unwrap();
    let before = before.trim_end().trim_end_matches(',');
    put(&bundle, "mix.exs", &format!("{before}\n{after}"));
    let code = std::fs::read_to_string(bundle.join("lib/hello.ex")).unwrap();
    let code = code.replace("deps/icons/optimized/a.svg", "icons/a.svg");
    put(&bundle, "lib/hello.ex", &code);
    put(&bundle, "icons/a.svg", "<svg/>");
    server.lock(&bundle, &["greeting", "tiny_erl", "tiny_http"]);

    let plan = plan(None, None);
    server.backend().able_to_build(&plan).await.unwrap();
    let spec = server
        .backend()
        .plan(&plan, &bundle, SpaceId::new())
        .unwrap();
    let (built, log) = server.build(spec).await;
    let log = log.join("\n");
    let built = built.unwrap_or_else(|e| panic!("{e}\n{log}"));
    for line in [
        "restore  elixir_mix: Elixir 1.",
        "fetch    3 packages from localhost",
        "compile  network closed",
        "; peak scratch ",
    ] {
        assert!(log.contains(line), "no `{line}` in\n{log}");
    }
    // Each archive was asked for once: the unit has no way to them but the
    // proxy of the Hub.
    assert_eq!(server.repository.requests().len(), 3);
    // The environment was handed over whole.
    let program = std::fs::metadata(built.path.join("bin/openseat-release")).unwrap();
    assert_eq!(program.uid(), rustix::process::getuid().as_raw());
    assert_eq!(program.permissions().mode() & 0o222, 0, "read-only");
    let mut app = Started::start(&built.path, &[("SECRET_KEY_BASE", "x")]);
    assert_eq!(app.get("/"), "hello");
    assert_eq!(app.get("/icon"), "<svg/>");
    assert!(app.get("/otp").parse::<u32>().is_ok());
}

/// The hostile project tries, in each command of the compile, what it must
/// not reach. All of it is there while it runs, and the test itself reaches
/// each: a refusal is the sandbox's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hostile_project_reaches_nothing_on_systemd() {
    let Some(server) = Server::new(&[]) else {
        return;
    };
    let (backend, layout) = (server.backend(), &server.layout);
    let bundle = server.tmp.path().join("bundle");
    copy(&fixture("elixir-hostile"), &bundle);
    server.lock(&bundle, &["greeting"]);
    let plan = plan(None, None);
    // Of the build that is to run: its proxy's place is named by its id.
    let build = backend
        .plan(&plan, &bundle, SpaceId::new())
        .unwrap()
        .build_id;

    // Listeners of the host: on its loopback address, on all its addresses,
    // and on Unix sockets.
    let loopback = TcpListener::bind("127.0.0.1:0").unwrap();
    let everywhere = TcpListener::bind("0.0.0.0:0").unwrap();
    let outward = everywhere.local_addr().unwrap().port();
    let abstract_name = format!("openseat-test-{}", InstanceId::new());
    let address = SocketAddr::from_abstract_name(&abstract_name).unwrap();
    let _abstract = UnixListener::bind_addr(&address).unwrap();
    UnixStream::connect_addr(&address).unwrap();
    let instance_socket = layout.instance_socket(&InstanceId::new());
    std::fs::create_dir_all(instance_socket.parent().unwrap()).unwrap();
    let _instance = UnixListener::bind(&instance_socket).unwrap();
    let helper = layout.prefix().helper_socket();
    let mut addresses = vec![
        format!(
            "listener 127.0.0.1 {}",
            loopback.local_addr().unwrap().port()
        ),
        format!("repository 127.0.0.1 {}", server.repository.port()),
        "documentation-address 192.0.2.1 443".to_owned(),
        format!("abstract-socket unix @{abstract_name}"),
        format!("instance-socket unix {}", instance_socket.display()),
        format!("helper unix {}", helper.display()),
    ];
    // The machine's address on its network, where it has one.
    let own = UdpSocket::bind("0.0.0.0:0").and_then(|socket| {
        socket.connect("192.0.2.1:9")?;
        socket.local_addr()
    });
    match own {
        Ok(own) if !own.ip().is_loopback() => {
            addresses.push(format!("host {} {outward}", own.ip()));
        }
        _ => eprintln!("NOTE: this machine has no address on a network; that one is not tried"),
    }
    for line in &addresses {
        let words: Vec<&str> = line.split(' ').collect();
        match words[..] {
            [_, "unix", path] if path.starts_with('@') => {}
            [_, "unix", path] => drop(UnixStream::connect(path).unwrap()),
            [_, "192.0.2.1", _] => {}
            [_, address, port] => {
                drop(TcpStream::connect(format!("{address}:{port}")).unwrap());
            }
            _ => unreachable!("{line}"),
        }
    }
    // The proxy and its relay, which are gone by then.
    addresses.push(format!("old-proxy 127.0.0.1 {BUILD_RELAY_PORT}"));
    addresses.push(format!(
        "proxy-socket unix {}",
        layout.build_proxy_socket(build).display()
    ));

    // Files of the Hub, of the build's own space, of another space and of
    // another build.
    let (space, other) = (SpaceId::new(), SpaceId::new());
    let space_bundle = layout.bundle(space, BundleId::new());
    let other_bundle = layout.bundle(other, BundleId::new());
    let other_environment = layout.environment(&"e".repeat(64));
    let other_build = layout.build(BuildId::new());
    let other_log = layout.build_logs().join("other");
    let database = layout.database();
    let _planted = Planted {
        made: vec![
            layout.space_data(space).parent().unwrap().to_owned(),
            layout.space_data(other).parent().unwrap().to_owned(),
            space_bundle.parent().unwrap().to_owned(),
            other_bundle.parent().unwrap().to_owned(),
            other_environment.clone(),
            other_build.clone(),
            other_log.clone(),
            instance_socket.parent().unwrap().to_owned(),
        ],
        database: (database.clone(), std::fs::read(&database).ok()),
    };
    let mut files = vec![
        ("configuration", server.config_path.clone()),
        ("keys", server.config.server.keys_dir.clone()),
        ("database", database),
        // The data directory itself is there in the unit, as the place where
        // the build's own two directories are; what the Hub has in it is not.
        ("bundles", layout.data_dir().join("bundles")),
        ("logs", layout.data_dir().join("logs")),
        ("runtime-directory", layout.run_dir().to_owned()),
        ("own-space-data", layout.space_data(space).join("secret")),
        ("own-bundle", space_bundle.join("secret")),
        ("other-space-data", layout.space_data(other).join("secret")),
        ("other-bundle", other_bundle.join("secret")),
        ("environment", other_environment.join("x")),
        ("build", other_build.join("project/x")),
        ("log", other_log),
    ];
    for (name, path) in &files {
        if ![
            "configuration",
            "keys",
            "bundles",
            "logs",
            "runtime-directory",
        ]
        .contains(name)
        {
            put(
                path.parent().unwrap(),
                path.file_name().unwrap().to_str().unwrap(),
                "secret",
            );
        }
        assert!(
            std::fs::read(path).is_ok() || std::fs::read_dir(path).is_ok(),
            "the test cannot read {name}"
        );
    }
    files.push(("system-shadow", "/etc/shadow".into()));
    let lines: String = files
        .iter()
        .map(|(name, path)| format!("{name} {}\n", path.display()))
        .collect();
    put(&bundle, "files", &lines);
    put(&bundle, "addresses", &format!("{}\n", addresses.join("\n")));

    let mut spec = backend.plan(&plan, &bundle, space).unwrap();
    spec.build_id = build;
    // The marker is set for the helper, so a refusal means something.
    let shown = std::process::Command::new("systemctl")
        .args(["show", "--property=Environment", "--value"])
        .arg("openseat-test-hostile-helper.service")
        .output()
        .unwrap();
    let shown = String::from_utf8_lossy(&shown.stdout).into_owned();
    assert!(shown.contains("OPENSEAT_TEST_HELPER_MARKER="), "{shown}");
    let key = spec.key.clone();
    let (built, log) = server.build(spec).await;
    let text = log.join("\n");
    built.unwrap_or_else(|e| panic!("{e}\n{text}"));
    // Its log says all of it: the release goes as well.
    Environments::remove(&backend, &key, None).await.unwrap();

    let count = |line: &str| log.iter().filter(|l| *l == line).count();
    let refused = |what: &str| {
        assert_eq!(
            count(&format!("hostile: {what}: refused")),
            3,
            "{what}\n{text}"
        );
        assert_eq!(
            count(&format!("hostile: {what}: done")),
            0,
            "{what}\n{text}"
        );
    };
    for line in &addresses {
        refused(&format!(
            "connect to the {}",
            line.split(' ').next().unwrap()
        ));
    }
    for (name, _) in &files {
        refused(&format!("read the {name}"));
    }
    for what in [
        "find the proxy",
        "read a variable of the Hub",
        "read a variable of the helper",
        "read the Hub's secrets",
        "read the Hub's spaces",
        "write the home of Mix",
    ] {
        refused(what);
    }
    // Its attempts are real: it reaches what is its own.
    assert_eq!(count("hostile: connect to itself: done"), 3, "{text}");
    assert_eq!(count("hostile: run in the compiler: done"), 1, "{text}");
    // Nothing of the project ran while the network was open, and the proxy
    // has no line after it was closed.
    let closed = log
        .iter()
        .position(|l| l.starts_with("compile  network closed"))
        .expect("the log says that the network was closed");
    assert!(!log[..closed].iter().any(|l| l.contains("hostile:")));
    assert!(!log[closed..].iter().any(|l| l.starts_with("[proxy]")));
}

/// The unit's status names the command that failed, and the message has the
/// advice for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_command_is_named_on_systemd() {
    let broken = Package::new("broken", "1.0.0")
        .file(
            "mix.exs",
            "defmodule P.MixProject do\n  use Mix.Project\n  def project, do: \
             [app: :broken, version: \"1.0.0\"]\nend\n",
        )
        .file("lib/p.ex", "raise \"the package is broken\"\n");
    let Some(server) = Server::new(&[("broken", broken)]) else {
        return;
    };
    let good = "defmodule Small do\nend\n";
    let deps = server.small("deps", ", deps: [{:broken, \"~> 1.0\"}]", good);
    server.lock(&deps, &["broken"]);
    let compile = server.small(
        "compile",
        "",
        "defmodule Small do\n  def a, do: missing()\nend\n",
    );
    let assets = server.small("assets", "", good);
    let release = server.small("release", ", releases: [one: [], two: []]", good);
    let dig = Some("assets.deploy");
    for (bundle, assets, words) in [
        (&deps, None, ["`mix deps.compile`", "the package is broken"]),
        (
            &compile,
            None,
            ["`mix compile`", "undefined function missing/0"],
        ),
        (&assets, dig, ["`assets.deploy`", "`[runtime] assets`"]),
        (&release, None, ["`mix release`", "`[runtime] release`"]),
    ] {
        let e = server.failed(&plan(None, assets), bundle).await;
        assert_eq!(e.code, ErrorCode::RestorePackageBuildFailed, "{e}");
        for word in words {
            assert!(e.message.contains(word), "no `{word}` in\n{}", e.message);
        }
        assert!(!e.message.contains("openseat: peak"), "{}", e.message);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_build_is_stopped_at_its_limits_and_when_it_is_cancelled() {
    let Some(mut server) = Server::new(&[]) else {
        return;
    };
    let waits = "IO.puts(\"the project waits\")\nSystem.cmd(\"sleep\", [\"600\"])\n";
    let endless = server.small("endless", "", waits);
    // More than the limit of the helper's own configuration, which is the
    // one that its watch has.
    let limit = server.settings.elixir_limits.disk;
    assert!(limit <= 1 << 30, "the script gives the tests a small limit");
    let writes = format!(
        "part = :binary.copy(<<1>>, 16 * 1024 * 1024)\n\
         for _ <- 0..{}, do: File.write!(\"large\", part, [:append])\n",
        limit >> 24
    );
    let large = server.small("large", "", &format!("{writes}{waits}"));
    // Here the command ends well, but a process of it in a session of its own
    // has written as much and goes on: the next command must not start.
    let left = server.small(
        "left",
        "",
        "System.cmd(\"sh\", [\"-c\", \"setsid sh writer > /dev/null 2>&1 &\"])\n\
         wait = fn again -> File.exists?(\"written\") || (Process.sleep(10); again.(again)) end\n\
         wait.(wait)\n",
    );
    let writer = format!(
        "trap '' TERM HUP\nhead -c {} /dev/zero > large\ntouch written\nsleep 600\n",
        limit + (16 << 20)
    );
    put(&left, "writer", &writer);
    let plan = plan(None, None);

    // Cancelled once the project's own code runs.
    let spec = server
        .backend()
        .plan(&plan, &endless, SpaceId::new())
        .unwrap();
    let (build, key) = (spec.build_id, spec.key.clone());
    let (sink, lines) = LogSink::collect();
    let backend = server.backend();
    let running = tokio::spawn(async move { backend.prepare(spec, sink).await.map(|_| ()) });
    let since = Instant::now();
    while !lines
        .lock()
        .unwrap()
        .iter()
        .any(|l| l == "the project waits")
    {
        assert!(
            !running.is_finished() && since.elapsed() < Duration::from_secs(120),
            "{:?}",
            lines.lock().unwrap()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(server.layout.build(build).exists());
    assert!(server.layout.environment(&key).exists());
    running.abort();
    assert!(running.await.unwrap_err().is_cancelled());
    server.nothing_is_left(build, Some(&key)).await;

    for bundle in [&large, &left] {
        let e = server.failed(&plan, bundle).await;
        assert_eq!(e.code, ErrorCode::RestoreDiskLimit, "{e}");
        assert!(e.message.contains("builds.elixir.disk"), "{e}");
    }

    server.settings.elixir_limits = ElixirLimits {
        timeout: Duration::from_secs(30),
        ..server.settings.elixir_limits
    };
    let e = server.failed(&plan, &endless).await;
    assert_eq!(e.code, ErrorCode::RestoreTimeout, "{e}");
    assert!(e.message.contains("builds.elixir.timeout"), "{e}");
}
