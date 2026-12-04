//! Parameters for real (stage 3d, G-1 at deployment): the fixtures of the
//! repository's `tests/fixtures` deployed with one parameter of each type,
//! with the `openseat-hub` binary, the `process` backend and the CLI. Each
//! run gets the defaults of `[params]`; each page and script prints every
//! value with its type.
//!
//! The tests need the tools `e2e_jobs.rs` needs, found the same way:
//!
//! *   `OPENSEAT_TEST_QUARTO`: the path of the `quarto` program. Without it
//!     the Quarto tests are SKIPPED and say so.
//! *   `OPENSEAT_TEST_PANDOC`: the path of the `pandoc` program. Without it
//!     the R Markdown test is SKIPPED and says so.
//! *   R: a machine without R fails the R tests unless
//!     `OPENSEAT_SKIP_R_TESTS=1`. R packages come from
//!     `OPENSEAT_TEST_R_REPOSITORY` or Posit Public Package Manager.
//! *   The Python test needs uv, Python at `/usr/local/bin/python3` and a
//!     network that reaches the package index.

mod common;

use common::{ADMIN_PASSWORD, Hub, Ran, hub_binary};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;

const QUARTO_VARIABLE: &str = "OPENSEAT_TEST_QUARTO";
const PANDOC_VARIABLE: &str = "OPENSEAT_TEST_PANDOC";
const SKIP_R_VARIABLE: &str = "OPENSEAT_SKIP_R_TESTS";
const REPOSITORY_VARIABLE: &str = "OPENSEAT_TEST_R_REPOSITORY";
const DEFAULT_REPOSITORY: &str = "https://packagemanager.posit.co/cran/latest";

/// One parameter of each type. Each default differs from the one the
/// document itself declares, so a page shows whose values it got.
const PARAMS: &str = r#"
[params.region]
type = "string"
default = "south"
choices = ["north", "south"]

[params.year]
type = "integer"
default = 2026

[params.rate]
type = "number"
default = 2.5

[params.draft]
type = "boolean"
default = false

[params.day]
type = "date"
default = 2026-11-28
"#;

// ---------------------------------------------------------------- tools

struct Tool {
    name: &'static str,
    program: PathBuf,
    version: String,
}

