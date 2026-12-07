//! Variants for real (stage 3d, piece 3d.2-C, G-2): the `openseat-hub`
//! binary with the testing-only `process` backend, the `openseat` CLI, and
//! an operator's job type that writes a page from its parameters. A
//! variant's run publishes the variant's own page at its address; the
//! space's address still serves the default; the access check comes before
//! any lookup of a variant, in `subdomain` and in `host` mode. Hostile
//! values given as a variant's values arrive as those exact strings.
//!
//! Needs bash, uv on the `PATH` and Python at `/usr/local/bin/python3`, as
//! every Hub of these tests does. Nothing is fetched from the network.
//!
//! Part of the neutral suite: with `OPENSEAT_TEST_BACKEND=systemd` it runs
//! on the systemd backend (`scripts/host-tests.sh neutral`).

mod common;
#[path = "common/types_dir.rs"]
mod types_dir;

use common::{ADMIN_PASSWORD, Hub, Ran, Reply, http};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::Duration;

const LONG: Duration = Duration::from_secs(120);
const SPACE: &str = "report";
const BOB_PASSWORD: &str = "bob has a long password";
const CONTENT_HOST: &str = "content.test";

/// A job type of the operator's: its run writes `index.html` and
/// `site_libs/app.js` into the output directory from the values it gets.
const PAGE_STAR: &str = r#"content_type(name = "page", api_version = 1, definition_version = "1.0.0",
             kind = "job")

def detect(bundle):
    return None

def plan(ctx):
    return job_plan(
        environment = no_environment(),
        run = run(command = ["/bin/bash", "./render.sh", "{output}"]),
        outputs = outputs(),
        run_on_deploy = True,
        params = params_env() if ctx.params else None,
    )
"#;

/// Writes the page, with a relative script, and each value of a `note`
/// parameter into a file of its own, byte for byte.
const RENDER: &str = r#"#!/bin/bash
set -eu
out="$1"
# A value with which the rendering fails, for a variant with no output.
if [ "$OPENSEAT_PARAM_region" = "FAIL" ]; then exit 3; fi
mkdir -p "$out/site_libs"
printf '<html><head><script src="site_libs/app.js"></script></head><body><p>region=%s variant=%s</p></body></html>\n' \
    "$OPENSEAT_PARAM_region" "${OPENSEAT_VARIANT:-}" > "$out/index.html"
printf 'var region = "%s";\n' "$OPENSEAT_PARAM_region" > "$out/site_libs/app.js"
for name in $(env | sed -n 's/^OPENSEAT_PARAM_\(note[0-9]*\)=.*/\1/p'); do
    var="OPENSEAT_PARAM_$name"
    printf '%s' "${!var}" > "$out/$name.txt"
done
"#;

/// The hostile values of the verification plan (G-1), given here as a
/// variant's values. `note0` is `"; touch MARKER; "`.
const HOSTILE: [&str; 10] = [
    "\"; touch MARKER; \"",
    "--output-dir=/etc",
    "../../secret",
    "---",
    "!!python/object:os.system",
    "!expr file.create(\"x\")",
    "`r file.create(\"x\")`",
    "'''",
    "$(touch x)",
    "{a: b}",
];

struct Site {
    hub: Hub,
    _types: tempfile::TempDir,
    host_mode: bool,
}

fn add_user(hub: &Hub, name: &str, role: &str, password: &str) {
    let made = hub
        .cli(
            "admin",
            None,
            &["--json", "admin", "users", "create", name, "--role", role],
            None,
        )
        .ok();
    let user: Value = serde_json::from_str(&made.stdout).unwrap();
    let otp = user["one_time_password"].as_str().expect("shown once");
    hub.login(name, name, otp, Some(password), false).ok();
}

