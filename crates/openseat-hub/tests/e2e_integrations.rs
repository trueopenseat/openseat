//! Integrations and Git (acceptance gates G-2, G-3 and the 2b.2 part of
//! G-8), against a real `openseat-hub` process and the real CLI, with
//! stand-ins for GitHub, GitLab and an OAuth 2.0 server in this process.
//!
//! The stand-ins listen on 127.0.0.1 (and answer as `localhost`) over
//! HTTPS, with a certificate of an authority made by the test, which the
//! Hub trusts through `integrations.ca_file`. Because they are on
//! loopback, the Hub lists both names in `integrations.allow_private_hosts`;
//! `outbound_rules.rs` shows the same targets refused without that.
//!
//! Needs uv on the `PATH`, Python at `/usr/local/bin/python3`, and a
//! network that reaches `pypi.org` and `files.pythonhosted.org`.

mod common;
#[path = "common/standin.rs"]
mod standin;

use common::{ADMIN_PASSWORD, Hub, Jar, Reply, http, project};
use openseat_store::repo::{EventRepo, IntegrationRepo};
use standin::{
    Account, CLIENT_SECRET, Redirect, Special, StandIn, sha, tarball, tarball_with, tokens_in,
};
use std::cell::RefCell;
use std::time::Duration;

const ALICE_PASSWORD: &str = "alice has a long password";
const BOB_PASSWORD: &str = "bob has a long password too";
const POLICY: &str =
    "default-src 'none'; style-src 'self'; frame-ancestors 'none'; form-action 'self'";

/// Everything the Hub answered, for the scan of G-8.
struct Seen(RefCell<String>);

impl Seen {
    fn keep(&self, reply: &Reply) {
        let mut seen = self.0.borrow_mut();
        for (name, value) in &reply.headers {
            seen.push_str(&format!("{name}: {value}\n"));
        }
        seen.push_str(&reply.text());
        seen.push('\n');
    }

    fn text(&self, text: &str) {
        self.0.borrow_mut().push_str(text);
    }
}

struct World {
    hub: Hub,
    si: StandIn,
    seen: Seen,
    admin: String,
}

impl World {
    fn api(&self, method: &str, path: &str, token: &str, json: Option<&str>) -> Reply {
        let reply = self.hub.api(method, path, Some(token), json);
        self.seen.keep(&reply);
        reply
    }

    fn page(&self, method: &str, path: &str, jar: &Jar, origin: Option<&str>) -> Reply {
        let cookie = jar.header();
        let mut headers = vec![("Cookie", cookie.as_str())];
        let own = self.hub.hub_origin();
        if method == "POST" {
            headers.push(("Origin", origin.unwrap_or(&own)));
            headers.push(("Content-Type", "application/x-www-form-urlencoded"));
        }
        let body: Option<&[u8]> = (method == "POST").then_some(b"");
        let reply = http(
            self.hub.port,
            method,
            &self.hub.hub_host(),
            path,
            &headers,
            body,
        );
        self.seen.keep(&reply);
        reply
    }

    fn cli(&self, profile: &str, args: &[&str], stdin: Option<&str>) -> common::Ran {
        let ran = self.hub.cli(profile, None, args, stdin);
        self.seen.text(&ran.stdout);
        self.seen.text(&ran.stderr);
        ran
    }

    /// Starts connecting and comes back from the service: the callback's
    /// answer, with the cookies taken into `jar`.
    fn connect(&self, jar: &mut Jar, integration: &str) -> Reply {
        let started = self.page(
            "POST",
            &format!("/auth/integrations/{integration}/connect"),
            jar,
            None,
        );
        assert_eq!(started.status, 303, "{}", started.text());
        jar.take(&started);
        let location = started.header("location").unwrap().to_owned();
        let back = self.si.authorize(&location);
        let path = back
            .strip_prefix(&self.hub.hub_origin())
            .unwrap()
            .to_owned();
        let page = self.page("GET", &path, jar, None);
        jar.take(&page);
        page
    }

    fn connections(&self, token: &str) -> Vec<serde_json::Value> {
        let reply = self.api("GET", "/api/v1/users/me/connections", token, None);
        assert_eq!(reply.status, 200, "{}", reply.text());
        reply.json().as_array().unwrap().clone()
    }
}

fn code(reply: &Reply) -> String {
    reply.json()["code"]
        .as_str()
        .unwrap_or_else(|| panic!("no code in {}", reply.text()))
        .to_owned()
}

fn add_user(w: &World, name: &str, role: &str, password: &str) {
    let made = w
        .cli(
            "admin",
            &["--json", "admin", "users", "create", name, "--role", role],
            None,
        )
        .ok();
    let user: serde_json::Value = serde_json::from_str(&made.stdout).unwrap();
    let otp = user["one_time_password"].as_str().unwrap();
    w.hub.login(name, name, otp, Some(password), false).ok();
}

fn start(extra: &str) -> World {
    let mut hub = Hub::new();
    let si = StandIn::start(hub.dir.path());
    let mut config = std::fs::read_to_string(hub.config_path()).unwrap();
    config.push_str(&si.hub_config());
    config.push_str(extra);
    std::fs::write(hub.config_path(), config).unwrap();
    let otp = hub.operator(&["init-admin"]).ok().stdout.trim().to_owned();
    hub.start();
    hub.login("admin", "admin", &otp, Some(ADMIN_PASSWORD), true)
        .ok();
    let admin = hub.token("admin");
    let w = World {
        hub,
        si,
        seen: Seen(RefCell::new(String::new())),
        admin,
    };
    add_user(&w, "alice", "publisher", ALICE_PASSWORD);
    add_user(&w, "bob", "publisher", BOB_PASSWORD);
    w
}

