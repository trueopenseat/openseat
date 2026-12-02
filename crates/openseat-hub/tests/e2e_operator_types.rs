//! Operator content types for real: the `openseat-hub` binary with the
//! testing-only `process` backend, the `openseat` CLI, a directory of
//! definitions, and the Flask fixture of `tests/fixtures/flask`. Each
//! test is one acceptance line of release gate G-9 of the specification
//! (stage 2a, milestone 2a.4).
//!
//! Needs uv on the `PATH`, Python at `/usr/local/bin/python3`, and a
//! network that reaches `pypi.org` and `files.pythonhosted.org`.

mod common;

use common::{ADMIN_PASSWORD, Hub, Ran, http};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio_tungstenite::tungstenite;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

const ALICE_PASSWORD: &str = "alice has a long password";
const MARKER: &str = "openseat-fixture-flask";

/// The Flask fixture: the project and the operator's definition.
fn flask_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/flask")
}

fn flask_star() -> String {
    std::fs::read_to_string(flask_dir().join("flask.star")).unwrap()
}

/// A definition named `name`, of the given kind, that is otherwise valid.
fn definition(name: &str, kind: &str) -> String {
    if kind == "job" {
        format!(
            "content_type(name = \"{name}\", api_version = 1, definition_version = \"1.0.0\",\n\
             \x20            kind = \"job\")\n\n\
             def detect(bundle):\n    return None\n\n\
             def plan(ctx):\n    return job_plan(environment = no_environment(),\n\
             \x20                   run = run(command = [\"/bin/true\"]))\n"
        )
    } else {
        flask_star().replace("name = \"flask\"", &format!("name = \"{name}\""))
    }
}

/// A Hub with a directory of content types, an administrator signed in
/// on the profile `admin`, and the publisher `alice`.
struct Site {
    hub: Hub,
    types: PathBuf,
    /// Removes the directory of types when the test ends.
    _types: tempfile::TempDir,
}

impl Site {
    /// `content_types` is added to the `[content_types]` table. `before`
    /// may put files into the directory before the Hub starts.
    fn start(content_types: &str, before: impl FnOnce(&Path)) -> Site {
        let mut hub = Hub::new();
        // Not under `/tmp`, which every user of the host may write: the
        // Hub refuses a directory of types below such a directory.
        let holder = tempfile::Builder::new()
            .prefix("types")
            .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
            .unwrap();
        let types = holder.path().to_path_buf();
        std::fs::set_permissions(
            &types,
            <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o755),
        )
        .unwrap();
        let mut config = std::fs::read_to_string(hub.config_path()).unwrap();
        config.push_str(&format!(
            "\n[content_types]\ndir = \"{}\"\n{content_types}\n",
            types.display()
        ));
        std::fs::write(hub.config_path(), config).unwrap();
        before(&types);
        let otp = hub.operator(&["init-admin"]).ok().stdout.trim().to_owned();
        hub.start();
        hub.login("admin", "admin", &otp, Some(ADMIN_PASSWORD), true)
            .ok();
        let made = hub
            .cli(
                "admin",
                None,
                &[
                    "--json",
                    "admin",
                    "users",
                    "create",
                    "alice",
                    "--role",
                    "publisher",
                ],
                None,
            )
            .ok();
        let user: serde_json::Value = serde_json::from_str(&made.stdout).unwrap();
        let otp = user["one_time_password"].as_str().unwrap();
        hub.login("alice", "alice", otp, Some(ALICE_PASSWORD), false)
            .ok();
        Site {
            hub,
            types,
            _types: holder,
        }
    }

    fn install(&self, file: &str, text: &str) {
        std::fs::write(self.types.join(file), text).unwrap();
    }

    fn remove(&self, file: &str) {
        std::fs::remove_file(self.types.join(file)).unwrap();
    }

    fn admin(&self, args: &[&str]) -> Ran {
        self.hub.cli("admin", None, args, None)
    }

    fn reload(&self) -> Ran {
        self.admin(&["content-types", "reload"])
    }

    /// The reload's answer, as JSON, whatever the command's exit code.
    fn reload_json(&self) -> serde_json::Value {
        let ran = self.admin(&["--json", "content-types", "reload"]);
        serde_json::from_str(&ran.stdout).unwrap_or_else(|e| panic!("{e}: {}", ran.all()))
    }

    /// The list of types, as JSON.
    fn types_json(&self) -> serde_json::Value {
        let ran = self.admin(&["--json", "content-types", "list"]).ok();
        serde_json::from_str(&ran.stdout).unwrap()
    }

    fn listed(&self, name: &str) -> Option<serde_json::Value> {
        self.types_json()["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == name)
            .cloned()
    }

    /// Copies the Flask project into a new project directory for the
    /// space `space`, with its project file.
    fn flask_project(&self, space: &str) -> PathBuf {
        let dir = self.hub.dir.path().join("projects").join(space);
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["app.py", "pyproject.toml", "uv.lock"] {
            std::fs::copy(flask_dir().join(name), dir.join(name)).unwrap();
        }
        std::fs::write(
            dir.join("openseat.toml"),
            format!("schema_version = 1\n\n[space]\nname = \"{space}\"\ntype = \"flask\"\n"),
        )
        .unwrap();
        dir
    }

    fn deploy(&self, dir: &Path) -> Ran {
        self.hub.cli("alice", Some(dir), &["deploy"], None)
    }

    /// What the space answers on `path`, asked with alice's token.
    fn get(&self, space: &str, path: &str) -> common::Reply {
        let bearer = format!("Bearer {}", self.hub.token("alice"));
        self.hub
            .space(space, "GET", path, &[("Authorization", &bearer)])
    }

    fn serves_the_marker(&self, space: &str) {
        let page = self.get(space, "/");
        assert_eq!(page.status, 200, "{}", page.text());
        assert!(page.text().contains(MARKER), "{}", page.text());
    }

    /// A check through the API, with the token of a profile.
    fn check_api(&self, profile: &str, body: &serde_json::Value) -> common::Reply {
        self.hub.api(
            "POST",
            "/api/v1/content-types/check",
            Some(&self.hub.token(profile)),
            Some(&body.to_string()),
        )
    }
}

