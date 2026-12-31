//! A Phoenix LiveView project from end to end (EL6), on the testing-only
//! `process` backend and in a real browser. `common/phoenix.rs` says what it
//! needs; `e2e_systemd_elixir.rs` does the same on `systemd`.

#[path = "common/browser.rs"]
mod browser;
mod common;
#[path = "../../openseat-exec/tests/support/elixir.rs"]
mod elixir;
#[path = "common/phoenix.rs"]
mod phoenix;
#[path = "common/phoenix_git.rs"]
mod phoenix_git;
#[path = "common/standin.rs"]
mod standin;
#[path = "common/world.rs"]
mod world;

use phoenix::{Site, with_a_browser};
use std::time::Duration;

/// Whether a process of this instance runs. Its command line does not name
/// the instance; its environment does.
fn runs(instance: &str) -> bool {
    let named = format!("OPENSEAT_INSTANCE={instance}");
    std::fs::read_dir("/proc").unwrap().flatten().any(|entry| {
        std::fs::read(entry.path().join("environ")).is_ok_and(|environment| {
            environment
                .split(|byte| *byte == 0)
                .any(|one| one == named.as_bytes())
        })
    })
}

#[test]
fn a_phoenix_project_deploys_and_its_liveview_counts() {
    let Some(tools) = with_a_browser(phoenix::tools(
        "a_phoenix_project_deploys_and_its_liveview_counts",
    )) else {
        return;
    };
    phoenix::counts(&Site::deployed(&tools, phoenix::TWO_INSTANCES));
}

#[test]
fn another_origin_gets_no_liveview() {
    let Some(tools) = phoenix::tools("another_origin_gets_no_liveview") else {
        return;
    };
    phoenix::no_other_origin(&Site::deployed(&tools, ""));
}

#[test]
fn a_visitor_stays_signed_in_over_a_restart_and_a_new_version() {
    let Some(tools) = with_a_browser(phoenix::tools(
        "a_visitor_stays_signed_in_over_a_restart_and_a_new_version",
    )) else {
        return;
    };
    let site = Site::deployed(&tools, &phoenix::soon_replaced());
    phoenix::stays_signed_in(&site, |site, old, asked| {
        // The Hub kills after the grace, which began after `asked`.
        while runs(old) {
            assert!(
                asked.elapsed() < phoenix::STOP_GRACE,
                "{old} was killed, not ended by SIGTERM:\n{}",
                site.log_of(old)
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        eprintln!("MEASURED: ended {:?} after the restart", asked.elapsed());
        let log = site.log_of(old);
        assert!(log.contains("SIGTERM received - shutting down"), "{log}");
    });
}

#[test]
fn a_phoenix_project_deploys_from_git() {
    let Some(tools) = phoenix::tools("a_phoenix_project_deploys_from_git") else {
        return;
    };
    phoenix_git::deploys_and_follows(&tools);
}