fn secret_file(w: &World) -> String {
    let path = w.hub.dir.path().join("client-secret");
    std::fs::write(&path, format!("{CLIENT_SECRET}\n")).unwrap();
    path.display().to_string()
}

fn create_integrations(w: &World) {
    let base = w.si.base();
    let secret = secret_file(w);
    // github through the CLI, which prints the redirect address.
    let made = w
        .cli(
            "admin",
            &[
                "admin",
                "integrations",
                "create",
                "gh",
                "--template",
                "github",
                "--display-name",
                "GitHub",
                "--client-id",
                "gh-client",
                "--client-secret-file",
                &secret,
                "--scope",
                "repo",
                "--scope",
                "read:user",
            ],
            None,
        )
        .ok();
    let redirect = format!("{}/auth/integrations/gh/callback", w.hub.hub_origin());
    assert!(made.stdout.contains(&redirect), "{}", made.stdout);
    assert!(!made.stdout.contains(CLIENT_SECRET) && !made.stderr.contains(CLIENT_SECRET));
    let gl = w.api(
        "POST",
        "/api/v1/integrations",
        &w.admin,
        Some(&format!(
            r#"{{"name":"gl","template":"gitlab","display_name":"GitLab","base_url":"{base}/gl","client_id":"gl-client","client_secret":"{CLIENT_SECRET}","scopes":["read_api"]}}"#
        )),
    );
    assert_eq!(gl.status, 201, "{}", gl.text());
    assert!(!gl.text().contains(CLIENT_SECRET));
    let o2 = w.api(
        "POST",
        "/api/v1/integrations",
        &w.admin,
        Some(&format!(
            r#"{{"name":"o2","template":"oauth2","display_name":"Generic","authorize_url":"{base}/o2/authorize","token_url":"{base}/o2/token","userinfo_url":"{base}/o2/userinfo","revoke_url":"{base}/o2/revoke","client_id":"o2-client","client_secret":"{CLIENT_SECRET}","scopes":["files"]}}"#
        )),
    );
    assert_eq!(o2.status, 201, "{}", o2.text());
}

