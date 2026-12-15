//! The Hub's rows under the remote kind's machine (stage 6, piece 6.1-B):
//! the neutral cases on the host-pod kind with the instances recorded in
//! the Hub's own store, on SQLite and, when `OPENSEAT_TEST_POSTGRES` names a
//! server, on PostgreSQL; adoption with a higher epoch; and an older
//! database restored over a newer one.

use openseat_exec::backend::{Backend, InstanceRef};
use openseat_exec::conformance::{Harness, lifecycle, ready_check, wait_ready};
use openseat_exec::env::BuildSettings;
use openseat_exec::host_pod::{HostPodBackend, HostPodCluster};
use openseat_exec::remote::authority::{
    Authorities, AuthorityKey, AuthoritySet, DEFAULT_CERT_LIFE, HubCredentials,
};
use openseat_exec::remote::machine::RemoteConfig;
use openseat_hub::remote_records::{StoreHolders, StoreRecords};
use openseat_store::HubStore;
use openseat_store::repo::RemoteRepo;
use openseat_types::id::SpaceId;
use openseat_types::paths::Layout;
use openseat_types::remote::RemoteState;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

const PYTHON: &str = "/usr/local/bin/python3";
const INSTALLATION: &str = "inst-hub-test";

struct Fixture {
    _dir: tempfile::TempDir,
    layout: Layout,
    harness: Harness,
    cluster: Arc<HostPodCluster>,
    authorities: Authorities,
    members: AtomicU32,
}

impl Fixture {
    fn new() -> Option<Self> {
        let cluster = Arc::new(HostPodCluster::from_env()?);
        let dir = tempfile::Builder::new()
            .prefix("osk")
            .tempdir_in("/tmp")
            .unwrap();
        let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
        let harness = Harness::new(&layout, PYTHON).unwrap();
        Some(Self {
            _dir: dir,
            layout,
            harness,
            cluster,
            authorities: Authorities::new(AuthoritySet::single(
                AuthorityKey::generate("test authority").unwrap(),
            )),
            members: AtomicU32::new(0),
        })
    }

