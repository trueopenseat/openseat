//! The output of a space while the data directory does not answer
//! (stage 5, C74): `503` within the limit of one guarded call, and never
//! a request that waits on the directory.
//!
//! This is a program of its own because it replaces the pool of guarded
//! threads of the whole process.

mod common;

use common::*;
use openseat_proxy::ProxyConfig;
use openseat_types::ports::{OutputDir, StaticContent};
use openseat_types::shared::{self, Guarded};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const REPORT: &str = "report.apps.example.com";
const CONTENT: &str = "__Host-openseat_content";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_output_is_503_while_the_data_directory_does_not_answer_and_served_again_after() {
    // A pool with a short limit whose calls stand still while `still`
    // is set, as calls on a mount that does not answer do.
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
    let slots = StubSlots::always(&dir.path().join("nobody"));
    let hub = serve(slots, ProxyConfig::new(DOMAIN), true, dir).await;
    let space = hub.resolver.add("report");
    let top = hub.dir.path().join("outputs").join("o1");
    std::fs::create_dir_all(&top).unwrap();
    std::fs::write(top.join("index.html"), "<p>the report</p>").unwrap();
    hub.outputs.set(
        space,
        StaticContent::Output(OutputDir {
            path: top,
            index_file: "index.html".into(),
            generation: "o1".into(),
        }),
    );
    let (_, session) = hub.access.signed_in("alice", space);
    let cookie = format!("{CONTENT}={session}");
    let ask = || async { get(REPORT, "/").cookie(&cookie).send(hub.addr).await };

    let reply = ask().await;
    assert_eq!(reply.status, 200, "{}", reply.text());

    still.store(true, Ordering::SeqCst);
    let began = Instant::now();
    let reply = ask().await;
    let took = began.elapsed();
    assert_eq!(reply.status, 503, "{}", reply.text());
    assert!(
        took < Duration::from_secs(3),
        "the answer came after {took:?}: the request waited on the directory"
    );
    assert!(
        reply.header("retry-after").is_some(),
        "a client is told when to come back"
    );
    assert!(
        !reply.text().contains("the report"),
        "nothing of the output is in the answer"
    );

    // The proxy itself still answers: a request that needs no file of
    // the data directory is not held by the one that did.
    let other = get(REPORT, "/").send(hub.addr).await;
    assert_ne!(other.status, 503, "{}", other.text());

    still.store(false, Ordering::SeqCst);
    let mut reply = ask().await;
    for _ in 0..50 {
        if reply.status == 200 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        reply = ask().await;
    }
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert!(reply.text().contains("the report"));
}
