//! `content.mode = "host"` in a real browser, over TLS (gate G-6): the
//! content session made with the "Continue" button of the Hub's hand-over
//! page, spaces and an alias under their prefix with their files, a
//! WebSocket, cookies and a redirect, and the attack the hand-over page
//! exists to stop, tried from a page on the content host.
//!
//! The Hub serves TLS itself, with a certificate the test makes for
//! `localhost` and `content.test`. The client trusts it through
//! `SSL_CERT_FILE`; the browser is told to accept certificate errors. Over
//! TLS the Hub's cookies are `Secure` and carry the `__Host-` prefix, as
//! in production; over plain HTTP they would not.
//!
//! Needs what `e2e_browser.rs` needs: uv, Python, the package index, and
//! Node with Playwright and its Chromium. Without the last two the tests
//! fail; `OPENSEAT_SKIP_BROWSER_TESTS=1` skips them and says so.

#[path = "common/browser.rs"]
mod browser;
mod common;

use browser::{drive, require_playwright, skipped};
use common::{
    ADMIN_PASSWORD, Hub, PYTHON, Ran, cli_command, find_uv, project, python_version, run,
};
use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const CONTENT_HOST: &str = "content.test";
const ALICE_PASSWORD: &str = "alice has a long password";
const BOB_PASSWORD: &str = "bob has a long password too";
const KIT: &str = "kit";
const SHINY: &str = "shiny-fixture";
const STREAMLIT: &str = "streamlit-fixture";
const API: &str = "api-fixture";
const ALIAS: &str = "shop";

/// A Hub in `host` mode that serves TLS with a certificate of the test's.
struct TlsHub {
    hub: Hub,
    /// The certificate, which the client is told to trust.
    cert: PathBuf,
}

impl TlsHub {
    fn new() -> TlsHub {
        let hub = Hub::with_config(|dir, port| {
            let made = rcgen::generate_simple_self_signed(vec![
                "localhost".to_owned(),
                CONTENT_HOST.to_owned(),
            ])
            .unwrap();
            std::fs::write(dir.join("tls.pem"), made.cert.pem()).unwrap();
            let key = dir.join("tls.key");
            std::fs::write(&key, made.key_pair.serialize_pem()).unwrap();
            std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
            let root = dir.display();
            format!(
                "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:{port}\"\n\
                 data_dir = \"{root}/data\"\nkeys_dir = \"{root}/keys\"\n\
                 tls_cert = \"{root}/tls.pem\"\ntls_key = \"{root}/tls.key\"\n\n\
                 [content]\nmode = \"host\"\nhost = \"{CONTENT_HOST}\"\n\
                 tls_cert = \"{root}/tls.pem\"\ntls_key = \"{root}/tls.key\"\n\n\
                 [tools]\nuv = \"{}\"\n\n\
                 [[interpreters.python]]\nversion = \"{}\"\npath = \"{PYTHON}\"\n\n\
                 [[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n\n[safeguards]\nallow_unprotected = true\n",
                find_uv().display(),
                python_version(),
            )
        });
        let cert = hub.dir.path().join("tls.pem");
        TlsHub { hub, cert }
    }

    fn origin(&self) -> String {
        format!("https://localhost:{}", self.hub.port)
    }

    fn content_origin(&self) -> String {
        format!("https://{CONTENT_HOST}:{}", self.hub.port)
    }

    /// The real client, trusting the test's certificate.
    fn cli(&self, profile: &str, cwd: Option<&Path>, args: &[&str], stdin: Option<&str>) -> Ran {
        let mut command = cli_command(&self.hub.dir.path().join("cli").join(profile), args);
        command
            .env("SSL_CERT_FILE", &self.cert)
            .env_remove("SSL_CERT_DIR");
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        run(command, stdin)
    }