impl Site {
    /// A Hub with the `page` type, the administrator signed in, and `bob`,
    /// a viewer with no access to the space.
    fn start(host_mode: bool) -> Site {
        let mut hub = if host_mode {
            Hub::with_content(&format!("mode = \"host\"\nhost = \"{CONTENT_HOST}\"\n"))
        } else {
            Hub::new()
        };
        let holder = types_dir::new();
        std::fs::write(holder.path().join("page.star"), PAGE_STAR).unwrap();
        // A new file takes the mode of the process's umask, which on some
        // hosts leaves it open to the group; the Hub skips a definition
        // others can write.
        std::fs::set_permissions(
            holder.path().join("page.star"),
            <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o644),
        )
        .unwrap();
        let mut config = std::fs::read_to_string(hub.config_path()).unwrap();
        // A mail server that is never reached: no run here is mailed,
        // and mail settings can be set only on a Hub that has one.
        config.push_str(&format!(
            "\n[content_types]\ndir = \"{}\"\n\n[email]\nhost = \"127.0.0.1\"\nport = {}\n\
             encryption = \"none\"\nfrom = \"Hub <hub@example.com>\"\n\
             allowed_domains = [\"example.com\"]\n",
            holder.path().display(),
            common::free_port()
        ));
        std::fs::write(hub.config_path(), config).unwrap();
        let otp = hub.operator(&["init-admin"]).ok().stdout.trim().to_owned();
        hub.start();
        hub.login("admin", "admin", &otp, Some(ADMIN_PASSWORD), true)
            .ok();
        add_user(&hub, "bob", "viewer", BOB_PASSWORD);
        add_user(&hub, "carol", "publisher", BOB_PASSWORD);
        Site {
            hub,
            _types: holder,
            host_mode,
        }
    }

    fn admin(&self, cwd: Option<&Path>, args: &[&str]) -> Ran {
        self.hub.cli("admin", cwd, args, None)
    }

    fn api(&self, method: &str, path: &str, json: Option<&str>) -> Reply {
        self.hub
            .api(method, path, Some(&self.hub.token("admin")), json)
    }

    /// A project of the `page` type with the given extra project file text.
    fn project(&self, extra: &str) -> PathBuf {
        let dir = self.hub.dir.path().join("projects").join(SPACE);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("render.sh"), RENDER).unwrap();
        std::fs::write(
            dir.join("openseat.toml"),
            format!(
                "schema_version = 1\n\n[space]\nname = \"{SPACE}\"\ntype = \"page\"\n\n\
                 [params.region]\ntype = \"string\"\ndefault = \"EMEA\"\n{extra}"
            ),
        )
        .unwrap();
        dir
    }

    /// Deploys, and waits until the runs the activation queued (the
    /// default's and each variant's refresh) have ended.
    fn deploy(&self, dir: &Path) -> Ran {
        let ran = self.admin(Some(dir), &["deploy"]);
        assert_eq!(ran.code, 0, "the deployment failed:\n{}", ran.all());
        self.hub
            .wait_for("the runs of the activation to end", LONG, || {
                let reply = self.api("GET", &format!("/api/v1/spaces/{SPACE}/runs"), None);
                assert_eq!(reply.status, 200, "{}", reply.text());
                let items = reply.json()["items"].as_array().unwrap().clone();
                items
                    .iter()
                    .all(|run| !matches!(run["state"].as_str(), Some("queued" | "running")))
                    .then_some(())
            });
        ran
    }

    /// The path of the space below its host: `/` in `subdomain` mode,
    /// `/s/<space>/` in `host` mode.
    fn base(&self) -> String {
        if self.host_mode {
            format!("/s/{SPACE}")
        } else {
            String::new()
        }
    }

    /// A request to the space's host, `path` below the space's base.
    fn get_as(&self, path: &str, headers: &[(&str, &str)]) -> Reply {
        let full = format!("{}{path}", self.base());
        if self.host_mode {
            let host = format!("{CONTENT_HOST}:{}", self.hub.port);
            http(self.hub.port, "GET", &host, &full, headers, None)
        } else {
            self.hub.space(SPACE, "GET", &full, headers)
        }
    }

    /// What the space answers to `profile`'s token.
    fn get_by(&self, profile: &str, path: &str) -> Reply {
        let bearer = format!("Bearer {}", self.hub.token(profile));
        self.get_as(path, &[("Authorization", &bearer)])
    }

    fn get(&self, path: &str) -> Reply {
        self.get_by("admin", path)
    }

    fn wait_page(&self, path: &str, holds: &str) -> Reply {
        self.hub
            .wait_for(&format!("{path} to show {holds}"), LONG, || {
                let page = self.get(path);
                (page.status == 200 && page.text().contains(holds)).then_some(page)
            })
    }

    fn variants(&self) -> Vec<Value> {
        let reply = self.api("GET", &format!("/api/v1/spaces/{SPACE}/variants"), None);
        assert_eq!(reply.status, 200, "{}", reply.text());
        reply.json().as_array().unwrap().clone()
    }
}

