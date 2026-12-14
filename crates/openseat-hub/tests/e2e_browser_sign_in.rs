//! Sign-in through a provider and `openseat login` in a real browser
//! (gates G-1 and G-2): the Hub's sign-in page with its link to the
//! provider, the way there and back, and the device page where a person
//! types the code of `openseat login` and approves it. The provider is the
//! test provider of `sign_in.rs`; the Hub and the client are the real
//! programs.
//!
//! Needs Node with Playwright and its Chromium, as `e2e_browser.rs` does.
//! Without them the test fails; `OPENSEAT_SKIP_BROWSER_TESTS=1` skips it
//! and says so.

#[path = "common/browser.rs"]
mod browser;
mod common;
#[path = "common/idp.rs"]
mod idp;

use browser::{drive, require_playwright, skipped};
use common::{CliLogin, Hub, cli_command, run};
use idp::{CLIENT_ID, CLIENT_SECRET, Idp, Person};
use serde_json::json;
use std::os::unix::fs::PermissionsExt;

/// A Hub with the test provider as `corp`, which creates accounts for
/// members of `data-team`.
fn hub_with(idp: &Idp) -> Hub {
    let issuer = idp.issuer();
    Hub::with_config(|dir, port| {
        let secret = dir.join("client-secret");
        std::fs::write(&secret, format!("{CLIENT_SECRET}\n")).unwrap();
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
        format!(
            "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:{port}\"\n\
             data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
             [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
             [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3\"\n\
             [[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n\n[safeguards]\nallow_unprotected = true\n\
             [[auth.providers]]\nid = \"corp\"\nname = \"Example Corp\"\ntype = \"oidc\"\n\
             issuer = \"{issuer}\"\nclient_id = \"{CLIENT_ID}\"\nclient_secret_file = \"{1}\"\n\
             create_accounts = [\"data-team\"]\n",
            dir.display(),
            secret.display()
        )
    })
}

#[test]
fn a_browser_signs_in_through_a_provider_and_approves_openseat_login_on_the_device_page() {
    if skipped() {
        return;
    }
    require_playwright();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let idp = Idp::start(&runtime);
    idp.person(Person::new("sub-ada", 1001, "ada", &["data-team"]));
    // Whoever the browser sends to the provider signs in as ada.
    idp.next_user("sub-ada");
    let mut hub = hub_with(&idp);
    hub.operator(&["init-admin"]).ok();
    hub.start();

    // `openseat login` asks for a code before anyone opens a browser.
    let config_dir = hub.dir.path().join("cli").join("ada");
    let login = CliLogin::start(&config_dir, &hub.hub_origin(), &["--label", "ada's laptop"]);
    let seen = drive(
        "sign_in.cjs",
        &json!({
            "hub": hub.hub_origin(),
            "provider": "Example Corp",
            "user_code": login.user_code,
        }),
        || hub.log(),
    );
    eprintln!("browser: {} {}", seen["browser_name"], seen["browser"]);

    // --- the sign-in page, the provider and back ---
    assert_eq!(seen["sign_in_page_has_form"], true, "{seen}");
    let visited: Vec<&str> = seen["provider_navigations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    let hub_origin = hub.hub_origin();
    let at = |prefix: &str| visited.iter().position(|url| url.starts_with(prefix));
    let begun = at(&format!("{hub_origin}/auth/signin/corp?return=%2F"));
    let provider = at(&format!("{}/authorize?", idp.issuer()));
    let callback = at(&format!("{hub_origin}/auth/callback/corp?code="));
    assert!(
        begun.is_some() && begun < provider && provider < callback,
        "the browser did not go to the provider and back: {visited:?}"
    );
    assert_eq!(seen["landed_url"], format!("{hub_origin}/"));
    assert!(
        seen["landed_text"]
            .as_str()
            .unwrap()
            .contains("signed in as ada"),
        "{seen}"
    );
    // The session is in a cookie no script reads; the flow's cookie is
    // gone once the callback took it.
    let cookies = seen["provider_cookies"].as_array().unwrap();
    let session = cookies
        .iter()
        .find(|c| c["name"] == "openseat_session")
        .unwrap_or_else(|| panic!("no session cookie: {cookies:?}"));
    assert_eq!(session["httpOnly"], true, "{session}");
    assert_eq!(session["sameSite"], "Lax", "{session}");
    assert!(
        !cookies.iter().any(|c| c["name"] == "openseat_flow"),
        "{cookies:?}"
    );
    assert_eq!(seen["provider_script_visible_cookies"], "", "{seen}");

    // --- the device page ---
    let sign_in = seen["device_sign_in_url"].as_str().unwrap();
    assert!(
        sign_in.starts_with(&format!("{hub_origin}/auth/signin?return=%2Fauth%2Fdevice")),
        "{sign_in}"
    );
    let asked = seen["approval_page_text"].as_str().unwrap();
    for shown in ["ada's laptop", "supplied by the requester", "127.0.0.1"] {
        assert!(asked.contains(shown), "{shown}: {asked}");
    }
    let done = login.finish();
    assert_eq!(done.code, 0, "{}", done.all());
    assert!(done.stdout.contains("as ada."), "{}", done.all());
    let whoami = run(cli_command(&config_dir, &["whoami"]), None).ok();
    assert!(whoami.stdout.contains("user:    ada"), "{}", whoami.stdout);
    drop(runtime);
}