    fn login(&self, profile: &str, user: &str, otp: &str, password: &str, admin: bool) {
        let server = self.origin();
        let mut args = vec![
            "login",
            "--server",
            &server,
            "--username",
            user,
            "--password-stdin",
        ];
        if admin {
            args.push("--admin");
        }
        self.cli(profile, None, &args, Some(&format!("{otp}\n{password}\n")))
            .ok();
    }

    /// Starts the Hub, signs the administrator in, and makes the publisher
    /// Alice.
    fn started() -> TlsHub {
        let mut hub = TlsHub::new();
        let otp = hub
            .hub
            .operator(&["init-admin"])
            .ok()
            .stdout
            .trim()
            .to_owned();
        // Plain HTTP cannot ask a TLS listener; the log says when it
        // listens.
        hub.hub
            .start_until(|hub| hub.log().contains("listening on"));
        assert!(
            hub.hub.log().contains(&format!("Hub at {}", hub.origin())),
            "{}",
            hub.hub.log()
        );
        hub.login("admin", "admin", &otp, ADMIN_PASSWORD, true);
        hub.add_user("alice", "publisher", ALICE_PASSWORD);
        hub
    }

    /// Makes an account and signs it in with the client.
    fn add_user(&self, name: &str, role: &str, password: &str) {
        let made = self
            .cli(
                "admin",
                None,
                &["--json", "admin", "users", "create", name, "--role", role],
                None,
            )
            .ok();
        let user: Value = serde_json::from_str(&made.stdout).unwrap();
        let otp = user["one_time_password"].as_str().unwrap();
        self.login(name, name, otp, password, false);
    }

    fn deploy(&self, fixture: &str, space: &str) -> PathBuf {
        let dir = project(&self.hub, fixture, space);
        self.cli("alice", Some(&dir), &["init"], None).ok();
        let deployed = self.cli("alice", Some(&dir), &["deploy"], None).ok();
        let url = format!("{}/s/{space}/", self.content_origin());
        assert!(deployed.all().contains(&url), "{}", deployed.all());
        dir
    }

    fn drive(&self, input: &Value) -> Value {
        let seen = drive("host_mode.cjs", input, || self.hub.log());
        eprintln!("browser: {} {}", seen["browser_name"], seen["browser"]);
        seen
    }
}

/// The cookie of this name as the browser holds it.
fn cookie<'a>(cookies: &'a Value, name: &str) -> &'a Value {
    cookies
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == name)
        .unwrap_or_else(|| panic!("the browser holds no cookie {name}: {cookies:#}"))
}

/// The cookies whose names start with `prefix`.
fn cookies_named<'a>(cookies: &'a Value, prefix: &str) -> Vec<&'a Value> {
    cookies
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["name"].as_str().unwrap().starts_with(prefix))
        .collect()
}

/// What the flow through the "Continue" button must have looked like for
/// the page `asked`.
fn assert_flow(flow: &Value, callbacks: &Value, hub: &TlsHub, asked: &str) {
    let sign_in = flow["sign_in_url"].as_str().unwrap();
    assert!(
        sign_in.starts_with(&format!("{}/auth/signin?", hub.origin())),
        "a browser without a session was not sent to the Hub's sign-in page: {sign_in}"
    );
    let handover = flow["handover_url"].as_str().unwrap();
    assert!(
        handover.starts_with(&format!("{}/auth/authorize?", hub.origin())),
        "{handover}"
    );
    // The code is in no address the browser visited.
    assert!(!handover.contains("code="), "{handover}");
    assert_eq!(
        flow["handover_form_action"],
        format!("{}/.openseat/callback", hub.content_origin())
    );
    assert_eq!(flow["landed_url"], asked, "{flow}");
    // The browser posted the form once, with the code in its body and
    // the Hub's origin in `Origin`: what the content host takes.
    let callbacks = callbacks.as_array().unwrap();
    assert_eq!(callbacks.len(), 1, "{callbacks:?}");
    assert_eq!(callbacks[0]["method"], "POST");
    assert_eq!(callbacks[0]["body_has_code"], true);
    assert_eq!(callbacks[0]["origin"], hub.origin().as_str());
}

