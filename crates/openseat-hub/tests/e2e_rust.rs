//! Rust content for real: the `openseat-hub` binary with the testing-only
//! `process` backend, the `openseat` CLI and a Rust toolchain.
//!
//! The toolchain is `OPENSEAT_TEST_CARGO` when it is set, else the `cargo`
//! that builds the tests (`common/toolchain.rs`). The fixtures are
//! `tests/fixtures/rust-std` and `script-rust`, which have no
//! dependencies, so no network is needed.
//!
//! The same tests on the systemd backend, with a dependency from crates.io,
//! are in `e2e_systemd_rust.rs`.

mod common;

use common::toolchain::{TestToolchain, toolchain_or_skip};
use common::{ADMIN_PASSWORD, Hub, Ran};
use std::path::{Path, PathBuf};

const HOST: &str = "content.test";

/// A Hub on `process` that lists the test toolchain, with its content on
/// the one host, started, and the administrator signed in.
fn rust_hub(toolchain: &TestToolchain) -> Hub {
    let mut hub = Hub::with_content(&format!("mode = \"host\"\nhost = \"{HOST}\"\n"));
    let mut config = std::fs::read_to_string(hub.config_path()).unwrap();
    config.push_str(&format!(
        "\n[[interpreters.rust]]\nversion = \"{}\"\npath = \"{}\"\n",
        toolchain.release,
        toolchain.cargo.display()
    ));
    std::fs::write(hub.config_path(), config).unwrap();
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

/// A copy of a fixture, with the project file of the type and space.
fn project(hub: &Hub, fixture: &str, space: &str, content_type: &str, more: &str) -> PathBuf {
    let dir = hub.dir.path().join("projects").join(space);
    copy_tree(
        &Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures")
            .join(fixture),
        &dir,
    );
    std::fs::write(
        dir.join("openseat.toml"),
        format!("[space]\nname = \"{space}\"\ntype = \"{content_type}\"\n{more}"),
    )
    .unwrap();
    dir
}

/// What the space answers to its administrator.
fn get(hub: &Hub, space: &str, path: &str) -> common::Reply {
    let bearer = format!("Bearer {}", hub.token("admin"));
    common::http(
        hub.port,
        "GET",
        &format!("{HOST}:{}", hub.port),
        &format!("/s/{space}{path}"),
        &[("Authorization", &bearer)],
        None,
    )
}

#[test]
fn rust_std_is_deployed_served_and_reused() {
    let Some(toolchain) = toolchain_or_skip("rust_std_is_deployed_served_and_reused") else {
        return;
    };
    let hub = rust_hub(&toolchain);
    let space = "rust-std-fixture";
    let dir = project(&hub, "rust-std", space, "rust", "");

    let first = admin(&hub, Some(&dir), &["deploy"]).ok();
    for expected in ["compile  network closed", "binary   rust-std,"] {
        assert!(
            first.all().contains(expected),
            "no `{expected}` in:\n{}",
            first.all()
        );
    }
    assert_eq!(get(&hub, space, "/").text(), "hello");
    assert_eq!(get(&hub, space, "/me").text(), "admin");
    assert_eq!(
        get(&hub, space, "/prefix").text(),
        format!("/s/{space}|/prefix")
    );

    // Only the capacity changed: the environment is reused, nothing builds.
    std::fs::write(
        dir.join("openseat.toml"),
        format!("[space]\nname = \"{space}\"\ntype = \"rust\"\n\n[capacity]\nmax_instances = 2\n"),
    )
    .unwrap();
    let second = admin(&hub, Some(&dir), &["deploy"]).ok();
    assert!(
        second
            .all()
            .contains("the environment exists already; nothing is built"),
        "{}",
        second.all()
    );
    assert!(
        !second.all().contains("compile  network closed"),
        "{}",
        second.all()
    );
    assert_eq!(get(&hub, space, "/").text(), "hello");

    // A changed source file is built again.
    let main = dir.join("src/main.rs");
    let text = std::fs::read_to_string(&main).unwrap();
    std::fs::write(&main, text.replace("\"hello\"", "\"hello again\"")).unwrap();
    let third = admin(&hub, Some(&dir), &["deploy"]).ok();
    assert!(
        third.all().contains("compile  network closed"),
        "{}",
        third.all()
    );
    assert_eq!(get(&hub, space, "/").text(), "hello again");
}

#[test]
fn script_rust_runs_on_demand_with_its_parameter() {
    let Some(toolchain) = toolchain_or_skip("script_rust_runs_on_demand_with_its_parameter") else {
        return;
    };
    let hub = rust_hub(&toolchain);
    let space = "script-rust-fixture";
    let dir = project(
        &hub,
        "script-rust",
        space,
        "script-rust",
        "\n[params.region]\ntype = \"string\"\ndefault = \"north\"\nchoices = [\"north\", \"south\"]\n",
    );
    admin(&hub, Some(&dir), &["deploy"]).ok();
    let south = admin(
        &hub,
        Some(&dir),
        &["run", "--param", "region=south", "--follow"],
    )
    .ok();
    assert!(south.stdout.contains("report for south"), "{}", south.all());
    let north = admin(&hub, Some(&dir), &["run", "--follow"]).ok();
    assert!(north.stdout.contains("report for north"), "{}", north.all());
}

#[test]
fn an_unlisted_toolchain_is_refused_listing_what_is_installed() {
    let Some(toolchain) =
        toolchain_or_skip("an_unlisted_toolchain_is_refused_listing_what_is_installed")
    else {
        return;
    };
    let hub = rust_hub(&toolchain);
    let space = "rust-nightly-fixture";
    let dir = project(
        &hub,
        "rust-std",
        space,
        "rust",
        "\n[runtime]\nrust = \"nightly\"\n",
    );
    let failed = admin(&hub, Some(&dir), &["deploy"]);
    assert_eq!(failed.code, 1, "{}", failed.all());
    assert!(
        failed.all().contains("restore.interpreter_unavailable"),
        "{}",
        failed.all()
    );
    assert!(
        failed.all().contains(&toolchain.release),
        "the message does not list {}: {}",
        toolchain.release,
        failed.all()
    );
}
