//! Parameters for real (stage 3d, G-1 and G-3): the fixtures of the
//! repository's `tests/fixtures` deployed with one parameter of each type,
//! with the `openseat-hub` binary, the `process` backend and the CLI. Each
//! run gets the defaults of `[params]`, or the values given for it; each
//! page and script prints every value with its type. The hostile values
//! of the verification plan, given as a variant's values, reach each
//! document as those exact strings and run nothing. A run with values
//! given by a collaborator never gets the owner's token (C27), against the
//! stand-ins of `common/standin.rs`.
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
#[path = "common/standin.rs"]
mod standin;
#[path = "common/world.rs"]
mod world;

use common::{ADMIN_PASSWORD, Hub, Ran, hub_binary};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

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

// ------------------------------------------------- values for one run

#[test]
fn a_script_run_gets_the_values_given_and_the_defaults_of_the_rest() {
    let hub = started(Hub::new());
    let space = "script-params";
    let dir = project(&hub, "script-params", space, "script-bash");
    deploy(&hub, &dir);
    let ran = admin(
        &hub,
        Some(&dir),
        &[
            "run",
            "--param",
            "day=2026-12-24",
            "--param",
            "year=2030",
            "--follow",
        ],
    )
    .ok();
    for line in [
        "param region=south (string)",
        "param year=2030 (string)",
        "param rate=2.5 (string)",
        "param draft=false (string)",
        "param day=2026-12-24 (string)",
        "variant=[]",
    ] {
        assert!(ran.stdout.contains(line), "no `{line}` in:\n{}", ran.all());
    }

    // The run's record holds the complete values.
    let token = hub.token("admin");
    let runs: Value = hub
        .api(
            "GET",
            &format!("/api/v1/spaces/{space}/runs"),
            Some(&token),
            None,
        )
        .json();
    assert_eq!(
        runs["items"][0]["params"],
        serde_json::json!({
            "region": "south", "year": 2030, "rate": 2.5, "draft": false,
            "day": "2026-12-24",
        })
    );

    // The declarations, through the CLI and the API.
    let listed = admin(&hub, Some(&dir), &["params"]).ok();
    let region = listed
        .stdout
        .lines()
        .find(|l| l.starts_with("region"))
        .unwrap_or_else(|| panic!("{}", listed.all()));
    assert!(
        region.contains("string") && region.contains("south") && region.contains("north, south"),
        "{region}"
    );
    let reply = hub.api(
        "GET",
        &format!("/api/v1/spaces/{space}/params"),
        Some(&token),
        None,
    );
    assert_eq!(reply.status, 200, "{}", reply.text());
    let declared: Value = reply.json();
    assert_eq!(
        declared["region"],
        serde_json::json!({ "type": "string", "default": "south", "choices": ["north", "south"] })
    );
    assert_eq!(declared["day"]["default"], "2026-11-28");
    assert_eq!(declared.as_object().unwrap().len(), 5);

    // Refusals name the parameter, never the value.
    for (body, code) in [
        (r#"{"params":{"nope":"1"}}"#, "params.invalid"),
        (r#"{"params":{"year":"abc-hidden"}}"#, "params.invalid"),
        (r#"{"params":{"region":"west-hidden"}}"#, "params.invalid"),
        (r#"{"params":{"day":"line\nhidden"}}"#, "params.invalid"),
        (r#"{"params":"all-hidden"}"#, "request.invalid"),
    ] {
        let reply = hub.api(
            "POST",
            &format!("/api/v1/spaces/{space}/runs"),
            Some(&token),
            Some(body),
        );
        assert_eq!(reply.status, 400, "{body}: {}", reply.text());
        let answer: Value = reply.json();
        assert_eq!(answer["code"], code, "{body}");
        assert!(!reply.text().contains("hidden"), "{}", reply.text());
    }
    // Nor do the space's events hold a value.
    let events = admin(&hub, None, &["events", "--space", space, "--json"]).ok();
    assert!(events.stdout.contains("run.queued"), "{}", events.all());
    assert!(!events.all().contains("2026-12-24"), "{}", events.all());
}

/// Values that would be code, an option or a path somewhere arrive as
/// exactly these strings, and nothing evaluates them. No process of the
/// run, nor any above it, has a value in its command line.
#[test]
fn hostile_values_arrive_as_text_and_never_in_a_command_line() {
    let hub = started(Hub::new());
    let space = "hostile-params";
    let dir = hub.dir.path().join("projects").join(space);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("main.sh"),
        r#"#!/bin/bash
set -u
for n in 0 1 2 3 4 5 6 7 8 9; do
  v="OPENSEAT_PARAM_h$n"
  printf 'value h%s=[%s]\n' "$n" "${!v}"
done
# The command lines of this process and of every process above it.
seen=""
pid=$$
while [ "$pid" -gt 1 ] && [ -r "/proc/$pid/cmdline" ]; do
  seen="$seen $(tr '\0' ' ' < "/proc/$pid/cmdline")"
  pid=$(sed 's/.*) //' "/proc/$pid/stat" | cut -d' ' -f2)
done
case "$seen" in
  *hostile-marker*) echo "CMDLINE has a value" ;;
  *) echo "CMDLINE clean" ;;
esac
"#,
    )
    .unwrap();
    let ran = admin(&hub, Some(&dir), &["init"]).ok();
    let mut text = std::fs::read_to_string(dir.join("openseat.toml"))
        .unwrap_or_else(|_| panic!("{}", ran.all()));
    for n in 0..10 {
        text.push_str(&format!(
            "\n[params.h{n}]\ntype = \"string\"\ndefault = \"none\"\n"
        ));
    }
    std::fs::write(dir.join("openseat.toml"), text).unwrap();
    deploy(&hub, &dir);
    let marker = hub.dir.path().join("hostile-marker");
    let marker = marker.to_str().unwrap();
    let values = [
        format!("\"; touch {marker}; \""),
        "--output-dir=/etc".to_owned(),
        "../../secret".to_owned(),
        "---".to_owned(),
        "!!python/object:os.system".to_owned(),
        format!("!expr file.create(\"{marker}\")"),
        format!("`r file.create(\"{marker}\")`"),
        "'''".to_owned(),
        format!("$(touch {marker})"),
        "{a: b}".to_owned(),
    ];
    let mut args = vec!["run".to_owned()];
    for (n, value) in values.iter().enumerate() {
        args.push("--param".to_owned());
        args.push(format!("h{n}={value}"));
    }
    args.push("--follow".to_owned());
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let ran = admin(&hub, Some(&dir), &args).ok();
    for (n, value) in values.iter().enumerate() {
        let line = format!("value h{n}=[{value}]");
        assert!(
            ran.stdout.lines().any(|l| l == line),
            "no `{line}` in:\n{}",
            ran.all()
        );
    }
    assert!(ran.stdout.contains("CMDLINE clean"), "{}", ran.all());
    assert!(!Path::new(marker).exists(), "a value was evaluated");
}

// ------------------------------------------- hostile values of a variant

/// The hostile values of the verification plan (G-1), with the marker
/// that a value which ran would create.
fn hostile_values(marker: &str) -> [String; 10] {
    [
        format!("\"; touch {marker}; \""),
        "--output-dir=/etc".to_owned(),
        "../../secret".to_owned(),
        "---".to_owned(),
        "!!python/object:os.system".to_owned(),
        format!("!expr file.create(\"{marker}\")"),
        format!("`r file.create(\"{marker}\")`"),
        "'''".to_owned(),
        format!("$(touch {marker})"),
        "{a: b}".to_owned(),
    ]
}

/// A value's bytes in hexadecimal, as the documents below print them: a
/// page escapes what it shows, its hexadecimal form is exact.
fn hex(value: &str) -> String {
    value.bytes().map(|b| format!("{b:02x}")).collect()
}

/// The YAML header's declarations of the ten parameters, for R.
fn r_params_header() -> String {
    (0..10).map(|n| format!("  h{n}: \"none\"\n")).collect()
}

/// Prints each parameter's value in hexadecimal, with its class.
const R_HEX_CHUNK: &str = r#"```{r}
for (name in names(params)) {
  value <- params[[name]]
  bytes <- paste(sprintf("%02x", as.integer(charToRaw(enc2utf8(value)))), collapse = "")
  cat(paste0("value ", name, "=", bytes, " (", class(value)[[1]], ")\n"))
}
```
"#;

/// A copy of the fixture whose document at `file` is replaced by
/// `document`, and whose project file declares ten string parameters and
/// a variant `hostile` that gives each one of the hostile values.
fn hostile_project(
    hub: &Hub,
    fixture: &str,
    space: &str,
    expected: &str,
    file: &str,
    document: &str,
    values: &[String; 10],
) -> PathBuf {
    let dir = hub.dir.path().join("projects").join(space);
    copy_tree(&repo_fixture(fixture), &dir);
    std::fs::write(dir.join(file), document).unwrap();
    let ran = admin(hub, Some(&dir), &["init"]).ok();
    let mut text = std::fs::read_to_string(dir.join("openseat.toml")).unwrap();
    let parsed: toml::Table = text.parse().unwrap();
    assert_eq!(
        parsed["space"]["type"].as_str(),
        Some(expected),
        "{}",
        ran.all()
    );
    let mut given = toml::Table::new();
    for (n, value) in values.iter().enumerate() {
        text.push_str(&format!(
            "\n[params.h{n}]\ntype = \"string\"\ndefault = \"none\"\n"
        ));
        given.insert(format!("h{n}"), value.clone().into());
    }
    let mut variant = toml::Table::new();
    variant.insert("params".to_owned(), toml::Value::Table(given));
    let mut variants = toml::Table::new();
    variants.insert("hostile".to_owned(), toml::Value::Table(variant));
    let mut table = toml::Table::new();
    table.insert("variants".to_owned(), toml::Value::Table(variants));
    text.push('\n');
    text.push_str(&table.to_string());
    std::fs::write(dir.join("openseat.toml"), text).unwrap();
    dir
}

/// Deploys, waits for the refresh of the variant that the activation
/// queues, and checks that its page shows each hostile value exactly, as
/// a string of the document's `string_class`, and that none ran.
fn hostile_values_arrive_through(hub: &Hub, dir: &Path, space: &str, string_class: &str) {
    deploy(hub, dir);
    let bearer = format!("Bearer {}", hub.token("admin"));
    let text = hub.wait_for(
        &format!("the page of variant `hostile` of {space}"),
        Duration::from_secs(900),
        || {
            let reply = hub.space(
                space,
                "GET",
                "/.openseat/variants/hostile/",
                &[("Authorization", bearer.as_str())],
            );
            (reply.status == 200).then(|| reply.text())
        },
    );
    let marker = hub.dir.path().join("hostile-marker");
    for (n, value) in hostile_values(marker.to_str().unwrap()).iter().enumerate() {
        let line = format!("value h{n}={} ({string_class})", hex(value));
        assert!(text.contains(&line), "no `{line}` (h{n}) in:\n{text}");
    }
    assert!(!marker.exists(), "a value was evaluated");
    // The space's own page has the defaults.
    let own = page(hub, space);
    let line = format!("value h0={} ({string_class})", hex("none"));
    assert!(own.contains(&line), "no `{line}` in:\n{own}");
}

/// [3d.2-C]: the hostile values, given as a variant's values, reach an R
/// Markdown document as those exact strings, and nothing runs them.
#[test]
fn hostile_values_of_a_variant_reach_an_r_markdown_document_as_text() {
    let what = "the R Markdown test of a variant's hostile values";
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
    let space = "rmarkdown-hostile";
    let marker = hub.dir.path().join("hostile-marker");
    let values = hostile_values(marker.to_str().unwrap());
    let document = format!(
        "---\ntitle: \"Hostile values\"\noutput: html_document\nparams:\n{}---\n\n\
         OPENSEAT_FIXTURE rmarkdown-hostile\n\n{R_HEX_CHUNK}",
        r_params_header()
    );
    let dir = hostile_project(
        &hub,
        "rmarkdown-params",
        space,
        "rmarkdown",
        "report.Rmd",
        &document,
        &values,
    );
    set_runtime(&dir, "r", &r.version);
    hostile_values_arrive_through(&hub, &dir, space, "character");
}

/// [3d.2-C]: the same through Quarto with knitr.
#[test]
fn hostile_values_of_a_variant_reach_a_quarto_document_with_r_as_text() {
    let what = "the Quarto test of a variant's hostile values with R";
    let Some(quarto) = tool_or_skip("quarto", QUARTO_VARIABLE, what) else {
        return;
    };
    let Some(r) = r_or_skip(what) else {
        return;
    };
    let hub = Hub::new();
    configure_r(&hub, &r);
    install(&hub, &quarto);
    let hub = started(hub);
    let space = "quarto-r-hostile";
    let marker = hub.dir.path().join("hostile-marker");
    let values = hostile_values(marker.to_str().unwrap());
    let document = format!(
        "---\ntitle: \"Hostile values\"\nformat: html\nparams:\n{}---\n\n\
         OPENSEAT_FIXTURE quarto-r-hostile\n\n{R_HEX_CHUNK}",
        r_params_header()
    );
    let dir = hostile_project(
        &hub,
        "quarto-r-params",
        space,
        "quarto",
        "report.qmd",
        &document,
        &values,
    );
    set_runtime(&dir, "r", &r.version);
    hostile_values_arrive_through(&hub, &dir, space, "character");
}

/// [3d.2-C]: the same through Quarto with Jupyter, which puts the values
/// in the cell tagged `parameters`.
#[test]
fn hostile_values_of_a_variant_reach_a_quarto_document_with_python_as_text() {
    let what = "the Quarto test of a variant's hostile values with Python";
    let Some(quarto) = tool_or_skip("quarto", QUARTO_VARIABLE, what) else {
        return;
    };
    let hub = Hub::new();
    install(&hub, &quarto);
    let hub = started(hub);
    let space = "quarto-python-hostile";
    let marker = hub.dir.path().join("hostile-marker");
    let values = hostile_values(marker.to_str().unwrap());
    let defaults: String = (0..10).map(|n| format!("h{n} = \"none\"\n")).collect();
    let document = format!(
        "---\ntitle: \"Hostile values\"\nformat: html\njupyter: python3\n---\n\n\
         OPENSEAT_FIXTURE quarto-python-hostile\n\n\
         ```{{python}}\n#| tags: [parameters]\n{defaults}```\n\n\
         ```{{python}}\nfor n in range(10):\n    value = globals()[f\"h{{n}}\"]\n    \
         print(f\"value h{{n}}={{value.encode().hex()}} ({{type(value).__name__}})\")\n```\n"
    );
    let dir = hostile_project(
        &hub,
        "quarto-python-params",
        space,
        "quarto",
        "report.qmd",
        &document,
        &values,
    );
    set_runtime(&dir, "python", &common::python_version());
    hostile_values_arrive_through(&hub, &dir, space, "str");
}

