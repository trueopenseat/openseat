//! Scripts and documents for real: the `openseat-hub` binary with the
//! testing-only `process` backend, the `openseat` CLI, and the fixtures in
//! the repository's `tests/fixtures`. These are the acceptance lines G-3,
//! G-4 and G-5 of the jobs milestone.
//!
//! The script tests need bash, and for the Python fixture uv, Python at
//! `/usr/local/bin/python3` and a network that reaches the package index.
//!
//! The document tests need tools this repository does not hold:
//!
//! *   `OPENSEAT_TEST_QUARTO`: the path of the `quarto` program, version
//!     1.11.9. Without it every test that renders with Quarto is SKIPPED
//!     and says so.
//! *   `OPENSEAT_TEST_PANDOC`: the path of the `pandoc` program, version
//!     3.9. Without it the R Markdown test is SKIPPED and says so.
//!
//! The tests of published outputs, of their limits and of hostile output
//! need no tool: their output is written by a script of the bundle, with
//! the test content type `output-script` (`tests/fixtures/output-type`),
//! so that they run on every kind (C145(3)).
//!
//! The R fixtures follow the R tests: a machine without R fails them
//! unless `OPENSEAT_SKIP_R_TESTS=1`, and R packages come from
//! `OPENSEAT_TEST_R_REPOSITORY` or Posit Public Package Manager.
//!
//! One line of G-4 is tested elsewhere: an output beyond `outputs_kept` is
//! removed ten minutes after it was replaced, which `openseat-deploy`
//! tests with a clock it moves. One line of G-3 is not tested here: a run that ends while the Hub is
//! stopped keeps its exit code only on a backend whose runs outlive the
//! Hub. The `process` backend loses it. `e2e_systemd.rs` tests that line
//! on the systemd backend, and `openseat-deploy` tests it on the fake one.
//!
//! Part of the neutral suite: with `OPENSEAT_TEST_BACKEND=systemd` it runs
//! on the systemd backend (`scripts/host-tests.sh neutral`), and the parts
//! that name the `process` backend say that they are skipped.

mod common;

#[path = "common/types_dir.rs"]
mod types_dir;

use common::{ADMIN_PASSWORD, Hub, Ran, cli_command, hub_binary};
use serde_json::Value;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const QUARTO_VARIABLE: &str = "OPENSEAT_TEST_QUARTO";
const PANDOC_VARIABLE: &str = "OPENSEAT_TEST_PANDOC";
const SKIP_R_VARIABLE: &str = "OPENSEAT_SKIP_R_TESTS";
const REPOSITORY_VARIABLE: &str = "OPENSEAT_TEST_R_REPOSITORY";
const RENV_VARIABLE: &str = "OPENSEAT_TEST_RENV_VERSION";
const DEFAULT_REPOSITORY: &str = "https://packagemanager.posit.co/cran/latest";
const BOB_PASSWORD: &str = "bob has a long password too";
/// The longest a test waits for something the Hub does. A limit and not
/// an expectation: on a machine whose processors were all busy, a test of
/// this file that takes 12 seconds alone was seen to take 215.
const LONG: Duration = Duration::from_secs(300);

// ---------------------------------------------------------------- tools

/// A tool the operator installs, found through a variable.
struct Tool {
    name: &'static str,
    program: PathBuf,
    version: String,
}

/// The tool a variable names, or `None` with a line that says what did
/// not run.
fn tool_or_skip(name: &'static str, variable: &str, what: &str) -> Option<Tool> {
    let Some(program) = std::env::var_os(variable).map(PathBuf::from) else {
        eprintln!(
            "SKIPPED: {what} did not run: {variable} is not set. Set it to the path of \
             the `{name}` program."
        );
        return None;
    };
    assert!(
        program.is_file(),
        "{variable} names {}, which is not a file",
        program.display()
    );
    let output = Command::new(&program)
        .arg("--version")
        .output()
        .unwrap_or_else(|e| panic!("{} does not run: {e}", program.display()));
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    // `quarto --version` prints the version; `pandoc --version` prints
    // `pandoc 3.9` and more lines.
    let version = text
        .lines()
        .next()
        .unwrap_or_default()
        .split_whitespace()
        .last()
        .unwrap_or_default()
        .to_owned();
    assert!(!version.is_empty(), "{variable}: no version in {text:?}");
    Some(Tool {
        name,
        program,
        version,
    })
}

fn quarto_or_skip(what: &str) -> Option<Tool> {
    if left_out_without_tools(what, "Quarto") {
        return None;
    }
    tool_or_skip("quarto", QUARTO_VARIABLE, what)
}

/// Whether a test of a document tool is left out because the backend is
/// `podman`: there a run takes its tools from the record of its image's id
/// (C138(4)), and the test image holds no Quarto and no Pandoc. Only a
/// test all of which needs the tool is left out (C145(3)); what such a
/// test would show of outputs is shown with `output-script`.
fn left_out_without_tools(what: &str, tool: &str) -> bool {
    common::left_out_on_podman(
        &format!("{what}: all of it needs {tool}, which the test image does not hold"),
        "C145(3)",
    )
}

fn append_config(hub: &Hub, text: &str) {
    let mut config = std::fs::read_to_string(hub.config_path()).unwrap();
    config.push_str(text);
    std::fs::write(hub.config_path(), config).unwrap();
}

fn install(hub: &Hub, tool: &Tool) {
    // On systemd the Hub lists the helper's tools already, which
    // `scripts/host-tests.sh` took from the same variables.
    if common::test_backend() == common::TestBackend::Systemd {
        assert!(
            common::host_config()
                .tools
                .installed
                .iter()
                .any(|t| t.name == tool.name),
            "the helper's configuration lists no tool `{}`; run the test through \
             `scripts/host-tests.sh`",
            tool.name
        );
        return;
    }
    append_config(
        hub,
        &format!(
            "\n[[tools.installed]]\nname = \"{}\"\nversion = \"{}\"\npath = \"{}\"\n",
            tool.name,
            tool.version,
            tool.program.parent().unwrap().display()
        ),
    );
}

/// An R installation, as `openseat-hub detect-interpreters` reports it.
struct R {
    version: String,
    path: PathBuf,
}

/// R, or `None` where the skip was asked for by name. A machine without R
/// fails the test otherwise, as it fails the R tests.
/// On systemd it is the R of the helper's configuration, which the Hub
/// lists already.
fn r_or_skip(what: &str) -> Option<R> {
    if common::left_out_on_podman(
        &format!("{what}: R environments are refused on this kind until an R image was tried"),
        "C108",
    ) {
        return None;
    }
    let first = if common::test_backend() == common::TestBackend::Systemd {
        common::host_config().interpreters.r.first().map(|r| R {
            version: r.version.clone(),
            path: r.path.clone(),
        })
    } else {
        let output = Command::new(hub_binary())
            .arg("detect-interpreters")
            .output()
            .expect("the Hub binary runs");
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        let found: toml::Table = text.parse().expect("the output is configuration");
        found
            .get("interpreters")
            .and_then(|i| i.get("r"))
            .and_then(|r| r.get(0))
            .map(|first| R {
                version: first["version"].as_str().unwrap().to_owned(),
                path: first["path"].as_str().unwrap().into(),
            })
    };
    match first {
        Some(first) => Some(first),
        None if std::env::var(SKIP_R_VARIABLE).as_deref() == Ok("1") => {
            eprintln!("SKIPPED: {what} did not run: no R was found ({SKIP_R_VARIABLE}=1)");
            None
        }
        None => panic!(
            "{what} cannot run here: `openseat-hub detect-interpreters` found no R. Install \
             R, or set {SKIP_R_VARIABLE}=1 where it is acceptable and visible that R content \
             is not tested"
        ),
    }
}

/// Lists R with its package repository and the hosts a build may reach.
/// On systemd the Hub lists the helper's already.
fn configure_r(hub: &Hub, r: &R) {
    if common::test_backend() == common::TestBackend::Systemd {
        return;
    }
    if let Ok(version) = std::env::var(RENV_VARIABLE) {
        let config = std::fs::read_to_string(hub.config_path()).unwrap();
        let config = config.replace(
            "[tools]\n",
            &format!("[tools]\nrenv_version = \"{version}\"\n"),
        );
        std::fs::write(hub.config_path(), config).unwrap();
    }
    let repository =
        std::env::var(REPOSITORY_VARIABLE).unwrap_or_else(|_| DEFAULT_REPOSITORY.to_owned());
    let host = repository
        .strip_prefix("https://")
        .unwrap_or_else(|| panic!("{REPOSITORY_VARIABLE} must be an https URL: {repository}"))
        .split('/')
        .next()
        .unwrap()
        .to_owned();
    let also = if host == "packagemanager.posit.co" {
        ", \"rspm-sync.rstudio.com\""
    } else {
        ""
    };
    let platform = std::fs::read_to_string("/etc/os-release")
        .unwrap_or_default()
        .lines()
        .find_map(|line| line.strip_prefix("VERSION_CODENAME="))
        .map_or_else(
            || "noble".to_owned(),
            |name| name.trim_matches('"').to_owned(),
        );
    append_config(
        hub,
        &format!(
            "\n[[interpreters.r]]\nversion = \"{}\"\npath = \"{}\"\n\
             \n[repositories]\nr = \"{repository}\"\nr_platform = \"{platform}\"\n\
             allowed_hosts = [\"pypi.org\", \"files.pythonhosted.org\", \"{host}\"{also}]\n",
            r.version,
            r.path.display()
        ),
    );
}