    fn backend(&self, store: &HubStore) -> HostPodBackend {
        let member = format!("member-{}", self.members.fetch_add(1, Ordering::Relaxed));
        let mut cfg = RemoteConfig::new("hostpod", INSTALLATION, &member, &member);
        cfg.check_listeners = false;
        cfg.poll = Duration::from_millis(20);
        HostPodBackend::new(
            self.layout.clone(),
            BuildSettings::default(),
            self.cluster.clone(),
            Arc::new(StoreRecords(store.clone())),
            Arc::new(StoreHolders(store.clone())),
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

async fn sqlite_store(dir: &std::path::Path) -> HubStore {
    openseat_store::sqlite::SqliteStore::open(&dir.join("hub.db"), 0)
        .await
        .expect("a SQLite store")
        .into()
}

/// A store on a schema of its own, with the guard of its role.
async fn pg_store(
    test: &str,
) -> Option<(HubStore, openseat_store::testing_postgres::TestDatabase)> {
    let server = openseat_store::testing_postgres::server_or_skip(test)?;
    let db = server.fresh().await;
    let store = openseat_store::postgres::PgStore::open(&db.settings(), 0)
        .await
        .expect("a PostgreSQL store");
    Some((store.into(), db))
}

async fn lifecycle_cases(f: &Fixture, store: &HubStore) {
    let backend = f.backend(store);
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
    assert!(backend.list().await.unwrap().is_empty());
    assert!(f.cluster.pods().is_empty(), "no pod is left behind");
    // Every instance of the run is a row, and every row is closed.
    let rows = store.remote_instances(None, false).await.unwrap();
    assert!(rows.len() >= 10, "{} rows", rows.len());
    assert!(rows.iter().all(|r| r.state == RemoteState::Closed));
    assert!(
        rows.iter()
            .all(|r| r.ended_at.is_some() && r.reason.is_some())
    );
}

async fn adoption(f: &Fixture, store: &HubStore) {
    // The neutral case, with a second backend object made the same way.
    lifecycle::adopts_after_restart(|| f.backend(store), &f.harness).await;

    // And with the epochs seen: the second object's is higher, and the
    // first's client is refused afterwards.
    let a = f.backend(store);
    let i: InstanceRef = a.start(f.harness.spec(&[])).await.unwrap();
    wait_ready(&a, &i, Duration::from_secs(20)).await;
    let a_epoch = store
        .remote_instance(&i.instance_id)
        .await
        .unwrap()
        .unwrap()
        .owner_epoch;
    let b = f.backend(store);
    assert!(b.list().await.unwrap().iter().any(|l| l.instance == i));
    wait_ready(&b, &i, Duration::from_secs(20)).await;
    let taken = store
        .remote_instance(&i.instance_id)
        .await
        .unwrap()
        .unwrap();
    assert!(taken.owner_epoch > a_epoch);
    assert_eq!(taken.member_id, b.remote().config().member_id);
    assert!(!a.probe(&i, &ready_check()).await.passed());
    b.stop(&i, Duration::from_secs(5)).await.unwrap();
}

/// A database taken back to an older copy: the row of an instance whose
/// agent is still running is there with a low epoch and another holder.
/// The Hub's epoch is above the agent's, so the agent accepts it.
async fn restored(f: &Fixture, live: &HubStore, older: &HubStore) {
    let a = f.backend(live);
    let i = a.start(f.harness.spec(&[])).await.unwrap();
    wait_ready(&a, &i, Duration::from_secs(20)).await;
    let mut row = live.remote_instance(&i.instance_id).await.unwrap().unwrap();
    drop(a);
    // The epoch the agent has seen.
    let live_epoch = row.owner_epoch;
    assert!(live_epoch > 1, "the live epoch is {live_epoch}");
    row.owner_epoch = 1;
    row.member_id = "a-member-that-is-gone".to_owned();
    assert!(older.insert_remote_instance(&row).await.unwrap());
    let b = f.backend(older);
    assert!(b.list().await.unwrap().iter().any(|l| l.instance == i));
    wait_ready(&b, &i, Duration::from_secs(20)).await;
    let now = older
        .remote_instance(&i.instance_id)
        .await
        .unwrap()
        .unwrap();
    // Above what the agent has seen, not only above the restored row's:
    // an agent refuses an epoch that is not higher than its highest.
    assert!(
        now.owner_epoch > live_epoch,
        "the epoch {} is not above the agent's {live_epoch}",
        now.owner_epoch
    );
    assert_eq!(now.member_id, b.remote().config().member_id);
    assert!(b.probe(&i, &ready_check()).await.passed());
    b.stop(&i, Duration::from_secs(5)).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_lifecycle_cases_pass_on_host_pods_recorded_in_sqlite() {
    let f = fixture!();
    let dir = tempfile::tempdir().unwrap();
    let store = sqlite_store(dir.path()).await;
    lifecycle_cases(&f, &store).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_lifecycle_cases_pass_on_host_pods_recorded_in_postgres() {
    let f = fixture!();
    let Some((store, _db)) =
        pg_store("the_lifecycle_cases_pass_on_host_pods_recorded_in_postgres").await
    else {
        return;
    };
    lifecycle_cases(&f, &store).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_object_adopts_with_a_higher_epoch_and_the_earlier_client_is_refused_on_sqlite() {
    let f = fixture!();
    let dir = tempfile::tempdir().unwrap();
    adoption(&f, &sqlite_store(dir.path()).await).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_object_adopts_with_a_higher_epoch_and_the_earlier_client_is_refused_on_postgres() {
    let f = fixture!();
    let Some((store, _db)) = pg_store("adoption on postgres").await else {
        return;
    };
    adoption(&f, &store).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_older_database_restored_over_a_newer_one_is_accepted_by_surviving_agents_on_sqlite() {
    let f = fixture!();
    let (d1, d2) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    restored(
        &f,
        &sqlite_store(d1.path()).await,
        &sqlite_store(d2.path()).await,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_older_database_restored_over_a_newer_one_is_accepted_by_surviving_agents_on_postgres() {
    let f = fixture!();
    let Some((live, _a)) = pg_store("restored on postgres").await else {
        return;
    };
    let Some((older, _b)) = pg_store("restored on postgres").await else {
        return;
    };
    restored(&f, &live, &older).await;
}