const APAC: &str = "\n[variants.apac]\nparams = { region = \"APAC\" }\nschedule = \"0 6 * * 1\"\ntimezone = \"Asia/Singapore\"\n";

/// The checks of the variant's address that do not depend on the mode.
fn a_variant_is_served_after_the_access_check(site: &Site) {
    let dir = site.project(APAC);
    site.deploy(&dir);
    // The deployment's run renders the default.
    let page = site.wait_page("/", "region=EMEA");
    assert!(page.text().contains("variant=</p>"), "{}", page.text());

    // Until a run of the variant succeeds, its address shows that it has
    // no output yet.
    let listed = site.variants();
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0]["name"], "apac");
    assert_eq!(listed[0]["params"], serde_json::json!({ "region": "APAC" }));
    assert!(
        listed[0]["address"]
            .as_str()
            .unwrap()
            .ends_with(&format!("{}/.openseat/variants/apac/", site.base())),
        "{listed:?}"
    );
    // The activation's refresh rendered the variant: a run of it with
    // the trigger `refresh`, and its page.
    assert!(!listed[0]["output"].is_null(), "{listed:?}");
    let reply = site.api("GET", &format!("/api/v1/spaces/{SPACE}/runs"), None);
    let runs = reply.json()["items"].as_array().unwrap().clone();
    assert!(
        runs.iter()
            .any(|run| run["trigger"] == "refresh" && run["variant"] == "apac"),
        "{runs:?}"
    );
    let page = site.get("/.openseat/variants/apac/");
    assert!(page.text().contains("region=APAC"), "{}", page.text());
    let ran = site.admin(Some(&dir), &["runs", SPACE]).ok();
    assert!(ran.stdout.contains("refresh"), "{}", ran.all());

    let ran = site.admin(Some(&dir), &["run", SPACE, "--variant", "apac", "--wait"]);
    assert_eq!(ran.code, 0, "{}", ran.all());
    let page = site.get("/.openseat/variants/apac/");
    assert_eq!(page.status, 200, "{}", page.text());
    assert!(
        page.text().contains("region=APAC variant=apac"),
        "{}",
        page.text()
    );
    assert!(page.header("cache-control").is_some(), "{page:?}");
    // Its relative asset resolves below the variant's address.
    let script = site.get("/.openseat/variants/apac/site_libs/app.js");
    assert_eq!(script.status, 200, "{}", script.text());
    assert!(script.text().contains("APAC"), "{}", script.text());
    // The space's address still serves the default.
    let page = site.get("/");
    assert!(page.text().contains("region=EMEA"), "{}", page.text());

    // Without the final `/`, a redirect to the address with it.
    let bare = site.get("/.openseat/variants/apac");
    assert!(
        matches!(bare.status, 301 | 302 | 307 | 308),
        "{}",
        bare.status
    );
    assert!(
        bare.header("location")
            .unwrap()
            .ends_with(&format!("{}/.openseat/variants/apac/", site.base())),
        "{bare:?}"
    );
    // An unknown variant, and a name that is no variant name, are 404.
    for path in [
        "/.openseat/variants/emea/",
        "/.openseat/variants/APAC/",
        "/.openseat/variants/a--b/",
        "/.openseat/variants/../",
        "/.openseat/variants/apac/../../etc/passwd",
        "/.openseat/variants/apac/nothing.html",
    ] {
        let reply = site.get(path);
        assert!(
            matches!(reply.status, 400 | 404),
            "{path}: {} {}",
            reply.status,
            reply.text()
        );
        assert!(
            !reply.text().contains("region="),
            "{path}: {}",
            reply.text()
        );
    }

    // A user without access to the space gets the same refusal at both
    // addresses, and at an unknown variant's: nothing says which exist.
    let refusals: Vec<_> = [
        "/",
        "/.openseat/variants/apac/",
        "/.openseat/variants/emea/",
    ]
    .iter()
    .map(|path| {
        let reply = site.get_by("bob", path);
        assert!(
            !reply.text().contains("region="),
            "{path}: {}",
            reply.text()
        );
        // Each answer has its own request id; the rest is the same.
        let body = reply.json();
        (reply.status, body["code"].clone(), body["message"].clone())
    })
    .collect();
    assert!(matches!(refusals[0].0, 403 | 404), "{refusals:?}");
    assert!(refusals.iter().all(|r| r == &refusals[0]), "{refusals:?}");
    // So does a request without any credential: the same answer at each.
    let anonymous: Vec<_> = [
        "/",
        "/.openseat/variants/apac/",
        "/.openseat/variants/emea/",
    ]
    .iter()
    .map(|path| site.get_as(path, &[]).status)
    .collect();
    assert!(
        anonymous.iter().all(|s| *s == anonymous[0] && *s != 200),
        "{anonymous:?}"
    );

    // The API: the variant's output, the outputs of one variant, and a
    // variant's schedule, which only the project file sets.
    let listed = site.variants();
    let output = &listed[0]["output"];
    assert!(output["run_id"].is_string(), "{listed:?}");
    let reply = site.api(
        "GET",
        &format!("/api/v1/spaces/{SPACE}/outputs?variant=apac"),
        None,
    );
    assert_eq!(reply.status, 200, "{}", reply.text());
    let items = reply.json()["items"].as_array().unwrap().clone();
    assert!(!items.is_empty());
    assert!(items.iter().all(|o| o["variant"] == "apac"), "{items:?}");
    assert!(items.iter().any(|o| o["current"] == true), "{items:?}");
    let reply = site.api(
        "GET",
        &format!("/api/v1/spaces/{SPACE}/outputs?variant=emea"),
        None,
    );
    assert_eq!(reply.status, 404, "{}", reply.text());
    assert_eq!(reply.json()["code"], "variants.unknown", "{}", reply.text());
    let reply = site.api(
        "PUT",
        &format!("/api/v1/spaces/{SPACE}/schedule?variant=apac"),
        Some(r#"{"schedule": "0 6 * * 1", "timezone": "UTC"}"#),
    );
    assert_eq!(reply.status, 400, "{}", reply.text());
    assert_eq!(reply.json()["code"], "request.invalid", "{}", reply.text());

    // Its schedule: shown and paused by name, through the API and the
    // CLI, and shown paused in the list.
    let reply = site.api(
        "GET",
        &format!("/api/v1/spaces/{SPACE}/schedule?variant=apac"),
        None,
    );
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(reply.json()["schedule"], "0 6 * * 1", "{}", reply.text());
    assert_eq!(listed[0]["schedule"]["state"], "active", "{listed:?}");
    let reply = site.api(
        "GET",
        &format!("/api/v1/spaces/{SPACE}/schedule?variant=emea"),
        None,
    );
    assert_eq!(reply.status, 404, "{}", reply.text());
    assert_eq!(reply.json()["code"], "variants.unknown", "{}", reply.text());
    let ran = site
        .admin(
            Some(&dir),
            &["schedule", "-s", SPACE, "--variant", "apac", "--pause"],
        )
        .ok();
    assert!(ran.stdout.contains("paused"), "{}", ran.all());
    assert_eq!(site.variants()[0]["schedule"]["state"], "paused");
    // The default's schedule is not the variant's: it has none.
    let reply = site.api("GET", &format!("/api/v1/spaces/{SPACE}/schedule"), None);
    assert_eq!(reply.status, 404, "{}", reply.text());
    site.admin(
        Some(&dir),
        &["schedule", "-s", SPACE, "--variant", "apac", "--resume"],
    )
    .ok();
    // Its mail settings: none of its own yet.
    let reply = site.api(
        "GET",
        &format!("/api/v1/spaces/{SPACE}/mail?variant=apac"),
        None,
    );
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(reply.json()["revision"], 0, "{}", reply.text());

    // The CLI lists it with what it shows.
    let ran = site.admin(Some(&dir), &["variants", SPACE]).ok();
    assert!(ran.stdout.contains("apac"), "{}", ran.all());
    assert!(
        ran.stdout.contains("/.openseat/variants/apac/"),
        "{}",
        ran.all()
    );
    let ran = site
        .admin(Some(&dir), &["runs", "outputs", SPACE, "--variant", "apac"])
        .ok();
    assert!(ran.stdout.contains("apac"), "{}", ran.all());
}