// ------------------------------------------------------------- the Hub

/// Starts the Hub and signs the administrator in on the profile `admin`.
fn started(mut hub: Hub) -> Hub {
    let otp = hub.operator(&["init-admin"]).ok().stdout.trim().to_owned();
    hub.start();
    hub.login("admin", "admin", &otp, Some(ADMIN_PASSWORD), true)
        .ok();
    hub
}

/// Creates an account and signs it in on a profile of its own.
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

fn admin(hub: &Hub, cwd: Option<&Path>, args: &[&str]) -> Ran {
    hub.cli("admin", cwd, args, None)
}

fn api(hub: &Hub, method: &str, path: &str) -> common::Reply {
    hub.api(method, path, Some(&hub.token("admin")), None)
}

// ------------------------------------------------------------ projects

/// A fixture of the repository's `tests/fixtures`.
fn repo_fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(name)
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// A copy of a fixture in a project directory named after the space.
fn project(hub: &Hub, fixture: &str, space: &str) -> PathBuf {
    let dir = hub.dir.path().join("projects").join(space);
    copy_tree(&repo_fixture(fixture), &dir);
    dir
}

/// `openseat init` in the project. The server detects the type.
fn init(hub: &Hub, dir: &Path, expected: &str) {
    let ran = admin(hub, Some(dir), &["init"]).ok();
    let file = project_file(dir);
    assert_eq!(
        file["space"]["type"].as_str(),
        Some(expected),
        "{}",
        ran.all()
    );
}

fn project_file(dir: &Path) -> toml::Table {
    std::fs::read_to_string(dir.join("openseat.toml"))
        .unwrap()
        .parse()
        .unwrap()
}

/// Sets `[table] key = value` in the project file.
fn set(dir: &Path, table: &str, key: &str, value: impl Into<toml::Value>) {
    let mut file = project_file(dir);
    file.entry(table.to_owned())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut()
        .unwrap()
        .insert(key.to_owned(), value.into());
    std::fs::write(dir.join("openseat.toml"), file.to_string()).unwrap();
}

/// The R the project asks for is the one that is installed, whatever
/// version its lockfile was written with.
fn use_installed_r(dir: &Path, r: &R) {
    set(dir, "runtime", "r", r.version.clone());
}

fn deploy(hub: &Hub, dir: &Path) -> Ran {
    let ran = admin(hub, Some(dir), &["deploy"]);
    assert_eq!(ran.code, 0, "the deployment failed:\n{}", ran.all());
    ran
}

/// A space of one bash script, deployed. `settings` are `[job]` values.
fn bash_space(hub: &Hub, space: &str, script: &str, settings: &[(&str, toml::Value)]) -> PathBuf {
    let dir = hub.dir.path().join("projects").join(space);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("main.sh"), script).unwrap();
    init(hub, &dir, "script-bash");
    for (key, value) in settings {
        set(&dir, "job", key, value.clone());
    }
    deploy(hub, &dir);
    dir
}

/// A script that writes `word` and then waits until `gate` exists.
fn gated(word: &str, gate: &Path) -> String {
    format!(
        "#!/bin/bash\necho {word}\nwhile [ ! -e {} ]; do sleep 0.1; done\necho released\n",
        gate.display()
    )
}

// ---------------------------------------------------------------- runs

/// Asks for a run through the API. The answer, whatever it is.
fn request(hub: &Hub, space: &str) -> common::Reply {
    api(hub, "POST", &format!("/api/v1/spaces/{space}/runs"))
}

/// Asks for a run that must be accepted. Its record.
fn request_run(hub: &Hub, space: &str) -> Value {
    let reply = request(hub, space);
    assert_eq!(reply.status, 202, "{}", reply.text());
    reply.json()
}

fn run_of(hub: &Hub, id: &str) -> Value {
    let reply = api(hub, "GET", &format!("/api/v1/runs/{id}"));
    assert_eq!(reply.status, 200, "{}", reply.text());
    reply.json()
}

/// The runs of a space, newest first.
fn runs(hub: &Hub, space: &str) -> Vec<Value> {
    let reply = api(hub, "GET", &format!("/api/v1/spaces/{space}/runs"));
    assert_eq!(reply.status, 200, "{}", reply.text());
    reply.json()["items"].as_array().unwrap().clone()
}

fn outputs(hub: &Hub, space: &str) -> Vec<Value> {
    let reply = api(hub, "GET", &format!("/api/v1/spaces/{space}/outputs"));
    assert_eq!(reply.status, 200, "{}", reply.text());
    reply.json()["items"].as_array().unwrap().clone()
}

fn id_of(run: &Value) -> String {
    run["id"].as_str().unwrap().to_owned()
}

/// Waits until the run is in `state`. A run that ends in another state
/// fails the test at once, with the run as the Hub reports it.
fn wait_state(hub: &Hub, id: &str, state: &str) -> Value {
    hub.wait_for(&format!("run {id} to be {state}"), LONG, || {
        let run = run_of(hub, id);
        let now = run["state"].as_str().unwrap_or_default();
        assert!(
            now == state || matches!(now, "queued" | "running"),
            "run {id} ended `{now}`, not `{state}`: {run}\nHub log:\n{}",
            hub.log()
        );
        (now == state).then_some(run)
    })
}

/// Waits until the run's log holds `text`: the run's own program has
/// started. A run is recorded `running` before its unit is started.
fn wait_log(hub: &Hub, id: &str, text: &str) {
    hub.wait_for(&format!("run {id} to write {text:?}"), LONG, || {
        let log = admin(hub, None, &["runs", "log", id]);
        if !log.stdout.contains(text) {
            // It must still be going.
            assert_going(hub, id);
            return None;
        }
        Some(())
    });
}

fn assert_going(hub: &Hub, id: &str) {
    let run = run_of(hub, id);
    let now = run["state"].as_str().unwrap_or_default();
    assert!(
        matches!(now, "queued" | "running"),
        "run {id} ended `{now}` before it wrote what was waited for: {run}"
    );
}

/// Waits until the run is over and checks that it ended in `state`. If
/// not, the run as the Hub reports it (its message says why it ended so)
/// and the Hub's log are printed.
fn ended_as(hub: &Hub, id: &str, state: &str) -> Value {
    let run = wait_over(hub, id);
    assert_eq!(
        run["state"],
        state,
        "run {id}: {run}\nHub log:\n{}",
        hub.log()
    );
    run
}

/// Waits until the run is over, whatever its end.
fn wait_over(hub: &Hub, id: &str) -> Value {
    hub.wait_for(&format!("run {id} to end"), LONG, || {
        let run = run_of(hub, id);
        let state = run["state"].as_str().unwrap().to_owned();
        (!matches!(state.as_str(), "queued" | "running")).then_some(run)
    })
}

/// For a failure's report: the record of each run the `process` backend
/// started (its process and when its time is up), whether it has a
/// result, whether that process is still there, and which scripts run.
fn left_of_runs(hub: &Hub) -> String {
    let mut text = String::new();
    let mut found = Vec::new();
    files_named(hub.dir.path(), "run.json", &mut found);
    for path in found {
        let record = std::fs::read_to_string(&path).unwrap_or_default();
        let result = path.with_file_name("result.json");
        let result = std::fs::read_to_string(&result).unwrap_or_else(|_| "none".into());
        let pid = serde_json::from_str::<Value>(&record)
            .ok()
            .and_then(|record| record["pid"].as_i64());
        let process = pid.map_or_else(
            || "no process id".to_owned(),
            |pid| {
                std::fs::read_to_string(format!("/proc/{pid}/stat"))
                    .unwrap_or_else(|_| "gone".into())
            },
        );
        text.push_str(&format!(
            "{}: {record}; result: {result}; process: {process}\n",
            path.display()
        ));
    }
    let scripts = Command::new("pgrep")
        .args(["-a", "-f", "main.sh"])
        .output()
        .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
        .unwrap_or_default();
    text.push_str(&format!("scripts running: {scripts}"));
    text
}

