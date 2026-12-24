//! Rust builds on the `systemd` backend, through the real helper and a
//! real systemd: a fetch unit with the build's proxy and a compile unit
//! with no network at all. See `host/mod.rs` for what a host test needs.
//! The helper's configuration must list a Rust toolchain
//! (`OPENSEAT_TEST_CARGO` of `scripts/host-tests.sh`).

mod host;

use host::{Host, should_run};
use openseat_exec::backend::{Backend, Environments, LogSink};
use openseat_exec::conformance::{http_get, test_spec, wait_ready};
use openseat_exec::env::BuildSettings;
use openseat_exec::systemd::SystemdBackend;
use openseat_exec::systemd::helper_client::HelperClient;
use openseat_types::id::SpaceId;
use openseat_types::plan::EnvironmentPlan;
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
