//! Volumes while the file system of `storage.volumes_dir` does not answer:
//! what looks at it waits in the threads for volumes, for their limit, and
//! takes none of the data directory's.
//!
//! A program of its own: it holds the threads for volumes of the whole
//! process.

mod common;

use common::*;
use openseat_deploy::{NewMount, NewVolume, VolumeChange};
use openseat_store::conformance;
use openseat_store::model::Principal;
use openseat_store::repo::{BackendRepo, GalaxyRepo, VolumeRepo};
use openseat_types::config::BackendKind;
use openseat_types::error::{Error, ErrorCode};
use openseat_types::shared::volumes::Looks;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

static STILL: AtomicBool = AtomicBool::new(false);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn volumes_that_do_not_answer_take_no_thread_of_the_data_directory() {
    Looks::of_process().threads().set_before(|| {
        while STILL.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(20));
        }
    });
    let hub = Hub::with(config()).await;
    let kinds = [(DEFAULT.to_owned(), "process".to_owned())];
    hub.store.sync_backends(&kinds, hub.now()).await.unwrap();
    let gown = hub.user("gown").await;
    let mut galaxy = conformance::galaxy("analytics");
    galaxy.bounds.max_volumes = 20;
    galaxy.bounds.volume_quota = 1 << 62;
    let first = conformance::galaxy_member(&galaxy, Principal::User(gown), "owner");
    hub.store.insert_galaxy(&galaxy, &first, 100).await.unwrap();
    let new = |name: &str| NewVolume {
        galaxy: galaxy.id,
        name: name.parse().unwrap(),
        kind: BackendKind::Process,
        backend: None,
        quota: 1 << 20,
        shared_writers: true,
    };
    let create = |name| hub.deployer.create_volume(new(name), hub.user);
    let raw = create("raw").await.unwrap();
    let sales = hub.space("sales").await;
    hub.deploy(sales.id, &fastapi_files(&project("sales", ""), MAIN_PY))
        .await;
    hub.give(sales.id, galaxy.id).await;

    STILL.store(true, Ordering::SeqCst);
    let late = |error: Error| {
        assert_eq!(error.code, ErrorCode::VolumeUnsupported, "{error:?}");
        assert!(error.message.contains("does not answer"), "{error:?}");
        assert!(error.message.contains("administrator"), "{error:?}");
    };
    late(create("next").await.unwrap_err());
    let change = VolumeChange {
        quota: Some(2 << 20),
        ..VolumeChange::default()
    };
    let resized = hub
        .deployer
        .resize_volume(raw.id, raw.revision, change, hub.user);
    late(resized.await.unwrap_err());
    // Whether it is NFS is a warning only.
    let mount = NewMount {
        volume: raw.id,
        space: sales.id,
        revision: hub.reload(sales.id).await.revision,
        path: "/mnt/data".to_owned(),
        read_only: false,
    };
    hub.deployer.mount(mount, hub.user).await.unwrap();
    STILL.store(false, Ordering::SeqCst);
    assert_eq!(hub.store.volumes_of(galaxy.id).await.unwrap().len(), 1);
}
