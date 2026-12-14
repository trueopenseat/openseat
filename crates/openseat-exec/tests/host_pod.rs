//! The neutral cases on the host-pod kind, which runs an agent and a
//! launcher as processes of the host under the remote machine (stage 6,
//! piece 6.1-B), with the rows in memory.

#![cfg(feature = "host-pod")]

use openseat_exec::backend::{Backend, Status};
use openseat_exec::conformance::{Harness, lifecycle, wait_ready};
use openseat_exec::env::BuildSettings;
use openseat_exec::host_pod::{HostPodBackend, HostPodCluster};
use openseat_exec::remote::authority::{
    Authorities, AuthorityKey, AuthoritySet, DEFAULT_CERT_LIFE, HubCredentials,
};
use openseat_exec::remote::machine::RemoteConfig;
use openseat_exec::remote::records::{MemRecords, OnlyMember};
use openseat_types::id::SpaceId;
use openseat_types::paths::Layout;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

const PYTHON: &str = "/usr/local/bin/python3";
const INSTALLATION: &str = "inst-test";

struct Fixture {
    _dir: tempfile::TempDir,
    layout: Layout,
    harness: Harness,
    cluster: Arc<HostPodCluster>,
    records: MemRecords,
    authorities: Authorities,
    members: AtomicU32,
}

impl Fixture {
    fn new() -> Option<Self> {
        let cluster = Arc::new(HostPodCluster::from_env()?);
        let dir = tempfile::Builder::new()
            .prefix("osh")
            .tempdir_in("/tmp")
            .unwrap();
        let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
        let harness = Harness::new(&layout, PYTHON).unwrap();
        let key = AuthorityKey::generate("test authority").unwrap();
        Some(Self {
            _dir: dir,
            layout,
            harness,
            cluster,
            records: MemRecords::new(),
            authorities: Authorities::new(AuthoritySet::single(key)),
            members: AtomicU32::new(0),
        })
    }

    fn backend(&self) -> HostPodBackend {
        let member = format!("member-{}", self.members.fetch_add(1, Ordering::Relaxed));
        let mut cfg = RemoteConfig::new("hostpod", INSTALLATION, &member, &member);
        cfg.check_listeners = false;
        cfg.poll = Duration::from_millis(20);
        HostPodBackend::new(
            self.layout.clone(),
            BuildSettings::default(),
            self.cluster.clone(),
            Arc::new(self.records.clone()),
            Arc::new(OnlyMember),
            HubCredentials::new(
                self.authorities.clone(),
                &member,
                INSTALLATION,
                DEFAULT_CERT_LIFE,
            ),
            cfg,
        )
    }
}

macro_rules! fixture {
    () => {
        match Fixture::new() {
            Some(f) => f,
            None => {
                eprintln!("skipped: build openseat-agent and openseat-shim first");
                return;
            }
        }
    };
}

/// Every case of `lifecycle::run_all` but `never_connects_through_a_link`:
/// a host pod shares the host's file system, so the agent, which connects
/// to the application's socket for a relay, follows a link to another
/// socket of the host as a process of the host does. In a pod the decoy is
/// not there (6.1-D3 proves the case on a real cluster).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_host_pod_kind_passes_the_lifecycle_cases() {
    let f = fixture!();
    let backend = f.backend();
    let h = &f.harness;
    lifecycle::starts_and_serves(&backend, h).await;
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