/// The script of the G-3 test: it waits for a file `go` in the space's
/// data directory, then asks for the owner's token, and fails when its
/// `target` is `fail`.
const GATED_PY: &str = r#"import http.client, json, os, socket, sys, time


class UnixHTTPConnection(http.client.HTTPConnection):
    def __init__(self, path, timeout=30):
        super().__init__("hub", timeout=timeout)
        self.unix_path = path

    def connect(self):
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        sock.settimeout(self.timeout)
        sock.connect(self.unix_path)
        self.sock = sock


data = os.environ["OPENSEAT_DATA_DIR"]
target = os.environ.get("OPENSEAT_PARAM_target", "unset")
print("WAITING", data, flush=True)
for _ in range(1500):
    if os.path.exists(os.path.join(data, "go")):
        break
    time.sleep(0.2)
connection = UnixHTTPConnection(os.environ["OPENSEAT_HUB_SOCKET"])
connection.request("POST", "/v1/integrations/gh/token", body=b"{}",
                   headers={"Content-Type": "application/json"})
answer = connection.getresponse()
body = json.loads(answer.read() or b"null")
if answer.status == 200:
    print("OWNER-TOKEN ok", body["account"], flush=True)
else:
    print("OWNER-TOKEN refused", answer.status, body["code"], flush=True)