/// A file in a new directory outside the Hub's, as an operator has it
/// before installing.
fn draft(site: &Site, name: &str, text: &str) -> PathBuf {
    let dir = site.hub.dir.path().join("drafts");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, text).unwrap();
    path
}

/// The ids of the processes whose command line holds `pattern`.
fn pids(pattern: &str) -> Vec<String> {
    let found = std::process::Command::new("pgrep")
        .args(["-f", pattern])
        .output()
        .unwrap();
    String::from_utf8_lossy(&found.stdout)
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

fn item<'a>(answer: &'a serde_json::Value, file: &str) -> &'a serde_json::Value {
    answer["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["file"] == file)
        .unwrap_or_else(|| panic!("no entry for {file}: {answer}"))
}

#[test]
fn flask_star_placed_in_the_directory_appears_in_the_list_after_reload_and_the_flask_fixture_deploys_and_serves_its_marker()
 {
    let site = Site::start("", |_| {});
    // Before: the built-in types only.
    assert!(site.listed("flask").is_none());
    assert_eq!(site.listed("fastapi").unwrap()["origin"], "builtin");
    let dir = site.flask_project("flask-site");
    let early = site.deploy(&dir);
    assert_ne!(early.code, 0);
    assert!(
        early.all().contains("no content type `flask`"),
        "{}",
        early.all()
    );

    // The file is placed in the directory; nothing changes until a reload.
    site.install("flask.star", &flask_star());
    assert!(site.listed("flask").is_none());
    let reload = site.reload().ok();
    assert!(
        reload.stdout.contains("flask.star: loaded (flask)"),
        "{}",
        reload.stdout
    );
    assert!(!reload.stdout.contains("notice"), "{}", reload.stdout);

    let listed = site.admin(&["content-types", "list"]).ok();
    let line = listed
        .stdout
        .lines()
        .find(|l| l.starts_with("flask "))
        .unwrap_or_else(|| panic!("flask is not listed:\n{}", listed.stdout));
    assert!(
        line.contains("operator") && line.contains("1.0.0"),
        "{line}"
    );
    let flask = site.listed("flask").unwrap();
    assert_eq!(flask["origin"], "operator");
    assert_eq!(flask["file"], "flask.star");
    assert_eq!(flask["kind"], "service");

    // `openseat init` is offered the type: detection runs on the server.
    let fresh = site.hub.dir.path().join("projects").join("flask-init");
    std::fs::create_dir_all(&fresh).unwrap();
    for name in ["app.py", "pyproject.toml", "uv.lock"] {
        std::fs::copy(flask_dir().join(name), fresh.join(name)).unwrap();
    }
    site.hub.cli("alice", Some(&fresh), &["init"], None).ok();
    let written = std::fs::read_to_string(fresh.join("openseat.toml")).unwrap();
    assert!(written.contains("type = \"flask\""), "{written}");

    // The fixture deploys and serves its marker.
    let deployed = site.deploy(&dir).ok();
    assert!(
        deployed.all().contains("content type flask 1.0.0"),
        "{}",
        deployed.all()
    );
    site.serves_the_marker("flask-site");
    let info = site.get("flask-site", "/info").json();
    assert_eq!(info["content_type"], "flask");
    assert_eq!(info["version"], "1");
}

#[test]
fn check_on_a_file_with_a_syntax_error_reports_its_line() {
    let site = Site::start("", |_| {});
    let star = flask_star();
    let mut lines: Vec<&str> = star.lines().collect();
    lines[13] = "    oops this is not Starlark (";
    let file = draft(&site, "flask.star", &lines.join("\n"));
    let ran = site.admin(&["content-types", "check", file.to_str().unwrap()]);
    assert_eq!(ran.code, 1, "{}", ran.all());
    let expected = format!("{}:14: ", file.display());
    assert!(ran.stdout.contains(&expected), "{}", ran.all());
    assert!(!ran.stdout.contains("no errors"), "{}", ran.stdout);
    // The same through the API: the line is a field of the error.
    let reply = site.check_api("admin", &serde_json::json!({"source": lines.join("\n")}));
    assert_eq!(reply.status, 200, "{}", reply.text());
    let result = reply.json();
    assert_eq!(result["errors"][0]["line"], 14, "{result}");
    assert!(result.get("declaration").is_none(), "{result}");
    // Nothing was installed.
    assert!(site.listed("flask").is_none());
}

