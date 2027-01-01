//! The limit that the shared tests put on a command (`common::run_within`):
//! a command that waits for ever ends the test and says where it waited.

mod common;

use std::process::Command;
use std::time::{Duration, Instant};

fn shell(script: &str) -> Command {
    let mut command = Command::new("sh");
    command.args(["-c", script]);
    command
}

#[test]
fn a_command_that_ends_gives_its_code_and_all_it_printed() {
    let script = "cat; head -c 300000 /dev/zero | tr '\\0' x; echo bad >&2; exit 3";
    let ran = common::run_within(shell(script), Some("in\n"), Duration::from_secs(60)).unwrap();
    assert_eq!((ran.code, ran.stderr.as_str()), (3, "bad\n"));
    assert_eq!(ran.stdout.len(), 300_003);
    assert!(ran.stdout.starts_with("in\nxxx"));
}

#[test]
fn a_command_that_waits_is_killed_and_what_it_said_is_shown() {
    let begun = Instant::now();
    let limit = Duration::from_secs(1);
    let waited = common::run_within(shell("echo begun; exec sleep 31"), None, limit)
        .expect_err("it is not waited for");
    assert!(begun.elapsed() < Duration::from_secs(20));
    for part in ["within 1 s (it still ran)", "begun\n", "sleep 31"] {
        assert!(waited.contains(part), "{part}: {waited}");
    }
}

#[test]
fn an_output_that_stays_open_after_the_end_is_named() {
    let limit = Duration::from_secs(1);
    let waited = common::run_within(shell("sleep 32 & echo done"), None, limit)
        .expect_err("it is not waited for");
    assert!(waited.contains("its output is still open"), "{waited}");
    assert!(waited.contains("done\n"), "{waited}");
    assert!(waited.contains("sleep 32"), "{waited}");
}