/// Every file below `dir` whose name holds `part`.
fn files_named(dir: &Path, part: &str, found: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if entry.file_name().to_string_lossy().contains(part) {
            found.push(path.clone());
        }
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            files_named(&path, part, found);
        }
    }
}

/// What the space answers to its administrator.
fn get(hub: &Hub, space: &str, path: &str, headers: &[(&str, &str)]) -> common::Reply {
    let bearer = format!("Bearer {}", hub.token("admin"));
    let mut all = vec![("Authorization", bearer.as_str())];
    all.extend_from_slice(headers);
    hub.space(space, "GET", path, &all)
}

// ------------------------------------------------------- G-3: scripts

#[test]
fn the_bash_fixture_is_detected_deployed_and_its_run_is_followed_to_exit_0() {
    let hub = started(Hub::new());
    let space = "script-bash-fixture";
    let dir = project(&hub, "script-bash", space);
    init(&hub, &dir, "script-bash");
    let deployed = deploy(&hub, &dir);
    // A script does not run when it is deployed.
    assert!(runs(&hub, space).is_empty(), "{}", deployed.all());
    let status = admin(&hub, None, &["status", "--space", space]).ok();
    assert!(status.stdout.contains("not run yet") || status.stdout.contains("no output"));

    let ran = admin(&hub, Some(&dir), &["run", "--follow"]).ok();
    assert!(
        ran.stdout.contains("OPENSEAT_FIXTURE script-bash"),
        "{}",
        ran.all()
    );
    let all = runs(&hub, space);
    assert_eq!(all.len(), 1);
    assert_eq!(all[0]["state"], "succeeded");
    assert_eq!(all[0]["exit_code"], 0);
    assert_eq!(all[0]["trigger"], "api");
    assert_eq!(all[0]["requested_by"], "admin");
    assert_eq!(all[0]["version"], 1);

    // The log is there afterwards too, and the list names the run.
    let id = id_of(&all[0]);
    let log = admin(&hub, None, &["runs", "log", &id]).ok();
    assert!(log.stdout.contains("OPENSEAT_FIXTURE script-bash"));
    let listed = admin(&hub, None, &["runs", space]).ok();
    assert!(listed.stdout.contains(&id), "{}", listed.stdout);
    let shown = admin(&hub, None, &["runs", "show", &id]).ok();
    assert!(shown.stdout.contains("succeeded"), "{}", shown.stdout);

    // The space names its last run; a script has no output to serve.
    let described = api(&hub, "GET", &format!("/api/v1/spaces/{space}")).json();
    assert_eq!(described["last_run"]["id"], id.as_str(), "{described}");
    assert_eq!(described["last_run"]["state"], "succeeded", "{described}");
    assert!(described["last_run"]["reason"].is_null(), "{described}");
    assert!(described["current_output"].is_null(), "{described}");
    let status = admin(&hub, None, &["status", "--space", space]).ok();
    assert!(
        status
            .stdout
            .contains(&format!("last run: {id} succeeded\n")),
        "{}",
        status.stdout
    );
    assert!(
        status.stdout.contains("output:   none\n"),
        "{}",
        status.stdout
    );
}

#[test]
fn the_python_fixture_is_detected_deployed_and_its_run_is_followed_to_exit_0() {
    let hub = started(Hub::new());
    let dir = project(&hub, "script-python", "script-python-fixture");
    init(&hub, &dir, "script-python");
    set(&dir, "runtime", "python", common::python_version());
    deploy(&hub, &dir);
    let ran = admin(&hub, Some(&dir), &["run", "--follow"]).ok();
    assert!(
        ran.stdout.contains("OPENSEAT_FIXTURE script-python"),
        "{}",
        ran.all()
    );
    // The locked package is the one the script imported.
    assert!(ran.stdout.contains("idna 3.10"), "{}", ran.all());
}

#[test]
fn the_r_fixture_is_detected_deployed_and_its_run_is_followed_to_exit_0() {
    let Some(r) = r_or_skip("the R script test") else {
        return;
    };
    let hub = Hub::new();
    configure_r(&hub, &r);
    let hub = started(hub);
    let dir = project(&hub, "script-r", "script-r-fixture");
    init(&hub, &dir, "script-r");
    use_installed_r(&dir, &r);
    deploy(&hub, &dir);
    let ran = admin(&hub, Some(&dir), &["run", "--follow"]).ok();
    assert!(
        ran.stdout.contains("OPENSEAT_FIXTURE script-r"),
        "{}",
        ran.all()
    );
    assert!(ran.stdout.contains("R6 2.5.1"), "{}", ran.all());
}

#[test]
fn a_script_that_exits_3_makes_the_command_exit_3() {
    let hub = started(Hub::new());
    let dir = bash_space(&hub, "exits-three", "echo before the end\nexit 3\n", &[]);
    let ran = admin(&hub, Some(&dir), &["run", "--follow"]);
    assert_eq!(ran.code, 3, "{}", ran.all());
    assert!(ran.stdout.contains("before the end"), "{}", ran.all());
    assert!(ran.stderr.contains("run.failed"), "{}", ran.all());
    let all = runs(&hub, "exits-three");
    assert_eq!(all.len(), 1, "a run is not retried unless asked for");
    assert_eq!(all[0]["state"], "failed");
    assert_eq!(all[0]["exit_code"], 3);
    assert_eq!(all[0]["reason"], "run.failed");

    // `--wait` prints no log and ends the same way.
    let waited = admin(&hub, Some(&dir), &["run", "--wait"]);
    assert_eq!(waited.code, 3, "{}", waited.all());
    assert!(!waited.stdout.contains("before the end"));
}

/// The message of a run that its time limit ended names the limit and
/// the setting.
fn assert_timed_out_message(run: &Value, limit: &str) {
    let message = run["message"].as_str().unwrap_or_default();
    assert!(
        message.contains(&format!("took longer than {limit}"))
            && message.contains("`[job] run_timeout`"),
        "{run}"
    );
}

