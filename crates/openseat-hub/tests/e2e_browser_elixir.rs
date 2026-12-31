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
#[path = "common/phoenix_migration.rs"]
mod phoenix_migration;
#[path = "common/phoenix_path.rs"]
mod phoenix_path;
#[path = "common/standin.rs"]
mod standin;
#[path = "common/world.rs"]
mod world;

use phoenix::{Site, with_a_browser};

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
fn a_new_version_with_a_changed_table() {
    let Some(tools) = with_a_browser(phoenix::tools("a_new_version_with_a_changed_table")) else {
        return;
    };
    phoenix_migration::a_changed_table(&tools, runs);
}

#[test]
fn a_phoenix_project_works_under_a_path() {
    let Some(tools) = with_a_browser(phoenix::tools("a_phoenix_project_works_under_a_path")) else {
        return;
    };
    phoenix_path::works_under_a_path(&phoenix_path::under_a_path(
        &tools,
        phoenix::TWO_INSTANCES,
        phoenix_path::change_for_a_path,
    ));
}

/// The filter of the messages of a page that stays open while its instance is
/// replaced.
#[test]
fn only_a_closed_connection_is_left_out_of_what_the_browser_says() {
    let said = |why: &str| {
        phoenix::is_the_lost_connection(&format!(
            "WebSocket connection to 'wss://hello.apps.test:1/live/websocket?vsn=2.0.0' failed: {why}"
        ))
    };
    assert!(said(
        "WebSocket is closed before the connection is established."
    ));
    assert!(said(
        "Connection closed before receiving a handshake response"
    ));
    for status in ["403", "503"] {
        assert!(!said(&format!(
            "Error during WebSocket handshake: Unexpected response code: {status}"
        )));
    }
    assert!(!phoenix::is_the_lost_connection("Uncaught Error: closed"));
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
        phoenix::ends_on_sigterm(site, old, asked, || runs(old));
    });
}

#[test]
fn a_phoenix_project_deploys_from_git() {
    let Some(tools) = phoenix::tools("a_phoenix_project_deploys_from_git") else {
        return;
    };
    phoenix_git::deploys_and_follows(&tools);
}
