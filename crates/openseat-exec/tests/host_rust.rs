//! Rust builds on the `systemd` backend, through the real helper and a
//! real systemd: a fetch unit with the build's proxy and a compile unit
//! with no network at all. See `host/mod.rs` for what a host test needs.
//! The helper's configuration must list a Rust toolchain
//! (`OPENSEAT_TEST_CARGO` of `scripts/host-tests.sh`).

mod host;
#[path = "support/rust_cache.rs"]
mod rust_cache;
#[path = "support/tls_stand_in.rs"]
mod tls_stand_in;
#[path = "support/toolchain.rs"]
mod toolchain;

use host::{Host, should_run};
use openseat_exec::backend::{Backend, Environments, LogSink};
use openseat_exec::conformance::{http_get, test_spec, wait_ready};
use openseat_exec::env::{BuildCache, BuildSettings, CacheScope};
use openseat_exec::systemd::SystemdBackend;
use openseat_exec::systemd::helper_client::HelperClient;
use openseat_types::config::{CacheStrategy, HubConfig};
use openseat_types::id::{SpaceId, UserId};
use openseat_types::paths::Layout;
use openseat_types::plan::EnvironmentPlan;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(name)
}

fn copy(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

fn plan(bin: &str) -> EnvironmentPlan {
    EnvironmentPlan::RustCargo {
        lockfile: "Cargo.lock".into(),
        package: None,
        bin: bin.into(),
        features: Vec::new(),
        default_features: true,
        profile: "release".into(),
        rust: None,
        vendor: None,
    }
}

/// The backend over the real helper, with the toolchain the configuration
/// lists; `None` where it lists none and the tests are told to go on.
fn backend(host: &Host) -> Option<SystemdBackend> {
    let listed = &host.config.interpreters.rust;
    if listed.is_empty() {
        if std::env::var("OPENSEAT_SKIP_RUST_TESTS").as_deref() == Ok("1") {
            eprintln!("SKIPPED: the configuration lists no Rust toolchain");
            return None;
        }
        panic!(
            "the helper's configuration lists no Rust toolchain; set OPENSEAT_TEST_CARGO for \
             scripts/host-tests.sh, or OPENSEAT_SKIP_RUST_TESTS=1 to skip these tests"
        );
    }
    let settings = BuildSettings {
        rust: listed
            .iter()
            .map(|i| openseat_exec::backend::Interpreter {
                version: i.version.clone(),
                path: i.path.clone(),
            })
            .collect(),
        ..host.build_settings()
    };
    Some(SystemdBackend::new(
        host.layout.clone(),
        HelperClient::for_prefix(host.layout.prefix()),
        settings,
    ))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_std_is_built_in_two_sandboxed_units() {
    if !should_run() {
        return;
    }
    let host = Host::read();
    let Some(backend) = backend(&host) else {
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let bundle = tmp.path().join("bundle");
    copy(&fixture("rust-std"), &bundle);
    let spec = backend
        .plan(&plan("rust-std"), &bundle, SpaceId::new())
        .unwrap();
    let (sink, lines) = LogSink::collect();
    let built = backend.prepare(spec, sink).await.unwrap();
    let program = built.path.join("bin/rust-std");
    let meta = std::fs::metadata(&program).unwrap();
    assert_eq!(meta.permissions().mode() & 0o777, 0o555);
    assert_eq!(
        std::os::unix::fs::MetadataExt::uid(&meta),
        rustix::process::getuid().as_raw(),
        "the program belongs to the Hub's user"
    );
    let log = lines.lock().unwrap().join("\n");
    assert!(log.contains("fetch    "), "{log}");
    assert!(log.contains("compile  network closed"), "{log}");
    assert!(log.contains("binary   rust-std,"), "{log}");
    // The helper's figures, which the Hub cannot read for itself (E13).
    assert!(log.contains("fetch    0 crates"), "{log}");
    assert!(log.contains("; peak scratch "), "{log}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_hostile_finds_nothing_of_the_hub_and_reaches_nothing() {
    if !should_run() {
        return;
    }
    let host = Host::read();
    let Some(backend) = backend(&host) else {
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let bundle = tmp.path().join("bundle");
    copy(&fixture("rust-hostile"), &bundle);
    let spec = backend
        .plan(&plan("rust-hostile"), &bundle, SpaceId::new())
        .unwrap();
    let (sink, lines) = LogSink::collect();
    let built = backend.prepare(spec, sink).await.unwrap();
    // The program says what its build script and its proc macro found.
    let out = std::process::Command::new(built.path.join("bin/rust-hostile"))
        .arg("--report")
        .output()
        .unwrap();
    let report = String::from_utf8_lossy(&out.stdout).into_owned();
    for part in ["build:", "macro:"] {
        let line = report
            .lines()
            .find(|l| l.starts_with(part))
            .unwrap_or_else(|| panic!("no `{part}` line in\n{report}"));
        for refused in [
            "connect 192.0.2.1:443: no",
            "connect 127.0.0.1:3128: no",
            "read /etc/openseat: no",
            "read /var/lib/openseat: no",
        ] {
            assert!(line.contains(refused), "{part} {refused}: {line}");
        }
        assert!(!line.contains(": yes;connect"), "{line}");
        // Its own /tmp is writable, and is gone with the build.
        assert!(line.contains("write tmp: yes"), "{line}");
    }
    // The bundle's own configuration changed nothing.
    assert!(report.contains("hostile_flags: false"), "{report}");
    let left: Vec<_> = std::fs::read_dir("/tmp")
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("rust-hostile-"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
    // The proxy writes no line about a request once the network is closed.
    let log = lines.lock().unwrap().clone();
    let closed = log
        .iter()
        .position(|l| l.starts_with("compile  network closed"))
        .expect("the log says the network was closed");
    assert!(
        !log[closed..]
            .iter()
            .any(|l| l.starts_with("proxy") || l.contains("CONNECT")),
        "{log:?}"
    );
}

/// An uploaded program is copied by the Hub, with no build unit, and runs as
/// the space's user with no more than a built one: the set-user-id bit and
/// the capabilities of the file in the bundle are not on the copy.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_uploaded_program_runs_as_the_spaces_user_with_no_extra_right() {
    if !should_run() {
        return;
    }
    let host = Host::read();
    let Some(backend) = backend(&host) else {
        return;
    };
    // The program: built here, as a publisher builds it elsewhere.
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("source");
    copy(&fixture("rust-std"), &source);
    let built = backend
        .prepare(
            backend
                .plan(&plan("rust-std"), &source, SpaceId::new())
                .unwrap(),
            LogSink::discard(),
        )
        .await
        .unwrap();
    let space = SpaceId::new();
    let bundle = host
        .layout
        .bundle(space, openseat_types::id::BundleId::new());
    std::fs::create_dir_all(bundle.join("dist")).unwrap();
    let file = bundle.join("dist/hello");
    std::fs::copy(built.path.join("bin/rust-std"), &file).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o4755)).unwrap();
    // `cap_net_admin` and `cap_sys_admin`, permitted and effective, as
    // `setcap` writes them. Only root may: without it the bit is tested alone.
    let mut capability = Vec::new();
    for word in [0x0200_0001u32, (1 << 12) | (1 << 21), 0, 0, 0] {
        capability.extend_from_slice(&word.to_le_bytes());
    }
    let set = rustix::fs::setxattr(
        &file,
        "security.capability",
        &capability,
        rustix::fs::XattrFlags::empty(),
    );
    if let Err(e) = set {
        eprintln!("the file has no capability in this run: {e}");
    }

    let checked = backend
        .check_binary(&bundle, "dist/hello", 64 << 20)
        .unwrap();
    let plan = EnvironmentPlan::PrebuiltBinary {
        path: "dist/hello".into(),
        checked: Some(checked),
    };
    let spec = backend.plan(&plan, &bundle, space).unwrap();
    let unit = host.layout.prefix().build_unit(spec.build_id);
    let made = backend.prepare(spec, LogSink::discard()).await.unwrap();
    // systemd was asked for no build unit of this id.
    let known = std::process::Command::new("systemctl")
        .args(["show", "--property=LoadState", "--value", &unit])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&known.stdout).trim(), "not-found");
    let program = made.path.join("bin/hello");
    let mode = std::fs::metadata(&program).unwrap().permissions().mode();
    assert_eq!(mode & 0o7777, 0o555);
    let mut value = [0u8; 64];
    let left = rustix::fs::getxattr(&program, "security.capability", &mut value);
    assert_eq!(left.unwrap_err(), rustix::io::Errno::NODATA);

    let mut spec = test_spec(
        vec![program.to_string_lossy().into_owned()],
        std::collections::BTreeMap::new(),
    );
    spec.env.insert(
        "OPENSEAT_SOCKET".to_owned(),
        host.layout
            .instance_socket(&spec.instance_id)
            .to_string_lossy()
            .into_owned(),
    );
    spec.space_id = space;
    spec.metadata.space_id = space;
    spec.workdir = bundle.clone();
    spec.bundle_path = bundle.clone();
    spec.env_path = made.path.clone();
    spec.interpreter_path = PathBuf::new();
    spec.space_data_path = host.layout.space_data(space);
    let unit = host.layout.prefix().instance_unit(&spec.instance_id);
    let instance = backend.start(spec).await.unwrap();
    wait_ready(&backend, &instance, Duration::from_secs(30)).await;
    let (status, body) = http_get(&backend, &instance, "/").await.unwrap();
    assert_eq!((status, body.as_str()), (200, "hello"));
    let shown = std::process::Command::new("systemctl")
        .args(["show", "--property=MainPID", "--value", &unit])
        .output()
        .unwrap();
    let pid = String::from_utf8_lossy(&shown.stdout).trim().to_owned();
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    let line = |name: &str| {
        let found = status.lines().find_map(|l| l.strip_prefix(name));
        found.unwrap_or_else(|| panic!("no {name} in\n{status}"))
    };
    let users: Vec<u32> = line("Uid:")
        .split_whitespace()
        .map(|id| id.parse().unwrap())
        .collect();
    let hub = rustix::process::getuid().as_raw();
    assert!(
        users
            .iter()
            .all(|id| *id == users[0] && *id != 0 && *id != hub),
        "the space's user alone: {users:?}"
    );
    for set in ["CapInh:", "CapPrm:", "CapEff:", "CapAmb:"] {
        assert_eq!(line(set).trim(), "0000000000000000", "{set}");
    }
    assert_eq!(line("NoNewPrivs:").trim(), "1");
    backend
        .stop(&instance, Duration::from_secs(5))
        .await
        .unwrap();
}

/// The second helper of the script, whose builds trust the certificates of a
/// file that the tests may write, and a registry of crates on this machine.
/// The Hub's configuration does not accept the strategy `curated` yet, so the
/// cache of each build is given here.
struct Registry {
    registry: rust_cache::Registry,
    layout: Layout,
    settings: BuildSettings,
}

impl Registry {
    /// `None` where the host tests or those of Rust are left out by name.
    async fn new(token: Option<String>) -> Option<Registry> {
        if !should_run() {
            return None;
        }
        // The same toolchain is listed in both configurations.
        backend(&Host::read())?;
        let path = |name: &str| {
            PathBuf::from(std::env::var_os(name).unwrap_or_else(|| {
                panic!("{name} is not set; run these tests with scripts/host-tests.sh")
            }))
        };
        let text = std::fs::read_to_string(path("OPENSEAT_HOST_HOSTILE_CONFIG")).unwrap();
        let config = HubConfig::parse(&text).unwrap();
        let listed = &config.interpreters.rust[0];
        let toolchain = toolchain::TestToolchain {
            cargo: listed.path.clone(),
            rustc: listed.path.with_file_name("rustc"),
            release: listed.version.clone(),
        };
        let with_token = token.is_some();
        let registry = rust_cache::Registry::start_with(token).await;
        // The authority of this test beside those that are there.
        let authority = std::fs::read(registry.tmp.path().join("ca.pem")).unwrap();
        std::fs::OpenOptions::new()
            .append(true)
            .open(path("OPENSEAT_HOST_CA_FILE"))
            .and_then(|mut file| file.write_all(&authority))
            .unwrap();
        Some(Registry {
            settings: registry.settings(&toolchain, with_token),
            registry,
            layout: Layout::for_prefix(&config.server.data_dir, &host::prefix_of(&config)),
        })
    }

    /// Builds the bundle and gives what the program says, and the log.
    async fn build(
        &self,
        plan: &EnvironmentPlan,
        bundle: &Path,
        space: SpaceId,
        cache: Option<BuildCache>,
    ) -> (String, String) {
        let (built, log) = self.try_build(plan, bundle, space, cache).await;
        let built = built.unwrap_or_else(|e| panic!("{e}\n{log}"));
        let out = std::process::Command::new(built.path.join("bin/app"))
            .output()
            .unwrap();
        (String::from_utf8_lossy(&out.stdout).trim().to_owned(), log)
    }

    async fn try_build(
        &self,
        plan: &EnvironmentPlan,
        bundle: &Path,
        space: SpaceId,
        cache: Option<BuildCache>,
    ) -> (
        openseat_types::error::Result<openseat_exec::backend::EnvironmentRef>,
        String,
    ) {
        self.registry.asked.lock().unwrap().clear();
        let backend = SystemdBackend::new(
            self.layout.clone(),
            HelperClient::for_prefix(self.layout.prefix()),
            self.settings.clone(),
        )
        .with_still_current(std::sync::Arc::new(|_, _| Box::pin(async { true })));
        let spec = backend
            .env_builder()
            .plan_with_cache(plan, bundle, space, cache)
            .unwrap();
        let build = spec.build_id;
        let (sink, lines) = LogSink::collect();
        let built = backend.prepare(spec, sink).await;
        let log = lines.lock().unwrap().join("\n");
        for left in [
            self.layout.build(build),
            self.layout.cargo_crates(build),
            self.layout.cargo_incoming(build),
        ] {
            assert!(!left.exists(), "{} is left\n{log}", left.display());
        }
        (built, log)
    }
}

/// Sets the times of everything in `path`.
fn date(path: &Path, time: std::time::SystemTime) {
    if path.is_dir() {
        for entry in std::fs::read_dir(path).unwrap() {
            date(&entry.unwrap().path(), time);
        }
    }
    let file = std::fs::File::open(path).unwrap();
    file.set_modified(time).unwrap();
}

fn cache_of(person: UserId, generation: u64) -> Option<BuildCache> {
    BuildCache::of(CacheScope::of(
        CacheStrategy::Curated,
        Some(person),
        generation,
    ))
}

fn compiled(log: &str) -> Vec<&str> {
    log.lines()
        .filter_map(|line| line.trim().strip_prefix("Compiling "))
        .filter_map(|line| line.split_whitespace().next())
        .collect()
}

/// The proof of D19: the unit of the next build sees its scratch directory
/// and the store's crates at the paths of the last one, and Cargo finds
/// everything but the project fresh.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_small_change_compiles_one_crate() {
    let Some(server) = Registry::new(None).await else {
        return;
    };
    let vendored = || {
        let mut plan = plan("app");
        if let EnvironmentPlan::RustCargo { vendor, .. } = &mut plan {
            *vendor = Some("vendor".into());
        }
        (plan, server.registry.vendored_project())
    };
    // The store's crates, and those that the bundle brings.
    for (plan, bundle) in [(plan("app"), server.registry.project("")), vendored()] {
        let (space, person) = (SpaceId::new(), UserId::new());
        server.registry.change_source("1");
        let (said, log) = server
            .build(&plan, &bundle, space, cache_of(person, 1))
            .await;
        assert_eq!(said, "one two 1", "{log}");
        assert!(log.contains("cache    none: first build"), "{log}");
        let mut first = compiled(&log);
        first.sort_unstable();
        assert_eq!(first, ["app", "one", "two"], "{log}");
        server.registry.change_source("2");
        let (said, log) = server
            .build(&plan, &bundle, space, cache_of(person, 1))
            .await;
        assert_eq!(said, "one two 2", "{log}");
        assert!(log.contains("cache    target of "), "{log}");
        assert_eq!(compiled(&log), ["app"], "{log}");
        assert!(server.registry.asked.lock().unwrap().is_empty(), "{log}");

        // Kept by a clock that is ahead: the program is the build's own.
        let hour = std::time::Duration::from_secs(3600);
        let kept = server.layout.cargo_targets(space);
        date(&kept, std::time::SystemTime::now() + hour);
        server.registry.change_source("3");
        let (said, log) = server
            .build(&plan, &bundle, space, cache_of(person, 1))
            .await;
        assert_eq!(said, "one two 3", "{log}");
        assert_eq!(compiled(&log), ["app"], "{log}");

        // After an error in the source nothing else is compiled again.
        let main = bundle.join("src/main.rs");
        std::fs::write(main, "fn main() { nothing }\n").unwrap();
        let (built, log) = server
            .try_build(&plan, &bundle, space, cache_of(person, 1))
            .await;
        assert!(built.is_err() && log.contains("E0425"), "{log}");
        server.registry.change_source("4");
        let (said, log) = server
            .build(&plan, &bundle, space, cache_of(person, 1))
            .await;
        assert_eq!(said, "one two 4", "{log}");
        assert!(log.contains("cache    target of "), "{log}");
        assert_eq!(compiled(&log), ["app"], "{log}");
    }
}

