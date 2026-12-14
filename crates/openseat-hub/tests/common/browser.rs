//! What the tests in a real browser share: whether they were switched off,
//! the check that Node can load Playwright, and running a driver script of
//! `tests/browser/`. A script only observes: it prints one JSON object,
//! and the Rust test decides.
//!
//! A test program that uses this file names it with
//! `#[path = "common/browser.rs"] mod browser;`.

#![allow(dead_code)]

use serde_json::Value;
use std::path::Path;
use std::process::Command;

pub const SKIP: &str = "OPENSEAT_SKIP_BROWSER_TESTS";

/// Whether the browser tests were switched off. Said aloud, so that a
/// run without them cannot be mistaken for a run with them.
pub fn skipped() -> bool {
    let skip = std::env::var(SKIP).is_ok_and(|v| v == "1");
    if skip {
        eprintln!("SKIPPED: {SKIP}=1, so nothing was checked in a browser.");
    }
    skip
}

/// Whether a test that needs names resolved to this machine is left out
/// because the browser chosen by `OPENSEAT_TEST_BROWSER` is WebKit, which
/// has no switch for names. Said aloud, as `skipped` does.
pub fn skipped_without_names(what: &str) -> bool {
    let webkit = std::env::var("OPENSEAT_TEST_BROWSER").is_ok_and(|v| v == "webkit");
    if webkit {
        eprintln!(
            "SKIPPED: {what} did not run: WebKit cannot map host names; use chromium or firefox."
        );
    }
    webkit
}

/// Fails, naming the way out, unless Node can load Playwright.
pub fn require_playwright() {
    let how = format!(
        "The browser tests need Node with the `playwright` package and its Chromium. \
         Install them, or set {SKIP}=1 to skip these tests."
    );
    let probe = Command::new("node")
        .args(["-e", "require('playwright').chromium.executablePath()"])
        .output()
        .unwrap_or_else(|e| panic!("`node` could not be run ({e}). {how}"));
    assert!(
        probe.status.success(),
        "Node cannot load Playwright:\n{}\n{how}",
        String::from_utf8_lossy(&probe.stderr)
    );
}

/// Runs `tests/browser/<script>` with `input` and returns what it
/// observed. `log` gives the Hub's log for the message of a failure.
pub fn drive(script: &str, input: &Value, log: impl Fn() -> String) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/browser")
        .join(script);
    let output = Command::new("node")
        .arg(path)
        .env("OPENSEAT_BROWSER_TEST", input.to_string())
        .output()
        .expect("node runs");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let seen: Value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!(
            "the browser script printed no result ({e}):\n{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        )
    });
    assert!(
        output.status.success() && seen["ok"] == true,
        "the browser script failed after {}:\n{}\nthe pages then: {:#}\nthe browser's console: {:#}\nthe Hub's log:\n{}",
        seen["steps"],
        seen["error"].as_str().unwrap_or(""),
        seen["pages"],
        seen["console_errors"],
        log()
    );
    seen
}
