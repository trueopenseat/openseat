//! What the tests of the host-pod kind share: a cluster of host processes,
//! rows in memory, an authority, and backends that each are a Hub process
//! of their own (a member and an epoch of their own).

#![allow(dead_code)]

use openseat_exec::conformance::Harness;
use openseat_exec::env::BuildSettings;
use openseat_exec::host_pod::{HostPodBackend, HostPodCluster};
use openseat_exec::remote::authority::{
    Authorities, AuthorityKey, AuthoritySet, DEFAULT_CERT_LIFE, HubCredentials,
};
use openseat_exec::remote::machine::RemoteConfig;
use openseat_exec::remote::records::{Holders, MemRecords, OnlyMember, RemoteRecords};
use openseat_types::paths::Layout;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

pub const PYTHON: &str = "/usr/local/bin/python3";
pub const INSTALLATION: &str = "inst-test";
pub const BACKEND: &str = "hostpod";
/// The lasting name of the node the backends' Hub processes run on.
pub const NODE: &str = "hub-0";

pub struct Fixture {
    pub _dir: tempfile::TempDir,
    pub layout: Layout,
    pub harness: Harness,
    pub cluster: Arc<HostPodCluster>,
    pub records: MemRecords,
    pub authorities: Authorities,
    pub members: AtomicU32,
    pub life: Duration,
}

impl Fixture {
    pub fn new() -> Option<Self> {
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
            life: DEFAULT_CERT_LIFE,
        })
    }

    pub fn config(&self) -> RemoteConfig {
        let member = format!("member-{}", self.members.fetch_add(1, Ordering::Relaxed));
        // Each backend is a Hub process of its own member on one node, a
        // successor of the ones before: their lasting name is the same.
        let mut cfg = RemoteConfig::new(BACKEND, INSTALLATION, &member, NODE);
        cfg.check_listeners = false;
        cfg.poll = Duration::from_millis(20);
        cfg
    }

    pub fn backend(&self) -> HostPodBackend {
        self.backend_with(|_| {})
    }

    pub fn backend_with(&self, tune: impl FnOnce(&mut RemoteConfig)) -> HostPodBackend {
        self.backend_over(Arc::new(self.records.clone()), Arc::new(OnlyMember), tune)
    }

    pub fn backend_over(
        &self,
        records: Arc<dyn RemoteRecords>,
        holders: Arc<dyn Holders>,
        tune: impl FnOnce(&mut RemoteConfig),
    ) -> HostPodBackend {
        let mut cfg = self.config();
        tune(&mut cfg);
        let creds = HubCredentials::new(
            self.authorities.clone(),
            &cfg.member_id,
            INSTALLATION,
            self.life,
        );
        HostPodBackend::new(
            self.layout.clone(),
            BuildSettings::default(),
            self.cluster.clone(),
            records,
            holders,
            creds,
            cfg,
        )
    }
}

impl Fixture {
    /// The `kubernetes` kind over this cluster of host processes: its
    /// answers and its sweep, with pods planned as the host-pod kind
    /// plans them.
    pub fn kind_with(
        &self,
        tune: impl FnOnce(&mut RemoteConfig),
    ) -> openseat_exec::kubernetes::KubernetesBackend {
        self.kind_built(BuildSettings::default(), tune)
    }

    /// [`Fixture::kind_with`], with these settings of builds.
    pub fn kind_built(
        &self,
        builds: BuildSettings,
        tune: impl FnOnce(&mut RemoteConfig),
    ) -> openseat_exec::kubernetes::KubernetesBackend {
        self.kind_built_held(builds, Arc::new(OnlyMember), tune)
    }

    /// [`Fixture::kind_built`] whose holders are `holders`: their word
    /// that this process's member still holds fences its claims.
    pub fn kind_built_held(
        &self,
        builds: BuildSettings,
        holders: Arc<dyn openseat_exec::remote::records::Holders>,
        tune: impl FnOnce(&mut RemoteConfig),
    ) -> openseat_exec::kubernetes::KubernetesBackend {
        let mut cfg = self.config();
        tune(&mut cfg);
        let creds = HubCredentials::new(
            self.authorities.clone(),
            &cfg.member_id,
            INSTALLATION,
            self.life,
        );
        openseat_exec::kubernetes::KubernetesBackend::over_host_pods(
            self.layout.clone(),
            builds,
            self.cluster.clone(),
            Arc::new(self.records.clone()),
            holders,
            creds,
            cfg,
        )
    }
}

impl Fixture {
    /// [`Fixture::kind_built`] whose builds take their user ids from
    /// `build_uids` by claims, as on a cluster. The processes of a host
    /// pod run as the Hub's user all the same: the id is claimed,
    /// recorded and shown in the pod, and nothing runs as it.
    pub fn kind_ranged(
        &self,
        builds: BuildSettings,
        build_uids: (u32, u32),
        tune: impl FnOnce(&mut RemoteConfig),
    ) -> openseat_exec::kubernetes::KubernetesBackend {
        self.kind_ranged_held(builds, build_uids, Arc::new(OnlyMember), tune)
    }

    /// [`Fixture::kind_ranged`] whose holders are `holders`.
    pub fn kind_ranged_held(
        &self,
        builds: BuildSettings,
        build_uids: (u32, u32),
        holders: Arc<dyn openseat_exec::remote::records::Holders>,
        tune: impl FnOnce(&mut RemoteConfig),
    ) -> openseat_exec::kubernetes::KubernetesBackend {
        let work = openseat_exec::kubernetes::tasks::Work::new(
            builds.clone(),
            openseat_exec::env::BuildSlots::new(builds.max_concurrent.max(1)),
            build_uids,
        )
        .with_host_agent(self.cluster.agent_program().to_path_buf());
        self.kind_built_held(builds, holders, tune)
            .with_builds(work)
    }
}

#[macro_export]
macro_rules! fixture {
    () => {
        match $crate::fixture::Fixture::new() {
            Some(f) => f,
            None => {
                eprintln!("skipped: build openseat-agent and openseat-shim first");
                return;
            }
        }
    };
}