#[test]
fn a_run_longer_than_its_time_limit_is_ended_also_when_the_hub_is_stopped_during_it() {
    let mut hub = started(Hub::new());
    let space = "takes-too-long";
    bash_space(
        &hub,
        space,
        "echo started\nsleep 300\n",
        &[("run_timeout", "3s".into())],
    );
    let run = request_run(&hub, space);
    let ended = wait_state(&hub, &id_of(&run), "timed_out");
    assert_eq!(ended["reason"], "run.timed_out");
    assert!(ended["exit_code"].is_null(), "{ended}");
    assert_timed_out_message(&ended, "3s");

    // The Hub is away while the limit passes. This run has a longer
    // limit: the test must see it running and stop the Hub before the
    // limit passes, and on a busy machine three seconds can pass between
    // two looks at the run, which then is never seen running.
    let away = "takes-too-long-while-away";
    bash_space(
        &hub,
        away,
        "echo started\nsleep 300\n",
        &[("run_timeout", "20s".into())],
    );
    let space = away;
    let run = request_run(&hub, space);
    // The script itself runs. A run is recorded `running` before its
    // unit is started: a Hub stopped in between never started it, and
    // the next Hub records it lost (see the deployer's test
    // `a_run_whose_start_a_stopped_hub_cut_off_is_recorded_as_lost`).
    wait_log(&hub, &id_of(&run), "started");
    hub.stop();
    // The run began before the Hub stopped, so its limit has passed
    // when this time is over.
    std::thread::sleep(Duration::from_secs(22));
    // What the run left while no Hub ran. It is printed only when the
    // test fails, and says whether the run's program was still there for
    // the next Hub to find.
    eprintln!("before the Hub starts again:\n{}", left_of_runs(&hub));
    hub.start();
    let ended = wait_state(&hub, &id_of(&run), "timed_out");
    assert_eq!(ended["reason"], "run.timed_out");
    // Its own limit ended it, not a stop of the Hub that went away: a
    // stopping Hub stops no run (C136(2)), and a stop is never read as the
    // program's failure (C136(3)).
    assert_timed_out_message(&ended, "20s");
    // The script's process is gone.
    if common::mechanism_only("the run is a process that names the test's directory") {
        return;
    }
    let left = Command::new("pgrep")
        .args(["-f", &format!("{}/", hub.dir.path().display())])
        .output()
        .unwrap();
    let left = String::from_utf8_lossy(&left.stdout);
    for pid in left.lines() {
        let command = std::fs::read_to_string(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        assert!(
            !command.contains("main.sh"),
            "the script still runs: {command}"
        );
    }
}

#[test]
fn skip_refuses_a_second_request_and_queue_runs_it_later_with_the_version_it_asked_for() {
    if common::mechanism_only("a run waits for a file of the test's directory") {
        return;
    }
    let hub = Hub::new();
    append_config(&hub, "\n[limits]\nrun_queue = 1\n");
    let hub = started(hub);
    let gate = hub.dir.path().join("gate");

    // --- skip, the default ---
    let skip_gate = hub.dir.path().join("skip-gate");
    bash_space(&hub, "skipping", &gated("first", &skip_gate), &[]);
    let first = request_run(&hub, "skipping");
    let refused = request(&hub, "skipping");
    assert_eq!(refused.status, 409, "{}", refused.text());
    assert_eq!(refused.json()["code"], "run.already_active");
    let by_cli = admin(&hub, None, &["run", "skipping"]);
    assert_eq!(by_cli.code, 1);
    assert!(
        by_cli.stderr.contains("run.already_active"),
        "{}",
        by_cli.all()
    );
    std::fs::write(&skip_gate, "").unwrap();
    ended_as(&hub, &id_of(&first), "succeeded");

    // --- queue ---
    let dir = bash_space(
        &hub,
        "queueing",
        &gated("version one", &gate),
        &[("concurrency", "queue".into())],
    );
    let first = request_run(&hub, "queueing");
    wait_state(&hub, &id_of(&first), "running");
    let second = request_run(&hub, "queueing");
    assert_eq!(second["state"], "queued");
    // Beyond `limits.run_queue`.
    let full = request(&hub, "queueing");
    assert_eq!(full.status, 429, "{}", full.text());
    assert_eq!(full.json()["code"], "run.queue_full");

    // A newer version is deployed while the second run waits.
    std::fs::write(dir.join("main.sh"), "echo version two\n").unwrap();
    deploy(&hub, &dir);
    assert_eq!(run_of(&hub, &id_of(&second))["state"], "queued");
    std::fs::write(&gate, "").unwrap();
    ended_as(&hub, &id_of(&first), "succeeded");
    let second = wait_over(&hub, &id_of(&second));
    assert_eq!(second["state"], "succeeded");
    assert_eq!(second["version"], 1, "{second}");
    let log = admin(&hub, None, &["runs", "log", &id_of(&second)]).ok();
    assert!(log.stdout.contains("version one"), "{}", log.stdout);
    assert!(!log.stdout.contains("version two"), "{}", log.stdout);
    // The first run started before the second.
    let first = run_of(&hub, &id_of(&first));
    assert!(first["finished_at"].as_str() <= second["started_at"].as_str());

    // A run asked for now is of the new version.
    let third = admin(&hub, None, &["run", "queueing", "--follow"]).ok();
    assert!(third.stdout.contains("version two"), "{}", third.all());
}

#[test]
fn with_one_run_at_a_time_two_spaces_with_waiting_runs_take_turns() {
    if common::mechanism_only("a run waits for and writes files of the test's directory") {
        return;
    }
    let hub = Hub::new();
    append_config(&hub, "\n[limits]\nconcurrent_runs = 1\nrun_queue = 5\n");
    let hub = started(hub);
    let gate = hub.dir.path().join("gate");
    let order = hub.dir.path().join("order");
    for space in ["turn-a", "turn-b"] {
        let script = format!(
            "#!/bin/bash\necho {space} >> {}\nwhile [ ! -e {} ]; do sleep 0.1; done\n",
            order.display(),
            gate.display()
        );
        bash_space(&hub, space, &script, &[("concurrency", "queue".into())]);
    }
    let first = request_run(&hub, "turn-a");
    wait_state(&hub, &id_of(&first), "running");
    let mut waiting = Vec::new();
    for space in ["turn-a", "turn-a", "turn-b", "turn-b"] {
        let run = request_run(&hub, space);
        assert_eq!(run["state"], "queued");
        waiting.push(id_of(&run));
    }
    // Only one runs: the others wait for the server's one place.
    std::thread::sleep(Duration::from_millis(1500));
    for id in &waiting {
        assert_eq!(run_of(&hub, id)["state"], "queued");
    }
    std::fs::write(&gate, "").unwrap();
    for id in &waiting {
        ended_as(&hub, id, "succeeded");
    }
    let order = std::fs::read_to_string(&order).unwrap();
    let started: Vec<&str> = order.lines().collect();
    assert_eq!(started.len(), 5, "{order}");
    assert_eq!(started[0], "turn-a");
    // The space that did not just run goes first, and then they alternate.
    assert_eq!(
        &started[1..],
        ["turn-b", "turn-a", "turn-b", "turn-a"],
        "{order}"
    );
}

#[test]
fn a_failed_run_is_tried_once_more_and_a_timed_out_run_is_not() {
    let hub = started(Hub::new());
    bash_space(
        &hub,
        "slow-retried",
        "sleep 300\n",
        &[("retries", 1.into()), ("run_timeout", "2s".into())],
    );
    bash_space(
        &hub,
        "retried",
        "echo no luck\nexit 1\n",
        &[("retries", 1.into())],
    );
    let slow = request_run(&hub, "slow-retried");
    let first = request_run(&hub, "retried");
    ended_as(&hub, &id_of(&first), "failed");
    ended_as(&hub, &id_of(&slow), "timed_out");

    // The second attempt comes after the first wait of 30 seconds.
    let all = hub.wait_for("the retry", Duration::from_secs(90), || {
        let all = runs(&hub, "retried");
        (all.len() == 2 && all[0]["state"] == "failed").then_some(all)
    });
    assert_eq!(all[0]["retry_of"], first["id"], "{}", all[0]);
    assert_eq!(all[0]["attempt"], 2);
    assert_eq!(all[0]["trigger"], "retry");
    assert!(all[1]["retry_of"].is_null());
    assert_eq!(all[1]["attempt"], 1);
    // One retry was asked for: no third run follows, and the run that
    // took too long was never tried again.
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(runs(&hub, "retried").len(), 2);
    let slow_runs = runs(&hub, "slow-retried");
    assert_eq!(slow_runs.len(), 1, "{slow_runs:?}");
}

#[test]
fn runs_cancel_ends_a_queued_run_and_a_running_one() {
    let hub = started(Hub::new());
    let gate = hub.dir.path().join("never");
    bash_space(
        &hub,
        "cancelled",
        &gated("waiting", &gate),
        &[("concurrency", "queue".into())],
    );
    let running = request_run(&hub, "cancelled");
    wait_state(&hub, &id_of(&running), "running");
    let queued = request_run(&hub, "cancelled");
    assert_eq!(queued["state"], "queued");

    let ran = admin(&hub, None, &["runs", "cancel", &id_of(&queued)]).ok();
    assert!(ran.stdout.contains("cancelled"), "{}", ran.all());
    let queued = wait_state(&hub, &id_of(&queued), "cancelled");
    assert_eq!(queued["reason"], "run.cancelled");
    assert!(queued["started_at"].is_null(), "it never started: {queued}");

    admin(&hub, None, &["runs", "cancel", &id_of(&running)]).ok();
    let running = wait_state(&hub, &id_of(&running), "cancelled");
    assert_eq!(running["reason"], "run.cancelled");
    // Cancelling again changes nothing and is not an error.
    admin(&hub, None, &["runs", "cancel", &id_of(&running)]).ok();
}

#[test]
fn a_token_with_only_the_run_scope_starts_a_run_and_is_refused_a_deployment() {
    let hub = started(Hub::new());
    let space = "run-by-token";
    let dir = bash_space(&hub, space, "echo by token\nexit 7\n", &[]);
    bash_space(&hub, "another-space", "echo other\n", &[]);
    let made = hub.api(
        "POST",
        "/api/v1/tokens",
        Some(&hub.token("admin")),
        Some(&format!(
            "{{\"label\":\"scheduler\",\"scopes\":[\"run:{space}\"]}}"
        )),
    );
    assert!(matches!(made.status, 200 | 201), "{}", made.text());
    let token = made.json()["value"]
        .as_str()
        .expect("shown once")
        .to_owned();

    let with_token = |cwd: Option<&Path>, args: &[&str]| {
        let mut command = cli_command(&hub.dir.path().join("cli").join("nobody"), args);
        command
            .env("OPENSEAT_SERVER", hub.hub_origin())
            .env("OPENSEAT_TOKEN", &token);
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        common::run(command, None)
    };
    let ran = with_token(None, &["run", space, "--wait"]);
    assert_eq!(ran.code, 7, "{}", ran.all());
    let followed = with_token(None, &["run", space, "--follow"]);
    assert_eq!(followed.code, 7, "{}", followed.all());
    assert!(followed.stdout.contains("by token"), "{}", followed.all());

    let refused = with_token(Some(&dir), &["deploy"]);
    assert_ne!(refused.code, 0, "{}", refused.all());
    assert!(refused.stderr.contains("auth."), "{}", refused.all());
    assert_eq!(
        api(&hub, "GET", &format!("/api/v1/spaces/{space}")).json()["active_version"],
        1,
        "nothing was deployed"
    );
    // The scope is for one space.
    let other = with_token(None, &["run", "another-space"]);
    assert_ne!(other.code, 0, "{}", other.all());
    assert!(runs(&hub, "another-space").is_empty());
}

#[test]
fn beyond_runs_kept_the_oldest_record_and_its_log_are_gone() {
    let hub = started(Hub::new());
    let space = "few-runs-kept";
    let dir = bash_space(&hub, space, "echo kept for a while\n", &[]);
    set(&dir, "retention", "runs_kept", 2);
    deploy(&hub, &dir);
    let mut ids = Vec::new();
    for _ in 0..3 {
        let ran = admin(&hub, None, &["--json", "run", space, "--wait"]).ok();
        let run: Value = serde_json::from_str(&ran.stdout).unwrap();
        ids.push(id_of(&run));
    }
    let kept = hub.wait_for("the oldest run to be removed", LONG, || {
        let all = runs(&hub, space);
        (all.len() == 2).then_some(all)
    });
    assert_eq!(id_of(&kept[0]), ids[2]);
    assert_eq!(id_of(&kept[1]), ids[1]);
    let gone = api(&hub, "GET", &format!("/api/v1/runs/{}", ids[0]));
    assert_eq!(gone.status, 404, "{}", gone.text());
    let mut left = Vec::new();
    files_named(&hub.data_dir(), &ids[0], &mut left);
    assert!(left.is_empty(), "{left:?}");
    let mut logs = Vec::new();
    files_named(&hub.data_dir(), &ids[2], &mut logs);
    assert!(!logs.is_empty(), "a kept run has its log");
}

#[test]
fn init_detects_the_five_job_types() {
    let hub = started(Hub::new());
    for (fixture, expected) in [
        ("script-python", "script-python"),
        ("script-r", "script-r"),
        ("script-bash", "script-bash"),
        ("quarto-r", "quarto"),
        ("quarto-python", "quarto"),
        ("quarto-markdown", "quarto"),
        ("rmarkdown", "rmarkdown"),
        ("failing-render", "quarto"),
        ("hostile-output", "quarto"),
    ] {
        let dir = project(&hub, fixture, &format!("detect-{fixture}"));
        init(&hub, &dir, expected);
    }
}

// ----------------------------------------------------- G-4: documents

/// A Hub with Quarto listed, started.
fn hub_with_quarto(quarto: &Tool, extra: &str) -> Hub {
    let hub = Hub::new();
    install(&hub, quarto);
    append_config(&hub, extra);
    let check = hub.operator(&["check"]);
    assert!(
        check.stdout.contains("quarto") && !check.stdout.contains("PROBLEM"),
        "{}",
        check.all()
    );
    started(hub)
}

/// A Hub, started, whose directory of content types holds the test type
/// `output-script`: a job whose run writes its output with a script of
/// the bundle, with no tool and no environment. The tests of published
/// outputs, of their limits and of hostile output use it, so that they
/// run on every kind (C145(3)). `extra` is added to the configuration.
struct OutputHub {
    hub: Hub,
    _types: tempfile::TempDir,
}

impl std::ops::Deref for OutputHub {
    type Target = Hub;
    fn deref(&self) -> &Hub {
        &self.hub
    }
}

fn output_hub(extra: &str) -> OutputHub {
    let hub = Hub::new();
    let types = types_dir::new();
    let file = types.path().join("output-script.star");
    std::fs::copy(
        repo_fixture("output-type").join("output-script.star"),
        &file,
    )
    .unwrap();
    // A copy keeps the source's mode, which a checkout made with another
    // umask leaves open to the group; the Hub skips such a definition.
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    append_config(
        &hub,
        &format!(
            "\n[content_types]\ndir = \"{}\"\n{extra}",
            types.path().display()
        ),
    );
    OutputHub {
        hub: started(hub),
        _types: types,
    }
}

/// A copy of the `output-script` fixture, a project of that type.
fn output_project(hub: &Hub, space: &str) -> PathBuf {
    let dir = project(hub, "output-script", space);
    std::fs::write(
        dir.join("openseat.toml"),
        format!("schema_version = 1\n\n[space]\nname = \"{space}\"\ntype = \"output-script\"\n"),
    )
    .unwrap();
    dir
}

/// The page a document space serves on `/`, which must be there.
fn page(hub: &Hub, space: &str) -> String {
    let reply = get(hub, space, "/", &[]);
    assert_eq!(reply.status, 200, "{}", reply.text());
    reply.text()
}

/// Deploys a document fixture and checks what `G-4` says of each: the
/// page with the marker for a user who may open the space, 403 for one
/// who may not.
fn deploy_and_open(hub: &Hub, dir: &Path, space: &str, marker: &str) {
    deploy(hub, dir);
    let text = page(hub, space);
    assert!(text.contains(marker), "{text}");
    add_user(hub, "bob", "viewer", BOB_PASSWORD);
    let bob = format!("Bearer {}", hub.token("bob"));
    let denied = hub.space(space, "GET", "/", &[("Authorization", &bob)]);
    assert_eq!(denied.status, 403, "{}", denied.text());
    assert!(!denied.text().contains(marker));
    // The render of the deployment is a run of the space.
    let all = runs(hub, space);
    assert_eq!(all.len(), 1);
    assert_eq!(all[0]["trigger"], "deploy");
    assert_eq!(all[0]["state"], "succeeded");
    assert!(all[0]["output_id"].is_string(), "{}", all[0]);
}

/// The run of a deployment is a step of the deployment. A token with only
/// the `run` scope, which may cancel runs, may not cancel that one: it
/// would make a deployment fail that it may not start.
#[test]
fn a_token_with_only_the_run_scope_does_not_cancel_the_run_of_a_deployment() {
    let hub = output_hub("");
    let space = "cancel-by-token";
    let dir = output_project(&hub, space);
    deploy(&hub, &dir);
    let admin_token = hub.token("admin");
    let made = hub.api(
        "POST",
        "/api/v1/tokens",
        Some(&admin_token),
        Some(&format!(
            "{{\"label\":\"scheduler\",\"scopes\":[\"run:{space}\"]}}"
        )),
    );
    assert!(matches!(made.status, 200 | 201), "{}", made.text());
    let token = made.json()["value"].as_str().unwrap().to_owned();

    let all = runs(&hub, space);
    assert_eq!(all[0]["trigger"], "deploy");
    let of_deployment = format!("/api/v1/runs/{}/cancel", id_of(&all[0]));
    let refused = hub.api("POST", &of_deployment, Some(&token), None);
    assert_eq!(refused.status, 403, "{}", refused.text());
    assert_eq!(refused.json()["code"], "auth.forbidden");
    // The token of a user who may deploy is not refused. The run is
    // over, so nothing changes.
    let allowed = hub.api("POST", &of_deployment, Some(&admin_token), None);
    assert!(matches!(allowed.status, 200 | 202), "{}", allowed.text());
    assert_eq!(allowed.json()["state"], "succeeded");

    // A run the token asked for is the token's to cancel.
    let own = hub.api(
        "POST",
        &format!("/api/v1/spaces/{space}/runs"),
        Some(&token),
        None,
    );
    assert_eq!(own.status, 202, "{}", own.text());
    let own = own.json();
    assert_eq!(own["trigger"], "api");
    let cancelled = hub.api(
        "POST",
        &format!("/api/v1/runs/{}/cancel", id_of(&own)),
        Some(&token),
        None,
    );
    assert!(
        matches!(cancelled.status, 200 | 202),
        "{}",
        cancelled.text()
    );
    wait_over(&hub, &id_of(&own));
}

#[test]
fn a_quarto_document_is_rendered_by_its_deployment_and_served() {
    let Some(quarto) = quarto_or_skip("the Quarto document test") else {
        return;
    };
    let hub = hub_with_quarto(&quarto, "");
    let space = "quarto-markdown-fixture";
    let dir = project(&hub, "quarto-markdown", space);
    init(&hub, &dir, "quarto");
    deploy_and_open(&hub, &dir, space, "OPENSEAT_FIXTURE quarto-markdown");
    // What Quarto rendered, and the resources it copied, are the output.
    let named = get(&hub, space, "/report.html", &[]);
    assert_eq!(named.status, 200);
    assert!(named.text().contains("OPENSEAT_FIXTURE quarto-markdown"));
    let notes = get(&hub, space, "/notes.txt", &[]);
    assert_eq!(notes.status, 200);
    assert!(notes.text().contains("OPENSEAT_FIXTURE notes"));
    let index = get(&hub, space, "/extra/", &[]);
    assert_eq!(index.status, 200, "{}", index.text());
    assert!(index.text().contains("extra index"), "{}", index.text());

    // A render that fails: Quarto's own words are in the log the
    // publisher is shown, and the output stays.
    std::fs::copy(
        repo_fixture("failing-render").join("report.qmd"),
        dir.join("report.qmd"),
    )
    .unwrap();
    let failed = admin(&hub, Some(&dir), &["deploy"]);
    assert_eq!(failed.code, 1, "{}", failed.all());
    assert!(failed.stderr.contains("run.failed"), "{}", failed.all());
    assert!(
        failed.all().contains("missing-part.qmd"),
        "{}",
        failed.all()
    );
    assert!(page(&hub, space).contains("OPENSEAT_FIXTURE quarto-markdown"));
}

#[test]
fn an_output_is_served_with_the_static_rules() {
    let hub = output_hub("");
    let space = "served-output";
    let dir = output_project(&hub, space);
    deploy_and_open(&hub, &dir, space, "OPENSEAT_FIXTURE output-script");
    let bob = format!("Bearer {}", hub.token("bob"));

    // --- the headers of a served file ---
    let reply = get(&hub, space, "/", &[]);
    assert_eq!(reply.header("x-content-type-options"), Some("nosniff"));
    assert_eq!(reply.header("cache-control"), Some("private, no-cache"));
    assert!(
        reply
            .header("content-type")
            .is_some_and(|t| t.starts_with("text/html")),
        "{:?}",
        reply.headers
    );
    let etag = reply.header("etag").expect("an ETag").to_owned();

    // --- a conditional request: access is decided first ---
    let unchanged = get(&hub, space, "/", &[("If-None-Match", &etag)]);
    assert_eq!(unchanged.status, 304);
    assert!(unchanged.body.is_empty());
    let denied = hub.space(
        space,
        "GET",
        "/",
        &[("Authorization", &bob), ("If-None-Match", &etag)],
    );
    assert_eq!(denied.status, 403);
    let anonymous = hub.space(space, "GET", "/", &[("If-None-Match", &etag)]);
    assert!(
        matches!(anonymous.status, 401 | 403),
        "{}",
        anonymous.status
    );

    // --- files, a directory's index, and what is not there ---
    let notes = get(&hub, space, "/notes.txt", &[]);
    assert_eq!(notes.status, 200);
    assert!(notes.text().contains("OPENSEAT_FIXTURE notes"));
    assert!(
        notes
            .header("content-type")
            .is_some_and(|t| t.starts_with("text/plain"))
    );
    let named = get(&hub, space, "/report.html", &[]);
    assert_eq!(named.status, 200);
    assert!(named.text().contains("OPENSEAT_FIXTURE output-script"));
    let index = get(&hub, space, "/extra/", &[]);
    assert_eq!(index.status, 200, "{}", index.text());
    assert!(index.text().contains("extra index"), "{}", index.text());
    let redirect = get(&hub, space, "/extra", &[]);
    assert_eq!(redirect.status, 307);
    assert!(
        redirect
            .header("location")
            .is_some_and(|l| l.ends_with("/extra/")),
        "{:?}",
        redirect.headers
    );
    let unknown = get(&hub, space, "/no-such-page.html", &[]);
    assert_eq!(unknown.status, 404);
    assert_eq!(get(&hub, space, "/extra/no-such-file", &[]).status, 404);

    // --- the Hub host serves no output ---
    for path in ["/notes.txt", "/report.html", "/extra/"] {
        let on_hub = api(&hub, "GET", path);
        assert_eq!(on_hub.status, 404, "{path}: {}", on_hub.text());
        assert!(!on_hub.text().contains("OPENSEAT_FIXTURE"));
    }

    // --- G-5: a path that leaves the output is never a file ---
    for path in [
        "/../../etc/passwd",
        "/%2e%2e/%2e%2e/etc/passwd",
        "/extra/../../../etc/passwd",
        "/extra/%2e%2e/%2e%2e/%2e%2e/etc/passwd",
        "/..%2f..%2fetc%2fpasswd",
        "/%2E%2E/%2E%2E/etc/passwd",
    ] {
        let reply = get(&hub, space, path, &[]);
        assert!(
            matches!(reply.status, 400 | 404),
            "{path}: {}",
            reply.status
        );
        assert!(!reply.text().contains("root:"), "{path}: {}", reply.text());
    }

    // --- only reading ---
    let bearer = format!("Bearer {}", hub.token("admin"));
    let posted = hub.space(space, "POST", "/", &[("Authorization", &bearer)]);
    assert_eq!(posted.status, 405);

    // --- status names what is served ---
    let status = admin(&hub, None, &["status", "--space", space]).ok();
    assert!(status.stdout.contains("output"), "{}", status.stdout);
}

/// The project of the next two tests: the `output-script` fixture with a
/// page that names its version, whose run waits while the file `hold`
/// exists.
fn versioned(hub: &Hub, space: &str) -> (PathBuf, PathBuf) {
    let dir = output_project(hub, space);
    let hold = hub.dir.path().join(format!("hold-{space}"));
    std::fs::write(dir.join("hold.txt"), hold.display().to_string()).unwrap();
    write_version(&dir, "VERSION-ONE");
    (dir, hold)
}

fn write_version(dir: &Path, word: &str) {
    std::fs::write(dir.join("word.txt"), word).unwrap();
}

#[test]
fn a_run_publishes_new_output_and_the_two_newest_outputs_are_always_kept() {
    let hub = output_hub("");
    let space = "published";
    let (dir, _) = versioned(&hub, space);
    set(&dir, "retention", "outputs_kept", 1);
    deploy(&hub, &dir);
    let first = outputs(&hub, space);
    assert_eq!(first.len(), 1);
    assert_eq!(first[0]["current"], true);
    assert_eq!(first[0]["version"], 1);
    let etag = get(&hub, space, "/", &[])
        .header("etag")
        .unwrap()
        .to_owned();

    // --- `openseat run` publishes; the earlier output is listed ---
    let ran = admin(&hub, Some(&dir), &["run", "--wait"]).ok();
    assert!(ran.stderr.contains("published"), "{}", ran.all());
    let second = outputs(&hub, space);
    assert_eq!(second.len(), 2, "{second:?}");
    assert_eq!(second[0]["current"], true);
    assert_eq!(second[1]["current"], false);
    assert_eq!(second[1]["id"], first[0]["id"]);
    assert!(page(&hub, space).contains("VERSION-ONE"));
    // A new output has a new ETag, also for the same bytes.
    let now = get(&hub, space, "/", &[("If-None-Match", &etag)]);
    assert_eq!(now.status, 200);
    let listed = admin(&hub, None, &["runs", "outputs", space]).ok();
    assert!(
        listed.stdout.contains(second[0]["id"].as_str().unwrap()),
        "{}",
        listed.stdout
    );
    // The space says which run of which version produced what it
    // serves, and how its last run ended.
    let newest = runs(&hub, space);
    let producer = second[0]["run_id"].as_str().unwrap();
    assert_eq!(id_of(&newest[0]), producer);
    let described = api(&hub, "GET", &format!("/api/v1/spaces/{space}")).json();
    assert_eq!(
        described["current_output"]["run_id"], producer,
        "{described}"
    );
    assert_eq!(described["current_output"]["version"], 1, "{described}");
    assert_eq!(described["last_run"]["id"], producer, "{described}");
    assert_eq!(described["last_run"]["state"], "succeeded", "{described}");
    let status = admin(&hub, None, &["status", "--space", space]).ok();
    assert!(
        status
            .stdout
            .contains(&format!("output:   of run {producer} (version 1)\n")),
        "{}",
        status.stdout
    );
    assert!(
        status
            .stdout
            .contains(&format!("last run: {producer} succeeded\n")),
        "{}",
        status.stdout
    );

    // --- beyond `outputs_kept`: never the current or the one before ---
    // An output that was replaced stays for ten minutes, for the requests
    // that still read it, so its removal is not seen in the time of this
    // test: `openseat-deploy` tests it with a clock it moves
    // (`outputs_beyond_what_is_kept_are_deleted_but_never_the_last_two`).
    // Here: one output is kept by the setting, and the two newest are
    // there whatever it says.
    admin(&hub, Some(&dir), &["run", "--wait"]).ok();
    let third = outputs(&hub, space);
    assert!(third.len() >= 2, "{third:?}");
    assert_eq!(third[0]["current"], true);
    assert_eq!(third[1]["id"], second[0]["id"], "the one before stays");
    assert_eq!(third.iter().filter(|o| o["current"] == true).count(), 1);
    assert!(page(&hub, space).contains("VERSION-ONE"));
}

#[test]
fn a_late_run_of_an_old_version_does_not_replace_the_output_and_rollback_serves_kept_output() {
    if common::mechanism_only("a run waits for a file of the test's directory") {
        return;
    }
    let hub = output_hub("");
    let space = "old-and-new";
    let (dir, hold) = versioned(&hub, space);
    set(&dir, "job", "concurrency", "allow");
    deploy(&hub, &dir);
    assert!(page(&hub, space).contains("VERSION-ONE"));

    // A run of version 1 that does not finish yet.
    std::fs::write(&hold, "").unwrap();
    let late = request_run(&hub, space);
    wait_state(&hub, &id_of(&late), "running");

    // Version 2 is deployed and rendered meanwhile. Its run waits for
    // nothing.
    write_version(&dir, "VERSION-TWO");
    std::fs::remove_file(dir.join("hold.txt")).unwrap();
    deploy(&hub, &dir);
    assert!(page(&hub, space).contains("VERSION-TWO"));
    assert_eq!(run_of(&hub, &id_of(&late))["state"], "running");

    // The old version's run ends well, and changes nothing that is served.
    std::fs::remove_file(&hold).unwrap();
    let late = wait_over(&hub, &id_of(&late));
    assert_eq!(late["state"], "succeeded", "{late}");
    assert_eq!(late["version"], 1);
    assert!(page(&hub, space).contains("VERSION-TWO"));
    let all = outputs(&hub, space);
    let current: Vec<&Value> = all.iter().filter(|o| o["current"] == true).collect();
    assert_eq!(current.len(), 1);
    assert_eq!(current[0]["version"], 2);
    assert!(
        all.iter()
            .any(|o| o["run_id"] == late["id"] && o["current"] == false),
        "its output is kept, not served: {all:?}"
    );

    // --- rollback: the kept output is served again, without a run ---
    let before = runs(&hub, space).len();
    admin(&hub, None, &["rollback", "1", "--space", space]).ok();
    assert!(page(&hub, space).contains("VERSION-ONE"));
    assert_eq!(runs(&hub, space).len(), before, "nothing was rendered");
    let all = outputs(&hub, space);
    let current: Vec<&Value> = all.iter().filter(|o| o["current"] == true).collect();
    assert_eq!(current.len(), 1);
    assert_eq!(current[0]["version"], 1);
}

#[test]
fn a_quarto_document_with_python_is_restored_rendered_and_served() {
    let Some(quarto) = quarto_or_skip("the Quarto test with Python") else {
        return;
    };
    let hub = hub_with_quarto(&quarto, "");
    let space = "quarto-python-fixture";
    let dir = project(&hub, "quarto-python", space);
    init(&hub, &dir, "quarto");
    set(&dir, "runtime", "python", common::python_version());
    deploy_and_open(&hub, &dir, space, "OPENSEAT_FIXTURE quarto-python");
    // What the code computed is in the page, and the picture beside it.
    let text = page(&hub, space);
    assert!(text.contains("mean 7.5"), "{text}");
    assert_eq!(get(&hub, space, "/dot.png", &[]).status, 200);
}

#[test]
fn a_quarto_document_with_r_is_restored_rendered_and_served() {
    let Some(quarto) = quarto_or_skip("the Quarto test with R") else {
        return;
    };
    let Some(r) = r_or_skip("the Quarto test with R") else {
        return;
    };
    let hub = Hub::new();
    configure_r(&hub, &r);
    install(&hub, &quarto);
    let hub = started(hub);
    let space = "quarto-r-fixture";
    let dir = project(&hub, "quarto-r", space);
    init(&hub, &dir, "quarto");
    use_installed_r(&dir, &r);
    deploy_and_open(&hub, &dir, space, "OPENSEAT_FIXTURE quarto-r");
    let text = page(&hub, space);
    assert!(text.contains("mean 7.5"), "{text}");
}

#[test]
fn an_r_markdown_document_is_restored_rendered_and_served() {
    let what = "the R Markdown test";
    if left_out_without_tools(what, "Pandoc") {
        return;
    }
    let Some(pandoc) = tool_or_skip("pandoc", PANDOC_VARIABLE, what) else {
        return;
    };
    let Some(r) = r_or_skip(what) else {
        return;
    };
    let hub = Hub::new();
    configure_r(&hub, &r);
    install(&hub, &pandoc);
    let hub = started(hub);
    let space = "rmarkdown-fixture";
    let dir = project(&hub, "rmarkdown", space);
    init(&hub, &dir, "rmarkdown");
    use_installed_r(&dir, &r);
    deploy_and_open(&hub, &dir, space, "OPENSEAT_FIXTURE rmarkdown");
    let text = page(&hub, space);
    assert!(text.contains("mean 7.5"), "{text}");
}

// ------------------------------------------------------- G-5: failure

#[test]
fn a_failing_render_over_a_space_with_output_fails_the_deployment_and_changes_nothing() {
    let hub = output_hub("");
    let space = "render-fails";
    let dir = output_project(&hub, space);
    deploy(&hub, &dir);
    let marker = "OPENSEAT_FIXTURE output-script";
    assert!(page(&hub, space).contains(marker));
    let etag = get(&hub, space, "/", &[])
        .header("etag")
        .unwrap()
        .to_owned();

    std::fs::write(dir.join("fail.txt"), "it needs missing-part.txt\n").unwrap();
    let failed = admin(&hub, Some(&dir), &["deploy"]);
    assert_eq!(failed.code, 1, "{}", failed.all());
    assert!(failed.stderr.contains("phase: start"), "{}", failed.all());
    assert!(failed.stderr.contains("run.failed"), "{}", failed.all());
    assert!(failed.stderr.contains("fault: bundle"), "{}", failed.all());
    // The run's own words are in the log the publisher is shown.
    assert!(
        failed.all().contains("missing-part.txt"),
        "{}",
        failed.all()
    );

    let described = api(&hub, "GET", &format!("/api/v1/spaces/{space}")).json();
    assert_eq!(described["active_version"], 1, "{described}");
    assert!(page(&hub, space).contains(marker));
    assert_eq!(
        get(&hub, space, "/", &[("If-None-Match", &etag)]).status,
        304,
        "the same output is served"
    );
    assert_eq!(outputs(&hub, space).len(), 1);
    // The render that failed is a run of the space, with its log.
    let all = runs(&hub, space);
    assert_eq!(all.len(), 2);
    assert_eq!(all[0]["state"], "failed");
    assert_eq!(all[0]["reason"], "run.failed");
    assert_eq!(all[0]["trigger"], "deploy");
    assert!(all[0]["output_id"].is_null());
    // The space still serves the output of the first render, and says
    // that its last run failed and why.
    let first_render = id_of(&all[1]);
    assert_eq!(all[1]["state"], "succeeded");
    assert_eq!(
        described["current_output"]["run_id"],
        first_render.as_str(),
        "{described}"
    );
    assert_eq!(described["current_output"]["version"], 1, "{described}");
    let failed_render = id_of(&all[0]);
    assert_eq!(
        described["last_run"]["id"],
        failed_render.as_str(),
        "{described}"
    );
    assert_eq!(described["last_run"]["state"], "failed", "{described}");
    assert_eq!(described["last_run"]["reason"], "run.failed", "{described}");
    let status = admin(&hub, None, &["status", "--space", space]).ok();
    assert!(
        status
            .stdout
            .contains(&format!("output:   of run {first_render} (version 1)\n")),
        "{}",
        status.stdout
    );
    assert!(
        status
            .stdout
            .contains(&format!("last run: {failed_render} failed (run.failed)\n")),
        "{}",
        status.stdout
    );
}

/// Deploys the hostile fixture with one thing planted in its output.
/// The deployment fails; its run is returned.
fn plant(hub: &Hub, dir: &Path, space: &str, what: &str, more: &[(&str, &str)]) -> Value {
    let mut env = toml::Table::new();
    env.insert("HOSTILE".to_owned(), what.into());
    for (name, value) in more {
        env.insert((*name).to_owned(), (*value).into());
    }
    set(dir, "launch", "env", env);
    let failed = admin(hub, Some(dir), &["deploy"]);
    assert_eq!(failed.code, 1, "{what}: {}", failed.all());
    assert!(
        failed.stderr.contains("phase: start"),
        "{what}: {}",
        failed.all()
    );
    let all = runs(hub, space);
    assert_eq!(all[0]["state"], "failed", "{what}: {}", all[0]);
    assert!(all[0]["output_id"].is_null(), "{what}: {}", all[0]);
    // What the script wrote is in the run's log: it did run.
    let log = admin(hub, None, &["runs", "log", &id_of(&all[0])]).ok();
    assert!(
        log.stdout.contains(&format!("planted {what}")),
        "{what}: {}",
        log.stdout
    );
    all[0].clone()
}

/// The first deployment of a space whose run plants what `HOSTILE` asks
/// for (the hostile fixture's `plant.sh`), with nothing planted.
fn hostile_space(hub: &Hub, space: &str) -> PathBuf {
    let dir = output_project(hub, space);
    std::fs::copy(
        repo_fixture("hostile-output").join("plant.sh"),
        dir.join("plant.sh"),
    )
    .unwrap();
    let mut env = toml::Table::new();
    env.insert("HOSTILE".to_owned(), "nothing".into());
    set(&dir, "launch", "env", env);
    deploy(hub, &dir);
    assert!(page(hub, space).contains("OPENSEAT_FIXTURE output-script"));
    dir
}

#[test]
fn hostile_output_is_refused_and_nothing_outside_the_tree_changes() {
    let hub = output_hub("");

    // Another space with output, which a link might aim at.
    let victim = "victim-space";
    let victim_dir = output_project(&hub, victim);
    deploy(&hub, &victim_dir);
    let mut found = Vec::new();
    files_named(&hub.data_dir(), "notes.txt", &mut found);
    let victim_file = found
        .into_iter()
        .find(|path| {
            !path.starts_with(hub.data_dir().join("bundles")) && {
                // The published copy, not the bundle's.
                path.components().any(|c| {
                    let name = c.as_os_str().to_string_lossy();
                    name == "outputs" || name == "current"
                })
            }
        })
        .expect("the other space's output is on disk");
    let victim_before = std::fs::read(&victim_file).unwrap();

    // A file outside every space, for the hard link.
    let outside = hub.dir.path().join("outside.txt");
    std::fs::write(&outside, "outside the tree\n").unwrap();
    let outside_before = std::fs::metadata(&outside).unwrap();
    let passwd_before = std::fs::read("/etc/passwd").unwrap();
    let passwd_meta = std::fs::metadata("/etc/passwd").unwrap();
    // A file the test's own user, and so a Hub of that user, may write,
    // outside the Hub's data: /etc/passwd shows nothing when the Hub runs
    // unprivileged, since it could not write there anyway.
    let writable_dir = tempfile::Builder::new()
        .prefix("osw")
        .tempdir_in("/tmp")
        .unwrap();
    let writable = writable_dir.path().join("writable.txt");
    std::fs::write(&writable, "the test's own file\n").unwrap();
    std::fs::set_permissions(&writable, std::fs::Permissions::from_mode(0o644)).unwrap();
    let writable_before = std::fs::metadata(&writable).unwrap();

    let space = "hostile";
    let dir = hostile_space(&hub, space);
    let etag = get(&hub, space, "/", &[])
        .header("etag")
        .unwrap()
        .to_owned();
    let victim_path = victim_file.display().to_string();
    let outside_path = outside.display().to_string();
    let writable_path = writable.display().to_string();
    for (what, more) in [
        ("link", vec![]),
        ("link", vec![("HOSTILE_TARGET", writable_path.as_str())]),
        (
            "link-to-space",
            vec![("HOSTILE_TARGET", victim_path.as_str())],
        ),
        ("pipe", vec![]),
        ("setuid", vec![]),
        ("hardlink", vec![("HOSTILE_TARGET", outside_path.as_str())]),
    ] {
        // A run that sees the test's directory, and may make a file of
        // its own setuid, is the `process` backend's.
        if matches!(what, "setuid" | "hardlink")
            && common::mechanism_only(&format!(
                "a run plants `{what}` with what only the testing backend allows"
            ))
        {
            continue;
        }
        let run = plant(&hub, &dir, space, what, &more);
        assert_eq!(run["reason"], "run.output_refused", "{what}: {run}");
        // The space serves what it served, and nothing planted.
        assert_eq!(
            get(&hub, space, "/", &[("If-None-Match", &etag)]).status,
            304,
            "{what}"
        );
        for path in ["/passwd", "/other-space", "/pipe", "/tool", "/outside"] {
            let reply = get(&hub, space, path, &[]);
            assert_eq!(reply.status, 404, "{what} {path}");
        }
    }
    assert_eq!(outputs(&hub, space).len(), 1);
    assert_eq!(
        api(&hub, "GET", &format!("/api/v1/spaces/{space}")).json()["active_version"],
        1
    );

    // Nothing outside the output changed.
    assert_eq!(std::fs::read("/etc/passwd").unwrap(), passwd_before);
    let passwd_after = std::fs::metadata("/etc/passwd").unwrap();
    assert_eq!(passwd_after.mode(), passwd_meta.mode());
    assert_eq!(passwd_after.uid(), passwd_meta.uid());
    assert_eq!(std::fs::read(&writable).unwrap(), b"the test's own file\n");
    let writable_after = std::fs::metadata(&writable).unwrap();
    assert_eq!(writable_after.mode(), writable_before.mode());
    assert_eq!(writable_after.nlink(), 1);
    assert_eq!(
        writable_after.modified().unwrap(),
        writable_before.modified().unwrap()
    );
    assert_eq!(std::fs::read(&victim_file).unwrap(), victim_before);
    assert!(page(&hub, victim).contains("OPENSEAT_FIXTURE output-script"));
    assert_eq!(std::fs::read(&outside).unwrap(), b"outside the tree\n");
    let outside_after = std::fs::metadata(&outside).unwrap();
    assert_eq!(outside_after.mode(), outside_before.mode());
    assert_eq!(outside_after.uid(), outside_before.uid());
    assert_eq!(
        outside_after.nlink(),
        1,
        "the refused output's second name is removed"
    );
    // No planted thing is left anywhere in the Hub's data.
    for name in ["other-space", "outside"] {
        let mut left = Vec::new();
        files_named(&hub.data_dir(), name, &mut left);
        assert!(left.is_empty(), "{left:?}");
    }
}

/// `limits.output_size` and `limits.output_files` of the test of output
/// limits on `process`. `scripts/host-tests.sh` writes the same into the
/// helper's configuration, which is what checks an output on `systemd`.
const OUTPUT_SIZE: u64 = 16 << 20;
const OUTPUT_FILES: u32 = 500;
/// The largest limits that test plants an output beyond.
const PLANTABLE_SIZE: u64 = 256 << 20;
const PLANTABLE_FILES: u32 = 5000;

/// The output limits a run of the test's Hub is checked against: on
/// `systemd` the helper checks an output against its own configuration,
/// which a test cannot change, so these are the helper's.
fn output_limits() -> (u64, u32) {
    if common::test_backend() != common::TestBackend::Systemd {
        return (OUTPUT_SIZE, OUTPUT_FILES);
    }
    let limits = common::host_config().limits;
    let (size, files) = (limits.output_size.as_bytes(), limits.output_files);
    assert!(
        size <= PLANTABLE_SIZE && files <= PLANTABLE_FILES,
        "the helper's configuration has `limits.output_size` = {} and `limits.output_files` = \
         {files}, too large to plant an output beyond them; `scripts/host-tests.sh` writes \
         {} and {OUTPUT_FILES}",
        limits.output_size,
        openseat_types::units::ByteSize::from_bytes(OUTPUT_SIZE),
    );
    (size, files)
}

#[test]
fn output_beyond_the_size_or_the_file_limit_is_refused() {
    // The Hub's configuration says the limits the helper has, as on an
    // installation, where the two read one file.
    let (size, files) = output_limits();
    let hub = output_hub(&format!(
        "\n[limits]\noutput_size = \"{size}B\"\noutput_files = {files}\n"
    ));
    let space = "too-much-output";
    let dir = hostile_space(&hub, space);

    let bytes = (size + (4 << 20)).to_string();
    let large = plant(&hub, &dir, space, "large", &[("HOSTILE_BYTES", &bytes)]);
    assert_eq!(large["reason"], "run.output_too_large", "{large}");
    assert!(
        large["message"]
            .as_str()
            .is_some_and(|m| m.contains(&size.to_string())),
        "the message names the limit: {large}"
    );
    let count = (files + 50).to_string();
    let many = plant(&hub, &dir, space, "many", &[("HOSTILE_FILES", &count)]);
    assert_eq!(many["reason"], "run.output_too_large", "{many}");

    assert_eq!(outputs(&hub, space).len(), 1);
    assert!(page(&hub, space).contains("OPENSEAT_FIXTURE output-script"));
    for name in ["large.bin", "file-1.txt"] {
        let mut left = Vec::new();
        files_named(&hub.data_dir(), name, &mut left);
        assert!(left.is_empty(), "{left:?}");
    }
}

#[test]
fn without_the_variables_the_document_tests_say_that_they_were_skipped() {
    // The decision itself, so that a skip cannot become silent.
    assert!(tool_or_skip("quarto", "OPENSEAT_TEST_NO_SUCH_TOOL", "this check").is_none());
}