#[test]
fn check_with_a_project_on_a_valid_file_prints_the_plan() {
    let site = Site::start("", |_| {});
    let file = draft(&site, "flask.star", &flask_star());
    let project = site.flask_project("planned");
    let ran = site
        .admin(&[
            "content-types",
            "check",
            file.to_str().unwrap(),
            "--project",
            project.to_str().unwrap(),
        ])
        .ok();
    let out = &ran.stdout;
    assert!(
        out.contains("type:     flask (service, definition 1.0.0"),
        "{out}"
    );
    assert!(
        out.contains("detect:   fits the project: lockfile lists the flask package"),
        "{out}"
    );
    assert!(out.contains("plan:"), "{out}");
    assert!(out.contains("\"{env}/bin/gunicorn\""), "{out}");
    assert!(out.contains("\"unix:{socket}\""), "{out}");
    assert!(out.contains("no errors. Nothing was installed."), "{out}");

    let json = site
        .admin(&[
            "--json",
            "content-types",
            "check",
            file.to_str().unwrap(),
            "--project",
            project.to_str().unwrap(),
        ])
        .ok();
    let result: serde_json::Value = serde_json::from_str(&json.stdout).unwrap();
    assert_eq!(result["errors"].as_array().unwrap().len(), 0);
    assert_eq!(result["declaration"]["name"], "flask");
    assert_eq!(
        result["declaration"]["unstable"].as_array().unwrap().len(),
        0
    );
    assert_eq!(result["match"]["priority"], 0);
    assert_eq!(result["plan"]["environment"]["lockfile"], "uv.lock");
    assert_eq!(result["plan"]["slot_unit"], "request");

    // Without a project: the declaration, and no plan.
    let alone = site
        .admin(&["content-types", "check", file.to_str().unwrap()])
        .ok();
    assert!(alone.stdout.contains("type:     flask"), "{}", alone.stdout);
    assert!(!alone.stdout.contains("plan:"), "{}", alone.stdout);
    // Nothing was installed by any of it.
    assert!(site.listed("flask").is_none());
}

#[test]
fn check_and_reload_without_the_admin_role_are_refused() {
    let site = Site::start("", |_| {});
    let file = draft(&site, "flask.star", &flask_star());
    // A publisher.
    let ran = site.hub.cli(
        "alice",
        None,
        &["content-types", "check", file.to_str().unwrap()],
        None,
    );
    assert_ne!(ran.code, 0);
    assert!(ran.stderr.contains("auth.forbidden"), "{}", ran.all());
    let reload = site
        .hub
        .cli("alice", None, &["content-types", "reload"], None);
    assert_ne!(reload.code, 0);
    assert!(reload.stderr.contains("auth.forbidden"), "{}", reload.all());
    let body = serde_json::json!({"source": flask_star()});
    assert_eq!(site.check_api("alice", &body).status, 403);
    // Nobody.
    let anonymous = site.hub.api(
        "POST",
        "/api/v1/content-types/check",
        None,
        Some(&body.to_string()),
    );
    assert_eq!(anonymous.status, 401, "{}", anonymous.text());
    // An administrator whose token lacks the `admin` scope.
    site.hub
        .login("admin-plain", "admin", ADMIN_PASSWORD, None, false)
        .ok();
    let plain = site.check_api("admin-plain", &body);
    assert_eq!(plain.status, 403, "{}", plain.text());
    assert_eq!(plain.json()["code"], "auth.forbidden");
    let reload = site.hub.api(
        "POST",
        "/api/v1/content-types/reload",
        Some(&site.hub.token("admin-plain")),
        None,
    );
    assert_eq!(reload.status, 403, "{}", reload.text());
    // And with it, the check is made.
    assert_eq!(site.check_api("admin", &body).status, 200);
    // A request that is too large is refused before anything is run.
    let large = serde_json::json!({"source": "#".repeat(300 * 1024)});
    let refused = site.check_api("admin", &large);
    assert_eq!(refused.status, 400, "{}", refused.text());
}

