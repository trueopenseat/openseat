//! The gate of `hub.lock` at the Hub's own work on the shared volume
//! (stage 6, piece 6.4-D; C89): a tree removed, a bundle copied and an
//! output taken begin only while the lock is confirmed, and begin nothing
//! when their own thread starts after the window closed. A process of its
//! own: the gate is the process's.

#![cfg(unix)]

#[path = "support/kube.rs"]
mod kube;
#[path = "support/kube_api.rs"]
mod kube_api;

use kube_api::{Api, Reply};
use openseat_exec::kubernetes::files::{Removal, Volume};
use openseat_shim::Limits;
use openseat_types::fence::{self, BootClock, Fence};
use openseat_types::shared::files;
use std::os::unix::fs::MetadataExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// The gate is the process's: the tests that install one go one at a time.
static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn limits() -> Limits {
    Limits {
        max_bytes: 1 << 20,
        max_entries: 1000,
        max_depth: 16,
    }
}

#[tokio::test]
async fn no_tree_of_the_volume_is_removed_copied_or_taken_while_the_gate_is_shut() {
    let _one = ONE_AT_A_TIME.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let meta = std::fs::metadata(dir.path()).unwrap();
    let volume = Volume::new(dir.path(), meta.uid(), meta.gid());
    let at = Arc::new(AtomicU64::new(1_000_000));
    let read = Arc::clone(&at);
    let clock: BootClock = Arc::new(move || Duration::from_millis(read.load(Ordering::SeqCst)));
    let fence = Fence::new("hub.lock", clock);
    fence::install(&fence);
    fence.confirmed(fence.now());

    let source = dir.path().join("bundle");
    volume.make_dir(&source).await.unwrap();
    std::fs::write(source.join("file"), b"x").unwrap();
    let doomed = dir.path().join("doomed");
    volume.make_dir(&doomed).await.unwrap();
    std::fs::write(doomed.join("file"), b"x").unwrap();
    let output = dir.path().join("output");
    volume.make_dir(&output).await.unwrap();
    std::fs::write(output.join("result"), b"result").unwrap();

    // Within the window the work is done as before.
    let copy = dir.path().join("copy");
    volume.make_dir(&copy).await.unwrap();
    volume
        .copy_bundle(&source, &copy, Some("{}".to_owned()))
        .await
        .unwrap();
    assert!(copy.join("file").exists());
    assert!(copy.join(openseat_types::params::FILE_NAME).exists());

    // 20 s after the last confirmation was issued, none of the three
    // begins, and nothing is changed.
    at.fetch_add(20_000, Ordering::SeqCst);
    let again = dir.path().join("again");
    std::fs::create_dir(&again).unwrap();
    let refused = volume
        .copy_bundle(&source, &again, Some("{}".to_owned()))
        .await
        .unwrap_err();
    assert!(files::is_shut(&refused), "{refused}");
    assert!(std::fs::read_dir(&again).unwrap().next().is_none());

    let refused = volume.remove_tree(&doomed).await.unwrap_err();
    assert!(files::is_shut(&refused), "{refused}");
    assert!(doomed.join("file").exists());

    let taken = dir.path().join("taken");
    let refused = volume
        .take_tree(&output, &taken, limits())
        .await
        .unwrap_err();
    assert!(files::is_shut(&refused), "{refused}");
    assert!(!taken.exists());
    // Every call of the module is gated too, a look included.
    assert!(files::is_shut(&volume.is_there(&doomed).await.unwrap_err()));

    // The run's log is appended to by a thread of its own, also gated.
    let log = dir.path().join("logs/run.log");
    let refused = openseat_exec::kubernetes::files::append_log(log.clone(), b"line\n".to_vec())
        .await
        .unwrap_err();
    assert!(files::is_shut(&refused), "{refused}");
    assert!(!log.exists());

    // Confirmed again: they run.
    fence.confirmed(fence.now());
    let taken_ok = volume.take_tree(&output, &taken, limits()).await.unwrap();
    assert!(taken_ok.is_ok());
    assert!(taken.join("result").exists());
    assert_eq!(volume.remove_tree(&doomed).await.unwrap(), Removal::Gone);
    assert!(!doomed.exists());
    openseat_exec::kubernetes::files::append_log(log.clone(), b"line\n".to_vec())
        .await
        .unwrap();
    assert_eq!(std::fs::read(&log).unwrap(), b"line\n");
}

