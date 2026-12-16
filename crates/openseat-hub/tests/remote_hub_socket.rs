//! The Hub socket of a `kubernetes` instance, through its agent, served by
//! the Hub's own server (stage 6, piece 6.2-B; C8, C22): the kind over the
//! tests' cluster of host processes is a backend of the Hub, which wraps
//! it (`SocketBackend`) and gives it its server of pinned streams at its
//! start, as it does for a configured `kubernetes` entry. The application
//! asks its socket for its own space (`GET /v1/space`) through the agent;
//! the answer is the space of the instance whose connection carried the
//! stream, whatever the application wrote; two users' per-user instances
//! are each served as themselves and keep their users; after a restart of
//! the Hub, the instances it adopts are served again.
//!
//! Needs the agent and the shim built beside the test (`cargo build -p
//! openseat-agent -p openseat-shim`), Python at `/usr/local/bin/python3`,
//! and a test process that is not root, as every test of a Hub.

use openseat_exec::conformance::Harness;
use openseat_exec::env::BuildSettings;
use openseat_exec::fake::FakeBackend;
use openseat_exec::host_pod::HostPodCluster;
use openseat_exec::kubernetes::KubernetesBackend;
use openseat_exec::remote::authority::{
    Authorities, AuthorityKey, AuthoritySet, DEFAULT_CERT_LIFE, HubCredentials,
};
use openseat_exec::remote::hub_socket::HubSocketEntry;
use openseat_exec::remote::machine::RemoteConfig;
use openseat_exec::remote::records::{MemRecords, OnlyMember};
use openseat_exec::set::KindBackend;
use openseat_exec::{DynBackend, InstanceRef, ProbeResult};
use openseat_hub::hub_socket::SocketBackend;
use openseat_hub::state::App;
use openseat_hub::{listener, startup};
use openseat_store::model::Run;
use openseat_store::repo::{
    BackendRepo, DeploymentRepo, IntegrationRepo, RunRepo, SpaceRepo, UserRepo,
};
use openseat_types::api::runs::{RunState, RunTrigger};
use openseat_types::config::HubConfig;
use openseat_types::id::{InstanceId, SpaceId, UserId};
use openseat_types::paths::Layout;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const PYTHON: &str = "/usr/local/bin/python3";
const INSTALLATION: &str = "inst-hub-socket";