#[test]
fn a_definition_that_loops_forever_in_check_is_stopped_by_the_time_limit_and_the_hub_keeps_serving()
{
    let site = Site::start("eval_timeout = \"500ms\"", |_| {});
    // The loop runs when the definition is loaded.
    let at_load = format!(
        "{}\ndef _spin():\n    for i in range(1000000000):\n        pass\n\n_spin()\n",
        flask_star()
    );
    // The loop runs when the project is planned.
    let in_plan = flask_star().replace(
        "    lock = _lock(ctx.bundle)\n    if not lock:",
        "    for i in range(1000000000):\n        pass\n    lock = _lock(ctx.bundle)\n    if not lock:",
    );
    assert_ne!(in_plan, flask_star());
    let project = site.flask_project("spinning");

    let port = site.hub.port;
    let host = site.hub.hub_host();
    for (name, text, with_project) in [("load.star", at_load, false), ("plan.star", in_plan, true)]
    {
        let file = draft(&site, name, &text);
        let mut args = vec!["content-types", "check", file.to_str().unwrap()];
        if with_project {
            args.extend(["--project", project.to_str().unwrap()]);
        }
        // While the check runs, the Hub answers other requests.
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let asking = {
            let stop = std::sync::Arc::clone(&stop);
            let host = host.clone();
            std::thread::spawn(move || {
                let mut answered = 0u32;
                let mut slowest = Duration::ZERO;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let asked = Instant::now();
                    let reply = http(port, "GET", &host, "/api/v1/meta", &[], None);
                    assert_eq!(reply.status, 200);
                    slowest = slowest.max(asked.elapsed());
                    answered += 1;
                    std::thread::sleep(Duration::from_millis(20));
                }
                (answered, slowest)
            })
        };
        let started = Instant::now();
        let ran = site.admin(&args);
        let took = started.elapsed();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let (answered, slowest) = asking.join().unwrap();

        assert_eq!(ran.code, 1, "{name}: {}", ran.all());
        assert!(
            ran.stdout.contains("plan.script_limit"),
            "{name}: {}",
            ran.all()
        );
        assert!(
            ran.stdout.contains("ran longer than 500 ms")
                || ran.stdout.contains("the check was stopped after"),
            "{name}: {}",
            ran.all()
        );
        // Far inside the hard limit of 4 x 500 ms + 5 s.
        assert!(took < Duration::from_secs(7), "{name}: {took:?}");
        assert!(
            answered >= 3,
            "{name}: the Hub answered {answered} requests"
        );
        assert!(
            slowest < Duration::from_secs(2),
            "{name}: a request took {slowest:?} during the check"
        );
    }
    // The Hub serves, and checks again.
    let good = draft(&site, "flask.star", &flask_star());
    site.admin(&["content-types", "check", good.to_str().unwrap()])
        .ok();
    assert!(site.listed("fastapi").is_some());
    // No evaluating process of this Hub is left behind.
    let hubs = pids(&format!(
        "serve --config {}",
        site.hub.config_path().display()
    ));
    assert_eq!(hubs.len(), 1, "{hubs:?}");
    for pid in pids("eval-definition") {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        // After the name in parentheses: the state, then the parent.
        let parent = stat
            .rsplit_once(')')
            .and_then(|(_, rest)| rest.split_whitespace().nth(1))
            .unwrap_or_default();
        assert_ne!(parent, hubs[0], "an evaluating process is left: {pid}");
    }
}

#[test]
fn a_definition_that_fills_memory_in_check_ends_its_own_process_and_the_hub_keeps_serving() {
    let site = Site::start("", |_| {});
    // A first check: it also finds out whether a child of the Hub may
    // lower its resource limits here.
    let good = draft(&site, "flask.star", &flask_star());
    site.admin(&["content-types", "check", good.to_str().unwrap()])
        .ok();
    if site.hub.log().contains("may not lower its resource limits") {
        // Without the limit the definition below would fill this
        // machine's memory before the kernel ends it.
        eprintln!("SKIPPED: a process may not lower its resource limits here");
        return;
    }
    // One expression that asks for 64 GiB: the evaluation's own memory
    // limit is looked at between statements, not inside one.
    let hog = format!("{}\n_big = \"x\" * (1 << 36)\n", flask_star());
    let file = draft(&site, "hog.star", &hog);
    let started = Instant::now();
    let ran = site.admin(&["content-types", "check", file.to_str().unwrap()]);
    assert_eq!(ran.code, 1, "{}", ran.all());
    assert!(
        started.elapsed() < Duration::from_secs(13),
        "{:?}",
        started.elapsed()
    );
    assert!(!ran.stdout.contains("no errors"), "{}", ran.all());
    // The Hub is the same process as before, and serves.
    assert!(site.listed("fastapi").is_some());
    site.admin(&["content-types", "check", good.to_str().unwrap()])
        .ok();
}

