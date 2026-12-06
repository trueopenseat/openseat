//! Uploads: stored once per content and space, rejected without a trace.

mod common;

use common::*;
use openseat_store::repo::DeploymentRepo;
use openseat_types::error::ErrorCode;

fn entries(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// Waits until every guard handed to an upload's thread is dropped.
async fn upload_threads_end(ended: &mut tokio::sync::mpsc::Receiver<()>) {
    tokio::time::timeout(std::time::Duration::from_secs(30), ended.recv())
        .await
        .expect("the threads of the stopped uploads end");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_same_files_are_one_bundle_of_a_space_and_never_shared_between_spaces() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    let other = hub.space("other").await;
    let project = project("sales", "");
    let files = fastapi_files(&project, MAIN_PY);
    let bundles = hub.deployer.bundles();

    let first = bundles
        .store_archive(space.id, &archive(&files), hub.now())
        .await
        .unwrap();
    assert!(!first.existing);
    assert_eq!(first.bundle.space_id, space.id);
    assert_eq!(first.bundle.file_count, 3);
    assert_eq!(
        first.bundle.size as usize,
        project.len() + MAIN_PY.len() + UV_LOCK.len()
    );
    assert_eq!(first.bundle.content_hash.len(), 64);
    let dir = bundles.path(space.id, first.bundle.id);
    assert_eq!(
        std::fs::read_to_string(dir.join("main.py")).unwrap(),
        MAIN_PY
    );

    // The same files in another order are the same bundle.
    let mut reordered = files.clone();
    reordered.reverse();
    let second = bundles
        .store_archive(space.id, &archive(&reordered), hub.now())
        .await
        .unwrap();
    assert!(second.existing);
    assert_eq!(second.bundle, first.bundle);
    assert_eq!(hub.store.list_bundles(space.id).await.unwrap().len(), 1);
    // Only the bundle is in the space's directory: nothing temporary.
    assert_eq!(
        entries(dir.parent().unwrap()),
        vec![first.bundle.id.to_string()]
    );

    // Another space gets a bundle of its own for the same content.
    let elsewhere = bundles
        .store_archive(other.id, &archive(&files), hub.now())
        .await
        .unwrap();
    assert!(!elsewhere.existing);
    assert_ne!(elsewhere.bundle.id, first.bundle.id);
    assert_eq!(elsewhere.bundle.content_hash, first.bundle.content_hash);

    // Other content is another bundle.
    let changed = bundles
        .store_archive(
            space.id,
            &archive(&fastapi_files(&project, "# changed\n")),
            hub.now(),
        )
        .await
        .unwrap();
    assert!(!changed.existing);
    assert_ne!(changed.bundle.content_hash, first.bundle.content_hash);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rejected_or_abandoned_upload_leaves_nothing_behind() {
    let hub = Hub::new().await;
    let space = hub.space("sales").await;
    let bundles = hub.deployer.bundles();
    let space_dir = bundles
        .path(space.id, openseat_types::id::BundleId::new())
        .parent()
        .unwrap()
        .to_path_buf();

    // No project file.
    let error = bundles
        .store_archive(space.id, &archive(&[("main.py", "x")]), hub.now())
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::DeployBundleRejected);
    assert_eq!(error.code.http_status(), Some(400));

    // Not an archive.
    let error = bundles
        .store_archive(space.id, b"certainly not gzip", hub.now())
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::DeployBundleRejected);

    // Larger than the limit: refused as soon as the limit is passed,
    // however much more the client would send.
    let limit = bundles.limits().archive_bytes as usize;
    let noise: String = {
        // Text that does not compress to less than the limit.
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut text = String::new();
        while text.len() < 3 * limit {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            text.push_str(&format!("{state:016x}"));
        }
        text
    };
    let big = archive(&[("openseat.toml", "x"), ("noise.txt", &noise)]);
    assert!(big.len() > limit + (1 << 20));
    // The thread of an upload that is stopped or dropped goes on for a
    // while, and may make its temporary directory only then: each holds a
    // guard, and the directory is checked once all of them have ended.
    let (threads, mut threads_ended) = tokio::sync::mpsc::channel::<()>(1);
    let mut upload = bundles.begin_holding(space.id, threads.clone());
    let mut sent = 0;
    let mut chunks = big.chunks(64 * 1024);
    let error = loop {
        let chunk = chunks.next().expect("the upload is refused before its end");
        match upload.write(chunk).await {
            Ok(()) => sent += chunk.len(),
            Err(error) => break error,
        }
        assert!(sent <= limit, "the upload was not stopped at the limit");
    };
    assert_eq!(error.code, ErrorCode::DeployBundleRejected);
    assert_eq!(error.detail, Some(serde_json::json!("too_large")));
    // The error is final.
    assert_eq!(upload.write(b"more").await.unwrap_err(), error);
    assert_eq!(upload.finish(hub.now()).await.unwrap_err(), error);

    // A hostile entry in the middle of a large upload stops it early.
    let project = project("sales", "");
    let padding = "x".repeat(200_000);
    let hostile = {
        use flate2::Compression;
        use flate2::write::GzEncoder;
        let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::none()));
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Fifo);
        header.set_size(0);
        header.set_mode(0o644);
        header.set_path("pipe").unwrap();
        header.set_cksum();
        builder.append(&header, std::io::empty()).unwrap();
        for n in 0..10 {
            let mut header = tar::Header::new_gnu();
            header.set_size(padding.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, format!("pad{n}"), padding.as_bytes())
                .unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap()
    };
    let mut upload = bundles.begin_holding(space.id, threads.clone());
    let mut refused = None;
    for chunk in hostile.chunks(8 * 1024) {
        if let Err(error) = upload.write(chunk).await {
            refused = Some(error);
            break;
        }
    }
    let error = match refused {
        Some(error) => error,
        None => upload.finish(hub.now()).await.unwrap_err(),
    };
    assert_eq!(error.detail, Some(serde_json::json!("device_file")));

    // An upload the client gave up half-way.
    let whole = archive(&fastapi_files(&project, MAIN_PY));
    let mut upload = bundles.begin_holding(space.id, threads);
    upload.write(&whole[..whole.len() / 2]).await.unwrap();
    drop(upload);
    upload_threads_end(&mut threads_ended).await;

    hub.until("the temporary directories to be removed", || async {
        entries(&space_dir).is_empty()
    })
    .await;
    assert!(hub.store.list_bundles(space.id).await.unwrap().is_empty());

    // After all that, a good upload is stored.
    let stored = bundles
        .store_archive(space.id, &whole, hub.now())
        .await
        .unwrap();
    assert!(!stored.existing);
    assert_eq!(entries(&space_dir), vec![stored.bundle.id.to_string()]);
}
