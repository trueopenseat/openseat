//! The dashboard in a real browser (order 037, D3b; DB-21): the exchange
//! for a token through the Hub, the list, a space's page (status, versions,
//! deployments, a followed log), the renewal, and sign-out, against a Hub
//! that serves the dashboard on its own host name. A title that is foreign
//! text with markup, a script and a control character in it must reach the
//! page as text.
//!
//! Needs Node with Playwright and its Chromium, as `e2e_browser.rs` does.
//! Without them the test fails; `OPENSEAT_SKIP_BROWSER_TESTS=1` skips it and
//! says so. The browser is Chromium only; Firefox and WebKit are not run
//! here (DB-21 still owes them).

#[path = "common/browser.rs"]
mod browser;
mod common;
#[path = "common/plain_hub.rs"]
mod plain_hub;

use browser::{drive, require_playwright, skipped};
use openseat_types::project::Visibility;
use plain_hub::PlainHub;
use serde_json::json;

const ON: &str = "[dashboard]\nenabled = true\nhost = \"dash.localhost\"\n";
/// Foreign text: markup, a script, a handler, a control character and a
/// character that turns the text round.
const TITLE: &str = "<img src=x onerror=\"window.__pwned=1\"><script>window.__pwned=2</script>\u{1b}[31m red \u{202e}gnp";

