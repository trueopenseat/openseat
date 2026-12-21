//! The Rust fixtures build with no network, and need nothing of the
//! repository around them.

#[path = "support/toolchain.rs"]
mod toolchain;

use std::path::{Path, PathBuf};
use std::process::Command;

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

fn run(toolchain: &toolchain::TestToolchain, dir: &Path, home: &Path, args: &[&str]) -> String {
    let bin = toolchain
        .cargo
        .parent()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let output = Command::new(&toolchain.cargo)
        .args(args)
        .current_dir(dir)
        .env_clear()
        .env("PATH", format!("{bin}:/usr/bin:/bin"))
        .env("HOME", home)
        .env("CARGO_HOME", home.join("cargo-home"))
        .env("RUSTC", &toolchain.rustc)
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "cargo {args:?} failed:\n{text}");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn each_fixture_but_rust_axum_builds_with_no_network() {
    let Some(toolchain) = toolchain::toolchain_or_skip("each_fixture_but_rust_axum_builds") else {
        return;
    };
    for name in ["rust-std", "script-rust", "rust-workspace", "rust-hostile"] {
        let scratch = tempfile::tempdir().unwrap();
        let project = scratch.path().join("project");
        copy(&fixture(name), &project);
        // The Hub never reads the program's own `.cargo`.
        std::fs::remove_dir_all(project.join(".cargo")).ok();
        run(
            &toolchain,
            &project,
            scratch.path(),
            &["build", "--frozen", "--offline", "--profile", "release"],
        );
    }
    let lock = std::fs::read_to_string(fixture("rust-axum").join("Cargo.lock")).unwrap();
    assert!(lock.contains("version = 4"), "{lock}");
}

#[test]
fn the_fixtures_do_what_their_text_says() {
    let Some(toolchain) = toolchain::toolchain_or_skip("the_fixtures_do_what_their_text_says")
    else {
        return;
    };
    let scratch = tempfile::tempdir().unwrap();
    let project = scratch.path().join("project");
    copy(&fixture("rust-workspace"), &project);
    for (features, expected) in [(vec![], "hello"), (vec!["--features", "loud"], "HELLO")] {
        let mut args = vec![
            "run",
            "--frozen",
            "--offline",
            "-p",
            "web",
            "--bin",
            "web-server",
        ];
        args.extend(features);
        args.extend(["--", "--once"]);
        let said = run(&toolchain, &project, scratch.path(), &args);
        assert_eq!(said.trim(), expected);
    }
    let script = tempfile::tempdir().unwrap();
    let project = script.path().join("project");
    copy(&fixture("script-rust"), &project);
    let said = run(
        &toolchain,
        &project,
        script.path(),
        &["run", "--frozen", "--offline"],
    );
    assert_eq!(said.trim(), "report for north");
}
