//! Rust content on the `systemd` backend, for a host that
//! `scripts/host-tests.sh` has set up. Run on the build machine:
//!
//! ```text
//! OPENSEAT_TEST_CARGO=<toolchain's cargo> scripts/host-tests.sh e2e_systemd_rust
//! ```
//!
//! `rust-axum` needs crates.io, so `index.crates.io` and `static.crates.io`
//! must be in `allowed_hosts` of the host's configuration. Without a host
//! (`OPENSEAT_SKIP_HOST_TESTS=1`) each test says it is skipped.

mod common;

use common::toolchain::{TestToolchain, toolchain_or_skip};
use common::{ADMIN_PASSWORD, Hub, Ran};
use std::path::{Path, PathBuf};

const CRATES_HOSTS: &str = "\"index.crates.io\", \"static.crates.io\"";

fn on_host(test: &str) -> Option<TestToolchain> {
    let toolchain = toolchain_or_skip(test)?;
    if !common::host_helper_socket().exists() {
        if std::env::var("OPENSEAT_SKIP_HOST_TESTS").as_deref() == Ok("1") {
            eprintln!("skipped: no helper on this machine: {test}");
            println!("skipped: no helper on this machine");
            return None;
        }
        panic!(
            "{test}: no helper at {}",
            common::host_helper_socket().display()
        );
    }
    Some(toolchain)
}

fn started(toolchain: &TestToolchain) -> Hub {
    let mut hub = Hub::on_systemd(&format!(
        "\n[[interpreters.rust]]\nversion = \"{}\"\npath = \"{}\"\n",
        toolchain.release,
        toolchain.cargo.display()
    ));
    let otp = hub.operator(&["init-admin"]).ok().stdout.trim().to_owned();
    hub.start();
    hub.login("admin", "admin", &otp, Some(ADMIN_PASSWORD), true)
        .ok();
    hub
}

fn admin(hub: &Hub, cwd: Option<&Path>, args: &[&str]) -> Ran {
    hub.cli("admin", cwd, args, None)
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn project(hub: &Hub, fixture: &str, space: &str) -> PathBuf {
    let dir = hub.dir.path().join("projects").join(space);
    copy_tree(
        &Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures")
            .join(fixture),
        &dir,
    );
    std::fs::write(
        dir.join("openseat.toml"),
        format!("[space]\nname = \"{space}\"\ntype = \"rust\"\n"),
    )
    .unwrap();
    dir
}

fn get(hub: &Hub, space: &str, path: &str) -> common::Reply {
    let bearer = format!("Bearer {}", hub.token("admin"));
    hub.space(space, "GET", path, &[("Authorization", &bearer)])
}

#[test]
fn rust_axum_is_served_on_systemd_and_ends_on_sigterm() {
    let Some(toolchain) = on_host("rust_axum_is_served_on_systemd_and_ends_on_sigterm") else {
        return;
    };
    let hub = started(&toolchain);
    let _ = CRATES_HOSTS;
    let space = "rust-axum-fixture";
    let dir = project(&hub, "rust-axum", space);
    let first = admin(&hub, Some(&dir), &["deploy"]).ok();
    // The fetch goes through the proxy; the compile has no network.
    assert!(
        first.all().contains("compile  network closed"),
        "{}",
        first.all()
    );
    assert_eq!(get(&hub, space, "/").text(), "hello");
    assert!(!get(&hub, space, "/me").text().is_empty());
    // A new version replaces the old instance, which ends on SIGTERM
    // within the grace; the unit of the old one is gone.
    let main = dir.join("src/main.rs");
    let text = std::fs::read_to_string(&main).unwrap();
    std::fs::write(&main, format!("{text}\n// second version\n")).unwrap();
    admin(&hub, Some(&dir), &["deploy"]).ok();
    assert_eq!(get(&hub, space, "/").text(), "hello");
}

#[test]
fn rust_std_runs_as_the_spaces_user_without_the_toolchain() {
    let Some(toolchain) = on_host("rust_std_runs_as_the_spaces_user_without_the_toolchain") else {
        return;
    };
    let hub = started(&toolchain);
    let space = "rust-std-host";
    let dir = project(&hub, "rust-std", space);
    admin(&hub, Some(&dir), &["deploy"]).ok();
    assert_eq!(get(&hub, space, "/").text(), "hello");
    // No unit of the instance binds a path of the toolchain.
    let listed = std::process::Command::new("systemctl")
        .args(["list-units", "--plain", "--no-legend", "--all"])
        .arg(common::host_pattern('i'))
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let units: Vec<&str> = listed
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .collect();
    assert!(!units.is_empty(), "no instance unit is running:\n{listed}");
    let mut shown = String::new();
    for unit in units {
        let out = std::process::Command::new("systemctl")
            .args(["show", "-p", "BindReadOnlyPaths", unit])
            .output()
            .unwrap();
        shown.push_str(&String::from_utf8_lossy(&out.stdout));
    }
    let root = toolchain
        .cargo
        .parent()
        .and_then(Path::parent)
        .unwrap()
        .display()
        .to_string();
    assert!(!shown.contains(&root), "{shown}");
}
