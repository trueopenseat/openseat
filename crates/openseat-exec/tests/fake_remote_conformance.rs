//! The conformance suite on the fake remote kind (stage 6, piece 6.0-A):
//! the neutral cases through the boxed stream of a kind whose connection
//! is no socket, and whose Hub socket place is relayed (C21, C22).

use openseat_exec::backend::{Backend, HubSocketPlace, Location, Storage};
use openseat_exec::conformance::protections::{self, Outcome};
use openseat_exec::conformance::{Harness, http_get, lifecycle, runs, volumes, wait_ready};
use openseat_exec::env::BuildSettings;
use openseat_exec::fake_remote::{FakeRemoteBackend, KIND};
use openseat_exec::kinds::check_declarations;
use openseat_types::config::BackendKind;
use openseat_types::id::{InstanceId, SpaceId};
use openseat_types::paths::Layout;
use std::time::Duration;

const PYTHON: &str = "/usr/local/bin/python3";

struct Fixture {
    // Held for its directory.
    _dir: tempfile::TempDir,
    layout: Layout,
    harness: Harness,
}

impl Fixture {
    fn new() -> Self {
        // Socket paths are limited to 107 bytes: a short path of its own.
        let dir = tempfile::Builder::new()
            .prefix("osr")
            .tempdir_in("/tmp")
            .unwrap();
        let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
        let harness = Harness::new(&layout, PYTHON).unwrap();
        Self {
            _dir: dir,
            layout,
            harness,
        }
    }

    fn backend(&self) -> FakeRemoteBackend {
        FakeRemoteBackend::new(self.layout.clone(), BuildSettings::default())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_fake_remote_kind_passes_the_lifecycle_cases_through_the_boxed_stream() {
    let fixture = Fixture::new();
    let backend = fixture.backend();
    lifecycle::run_all(&backend, &fixture.harness).await;
    assert!(
        backend.list().await.unwrap().is_empty(),
        "nothing is left behind"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_object_of_the_fake_remote_kind_adopts_running_instances() {
    let fixture = Fixture::new();
    lifecycle::adopts_after_restart(|| fixture.backend(), &fixture.harness).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_fake_remote_kind_passes_the_protection_cases() {
    let fixture = Fixture::new();
    let backend = fixture.backend();
    let outcomes = protections::check_all(&backend, || fixture.backend(), &fixture.harness).await;
    assert_eq!(outcomes.len(), 6);
    assert!(
        outcomes.iter().all(|(_, o)| *o == Outcome::NotDeclared),
        "{outcomes:?}"
    );
    protections::assert_protections(&backend, || fixture.backend(), &fixture.harness, &[]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_fake_remote_kind_passes_the_run_cases() {
    let fixture = Fixture::new();
    let backend = fixture.backend();
    runs::run_all(&backend, &fixture.harness, &[]).await;
    runs::outlives_the_backend_object(|| fixture.backend(), &fixture.harness, None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_place_is_relayed_and_lists_the_registered_instances() {
    let fixture = Fixture::new();
    let backend = fixture.backend();
    let (space, instance) = (SpaceId::new(), InstanceId::new());
    let place = backend.hub_socket_dir(space, &instance).await.unwrap();
    assert_eq!(place, HubSocketPlace::Relayed);
    assert!(place.as_local().is_none());
    assert_eq!(
        backend.hub_socket_dirs().await.unwrap(),
        std::slice::from_ref(&instance)
    );
    backend.remove_hub_socket_dir(&instance).await.unwrap();
    backend.remove_hub_socket_dir(&instance).await.unwrap();
    assert!(backend.hub_socket_dirs().await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_kind_declares_the_remote_set_and_the_factory_takes_it_for_kubernetes_only() {
    let fixture = Fixture::new();
    let caps = fixture.backend().capabilities();
    assert_eq!(caps.kind, KIND);
    assert_eq!(caps.location, Location::Remote);
    assert_eq!(caps.storage, Storage::Volume);
    assert!(check_declarations(BackendKind::Kubernetes, &caps).is_ok());
    for kind in [
        BackendKind::Process,
        BackendKind::Systemd,
        BackendKind::Podman,
    ] {
        let err = check_declarations(kind, &caps).unwrap_err();
        assert!(err.contains("location = remote"), "{err}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_goes_through_the_relay_and_back() {
    let fixture = Fixture::new();
    let backend = fixture.backend();
    let spec = fixture.harness.spec(&[]);
    let instance = backend.start(spec).await.unwrap();
    wait_ready(&backend, &instance, Duration::from_secs(20)).await;
    let (status, _) = http_get(&backend, &instance, "/").await.unwrap();
    assert_eq!(status, 200);
    backend
        .stop(&instance, Duration::from_secs(5))
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_fake_remote_kind_refuses_a_spec_with_volumes() {
    let fixture = Fixture::new();
    volumes::a_kind_without_volumes_refuses_the_spec(&fixture.backend(), &fixture.harness).await;
}