#[test]
fn a_variant_is_served_at_its_address_and_the_access_check_comes_first() {
    let site = Site::start(false);
    a_variant_is_served_after_the_access_check(&site);

    // A deployment that changes the variant's values: its earlier page is
    // of other values, and its refresh fails, so it shows "no output yet".
    let dir = site.project("\n[variants.apac]\nparams = { region = \"FAIL\" }\n");
    site.deploy(&dir);
    let empty = site.get("/.openseat/variants/apac/");
    assert_eq!(empty.status, 404, "{}", empty.text());
    assert!(empty.text().contains("no output yet"), "{}", empty.text());
    assert!(!empty.text().contains("region="), "{}", empty.text());
    assert!(site.variants()[0]["output"].is_null());
    let ran = site.admin(Some(&dir), &["variants", SPACE]).ok();
    assert!(ran.stdout.contains("no output yet"), "{}", ran.all());

    // A deployment without the variant: its address is 404 at once, and
    // the API shows no output of it, though the Hub keeps them for a
    // while (L2 of the review).
    let dir = site.project("");
    site.deploy(&dir);
    let gone = site.get("/.openseat/variants/apac/");
    assert_eq!(gone.status, 404, "{}", gone.text());
    assert!(!gone.text().contains("region="), "{}", gone.text());
    assert!(site.variants().is_empty());
    let reply = site.api("GET", &format!("/api/v1/spaces/{SPACE}/outputs"), None);
    assert_eq!(reply.status, 200, "{}", reply.text());
    let items = reply.json()["items"].as_array().unwrap().clone();
    assert!(items.iter().all(|o| o["variant"].is_null()), "{items:?}");
    let reply = site.api(
        "GET",
        &format!("/api/v1/spaces/{SPACE}/outputs?variant=apac"),
        None,
    );
    assert_eq!(reply.status, 404, "{}", reply.text());
}