#[test]
fn g2_an_administrator_registers_integrations_and_users_connect() {
    let mut w = start("");
    create_integrations(&w);
    let alice = w.hub.token("alice");
    let base = w.si.base();

    // Only an administrator; only https; no private host unless listed.
    let body = |name: &str, url: &str| {
        format!(
            r#"{{"name":"{name}","template":"oauth2","authorize_url":"{url}/a","token_url":"{url}/t","userinfo_url":"{url}/u","client_id":"c","client_secret":"s"}}"#
        )
    };
    let refused = w.api(
        "POST",
        "/api/v1/integrations",
        &alice,
        Some(&body("x1", &base)),
    );
    assert_eq!(
        (refused.status, code(&refused).as_str()),
        (403, "auth.forbidden")
    );
    let http_url = w.api(
        "POST",
        "/api/v1/integrations",
        &w.admin,
        Some(&body("x2", "http://example.com")),
    );
    assert_eq!(
        (http_url.status, code(&http_url).as_str()),
        (400, "integration.invalid")
    );
    let private = w.api(
        "POST",
        "/api/v1/integrations",
        &w.admin,
        Some(&body("x3", "https://10.20.30.40")),
    );
    assert_eq!(
        (private.status, code(&private).as_str()),
        (400, "integration.invalid")
    );
    let metadata = w.api(
        "POST",
        "/api/v1/integrations",
        &w.admin,
        Some(&body("x4", "https://169.254.169.254")),
    );
    assert_eq!(
        (metadata.status, code(&metadata).as_str()),
        (400, "integration.invalid")
    );
    let service_github = w.api(
        "POST",
        "/api/v1/integrations",
        &w.admin,
        Some(r#"{"name":"x5","template":"github","kind":"service","client_id":"c","client_secret":"s"}"#),
    );
    assert_eq!(code(&service_github), "integration.invalid");
    let patch_id = w.api(
        "PATCH",
        "/api/v1/integrations/gh",
        &w.admin,
        Some(r#"{"client_id":"other"}"#),
    );
    assert_eq!(
        (patch_id.status, code(&patch_id).as_str()),
        (400, "request.invalid")
    );
    let duplicate = w.api(
        "POST",
        "/api/v1/integrations",
        &w.admin,
        Some(&body("o2", &base)),
    );
    assert_eq!(
        (duplicate.status, code(&duplicate).as_str()),
        (409, "conflict.name_taken")
    );

    // Alice connects: the page names both accounts and the granted
    // scopes, fewer than asked; nothing is stored before she confirms.
    let mut jar = w.hub.browser_sign_in("alice", ALICE_PASSWORD);
    w.si.with(|s| {
        s.account = Account {
            id: "1001".into(),
            name: "<b>octo</b>-alice".into(),
        };
        s.granted = Some("repo".into());
    });
    let page = w.connect(&mut jar, "gh");
    assert_eq!(page.status, 200, "{}", page.text());
    let html = page.text();
    assert!(html.contains("<dd>alice</dd>"), "{html}");
    assert!(html.contains("&lt;b&gt;octo&lt;/b&gt;-alice"), "{html}");
    assert!(!html.contains("<b>octo</b>"));
    assert!(
        html.contains("<dd>repo</dd>") && !html.contains("read:user"),
        "{html}"
    );
    assert!(w.connections(&alice).is_empty());
    let done = w.page("POST", "/auth/integrations/gh/confirm", &jar, None);
    assert_eq!(done.status, 303, "{}", done.text());
    assert_eq!(done.header("location"), Some("/auth/account"));
    jar.take(&done);
    let list = w.connections(&alice);
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["integration"], "gh");
    assert_eq!(list[0]["account"], "<b>octo</b>-alice");
    assert_eq!(list[0]["granted_scopes"], serde_json::json!(["repo"]));
    assert_eq!(list[0]["state"], "ok");

    // Every page of §3 carries the policy and no script.
    let account = w.page("GET", "/auth/account", &jar, None);
    assert_eq!(account.status, 200);
    for reply in [&page, &account] {
        assert_eq!(reply.header("x-frame-options"), Some("DENY"));
        assert!(!reply.text().contains("<script"));
    }
    assert_eq!(page.header("content-security-policy"), Some(POLICY));
    // The account page's connect buttons lead to the services.
    assert_eq!(
        account.header("content-security-policy").unwrap(),
        format!("{POLICY} {base}")
    );
    let style = w.page("GET", "/auth/style.css", &jar, None);
    assert_eq!(style.status, 200);
    assert!(
        style
            .header("content-type")
            .unwrap()
            .starts_with("text/css")
    );

    // Declining leaves no connection, and the tokens are revoked.
    let revoked_before = w.si.with(|s| s.revoked.len());
    let page = w.connect(&mut jar, "o2");
    assert_eq!(page.status, 200, "{}", page.text());
    let declined = w.page("POST", "/auth/integrations/o2/decline", &jar, None);
    assert_eq!(declined.status, 303);
    jar.take(&declined);
    assert_eq!(w.connections(&alice).len(), 1);
    assert!(w.si.with(|s| s.revoked.len()) > revoked_before);

    // A wrong state; another integration's address; another session; a
    // confirmation from another origin: an error page, no connection.
    let started = w.page("POST", "/auth/integrations/o2/connect", &jar, None);
    jar.take(&started);
    let back = w.si.authorize(started.header("location").unwrap());
    let path = back.strip_prefix(&w.hub.hub_origin()).unwrap().to_owned();
    let (before_state, _) = path.split_once("&state=").unwrap();
    let wrong_state = w.page("GET", &format!("{before_state}&state=forged"), &jar, None);
    assert_eq!(wrong_state.status, 400, "{}", wrong_state.text());
    assert!(!wrong_state.text().contains("<script"));
    assert_eq!(wrong_state.header("content-security-policy"), Some(POLICY));
    let mut jar2 = w.hub.browser_sign_in("alice", ALICE_PASSWORD);
    let started = w.page("POST", "/auth/integrations/o2/connect", &jar, None);
    jar.take(&started);
    let back = w.si.authorize(started.header("location").unwrap());
    let path = back.strip_prefix(&w.hub.hub_origin()).unwrap().to_owned();
    let elsewhere = w.page("GET", &path.replace("/o2/", "/gl/"), &jar, None);
    assert_eq!(elsewhere.status, 400, "{}", elsewhere.text());
    // The other session, with the first session's flow cookie.
    let connect_cookie = jar
        .header()
        .split("; ")
        .find(|c| c.starts_with("openseat_connect="))
        .unwrap()
        .to_owned();
    let other_session = format!("{}; {connect_cookie}", jar2.header());
    let reply = http(
        w.hub.port,
        "GET",
        &w.hub.hub_host(),
        &path,
        &[("Cookie", other_session.as_str())],
        None,
    );
    assert_eq!(reply.status, 400, "{}", reply.text());
    let page = w.connect(&mut jar2, "o2");
    assert_eq!(page.status, 200);
    let foreign = w.page(
        "POST",
        "/auth/integrations/o2/confirm",
        &jar2,
        Some("https://evil.example"),
    );
    assert_eq!(foreign.status, 403, "{}", foreign.text());
    assert_eq!(w.connections(&alice).len(), 1);

    // A restart before confirming loses the pending connection.
    let page = w.connect(&mut jar, "o2");
    assert_eq!(page.status, 200);
    w.hub.stop();
    w.hub.start();
    let lost = w.page("POST", "/auth/integrations/o2/confirm", &jar, None);
    assert_eq!(lost.status, 400, "{}", lost.text());
    assert_eq!(w.connections(&alice).len(), 1);

    // Connecting again with another account replaces the connection.
    w.si.with(|s| {
        s.account = Account {
            id: "2002".into(),
            name: "octo-other".into(),
        };
        s.granted = None;
    });
    let page = w.connect(&mut jar, "gh");
    assert!(
        page.text()
            .contains("This replaces your connection to the account"),
        "{}",
        page.text()
    );
    let revoked_before = w.si.with(|s| s.revoked.len());
    assert_eq!(
        w.page("POST", "/auth/integrations/gh/confirm", &jar, None)
            .status,
        303
    );
    let list = w.connections(&alice);
    assert_eq!(list[0]["account"], "octo-other");
    // No scope in the answer: the ones asked for count as granted.
    assert_eq!(
        list[0]["granted_scopes"],
        serde_json::json!(["repo", "read:user"])
    );
    assert_eq!(w.si.with(|s| s.revoked.len()), revoked_before + 1);

    // New scopes: every connection must be made again.
    let patched = w.api(
        "PATCH",
        "/api/v1/integrations/gh",
        &w.admin,
        Some(r#"{"scopes":["repo"]}"#),
    );
    assert_eq!(patched.status, 200, "{}", patched.text());
    assert_eq!(w.connections(&alice)[0]["state"], "reconnect_needed");
    let page = w.connect(&mut jar, "gh");
    assert_eq!(page.status, 200);
    assert_eq!(
        w.page("POST", "/auth/integrations/gh/confirm", &jar, None)
            .status,
        303
    );
    assert_eq!(w.connections(&alice)[0]["state"], "ok");

    // Disconnecting, also when the service refuses the revocation.
    w.si.with(|s| s.refuse_revoke = true);
    let gone = w.page("POST", "/auth/integrations/gh/disconnect", &jar, None);
    assert_eq!(gone.status, 303);
    assert!(w.connections(&alice).is_empty());
    w.si.with(|s| s.refuse_revoke = false);

    // An administrator disconnects another user.
    let mut bob_jar = w.hub.browser_sign_in("bob", BOB_PASSWORD);
    w.connect(&mut bob_jar, "o2");
    assert_eq!(
        w.page("POST", "/auth/integrations/o2/confirm", &bob_jar, None)
            .status,
        303
    );
    let by_alice = w.api("DELETE", "/api/v1/users/bob/connections/o2", &alice, None);
    assert_eq!(
        (by_alice.status, code(&by_alice).as_str()),
        (403, "auth.forbidden")
    );
    let revoked_before = w.si.with(|s| s.revoked.len());
    let by_admin = w.api("DELETE", "/api/v1/users/bob/connections/o2", &w.admin, None);
    assert_eq!(by_admin.status, 204, "{}", by_admin.text());
    assert!(w.connections(&w.hub.token("bob")).is_empty());
    assert_eq!(w.si.with(|s| s.revoked.len()), revoked_before + 1);

    // Removing an integration removes its connections, with revocations.
    w.connect(&mut bob_jar, "o2");
    w.page("POST", "/auth/integrations/o2/confirm", &bob_jar, None);
    w.connect(&mut jar, "o2");
    w.page("POST", "/auth/integrations/o2/confirm", &jar, None);
    let revoked_before = w.si.with(|s| s.revoked.len());
    let removed = w.api("DELETE", "/api/v1/integrations/o2", &w.admin, None);
    assert_eq!(removed.status, 204);
    assert_eq!(w.si.with(|s| s.revoked.len()), revoked_before + 2);
    assert!(w.connections(&alice).is_empty());
    let shown = w.api("GET", "/api/v1/integrations/o2", &w.admin, None);
    assert_eq!(
        (shown.status, code(&shown).as_str()),
        (404, "integration.not_found")
    );

    // Each change left its event, naming who made it.
    w.hub.stop();
    let events = events_of(&w);
    for kind in [
        "integration.created",
        "integration.updated",
        "integration.removed",
        "connection.created",
        "connection.removed",
    ] {
        assert!(
            events
                .iter()
                .any(|e| e.kind == kind && e.actor_id.is_some()),
            "{kind}"
        );
    }
    no_tokens_anywhere(&w, &events);
}

fn events_of(w: &World) -> Vec<openseat_types::event::Event> {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let layout = openseat_types::paths::Layout::new(w.hub.data_dir(), "/tmp");
        let store = openseat_store::sqlite::SqliteStore::open(&layout.database(), 0)
            .await
            .unwrap();
        let events = store.list_events(None, None, 10_000).await.unwrap();
        store.close().await;
        events
    })
}

