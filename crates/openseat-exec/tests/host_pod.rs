//! The neutral cases on the host-pod kind, which runs an agent and a
//! launcher as processes of the host under the remote machine (stage 6,
//! piece 6.1-B), with the rows in memory.

#![cfg(feature = "host-pod")]

use openseat_exec::backend::{Backend, Status};
use openseat_exec::conformance::{lifecycle, volumes, wait_ready};
use openseat_types::id::SpaceId;
use std::time::Duration;

#[path = "support/host_pod.rs"]
mod fixture;

/// Every case of `lifecycle::run_all`. `never_connects_through_a_link`
/// is among them: the agent opens the application's socket without
/// following a link, and answers the opening of a relay stream with its
/// refusal, so `connect` fails (6.1-D3).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_host_pod_kind_passes_the_lifecycle_cases() {
    let f = fixture!();
    let backend = f.backend();
    let h = &f.harness;
    lifecycle::starts_and_serves(&backend, h).await;
    lifecycle::never_connects_through_a_link(&backend, h).await;
    lifecycle::gives_only_the_specs_environment(&backend, h).await;
    lifecycle::writes_output_to_its_log(&backend, h).await;
    lifecycle::stops_within_the_grace_period(&backend, h).await;
    lifecycle::kills_after_the_grace_period(&backend, h).await;
    lifecycle::reports_an_exit_at_start(&backend, h).await;
    lifecycle::keeps_the_whole_log_after_an_exit(&backend, h).await;
    lifecycle::refuses_a_command_that_cannot_run(&backend, h).await;
    lifecycle::lists_instances_with_their_metadata(&backend, h).await;
    lifecycle::fails_for_an_instance_it_does_not_hold(&backend).await;
    if lifecycle::moves_a_space_or_refuses(&backend, SpaceId::new()).await {
        lifecycle::moves_data_unchanged(&backend, h).await;
    }
    lifecycle::ends_an_instance_at_its_moving_deadline(&backend, h).await;
    assert!(backend.list().await.unwrap().is_empty());
    assert!(f.cluster.pods().is_empty(), "no pod is left behind");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_object_adopts_running_instances() {
    let f = fixture!();
    lifecycle::adopts_after_restart(|| f.backend(), &f.harness).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_started_instance_is_running_after_its_probe() {
    let f = fixture!();
    let backend = f.backend();
    let i = backend.start(f.harness.spec(&[])).await.unwrap();
    wait_ready(&backend, &i, Duration::from_secs(20)).await;
    assert_eq!(backend.status(&i).await.unwrap(), Status::Running);
    backend.stop(&i, Duration::from_secs(5)).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_host_pod_kind_refuses_a_spec_with_volumes() {
    let f = fixture!();
    volumes::a_kind_without_volumes_refuses_the_spec(&f.backend(), &f.harness).await;
    assert!(f.cluster.pods().is_empty(), "no pod was asked for");
}
