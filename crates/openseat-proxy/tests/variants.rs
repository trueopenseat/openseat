//! The output of a variant of a document (stage 3d, C17 and C29), served
//! under `/.openseat/variants/<name>/` of each address of its space: after
//! the same origin and access checks as the space, from the variant's own
//! output only, and never forwarded to an instance.

mod common;

use common::*;
use openseat_proxy::ProxyConfig;
use openseat_types::id::{SpaceId, UserId};
use openseat_types::ports::{OutputDir, StaticContent};
use std::path::{Path, PathBuf};

const REPORT: &str = "report.apps.example.com";
const CONTENT: &str = "__Host-openseat_content";

/// What no request may ever be answered with.
const SECRET: &str = "the secret beside the outputs";

fn write(top: &Path, name: &str, text: &str) {
    let path = top.join(name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn output(top: &Path, generation: &str) -> StaticContent {
    StaticContent::Output(OutputDir {
        path: top.to_path_buf(),
        index_file: "index.html".into(),
        generation: generation.into(),
    })
}

/// The document space `report`: the default writes `DEFAULT`, the
/// variant `apac` writes `APAC` with a file of its own, and `emea` is in
/// the settings with no output yet. One user may open the space.
struct Site {
    hub: Hub,
    space: SpaceId,
    apac: PathBuf,
    cookie: String,
}

async fn site_with(config: ProxyConfig) -> Site {
    let dir = tempfile::tempdir().unwrap();
    let slots = StubSlots::always(&dir.path().join("nobody"));
    let hub = serve(slots, config, true, dir).await;
    let space = hub.resolver.add("report");
    let outputs = hub.dir.path().join("outputs");
    let default = outputs.join("o1");
    write(&default, "index.html", "<p>DEFAULT</p>");
    write(&default, "site_libs/app.js", "let which = 'default';");
    let apac = outputs.join("o2");
    write(
        &apac,
        "index.html",
        "<script src=\"site_libs/app.js\"></script><p>APAC</p>",
    );
    write(&apac, "site_libs/app.js", "let which = 'apac';");
    write(&apac, "chapters/index.html", "<p>APAC chapters</p>");
    write(&outputs, "secret.txt", SECRET);
    hub.outputs.set(space, output(&default, "o1"));
    hub.outputs.set_variant(space, "apac", output(&apac, "o2"));
    hub.outputs
        .set_variant(space, "emea", StaticContent::NoOutput);
    let (_, session) = hub.access.signed_in("alice", space);
    Site {
        cookie: format!("{CONTENT}={session}"),
        hub,
        space,
        apac,
    }
}

async fn site() -> Site {
    site_with(ProxyConfig::new(DOMAIN)).await
}

impl Site {
    async fn get(&self, target: &str) -> Reply {
        get(REPORT, target)
            .cookie(&self.cookie)
            .send(self.hub.addr)
            .await
    }

    fn asked(&self) -> Vec<String> {
        self.hub.outputs.asked.lock().unwrap().clone()
    }
}

#[tokio::test]
async fn a_variant_serves_its_own_output_beside_the_default() {
    let site = site().await;
    let page = site.get("/.openseat/variants/apac/").await;
    assert_eq!(page.status, 200);
    assert!(page.text().contains("APAC"), "{}", page.text());
    assert_eq!(
        page.header("content-type"),
        Some("text/html; charset=utf-8")
    );
    assert_eq!(page.header("x-content-type-options"), Some("nosniff"));
    assert_eq!(page.header("cache-control"), Some("private, no-cache"));
    // Its relative addresses resolve beneath it, to its own files.
    let file = site.get("/.openseat/variants/apac/site_libs/app.js").await;
    assert_eq!(file.status, 200);
    assert_eq!(file.text(), "let which = 'apac';");
    assert_eq!(
        file.header("content-type"),
        Some("text/javascript; charset=utf-8")
    );
    // The space's own address still serves the default.
    let default = site.get("/").await;
    assert_eq!(default.text(), "<p>DEFAULT</p>");
    assert_eq!(
        site.get("/site_libs/app.js").await.text(),
        "let which = 'default';"
    );
    // One output's page is never taken for the other's: the tags differ.
    let default_file = site.get("/site_libs/app.js").await;
    assert_ne!(default_file.header("etag"), file.header("etag"));
    let again = get(REPORT, "/.openseat/variants/apac/site_libs/app.js")
        .cookie(&site.cookie)
        .header("If-None-Match", default_file.header("etag").unwrap())
        .send(site.hub.addr)
        .await;
    assert_eq!(again.status, 200);
    // Nothing was asked of an instance.
    assert_eq!(site.hub.slots.held(), 0);
}

#[tokio::test]
async fn the_address_without_its_slash_redirects_to_it() {
    let site = site().await;
    let bare = site.get("/.openseat/variants/apac?x=1").await;
    assert_eq!(bare.status, 307);
    assert_eq!(
        bare.header("location"),
        Some("/.openseat/variants/apac/?x=1")
    );
    assert_eq!(bare.header("cache-control"), Some("private, no-cache"));
    // A directory of the variant's output, as for the default.
    let dir = site.get("/.openseat/variants/apac/chapters").await;
    assert_eq!(dir.status, 307);
    assert_eq!(
        dir.header("location"),
        Some("/.openseat/variants/apac/chapters/")
    );
    assert_eq!(
        site.get("/.openseat/variants/apac/chapters/").await.text(),
        "<p>APAC chapters</p>"
    );
    // A variant without output yet redirects too; a name that is none
    // does not.
    assert_eq!(site.get("/.openseat/variants/emea").await.status, 307);
    assert_eq!(site.get("/.openseat/variants/nope").await.status, 404);
}

#[tokio::test]
async fn a_variant_without_output_has_the_page_that_says_so() {
    let site = site().await;
    let reply = get(REPORT, "/.openseat/variants/emea/")
        .cookie(&site.cookie)
        .browser()
        .send(site.hub.addr)
        .await;
    assert_eq!(reply.status, 404);
    assert!(reply.text().contains("no output yet"), "{}", reply.text());
    assert!(reply.text().contains("emea"), "{}", reply.text());
    assert_eq!(reply.header("cache-control"), Some("no-store"));
    let json = site.get("/.openseat/variants/emea/").await;
    assert_eq!(json.json()["code"], "request.not_found");
}

#[tokio::test]
async fn a_name_that_is_no_variant_is_not_found_and_never_looked_up() {
    let site = site().await;
    let long = format!("/.openseat/variants/{}/", "a".repeat(41));
    let malformed = [
        "/.openseat/variants",
        "/.openseat/variants/",
        "/.openseat/variants//",
        "/.openseat/variants//index.html",
        "/.openseat/variants/..",
        "/.openseat/variants/../",
        "/.openseat/variants/../index.html",
        "/.openseat/variants/./",
        "/.openseat/variants/%2e%2e/",
        "/.openseat/variants/ap%2Fac/",
        "/.openseat/variants/%61pac/",
        "/.openseat/variants/APAC/",
        "/.openseat/variants/a--b/",
        "/.openseat/variants/apac-/",
        "/.openseat/variants/1apac/",
        "/.openseat/variants/ap.ac/",
        "/.openseat/variants/ap%00ac/",
        long.as_str(),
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
        // A dot segment is refused before anything else (`400`).
        assert!(matches!(reply.status, 400 | 404), "{target}");
        assert!(!reply.text().contains("APAC"), "{target}");
        assert!(!reply.text().contains("DEFAULT"), "{target}");
    }
    assert!(site.asked().is_empty(), "{:?}", site.asked());
    // A valid name that the space does not have is looked up, and is not
    // found either.
    assert_eq!(site.get("/.openseat/variants/amer/").await.status, 404);
    assert_eq!(site.asked(), ["amer"]);
    // An escaped spelling of the prefix is the Hub's reserved path, never
    // the default's output tree nor an instance.
    let default = site.hub.dir.path().join("outputs/o1");
    write(&default, ".openseat/variants/apac/index.html", "planted");
    for target in [
        "/%2eopenseat/variants/apac/",
        "/%2Eopenseat/variants/apac/index.html",
        "/.openseat%2fvariants/apac/",
    ] {
        let reply = site.get(target).await;
        assert_eq!(reply.status, 404, "{target}");
        assert!(!reply.text().contains("planted"), "{target}");
    }
}

#[tokio::test]
async fn a_path_inside_a_variant_cannot_leave_its_output() {
    let site = site().await;
    for target in [
        "/.openseat/variants/apac/../index.html",
        "/.openseat/variants/apac/../../secret.txt",
        "/.openseat/variants/apac/%2e%2e/secret.txt",
        "/.openseat/variants/apac/%2e%2e/o1/index.html",
        "/.openseat/variants/apac/..%2fsecret.txt",
        "/.openseat/variants/apac/site_libs%2fapp.js",
        "/.openseat/variants/apac/%00",
        "/.openseat/variants/apac/%252e%252e/secret.txt",
    ] {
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
        assert!(!reply.text().contains("DEFAULT"), "{target}");
    }
    for target in [
        "/.openseat/variants/apac//secret.txt",
        "/.openseat/variants/apac/secret.txt",
        "/.openseat/variants/apac/o1/index.html",
    ] {
        let reply = site.get(target).await;
        assert_eq!(reply.status, 404, "{target}");
        assert!(!reply.text().contains(SECRET), "{target}");
    }
    // A link in the variant's tree is not followed, and a directory
    // without an index is not listed.
    std::os::unix::fs::symlink(
        site.hub.dir.path().join("outputs/secret.txt"),
        site.apac.join("link.txt"),
    )
    .unwrap();
    std::fs::create_dir_all(site.apac.join("empty")).unwrap();
    write(&site.apac, "data/table.csv", "a,b\n");
    for target in [
        "/.openseat/variants/apac/link.txt",
        "/.openseat/variants/apac/empty/",
        "/.openseat/variants/apac/data/",
    ] {
        let reply = site.get(target).await;
        assert_eq!(reply.status, 404, "{target}");
        assert!(!reply.text().contains(SECRET), "{target}");
        assert!(!reply.text().contains("table.csv"), "{target}");
    }
}

#[tokio::test]
async fn access_is_checked_first_with_the_rules_of_the_space() {
    let site = site().await;
    // A user who is signed in and may not open the space gets the same
    // refusal at every address, whether the variant exists or not.
    let mallory = UserId::new();
    let session = site.hub.access.session_for(mallory, "mallory", site.space);
    let cookie = format!("{CONTENT}={session}");
    for target in [
        "/",
        "/.openseat/variants/apac/",
        "/.openseat/variants/apac",
        "/.openseat/variants/emea/",
        "/.openseat/variants/amer/",
        "/.openseat/variants/NOT-A-NAME/",
    ] {
        let reply = get(REPORT, target)
            .cookie(&cookie)
            .send(site.hub.addr)
            .await;
        assert_eq!(reply.status, 403, "{target}");
        assert_eq!(reply.json()["code"], "auth.forbidden", "{target}");
        assert!(reply.header("location").is_none(), "{target}");
        assert!(!reply.text().contains("APAC"), "{target}");
    }
    // A dot segment is refused before the access check, for everyone
    // alike, and says nothing about the space.
    let dotted = get(REPORT, "/.openseat/variants/apac/../x")
        .cookie(&cookie)
        .send(site.hub.addr)
        .await;
    assert_eq!(dotted.status, 400);
    assert_eq!(dotted.json()["code"], "request.invalid");
    // Nobody at all: a program is asked for a token, a browser is sent to
    // sign in, and comes back to the variant's address.
    for target in ["/.openseat/variants/apac/", "/.openseat/variants/amer/"] {
        let anonymous = get(REPORT, target).send(site.hub.addr).await;
        assert_eq!(anonymous.status, 401, "{target}");
        let browser = get(REPORT, target).browser().send(site.hub.addr).await;
        assert_eq!(browser.status, 302, "{target}");
    }
    assert!(site.asked().is_empty(), "{:?}", site.asked());
    let flows = site.hub.access.flows.lock().unwrap().clone();
    assert!(
        flows
            .values()
            .any(|(_, back)| back == "/.openseat/variants/apac/"),
        "{flows:?}"
    );

    // A token of a user who may open it, in `Authorization` or in
    // `X-OpenSeat-Auth`, works as it does for the default.
    let alice = UserId::new();
    site.hub
        .access
        .grants
        .lock()
        .unwrap()
        .insert((alice, site.space));
    let token = site.hub.access.token_for(alice, "alice");
    for (header, value) in [
        ("Authorization", format!("Bearer {token}")),
        ("X-OpenSeat-Auth", token.clone()),
    ] {
        let reply = get(REPORT, "/.openseat/variants/apac/")
            .header(header, &value)
            .send(site.hub.addr)
            .await;
        assert_eq!(reply.status, 200, "{header}");
        assert!(reply.text().contains("APAC"));
    }
    // A token that is not good is refused, not taken for none.
    let bad = get(REPORT, "/.openseat/variants/apac/")
        .header("X-OpenSeat-Auth", "ost_not-a-token")
        .send(site.hub.addr)
        .await;
    assert_eq!(bad.status, 401);

    // The origin rule comes before that, as for the default.
    let cross = call("POST", REPORT, "/.openseat/variants/apac/")
        .cookie(&site.cookie)
        .header("Origin", "https://evil.example")
        .body(b"x")
        .send(site.hub.addr)
        .await;
    assert_eq!(cross.status, 403);
    assert_eq!(cross.json()["code"], "auth.origin_refused");
    // Files are read only.
    let post = call("POST", REPORT, "/.openseat/variants/apac/")
        .cookie(&site.cookie)
        .header("Origin", &format!("https://{REPORT}"))
        .body(b"x")
        .send(site.hub.addr)
        .await;
    assert_eq!(post.status, 405);
}

#[tokio::test]
async fn a_public_space_serves_its_variants_to_everyone() {
    let site = site().await;
    site.hub.access.public.lock().unwrap().insert(site.space);
    let anonymous = get(REPORT, "/.openseat/variants/apac/")
        .send(site.hub.addr)
        .await;
    assert_eq!(anonymous.status, 200);
    assert!(anonymous.text().contains("APAC"));
    assert_eq!(anonymous.header("cache-control"), Some("no-cache"));
    let bare = get(REPORT, "/.openseat/variants/apac")
        .send(site.hub.addr)
        .await;
    assert_eq!(bare.header("cache-control"), Some("no-cache"));
}

#[tokio::test]
async fn on_a_service_a_variants_path_is_not_found_and_reaches_no_instance() {
    let (hub, upstream) = hub().await;
    let space = hub.resolver.add("sales");
    let (_, session) = hub.access.signed_in("alice", space);
    let cookie = format!("{CONTENT}={session}");
    for target in [
        "/.openseat/variants/x/",
        "/.openseat/variants/x",
        "/.openseat/variants/x/index.html",
        "/.openseat/variants/",
        "/.openseat/variants/NOT-A-NAME/",
        "/%2eopenseat/variants/x/",
        "/.openseat/x",
    ] {
        let reply = get("sales.apps.example.com", target)
            .cookie(&cookie)
            .send(hub.addr)
            .await;
        assert_eq!(reply.status, 404, "{target}");
    }
    let post = call("POST", "sales.apps.example.com", "/.openseat/variants/x/")
        .cookie(&cookie)
        .header("Origin", "https://sales.apps.example.com")
        .body(b"x")
        .send(hub.addr)
        .await;
    assert_eq!(post.status, 404);
    assert!(upstream.seen().is_empty(), "{:?}", upstream.seen());
    assert_eq!(hub.slots.held(), 0);
    // After the access check: whoever may not open the service learns
    // nothing more than at any other path.
    let anonymous = get("sales.apps.example.com", "/.openseat/variants/x/")
        .send(hub.addr)
        .await;
    assert_eq!(anonymous.status, 401);
    // Its other paths are forwarded as before.
    let page = get("sales.apps.example.com", "/report")
        .cookie(&cookie)
        .send(hub.addr)
        .await;
    assert_eq!(page.status, 200);
    assert_eq!(upstream.seen().len(), 1);
}

#[tokio::test]
async fn under_a_path_prefix_a_variant_keeps_the_prefix() {
    const HUB: &str = "hub.example.com";
    let site = site_with(ProxyConfig::same_origin(HUB)).await;
    site.hub.access.public.lock().unwrap().insert(site.space);
    let page = get(HUB, "/s/report/.openseat/variants/apac/")
        .send(site.hub.addr)
        .await;
    assert_eq!(page.status, 200);
    assert!(page.text().contains("APAC"));
    let bare = get(HUB, "/s/report/.openseat/variants/apac")
        .send(site.hub.addr)
        .await;
    assert_eq!(bare.status, 307);
    assert_eq!(
        bare.header("location"),
        Some("/s/report/.openseat/variants/apac/")
    );
    let dir = get(HUB, "/s/report/.openseat/variants/apac/chapters")
        .send(site.hub.addr)
        .await;
    assert_eq!(
        dir.header("location"),
        Some("/s/report/.openseat/variants/apac/chapters/")
    );
}

#[tokio::test]
async fn in_host_mode_a_variant_is_under_each_address_after_the_access_check() {
    const HOST: &str = "apps.example-apps.com";
    let site = site_with(ProxyConfig::host_mode(HOST)).await;
    site.hub.resolver.alias("report", "weekly");
    let alice = UserId::new();
    site.hub
        .access
        .grants
        .lock()
        .unwrap()
        .insert((alice, site.space));
    let allowed = format!("{CONTENT}={}", site.hub.access.host_session(alice, "alice"));
    let refused = format!(
        "{CONTENT}={}",
        site.hub.access.host_session(UserId::new(), "mallory")
    );
    for prefix in ["/s/report", "/weekly"] {
        let page = get(HOST, &format!("{prefix}/.openseat/variants/apac/"))
            .cookie(&allowed)
            .send(site.hub.addr)
            .await;
        assert_eq!(page.status, 200, "{prefix}");
        assert!(page.text().contains("APAC"));
        let file = get(
            HOST,
            &format!("{prefix}/.openseat/variants/apac/site_libs/app.js"),
        )
        .cookie(&allowed)
        .send(site.hub.addr)
        .await;
        assert_eq!(file.text(), "let which = 'apac';");
        let bare = get(HOST, &format!("{prefix}/.openseat/variants/apac"))
            .cookie(&allowed)
            .send(site.hub.addr)
            .await;
        assert_eq!(
            bare.header("location"),
            Some(format!("{prefix}/.openseat/variants/apac/").as_str())
        );
        // The same refusal at the space's address and at the variant's,
        // before any variant is looked up.
        for target in [
            "/",
            "/.openseat/variants/apac/",
            "/.openseat/variants/amer/",
        ] {
            let reply = get(HOST, &format!("{prefix}{target}"))
                .cookie(&refused)
                .send(site.hub.addr)
                .await;
            assert_eq!(reply.status, 403, "{prefix}{target}");
        }
    }
    // Three lookups under each address, none for a refused visitor.
    assert_eq!(site.hub.outputs.asked.lock().unwrap().len(), 6);
    // The root of the content host is no space's: the variants path there
    // is the Hub's and serves nothing.
    let root = get(HOST, "/.openseat/variants/apac/")
        .cookie(&allowed)
        .send(site.hub.addr)
        .await;
    assert_eq!(root.status, 404);
}

/// No spelling of `/.openseat/` reaches an instance (L1 of the review): a
/// dot segment or a backslash, plain or encoded, is refused with `400`
/// before anything reads the path; a first segment that a lenient reader
/// would take for `.openseat` is the Hub's.
#[tokio::test]
async fn no_spelling_of_the_reserved_path_reaches_an_instance() {
    let (hub, upstream) = hub().await;
    let space = hub.resolver.add("sales");
    let (_, session) = hub.access.signed_in("alice", space);
    let status = |raw: &[u8]| {
        let text = String::from_utf8_lossy(raw);
        text.split(' ').nth(1).unwrap_or("").to_owned()
    };
    let send = |target: &str| {
        let request = format!(
            "GET {target} HTTP/1.1\r\nHost: sales.apps.example.com\r\n\
             Cookie: {CONTENT}={session}\r\nConnection: close\r\n\r\n"
        );
        let addr = hub.addr;
        async move { send_raw(addr, request.as_bytes()).await }
    };
    for target in [
        "/x/../.openseat/variants/x/",
        "/./.openseat/variants/x/",
        "/%2e/.openseat/x",
        "/x/%2E%2E/.openseat/x",
        "/x/..;/.openseat/x",
        "/x/%252e%252e/.openseat/x",
        "/.openseat\\variants\\x",
        "/x%5c..%5c.openseat/x",
        "/x/../report",
    ] {
        let raw = send(target).await;
        assert_eq!(
            status(&raw),
            "400",
            "{target}: {}",
            String::from_utf8_lossy(&raw)
        );
    }
    for target in [
        "/.openseat;x/variants/x/",
        "/%252eopenseat/variants/x/",
        "/.openseat%00/x",
        "/%2eopenseat%2500/x",
        "/%c0%aeopenseat/x",
        "/%e0%80%aeopenseat/x",
        "/.OpenSeat/variants/x/",
    ] {
        let raw = send(target).await;
        let code = status(&raw);
        assert!(
            code == "404" || code == "400",
            "{target}: {}",
            String::from_utf8_lossy(&raw)
        );
    }
    assert!(upstream.seen().is_empty(), "{:?}", upstream.seen());
    // A plain path still reaches the instance.
    let raw = send("/report").await;
    assert_eq!(status(&raw), "200", "{}", String::from_utf8_lossy(&raw));
    assert_eq!(upstream.seen().len(), 1);
}

/// A space whose owner is not known is served by a node of a newer release:
/// neither its output nor a variant's is served here, whatever is on the
/// disk, and only who may open the space is told so.
#[tokio::test]
async fn no_output_of_a_space_owned_elsewhere_is_served() {
    let site = site().await;
    let paths = [
        "/",
        "/site_libs/app.js",
        "/.openseat/variants/apac/",
        "/.openseat/variants/apac",
    ];
    for path in paths {
        assert_ne!(site.get(path).await.status, 503, "{path}");
    }
    site.hub
        .resolver
        .change("report", |route| route.elsewhere = true);
    for path in paths {
        let reply = site.get(path).await;
        assert_eq!(reply.status, 503, "{path}: {}", reply.text());
        assert_eq!(reply.header("location"), None, "{path}");
        assert!(
            reply.text().contains("node.space_elsewhere"),
            "{path}: {}",
            reply.text()
        );
    }
    let stranger = get(REPORT, "/").send(site.hub.addr).await;
    assert_eq!(stranger.status, 401, "{}", stranger.text());
    assert!(!stranger.text().contains("node.space_elsewhere"));
}
