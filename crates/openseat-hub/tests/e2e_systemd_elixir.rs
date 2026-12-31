//! The Phoenix project of `e2e_browser_elixir.rs` on the `systemd` backend
//! (EL6), for a host that `scripts/host-tests.sh` has set up:
//!
//! ```text
//! scripts/host-tests.sh e2e_systemd_elixir
//! ```
//!
//! The script names the backend, installs `openseat-mix` where a package
//! does, and lists hex.pm's and GitHub's hosts, Elixir and the tools of the
//! assets for the helper. Without a host (`OPENSEAT_SKIP_HOST_TESTS=1`)
//! each test says it is skipped.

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

use common::{TestBackend, test_backend};
use phoenix::{SPACE, STOP_GRACE, Site, Tools, with_a_browser};
use std::os::unix::fs::MetadataExt;
use std::process::Command;
use std::time::{Duration, Instant};

/// [`phoenix::tools`], on a host with the helper.
fn on_host(test: &str) -> Option<Tools> {
    if std::env::var_os("OPENSEAT_HOST_CONFIG").is_none() {
        if std::env::var("OPENSEAT_SKIP_HOST_TESTS").as_deref() == Ok("1") {
            eprintln!("skipped: not on a prepared host: {test}");
            println!("skipped: not on a prepared host");
            return None;
        }
        panic!("{test}: OPENSEAT_HOST_CONFIG is not set; use `scripts/host-tests.sh`");
    }
    assert_eq!(test_backend(), TestBackend::Systemd, "{test}");
    phoenix::tools(test)
}

/// One property of a unit, as `systemctl show` prints it.
fn property(unit: &str, name: &str) -> String {
    let output = Command::new("systemctl")
        .args(["show", unit, "-p", name, "--value"])
        .output()
        .expect("systemctl runs");
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// The unit's user is the space's own, and it gives the application the
/// directory it writes its database to.
fn runs_as_the_spaces_user(site: &Site) {
    let host = common::host_config();
    let id = site.api(&format!("/api/v1/spaces/{SPACE}"))["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let data = host.server.data_dir.join("spaces").join(id).join("data");
    let owner = data.metadata().unwrap().uid();
    let [first, last] = host.isolation.uid_range;
    assert!((first..=last).contains(&owner), "user {owner}");
    for instance in site.ready() {
        let unit = common::host_unit('i', &instance);
        assert_eq!(property(&unit, "User"), owner.to_string(), "{unit}");
        eprintln!(
            "MEASURED: {unit}: MemoryCurrent {}, MemoryPeak {}, TasksCurrent {}",
            property(&unit, "MemoryCurrent"),
            property(&unit, "MemoryPeak"),
            property(&unit, "TasksCurrent")
        );
    }
}

#[test]
fn a_phoenix_project_deploys_and_its_liveview_counts_on_systemd() {
    let Some(tools) = with_a_browser(on_host(
        "a_phoenix_project_deploys_and_its_liveview_counts_on_systemd",
    )) else {
        return;
    };
    let site = Site::deployed(&tools, phoenix::TWO_INSTANCES);
    phoenix::counts(&site);
    runs_as_the_spaces_user(&site);
}

#[test]
fn another_origin_gets_no_liveview_on_systemd() {
    let Some(tools) = on_host("another_origin_gets_no_liveview_on_systemd") else {
        return;
    };
    phoenix::no_other_origin(&Site::deployed(&tools, ""));
}

#[test]
fn a_visitor_stays_signed_in_over_a_restart_and_a_new_version_on_systemd() {
    let Some(tools) = with_a_browser(on_host(
        "a_visitor_stays_signed_in_over_a_restart_and_a_new_version_on_systemd",
    )) else {
        return;
    };
    let site = Site::deployed(&tools, &phoenix::soon_replaced());
    phoenix::stays_signed_in(&site, |site, old| {
        let unit = common::host_unit('i', old);
        let since = Instant::now();
        // A unit that ended well is gone; one that was killed is `failed`
        // until somebody resets it, or said so while it was loaded.
        loop {
            let active = property(&unit, "ActiveState");
            let result = property(&unit, "Result");
            assert!(
                result != "timeout" && active != "failed",
                "{unit} was killed: {active}, {result}\n{}",
                site.log_of(old)
            );
            if active == "inactive" {
                break;
            }
            assert!(since.elapsed() < STOP_GRACE, "{unit} is {active}");
            std::thread::sleep(Duration::from_millis(20));
        }
        eprintln!("MEASURED: the stop took {:?}", since.elapsed());
        let log = site.log_of(old);
        assert!(log.contains("SIGTERM received - shutting down"), "{log}");
    });
}

#[test]
fn a_phoenix_project_deploys_from_git_on_systemd() {
    let Some(tools) = on_host("a_phoenix_project_deploys_from_git_on_systemd") else {
        return;
    };
    phoenix_git::deploys_and_follows(&tools);
}