#[test]
fn after_an_error_is_introduced_into_an_installed_file_reload_reports_it_and_the_type_still_deploys_with_its_earlier_definition()
 {
    let site = Site::start("", |_| {});
    site.install("flask.star", &flask_star());
    site.reload().ok();

    // The installed file is edited, and the edit has a mistake on line 14.
    let star = flask_star();
    let mut lines: Vec<&str> = star.lines().collect();
    lines[13] = "    oops this is not Starlark (";
    site.install("flask.star", &lines.join("\n"));
    let reload = site.reload();
    assert_eq!(reload.code, 1, "{}", reload.all());
    assert!(
        reload.stdout.contains("flask.star: skipped (flask)"),
        "{}",
        reload.stdout
    );
    assert!(reload.stdout.contains("line 14:"), "{}", reload.stdout);
    assert!(
        reload
            .stdout
            .contains("The definition loaded before stays in use."),
        "{}",
        reload.stdout
    );
    let answer = site.reload_json();
    let entry = item(&answer, "flask.star");
    assert_eq!(entry["result"], "skipped");
    assert_eq!(entry["line"], 14);
    assert_eq!(entry["type"], "flask");

    // The list shows the type, with the error of its file.
    let flask = site.listed("flask").unwrap();
    assert_eq!(flask["definition_version"], "1.0.0");
    assert!(flask["load_error"].is_string(), "{flask}");
    let listed = site.admin(&["content-types", "list"]).ok();
    assert!(
        listed
            .stdout
            .contains("could not be loaded at the last reload"),
        "{}",
        listed.stdout
    );

    // The type still deploys, with its earlier definition.
    let dir = site.flask_project("flask-kept");
    let deployed = site.deploy(&dir).ok();
    assert!(
        deployed.all().contains("content type flask 1.0.0"),
        "{}",
        deployed.all()
    );
    site.serves_the_marker("flask-kept");

    // The corrected file is loaded at the next reload.
    site.install(
        "flask.star",
        &flask_star().replace(
            "definition_version = \"1.0.0\"",
            "definition_version = \"1.0.1\"",
        ),
    );
    let fixed = site.reload().ok();
    assert!(
        fixed.stdout.contains("flask.star: loaded (flask)"),
        "{}",
        fixed.stdout
    );
    let flask = site.listed("flask").unwrap();
    assert_eq!(flask["definition_version"], "1.0.1");
    assert!(flask.get("load_error").is_none(), "{flask}");
    // The new definition applies to the next deployment; the running
    // space was not touched.
    site.serves_the_marker("flask-kept");
    let again = site.deploy(&dir).ok();
    assert!(
        again.all().contains("content type flask 1.0.1"),
        "{}",
        again.all()
    );
}