/// G-8: no token the stand-ins issued, and not the client secret, in the
/// Hub's log, its event log, or anything it answered.
fn no_tokens_anywhere(w: &World, events: &[openseat_types::event::Event]) {
    let issued =
        w.si.with(|s| s.access.len() + s.refresh.len() + s.revoked.len());
    assert!(issued > 0, "the test made no tokens to look for");
    let log = w.hub.log();
    assert!(!log.is_empty());
    let mut texts = vec![("log", log), ("answers", w.seen.0.borrow().clone())];
    texts.push(("events", serde_json::to_string(events).unwrap()));
    for (what, text) in &texts {
        assert_eq!(
            tokens_in(text),
            Vec::<String>::new(),
            "a token in the {what}"
        );
        assert!(
            !text.contains(CLIENT_SECRET),
            "the client secret in the {what}"
        );
    }
}

fn space_with_source_project(w: &World) -> (String, Vec<(String, Vec<u8>)>) {
    // `openseat init` in a copy of the fixture gives the project file.
    let dir = project(&w.hub, "fastapi", "sales");
    w.hub.cli("alice", Some(&dir), &["init"], None).ok();
    let toml = std::fs::read_to_string(dir.join("openseat.toml")).unwrap();
    let content_type = toml
        .lines()
        .find_map(|l| l.trim().strip_prefix("type = "))
        .unwrap()
        .trim_matches('"')
        .to_owned();
    let created = w.api(
        "POST",
        "/api/v1/spaces",
        &w.hub.token("alice"),
        Some(&format!(r#"{{"name":"sales","type":"{content_type}"}}"#)),
    );
    assert_eq!(created.status, 201, "{}", created.text());
    let mut files = Vec::new();
    for entry in std::fs::read_dir(&dir).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_file() {
            files.push((
                format!("apps/sales/{}", entry.file_name().to_string_lossy()),
                std::fs::read(entry.path()).unwrap(),
            ));
        }
    }
    files.push(("README.md".to_owned(), b"the repository root".to_vec()));
    (content_type, files)
}

fn archive(files: &[(String, Vec<u8>)], top: &str) -> Vec<u8> {
    let refs: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(n, d)| (n.as_str(), d.as_slice()))
        .collect();
    tarball(top, &refs)
}

fn deploy_api(
    w: &World,
    token: &str,
    integration: &str,
    repository: &str,
    git_ref: &str,
    path: &str,
) -> Reply {
    w.api(
        "POST",
        "/api/v1/spaces/sales/deployments",
        token,
        Some(&format!(
            r#"{{"from_source":{{"integration":"{integration}","repository":"{repository}","ref":"{git_ref}","path":"{path}"}},"wait":true}}"#
        )),
    )
}

/// The access tokens the stand-ins hold for an account, by its name.
fn tokens_of(w: &World, account: &str) -> Vec<String> {
    w.si.with(|s| {
        let mut found: Vec<String> = s
            .access
            .iter()
            .filter(|(_, a)| a.name == account)
            .map(|(t, _)| t.clone())
            .collect();
        found.sort();
        found
    })
}