#[test]
fn in_host_mode_a_variant_is_served_below_the_spaces_path_and_refused_alike() {
    let site = Site::start(true);
    a_variant_is_served_after_the_access_check(&site);

    // The browser's sign-in, without a browser: a page of the variant
    // sends to the Hub, whose form is posted to the content host's root,
    // which sends back to the variant's address with the session.
    let hub = &site.hub;
    let content = format!("{CONTENT_HOST}:{}", hub.port);
    let address = format!("/s/{SPACE}/.openseat/variants/apac/");
    let first = http(
        hub.port,
        "GET",
        &content,
        &address,
        &[("Accept", "text/html")],
        None,
    );
    assert_eq!(first.status, 302, "{}", first.text());
    let to_hub = first.header("location").unwrap().to_owned();
    let authorize = to_hub.strip_prefix(&hub.hub_origin()).unwrap().to_owned();
    let signed_in = hub.browser_sign_in("admin", ADMIN_PASSWORD);
    let answer = http(
        hub.port,
        "GET",
        &hub.hub_host(),
        &authorize,
        &[("Accept", "text/html"), ("Cookie", &signed_in.header())],
        None,
    );
    assert_eq!(answer.status, 200, "{}", answer.text());
    let form = common::posted_form(&answer.text()).expect("the Hub's form");
    assert_eq!(form.action, format!("http://{content}/.openseat/callback"));
    let body = format!("code={}&state={}", form.code, form.state);
    let back = http(
        hub.port,
        "POST",
        &content,
        "/.openseat/callback",
        &[
            ("Accept", "text/html"),
            ("Origin", &hub.hub_origin()),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ],
        Some(body.as_bytes()),
    );
    assert_eq!(back.status, 303, "{}", back.text());
    assert_eq!(back.header("location"), Some(address.as_str()));
    let mut jar = common::Jar::default();
    jar.take(&back);
    assert!(jar.has("openseat_content"), "{:?}", back.headers);
    let page = http(
        hub.port,
        "GET",
        &content,
        &address,
        &[("Accept", "text/html"), ("Cookie", &jar.header())],
        None,
    );
    assert_eq!(page.status, 200, "{}", page.text());
    assert!(page.text().contains("region=APAC"), "{}", page.text());
}