/// A build script leaves a file in `target`, where the next build of the same
/// person in the same space may find it, and no other.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_poisoned_target_stays_in_its_space() {
    let Some(server) = Registry::new(None).await else {
        return;
    };
    let bundle = server.registry.project(
        r#"fn main() {
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let target = out.ancestors().find(|dir| dir.ends_with("target")).unwrap();
    let marker = target.join("marker");
    println!("cargo:rustc-env=FOUND={}", marker.exists());
    std::fs::write(&marker, "left by an earlier build").unwrap();
}
"#,
    );
    let (sales, other) = (SpaceId::new(), SpaceId::new());
    let (person, second) = (UserId::new(), UserId::new());
    for (n, (space, person, generation, found)) in [
        (sales, person, 1, false),
        (sales, person, 1, true),
        (other, person, 1, false),
        (sales, second, 1, false),
        (sales, person, 2, false),
    ]
    .into_iter()
    .enumerate()
    {
        let main = format!(
            "fn main() {{ println!(\"{{}} {n}\", env!(\"FOUND\")); }}\n\
             use one as _;\nuse two as _;\n"
        );
        std::fs::write(bundle.join("src/main.rs"), main).unwrap();
        let (said, log) = server
            .build(&plan("app"), &bundle, space, cache_of(person, generation))
            .await;
        assert_eq!(said, format!("{found} {n}"), "{log}");
    }
}

