//! The Hub socket of a `kubernetes` instance, through its agent, served by
//! the Hub's own server (stage 6, piece 6.2-B; C8, C22): the kind over the
//! tests' cluster of host processes, wrapped as the Hub wraps every
//! backend (`SocketBackend`), with the Hub's sockets given to it as
//! `startup` gives them (`hub_socket::Pinned`). The application asks its
//! socket for its own space (`GET /v1/space`) through the agent; the
//! answer is the space of the instance whose connection carried the
//! stream, whatever the application wrote; after a restart of the Hub,
//! the instances it adopts are served again.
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
use openseat_hub::hub_socket::{Pinned, SocketBackend};
use openseat_hub::state::App;
use openseat_hub::{listener, startup};
use openseat_store::repo::{IntegrationRepo, UserRepo};
use openseat_types::config::HubConfig;
use openseat_types::id::{InstanceId, SpaceId};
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
         [[backends]]\nname = \"a\"\nkind = \"test\"\ndefault = true\n",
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
        let mut cfg = RemoteConfig::new("hostpod", INSTALLATION, &member, &member);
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

fn is_root() -> bool {
    rustix::process::geteuid().is_root()
}

/// [6.2-B acceptance] Stage 2b's own-state request on a relayed stream:
/// each application gets its own space; a frame or a header naming
/// another instance changes nothing; a stopped unit's context is gone;
/// after a restart the adopted unit is served again.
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
        let given: Vec<(String, Arc<dyn KindBackend>)> =
            vec![("a".to_owned(), Arc::new(FakeBackend::new()))];
        let app: Arc<App> = startup::build_with_backends(
            config(dir.path()),
            None,
            Arc::new(openseat_auth::SystemClock),
            openseat_hub::eval_child::Checker::new(env!("CARGO_BIN_EXE_openseat-hub")),
            Arc::new(openseat_dispatch::SystemClock::new()),
            given,
        )
        .await
        .unwrap();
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

        // The Hub's sockets given to the kind as `startup` gives them.
        let entry = HubSocketEntry::default();
        entry.set(Arc::new(Pinned::new(&app.hub_sockets)));
        let wrapped = SocketBackend::new(Arc::new(pods.kind(&entry)), app.hub_sockets.clone());
        let start = |space: SpaceId| {
            let spec = pods.harness.spec_in(space, &[]);
            let id = spec.instance_id.clone();
            let wrapped = &wrapped;
            async move {
                wrapped.start(spec).await.expect("start");
                wait_ready(wrapped, &id).await;
                id
            }
        };
        let left = start(spaces[0]).await;
        let right = start(spaces[1]).await;
        assert!(app.hub_sockets.is_bound(&left) && app.hub_sockets.is_bound(&right));

        let body = own_space(&wrapped, &left, "").await;
        assert!(body.starts_with("HTTP/1.1 200"), "{body}");
        assert!(body.contains("\"name\":\"left\""), "{body}");
        let body = own_space(&wrapped, &right, "").await;
        assert!(body.contains("\"name\":\"right\""), "{body}");

        // A header naming the other instance is a header.
        let header = format!("X-Openseat-Instance: {right}");
        let body = own_space(&wrapped, &left, &format!("&header={}", encode(&header))).await;
        assert!(body.contains("\"name\":\"left\""), "{body}");
        // A frame such as the agent's, naming the other instance, is
        // bytes before the request: not a request the Hub answers for
        // the other space.
        let frame = format!(r#"{{"type":"hub_socket","instance":"{right}"}}"#);
        let mut forged = String::from_utf8_lossy(&(frame.len() as u32).to_be_bytes()).into_owned();
        forged.push_str(&frame);
        let body = own_space(&wrapped, &left, &format!("&forge={}", encode(&forged))).await;
        assert!(!body.contains("\"name\":\"right\""), "{body}");
        assert!(!body.contains("\"name\":\"left\""), "{body}");

        // A stopped unit's context is released.
        wrapped
            .stop(&InstanceRef::new(right.clone()), Duration::from_secs(5))
            .await
            .unwrap();
        assert!(!app.hub_sockets.is_bound(&right));

        // A restart of the Hub: a new object of the kind, wrapped anew.
        // Its list adopts the instance and binds its relayed socket again.
        drop(wrapped);
        app.hub_sockets.release(&left);
        assert!(!app.hub_sockets.is_bound(&left));
        let again = SocketBackend::new(Arc::new(pods.kind(&entry)), app.hub_sockets.clone());
        let listed = again.list().await.unwrap();
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert!(app.hub_sockets.is_bound(&left), "adopted with its socket");
        let body = own_space(&again, &left, "").await;
        assert!(body.contains("\"name\":\"left\""), "{body}");
        again
            .stop(&InstanceRef::new(left.clone()), Duration::from_secs(5))
            .await
            .unwrap();
        assert!(!app.hub_sockets.is_bound(&left));
        app.dispatcher.shutdown();
        app.events.flush().await;
        app.store.close().await;
    });
}