fn tool_or_skip(name: &'static str, variable: &str, what: &str) -> Option<Tool> {
    let Some(program) = std::env::var_os(variable).map(PathBuf::from) else {
        eprintln!(
            "SKIPPED: {what} did not run: {variable} is not set. Set it to the path of \
             the `{name}` program."
        );
        return None;
    };
    let output = Command::new(&program)
        .arg("--version")
        .output()
        .unwrap_or_else(|e| panic!("{} does not run: {e}", program.display()));
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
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

fn append_config(hub: &Hub, text: &str) {
    let mut config = std::fs::read_to_string(hub.config_path()).unwrap();
    config.push_str(text);
    std::fs::write(hub.config_path(), config).unwrap();
}

fn install(hub: &Hub, tool: &Tool) {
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

struct R {
    version: String,
    path: PathBuf,
}

fn r_or_skip(what: &str) -> Option<R> {
    let output = Command::new(hub_binary())
        .arg("detect-interpreters")
        .output()
        .expect("the Hub binary runs");
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    let found: toml::Table = text.parse().expect("the output is configuration");
    let first = found
        .get("interpreters")
        .and_then(|i| i.get("r"))
        .and_then(|r| r.get(0));
    match first {
        Some(first) => Some(R {
            version: first["version"].as_str().unwrap().to_owned(),
            path: first["path"].as_str().unwrap().into(),
        }),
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

fn configure_r(hub: &Hub, r: &R) {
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

fn started(mut hub: Hub) -> Hub {
    let otp = hub.operator(&["init-admin"]).ok().stdout.trim().to_owned();
    hub.start();
    hub.login("admin", "admin", &otp, Some(ADMIN_PASSWORD), true)
        .ok();
    hub
}

fn admin(hub: &Hub, cwd: Option<&Path>, args: &[&str]) -> Ran {
    hub.cli("admin", cwd, args, None)
}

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

/// A copy of a fixture, with the project file `openseat init` writes and
/// the parameters appended to it.
fn project(hub: &Hub, fixture: &str, space: &str, expected: &str) -> PathBuf {
    let dir = hub.dir.path().join("projects").join(space);
    copy_tree(&repo_fixture(fixture), &dir);
    let ran = admin(hub, Some(&dir), &["init"]).ok();
    let mut text = std::fs::read_to_string(dir.join("openseat.toml")).unwrap();
    let file: toml::Table = text.parse().unwrap();
    assert_eq!(
        file["space"]["type"].as_str(),
        Some(expected),
        "{}",
        ran.all()
    );
    text.push_str(PARAMS);
    std::fs::write(dir.join("openseat.toml"), text).unwrap();
    dir
}

/// Sets `[runtime] key = value` in the project file.
fn set_runtime(dir: &Path, key: &str, value: &str) {
    let path = dir.join("openseat.toml");
    let mut file: toml::Table = std::fs::read_to_string(&path).unwrap().parse().unwrap();
    file.entry("runtime".to_owned())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut()
        .unwrap()
        .insert(key.to_owned(), value.into());
    std::fs::write(path, file.to_string()).unwrap();
}

fn deploy(hub: &Hub, dir: &Path) -> Ran {
    let ran = admin(hub, Some(dir), &["deploy"]);
    assert_eq!(ran.code, 0, "the deployment failed:\n{}", ran.all());
    ran
}

/// The page a document space serves on `/`, which must be there.
fn page(hub: &Hub, space: &str) -> String {
    let bearer = format!("Bearer {}", hub.token("admin"));
    let reply = hub.space(space, "GET", "/", &[("Authorization", bearer.as_str())]);
    assert_eq!(reply.status, 200, "{}", reply.text());
    reply.text()
}

/// Every default, as the fixture prints it with the type `types` gives.
fn assert_defaults(text: &str, types: [&str; 5]) {
    let values = [
        ("region", "south"),
        ("year", "2026"),
        ("rate", "2.5"),
        ("draft", "false"),
        ("day", "2026-11-28"),
    ];
    for ((name, value), kind) in values.iter().zip(types) {
        let line = format!("param {name}={value} ({kind})");
        assert!(text.contains(&line), "no `{line}` in:\n{text}");
    }
}

/// The document's render at deployment is its only run, and it succeeded.
fn rendered_once(hub: &Hub, space: &str) {
    let reply = hub.api(
        "GET",
        &format!("/api/v1/spaces/{space}/runs"),
        Some(&hub.token("admin")),
        None,
    );
    assert_eq!(reply.status, 200, "{}", reply.text());
    let all: Value = reply.json();
    let all = all["items"].as_array().unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0]["trigger"], "deploy");
    assert_eq!(all[0]["state"], "succeeded");
}

// ---------------------------------------------------------------- tests

#[test]
fn a_script_gets_the_default_of_each_parameter_as_a_variable() {
    let hub = started(Hub::new());
    let space = "script-params";
    let dir = project(&hub, "script-params", space, "script-bash");
    deploy(&hub, &dir);
    let ran = admin(&hub, Some(&dir), &["run", "--follow"]).ok();
    assert!(
        ran.stdout.contains("OPENSEAT_FIXTURE script-params"),
        "{}",
        ran.all()
    );
    assert_defaults(&ran.stdout, ["string"; 5]);
}

#[test]
fn an_r_markdown_document_is_rendered_with_the_defaults() {
    let what = "the R Markdown test of parameters";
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
    let space = "rmarkdown-params";
    let dir = project(&hub, "rmarkdown-params", space, "rmarkdown");
    set_runtime(&dir, "r", &r.version);
    deploy(&hub, &dir);
    let text = page(&hub, space);
    assert!(text.contains("OPENSEAT_FIXTURE rmarkdown-params"), "{text}");
    assert_defaults(
        &text,
        ["character", "integer", "numeric", "logical", "character"],
    );
    rendered_once(&hub, space);
}

fn quarto_with_r(fixture: &str, space: &str) {
    let what = format!("the Quarto test of parameters ({fixture})");
    let Some(quarto) = tool_or_skip("quarto", QUARTO_VARIABLE, &what) else {
        return;
    };
    let Some(r) = r_or_skip(&what) else {
        return;
    };
    let hub = Hub::new();
    configure_r(&hub, &r);
    install(&hub, &quarto);
    let hub = started(hub);
    let dir = project(&hub, fixture, space, "quarto");
    set_runtime(&dir, "r", &r.version);
    deploy(&hub, &dir);
    let text = page(&hub, space);
    assert!(
        text.contains(&format!("OPENSEAT_FIXTURE {fixture}")),
        "{text}"
    );
    assert_defaults(
        &text,
        ["character", "integer", "numeric", "logical", "character"],
    );
    rendered_once(&hub, space);
}

#[test]
fn a_quarto_document_with_r_is_rendered_with_the_defaults() {
    quarto_with_r("quarto-r-params", "quarto-r-params");
}

/// A whole project, with no input named ([Q61]).
#[test]
fn a_quarto_project_is_rendered_with_the_defaults() {
    quarto_with_r("quarto-project-params", "quarto-project-params");
}

#[test]
fn a_quarto_document_with_python_is_rendered_with_the_defaults() {
    let what = "the Quarto test of parameters with Python";
    let Some(quarto) = tool_or_skip("quarto", QUARTO_VARIABLE, what) else {
        return;
    };
    let hub = Hub::new();
    install(&hub, &quarto);
    let hub = started(hub);
    let space = "quarto-python-params";
    let dir = project(&hub, "quarto-python-params", space, "quarto");
    set_runtime(&dir, "python", &common::python_version());
    deploy(&hub, &dir);
    let text = page(&hub, space);
    assert!(
        text.contains("OPENSEAT_FIXTURE quarto-python-params"),
        "{text}"
    );
    // Python prints a boolean as `False`.
    let text = text.replace("draft=False (bool)", "draft=false (bool)");
    assert_defaults(&text, ["str", "int", "float", "bool", "str"]);
    rendered_once(&hub, space);
}
