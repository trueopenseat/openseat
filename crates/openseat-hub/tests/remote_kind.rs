//! The Hub's rows under the remote kind's machine (stage 6, piece 6.1-B):
//! the neutral cases on the host-pod kind with the instances recorded in
//! the Hub's own store, on SQLite and, when `OPENSEAT_TEST_POSTGRES` names a
//! server, on PostgreSQL; adoption with a higher epoch; and an older
//! database restored over a newer one.
//!
//! And the succession of a Hub pod (stage 6, piece 6.1-G; C33): members
//! of the Hub's own membership, each with the pod it runs in and a
//! stand-in for the cluster's answer about the Hub's pods. A replaced Hub
//! (a new member, a new pod UID) adopts at once when the cluster shows the
//! former pod gone, and not without that answer; the former Hub is then
//! refused by every agent, its open relays are cut, and its database
//! writes are refused; a container restarted in the same pod is still
//! proven by the lock of S5 C93.

use openseat_exec::backend::BoxFuture;
use openseat_exec::backend::{Backend, InstanceRef};
use openseat_exec::conformance::{Harness, lifecycle, ready_check, wait_ready};
use openseat_exec::env::BuildSettings;
use openseat_exec::host_pod::{HostPodBackend, HostPodCluster};
use openseat_exec::remote::authority::HubCertSpec;
use openseat_exec::remote::authority::{
    Authorities, AuthorityKey, AuthoritySet, DEFAULT_CERT_LIFE, HubCredentials,
};
use openseat_exec::remote::link::{AgentLink, LinkError, LinkParams};
use openseat_exec::remote::machine::RemoteConfig;
use openseat_exec::remote::succession::{HubPods, PodPlace};
use openseat_hub::membership::{Facts, LOCK_FILE, Membership, PodFacts, RuntimeLock};
use openseat_hub::remote_records::{StoreHolders, StoreRecords};
use openseat_store::HubStore;
use openseat_store::model::{EndedWhy, NodeId};
use openseat_store::repo::{MemberRepo, RemoteRepo};
use openseat_types::config::HubConfig;
use openseat_types::id::{InstanceId, SpaceId};
use openseat_types::paths::Layout;
use openseat_types::remote::{RemoteChange, RemoteState};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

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
        self.backend_as(store, store, &member)
    }

    /// A backend of the member `member`: its rows written through
    /// `records` (a member's own handle), the holders judged from `store`.
    fn backend_as(&self, records: &HubStore, store: &HubStore, member: &str) -> HostPodBackend {
        let member = member.to_owned();
        let mut cfg = RemoteConfig::new("hostpod", INSTALLATION, &member, &member);
        cfg.check_listeners = false;
        cfg.poll = Duration::from_millis(20);
        HostPodBackend::new(
            self.layout.clone(),
            BuildSettings::default(),
            self.cluster.clone(),
            Arc::new(StoreRecords(records.clone())),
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

// ----- the succession of a Hub pod (piece 6.1-G) ------------------------------

const HUB_NAMESPACE: &str = "openseat-hub";
const HUB_POD: &str = "openseat-0";

/// The cluster's answers about the Hub's pods: which UID the pod of each
/// name has now, or no answer at all. It counts the questions.
#[derive(Default)]
struct ClusterPods {
    uids: Mutex<BTreeMap<String, String>>,
    unreachable: AtomicBool,
    asked: AtomicU32,
}

impl ClusterPods {
    /// The StatefulSet's pod is now the one of `uid`.
    fn runs(&self, uid: &str) {
        self.uids
            .lock()
            .unwrap()
            .insert(format!("{HUB_NAMESPACE}/{HUB_POD}"), uid.to_owned());
    }

    fn asked(&self) -> u32 {
        self.asked.load(Ordering::SeqCst)
    }
}

impl HubPods for ClusterPods {
    fn uid_of<'a>(
        &'a self,
        namespace: &'a str,
        name: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, String>> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        let answer = if self.unreachable.load(Ordering::SeqCst) {
            Err("the API does not answer".to_owned())
        } else {
            Ok(self
                .uids
                .lock()
                .unwrap()
                .get(&format!("{namespace}/{name}"))
                .cloned())
        };
        Box::pin(async move { answer })
    }
}

fn hub_config(dir: &std::path::Path) -> HubConfig {
    HubConfig::parse(&format!(
        "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8080\"\n\
         data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
         [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
         [[interpreters.python]]\nversion = \"3.1\"\npath = \"/nonexistent/python3\"\n\
         [[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n",
        dir.display()
    ))
    .unwrap()
}

/// A Hub of the lasting name `hub` joins, as the process of the pod of
/// `uid`, with the runtime directory `run` (an emptyDir of that pod).
async fn hub_member(
    store: &HubStore,
    dir: &std::path::Path,
    run: &str,
    uid: &str,
    cluster: &Arc<ClusterPods>,
    wait: Duration,
) -> Result<Arc<Membership>, String> {
    let lock = RuntimeLock::take_at(&dir.join(run).join(LOCK_FILE)).map_err(|r| r.message())?;
    Membership::join(
        store,
        &hub_config(dir),
        Facts {
            name: "hub".to_owned(),
            platform: "test".to_owned(),
            lock,
            wait,
            layout: Layout::new(dir.join("data"), dir.join(run)),
            pods: PodFacts {
                own: Some(PodPlace {
                    namespace: HUB_NAMESPACE.to_owned(),
                    name: HUB_POD.to_owned(),
                    uid: uid.to_owned(),
                }),
                pods: Some(cluster.clone() as Arc<dyn HubPods>),
            },
        },
    )
    .await
}

/// How the member `id` ended.
async fn ended_why(store: &HubStore, id: &NodeId) -> Option<EndedWhy> {
    store.member(id).await.unwrap().and_then(|m| m.ended_why)
}

/// Opens the store again, as the next Hub process does.
type Reopen = Box<dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = HubStore>>>>;

fn sqlite_reopen(dir: &std::path::Path) -> Reopen {
    let dir = dir.to_path_buf();
    Box::new(move || {
        let dir = dir.clone();
        Box::pin(async move { sqlite_store(&dir).await })
    })
}

fn pg_reopen(db: &Arc<openseat_store::testing_postgres::TestDatabase>) -> Reopen {
    let db = Arc::clone(db);
    Box::new(move || {
        let settings = db.settings();
        Box::pin(async move {
            openseat_store::postgres::PgStore::open(&settings, 0)
                .await
                .expect("a PostgreSQL store")
                .into()
        })
    })
}

/// [6.1-G] `adopts_after_restart` with a replaced Hub: the second backend
/// is a new member, joined as the process of a new pod (a new UID, a new
/// runtime directory). The cluster shows the former pod gone, so the new
/// member succeeds the former one at once (not after its heartbeat goes
/// stale) and adopts its instances.
async fn replaced_with_the_proof(f: &Fixture, reopen: Reopen, on_postgres: bool) {
    let dir = tempfile::tempdir().unwrap();
    let cluster = Arc::new(ClusterPods::default());
    cluster.runs("uid-a");
    let store_a = reopen().await;
    let a = hub_member(
        &store_a,
        dir.path(),
        "run-a",
        "uid-a",
        &cluster,
        Duration::ZERO,
    )
    .await
    .expect("the first Hub joins");
    let a_id = a.id();
    // The member's pod is recorded for its successor.
    let recorded = store_a.member_pod(a_id.as_str()).await.unwrap();
    assert_eq!(
        recorded.map(|p| (p.namespace, p.pod_name, p.pod_uid)),
        Some((HUB_NAMESPACE.into(), HUB_POD.into(), "uid-a".into()))
    );
    let made = AtomicU32::new(0);
    let b_slot: Mutex<Option<(Arc<Membership>, HubStore, Duration)>> = Mutex::new(None);
    let make = || {
        if made.fetch_add(1, Ordering::SeqCst) == 0 {
            return f.backend_as(&a.following(), &store_a, a_id.as_str());
        }
        // The StatefulSet's pod was replaced: a new pod of the same name.
        let runtime = tokio::runtime::Handle::current();
        let (b, store_b, took) = tokio::task::block_in_place(|| {
            runtime.block_on(async {
                if !on_postgres {
                    // SQLite: the former process ended with its pod.
                    store_a.close().await;
                }
                cluster.runs("uid-b");
                let store_b = reopen().await;
                let started = Instant::now();
                let b = hub_member(
                    &store_b,
                    dir.path(),
                    "run-b",
                    "uid-b",
                    &cluster,
                    Duration::from_secs(60),
                )
                .await
                .expect("the replaced Hub joins");
                (b, store_b, started.elapsed())
            })
        });
        let backend = f.backend_as(&b.following(), &store_b, b.id().as_str());
        *b_slot.lock().unwrap() = Some((b, store_b, took));
        backend
    };
    lifecycle::adopts_after_restart(make, &f.harness).await;
    let (b, store_b, took) = b_slot.lock().unwrap().take().expect("a second backend");
    assert_eq!(
        b.succeeded(),
        Some(a_id.clone()),
        "the new member succeeded the former"
    );
    assert_eq!(ended_why(&store_b, &a_id).await, Some(EndedWhy::Succeeded));
    // At once: the former member's heartbeat was fresh on PostgreSQL.
    assert!(took < Duration::from_secs(10), "the join took {took:?}");
    assert!(
        cluster.asked() >= 1,
        "the cluster was asked for the former pod"
    );
    let recorded = store_b.member_pod(b.id().as_str()).await.unwrap().unwrap();
    assert_eq!(recorded.pod_uid, "uid-b");
    // Every row the second member holds names it.
    let rows = store_b.remote_instances(None, false).await.unwrap();
    assert!(rows.iter().all(|r| r.state == RemoteState::Closed));
}

/// [6.1-G, C33 (c)] Without the cluster's answer the ownership is unknown:
/// a replaced Hub whose former pod is not shown gone does not take over
/// while the former member's heartbeat is fresh, and its instance stays
/// the former's. Only once the heartbeat is older than `node_timeout` (the
/// slow path of S5 C106) does the new member declare the former one gone,
/// and only then does it adopt.
async fn replaced_without_the_proof(f: &Fixture, reopen: Reopen) {
    let dir = tempfile::tempdir().unwrap();
    let cluster = Arc::new(ClusterPods::default());
    cluster.runs("uid-a");
    let store_a = reopen().await;
    let a = hub_member(
        &store_a,
        dir.path(),
        "run-a",
        "uid-a",
        &cluster,
        Duration::ZERO,
    )
    .await
    .unwrap();
    let a_id = a.id();
    let backend_a = f.backend_as(&a.following(), &store_a, a_id.as_str());
    let i = backend_a.start(f.harness.spec(&[])).await.unwrap();
    wait_ready(&backend_a, &i, Duration::from_secs(20)).await;
    let a_epoch = store_a
        .remote_instance(&i.instance_id)
        .await
        .unwrap()
        .unwrap()
        .owner_epoch;
    let store_b = reopen().await;
    // The API does not answer; then it answers that the former pod is
    // still there (a pod of the former UID). Neither is a proof.
    for unreachable in [true, false] {
        cluster.unreachable.store(unreachable, Ordering::SeqCst);
        let asked = cluster.asked();
        let refused = hub_member(
            &store_b,
            dir.path(),
            if unreachable { "run-b" } else { "run-c" },
            "uid-b",
            &cluster,
            Duration::from_secs(1),
        )
        .await
        .err()
        .expect("a Hub without the proof does not take over from a fresh member");
        assert!(refused.contains("node.name_taken"), "{refused}");
        assert!(cluster.asked() > asked, "the cluster was asked");
        let row = store_b
            .remote_instance(&i.instance_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (row.member_id.as_str(), row.owner_epoch),
            (a_id.as_str(), a_epoch)
        );
        assert!(ended_why(&store_b, &a_id).await.is_none());
        assert!(backend_a.probe(&i, &ready_check()).await.passed());
    }
    // The former Hub freezes: no heartbeat (the membership's tasks end
    // with it), no write from here on.
    drop(backend_a);
    drop(a);
    store_a.close().await;
    let frozen_at = Instant::now();
    cluster.unreachable.store(true, Ordering::SeqCst);
    let b = hub_member(
        &store_b,
        dir.path(),
        "run-d",
        "uid-b",
        &cluster,
        Duration::from_secs(40),
    )
    .await
    .expect("the slow path ends in a join");
    let waited = frozen_at.elapsed();
    // `node_timeout` is 30 s; the last heartbeat was at most 5 s before
    // the freeze.
    assert!(waited >= Duration::from_secs(20), "joined after {waited:?}");
    assert_eq!(b.succeeded(), None);
    assert_eq!(ended_why(&store_b, &a_id).await, Some(EndedWhy::Silent));
    let backend_b = f.backend_as(&b.following(), &store_b, b.id().as_str());
    assert!(
        backend_b
            .list()
            .await
            .unwrap()
            .iter()
            .any(|l| l.instance == i)
    );
    wait_ready(&backend_b, &i, Duration::from_secs(20)).await;
    let row = store_b
        .remote_instance(&i.instance_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.member_id, b.id().as_str());
    assert!(row.owner_epoch > a_epoch);
    backend_b.stop(&i, Duration::from_secs(5)).await.unwrap();
}

/// A connection to an agent as `member` with `epoch`: what the former Hub
/// would send.
async fn connect_as(
    f: &Fixture,
    row: &openseat_types::remote::RemoteInstance,
    member: &str,
    epoch: i64,
) -> Result<AgentLink, LinkError> {
    let identity = Arc::new(
        f.authorities
            .get()
            .signing()
            .issue(&HubCertSpec {
                member: member.to_owned(),
                installation: INSTALLATION.to_owned(),
                life: Duration::from_secs(3600),
            })
            .unwrap(),
    );
    let mut p = LinkParams::new(
        row.address.as_deref().unwrap().parse().unwrap(),
        identity,
        row.id.as_str(),
        epoch as u64,
    );
    p.pin = row.cert_fingerprint.clone();
    AgentLink::connect(p).await
}

/// [6.1-G, C32] A former Hub that still runs (a pod deleted by force, or
/// one the cluster cannot reach) once its successor has the proof: every
/// agent refuses it after the successor's first contact, its relay open
/// at the moment is cut, and its database writes are refused. Its own
/// attempt to rejoin is refused too: the successor's pod is there.
async fn a_former_hub_is_fenced(f: &Fixture, reopen: Reopen) {
    let dir = tempfile::tempdir().unwrap();
    let cluster = Arc::new(ClusterPods::default());
    cluster.runs("uid-a");
    let store_a = reopen().await;
    let a = hub_member(
        &store_a,
        dir.path(),
        "run-a",
        "uid-a",
        &cluster,
        Duration::ZERO,
    )
    .await
    .unwrap();
    let a_id = a.id();
    let a_handle = a.following();
    let backend_a = f.backend_as(&a_handle, &store_a, a_id.as_str());
    let mut ids: Vec<InstanceId> = Vec::new();
    let mut refs = Vec::new();
    for _ in 0..2 {
        let i = backend_a.start(f.harness.spec(&[])).await.unwrap();
        wait_ready(&backend_a, &i, Duration::from_secs(20)).await;
        ids.push(i.instance_id.clone());
        refs.push(i);
    }
    let a_epoch = store_a
        .remote_instance(&ids[0])
        .await
        .unwrap()
        .unwrap()
        .owner_epoch;
    // A relay of the former Hub, open and idle.
    let mut relay = backend_a.connect(&refs[0]).await.expect("a relay");
    let mut byte = [0u8; 1];
    assert!(
        tokio::time::timeout(Duration::from_millis(500), relay.read(&mut byte))
            .await
            .is_err(),
        "the relay is open before the successor comes"
    );

    // The pod is replaced; the former process goes on.
    cluster.runs("uid-b");
    let store_b = reopen().await;
    let b = hub_member(
        &store_b,
        dir.path(),
        "run-b",
        "uid-b",
        &cluster,
        Duration::ZERO,
    )
    .await
    .expect("the successor joins at once with the proof");
    assert_eq!(b.succeeded(), Some(a_id.clone()));
    let backend_b = f.backend_as(&b.following(), &store_b, b.id().as_str());
    let listed = backend_b.list().await.unwrap();
    for i in &refs {
        assert!(listed.iter().any(|l| &l.instance == i));
        // The successor's first contact.
        wait_ready(&backend_b, i, Duration::from_secs(20)).await;
    }

    // The relay that was open is cut.
    let cut = tokio::time::timeout(Duration::from_secs(10), async {
        let _ = relay
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await;
        let mut seen = Vec::new();
        relay.read_to_end(&mut seen).await.map(|_| seen)
    })
    .await
    .expect("the former Hub's relay is not cut");
    assert!(
        cut.as_ref().map(|seen| seen.is_empty()).unwrap_or(true),
        "the relay still carried an answer: {:?}",
        cut.map(|s| String::from_utf8_lossy(&s).into_owned())
    );
    // Every agent refuses the former Hub's epoch.
    for id in &ids {
        let row = store_b.remote_instance(id).await.unwrap().unwrap();
        assert_eq!(row.member_id, b.id().as_str());
        assert!(row.owner_epoch > a_epoch);
        match connect_as(f, &row, a_id.as_str(), a_epoch).await {
            Err(LinkError::Agent { code, .. }) => assert_eq!(code, "agent.epoch_lower"),
            other => panic!("the former epoch must be refused: {:?}", other.map(|_| ())),
        }
    }
    for i in &refs {
        assert!(!backend_a.probe(i, &ready_check()).await.passed());
        assert!(backend_a.connect(i).await.is_err());
    }
    // Its database writes are refused: through its member's handle (the
    // fence of S5 C96), and the rows' own condition on holder and epoch.
    let fenced = a_handle
        .set_member_pod(
            &PodPlace {
                namespace: HUB_NAMESPACE.to_owned(),
                name: HUB_POD.to_owned(),
                uid: "uid-a".to_owned(),
            }
            .row(a_id.as_str()),
        )
        .await;
    assert!(fenced.is_err(), "a write of the former member was taken");
    let change = a_handle
        .change_remote_instance(&ids[0], a_id.as_str(), a_epoch, &RemoteChange::Ready)
        .await;
    assert!(
        !matches!(change, Ok(true)),
        "a change of the former holder was taken: {change:?}"
    );
    // And a stop by the former Hub stops nothing of the successor's.
    let _ = backend_a.stop(&refs[1], Duration::from_secs(1)).await;
    assert!(backend_b.probe(&refs[1], &ready_check()).await.passed());
    // The former Hub's heartbeat finds its member gone; its rejoin finds
    // the successor's pod there and a fresh row, and it leaves.
    let until = Instant::now() + Duration::from_secs(30);
    while !a.is_lost() && Instant::now() < until {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(a.is_lost(), "the former Hub rejoined beside its successor");
    for i in &refs {
        backend_b.stop(i, Duration::from_secs(5)).await.unwrap();
    }
}

/// [6.1-G, C33 (a)] A Hub container restarted in the same pod: the same
/// runtime directory and the same pod UID. The lock of S5 C93 proves the
/// earlier process ended, as before; the cluster is not asked.
async fn restarted_in_the_same_pod(f: &Fixture, reopen: Reopen) {
    let dir = tempfile::tempdir().unwrap();
    let cluster = Arc::new(ClusterPods::default());
    cluster.runs("uid-a");
    // The API would not answer: the lock alone must prove.
    cluster.unreachable.store(true, Ordering::SeqCst);
    let store_a = reopen().await;
    let a = hub_member(
        &store_a,
        dir.path(),
        "run",
        "uid-a",
        &cluster,
        Duration::ZERO,
    )
    .await
    .unwrap();
    let a_id = a.id();
    let backend_a = f.backend_as(&a.following(), &store_a, a_id.as_str());
    let i = backend_a.start(f.harness.spec(&[])).await.unwrap();
    wait_ready(&backend_a, &i, Duration::from_secs(20)).await;
    // The container ends: its process and its connections with it.
    drop(backend_a);
    store_a.close().await;
    let asked = cluster.asked();
    let store_b = reopen().await;
    let started = Instant::now();
    let b = hub_member(
        &store_b,
        dir.path(),
        "run",
        "uid-a",
        &cluster,
        Duration::from_secs(60),
    )
    .await
    .expect("the restarted container joins");
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(b.succeeded(), Some(a_id.clone()));
    assert_eq!(ended_why(&store_b, &a_id).await, Some(EndedWhy::Succeeded));
    assert_eq!(
        cluster.asked(),
        asked,
        "the cluster was asked for the pod of a restart"
    );
    let backend_b = f.backend_as(&b.following(), &store_b, b.id().as_str());
    assert!(
        backend_b
            .list()
            .await
            .unwrap()
            .iter()
            .any(|l| l.instance == i)
    );
    wait_ready(&backend_b, &i, Duration::from_secs(20)).await;
    backend_b.stop(&i, Duration::from_secs(5)).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replaced_hub_pod_adopts_at_once_with_the_proof_on_sqlite() {
    let f = fixture!();
    let dir = tempfile::tempdir().unwrap();
    replaced_with_the_proof(&f, sqlite_reopen(dir.path()), false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replaced_hub_pod_adopts_at_once_with_the_proof_on_postgres() {
    let f = fixture!();
    let Some(server) = openseat_store::testing_postgres::server_or_skip("succession") else {
        return;
    };
    let db = Arc::new(server.fresh().await);
    replaced_with_the_proof(&f, pg_reopen(&db), true).await;
}

/// On SQLite the lock on the database file is the proof (C33 (a), S5
/// C76): a replaced Hub that opens the file is the only process on it, so
/// it ends the former member at once without the cluster's answer. It is
/// then ended as `silent`, not succeeded, and its instances are adopted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_the_proof_a_replaced_hub_on_sqlite_is_proven_by_the_file() {
    let f = fixture!();
    let dir = tempfile::tempdir().unwrap();
    let reopen = sqlite_reopen(dir.path());
    let cluster = Arc::new(ClusterPods::default());
    cluster.runs("uid-a");
    let store_a = reopen().await;
    let a = hub_member(
        &store_a,
        dir.path(),
        "run-a",
        "uid-a",
        &cluster,
        Duration::ZERO,
    )
    .await
    .unwrap();
    let a_id = a.id();
    let backend_a = f.backend_as(&a.following(), &store_a, a_id.as_str());
    let i = backend_a.start(f.harness.spec(&[])).await.unwrap();
    wait_ready(&backend_a, &i, Duration::from_secs(20)).await;
    drop(backend_a);
    store_a.close().await;
    cluster.unreachable.store(true, Ordering::SeqCst);
    let store_b = reopen().await;
    let b = hub_member(
        &store_b,
        dir.path(),
        "run-b",
        "uid-b",
        &cluster,
        Duration::ZERO,
    )
    .await
    .unwrap();
    assert_eq!(b.succeeded(), None);
    assert_eq!(ended_why(&store_b, &a_id).await, Some(EndedWhy::Silent));
    let backend_b = f.backend_as(&b.following(), &store_b, b.id().as_str());
    assert!(
        backend_b
            .list()
            .await
            .unwrap()
            .iter()
            .any(|l| l.instance == i)
    );
    wait_ready(&backend_b, &i, Duration::from_secs(20)).await;
    backend_b.stop(&i, Duration::from_secs(5)).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_the_proof_a_replaced_hub_on_postgres_waits_for_a_stale_heartbeat() {
    let f = fixture!();
    let Some(server) = openseat_store::testing_postgres::server_or_skip("succession") else {
        return;
    };
    let db = Arc::new(server.fresh().await);
    replaced_without_the_proof(&f, pg_reopen(&db)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_former_hub_is_refused_by_every_agent_cut_and_fenced_on_postgres() {
    let f = fixture!();
    let Some(server) = openseat_store::testing_postgres::server_or_skip("succession") else {
        return;
    };
    let db = Arc::new(server.fresh().await);
    a_former_hub_is_fenced(&f, pg_reopen(&db)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_container_restarted_in_the_same_pod_is_proven_by_the_lock_on_sqlite() {
    let f = fixture!();
    let dir = tempfile::tempdir().unwrap();
    restarted_in_the_same_pod(&f, sqlite_reopen(dir.path())).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_container_restarted_in_the_same_pod_is_proven_by_the_lock_on_postgres() {
    let f = fixture!();
    let Some(server) = openseat_store::testing_postgres::server_or_skip("succession") else {
        return;
    };
    let db = Arc::new(server.fresh().await);
    restarted_in_the_same_pod(&f, pg_reopen(&db)).await;
}
