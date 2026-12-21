//! The Rust toolchain a test builds with.
//!
//! A test that runs a real `cargo` takes `OPENSEAT_TEST_CARGO` when it is
//! set, and else the `cargo` that builds the tests, with `rustc` beside it.
//! A rustup proxy is refused: it may read `rust-toolchain.toml` and download.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;

/// A toolchain's own `cargo` and the `rustc` beside it.
#[derive(Clone, Debug)]
pub struct TestToolchain {
    pub cargo: PathBuf,
    pub rustc: PathBuf,
    /// The release, such as `1.97.0`.
    pub release: String,
}

/// Whether `cargo` is a rustup proxy and not a toolchain's own binary.
fn is_rustup_proxy(cargo: &Path) -> bool {
    match std::fs::canonicalize(cargo) {
        Ok(real) => real
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with("rustup")),
        Err(_) => true,
    }
}

fn describe(cargo: &Path) -> Option<TestToolchain> {
    if !cargo.is_absolute() || is_rustup_proxy(cargo) {
        return None;
    }
    let rustc = cargo.parent()?.join("rustc");
    if !rustc.is_file() || is_rustup_proxy(&rustc) {
        return None;
    }
    let output = Command::new(&rustc).arg("-V").output().ok()?;
    let text = String::from_utf8(output.stdout).ok()?;
    let release = text.split_whitespace().nth(1)?.to_owned();
    Some(TestToolchain {
        cargo: cargo.to_path_buf(),
        rustc,
        release,
    })
}

/// The toolchain of the tests, or `None` when there is none.
pub fn toolchain() -> Option<TestToolchain> {
    match std::env::var_os("OPENSEAT_TEST_CARGO") {
        Some(path) if !path.is_empty() => describe(Path::new(&path)),
        _ => describe(Path::new(env!("CARGO"))),
    }
}

/// The toolchain, or `None` after the line that says the test is skipped.
/// With none found, the test fails unless `OPENSEAT_SKIP_HOST_TESTS=1`.
pub fn toolchain_or_skip(test: &str) -> Option<TestToolchain> {
    if let Some(found) = toolchain() {
        return Some(found);
    }
    if std::env::var("OPENSEAT_SKIP_HOST_TESTS").as_deref() == Ok("1") {
        eprintln!("skipped: no Rust toolchain (set OPENSEAT_TEST_CARGO): {test}");
        println!("skipped: no Rust toolchain (set OPENSEAT_TEST_CARGO)");
        return None;
    }
    panic!("{test}: no Rust toolchain; set OPENSEAT_TEST_CARGO to a toolchain's own cargo");
}
