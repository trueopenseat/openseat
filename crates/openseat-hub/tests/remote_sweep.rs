//! The gate of the sweep of pods without a row, on the Hub's side (stage
//! 6, piece 6.1-D1; C35): the mark of an orderly stop in the database and
//! in the data directory, and the operator's command, on SQLite and, when
//! `OPENSEAT_TEST_POSTGRES` names a server, on PostgreSQL.

use openseat_exec::backend::BoxFuture;
use openseat_exec::remote::cluster::{
    Cluster, ClusterError, Pod, PodList, PodPlan, PodShape, pod_name,
};
use openseat_exec::remote::machine::SweepStart;
use openseat_hub::remote_sweep::{Unknown, at_start, at_stop, mark_file, sweep_in};
use openseat_store::HubStore;
use openseat_store::repo::RemoteRepo;
use openseat_types::config::HubConfig;
use openseat_types::id::{InstanceId, SpaceId, VersionId};
use openseat_types::paths::Layout;
use openseat_types::remote::{RemoteInstance, RemoteKind, RemoteState, RemoteSweep};
use std::collections::BTreeMap;
use std::sync::Mutex;

const BACKEND: &str = "k8s";

fn config() -> HubConfig {
    let text = format!(
        "[[backends]]\nname = \"{BACKEND}\"\nkind = \"kubernetes\"\ndefault = true\n\
         namespace = \"content\"\nvolume_claim = \"data\"\n\
         agent_image = \"registry.example.com/openseat/agent@sha256:{}\"\n\
         architecture = \"amd64\"\nmax_instances = 5\nmax_memory = \"4GiB\"\n\
         [[backends]]\nname = \"here\"\nkind = \"process\"\n",
        "0".repeat(64)
    );
    toml::from_str(&text).expect("a configuration")
}

async fn sqlite_store(dir: &std::path::Path) -> HubStore {
    openseat_store::sqlite::SqliteStore::open(&dir.join("hub.db"), 0)
        .await
        .expect("a SQLite store")
        .into()
}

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

fn pod(name: &str, uid: &str) -> Pod {
    Pod {
        name: name.to_owned(),
        uid: uid.to_owned(),
        labels: BTreeMap::new(),
        created_ms: 0,
        address: None,
        agent_running: true,
        terminated: None,
        shape: PodShape {
            containers: Vec::new(),
            volumes: Vec::new(),
            uid: 100_000,
            fixed: BTreeMap::new(),
        },
        waiting: None,
        node: None,
        image_id: None,
        failure: None,
        deleting: false,
        object: None,
    }
}

/// A cluster that holds the pods it is given and notes what is deleted.
#[derive(Default)]
struct Pods {
    pods: Mutex<Vec<Pod>>,
    incomplete: bool,
    /// A pod that cannot be deleted, by name.
    stuck: Option<String>,
    deleted: Mutex<Vec<(String, Option<String>)>>,
}

impl Cluster for Pods {
    fn create<'a>(
        &'a self,
        _plan: &'a PodPlan,
        _sent: &'a serde_json::Value,
    ) -> BoxFuture<'a, Result<Pod, ClusterError>> {
        Box::pin(async { Err(ClusterError::Refused("no pod is made here".into())) })
    }
    fn get<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<Option<Pod>, ClusterError>> {
        Box::pin(async move {
            Ok(self
                .pods
                .lock()
                .unwrap()
                .iter()
                .find(|p| p.name == name)
                .cloned())
        })
    }
    fn list<'a>(
        &'a self,
        _installation: &'a str,
        _backend: &'a str,
    ) -> BoxFuture<'a, Result<PodList, ClusterError>> {
        Box::pin(async move {
            Ok(PodList {
                pods: self.pods.lock().unwrap().clone(),
                complete: !self.incomplete,
            })
        })
    }
    fn delete<'a>(
        &'a self,
        name: &'a str,
        uid: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), ClusterError>> {
        Box::pin(async move {
            if self.stuck.as_deref() == Some(name) {
                return Err(ClusterError::Unavailable("the API does not answer".into()));
            }
            self.pods.lock().unwrap().retain(|p| p.name != name);
            self.deleted
                .lock()
                .unwrap()
                .push((name.to_owned(), uid.map(str::to_owned)));
            Ok(())
        })
    }
}

