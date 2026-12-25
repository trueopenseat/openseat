//! The conformance suite on the systemd backend, through the real helper
//! and a real systemd. See `host/mod.rs` for what a host test needs and
//! for the rule that it fails, never skips silently, without a host.
//!
//! What must hold everywhere:
//!
//! *   the lifecycle cases, and adoption by a second backend object;
//! *   the cases of runs: a result with its exit code, the time limit,
//!     a stop, the output handed over or refused, and a run that ends
//!     while no backend object is there;
//! *   the cases of volumes: two spaces share one by its group, and one is
//!     removed whole, with nothing of the volume beside it;
//! *   the helper's probe runs and no protection it declares present is
//!     violated by the suite's own attempt;
//! *   the suite's attempts on the filesystem view, the users, the socket
//!     of a peer, the denied network and the restart all end refused;
//! *   `fs_isolation`, `distinct_identity` and `survives_hub_restart` are
//!     declared present;
//! *   a resolution (stage 3b) runs as a build unit and hands over its
//!     `pylock.toml`, and one given up is removed with its unit.
//!
//! What depends on the host, and is reported loudly when it does not hold:
//!
//! *   `resource_limits` needs the memory, pids and cpu controllers of
//!     control groups. Where one is missing, which is detected from the
//!     kernel's own list, the limit attempt is not asserted and the test
//!     prints why. Where all are there, the attempt must be stopped.

mod host;

use host::{Host, host_tests_can_run, missing_controllers, should_run};
use openseat_exec::backend::{Backend, Protection};
use openseat_exec::conformance::protections::{self, Outcome};
use openseat_exec::conformance::{Harness, lifecycle, runs, volumes};
use openseat_exec::systemd::protocol::ProbeOutcome;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_systemd_backend_passes_the_conformance_suite() {
    if !should_run() {
        return;
    }
    let host = Host::read();
    let harness = Harness::new(&host.layout, &host.python)
        .expect("the Hub's data directory is writable")
        .with_env_path(host.empty_environment());

    let first = host.backend();
    lifecycle::run_all(&first, &harness).await;
    lifecycle::adopts_after_restart(|| host.backend(), &harness).await;

    // Runs: to completion with their result, at the time limit, stopped,
    // with output handed over or refused, and outliving a backend object
    // as they outlive a Hub.
    // The unit's `RestrictSUIDSGID=` forbids a set-user-id file: the
    // workload's `chmod 4755` is refused (C139). A named pipe, a hard link
    // to its own file and a link out are not forbidden by its properties
    // (`@system-service` has `mknodat` and `linkat`; the link is its own
    // file), so those must be made and refused by name.
    // The helper is asked once whether it can arm a deadline, as the Hub
    // does when it establishes the backend; the case of the moving
    // deadline then runs on the real host with what the backend says.
    first.learn_deadline().await;
    assert!(
        first.capabilities().moving_deadline,
        "the helper of this build can arm a deadline"
    );
    runs::run_all(&first, &harness, &[runs::Hostile::SetId]).await;
    runs::outlives_the_backend_object(|| host.backend(), &harness, None).await;

    // Volumes, by the real helper: units of two spaces, so of two users,
    // share one by its group (GX-65), and a read-only mount is one.
    volumes::run_all(&first, &harness, true).await;

    // Before a probe nothing is declared.
    assert_eq!(first.capabilities().missing(&Protection::ALL).len(), 6);
    let checks = first.establish().await.expect("the helper probes the host");
    eprintln!("the helper's probe:");
    for check in &checks {
        eprintln!(
            "  {:?} {} {}: {:?} ({})",
            check.scope,
            check.protection.as_str(),
            check.name,
            check.outcome,
            check.detail
        );
    }
    let caps = first.capabilities();
    let controllers = missing_controllers();

    for protection in Protection::ALL {
        let declared = caps.has(protection);
        let outcome = protections::attempt(protection, &first, &|| host.backend(), &harness).await;
        eprintln!("conformance attempt `{protection}`: declared {declared}, {outcome:?}");
        match (protection, &outcome) {
            (_, Outcome::Verified) => {}
            (Protection::ResourceLimits, Outcome::Violated(what)) if !controllers.is_empty() => {
                assert!(
                    !declared,
                    "the probe declares `resource_limits` and yet: {what}"
                );
                eprintln!(
                    "NOT VERIFIED HERE: `resource_limits`: this host's control groups have no \
                     {} controller (read from /sys/fs/cgroup), so the kernel cannot enforce \
                     a unit's limits: {what}. The Hub refuses deployments that require it.",
                    controllers.join(", ")
                );
            }
            (_, Outcome::Violated(what)) => panic!("`{protection}` does not hold: {what}"),
            (_, Outcome::NotDeclared) => unreachable!("`attempt` always attempts"),
        }
    }

    for required in [
        Protection::FsIsolation,
        Protection::DistinctIdentity,
        Protection::SurvivesHubRestart,
    ] {
        assert!(
            caps.has(required),
            "`{required}` is not established on this host: {:?}",
            caps.report(required)
        );
    }
    // With the controllers there, the probe must have seen limits hold.
    if controllers.is_empty() {
        assert!(
            caps.has(Protection::ResourceLimits),
            "all controllers are present and the probe did not see limits hold: {:?}",
            caps.report(Protection::ResourceLimits)
        );
    } else {
        assert!(
            !caps.has(Protection::ResourceLimits),
            "limits cannot hold without the {} controller, and the probe says they do",
            controllers.join(", ")
        );
    }
    // The probe never calls a succeeded attempt a protection.
    for report in &caps.protections {
        let allowed = checks.iter().any(|c| {
            c.protection.as_str() == report.protection.as_str()
                && c.outcome != ProbeOutcome::Refused
                && c.scope == openseat_exec::systemd::protocol::ProbeScope::Instances
        });
        assert!(
            !(allowed && report.instances.is_present()),
            "`{}` is declared present although an attempt succeeded",
            report.protection
        );
        if !report.instances.is_present() {
            eprintln!(
                "NOT ESTABLISHED on this host: `{}` for instances: {:?}",
                report.protection, report.instances
            );
        }
    }
}

