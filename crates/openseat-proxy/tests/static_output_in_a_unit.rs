//! The output of a script or a document, served by a Hub that runs in its
//! packaged unit. That unit has `RestrictSUIDSGID=yes`, under which systemd
//! answers `openat2` with ENOSYS.
//!
//! One test in a program of its own: the threads that read the data
//! directory belong to the process, and all of them must have the filter.

mod common;
#[path = "../../openseat-shim/tests/support/no_openat2.rs"]
mod no_openat2;

use common::*;
use openseat_proxy::ProxyConfig;
use openseat_types::ports::{OutputDir, StaticContent};

const REPORT: &str = "report.apps.example.com";

#[test]
fn an_output_is_served_where_the_system_has_no_openat2() {
    // Before the first thread of the runtime and of the data directory.
    no_openat2::install();
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
        .block_on(served());
}

async fn served() {
    let dir = tempfile::tempdir().unwrap();
    let slots = StubSlots::always(&dir.path().join("nobody"));
    let hub = serve(slots, ProxyConfig::new(DOMAIN), true, dir).await;
    let space = hub.resolver.add("report");
    let top = hub.dir.path().join("outputs").join("o1");
    std::fs::create_dir_all(top.join("site_libs")).unwrap();
    std::fs::write(top.join("report.html"), "<p>the report</p>").unwrap();
    std::fs::write(top.join("site_libs/app.js"), "let x = 1;").unwrap();
    std::fs::write(hub.dir.path().join("outputs/secret.txt"), "secret").unwrap();
    std::os::unix::fs::symlink("../secret.txt", top.join("link.txt")).unwrap();
    hub.outputs.set(
        space,
        StaticContent::Output(OutputDir {
            path: top,
            index_file: "report.html".into(),
            generation: "o1".into(),
        }),
    );
    let (_, session) = hub.access.signed_in("alice", space);
    let cookie = format!("__Host-openseat_content={session}");
    for (target, status, text) in [
        ("/", 200, "<p>the report</p>"),
        ("/report.html", 200, "<p>the report</p>"),
        ("/site_libs/app.js", 200, "let x = 1;"),
        ("/site_libs", 307, ""),
        ("/link.txt", 404, "no such page"),
        ("/none.txt", 404, "no such page"),
    ] {
        let reply = get(REPORT, target).cookie(&cookie).send(hub.addr).await;
        assert_eq!(reply.status, status, "{target}: {}", reply.text());
        assert!(reply.text().contains(text), "{target}: {}", reply.text());
    }
}
