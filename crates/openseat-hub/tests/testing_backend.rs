//! The Hub's tests run as an unprivileged user (docs/install.md); in the
//! hosted CI job a test checks that.

/// Set only by the steps of the hosted CI job that run the Hub's tests as
/// the runner's own user.
const UNPRIVILEGED_VARIABLE: &str = "OPENSEAT_TEST_UNPRIVILEGED";

fn is_root() -> bool {
    rustix::process::geteuid().is_root() || rustix::process::getuid().is_root()
}

#[test]
fn the_hubs_tests_run_as_a_user_other_than_root_where_the_ci_job_says_so() {
    if std::env::var(UNPRIVILEGED_VARIABLE).as_deref() != Ok("1") {
        eprintln!(
            "SKIPPED: {UNPRIVILEGED_VARIABLE} is not 1: nothing is asserted of the user here"
        );
        return;
    }
    assert!(
        !is_root(),
        "{UNPRIVILEGED_VARIABLE}=1 says the Hub's tests run unprivileged, and this one runs as \
         root"
    );
}
