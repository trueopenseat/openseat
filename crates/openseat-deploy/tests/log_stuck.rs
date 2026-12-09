//! A deployment's log while the data directory does not answer (stage 5,
//! C74): a deployment is held for one call's limit, not at each line,
//! and a reader gets an error or nothing within that limit.
//!
//! A program of its own: it replaces the pool of guarded threads of the
//! whole process.

use openseat_deploy::DeployLogs;
use openseat_types::id::DeploymentId;
use openseat_types::paths::Layout;
use openseat_types::shared::{self, Guarded};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_log_whose_directory_stands_still_holds_a_deployment_once_and_readers_not_at_all() {
    let still = Arc::new(AtomicBool::new(false));
    let pool = Guarded::new(Some(Duration::from_millis(300)));
    let flag = still.clone();
    pool.set_before(move || {
        while flag.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(20));
        }
    });
    shared::install(pool);

    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::new(dir.path(), dir.path().join("run"));
    let logs = DeployLogs::new(&layout);
    let deployment = DeploymentId::new();
    let log = logs.open(deployment).await.unwrap();
    log.hub("before");
    assert_eq!(logs.read(deployment, 0).len(), 1);
    let mut follower = logs.follow(deployment, 1);

    still.store(true, Ordering::SeqCst);
    let began = Instant::now();
    for n in 0..50 {
        log.hub(&format!("line {n}"));
    }
    let took = began.elapsed();
    assert!(
        took < Duration::from_secs(3),
        "fifty lines took {took:?}: each one waited on the directory"
    );
    // A reader is answered within the limit of one call, with nothing.
    let began = Instant::now();
    assert!(logs.read(deployment, 0).is_empty());
    assert!(logs.tail(deployment, 3).is_empty());
    assert!(
        logs.read_page(deployment, 0, 1024).await.is_err(),
        "a page that was not read is an error, never the end of the log"
    );
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "{:?}",
        began.elapsed()
    );

    still.store(false, Ordering::SeqCst);
    // The file holds what was written before; the lines of the time the
    // directory stood still went to nobody's file.
    let began = Instant::now();
    while logs.read(deployment, 0).is_empty() {
        assert!(began.elapsed() < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(logs.read(deployment, 0).len(), 1);
    drop(follower.next());
}