#[test]
fn over_tls_a_browser_opens_spaces_and_an_alias_in_host_mode_with_the_continue_button() {
    if skipped() {
        return;
    }
    if browser::skipped_without_names("this test") {
        return;
    }
    require_playwright();
    let hub = TlsHub::started();
    hub.deploy("per-user", KIT);
    hub.deploy("shiny-python", SHINY);
    hub.deploy("streamlit", STREAMLIT);
    hub.cli("alice", None, &["addresses", "add", KIT, ALIAS], None)
        .ok();
    let content = hub.content_origin();
    let seen = hub.drive(&json!({
        "part": "viewer",
        "hub": hub.origin(),
        "content": content,
        "kit": format!("/s/{KIT}/"),
        "shiny": format!("/s/{SHINY}/"),
        "streamlit": format!("/s/{STREAMLIT}/"),
        "alias": format!("/{ALIAS}/"),
        "user": "alice",
        "password": ALICE_PASSWORD,
        "hosts": [CONTENT_HOST],
    }));

    // --- the content session through the hand-over page ---
    let kit = format!("{content}/s/{KIT}/");
    assert_flow(
        &seen["flow"],
        &seen["callbacks"],
        &hub,
        &format!("{kit}?from=browser"),
    );
    let landed: Value = serde_json::from_str(seen["flow"]["landed_text"].as_str().unwrap())
        .unwrap_or_else(|e| panic!("{e}: {seen}"));
    assert_eq!(landed["fixture"], "per-user");
    assert_eq!(landed["base_path"], format!("/s/{KIT}"));
    assert_eq!(landed["url"], kit.as_str());

    // --- cookies as the browser stores them ---
    let cookies = &seen["cookies_after_sign_in"];
    let session = cookie(cookies, "__Host-openseat_content");
    assert_eq!(session["domain"], CONTENT_HOST, "{session}");
    assert_eq!(session["path"], "/", "{session}");
    assert_eq!(session["httpOnly"], true, "{session}");
    assert_eq!(session["secure"], true, "{session}");
    assert_eq!(session["sameSite"], "Lax", "{session}");
    let signed_in = cookie(cookies, "__Host-openseat_session");
    assert_eq!(signed_in["domain"], "localhost", "{signed_in}");
    assert_eq!(signed_in["httpOnly"], true, "{signed_in}");
    assert_eq!(signed_in["secure"], true, "{signed_in}");
    // No cookie of the Hub's has a name without its prefix, and no state
    // cookie was set on the content host.
    for c in cookies.as_array().unwrap() {
        let name = c["name"].as_str().unwrap();
        assert!(
            !name.starts_with("openseat_") && !name.contains("openseat_state"),
            "{c}"
        );
    }
    assert_eq!(seen["script_visible_cookies"], "", "{seen}");
    // The application's own cookies are beneath its prefix and on the
    // content host only; a script sees them, and still no cookie of the
    // Hub's.
    let after = &seen["cookies_after_spaces"];
    for name in ["theme", "basket"] {
        let set = cookie(after, name);
        assert_eq!(set["path"], format!("/s/{KIT}/"), "{set}");
        assert_eq!(set["domain"], CONTENT_HOST, "{set}");
    }
    let visible = seen["script_visible_cookies_after_app"].as_str().unwrap();
    assert!(visible.contains("basket=3"), "{visible}");
    assert!(!visible.contains("openseat"), "{visible}");

    // --- a redirect by a path of the application's own ---
    assert_eq!(seen["redirect_landed_url"], format!("{kit}landing"));

    // --- Shiny: its files and its WebSocket under the prefix ---
    let shiny = format!("{content}/s/{SHINY}/");
    assert_eq!(seen["shiny_url"], shiny.as_str());
    assert_eq!(seen["shiny_answer"], "computed:21");
    let files = seen["shiny_files"].as_array().unwrap();
    assert!(
        files.len() > 3,
        "the page loaded no files of its own: {files:?}"
    );
    for file in files {
        let url = file["url"].as_str().unwrap();
        assert!(url.starts_with(&shiny), "a file outside the prefix: {file}");
        assert!(file["status"].as_u64().unwrap() < 400, "{file}");
    }
    let sockets = seen["shiny_websockets"].as_array().unwrap();
    let socket = sockets
        .iter()
        .find(|s| {
            s["url"].as_str().unwrap().starts_with(&format!(
                "wss://{CONTENT_HOST}:{}/s/{SHINY}/websocket",
                hub.hub.port
            ))
        })
        .unwrap_or_else(|| panic!("no WebSocket under the prefix: {sockets:?}"));
    assert!(socket["received"].as_u64().unwrap() >= 2, "{socket}");
    assert!(socket["sent"].as_u64().unwrap() >= 2, "{socket}");
    // The routing cookie is the space's own, under its prefix.
    let routes = cookies_named(after, "__Secure-openseat_route_");
    assert!(
        routes
            .iter()
            .any(|r| r["path"] == format!("/s/{SHINY}/") && r["httpOnly"] == true),
        "{routes:?}"
    );

    // --- Streamlit under the prefix, without being told it ---
    assert_eq!(seen["streamlit_url"], format!("{content}/s/{STREAMLIT}/"));
    let wanted = format!(
        "wss://{CONTENT_HOST}:{}/s/{STREAMLIT}/_stcore/stream",
        hub.hub.port
    );
    let streams = seen["streamlit_websockets"].as_array().unwrap();
    assert!(
        streams.iter().any(|url| url.as_str() == Some(&wanted)),
        "{streams:?}"
    );

    // --- the alias, from a browser without a session ---
    let alias = format!("{content}/{ALIAS}/");
    assert_flow(&seen["alias_flow"], &seen["alias_callbacks"], &hub, &alias);
    let landed: Value =
        serde_json::from_str(seen["alias_flow"]["landed_text"].as_str().unwrap()).unwrap();
    assert_eq!(landed["fixture"], "per-user");
    assert_eq!(seen["alias_redirect_landed_url"], format!("{alias}landing"));
    let alias_cookies = &seen["alias_cookies"];
    for name in ["theme", "basket"] {
        assert_eq!(cookie(alias_cookies, name)["path"], format!("/{ALIAS}/"));
    }
    assert_eq!(
        cookie(alias_cookies, "__Host-openseat_content")["httpOnly"],
        true
    );

    // What the browser objected to: nothing of the Hub's own pages.
    let errors = seen["console_errors"].as_array().unwrap();
    assert!(
        !errors.iter().any(|e| {
            let e = e.as_str().unwrap();
            e.contains("Content Security Policy") || e.contains("form-action")
        }),
        "{errors:?}"
    );
}