#[test]
fn hostile_values_given_as_a_variants_values_arrive_as_those_exact_strings() {
    let site = Site::start(false);
    let marker_dir = site.hub.dir.path().join("marker");
    std::fs::create_dir_all(&marker_dir).unwrap();
    let marker = marker_dir.join("touched");
    let values: Vec<String> = HOSTILE
        .iter()
        .map(|v| v.replace("MARKER", &marker.display().to_string()))
        .collect();
    let mut extra = String::new();
    for n in 0..values.len() {
        extra.push_str(&format!(
            "\n[params.note{n}]\ntype = \"string\"\ndefault = \"plain\"\n"
        ));
    }
    extra.push_str("\n[variants.odd]\n");
    extra.push_str("params = { ");
    let given: Vec<String> = values
        .iter()
        .enumerate()
        .map(|(n, v)| format!("note{n} = {}", toml::Value::String(v.clone())))
        .collect();
    extra.push_str(&given.join(", "));
    extra.push_str(" }\n");
    let dir = site.project(&extra);
    site.deploy(&dir);
    let ran = site.admin(Some(&dir), &["run", SPACE, "--variant", "odd", "--wait"]);
    assert_eq!(ran.code, 0, "{}", ran.all());
    for (n, value) in values.iter().enumerate() {
        let reply = site.get(&format!("/.openseat/variants/odd/note{n}.txt"));
        assert_eq!(reply.status, 200, "note{n}: {}", reply.text());
        assert_eq!(&reply.text(), value, "note{n}");
    }
    assert!(!marker.exists(), "a value ran as a command");
    // No value is in the Hub's log.
    let log = site.hub.log();
    for value in &values[..3] {
        assert!(!log.contains(value.as_str()), "{value} is in the log");
    }
}