fn row(id: &InstanceId) -> RemoteInstance {
    RemoteInstance {
        id: id.clone(),
        backend: BACKEND.to_owned(),
        member_id: "member-1".to_owned(),
        owner_name: "hub-0".to_owned(),
        owner_epoch: 1,
        kind: RemoteKind::Instance,
        space_id: SpaceId::new(),
        version_id: VersionId::new(),
        spec_hash: "h".to_owned(),
        run_id: None,
        bound_user_id: None,
        uid: 100_000,
        nonce: "n".to_owned(),
        state: RemoteState::Ready,
        started_at: 1,
        asked_at: Some(1),
        pod_uid: Some("uid-known".to_owned()),
        address: None,
        cert_fingerprint: None,
        image_id: None,
        trusted: Vec::new(),
        authority: None,
        exit_code: None,
        exit_reason: None,
        ended_at: None,
        finish: None,
        reason: None,
        reason_detail: None,
        sent_pod: None,
    }
}

/// The mark of a stop opens the next start's gate once, and only when the
/// database and the data directory hold the same one.
async fn the_mark(store: &HubStore, dir: &std::path::Path) {
    let config = config();
    let layout = Layout::new(dir.join("data"), dir.join("run"));
    std::fs::create_dir_all(layout.data_dir()).unwrap();
    let start = |clean_stop: bool| {
        BTreeMap::from([(
            BACKEND.to_owned(),
            SweepStart {
                clean_stop,
                ..SweepStart::default()
            },
        )])
    };
    // A first start, and a start after a crash: no mark, the gate is
    // shut. Only the backend whose instances are pods has one.
    assert_eq!(
        at_start(store, &layout, &config).await.unwrap(),
        start(false)
    );
    assert_eq!(store.remote_sweep("here").await.unwrap(), None);

    // An orderly stop leaves the same mark in both places, and the start
    // after it finds them equal, and uses them up.
    at_stop(store, &layout, &config).await;
    let file = mark_file(&layout, BACKEND);
    let outside = std::fs::read_to_string(&file).unwrap();
    assert_eq!(outside.len(), 32, "{outside}");
    let inside = store.remote_sweep(BACKEND).await.unwrap().unwrap();
    assert_eq!(inside.clean_stop.as_deref(), Some(outside.as_str()));
    assert!(!mark_file(&layout, "here").exists());
    assert_eq!(
        at_start(store, &layout, &config).await.unwrap(),
        start(true)
    );
    assert!(!file.exists(), "the mark is used up");
    assert_eq!(
        store
            .remote_sweep(BACKEND)
            .await
            .unwrap()
            .unwrap()
            .clean_stop,
        None
    );
    // The Hub then crashes: its next start has no mark.
    assert_eq!(
        at_start(store, &layout, &config).await.unwrap(),
        start(false)
    );

    // A database put in place of the one that was stopped: its mark is of
    // another stop than the data directory's.
    at_stop(store, &layout, &config).await;
    let stopped = store.remote_sweep(BACKEND).await.unwrap().unwrap();
    store
        .set_remote_sweep(&RemoteSweep {
            clean_stop: Some("0".repeat(32)),
            ..stopped.clone()
        })
        .await
        .unwrap();
    assert_eq!(
        at_start(store, &layout, &config).await.unwrap(),
        start(false)
    );
    // And a database that brings a mark to a data directory without one.
    store.set_remote_sweep(&stopped).await.unwrap();
    assert_eq!(
        at_start(store, &layout, &config).await.unwrap(),
        start(false)
    );
    assert_eq!(
        store
            .remote_sweep(BACKEND)
            .await
            .unwrap()
            .unwrap()
            .clean_stop,
        None,
        "a mark that did not match is cleared all the same"
    );
}