/// A resolution (stage 3b) in the real build sandbox: `start_resolve`
/// runs `uv pip compile` as a build unit through the build proxy, and
/// `finish_build` hands the `pylock.toml` to the Hub; nothing of it is
/// left. A resolution whose caller gives up is stopped and removed by
/// `discard_resolution`. Reaches pypi.org, as the other host tests do.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resolution_runs_in_the_build_sandbox_and_is_removed_when_given_up() {
    use openseat_exec::backend::LogSink;
    use openseat_exec::env::{ResolveRequest, resolve_key};
    use openseat_types::id::BuildId;
    use std::time::Duration;
    if !should_run() {
        return;
    }
    let host = Host::read();
    let backend = host.backend();
    let python = host.config.interpreters.python[0].version.clone();
    let request = ResolveRequest {
        id: BuildId::new(),
        requirements: "# a comment\nidna==3.10\n".into(),
        python: python.clone(),
    };
    let (sink, lines) = LogSink::collect();
    let resolved = backend
        .resolve(&request, sink)
        .await
        .unwrap_or_else(|e| panic!("{e:?}\n{}", lines.lock().unwrap().join("\n")));
    assert!(
        resolved.lockfile.contains("name = \"idna\""),
        "{}",
        resolved.lockfile
    );
    assert!(
        resolved.lockfile.contains("sha256"),
        "{}",
        resolved.lockfile
    );
    assert!(
        !host.layout.build(request.id).exists(),
        "the scratch directory"
    );
    assert!(
        !host.layout.environment(&resolve_key(request.id)).exists(),
        "the output directory"
    );

    // Given up while uv works: a package file that takes uv a while.
    let slow = ResolveRequest {
        id: BuildId::new(),
        requirements: "fastapi\nuvicorn[standard]\npandas\nscipy\n".into(),
        python,
    };
    let given_up = tokio::time::timeout(
        Duration::from_millis(1500),
        backend.resolve(&slow, LogSink::discard()),
    )
    .await;
    backend
        .discard_resolution(slow.id)
        .await
        .expect("what the resolution left is removed");
    if given_up.is_ok() {
        eprintln!("NOTE: the resolution ended before it was given up; only its removal was tried");
    }
    assert!(
        !host.layout.build(slow.id).exists(),
        "the scratch directory"
    );
    assert!(
        !host.layout.environment(&resolve_key(slow.id)).exists(),
        "the output directory"
    );
    // The unit is gone: discarding again finds nothing and succeeds.
    backend.discard_resolution(slow.id).await.unwrap();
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
        assert!(err.contains(host::SKIP_VARIABLE));
    }
}