/// Makes `user` a collaborator of the space `sales`.
fn add_collaborator(w: &World, owner: &str, user: &str) {
    let access = w.api("GET", "/api/v1/spaces/sales/access", owner, None);
    assert_eq!(access.status, 200, "{}", access.text());
    let revision = access.json()["revision"].to_string();
    let rule = serde_json::json!({"visibility": "private", "rules": [
        {"principal_kind": "user", "principal": user, "role": "collaborator"}
    ]});
    let bearer = format!("Bearer {owner}");
    let body = rule.to_string();
    let reply = http(
        w.hub.port,
        "PUT",
        &w.hub.hub_host(),
        "/api/v1/spaces/sales/access",
        &[
            ("Authorization", bearer.as_str()),
            ("Content-Type", "application/json"),
            ("If-Match", revision.as_str()),
        ],
        Some(body.as_bytes()),
    );
    assert_eq!(reply.status, 200, "{}", reply.text());
}

/// Waits until the space `sales` has no deployment in progress.
fn wait_idle(w: &World, token: &str) {
    for _ in 0..600 {
        let list = w.api("GET", "/api/v1/spaces/sales/deployments", token, None);
        let busy = list.json()["items"].as_array().is_some_and(|items| {
            items.iter().any(|d| {
                !matches!(
                    d["state"].as_str(),
                    Some("succeeded" | "failed" | "cancelled")
                )
            })
        });
        if !busy {
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    panic!("the deployment did not end");
}

fn active_version(w: &World) -> serde_json::Value {
    w.api("GET", "/api/v1/spaces/sales", &w.admin, None).json()["active_version"].clone()
}

#[test]
fn g3_a_space_deploys_from_its_git_source() {
    let w = start("\n[limits]\nsource_download = \"1MiB\"\n");
    create_integrations(&w);
    let alice = w.hub.token("alice");
    let (_, files) = space_with_source_project(&w);
    let (a, b) = (sha("commit-a"), sha("commit-b"));
    w.si.with(|s| {
        s.branches
            .insert(("acme/app".into(), "main".into()), a.clone());
        s.archives
            .insert(a.clone(), archive(&files, &format!("acme-app-{a}")));
        s.archives
            .insert(b.clone(), archive(&files, &format!("acme-app-{b}")));
    });
    let mut jar = w.hub.browser_sign_in("alice", ALICE_PASSWORD);

    // Refusals of `source set`.
    let set = |token: &str, integration: &str, repository: &str, git_ref: &str, path: &str| {
        w.api(
            "PUT",
            "/api/v1/spaces/sales/source",
            token,
            Some(&format!(
                r#"{{"integration":"{integration}","repository":"{repository}","ref":"{git_ref}","path":"{path}"}}"#
            )),
        )
    };
    let missing = set(&alice, "gh", "acme/app", "main", "apps/sales");
    assert_eq!(
        (missing.status, code(&missing).as_str()),
        (409, "source.connection_missing")
    );
    w.connect(&mut jar, "gh");
    assert_eq!(
        w.page("POST", "/auth/integrations/gh/confirm", &jar, None)
            .status,
        303
    );
    let alice_gh = tokens_of(&w, "octo-alice");
    assert_eq!(alice_gh.len(), 1);
    let alice_gh = alice_gh[0].clone();
    for (repository, git_ref, path) in [
        ("acme//app", "main", "."),
        ("acme/..", "main", "."),
        ("acme/app", "-main", "."),
        ("acme/app", "refs/heads/main", "."),
        ("acme/app", "main", "/apps"),
        ("acme/app", "ma in", "."),
        ("acme/app", "main", "apps/../x"),
        ("acme/a?pp", "main", "."),
    ] {
        let refused = set(&alice, "gh", repository, git_ref, path);
        assert_eq!(
            (refused.status, code(&refused).as_str()),
            (400, "source.invalid"),
            "{repository} {git_ref} {path}"
        );
    }
    let o2 = set(&alice, "o2", "acme/app", "main", ".");
    assert_eq!(
        (o2.status, code(&o2).as_str()),
        (400, "integration.kind_mismatch")
    );
    let made = w.api(
        "POST",
        "/api/v1/tokens",
        &alice,
        Some(r#"{"label":"ci","scopes":["deploy"]}"#),
    );
    assert_eq!(made.status, 201, "{}", made.text());
    let ci = made.json()["value"].as_str().unwrap().to_owned();
    let not_recent = set(&ci, "gh", "acme/app", "main", "apps/sales");
    assert_eq!(
        (not_recent.status, code(&not_recent).as_str()),
        (403, "auth.recent_signin_required")
    );
    assert!(
        not_recent.json()["message"]
            .as_str()
            .unwrap()
            .contains("openseat login")
    );

    // Set with the CLI, signed in just now; deploy the sub-directory.
    w.cli(
        "alice",
        &[
            "source",
            "set",
            "--space",
            "sales",
            "--integration",
            "gh",
            "--repository",
            "acme/app",
            "--ref",
            "main",
            "--path",
            "apps/sales",
        ],
        None,
    )
    .ok();
    let shown = w
        .cli(
            "alice",
            &["--json", "source", "show", "--space", "sales"],
            None,
        )
        .ok();
    let shown: serde_json::Value = serde_json::from_str(&shown.stdout).unwrap();
    assert_eq!(shown["repository"], "acme/app");
    assert_eq!(shown["set_by"], "alice");
    // The branch moves while the archive downloads: the commit resolved
    // first is the one deployed.
    w.si.with(|s| s.move_on_download = Some(("acme/app".into(), "main".into(), b.clone())));
    let before = w.si.requests().len();
    let deployed = w.cli(
        "alice",
        &[
            "deploy",
            "--from-source",
            "--space",
            "sales",
            "--accept-source",
        ],
        None,
    );
    assert_eq!(
        deployed.code,
        0,
        "{}\n{}\n{}",
        deployed.stdout,
        deployed.stderr,
        w.hub.log()
    );
    let versions = w.api("GET", "/api/v1/spaces/sales/versions", &alice, None);
    let version = &versions.json()["items"][0];
    assert_eq!(
        version["source"]["commit"],
        a.as_str(),
        "{}",
        versions.text()
    );
    assert_eq!(version["source"]["repository"], "acme/app");
    assert_eq!(version["source"]["ref"], "main");
    // The API calls carried alice's token; the download host got none.
    let calls: Vec<_> = w.si.requests().into_iter().skip(before).collect();
    let api_calls: Vec<_> = calls
        .iter()
        .filter(|r| r.target.starts_with("/gh-api/"))
        .collect();
    assert!(api_calls.len() >= 2);
    for call in &api_calls {
        assert_eq!(
            call.authorization.as_deref(),
            Some(format!("Bearer {alice_gh}").as_str()),
            "{}",
            call.target
        );
    }
    let downloads: Vec<_> = calls
        .iter()
        .filter(|r| r.target.starts_with("/codeload/"))
        .collect();
    assert_eq!(downloads.len(), 1);
    assert!(downloads[0].host.starts_with("localhost:"));
    assert_eq!(downloads[0].authorization, None);
    // Signed in again: the sets below must stay within 15 minutes of a
    // sign-in, whatever the deployment took.
    w.hub
        .login("alice", "alice", ALICE_PASSWORD, None, false)
        .ok();
    let alice = w.hub.token("alice");

    // A deployment expecting another source is refused, and the stand-in
    // is not asked anything.
    let before = w.si.requests().len();
    let changed = deploy_api(&w, &alice, "gh", "acme/other", "main", "apps/sales");
    assert_eq!(
        (changed.status, code(&changed).as_str()),
        (409, "source.changed")
    );
    assert_eq!(changed.json()["detail"]["repository"], "acme/app");
    assert_eq!(w.si.requests().len(), before);
    // A CLI older than the Hub names no integration: refused, and it says
    // why.
    let old = w.api(
        "POST",
        "/api/v1/spaces/sales/deployments",
        &alice,
        Some(r#"{"from_source":{"repository":"acme/app","ref":"main","path":"apps/sales"}}"#),
    );
    assert_eq!((old.status, code(&old).as_str()), (400, "request.invalid"));
    assert!(old.text().contains("integration"), "{}", old.text());
    assert_eq!(w.si.requests().len(), before);
    // Alice deployed this source herself: the CLI deploys it again without
    // asking, terminal or not.
    let again = w.cli(
        "alice",
        &["deploy", "--from-source", "--space", "sales", "--detach"],
        None,
    );
    assert_eq!(again.code, 0, "{}\n{}", again.stdout, again.stderr);
    wait_idle(&w, &alice);

    // Bob, a collaborator with a connection of his own, changes the
    // source after Alice deployed it.
    add_collaborator(&w, &alice, "bob");
    w.si.with(|s| {
        s.account = Account {
            id: "2002".into(),
            name: "octo-bob".into(),
        }
    });
    let mut bob_jar = w.hub.browser_sign_in("bob", BOB_PASSWORD);
    for integration in ["gh", "gl"] {
        w.connect(&mut bob_jar, integration);
        assert_eq!(
            w.page(
                "POST",
                &format!("/auth/integrations/{integration}/confirm"),
                &bob_jar,
                None
            )
            .status,
            303
        );
    }
    w.si.with(|s| {
        s.account = Account {
            id: "1001".into(),
            name: "octo-alice".into(),
        }
    });
    w.hub.login("bob", "bob", BOB_PASSWORD, None, false).ok();
    let bob = w.hub.token("bob");
    // The same repository, ref and path, through another integration:
    // Alice's deployment that expects `gh` is refused, before anything is
    // fetched with her account.
    let moved = set(&bob, "gl", "acme/app", "main", "apps/sales");
    assert_eq!(moved.status, 200, "{}", moved.text());
    let before = w.si.requests().len();
    let other = deploy_api(&w, &alice, "gh", "acme/app", "main", "apps/sales");
    assert_eq!(
        (other.status, code(&other).as_str()),
        (409, "source.changed")
    );
    assert_eq!(other.json()["detail"]["integration"], "gl");
    assert_eq!(other.json()["detail"]["set_by"], "bob");
    assert_eq!(w.si.requests().len(), before);
    // Bob points it back at `gh`. The CLI, without a terminal, asks Alice
    // to confirm: someone else set it since she last deployed from it.
    let back = set(&bob, "gh", "acme/app", "main", "apps/sales");
    assert_eq!(back.status, 200, "{}", back.text());
    let asked = w.cli(
        "alice",
        &["deploy", "--from-source", "--space", "sales"],
        None,
    );
    assert_eq!(asked.code, 2, "{}\n{}", asked.stdout, asked.stderr);
    assert!(
        asked.stderr.contains("set by someone else") && asked.stderr.contains("--accept-source"),
        "{}",
        asked.stderr
    );
    assert_eq!(w.si.requests().len(), before);
    // With --expect-*, as in CI: a source other than the one named is
    // `source.changed`.
    let expecting = |repository: &str| {
        w.cli(
            "alice",
            &[
                "deploy",
                "--from-source",
                "--space",
                "sales",
                "--detach",
                "--expect-integration",
                "gh",
                "--expect-repository",
                repository,
                "--expect-ref",
                "main",
                "--expect-path",
                "apps/sales",
            ],
            None,
        )
    };
    let refused = expecting("acme/other");
    assert_ne!(refused.code, 0);
    assert!(
        refused.stderr.contains("source.changed"),
        "{}",
        refused.stderr
    );
    assert_eq!(w.si.requests().len(), before);
    // The source Bob set, deployed by Alice: fetched with Alice's token,
    // exactly, never Bob's.
    let bob_gh = tokens_of(&w, "octo-bob");
    let ran = expecting("acme/app");
    assert_eq!(ran.code, 0, "{}\n{}", ran.stdout, ran.stderr);
    wait_idle(&w, &alice);
    let calls: Vec<_> =
        w.si.requests()
            .into_iter()
            .skip(before)
            .filter(|r| r.target.starts_with("/gh-api/"))
            .collect();
    assert!(calls.len() >= 2);
    for call in &calls {
        assert_eq!(
            call.authorization.as_deref(),
            Some(format!("Bearer {alice_gh}").as_str())
        );
        assert!(
            !bob_gh
                .iter()
                .any(|t| call.authorization.as_deref().is_some_and(|a| a.contains(t)))
        );
    }
    // Confirmed once with --accept-source, the CLI remembers it.
    let accepted = w.cli(
        "alice",
        &[
            "deploy",
            "--from-source",
            "--space",
            "sales",
            "--accept-source",
            "--detach",
        ],
        None,
    );
    assert_eq!(accepted.code, 0, "{}", accepted.stderr);
    wait_idle(&w, &alice);
    let remembered = w.cli(
        "alice",
        &["deploy", "--from-source", "--space", "sales", "--detach"],
        None,
    );
    assert_eq!(remembered.code, 0, "{}", remembered.stderr);
    wait_idle(&w, &alice);
    let set_again = set(&alice, "gh", "acme/app", "main", "apps/sales");
    assert_eq!(set_again.status, 200);

    // Failures: the deployment is refused and the active version stays.
    let active = active_version(&w);
    let failing = |configure: &dyn Fn(&mut standin::State), want: (u16, &str)| -> String {
        w.si.with(|s| configure(s));
        let reply = deploy_api(&w, &alice, "gh", "acme/app", "main", "apps/sales");
        assert_eq!(
            (reply.status, code(&reply).as_str()),
            want,
            "{}",
            reply.text()
        );
        w.si.with(|s| s.redirect = Redirect::Codeload);
        assert_eq!(active_version(&w), active);
        reply.json()["message"].as_str().unwrap_or("").to_owned()
    };
    let port = w.si.port;
    // Each redirect is refused for its own reason, and the target is never
    // reached.
    let before = w.si.requests().len();
    let why = failing(
        &|s| s.redirect = Redirect::To(format!("https://127.0.0.2:{port}/codeload/x")),
        (502, "source.unavailable"),
    );
    assert!(
        why.contains("not one of this service's download hosts") && why.contains("127.0.0.2"),
        "{why}"
    );
    let why = failing(
        &|s| s.redirect = Redirect::Hops(4),
        (502, "source.unavailable"),
    );
    assert!(why.contains("redirected more than 3 times"), "{why}");
    let why = failing(
        &|s| s.redirect = Redirect::To("https://10.0.0.1/codeload/x".into()),
        (502, "source.unavailable"),
    );
    // 10.0.0.1 is a download host, but private and not listed.
    assert!(why.contains("allow_private_hosts"), "{why}");
    assert!(
        !w.si.requests()[before..]
            .iter()
            .any(|r| r.host.starts_with("127.0.0.2") || r.target.starts_with("/codeload/x")),
        "a refused redirect was followed"
    );
    // A repository with a link out of the tree, a hard link or a device:
    // refused by the bundle intake.
    let project_files: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(n, d)| (n.as_str(), d.as_slice()))
        .collect();
    for (n, special) in [
        Special::SymlinkOut,
        Special::HardLink("apps/sales/openseat.toml"),
        Special::Device,
    ]
    .into_iter()
    .enumerate()
    {
        let c = sha(&format!("commit-special-{n}"));
        let why = failing(
            &|s| {
                s.branches
                    .insert(("acme/app".into(), "main".into()), c.clone());
                s.archives.insert(
                    c.clone(),
                    tarball_with("top", &project_files, "apps/sales/evil", special),
                );
            },
            (422, "source.rejected"),
        );
        assert!(why.contains("evil"), "{special:?}: {why}");
    }
    let c = sha("commit-hostile");
    failing(
        &|s| {
            s.branches
                .insert(("acme/app".into(), "main".into()), c.clone());
            s.archives.insert(c.clone(), standin::hostile_tarball());
        },
        (422, "source.rejected"),
    );
    let mut big = vec![0u8; 1_500_000];
    getrandom::fill(&mut big).unwrap();
    let d = sha("commit-big");
    failing(
        &|s| {
            s.branches
                .insert(("acme/app".into(), "main".into()), d.clone());
            s.archives
                .insert(d.clone(), tarball("top", &[("apps/sales/blob", &big)]));
        },
        (413, "source.too_large"),
    );
    let zeros = vec![0u8; 5 * 1024 * 1024];
    let e = sha("commit-bomb");
    failing(
        &|s| {
            s.branches
                .insert(("acme/app".into(), "main".into()), e.clone());
            s.archives.insert(
                e.clone(),
                tarball("top", &[("other/zeros", &zeros), ("apps/sales/x", b"x")]),
            );
        },
        (422, "source.rejected"),
    );
    failing(
        &|s| {
            s.branches
                .remove(&("acme/app".to_owned(), "main".to_owned()));
        },
        (422, "source.not_found"),
    );

    // A branch and a tag of one name: the branch. An annotated tag is
    // followed to its commit.
    w.si.with(|s| {
        s.branches
            .insert(("acme/app".into(), "main".into()), a.clone());
        s.tags.insert(("acme/app".into(), "main".into()), b.clone());
        s.tags
            .insert(("acme/app".into(), "v1.0".into()), "f".repeat(40));
        s.tag_objects.insert("f".repeat(40), b.clone());
    });
    let both = deploy_api(&w, &alice, "gh", "acme/app", "main", "apps/sales");
    assert_eq!(both.status, 202, "{}", both.text());
    assert_eq!(both.json()["source"]["commit"], a.as_str());
    set(&alice, "gh", "acme/app", "v1.0", "apps/sales");
    let tagged = deploy_api(&w, &alice, "gh", "acme/app", "v1.0", "apps/sales");
    assert_eq!(tagged.status, 202, "{}", tagged.text());
    assert_eq!(tagged.json()["source"]["commit"], b.as_str());

    // GitLab: a project with groups and a ref with `/` arrive as single
    // encoded components, and only `path` is asked for.
    w.connect(&mut jar, "gl");
    assert_eq!(
        w.page("POST", "/auth/integrations/gl/confirm", &jar, None)
            .status,
        303
    );
    let g = sha("commit-gitlab");
    w.si.with(|s| {
        s.branches
            .insert(("grp/sub/app".into(), "feature/x".into()), g.clone());
        s.archives
            .insert(g.clone(), archive(&files, "app-g-apps-sales"));
    });
    let set_gl = set(&alice, "gl", "grp/sub/app", "feature/x", "apps/sales");
    assert_eq!(set_gl.status, 200, "{}", set_gl.text());
    let before = w.si.requests().len();
    let gl = deploy_api(&w, &alice, "gl", "grp/sub/app", "feature/x", "apps/sales");
    assert_eq!(gl.status, 202, "{}", gl.text());
    let targets: Vec<String> =
        w.si.requests()
            .into_iter()
            .skip(before)
            .map(|r| r.target)
            .collect();
    assert!(
        targets.contains(
            &"/gl/api/v4/projects/grp%2Fsub%2Fapp/repository/branches/feature%2Fx".to_owned()
        ),
        "{targets:?}"
    );
    assert!(targets.iter().any(|t| t == &format!("/gl/api/v4/projects/grp%2Fsub%2Fapp/repository/archive.tar.gz?sha={g}&path=apps%2Fsales")), "{targets:?}");

    // `source clear`; then nothing to deploy from.
    w.cli("alice", &["source", "clear", "--space", "sales"], None)
        .ok();
    let none = deploy_api(&w, &alice, "gl", "grp/sub/app", "feature/x", "apps/sales");
    assert_eq!((none.status, code(&none).as_str()), (409, "source.not_set"));
    let shown = w.api("GET", "/api/v1/spaces/sales/source", &alice, None);
    assert_eq!(
        (shown.status, code(&shown).as_str()),
        (409, "source.not_set")
    );

    // Deleting Bob asks the services to revoke his tokens.
    let bob_tokens = tokens_of(&w, "octo-bob");
    assert_eq!(bob_tokens.len(), 2);
    w.cli("admin", &["admin", "users", "delete", "bob", "--yes"], None)
        .ok();
    let revoked = w.si.with(|s| s.revoked.clone());
    for token in &bob_tokens {
        assert!(revoked.contains(token), "{token} was not revoked");
    }

    // A stopped service.
    set(&alice, "gh", "acme/app", "main", "apps/sales");
    w.si.stop();
    std::thread::sleep(Duration::from_millis(200));
    let stopped = deploy_api(&w, &alice, "gh", "acme/app", "main", "apps/sales");
    assert_eq!(
        (stopped.status, code(&stopped).as_str()),
        (502, "source.unavailable")
    );

    // Removing the integration removes the source that uses it; the
    // service, stopped, cannot revoke the tokens, which is recorded.
    w.cli(
        "admin",
        &["admin", "integrations", "delete", "gh", "--yes"],
        None,
    )
    .ok();
    let gone = w.api("GET", "/api/v1/spaces/sales/source", &alice, None);
    assert_eq!((gone.status, code(&gone).as_str()), (409, "source.not_set"));

    let mut w = w;
    w.hub.stop();
    let events = events_of(&w);
    assert!(events.iter().any(|e| e.kind == "source.set"));
    assert!(events.iter().any(|e| e.kind == "source.fetched"));
    assert!(events.iter().any(|e| e.kind == "connection.started"));
    assert!(
        events
            .iter()
            .any(|e| e.kind == "connection.revoke_failed"
                && e.detail["reason"] == "integration_removed"),
        "{events:?}"
    );
    no_tokens_anywhere(&w, &events);

    // `rotate-keys` seals every value again under the new key (that the
    // values still open is shown in `integrations.rs`).
    let rotated = w.hub.operator(&["rotate-keys"]).ok();
    assert!(rotated.stdout.contains("Added key 2"), "{}", rotated.stdout);
    let keys: Vec<String> = tokio::runtime::Runtime::new().unwrap().block_on(async {
        let layout = openseat_types::paths::Layout::new(w.hub.data_dir(), "/tmp");
        let store = openseat_store::sqlite::SqliteStore::open(&layout.database(), 0)
            .await
            .unwrap();
        let mut keys: Vec<String> = store
            .list_connections()
            .await
            .unwrap()
            .into_iter()
            .map(|c| c.tokens.key_id)
            .collect();
        keys.extend(
            store
                .list_integrations()
                .await
                .unwrap()
                .into_iter()
                .map(|i| i.client_secret_key_id),
        );
        store.close().await;
        keys
    });
    assert!(!keys.is_empty());
    assert!(keys.iter().all(|k| k == "2"), "{keys:?}");
}