/// The operator's command: what it stops, what it leaves, what it says,
/// and what the next start then knows.
async fn the_command(store: &HubStore, dir: &std::path::Path) {
    let config = config();
    let layout = Layout::new(dir.join("data2"), dir.join("run2"));
    std::fs::create_dir_all(layout.data_dir()).unwrap();
    let known = InstanceId::new();
    assert!(store.insert_remote_instance(&row(&known)).await.unwrap());
    let known_pod = pod(&pod_name(known.as_str()), "uid-known");
    let cluster = |extra: &[(&str, &str)]| {
        let mut pods = vec![known_pod.clone()];
        pods.extend(extra.iter().map(|(name, uid)| pod(name, uid)));
        Pods {
            pods: Mutex::new(pods),
            ..Pods::default()
        }
    };

    // A list that is not complete changes nothing.
    let cut = Pods {
        incomplete: true,
        ..cluster(&[("openseat-pod-a", "uid-a")])
    };
    let refused = sweep_in(store, &cut, "inst", BACKEND, Unknown::Stop)
        .await
        .unwrap_err();
    assert!(refused.contains("not complete"), "{refused}");
    assert!(cut.deleted.lock().unwrap().is_empty());
    assert_eq!(store.remote_sweep(BACKEND).await.unwrap(), None);

    // A pod that cannot be stopped keeps the sweep off, and is named.
    let stuck = Pods {
        stuck: Some("openseat-pod-b".to_owned()),
        ..cluster(&[("openseat-pod-a", "uid-a"), ("openseat-pod-b", "uid-b")])
    };
    let refused = sweep_in(store, &stuck, "inst", BACKEND, Unknown::Stop)
        .await
        .unwrap_err();
    assert!(
        refused.contains("stopped openseat-pod-a (uid uid-a)"),
        "{refused}"
    );
    assert!(refused.contains("NOT stopped openseat-pod-b"), "{refused}");
    assert!(refused.contains("the sweep stays off"), "{refused}");
    assert_eq!(store.remote_sweep(BACKEND).await.unwrap(), None);

    // `--leave-unknown`: nothing is deleted, the pods are remembered, and
    // the next start may sweep but never them.
    let pods = cluster(&[("openseat-pod-a", "uid-a"), ("openseat-pod-b", "uid-b")]);
    let said = sweep_in(store, &pods, "inst", BACKEND, Unknown::Leave)
        .await
        .unwrap();
    assert!(
        said.contains("3 pod(s)") && said.contains("2 of them"),
        "{said}"
    );
    assert!(said.contains("left openseat-pod-a (uid uid-a)"), "{said}");
    assert!(said.contains("left openseat-pod-b (uid uid-b)"), "{said}");
    assert!(said.contains("on from the next start"), "{said}");
    assert!(pods.deleted.lock().unwrap().is_empty());
    assert_eq!(pods.pods.lock().unwrap().len(), 3);
    let left = vec!["uid-a".to_owned(), "uid-b".to_owned()];
    assert_eq!(
        at_start(store, &layout, &config).await.unwrap()[BACKEND],
        SweepStart {
            clean_stop: false,
            allowed: true,
            left: left.clone(),
        }
    );
    // The operator's word is for one start; what was left stays left.
    assert_eq!(
        at_start(store, &layout, &config).await.unwrap()[BACKEND],
        SweepStart {
            clean_stop: false,
            allowed: false,
            left: left.clone(),
        }
    );

    // `--stop-unknown`: each pod without a row is deleted with its UID as
    // the condition; a pod with a row and a pod that was left are not.
    let pods = cluster(&[("openseat-pod-a", "uid-a"), ("openseat-pod-c", "uid-c")]);
    let said = sweep_in(store, &pods, "inst", BACKEND, Unknown::Stop)
        .await
        .unwrap();
    assert!(said.contains("1 of them"), "{said}");
    assert!(
        said.contains("stopped openseat-pod-c (uid uid-c)"),
        "{said}"
    );
    assert_eq!(
        *pods.deleted.lock().unwrap(),
        vec![("openseat-pod-c".to_owned(), Some("uid-c".to_owned()))]
    );
    // A pod that was left and is gone from the cluster is forgotten.
    assert_eq!(
        at_start(store, &layout, &config).await.unwrap()[BACKEND],
        SweepStart {
            clean_stop: false,
            allowed: true,
            left: vec!["uid-a".to_owned()],
        }
    );
    // With nothing unknown the command still turns the sweep on.
    let pods = cluster(&[]);
    let said = sweep_in(store, &pods, "inst", BACKEND, Unknown::Stop)
        .await
        .unwrap();
    assert!(said.contains("0 of them"), "{said}");
    assert!(store.remote_sweep(BACKEND).await.unwrap().unwrap().allowed);
}

#[tokio::test]
async fn the_mark_of_an_orderly_stop_opens_the_next_start_once_on_sqlite() {
    let dir = tempfile::tempdir().unwrap();
    the_mark(&sqlite_store(dir.path()).await, dir.path()).await;
}

#[tokio::test]
async fn the_mark_of_an_orderly_stop_opens_the_next_start_once_on_postgres() {
    let Some((store, _db)) = pg_store("remote_sweep::the_mark").await else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    the_mark(&store, dir.path()).await;
}

#[tokio::test]
async fn the_command_stops_or_leaves_the_pods_without_a_row_on_sqlite() {
    let dir = tempfile::tempdir().unwrap();
    the_command(&sqlite_store(dir.path()).await, dir.path()).await;
}

#[tokio::test]
async fn the_command_stops_or_leaves_the_pods_without_a_row_on_postgres() {
    let Some((store, _db)) = pg_store("remote_sweep::the_command").await else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    the_command(&store, dir.path()).await;
}