#[test]
fn refused_at_load_are_a_builtin_name_two_files_with_one_name_an_unsupported_api_version_and_a_kind_that_differs_from_existing_spaces()
 {
    // The files are there when the Hub starts: loading at start has the
    // same rules as a reload.
    let site = Site::start("", |types| {
        std::fs::write(types.join("mine.star"), definition("fastapi", "service")).unwrap();
        std::fs::write(types.join("dash-a.star"), definition("dash", "service")).unwrap();
        std::fs::write(types.join("dash-b.star"), definition("dash", "service")).unwrap();
        std::fs::write(
            types.join("future.star"),
            definition("future", "service").replace("api_version = 1", "api_version = 2"),
        )
        .unwrap();
        std::fs::write(types.join("report.star"), definition("report", "service")).unwrap();
    });
    let log = site.hub.log();
    for file in ["mine.star", "dash-a.star", "dash-b.star", "future.star"] {
        assert!(
            log.contains(&format!("the content type definition `{file}` is skipped")),
            "{file} is not in the log:\n{log}"
        );
    }
    let list = site.types_json();
    let skipped: Vec<&str> = list["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["file"].as_str().unwrap())
        .collect();
    assert_eq!(
        skipped,
        ["dash-a.star", "dash-b.star", "future.star", "mine.star"]
    );
    // The built-in type is the built-in one; the others do not exist.
    assert_eq!(site.listed("fastapi").unwrap()["origin"], "builtin");
    assert!(site.listed("dash").is_none());
    assert!(site.listed("future").is_none());
    assert_eq!(site.listed("report").unwrap()["origin"], "operator");

    // The same at a reload, each with its reason.
    let reload = site.reload();
    assert_eq!(reload.code, 1, "{}", reload.all());
    let answer = site.reload_json();
    let error = |file: &str| {
        let entry = item(&answer, file);
        assert_eq!(entry["result"], "skipped", "{file}: {entry}");
        entry["error"].as_str().unwrap().to_owned()
    };
    assert!(error("mine.star").contains("built-in type"));
    assert!(error("dash-a.star").contains("`dash-b.star`"));
    assert!(error("dash-b.star").contains("`dash-a.star`"));
    assert!(error("future.star").contains("api_version"));
    assert_eq!(item(&answer, "report.star")["result"], "unchanged");

    // A space of the type `report` exists; it is a service.
    let created = site.hub.api(
        "POST",
        "/api/v1/spaces",
        Some(&site.hub.token("alice")),
        Some("{\"name\": \"weekly\", \"type\": \"report\"}"),
    );
    assert_eq!(created.status, 201, "{}", created.text());
    assert_eq!(created.json()["kind"], "service");
    // The definition is changed into a job's.
    site.install("report.star", &definition("report", "job"));
    let answer = site.reload_json();
    let entry = item(&answer, "report.star");
    assert_eq!(entry["result"], "skipped", "{entry}");
    let why = entry["error"].as_str().unwrap();
    assert!(
        why.contains("kind `job`") && why.contains("`service`"),
        "{why}"
    );
    // The type keeps the kind its spaces have.
    assert_eq!(site.listed("report").unwrap()["kind"], "service");
    // `check` says the same before the file is installed.
    let reply = site.check_api(
        "admin",
        &serde_json::json!({"source": definition("report", "job")}),
    );
    let result = reply.json();
    assert!(
        result["errors"][0]["message"]
            .as_str()
            .unwrap()
            .contains("would not be loaded"),
        "{result}"
    );
    // Once the space is gone, the kind may change.
    let deleted = site.hub.cli(
        "alice",
        None,
        &["delete", "--space", "weekly", "--yes"],
        None,
    );
    assert_eq!(deleted.code, 0, "{}", deleted.all());
    let answer = site.reload_json();
    assert_eq!(item(&answer, "report.star")["result"], "loaded", "{answer}");
    assert_eq!(site.listed("report").unwrap()["kind"], "job");
}

#[test]
fn a_definition_using_an_unstable_part_loads_with_a_notice() {
    let site = Site::start("", |_| {});
    let notebook = "content_type(name = \"notebook\", api_version = 1, \
        definition_version = \"0.1.0\", kind = \"job\",\n    \
        settings = {\"workers\": setting(type = \"int\", default = 2)})\n\n\
        def detect(bundle):\n    return None\n\n\
        def plan(ctx):\n    return job_plan(environment = no_environment(),\n        \
        run = run(command = [\"/bin/true\"], loopback = True))\n";
    site.install("notebook.star", notebook);
    site.install("flask.star", &flask_star());
    let reload = site.reload().ok();
    assert!(
        reload.stdout.contains("notebook.star: loaded (notebook)"),
        "{}",
        reload.stdout
    );
    let notices: Vec<&str> = reload
        .stdout
        .lines()
        .filter(|l| l.trim_start().starts_with("notice:"))
        .collect();
    assert_eq!(notices.len(), 2, "{}", reload.stdout);
    assert!(notices.iter().any(|n| n.contains("run(loopback = ...)")));
    assert!(
        notices
            .iter()
            .any(|n| n.contains("setting(type = \"int\")"))
    );
    assert!(notices.iter().all(|n| n.contains("unstable part")));
    // The stable Flask definition has none.
    let answer = site.reload_json();
    assert!(item(&answer, "flask.star").get("notices").is_none());
    // The Hub's log and the list say the same.
    assert!(
        site.hub
            .log()
            .contains("`notebook.star` uses `run(loopback = ...)`, an unstable part"),
        "{}",
        site.hub.log()
    );
    let listed = site.listed("notebook").unwrap();
    assert_eq!(
        listed["unstable"],
        serde_json::json!(["run(loopback = ...)", "setting(type = \"int\")"])
    );
    assert_eq!(listed["settings"]["workers"]["type"], "int");
    // And `check` names them before the file is installed.
    let file = draft(&site, "notebook.star", notebook);
    let checked = site
        .admin(&["content-types", "check", file.to_str().unwrap()])
        .ok();
    assert!(
        checked
            .stdout
            .contains("notice:   uses `run(loopback = ...)`"),
        "{}",
        checked.stdout
    );
}

/// Opens the fixture's echo WebSocket through the proxy, as alice.
fn open_echo(site: &Site, space: &str) -> tungstenite::WebSocket<std::net::TcpStream> {
    let host = site.hub.space_host(space);
    let stream = std::net::TcpStream::connect(("127.0.0.1", site.hub.port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let mut request = format!("ws://{host}/echo").into_client_request().unwrap();
    let bearer = format!("Bearer {}", site.hub.token("alice"));
    request
        .headers_mut()
        .insert("Authorization", bearer.parse().unwrap());
    request
        .headers_mut()
        .insert("Origin", format!("http://{host}").parse().unwrap());
    let (socket, response) =
        tungstenite::client::client(request, stream).expect("the WebSocket opens");
    assert_eq!(response.status(), 101);
    socket
}

fn echo(socket: &mut tungstenite::WebSocket<std::net::TcpStream>, text: &str) -> String {
    socket
        .send(tungstenite::Message::Text(text.to_owned().into()))
        .expect("the WebSocket is open for sending");
    loop {
        match socket.read().expect("the WebSocket is open for reading") {
            tungstenite::Message::Text(answer) => return answer.to_string(),
            tungstenite::Message::Close(frame) => panic!("the WebSocket was closed: {frame:?}"),
            _ => {}
        }
    }
}

#[test]
fn reloading_while_a_space_of_the_type_has_an_open_websocket_leaves_the_websocket_open() {
    let site = Site::start("", |_| {});
    site.install("flask.star", &flask_star());
    site.reload().ok();
    let dir = site.flask_project("flask-ws");
    site.deploy(&dir).ok();
    let instance = site.get("flask-ws", "/info").json()["instance"].clone();

    let mut socket = open_echo(&site, "flask-ws");
    assert_eq!(echo(&mut socket, "one"), "echo:one");

    // A reload that changes nothing.
    let same = site.reload().ok();
    assert!(
        same.stdout.contains("flask.star: unchanged"),
        "{}",
        same.stdout
    );
    assert_eq!(echo(&mut socket, "two"), "echo:two");

    // A reload that replaces the definition.
    site.install(
        "flask.star",
        &flask_star()
            .replace(
                "definition_version = \"1.0.0\"",
                "definition_version = \"2.0.0\"",
            )
            .replace("\"--threads\", \"16\"", "\"--threads\", \"8\""),
    );
    let changed = site.reload().ok();
    assert!(
        changed.stdout.contains("flask.star: loaded"),
        "{}",
        changed.stdout
    );
    assert_eq!(echo(&mut socket, "three"), "echo:three");

    // A reload with a mistake in the file, and one that takes the type away.
    site.install("flask.star", "this is not a definition (");
    assert_eq!(site.reload().code, 1);
    assert_eq!(echo(&mut socket, "four"), "echo:four");
    site.remove("flask.star");
    let removed = site.reload().ok();
    assert!(
        removed.stdout.contains("flask.star: removed (flask)"),
        "{}",
        removed.stdout
    );
    assert_eq!(echo(&mut socket, "five"), "echo:five");

    // The same instance served all of it: nothing was restarted.
    assert_eq!(site.get("flask-ws", "/info").json()["instance"], instance);
    socket.close(None).ok();
}

#[test]
fn removing_the_definition_leaves_the_space_serving_and_makes_a_new_deployment_fail_with_plan_unknown_type()
 {
    let mut site = Site::start("", |_| {});
    site.install("flask.star", &flask_star());
    site.reload().ok();
    let dir = site.flask_project("flask-gone");
    site.deploy(&dir).ok();
    site.serves_the_marker("flask-gone");
    let instance = site.get("flask-gone", "/info").json()["instance"].clone();

    site.remove("flask.star");
    let reload = site.reload().ok();
    assert!(
        reload.stdout.contains("flask.star: removed (flask)"),
        "{}",
        reload.stdout
    );
    assert!(site.listed("flask").is_none());

    // The space serves, from the same instance.
    site.serves_the_marker("flask-gone");
    assert_eq!(site.get("flask-gone", "/info").json()["instance"], instance);

    // `status` says that the type is gone.
    let status = site
        .hub
        .cli("alice", None, &["status", "--space", "flask-gone"], None)
        .ok();
    assert!(
        status
            .stdout
            .contains("The server no longer has this content type"),
        "{}",
        status.stdout
    );
    let space = site.hub.api(
        "GET",
        "/api/v1/spaces/flask-gone",
        Some(&site.hub.token("alice")),
        None,
    );
    assert_eq!(space.json()["type_missing"], true);
    assert_eq!(space.json()["state"], "serving");

    // A new deployment fails in the plan phase.
    let failed = site.deploy(&dir);
    assert_ne!(failed.code, 0);
    assert!(
        failed.all().contains("plan.unknown_type"),
        "{}",
        failed.all()
    );
    site.serves_the_marker("flask-gone");

    // The Hub is restarted without the type: the space still serves, from
    // the plan its version holds. A new instance starts from that plan too.
    site.hub.stop();
    site.hub.start();
    assert!(site.listed("flask").is_none());
    site.serves_the_marker("flask-gone");
    let restarted = site
        .hub
        .cli("alice", None, &["restart", "--space", "flask-gone"], None);
    assert_eq!(restarted.code, 0, "{}", restarted.all());
    site.hub.wait_for(
        "the space to serve after a restart",
        Duration::from_secs(60),
        || {
            let page = site.get("flask-gone", "/");
            (page.status == 200 && page.text().contains(MARKER)).then_some(())
        },
    );

    // The type is back: the space is deployed again.
    site.install("flask.star", &flask_star());
    site.reload().ok();
    let space = site.hub.api(
        "GET",
        "/api/v1/spaces/flask-gone",
        Some(&site.hub.token("alice")),
        None,
    );
    assert!(
        space.json().get("type_missing").is_none(),
        "{}",
        space.text()
    );
    site.deploy(&dir).ok();
    site.serves_the_marker("flask-gone");
    assert_eq!(site.get("flask-gone", "/info").json()["version"], "2");
}

// --- Definitions that would end the process that evaluates them --------

/// A definition that is valid but for `top`, a statement at its top
/// level.
fn with_statement(name: &str, top: &str) -> String {
    format!("{}\n{top}\n", definition(name, "service"))
}

/// Texts that end the process evaluating them, by file name, with a part
/// of what the Hub must say about each.
fn fatal_definitions() -> Vec<(&'static str, String, &'static str)> {
    vec![
        // Refused before the parser sees them.
        (
            "brackets.star",
            with_statement(
                "brackets",
                &format!("_x = {}1{}", "[".repeat(100_000), "]".repeat(100_000)),
            ),
            "levels deep",
        ),
        (
            "chain.star",
            with_statement("chain", &format!("_x = 1{}", "+1".repeat(100_000))),
            "levels deep",
        ),
        // Not to be seen in the text: a value built inside itself. The
        // process that keeps it uses up its stack.
        (
            "inside.star",
            with_statement(
                "inside",
                "def _nest():\n    x = []\n    for i in range(200000):\n        x = [x]\n    \
                 return x\n_x = _nest()",
            ),
            "used up its stack",
        ),
        // One expression that asks for 16 GiB.
        (
            "huge.star",
            with_statement("huge", "_x = [0] * 2000000000"),
            "larger than the memory",
        ),
    ]
}

#[test]
fn files_that_would_end_the_evaluating_process_are_reported_at_start_at_reload_and_by_the_checks_and_the_hub_stays_up()
 {
    let fatal = fatal_definitions();
    // --- at start ---
    let site = Site::start("", |types| {
        std::fs::write(types.join("flask.star"), flask_star()).unwrap();
        for (file, text, _) in &fatal {
            std::fs::write(types.join(file), text).unwrap();
        }
    });
    if site.hub.log().contains("may not lower its resource limits") {
        // `huge.star` would be ended by the kernel only after it had
        // filled this machine's memory.
        eprintln!("SKIPPED: a process may not lower its resource limits here");
        return;
    }
    let serving = format!("serve --config {}", site.hub.config_path().display());
    let hub_at_start = pids(&serving);
    assert_eq!(hub_at_start.len(), 1, "{hub_at_start:?}");
    assert_eq!(site.listed("flask").unwrap()["origin"], "operator");
    let list = site.types_json();
    let skipped = list["skipped"].as_array().unwrap();
    assert_eq!(skipped.len(), fatal.len(), "{list}");
    for (file, _, says) in &fatal {
        let entry = skipped
            .iter()
            .find(|s| s["file"] == *file)
            .unwrap_or_else(|| panic!("{file} is not reported: {list}"));
        let why = entry["error"].as_str().unwrap();
        assert!(why.contains(says), "{file}: {why}");
    }

    // --- at a reload: the same, and the type that was fine is kept ---
    let answer = site.reload_json();
    for (file, _, says) in &fatal {
        let entry = item(&answer, file);
        assert_eq!(entry["result"], "skipped", "{entry}");
        assert!(entry["error"].as_str().unwrap().contains(says), "{entry}");
    }
    assert_eq!(item(&answer, "flask.star")["result"], "unchanged");
    // The two the text shows have their line.
    assert_eq!(item(&answer, "brackets.star")["line"], 60, "{answer}");

    // An installed definition is replaced by such a text: the earlier
    // definition stays in use.
    site.install(
        "flask.star",
        &with_statement("flask", "_x = [0] * 2000000000"),
    );
    let answer = site.reload_json();
    let entry = item(&answer, "flask.star");
    assert_eq!(entry["result"], "skipped", "{entry}");
    assert_eq!(entry["type"], "flask");
    assert!(site.listed("flask").unwrap()["load_error"].is_string());

    // --- `content-types check`, through the API ---
    for (file, text, says) in &fatal {
        let draft = draft(&site, file, text);
        let ran = site.admin(&["content-types", "check", draft.to_str().unwrap()]);
        assert_eq!(ran.code, 1, "{file}: {}", ran.all());
        assert!(ran.all().contains(says), "{file}: {}", ran.all());
    }

    // --- `openseat-hub check`, beside the running Hub ---
    let check = site.hub.operator(&["check"]);
    assert_ne!(check.code, 0, "{}", check.all());
    for (file, _, says) in &fatal {
        let line = check
            .stdout
            .lines()
            .find(|l| l.contains(&format!("PROBLEM: {file}")))
            .unwrap_or_else(|| panic!("{file} is not a problem of the check:\n{}", check.all()));
        assert!(line.contains(says), "{line}");
    }

    // The Hub is the process that was started, and it answers.
    assert_eq!(pids(&serving), hub_at_start, "{}", site.hub.log());
    assert_eq!(site.listed("flask").unwrap()["origin"], "operator");
}

/// `plan` of an operator's type runs in a child of the Hub at every
/// deployment. A bundle that makes the definition build a value which
/// ends the process holding it fails its own deployment, with the
/// limit's code; the Hub serves on, and the same type deploys a bundle
/// that does not.
#[test]
fn a_bundle_that_makes_plan_end_its_process_fails_its_deployment_and_the_hub_and_the_type_go_on() {
    let mut site = Site::start("", |_| {});
    let star = flask_star().replace(
        "def plan(ctx):\n",
        "def _nest():\n    x = []\n    for i in range(200000):\n        x = [x]\n    return x\n\n\
         def plan(ctx):\n    if ctx.bundle.has(\"deep.txt\"):\n        fail(\"plan.missing_package\", str(_nest())[:5])\n",
    );
    assert!(star.contains("_nest"));
    site.install("flask.star", &star);
    site.reload().ok();
    let dir = site.flask_project("flask-deep");
    std::fs::write(dir.join("deep.txt"), "deep\n").unwrap();
    let failed = site.deploy(&dir);
    assert_ne!(failed.code, 0, "{}", failed.all());
    assert!(
        failed.all().contains("plan.script_limit") && failed.all().contains("used up its stack"),
        "{}",
        failed.all()
    );
    // The Hub is there, and the type is.
    assert!(site.listed("flask").is_some());
    std::fs::remove_file(dir.join("deep.txt")).unwrap();
    site.deploy(&dir).ok();
    site.serves_the_marker("flask-deep");
}
