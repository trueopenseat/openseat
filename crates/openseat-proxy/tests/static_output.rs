//! The output of a script or a document, served as files: which file a
//! path gets, with which headers, to whom, and what a hostile path or a
//! hostile tree gets instead.

mod common;

use common::*;
use openseat_proxy::ProxyConfig;
use openseat_types::id::SpaceId;
use openseat_types::ports::{OutputDir, StaticContent};
use std::path::{Path, PathBuf};

const REPORT: &str = "report.apps.example.com";
const CONTENT: &str = "__Host-openseat_content";

/// A file outside every output, which no request may ever be answered
/// with.
const SECRET: &str = "the secret of another space";

struct Site {
    hub: Hub,
    space: SpaceId,
    /// The output tree.
    top: PathBuf,
    /// The cookie of a user who may open the space.
    cookie: String,
}

fn write(top: &Path, name: &str, text: &str) {
    let path = top.join(name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// A document space `report` with a small output, an instance socket
/// that nothing listens on, and one user who may open it.
async fn site() -> Site {
    let dir = tempfile::tempdir().unwrap();
    let slots = StubSlots::always(&dir.path().join("nobody"));
    let hub = serve(slots, ProxyConfig::new(DOMAIN), true, dir).await;
    let space = hub.resolver.add("report");
    let top = hub.dir.path().join("outputs").join("o1");
    write(&top, "report.html", "<p>the report</p>");
    write(&top, "index.html", "<p>not the index</p>");
    write(&top, "site_libs/app.js", "let x = 1;");
    write(&top, "site_libs/style.css", "p{}");
    write(&top, "chapters/index.html", "<p>chapters</p>");
    write(&top, "data/report.html", "<p>data front</p>");
    write(&top, "data/index.html", "<p>data index</p>");
    write(&top, "data/table.csv", "a,b\n1,2\n");
    write(&top, "figures/plot.png", "PNG");
    write(&top, "my report.html", "<p>spaced</p>");
    write(&top, "raw", "<script>alert(1)</script>");
    // Beside the tree, where a path that leaves it would land.
    write(hub.dir.path(), "outputs/secret.txt", SECRET);
    write(hub.dir.path(), "outputs/o2/index.html", SECRET);
    hub.outputs.set(
        space,
        StaticContent::Output(OutputDir {
            path: top.clone(),
            index_file: "report.html".into(),
            generation: "o1".into(),
        }),
    );
    let (_, session) = hub.access.signed_in("alice", space);
    Site {
        cookie: format!("{CONTENT}={session}"),
        hub,
        space,
        top,
    }
}

impl Site {
    async fn get(&self, target: &str) -> Reply {
        get(REPORT, target)
            .cookie(&self.cookie)
            .send(self.hub.addr)
            .await
    }
}

#[tokio::test]
async fn a_file_is_served_with_its_type_and_the_headers_of_an_output() {
    let site = site().await;
    let reply = site.get("/site_libs/app.js").await;
    assert_eq!(reply.status, 200);
    assert_eq!(reply.text(), "let x = 1;");
    assert_eq!(
        reply.header("content-type"),
        Some("text/javascript; charset=utf-8")
    );
    assert_eq!(reply.header("content-length"), Some("10"));
    assert_eq!(reply.header("x-content-type-options"), Some("nosniff"));
    assert_eq!(reply.header("cache-control"), Some("private, no-cache"));
    assert_eq!(reply.header("accept-ranges"), Some("none"));
    let tag = reply.header("etag").unwrap();
    assert!(tag.starts_with('"') && tag.ends_with('"'), "{tag}");
    // The tag says nothing about where the output is kept.
    assert!(!tag.contains("o1"));
    assert!(reply.header("x-openseat-request-id").is_some());
    // Nothing was asked of an instance, and no slot was taken.
    assert_eq!(site.hub.slots.held(), 0);

    for (target, kind, text) in [
        ("/site_libs/style.css", "text/css; charset=utf-8", "p{}"),
        ("/data/table.csv", "text/csv; charset=utf-8", "a,b\n1,2\n"),
        ("/figures/plot.png", "image/png", "PNG"),
        (
            "/my%20report.html",
            "text/html; charset=utf-8",
            "<p>spaced</p>",
        ),
        // The query is the page's own business.
        (
            "/site_libs/app.js?v=3",
            "text/javascript; charset=utf-8",
            "let x = 1;",
        ),
    ] {
        let reply = site.get(target).await;
        assert_eq!(reply.status, 200, "{target}");
        assert_eq!(reply.header("content-type"), Some(kind), "{target}");
        assert_eq!(reply.text(), text, "{target}");
    }
    // A file without a known extension is never guessed to be a page.
    let raw = site.get("/raw").await;
    assert_eq!(raw.status, 200);
    assert_eq!(raw.header("content-type"), Some("application/octet-stream"));
    assert_eq!(raw.header("x-content-type-options"), Some("nosniff"));
}

#[tokio::test]
async fn a_directory_path_serves_the_index() {
    let site = site().await;
    // At the top: the file the output names, not `index.html`.
    let top = site.get("/").await;
    assert_eq!(top.status, 200);
    assert_eq!(top.text(), "<p>the report</p>");
    assert_eq!(top.header("content-type"), Some("text/html; charset=utf-8"));
    // Below: a file of that name if the directory has one,
    assert_eq!(site.get("/data/").await.text(), "<p>data front</p>");
    // else `index.html`.
    assert_eq!(site.get("/chapters/").await.text(), "<p>chapters</p>");
    // A directory without either has no page.
    assert_eq!(site.get("/figures/").await.status, 404);

    // Without the slash the browser is sent to the directory, so that the
    // page's relative links work.
    let bare = site.get("/chapters?x=1").await;
    assert_eq!(bare.status, 307);
    assert_eq!(bare.header("location"), Some("/chapters/?x=1"));
    assert_eq!(bare.header("cache-control"), Some("private, no-cache"));
    // A file path with a slash names no directory.
    assert_eq!(site.get("/report.html/").await.status, 404);
    assert_eq!(site.get("/report.html/x").await.status, 404);
}

#[tokio::test]
async fn an_unknown_path_gets_the_hubs_page() {
    let site = site().await;
    let reply = get(REPORT, "/nothing.html")
        .cookie(&site.cookie)
        .browser()
        .send(site.hub.addr)
        .await;
    assert_eq!(reply.status, 404);
    assert!(
        reply
            .header("content-type")
            .unwrap()
            .starts_with("text/html")
    );
    assert!(reply.text().contains("no such page"), "{}", reply.text());
    assert_eq!(reply.header("x-content-type-options"), Some("nosniff"));
    // The Hub's own page is not kept by any cache.
    assert_eq!(reply.header("cache-control"), Some("no-store"));
    // To a program, JSON.
    let reply = site.get("/nothing.html").await;
    assert_eq!(reply.status, 404);
    assert_eq!(reply.json()["code"], "request.not_found");
}

#[tokio::test]
async fn a_conditional_request_gets_304_and_a_new_output_does_not() {
    let site = site().await;
    let first = site.get("/").await;
    let tag = first.header("etag").unwrap().to_owned();
    // The same file under its own name is another address with another tag.
    let named = site.get("/report.html").await;
    assert_eq!(named.header("etag"), Some(tag.as_str()));
    assert_ne!(
        site.get("/index.html").await.header("etag"),
        Some(tag.as_str())
    );

    let again = get(REPORT, "/")
        .cookie(&site.cookie)
        .header("If-None-Match", &tag)
        .send(site.hub.addr)
        .await;
    assert_eq!(again.status, 304);
    assert!(again.body.is_empty());
    assert_eq!(again.header("etag"), Some(tag.as_str()));
    assert_eq!(again.header("cache-control"), Some("private, no-cache"));
    assert_eq!(again.header("x-content-type-options"), Some("nosniff"));
    // A list, and the weak form a cache may send back.
    let weak = get(REPORT, "/")
        .cookie(&site.cookie)
        .header("If-None-Match", &format!("\"other\", W/{tag}"))
        .send(site.hub.addr)
        .await;
    assert_eq!(weak.status, 304);
    let other = get(REPORT, "/")
        .cookie(&site.cookie)
        .header("If-None-Match", "\"other\"")
        .send(site.hub.addr)
        .await;
    assert_eq!(other.status, 200);

    // A new output with a page of the same size: the old tag is no match.
    let next = site.hub.dir.path().join("outputs").join("o3");
    write(&next, "report.html", "<p>THE REPORT</p>");
    site.hub.outputs.set(
        site.space,
        StaticContent::Output(OutputDir {
            path: next,
            index_file: "report.html".into(),
            generation: "o3".into(),
        }),
    );
    let fresh = get(REPORT, "/")
        .cookie(&site.cookie)
        .header("If-None-Match", &tag)
        .send(site.hub.addr)
        .await;
    assert_eq!(fresh.status, 200);
    assert_eq!(fresh.text(), "<p>THE REPORT</p>");
    assert_ne!(fresh.header("etag"), Some(tag.as_str()));
}

#[tokio::test]
async fn access_is_checked_before_anything_is_said_about_a_file() {
    let site = site().await;
    let tag = site.get("/").await.header("etag").unwrap().to_owned();

    // A user who is signed in and may not open the space.
    let mallory = openseat_types::id::UserId::new();
    let session = site.hub.access.session_for(mallory, "mallory", site.space);
    let cookie = format!("{CONTENT}={session}");
    for target in ["/", "/report.html", "/nothing.html", "/chapters"] {
        let reply = get(REPORT, target)
            .cookie(&cookie)
            .send(site.hub.addr)
            .await;
        assert_eq!(reply.status, 403, "{target}");
        assert!(reply.header("etag").is_none());
        assert!(!reply.text().contains("the report"));
    }
    // A dot segment is refused before anything, for everyone alike: the
    // answer says nothing about the space or its files.
    let dotted = get(REPORT, "/%2e%2e/x")
        .cookie(&cookie)
        .send(site.hub.addr)
        .await;
    assert_eq!(dotted.status, 400);
    assert!(dotted.header("etag").is_none());
    // Also with a tag that matches: no `304` tells them the file is there.
    let conditional = get(REPORT, "/")
        .cookie(&cookie)
        .header("If-None-Match", &tag)
        .send(site.hub.addr)
        .await;
    assert_eq!(conditional.status, 403);

    // Nobody at all: a program is asked for a token, a browser is sent to
    // sign in. Neither learns whether the file exists.
    let anonymous = get(REPORT, "/report.html")
        .header("If-None-Match", &tag)
        .send(site.hub.addr)
        .await;
    assert_eq!(anonymous.status, 401);
    let browser = get(REPORT, "/report.html")
        .browser()
        .send(site.hub.addr)
        .await;
    assert_eq!(browser.status, 302);
    let missing = get(REPORT, "/nothing.html")
        .browser()
        .send(site.hub.addr)
        .await;
    assert_eq!(missing.status, 302);

    // A token of a user who may open it works as it does for an application.
    let alice = openseat_types::id::UserId::new();
    site.hub
        .access
        .grants
        .lock()
        .unwrap()
        .insert((alice, site.space));
    let token = site.hub.access.token_for(alice, "alice");
    let with_token = get(REPORT, "/")
        .header("Authorization", &format!("Bearer {token}"))
        .send(site.hub.addr)
        .await;
    assert_eq!(with_token.status, 200);
    assert_eq!(with_token.text(), "<p>the report</p>");
}

#[tokio::test]
async fn a_public_space_may_be_kept_by_a_shared_cache_that_asks() {
    let site = site().await;
    site.hub.access.public.lock().unwrap().insert(site.space);
    let anonymous = get(REPORT, "/").send(site.hub.addr).await;
    assert_eq!(anonymous.status, 200);
    assert_eq!(anonymous.header("cache-control"), Some("no-cache"));
    // The same answer to someone who is signed in.
    let signed_in = site.get("/").await;
    assert_eq!(signed_in.header("cache-control"), Some("no-cache"));
    assert_eq!(signed_in.header("etag"), anonymous.header("etag"));
}

#[tokio::test]
async fn only_get_and_head_are_answered() {
    let site = site().await;
    let head = call("HEAD", REPORT, "/report.html")
        .cookie(&site.cookie)
        .send(site.hub.addr)
        .await;
    assert_eq!(head.status, 200);
    assert!(head.body.is_empty());
    assert_eq!(head.header("content-length"), Some("17"));
    assert_eq!(
        head.header("content-type"),
        Some("text/html; charset=utf-8")
    );
    assert!(head.header("etag").is_some());

    for method in ["POST", "PUT", "DELETE", "PATCH"] {
        let reply = call(method, REPORT, "/report.html")
            .cookie(&site.cookie)
            .header("Origin", &format!("https://{REPORT}"))
            .body(b"x")
            .send(site.hub.addr)
            .await;
        assert_eq!(reply.status, 405, "{method}");
        assert_eq!(reply.header("allow"), Some("GET, HEAD"));
        assert!(!reply.text().contains("the report"));
    }
    // A request of another site's page is refused before that.
    let cross = call("POST", REPORT, "/report.html")
        .cookie(&site.cookie)
        .header("Origin", "https://evil.example")
        .body(b"x")
        .send(site.hub.addr)
        .await;
    assert_eq!(cross.status, 403);
}

#[tokio::test]
async fn a_path_that_would_leave_the_tree_never_gets_a_file() {
    let site = site().await;
    let malformed = [
        "/../secret.txt",
        "/../../etc/passwd",
        "/..",
        "/site_libs/../../secret.txt",
        "/site_libs/../report.html",
        "/./report.html",
        "/%2e%2e/secret.txt",
        "/%2e%2e/%2e%2e/etc/passwd",
        "/%2E%2E/secret.txt",
        "/.%2e/secret.txt",
        "/%2e./secret.txt",
        "/site_libs/%2e%2e/%2e%2e/secret.txt",
        "/..%2fsecret.txt",
        "/..%2Fsecret.txt",
        "/site_libs%2fapp.js",
        "/..%5csecret.txt",
        "/site_libs%5Capp.js",
        "/report.html%00",
        "/%00",
        "/report.html%",
        "/report%2",
        "/%zz",
        "/%ff",
        "/%c0%ae%c0%ae/secret.txt",
        "/%252e%252e/secret.txt",
    ];
    for target in malformed {
        let raw = send_raw(
            site.hub.addr,
            format!(
                "GET {target} HTTP/1.1\r\nHost: {REPORT}\r\nCookie: {}\r\nConnection: close\r\n\r\n",
                site.cookie
            )
            .as_bytes(),
        )
        .await;
        let reply = parse_reply(&raw);
        assert_eq!(reply.status, 400, "{target}");
        assert!(!reply.text().contains(SECRET), "{target}");
        assert!(!reply.text().contains("root:"), "{target}");
    }
    let not_found = [
        "//etc/passwd",
        "/site_libs//app.js",
        "/..%252fsecret.txt",
        "/etc/passwd",
        "/secret.txt",
        "/o2/index.html",
        "/report.html%0a",
        "/.../secret.txt",
    ];
    for target in not_found {
        let reply = site.get(target).await;
        assert_eq!(reply.status, 404, "{target}");
        assert!(!reply.text().contains(SECRET), "{target}");
    }
    // An absolute path of the host is only ever a name in the tree.
    let top = site.top.to_str().unwrap();
    assert_eq!(site.get(&format!("{top}/report.html")).await.status, 404);
}

#[cfg(unix)]
#[tokio::test]
async fn links_and_special_files_in_a_tree_are_never_followed() {
    // The hand-over check keeps these out of an output. The proxy does
    // not rely on it.
    let site = site().await;
    let outside = site.hub.dir.path().join("outputs/secret.txt");
    std::os::unix::fs::symlink(&outside, site.top.join("link.txt")).unwrap();
    std::os::unix::fs::symlink("../secret.txt", site.top.join("relative.txt")).unwrap();
    std::os::unix::fs::symlink("/etc/passwd", site.top.join("passwd")).unwrap();
    std::os::unix::fs::symlink("report.html", site.top.join("inside.html")).unwrap();
    std::os::unix::fs::symlink(
        site.hub.dir.path().join("outputs/o2"),
        site.top.join("other"),
    )
    .unwrap();
    std::os::unix::fs::symlink("..", site.top.join("up")).unwrap();
    rustix::fs::mknodat(
        rustix::fs::CWD,
        site.top.join("pipe"),
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::from_raw_mode(0o644),
        0,
    )
    .unwrap();
    for target in [
        "/link.txt",
        "/relative.txt",
        "/passwd",
        // Not even a link that stays inside.
        "/inside.html",
        "/other/index.html",
        "/other/",
        "/up/secret.txt",
        "/up/o1/report.html",
        // A named pipe: the request must not wait for a writer.
        "/pipe",
    ] {
        let reply = tokio::time::timeout(std::time::Duration::from_secs(10), site.get(target))
            .await
            .unwrap_or_else(|_| panic!("{target} was not answered"));
        assert_eq!(reply.status, 404, "{target}");
        assert!(!reply.text().contains(SECRET), "{target}");
        assert!(!reply.text().contains("root:"), "{target}");
    }
    // A top directory that is itself a link is not an output.
    let linked = site.hub.dir.path().join("outputs/linked");
    std::os::unix::fs::symlink(&site.top, &linked).unwrap();
    site.hub.outputs.set(
        site.space,
        StaticContent::Output(OutputDir {
            path: linked,
            index_file: "report.html".into(),
            generation: "o9".into(),
        }),
    );
    assert_eq!(site.get("/").await.status, 404);
    // Nor is an index name that is a path.
    site.hub.outputs.set(
        site.space,
        StaticContent::Output(OutputDir {
            path: site.top.clone(),
            index_file: "../secret.txt".into(),
            generation: "o9".into(),
        }),
    );
    let reply = site.get("/").await;
    assert_eq!(reply.status, 404);
    assert!(!reply.text().contains(SECRET));
}

#[tokio::test]
async fn a_large_file_arrives_whole() {
    let site = site().await;
    let mut big = Vec::with_capacity(300_000);
    for n in 0..300_000u32 {
        big.push((n % 251) as u8);
    }
    std::fs::write(site.top.join("big.bin"), &big).unwrap();
    let reply = site.get("/big.bin").await;
    assert_eq!(reply.status, 200);
    assert_eq!(reply.header("content-length"), Some("300000"));
    assert_eq!(reply.body, big);
}

#[tokio::test]
async fn a_job_without_output_has_a_page_that_says_so() {
    let site = site().await;
    site.hub.outputs.set(site.space, StaticContent::NoOutput);
    let reply = get(REPORT, "/")
        .cookie(&site.cookie)
        .browser()
        .send(site.hub.addr)
        .await;
    assert_eq!(reply.status, 404);
    assert!(reply.text().contains("no output yet"), "{}", reply.text());
    assert_eq!(site.hub.slots.held(), 0);
    // Whoever may not open the space is not told even that.
    let anonymous = get(REPORT, "/").send(site.hub.addr).await;
    assert_eq!(anonymous.status, 401);
}

#[tokio::test]
async fn the_reserved_path_stays_the_hubs() {
    let site = site().await;
    write(&site.top, ".openseat/callback", "planted");
    write(&site.top, ".openseat/x.html", "planted");
    for target in ["/.openseat/callback", "/.openseat/x.html"] {
        let reply = site.get(target).await;
        assert!(!reply.text().contains("planted"), "{target}");
        assert_ne!(reply.status, 200, "{target}");
    }
}

#[tokio::test]
async fn a_service_is_still_forwarded_to_its_instance() {
    let (hub, upstream) = hub().await;
    let space = hub.resolver.add("sales");
    let (_, session) = hub.access.signed_in("alice", space);
    let reply = get("sales.apps.example.com", "/report")
        .cookie(&format!("{CONTENT}={session}"))
        .send(hub.addr)
        .await;
    assert_eq!(reply.status, 200);
    assert_eq!(upstream.seen().len(), 1);
}

#[tokio::test]
async fn under_a_path_prefix_a_directory_redirect_keeps_the_prefix() {
    const HUB: &str = "hub.example.com";
    let dir = tempfile::tempdir().unwrap();
    let slots = StubSlots::always(&dir.path().join("nobody"));
    let hub = serve(slots, ProxyConfig::same_origin(HUB), true, dir).await;
    let space = hub.resolver.add("report");
    hub.access.public.lock().unwrap().insert(space);
    let top = hub.dir.path().join("o1");
    write(&top, "index.html", "<p>front</p>");
    write(&top, "chapters/index.html", "<p>chapters</p>");
    hub.outputs.set(
        space,
        StaticContent::Output(OutputDir {
            path: top,
            index_file: "index.html".into(),
            generation: "o1".into(),
        }),
    );
    let front = get(HUB, "/s/report/").send(hub.addr).await;
    assert_eq!(front.status, 200);
    assert_eq!(front.text(), "<p>front</p>");
    let bare = get(HUB, "/s/report/chapters").send(hub.addr).await;
    assert_eq!(bare.status, 307);
    assert_eq!(bare.header("location"), Some("/s/report/chapters/"));
    let page = get(HUB, "/s/report/chapters/").send(hub.addr).await;
    assert_eq!(page.text(), "<p>chapters</p>");
    assert_eq!(
        get(HUB, "/s/report/%2e%2e/%2e%2e/etc/passwd")
            .send(hub.addr)
            .await
            .status,
        400
    );
}

#[tokio::test]
async fn in_host_mode_the_output_and_its_files_are_served_under_the_prefix_of_each_address() {
    const HOST: &str = "apps.example-apps.com";
    let dir = tempfile::tempdir().unwrap();
    let slots = StubSlots::always(&dir.path().join("nobody"));
    let hub = serve(slots, ProxyConfig::host_mode(HOST), true, dir).await;
    let space = hub.resolver.add("report");
    hub.resolver.alias("report", "weekly");
    hub.access.public.lock().unwrap().insert(space);
    let top = hub.dir.path().join("o1");
    write(
        &top,
        "report.html",
        "<script src=\"site_libs/app.js\"></script>",
    );
    write(&top, "site_libs/app.js", "let x = 1;");
    write(&top, "chapters/index.html", "<p>chapters</p>");
    hub.outputs.set(
        space,
        StaticContent::Output(OutputDir {
            path: top,
            index_file: "report.html".into(),
            generation: "o1".into(),
        }),
    );
    for prefix in ["/s/report", "/weekly"] {
        // The bare prefix redirects, so that the page's relative
        // addresses resolve beneath it.
        let bare = get(HOST, prefix).send(hub.addr).await;
        assert_eq!(bare.status, 308, "{prefix}");
        assert_eq!(bare.header("location"), Some(format!("{prefix}/").as_str()));
        let front = get(HOST, &format!("{prefix}/")).send(hub.addr).await;
        assert_eq!(front.status, 200, "{prefix}");
        assert!(front.text().contains("site_libs/app.js"));
        let file = get(HOST, &format!("{prefix}/site_libs/app.js"))
            .send(hub.addr)
            .await;
        assert_eq!(file.status, 200, "{prefix}");
        assert_eq!(file.text(), "let x = 1;");
        let dir = get(HOST, &format!("{prefix}/chapters"))
            .send(hub.addr)
            .await;
        assert_eq!(dir.status, 307);
        assert_eq!(
            dir.header("location"),
            Some(format!("{prefix}/chapters/").as_str())
        );
        // A path that would leave the output never reaches a file.
        let escape = get(HOST, &format!("{prefix}/%2e%2e/%2e%2e/etc/passwd"))
            .send(hub.addr)
            .await;
        assert_eq!(escape.status, 400, "{prefix}");
    }
    // The file of one address is not at the other form of path.
    assert_eq!(
        get(HOST, "/report/site_libs/app.js")
            .send(hub.addr)
            .await
            .status,
        404
    );
}
