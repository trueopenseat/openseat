//! Rust builds on the `systemd` backend, through the real helper and a
//! real systemd: a fetch unit with the build's proxy and a compile unit
//! with no network at all. See `host/mod.rs` for what a host test needs.
//! The helper's configuration must list a Rust toolchain
//! (`OPENSEAT_TEST_CARGO` of `scripts/host-tests.sh`).

mod host;

use host::{Host, should_run};
use openseat_exec::backend::{Backend, Environments, LogSink};
use openseat_exec::env::BuildSettings;
use openseat_exec::systemd::SystemdBackend;
use openseat_exec::systemd::helper_client::HelperClient;
use openseat_types::id::SpaceId;
use openseat_types::plan::EnvironmentPlan;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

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