/// The `?variant=` forms of the schedule's and the mail's routes ask
/// exactly what the default's ask: reading the mail settings needs a
/// collaborator and `read`, setting them the owner and `deploy`, pausing
/// a schedule a collaborator and `deploy`. A variant's `If-Match` names
/// the variant, and one read for another variant is refused.
#[test]
fn a_variants_schedule_and_mail_ask_what_the_defaults_ask() {
    let site = Site::start(false);
    let extra = format!(
        "{APAC}\n[variants.emea]\nparams = {{ region = \"EMEA\" }}\n\
         schedule = \"0 7 * * 1\"\n"
    );
    let dir = site.project(&extra);
    site.deploy(&dir);
    site.admin(
        Some(&dir),
        &[
            "access",
            "grant",
            "--user",
            "carol",
            "--role",
            "collaborator",
            "--space",
            SPACE,
        ],
    )
    .ok();
    let as_user = |profile: &str, method: &str, path: &str, json: Option<&str>| {
        site.hub
            .api(method, path, Some(&site.hub.token(profile)), json)
    };
    let mail = format!("/api/v1/spaces/{SPACE}/mail?variant=apac");
    let pause = format!("/api/v1/spaces/{SPACE}/schedule/pause?variant=apac");
    let body = r#"{"on_success": ["apac@example.com"], "on_failure": []}"#;

    // Bob has no role on the space: refused, as for the default.
    for (method, path) in [("GET", &mail), ("POST", &pause)] {
        let reply = as_user("bob", method, path, None);
        assert!(
            matches!(reply.status, 403 | 404),
            "{path}: {}",
            reply.text()
        );
    }
    // Carol, a collaborator: she reads and pauses, but does not set mail.
    let reply = as_user("carol", "GET", &mail, None);
    assert_eq!(reply.status, 200, "{}", reply.text());
    let read = reply.json();
    assert_eq!(read["variant"], "apac", "{read}");
    assert_eq!(read["own"], false, "{read}");
    let reply = as_user("carol", "POST", &pause, None);
    assert_eq!(reply.status, 200, "{}", reply.text());
    let mut headers = vec![
        (
            "Authorization",
            format!("Bearer {}", site.hub.token("carol")),
        ),
        ("Content-Type", "application/json".to_owned()),
        ("If-Match", "apac:0".to_owned()),
    ];
    let put = |headers: &[(&str, String)]| {
        let headers: Vec<(&str, &str)> = headers.iter().map(|(n, v)| (*n, v.as_str())).collect();
        http(
            site.hub.port,
            "PUT",
            &site.hub.hub_host(),
            &mail,
            &headers,
            Some(body.as_bytes()),
        )
    };
    let reply = put(&headers);
    assert_eq!(reply.status, 403, "{}", reply.text());
    // The owner, with a token of the `read` scope only: refused.
    let reply = site.api(
        "POST",
        "/api/v1/tokens",
        Some(r#"{"label": "read only", "scopes": ["read"]}"#),
    );
    assert_eq!(reply.status, 201, "{}", reply.text());
    let read_only = reply.json()["value"].as_str().unwrap().to_owned();
    headers[0].1 = format!("Bearer {read_only}");
    let reply = put(&headers);
    assert_eq!(reply.status, 403, "{}", reply.text());
    let reply = site.hub.api("POST", &pause, Some(&read_only), None);
    assert_eq!(reply.status, 403, "{}", reply.text());

    // The owner with `deploy`: a bare revision, or one of another variant,
    // is refused; the variant's own is taken.
    headers[0].1 = format!("Bearer {}", site.hub.token("admin"));
    for (tag, status, code) in [
        ("0", 400, "request.invalid"),
        ("emea:0", 409, "conflict.revision"),
    ] {
        headers[2].1 = tag.to_owned();
        let reply = put(&headers);
        assert_eq!(reply.status, status, "{tag}: {}", reply.text());
        assert_eq!(reply.json()["code"], code, "{tag}: {}", reply.text());
    }
    headers[2].1 = "apac:0".to_owned();
    let reply = put(&headers);
    assert_eq!(reply.status, 200, "{}", reply.text());
    let set = reply.json();
    assert_eq!(set["own"], true, "{set}");
    assert_eq!(set["revision"], 1, "{set}");
    // emea's revision 1 is not apac's: once emea has its own, a tag read
    // for it does not pass for apac.
    let emea = format!("/api/v1/spaces/{SPACE}/mail?variant=emea");
    let reply = site.api("GET", &emea, None);
    assert_eq!(reply.json()["own"], false, "{}", reply.text());
    headers[2].1 = "emea:1".to_owned();
    let reply = put(&headers);
    assert_eq!(reply.status, 409, "{}", reply.text());
    // The space's own settings keep their bare revision.
    let reply = site.api("GET", &format!("/api/v1/spaces/{SPACE}/mail"), None);
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert!(reply.json().get("own").is_none(), "{}", reply.text());
    assert_eq!(reply.json()["revision"], 0, "{}", reply.text());

    // An empty or misspelt variant never acts on the space's own: it is
    // refused, and the default's settings and schedule stay as they were.
    let base = format!("/api/v1/spaces/{SPACE}");
    let own_mail = site.api("GET", &format!("{base}/mail"), None).json();
    let own_schedule = site.api("GET", &format!("{base}/schedule"), None).json();
    for (method, path, json) in [
        ("GET", format!("{base}/schedule?variant="), None),
        ("POST", format!("{base}/schedule/pause?variant="), None),
        ("POST", format!("{base}/schedule/resume?variant="), None),
        ("GET", format!("{base}/mail?variant="), None),
        ("PUT", format!("{base}/mail?variant="), Some(body)),
        ("GET", format!("{base}/schedule?varient=apac"), None),
        ("POST", format!("{base}/schedule/pause?varient=apac"), None),
        ("GET", format!("{base}/mail?varient=apac"), None),
        ("PUT", format!("{base}/mail?varient=apac"), Some(body)),
        ("GET", format!("{base}/outputs?varient=apac"), None),
    ] {
        let reply = site.api(method, &path, json);
        assert_eq!(reply.status, 400, "{method} {path}: {}", reply.text());
        assert_eq!(
            reply.json()["code"],
            "request.invalid",
            "{method} {path}: {}",
            reply.text()
        );
    }
    let reply = site.api("GET", &format!("{base}/mail"), None);
    assert_eq!(reply.json(), own_mail);
    // The space has no schedule of its own, and still has none.
    let reply = site.api("GET", &format!("{base}/schedule"), None);
    assert_eq!(reply.json()["code"], own_schedule["code"]);
    assert_eq!(reply.json()["schedule"], own_schedule["schedule"]);
}