/// The review's attack on `host` mode, from a real browser: a publisher's
/// page on the content host, open in the viewer's browser, tries to get
/// the code the Hub issues for the viewer in a flow the publisher started.
#[test]
fn over_tls_a_page_on_the_content_host_cannot_get_the_viewer_s_code_in_a_browser() {
    if skipped() {
        return;
    }
    if browser::skipped_without_names("this test") {
        return;
    }
    require_playwright();
    let hub = TlsHub::started();
    hub.deploy("per-user", KIT);
    hub.deploy("fastapi", API);
    // Bob may open both spaces of the publisher Alice.
    hub.add_user("bob", "viewer", BOB_PASSWORD);
    for space in [KIT, API] {
        hub.cli(
            "alice",
            None,
            &[
                "access", "grant", "--user", "bob", "--role", "viewer", "--space", space,
            ],
            None,
        )
        .ok();
    }
    let content = hub.content_origin();
    let seen = hub.drive(&json!({
        "part": "attack",
        "hub": hub.origin(),
        "content": content,
        "kit": format!("/s/{KIT}/"),
        "api": format!("/s/{API}/"),
        "user": "bob",
        "password": BOB_PASSWORD,
        "hosts": [CONTENT_HOST],
    }));

    // The publisher's own flow leads to the Hub.
    assert_eq!(seen["publisher_flow_status"], 302, "{seen}");
    let authorize = seen["publisher_authorize"].as_str().unwrap();
    assert!(
        authorize.starts_with(&format!("{}/auth/authorize?", hub.origin())),
        "{authorize}"
    );
    // Bob opened Alice's page as any space is opened.
    let api = format!("{content}/s/{API}/");
    assert_flow(
        &seen["viewer_flow"],
        &json!([{"method": "POST", "body_has_code": true, "origin": hub.origin()}]),
        &hub,
        &api,
    );
    assert_eq!(seen["viewer_has_content_session"], true, "{seen}");
    assert_eq!(seen["publisher_page_url"], api.as_str());

    // The control: the page reads its own space. Without it the refusals
    // below would prove nothing.
    let reads = &seen["reads"];
    eprintln!("what each attempt to read the hand-over page got: {reads:#}");
    assert_eq!(reads["own_space"]["read"], true, "{reads}");
    assert_eq!(reads["own_space"]["got"], true, "{reads}");
    // The window opened, and the Hub issued the viewer a code in it ...
    assert!(
        seen["popup_url"]
            .as_str()
            .unwrap()
            .starts_with(&format!("{}/auth/authorize?", hub.origin())),
        "{seen}"
    );
    assert_eq!(seen["popup_has_code"], true, "{seen}");
    // ... and the page that opened it cannot read it in any way.
    for attempt in [
        "window_location",
        "window_document",
        "fetch_handover",
        "fetch_handover_no_cors",
        "frame_handover",
    ] {
        assert_eq!(
            reads[attempt]["read"], false,
            "the publisher's page got through with `{attempt}`: {}",
            reads[attempt]
        );
    }
    // `Cross-Origin-Opener-Policy` cut the window off from its opener.
    assert_eq!(reads["opener_sees_closed"], true, "{reads}");
    // The frame was refused by the browser: it shows its own error page,
    // not the Hub's.
    let errors = seen["console_errors"].as_array().unwrap();
    assert!(
        errors.iter().any(|e| {
            let e = e.as_str().unwrap();
            // Chromium names the framed address ("Framing '<hub>/' violates
            // ..."); Firefox says that the page's settings blocked a
            // resource (frame-ancestors) and names no address.
            let says_it = e.starts_with(&format!("Framing '{}/'", hub.origin()))
                || e.contains("Content-Security-Policy:") && e.contains("(frame-ancestors)");
            says_it && e.contains("frame-ancestors 'none'") && e.contains("blocked")
        }),
        "the browser did not say it refused the frame: {errors:?}"
    );
    let frames = seen["frame_urls"].as_array().unwrap();
    assert!(
        !frames
            .iter()
            .any(|f| f.as_str().unwrap().starts_with(&hub.origin())),
        "a frame shows the Hub's page: {frames:?}"
    );

    // A form with the viewer's code, posted by the page: the browser said
    // where it came from, and the content host refused it.
    let posted = seen["forged_callbacks"].as_array().unwrap();
    assert_eq!(posted.len(), 1, "{posted:?}");
    assert_eq!(posted[0]["origin"], content.as_str());
    assert_eq!(
        seen["forged_landed_url"],
        format!("{content}/.openseat/refused")
    );
    assert!(
        seen["forged_text"]
            .as_str()
            .unwrap()
            .contains("did not complete"),
        "{seen}"
    );
    // The browser's content session is the one it had: the form set none.
    assert_eq!(seen["session_unchanged_after_forged"], true, "{seen}");
    // The code was used up by that: the viewer's own button now fails too.
    assert_eq!(
        seen["popup_after_continue_url"],
        format!("{content}/.openseat/refused")
    );
    assert_eq!(seen["session_unchanged_at_end"], true, "{seen}");
}