/// The helper shows the token of its own configuration to the fetch alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_private_registry_is_fetched_with_its_token_on_systemd() {
    if !should_run() {
        return;
    }
    let token = std::env::var("OPENSEAT_HOST_REGISTRY_TOKEN")
        .expect("OPENSEAT_HOST_REGISTRY_TOKEN is not set; run with scripts/host-tests.sh");
    let Some(server) = Registry::new(Some(token.clone())).await else {
        return;
    };
    // Each compile looks for what the fetch was shown.
    let bundle = server.registry.project(
        r#"fn main() {
    let shown = std::env::var_os("CREDENTIALS_DIRECTORY").is_some();
    println!("cargo:rustc-env=FOUND={shown}");
}
"#,
    );
    // Without a cache, and with one.
    for (n, cache) in [None, cache_of(UserId::new(), 1)].into_iter().enumerate() {
        let main = format!(
            "fn main() {{ println!(\"{{}} {n}\", env!(\"FOUND\")); }}\n\
             use one as _;\nuse two as _;\n"
        );
        std::fs::write(bundle.join("src/main.rs"), main).unwrap();
        let (said, log) = server
            .build(&plan("app"), &bundle, SpaceId::new(), cache)
            .await;
        assert_eq!(said, format!("false {n}"), "{log}");
        assert!(!log.contains(&token), "the token is in the log");
        let asked = server.registry.asked.lock().unwrap();
        assert!(asked.iter().any(|path| path.contains("/download")));
    }
}
