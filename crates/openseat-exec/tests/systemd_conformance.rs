//! The conformance suite on the systemd backend, through the real helper.
//!
//! This needs a host: systemd as the service manager and a running
//! `openseat-helper`. On a machine without them the test FAILS. It does
//! not skip itself, because a security test that is silently skipped looks
//! like one that passed. Only the ordinary CI job, which has no such host,
//! sets `OPENSEAT_SKIP_HOST_TESTS=1`; then the test reports that it was
//! skipped and passes.
//!
//! On a host, the interpreter is taken from `OPENSEAT_TEST_PYTHON`
//! (default `/usr/bin/python3`) and must be listed in the helper's
//! configuration.

use openseat_exec::backend::Protection;
use openseat_exec::conformance::{Harness, lifecycle, protections};
use openseat_exec::env::BuildSettings;
use openseat_exec::systemd::SystemdBackend;
use openseat_exec::systemd::helper_client::HelperClient;
use openseat_exec::systemd::protocol::HELPER_SOCKET;
use openseat_types::paths::Layout;
use std::path::Path;

const SKIP_VARIABLE: &str = "OPENSEAT_SKIP_HOST_TESTS";

/// Why this machine cannot run the host tests, or `None` when it can.
fn missing() -> Option<String> {
    // The directory systemd creates when it is the service manager.
    if !Path::new("/run/systemd/system").is_dir() {
        return Some("systemd is not this machine's service manager".to_owned());
    }
    if !Path::new(HELPER_SOCKET).exists() {
        return Some(format!(
            "openseat-helper is not listening on {HELPER_SOCKET}"
        ));
    }
    None
}

/// Decides between running, skipping and failing. Returns whether to run.
fn host_tests_can_run(missing: Option<String>, skip: Option<&str>) -> Result<bool, String> {
    match (missing, skip) {
        (None, _) => Ok(true),
        (Some(why), Some("1")) => {
            eprintln!("SKIPPED: the systemd conformance suite did not run: {why}");
            Ok(false)
        }
        (Some(why), _) => Err(format!(
            "the systemd conformance suite cannot run here: {why}. Run it on a host with \
             systemd and the helper. Set {SKIP_VARIABLE}=1 only where a skipped security \
             test is acceptable and visible, as in the ordinary CI job"
        )),
    }
}

fn backend(layout: &Layout) -> SystemdBackend {
    SystemdBackend::new(
        layout.clone(),
        HelperClient::default(),
        BuildSettings::default(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_systemd_backend_passes_the_conformance_suite() {
    let skip = std::env::var(SKIP_VARIABLE).ok();
    match host_tests_can_run(missing(), skip.as_deref()) {
        Ok(true) => {}
        Ok(false) => return,
        Err(why) => panic!("{why}"),
    }
    let layout = Layout::default();
    let python =
        std::env::var("OPENSEAT_TEST_PYTHON").unwrap_or_else(|_| "/usr/bin/python3".into());
    let harness = Harness::new(&layout, python).expect("the Hub's data directory is writable");
    let first = backend(&layout);
    lifecycle::run_all(&first, &harness).await;
    lifecycle::adopts_after_restart(|| backend(&layout), &harness).await;
    // The default requires all six.
    protections::assert_protections(&first, || backend(&layout), &harness, &Protection::ALL).await;
}

#[test]
fn without_a_host_the_suite_fails_unless_the_skip_is_asked_for_by_name() {
    let no_systemd = || Some("systemd is not this machine's service manager".to_owned());
    assert_eq!(host_tests_can_run(None, None), Ok(true));
    assert_eq!(
        host_tests_can_run(None, Some("1")),
        Ok(true),
        "on a host it always runs"
    );
    assert_eq!(host_tests_can_run(no_systemd(), Some("1")), Ok(false));
    for not_asked in [None, Some(""), Some("0"), Some("true"), Some("yes")] {
        let err = host_tests_can_run(no_systemd(), not_asked).unwrap_err();
        assert!(err.contains("cannot run here"), "{not_asked:?}");
        assert!(err.contains(SKIP_VARIABLE));
    }
}