#[test]
fn the_dashboard_signs_in_by_the_exchange_and_shows_a_space_with_foreign_text_as_text() {
    if skipped() {
        return;
    }
    require_playwright();
    let hub = PlainHub::start(ON);
    let alice = hub.person("alice", "publisher");
    let id = hub.add_space(
        "report",
        "alice",
        Visibility::Private,
        Some(TITLE),
        "static",
        1,
    );
    // A version and a deployment, so that the tables have rows. The
    // interpreter's name is foreign text too.
    hub.runtime.block_on(async {
        use openseat_store::conformance::{bundle, deployment, version};
        use openseat_store::repo::{DeploymentRepo, SpaceRepo, UserRepo};
        let space = hub.app.store.space(id).await.unwrap().unwrap();
        let owner = hub.app.store.user_by_name("alice").await.unwrap().unwrap();
        let bundle = bundle(&space, &"a".repeat(64));
        hub.app.store.insert_bundle(&bundle).await.unwrap();
        let mut made = version(&bundle);
        made.interpreter_version = Some("<b>3.13</b>".to_owned());
        hub.app.store.insert_version(&made).await.unwrap();
        hub.app
            .store
            .lock_space(&deployment(&bundle, &owner))
            .await
            .unwrap();
    });
    let seen = drive(
        "dashboard.cjs",
        &json!({
            "hub": hub.origin(),
            "dashboard": format!("http://dash.localhost:{}", hub.port),
            "cookie": alice.cookie,
            "space": "report",
            "title": TITLE,
        }),
        String::new,
    );
    eprintln!("browser: Chromium {}", seen["browser"]);
    assert_eq!(seen["ok"], true, "{seen:#}");

    // The exchange left nothing in the address or the storage; the token is
    // in memory only.
    let hash = seen["hash_after_exchange"].as_str().unwrap();
    assert!(
        !hash.contains("code=") && !hash.contains("state="),
        "{hash}"
    );
    let storage = &seen["storage"];
    for key in ["local", "session", "cookie"] {
        let text = storage[key].as_str().unwrap();
        assert!(!text.contains("osd_"), "{key}: {text}");
    }
    assert_eq!(storage["local"], "{}");
    // The secret and the state kept for the trip through the Hub are gone
    // once the first call has worked: nothing is left in the session storage.
    assert_eq!(storage["session"], "{}", "{storage}");
    assert_eq!(storage["cookie"], "");

    // The foreign text is text: no element made from it, no handler, no script
    // ran, and the control character is a visible mark.
    let foreign = &seen["foreign_elements"];
    assert_eq!(foreign["images"], 0, "{foreign}");
    assert_eq!(foreign["scripts_in_body"], 0, "{foreign}");
    assert_eq!(foreign["handlers"], 0, "{foreign}");
    assert!(foreign["pwned"].is_null(), "{foreign}");
    let cell = seen["title_cell"]
        .as_str()
        .expect("the title is in the list");
    assert!(
        cell.contains("<img src=x onerror=\"window.__pwned=1\">"),
        "{cell}"
    );
    assert!(cell.contains("<script>window.__pwned=2</script>"), "{cell}");
    assert!(
        !cell.contains('\u{1b}') && cell.contains('\u{241b}'),
        "{cell:?}"
    );
    assert!(!cell.contains('\u{202e}'), "{cell:?}");

    // The screens have addresses; a reload comes back to the same one.
    assert!(
        seen["status_url"]
            .as_str()
            .unwrap()
            .ends_with("#/spaces/report"),
        "{seen}"
    );
    assert!(
        seen["tab_logs_url"]
            .as_str()
            .unwrap()
            .ends_with("#/spaces/report/logs")
    );
    assert_eq!(seen["after_reload_url"], seen["tab_logs_url"]);
    let versions = seen["tab_versions"].as_str().unwrap();
    assert!(
        versions.contains("<b>3.13</b>") && !versions.contains("No version yet."),
        "{versions}"
    );
    let deployments = seen["tab_deployments"].as_str().unwrap();
    assert!(
        deployments.contains("queued") && !deployments.contains("No deployment yet."),
        "{deployments}"
    );
    assert_eq!(seen["version_bold_elements"], 0);
    assert!(
        seen["deployment_page"]
            .as_str()
            .unwrap()
            .contains("The log has ended."),
        "{seen}"
    );
    assert!(
        seen["status_text"]
            .as_str()
            .unwrap()
            .contains("Nothing is deployed yet.")
    );

    // The old token was renewed before the next call: exactly once for the one
    // token, and nothing at 320 pixels runs off the page.
    assert_eq!(seen["renewals_after_the_forced_one"], 1, "{seen}");
    assert!(seen["overflow_at_320"].as_i64().unwrap() <= 0, "{seen}");

    // Probes from the page itself: each is refused by the page's policy.
    let probes = &seen["probes"];
    for name in ["innerHTML", "eval", "script_src", "new_function"] {
        assert_ne!(probes[name], "allowed", "{name}: {probes}");
    }
    // The page's policy stopped nothing it needs and nothing was reported.
    assert_eq!(seen["policy_violations"], json!([]), "{seen}");
    assert_eq!(seen["console_errors_before_probes"], json!([]), "{seen}");
    // What the Hub was told of: the probes only, never what the page needs.
    for v in hub.app.dashboard.violations() {
        assert!(
            matches!(
                v.directive.as_str(),
                "require-trusted-types-for" | "script-src" | "script-src-elem" | "trusted-types"
            ),
            "{v:?}"
        );
    }
    // Three calls that come while a renewal is under way wait for it, and the
    // one token is renewed once.
    let queued = &seen["queued"];
    assert_eq!(
        queued["statuses"],
        json!(["fulfilled", "fulfilled", "fulfilled"]),
        "{queued}"
    );
    assert_eq!(queued["renewals"], 1, "{queued}");
    assert!(queued["ms"].as_f64().unwrap() >= 500.0, "{queued}");
    // A renewal whose answer was lost is not sent again: one request, one
    // trip through the Hub for the three calls that waited, a new token, and
    // nothing left in the session storage.
    let lost = &seen["lost"];
    assert_eq!(lost["renewals"], 1, "{lost}");
    assert_eq!(lost["trips"], 1, "{lost}");
    assert_eq!(lost["has_token"], true, "{lost}");
    assert_eq!(lost["session_storage"], "{}", "{lost}");
    // A Hub that keeps refusing the token: three trips, then the page says so
    // and leaves nothing in storage.
    let looped = &seen["loop"];
    assert_eq!(looped["trips"], 3, "{looped}");
    assert_eq!(looped["again_button"], 1, "{looped}");
    assert_eq!(looped["session_storage"], "{}", "{looped}");
    // An address that is not valid text is no screen; the skip link keeps its
    // target.
    assert!(
        seen["bad_route_text"]
            .as_str()
            .unwrap()
            .contains("There is no such screen."),
        "{seen}"
    );
    assert_eq!(seen["skip_href"], "#main", "{seen}");
    // A log: one text node per line, the oldest dropped, drawn once a frame.
    let log = &seen["log_view"];
    assert_eq!(log["frames"], 1, "{log}");
    assert_eq!(log["count"], 5, "{log}");
    assert_eq!(
        log["text"], "line 8\nline 9\nline 10\nline 11\nline 12\n",
        "{log}"
    );
    assert_eq!(log["only_text_nodes"], true, "{log}");
    assert_eq!(log["kept_nodes"], true, "{log}");
    assert_eq!(log["last"], "line 13\n", "{log}");
    assert_eq!(log["empty_at_start"], false, "{log}");
    assert_eq!(log["empty_after"], true, "{log}");
    assert_eq!(seen["signed_out_url"], format!("{}/", hub.origin()));
}