fn config(dir: &Path) -> HubConfig {
    let text = format!(
        "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8443\"\n\
         data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
         [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
         [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3\"\n\
         [[backends]]\nname = \"a\"\nkind = \"test\"\ndefault = true\n\
         [[backends]]\nname = \"k\"\nkind = \"test\"\nmax_instances = 10\nmax_memory = \"20GiB\"\n",
        dir.display()
    );
    HubConfig::parse(&text).unwrap_or_else(|e| panic!("{e}\n{text}"))
}

/// The kind over host pods, as one Hub process holds it: a member and an
/// epoch of its own, the rows shared with the earlier one.
struct Pods {
    layout: Layout,
    harness: Harness,
    cluster: Arc<HostPodCluster>,
    records: MemRecords,
    authorities: Authorities,
    members: AtomicU32,
}

impl Pods {
    fn kind(&self, entry: &HubSocketEntry) -> KubernetesBackend {
        let member = format!("member-{}", self.members.fetch_add(1, Ordering::Relaxed));
        // One node's Hub processes, each the successor of the ones
        // before: their lasting name is the same (C32, C34).
        let mut cfg = RemoteConfig::new("hostpod", INSTALLATION, &member, "hub-0");
        cfg.check_listeners = false;
        cfg.poll = Duration::from_millis(20);
        let creds = HubCredentials::new(
            self.authorities.clone(),
            &member,
            INSTALLATION,
            DEFAULT_CERT_LIFE,
        );
        KubernetesBackend::over_host_pods(
            self.layout.clone(),
            BuildSettings::default(),
            self.cluster.clone(),
            Arc::new(self.records.clone()),
            Arc::new(OnlyMember),
            creds,
            cfg,
        )
        .with_hub_sockets(entry.clone())
    }
}

/// One `GET` through the backend's `connect`: the status line's code and
/// the body.
async fn get(backend: &dyn DynBackend, id: &InstanceId, path: &str) -> (u16, String) {
    let mut stream = backend
        .connect(&InstanceRef::new(id.clone()))
        .await
        .expect("a stream to the application");
    let request = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut answer = Vec::new();
    tokio::time::timeout(Duration::from_secs(30), stream.read_to_end(&mut answer))
        .await
        .expect("an answer in time")
        .unwrap();
    let text = String::from_utf8_lossy(&answer).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head
        .split(' ')
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    (status, body.to_owned())
}

async fn wait_ready(backend: &dyn DynBackend, id: &InstanceId) {
    let check = openseat_exec::conformance::ready_check();
    let instance = InstanceRef::new(id.clone());
    let mut last = String::new();
    for _ in 0..400 {
        match backend.probe(&instance, &check).await {
            ProbeResult::Passed => return,
            ProbeResult::Failed(why) => last = why,
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{id} was not ready: {last}");
}

/// Percent-encodes every byte that is not a letter or a digit.
fn encode(text: &str) -> String {
    text.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// What the application got from its Hub socket for `GET /v1/space`,
/// with `more` added to the query of the test server's `/hub`.
async fn own_space(backend: &dyn DynBackend, id: &InstanceId, more: &str) -> String {
    let (status, body) = get(backend, id, &format!("/hub?path=%2Fv1%2Fspace{more}")).await;
    assert_eq!(status, 200, "{body}");
    body
}

/// The log of a run that ended with 0 after it was answered `200` by its
/// Hub socket, waited for through `backend`'s status of it.
async fn answered(
    backend: &dyn DynBackend,
    layout: &Layout,
    run: &openseat_exec::backend::RunRef,
) -> String {
    let mut ended = backend.run_status(run).await.unwrap();
    for _ in 0..1200 {
        if !matches!(ended, openseat_types::spec::RunStatus::Running) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        ended = backend.run_status(run).await.unwrap();
    }
    let log = std::fs::read_to_string(openseat_exec::runs::run_log(layout, run.run_id))
        .unwrap_or_default();
    assert!(
        matches!(
            ended,
            openseat_types::spec::RunStatus::Ended {
                exit_code: Some(0),
                ..
            }
        ),
        "{ended:?}: {log}"
    );
    assert!(log.contains("HTTP/1.1 200"), "{log}");
    assert!(!log.contains("\"name\":\"left\""), "{log}");
    log
}

fn is_root() -> bool {
    rustix::process::geteuid().is_root()
}

/// What the application was started with, as the test server shows it.
async fn env_of(
    backend: &dyn DynBackend,
    id: &InstanceId,
) -> std::collections::BTreeMap<String, String> {
    let (status, body) = get(backend, id, "/env").await;
    assert_eq!(status, 200, "{body}");
    serde_json::from_str(&body).unwrap()
}

/// [6.2-B acceptance] Stage 2b's own-state request on a relayed stream,
/// with the Hub's own wiring: each application gets its own space; a
/// frame or a header naming another instance changes nothing; two users'
/// per-user instances are two, each served as itself and told its user; a
/// stopped unit's context is gone; after a restart the adopted units are
/// served again and keep their users.
#[test]
fn a_kubernetes_instance_gets_its_own_spaces_answers_through_its_agent() {
    if is_root() {
        eprintln!("skipped: a Hub's test runs as a user that is not root");
        return;
    }
    let Some(cluster) = HostPodCluster::from_env() else {
        eprintln!("skipped: build openseat-agent and openseat-shim first");
        return;
    };
    let dir = tempfile::Builder::new()
        .prefix("osh")
        .tempdir_in("/tmp")
        .unwrap();
    let layout = Layout::new(dir.path().join("pods"), dir.path().join("run"));
    let pods = Pods {
        harness: Harness::new(&layout, PYTHON).unwrap(),
        layout,
        cluster: Arc::new(cluster),
        records: MemRecords::new(),
        authorities: Authorities::new(AuthoritySet::single(
            AuthorityKey::generate("test authority").unwrap(),
        )),
        members: AtomicU32::new(0),
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    listener::install_crypto_provider();
    runtime.block_on(async {
        // The kind's entry for the Hub's server is left as the kind makes
        // it: the Hub's start gives it the server.
        let entry = HubSocketEntry::default();
        let given: Vec<(String, Arc<dyn KindBackend>)> = vec![
            ("a".to_owned(), Arc::new(FakeBackend::new())),
            ("k".to_owned(), Arc::new(pods.kind(&entry))),
        ];
        let app: Arc<App> = startup::build_with_relayed_backends(
            config(dir.path()),
            None,
            Arc::new(openseat_auth::SystemClock),
            openseat_hub::eval_child::Checker::new(env!("CARGO_BIN_EXE_openseat-hub")),
            Arc::new(openseat_dispatch::SystemClock::new()),
            given,
            vec![entry.clone()],
        )
        .await
        .unwrap();
        assert!(
            entry.get().is_some(),
            "the Hub's start gives the kind its server"
        );
        startup::recover(&app).await.unwrap();
        let user = app.auth.init_admin("admin", None).await.unwrap().user.id;
        let mut spaces = Vec::new();
        for name in ["left", "right"] {
            let space = app
                .deployer
                .ensure_space(&name.parse().unwrap(), "script-bash", None, None, user)
                .await
                .unwrap()
                .0;
            app.store
                .set_self_access(space.id, true, app.now())
                .await
                .unwrap();
            spaces.push(space.id);
        }
        assert!(app.store.user_by_name("admin").await.unwrap().is_some());

        // The Hub's own wrapper of the backend `k`.
        let wrapped: Arc<SocketBackend> = app
            .socket_backends
            .iter()
            .find(|(name, _)| name == "k")
            .map(|(_, b)| Arc::clone(b))
            .expect("the Hub wraps the backend `k`");
        let start = |space: SpaceId, user: Option<(UserId, &'static str)>| {
            let mut spec = pods.harness.spec_in(space, &[]);
            if let Some((id, name)) = user {
                spec.metadata.user_id = Some(id);
                spec.env.insert("OPENSEAT_USER".to_owned(), name.to_owned());
            }
            let id = spec.instance_id.clone();
            let wrapped = &wrapped;
            async move {
                wrapped.start(spec).await.expect("start");
                wait_ready(wrapped.as_ref(), &id).await;
                id
            }
        };
        let left = start(spaces[0], None).await;
        let right = start(spaces[1], None).await;
        assert!(app.hub_sockets.is_bound(&left) && app.hub_sockets.is_bound(&right));

        let body = own_space(wrapped.as_ref(), &left, "").await;
        assert!(body.starts_with("HTTP/1.1 200"), "{body}");
        assert!(body.contains("\"name\":\"left\""), "{body}");
        let body = own_space(wrapped.as_ref(), &right, "").await;
        assert!(body.contains("\"name\":\"right\""), "{body}");

        // A header naming the other instance is a header.
        let header = format!("X-Openseat-Instance: {right}");
        let body = own_space(
            wrapped.as_ref(),
            &left,
            &format!("&header={}", encode(&header)),
        )
        .await;
        assert!(body.contains("\"name\":\"left\""), "{body}");
        // A frame such as the agent's, naming the other instance, is
        // bytes before the request: not a request the Hub answers for
        // the other space.
        let frame = format!(r#"{{"type":"hub_socket","instance":"{right}"}}"#);
        let mut forged = String::from_utf8_lossy(&(frame.len() as u32).to_be_bytes()).into_owned();
        forged.push_str(&frame);
        let body = own_space(
            wrapped.as_ref(),
            &left,
            &format!("&forge={}", encode(&forged)),
        )
        .await;
        assert!(!body.contains("\"name\":\"right\""), "{body}");
        assert!(!body.contains("\"name\":\"left\""), "{body}");

        // Per-user instances (`identity = "start"`): the dispatcher starts
        // one for each user, with the user in its metadata and variables;
        // on this kind each is a pod of its own, served as itself.
        // Alice's is in `left` and Bob's in `right`, so that what the Hub
        // answers on each socket names the unit it served: a Hub that
        // served Alice's socket as Bob's instance would answer `right`.
        let (alice, bob) = (UserId::new(), UserId::new());
        let of_alice = start(spaces[0], Some((alice, "alice"))).await;
        let of_bob = start(spaces[1], Some((bob, "bob"))).await;
        assert_ne!(of_alice, of_bob);
        for (id, name, other, own, not) in [
            (&of_alice, "alice", &of_bob, "left", "right"),
            (&of_bob, "bob", &of_alice, "right", "left"),
        ] {
            assert_eq!(
                env_of(wrapped.as_ref(), id)
                    .await
                    .get("OPENSEAT_USER")
                    .map(String::as_str),
                Some(name)
            );
            // Asked plainly, and with a header naming the other user's
            // instance: each is answered as its own unit.
            let header = format!("X-Openseat-Instance: {other}");
            for extra in [String::new(), format!("&header={}", encode(&header))] {
                let body = own_space(wrapped.as_ref(), id, &extra).await;
                assert!(body.starts_with("HTTP/1.1 200"), "{name}: {body}");
                assert!(body.contains(&format!("\"name\":\"{own}\"")), "{name}: {body}");
                assert!(!body.contains(&format!("\"name\":\"{not}\"")), "{name}: {body}");
            }
        }

        // A run's pod has its Hub socket as an instance's does (stage 2b
        // §5), served by the Hub as the run's own unit: a header naming
        // another unit changes nothing.
        // A run of `right` that waits `wait` seconds, then asks its Hub
        // socket for its space with a header naming `left`'s instance; an
        // answer that does not come ends it with a timeout.
        std::fs::create_dir_all(
            pods.layout
                .data_dir()
                .join("bundles")
                .join(spaces[1].to_string())
                .join("b1"),
        )
        .unwrap();
        wrapped.prepare_space(spaces[1]).await.unwrap();
        let asking_run = |wait: u32| {
            let mut run = pods
                .harness
                .run_spec(&format!("sleep {wait}; exec /usr/bin/python3 -c \"$ASK\""));
            run.space_id = spaces[1];
            run.space_data_path = pods.layout.space_data(spaces[1]);
            run.bundle_path = pods
                .layout
                .data_dir()
                .join("bundles")
                .join(spaces[1].to_string())
                .join("b1");
            std::fs::write(run.bundle_path.join("README"), "a run's bundle\n").unwrap();
            run.env.insert(
                "ASK".to_owned(),
                format!(
                    r#"import os, socket
s = socket.socket(socket.AF_UNIX)
s.settimeout(15)
s.connect(os.environ["OPENSEAT_HUB_SOCKET"])
s.sendall(b"GET /v1/space HTTP/1.1\r\nHost: hub\r\nX-Openseat-Instance: {left}\r\nConnection: close\r\n\r\n")
got = b""
try:
    while True:
        b = s.recv(4096)
        if not b:
            break
        got += b
except socket.timeout:
    print("no answer")
print("answer:", got.decode())
"#
                ),
            );
            run
        };
        let run = wrapped.start_run(asking_run(0)).await.expect("the run starts");
        assert!(app.hub_sockets.is_bound(&run.instance_id));
        let log = answered(wrapped.as_ref(), &pods.layout, &run).await;
        assert!(log.contains("\"name\":\"right\""), "the run's own space: {log}");
        wrapped.finish_run(&run, false).await.unwrap();
        wrapped.remove_run(&run).await.unwrap();
        // One that goes on across the restart below.
        let going_spec = asking_run(6);
        let going_version = going_spec.version_id;
        let going = wrapped.start_run(going_spec).await.expect("the run starts");

        // A stopped unit's context is released.
        wrapped
            .stop(&InstanceRef::new(right.clone()), Duration::from_secs(5))
            .await
            .unwrap();
        assert!(!app.hub_sockets.is_bound(&right));

        // A restart of the Hub: a new object of the kind, wrapped anew.
        // Its list adopts the instance and binds its relayed socket again.
        // The Hub that stops lets its units go; their pods run on.
        for id in [&left, &of_alice, &of_bob, &going.instance_id] {
            wrapped.close(id).await;
            assert!(!app.hub_sockets.is_bound(id));
        }
        drop(wrapped);
        let again = SocketBackend::new(Arc::new(pods.kind(&entry)), app.hub_sockets.clone());
        // The Hub's start binds the sockets of the runs that go on before
        // it takes the runs up (`bind_running_runs`, then `resume_runs`).
        again
            .adopt_all(&[(spaces[1], going.instance_id.clone(), going_version)])
            .await;
        assert!(
            app.hub_sockets.is_bound(&going.instance_id),
            "a run that goes on is adopted with its socket"
        );
        let log = answered(&again, &pods.layout, &going).await;
        assert!(
            log.contains("\"name\":\"right\""),
            "the run is served as its own after the restart: {log}"
        );
        again.finish_run(&going, false).await.unwrap();
        again.remove_run(&going).await.unwrap();
        let listed = again.list().await.unwrap();
        assert_eq!(listed.len(), 3, "{listed:?}");
        let user_of = |id: &InstanceId| {
            listed
                .iter()
                .find(|l| l.instance.instance_id == *id)
                .and_then(|l| l.metadata.as_ref())
                .and_then(|m| m.user_id)
        };
        assert_eq!(user_of(&of_alice), Some(alice));
        assert_eq!(user_of(&of_bob), Some(bob));
        assert_eq!(user_of(&left), None);
        for (id, own) in [(&left, "left"), (&of_alice, "left"), (&of_bob, "right")] {
            assert!(app.hub_sockets.is_bound(id), "adopted with its socket");
            let body = own_space(&again, id, "").await;
            assert!(body.contains(&format!("\"name\":\"{own}\"")), "{body}");
            again
                .stop(&InstanceRef::new(id.clone()), Duration::from_secs(5))
                .await
                .unwrap();
            assert!(!app.hub_sockets.is_bound(id));
        }

        // [6.3-A, C77 (5)] A run that another Hub process of this node
        // started, which is gone now, is taken over while this Hub runs,
        // not only at its start: as the janitor's hook does, the run's row
        // moves to this member and its Hub socket is bound again on the
        // Hub's own backend, which answers it as the run's own unit.
        // The run's version, on `k`, as the deployer reads it.
        let space_row = app.store.space(spaces[1]).await.unwrap().unwrap();
        let bundle = openseat_store::conformance::bundle(&space_row, "a-run-taken-over");
        app.store.insert_bundle(&bundle).await.unwrap();
        let mut version = openseat_store::conformance::version(&bundle);
        version.plan = openseat_store::conformance::runs::job_plan();
        version.backend = Some("k".to_owned());
        let version = app.store.insert_version(&version).await.unwrap();
        let gone = SocketBackend::new(Arc::new(pods.kind(&entry)), app.hub_sockets.clone());
        let mut left_spec = asking_run(6);
        left_spec.version_id = version.id;
        let left = gone.start_run(left_spec).await.expect("the run starts");
        gone.close(&left.instance_id).await;
        drop(gone);
        assert!(!app.hub_sockets.is_bound(&left.instance_id));
        match app.store.space_backend(spaces[1]).await.unwrap() {
            Some(name) if name == "k" => {}
            Some(name) => app
                .store
                .set_space_backend(spaces[1], &name, "k")
                .await
                .unwrap(),
            None => {
                app.store
                    .record_space_backend(spaces[1], "k")
                    .await
                    .unwrap();
            }
        }
        let now = i64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap();
        let row = Run {
            id: left.run_id,
            created_at: now,
            updated_at: now,
            revision: 1,
            space_id: spaces[1],
            version_id: version.id,
            version_number: version.number,
            trigger: RunTrigger::Api,
            retry_of: None,
            attempt: 1,
            requested_by: None,
            state: RunState::Running,
            not_before: None,
            exit_code: None,
            reason: None,
            message: None,
            started_at: Some(now),
            finished_at: None,
            instance_id: Some(left.instance_id.clone()),
            time_limit: Some(60_000),
            node_id: "a-gone-member".to_owned(),
            scheduled_for: None,
            params: None,
            params_given: false,
            variant: String::new(),
            has_deadline: false,
            hook_id: None,
        };
        app.store.insert_run(&row).await.unwrap();
        let taken = startup::take_over_left_run(&app, &row, &["k"]).await;
        assert!(
            matches!(taken, openseat_deploy::TakeOver::Taken(_)),
            "{taken:?}"
        );
        assert!(
            app.hub_sockets.is_bound(&left.instance_id),
            "a run taken over while the Hub runs has its socket bound again"
        );
        let own: Arc<SocketBackend> = app
            .socket_backends
            .iter()
            .find(|(name, _)| name == "k")
            .map(|(_, b)| Arc::clone(b))
            .unwrap();
        let log = answered(own.as_ref(), &pods.layout, &left).await;
        assert!(
            log.contains("\"name\":\"right\""),
            "the run taken over is served as its own: {log}"
        );
        app.dispatcher.shutdown();
        app.events.flush().await;
        app.store.close().await;
    });
}