/// The directories of a probe pod that was deleted are removed by the
/// sweep only while the gate is open (C89): the pod itself is deleted by
/// the cluster, whose own gate is the client's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_directories_of_a_deleted_probe_pod_are_removed_only_while_the_gate_is_open() {
    use openseat_exec::kubernetes::probes::{PodProbes, PodRunner, Shape};
    use openseat_exec::kubernetes::{ApiClient, ApiConfig, KubeCluster};
    use openseat_exec::remote::authority::{
        Authorities, AuthorityKey, AuthoritySet, DEFAULT_CERT_LIFE, HubCredentials,
    };
    use serde_json::json;
    let _one = ONE_AT_A_TIME.lock().await;
    let id = openseat_types::id::InstanceId::new();
    let mut old = kube::member(1);
    old["metadata"]["labels"][openseat_exec::kubernetes::pod::LABEL_KIND] = json!("check");
    old["metadata"]["labels"]["openseat.io/installation"] = json!("inst-1");
    old["metadata"]["labels"]["openseat.io/backend"] = json!("k8s");
    old["metadata"]["labels"]["openseat.io/instance"] = json!(id.to_string());
    let page = kube::pod_page(&[old], "7", None, None);
    let gone = kube::fixture("refusals.json")
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "no such pod, or no such namespace")
        .unwrap()
        .clone();
    let api = Api::plain(move |asked, _| {
        let path = asked.path().to_owned();
        match asked.method.as_str() {
            "GET" if path.ends_with("/pods") => Reply::Json(200, page.to_string()),
            "GET" => Reply::Json(
                u16::try_from(gone["http"].as_u64().unwrap()).unwrap(),
                gone["body"]
                    .to_string()
                    .replace("openseat-pod-i-0001", path.rsplit('/').next().unwrap()),
            ),
            _ => Reply::Json(
                200,
                json!({"kind": "Status", "status": "Success"}).to_string(),
            ),
        }
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let layout =
        openseat_types::paths::Layout::new(dir.path().join("data"), dir.path().join("run"));
    let cfg = ApiConfig::plain("127.0.0.1", api.addr.port(), "openseat-content");
    let cluster = Arc::new(KubeCluster::new(
        Arc::new(ApiClient::new(cfg)),
        kube::settings(),
    ));
    let creds = HubCredentials::new(
        Authorities::new(AuthoritySet::single(
            AuthorityKey::generate("test authority").unwrap(),
        )),
        "member-0",
        "inst-1",
        DEFAULT_CERT_LIFE,
    );
    let runner = PodRunner::new(
        cluster,
        creds,
        layout.clone(),
        "k8s",
        "inst-1",
        "owner",
        Shape::Pods {
            settings: Box::new(kube::settings()),
            hub_uid: rustix::process::getuid().as_raw(),
        },
    );
    let place = runner.place(&id);
    std::fs::create_dir_all(&place).unwrap();

    let at = Arc::new(AtomicU64::new(1_000_000));
    let read = Arc::clone(&at);
    let clock: BootClock = Arc::new(move || Duration::from_millis(read.load(Ordering::SeqCst)));
    let fence = Fence::new("hub.lock", clock);
    fence::install(&fence);
    fence.confirmed(fence.now());
    at.fetch_add(20_000, Ordering::SeqCst);
    // The pod is deleted and shown gone; its directory stays.
    assert_eq!(runner.sweep().await.unwrap(), 1);
    assert!(
        place.exists(),
        "no directory is removed while the gate is shut"
    );
    fence.confirmed(fence.now());
    runner.sweep().await.unwrap();
    assert!(!place.exists(), "removed once the gate is open");
}