sys.exit(3 if target == "fail" else 0)
"#;

/// G-3, C27: a collaborator queues a run with values on a space with no
/// integration; the owner then attaches one as `owner`, which approves
/// the space's state. The run's request for the owner's token is refused,
/// and so is its retry's. The owner's own run with values gets the token.
///
/// Needs uv, Python at `/usr/local/bin/python3` and a network that reaches
/// the package index, as `e2e_hub_socket.rs`.
#[test]
fn a_run_with_a_collaborators_values_never_gets_the_owners_token() {
    use world::*;
    let w = start("");
    create_integrations(&w);
    let space = "gated";
    let dir = common::project(&w.hub, "hub-socket-job", space);
    std::fs::write(dir.join("main.py"), GATED_PY).unwrap();
    w.hub.cli("alice", Some(&dir), &["init"], None).ok();
    let file = dir.join("openseat.toml");
    let mut text = std::fs::read_to_string(&file).unwrap();
    text.push_str(
        "\n[job]\nretries = 1\n\n[params.target]\ntype = \"string\"\ndefault = \"none\"\n",
    );
    std::fs::write(&file, text).unwrap();
    let deployed = w.hub.cli("alice", Some(&dir), &["deploy"], None);
    assert_eq!(deployed.code, 0, "{}", deployed.all());
    w.cli(
        "alice",
        &[
            "access",
            "grant",
            "--user",
            "bob",
            "--role",
            "collaborator",
            "--space",
            space,
        ],
        None,
    )
    .ok();

    // Bob's run with values, while no integration is attached.
    let bob = w.hub.token("bob");
    let started = w.api(
        "POST",
        "/api/v1/spaces/gated/runs",
        &bob,
        Some(r#"{"params":{"target":"fail"}}"#),
    );
    assert_eq!(started.status, 202, "{}", started.text());
    let first = started.json()["id"].as_str().unwrap().to_owned();
    assert_eq!(started.json()["params"]["target"], "fail");
    let log_of = |id: &str| {
        w.api("GET", &format!("/api/v1/runs/{id}/log"), &bob, None)
            .text()
    };
    let data = w
        .hub
        .wait_for("the run to wait", Duration::from_secs(120), || {
            log_of(&first).lines().find_map(|l| {
                l.split("WAITING ").nth(1).map(|rest| {
                    let end = rest.find(['"', '\\']).unwrap_or(rest.len());
                    PathBuf::from(&rest[..end])
                })
            })
        });

    // The owner connects, and attaches as `owner`, which approves the
    // space's state.
    let mut alice_hub = w.hub.browser_sign_in("alice", ALICE_PASSWORD);
    w.si.with(|s| {
        s.account = standin::Account {
            id: "1001".into(),
            name: "octo-alice".into(),
        };
        s.granted = Some("repo read:user".into());
    });
    let confirm = w.connect(&mut alice_hub, "gh");
    assert_eq!(confirm.status, 200, "{}", confirm.text());
    let done = w.page("POST", "/auth/integrations/gh/confirm", &alice_hub, None);
    assert_eq!(done.status, 303, "{}", done.text());
    w.cli(
        "alice",
        &[
            "integrations",
            "attach",
            space,
            "gh",
            "--as",
            "owner",
            "--yes",
        ],
        None,
    )
    .ok();
    let alice = w.hub.token("alice");
    let shown = w.api("GET", "/api/v1/spaces/gated", &alice, None).json();
    assert_eq!(shown["owner_approval"]["approved"], true, "{shown}");

    // From now on, values from bob are refused at once.
    let refused = w.api(
        "POST",
        "/api/v1/spaces/gated/runs",
        &bob,
        Some(r#"{"params":{"target":"other"}}"#),
    );
    assert_eq!(refused.status, 403, "{}", refused.text());
    assert_eq!(code(&refused), "params.owner_only");

    // The queued run asks, and is refused; so is its retry.
    std::fs::write(data.join("go"), "").unwrap();
    let needed = "OWNER-TOKEN refused 409 integration.owner_approval_needed";
    let wait_end = |id: &str| -> Value {
        w.hub
            .wait_for("the run to end", Duration::from_secs(180), || {
                let run = w
                    .api("GET", &format!("/api/v1/runs/{id}"), &bob, None)
                    .json();
                (run["state"] == "failed" || run["state"] == "succeeded").then_some(run)
            })
    };
    let ended = wait_end(&first);
    assert_eq!(ended["state"], "failed", "{ended}");
    assert!(log_of(&first).contains(needed), "{}", log_of(&first));
    let retry = w.hub.wait_for("the retry", Duration::from_secs(60), || {
        let runs = w.api("GET", "/api/v1/spaces/gated/runs", &bob, None).json();
        runs["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["retry_of"] == first.as_str())
            .cloned()
    });
    assert_eq!(retry["params"]["target"], "fail");
    assert_eq!(retry["version"], ended["version"]);
    assert_eq!(retry["requested_by"], "bob");
    let retry = retry["id"].as_str().unwrap().to_owned();
    let ended = wait_end(&retry);
    assert_eq!(ended["state"], "failed", "{ended}");
    assert!(log_of(&retry).contains(needed), "{}", log_of(&retry));

    // The owner's run with values gets the token.
    let ran = w.cli(
        "alice",
        &["run", space, "--param", "target=ok", "--follow"],
        None,
    );
    assert!(
        ran.stdout.contains("OWNER-TOKEN ok octo-alice"),
        "{}",
        ran.all()
    );
}
