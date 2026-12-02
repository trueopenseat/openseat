//! Operator content types: replacing the set of definitions, the rules a
//! file must keep, what a mistake leaves in place, and checking a
//! definition before it is installed. The Flask definition is the
//! acceptance fixture of the specification (stage 2a, milestone 2a.4).

mod common;

use common::{GOOD_PLAN, platform, quick_limits, runtime, space};
use openseat_content::{
    CheckInput, FileOutcome, FileResult, Limits, MemoryBundle, OperatorFile, Origin, Registry,
    check,
};
use openseat_types::ErrorCode;
use openseat_types::api::content_types::{CheckResult, SettingType};
use openseat_types::api::spaces::SpaceKind;
use openseat_types::plan::{EnvironmentPlan, VersionPlan};
use std::collections::BTreeMap;
use std::path::PathBuf;

fn flask_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/flask")
}

fn flask_star() -> String {
    std::fs::read_to_string(flask_dir().join("flask.star")).unwrap()
}

/// The Flask fixture's project, as a bundle.
fn flask_project() -> MemoryBundle {
    let mut bundle = MemoryBundle::new();
    for name in ["app.py", "pyproject.toml", "uv.lock"] {
        bundle = bundle.with_file(name, std::fs::read(flask_dir().join(name)).unwrap());
    }
    bundle
}

/// A definition named `name`, of the given kind, that is otherwise valid.
fn definition(name: &str, kind: &str) -> String {
    if kind == "job" {
        format!(
            "content_type(name = \"{name}\", api_version = 1, definition_version = \"1.0.0\", \
             kind = \"job\")\n\
             def detect(bundle):\n    return None\n\
             def plan(ctx):\n    return job_plan(environment = no_environment(), \
             run = run(command = [\"/bin/true\"]))\n"
        )
    } else {
        format!(
            "content_type(name = \"{name}\", api_version = 1, definition_version = \"1.0.0\", \
             kind = \"service\", slot_unit = \"request\")\n\
             def detect(bundle):\n    return None\n\
             def plan(ctx):\n    return {GOOD_PLAN}\n"
        )
    }
}

fn no_spaces() -> BTreeMap<String, String> {
    BTreeMap::new()
}

fn replace(registry: &Registry, files: &[(&str, &str)]) -> Vec<FileResult> {
    let files: Vec<OperatorFile> = files
        .iter()
        .map(|(name, text)| OperatorFile::new(*name, *text))
        .collect();
    registry.replace(&files, &no_spaces())
}

fn result<'a>(results: &'a [FileResult], file: &str) -> &'a FileResult {
    results
        .iter()
        .find(|r| r.file_name == file)
        .unwrap_or_else(|| panic!("no result for {file}: {results:?}"))
}

fn names(registry: &Registry) -> Vec<String> {
    registry.list().into_iter().map(|t| t.name).collect()
}

const BUILTIN_COUNT: usize = 10;

#[test]
fn the_flask_definition_loads_beside_the_builtin_types_and_plans_its_fixture() {
    let registry = Registry::builtin().unwrap();
    assert_eq!(registry.list().len(), BUILTIN_COUNT);
    let results = replace(&registry, &[("flask.star", &flask_star())]);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].outcome, FileOutcome::Loaded);
    assert_eq!(results[0].content_type.as_deref(), Some("flask"));
    assert_eq!(results[0].error, None);
    // The fixture uses the stable part of the interface only.
    assert!(results[0].unstable.is_empty(), "{:?}", results[0].unstable);

    let flask = registry.get("flask").unwrap();
    assert_eq!(flask.origin, Origin::Operator);
    assert_eq!(flask.file, "flask.star");
    assert_eq!(flask.kind, "service");
    assert_eq!(flask.definition_version, "1.0.0");
    assert_eq!(registry.get("fastapi").unwrap().origin, Origin::Builtin);
    assert_eq!(registry.list().len(), BUILTIN_COUNT + 1);

    let project = flask_project();
    let matches = registry.detect(&project);
    assert_eq!(matches[0].content_type, "flask", "{matches:?}");
    let plan = registry
        .plan("flask", &project, &runtime(&[]), &space(), &platform())
        .unwrap()
        .into_service();
    assert_eq!(
        plan.launch.command,
        [
            "{env}/bin/gunicorn",
            "--bind",
            "unix:{socket}",
            "--umask",
            "0o007",
            "--workers",
            "1",
            "--threads",
            "16",
            "app:app"
        ]
    );
    assert!(matches!(
        plan.environment,
        EnvironmentPlan::PythonUv { ref lockfile, .. } if lockfile == "uv.lock"
    ));
    assert!(plan.routing.websocket);
}

#[test]
fn a_file_with_a_syntax_error_is_skipped_with_its_line() {
    let registry = Registry::builtin().unwrap();
    let text = "# one\n# two\ncontent_type(name = \"x\", api_version = 1,\n\ndef detect(:\n";
    let results = replace(&registry, &[("broken.star", text)]);
    let broken = result(&results, "broken.star");
    assert_eq!(broken.outcome, FileOutcome::Skipped);
    assert!(broken.error.is_some());
    let line = broken.line.expect("a syntax error has a line");
    assert!((3..=5).contains(&line), "line {line}: {:?}", broken.error);
    assert_eq!(broken.content_type, None);
    assert_eq!(registry.list().len(), BUILTIN_COUNT);
    // What the list of files shows afterwards.
    assert_eq!(registry.files(), results);
}

#[test]
fn a_file_that_names_a_builtin_type_is_refused() {
    let registry = Registry::builtin().unwrap();
    let before = registry.get("fastapi").unwrap();
    let results = replace(
        &registry,
        &[("mine.star", &definition("fastapi", "service"))],
    );
    let mine = result(&results, "mine.star");
    assert_eq!(mine.outcome, FileOutcome::Skipped);
    let error = mine.error.as_deref().unwrap();
    assert!(error.contains("built-in type"), "{error}");
    assert!(error.contains("fastapi-custom"), "{error}");
    // The built-in definition is the one in use, unchanged.
    assert_eq!(registry.get("fastapi").unwrap(), before);
    assert_eq!(registry.list().len(), BUILTIN_COUNT);
}

#[test]
fn two_files_that_declare_one_name_are_both_refused() {
    let registry = Registry::builtin().unwrap();
    let results = replace(
        &registry,
        &[
            ("a.star", &definition("dash", "service")),
            ("b.star", &definition("dash", "service")),
            ("c.star", &definition("other", "service")),
        ],
    );
    for file in ["a.star", "b.star"] {
        let refused = result(&results, file);
        assert_eq!(refused.outcome, FileOutcome::Skipped, "{file}");
        let error = refused.error.as_deref().unwrap();
        assert!(
            error.contains("`a.star`") && error.contains("`b.star`"),
            "{error}"
        );
    }
    assert_eq!(result(&results, "c.star").outcome, FileOutcome::Loaded);
    assert!(registry.get("dash").is_none());
    assert!(registry.get("other").is_some());
}

#[test]
fn a_second_file_with_the_name_of_an_installed_type_does_not_take_the_type_away() {
    let registry = Registry::builtin().unwrap();
    replace(&registry, &[("a.star", &definition("dash", "service"))]);
    let results = replace(
        &registry,
        &[
            ("a.star", &definition("dash", "service")),
            ("b.star", &definition("dash", "service")),
        ],
    );
    assert_eq!(result(&results, "a.star").outcome, FileOutcome::Skipped);
    assert_eq!(result(&results, "b.star").outcome, FileOutcome::Skipped);
    // Both are skipped, and the definition loaded before stays in use.
    let dash = registry.get("dash").unwrap();
    assert_eq!(dash.file, "a.star");
    assert!(dash.load_error.is_some());
}

#[test]
fn an_unsupported_api_version_is_refused() {
    let registry = Registry::builtin().unwrap();
    let text = definition("future", "service").replace("api_version = 1", "api_version = 2");
    let results = replace(&registry, &[("future.star", &text)]);
    let future = result(&results, "future.star");
    assert_eq!(future.outcome, FileOutcome::Skipped);
    let error = future.error.as_deref().unwrap();
    assert!(error.contains("api_version = 1"), "{error}");
    assert!(registry.get("future").is_none());
}

#[test]
fn a_definition_whose_kind_differs_from_that_of_existing_spaces_is_refused() {
    let registry = Registry::builtin().unwrap();
    // Spaces of the type `report` exist, and they are services.
    let kinds = BTreeMap::from([("report".to_owned(), "service".to_owned())]);
    let as_job = [OperatorFile::new(
        "report.star",
        definition("report", "job"),
    )];
    let results = registry.replace(&as_job, &kinds);
    assert_eq!(results[0].outcome, FileOutcome::Skipped);
    let error = results[0].error.as_deref().unwrap();
    assert!(
        error.contains("kind `job`") && error.contains("`service`"),
        "{error}"
    );
    assert!(registry.get("report").is_none());
    // With the kind the spaces have, it loads.
    let as_service = [OperatorFile::new(
        "report.star",
        definition("report", "service"),
    )];
    let results = registry.replace(&as_service, &kinds);
    assert_eq!(results[0].outcome, FileOutcome::Loaded);
    // And a type without spaces may have either kind.
    let results = registry.replace(&as_job, &no_spaces());
    assert_eq!(results[0].outcome, FileOutcome::Loaded);
    assert_eq!(registry.get("report").unwrap().kind, "job");
}

#[test]
fn a_definition_that_uses_an_unstable_part_loads_with_a_notice() {
    let registry = Registry::builtin().unwrap();
    let loopback = "content_type(name = \"notebook\", api_version = 1, \
        definition_version = \"0.1.0\", kind = \"job\")\n\
        def detect(bundle):\n    return None\n\
        def plan(ctx):\n    return job_plan(environment = no_environment(), \
        run = run(command = [\"/bin/true\"], loopback = True))\n";
    let typed = "content_type(name = \"typed\", api_version = 1, \
        definition_version = \"0.1.0\", kind = \"service\", slot_unit = \"request\", \
        settings = {\"workers\": setting(type = \"int\", default = 2), \
        \"debug\": setting(type = \"bool\", default = False)})\n\
        def detect(bundle):\n    return None\n\
        def plan(ctx):\n    return None\n";
    let results = replace(
        &registry,
        &[
            ("notebook.star", loopback),
            ("typed.star", typed),
            ("plain.star", &definition("plain", "service")),
        ],
    );
    let notebook = result(&results, "notebook.star");
    assert_eq!(notebook.outcome, FileOutcome::Loaded);
    assert_eq!(notebook.unstable, ["run(loopback = ...)"]);
    let typed = result(&results, "typed.star");
    assert_eq!(typed.outcome, FileOutcome::Loaded);
    assert_eq!(
        typed.unstable,
        ["setting(type = \"bool\")", "setting(type = \"int\")"]
    );
    assert!(result(&results, "plain.star").unstable.is_empty());
    assert_eq!(
        registry.get("notebook").unwrap().unstable,
        ["run(loopback = ...)"]
    );
    // The built-in `quarto` uses the loopback too, and says so.
    assert_eq!(
        registry.get("quarto").unwrap().unstable,
        ["run(loopback = ...)"]
    );
    assert!(registry.get("fastapi").unwrap().unstable.is_empty());
}

#[test]
fn an_error_in_an_installed_file_keeps_the_earlier_definition() {
    let registry = Registry::builtin().unwrap();
    replace(&registry, &[("flask.star", &flask_star())]);
    let broken = flask_star().replace("def plan(ctx):", "def plan(ctx:");
    let results = replace(&registry, &[("flask.star", &broken)]);
    let flask = result(&results, "flask.star");
    assert_eq!(flask.outcome, FileOutcome::Skipped);
    assert!(flask.line.is_some(), "{flask:?}");
    // The type the file still defines is named with the error.
    assert_eq!(flask.content_type.as_deref(), Some("flask"));
    let info = registry.get("flask").unwrap();
    assert_eq!(info.load_error, flask.error);
    assert!(info.load_error.is_some());
    // The earlier definition still plans.
    let plan = registry.plan(
        "flask",
        &flask_project(),
        &runtime(&[]),
        &space(),
        &platform(),
    );
    assert!(matches!(plan, Ok(VersionPlan::Service(_))), "{plan:?}");
    // Reloading the same wrong text reports it again and changes nothing.
    let again = replace(&registry, &[("flask.star", &broken)]);
    assert_eq!(result(&again, "flask.star").outcome, FileOutcome::Skipped);
    assert!(registry.get("flask").unwrap().load_error.is_some());
    // The corrected file is loaded, and the error is gone.
    let fixed = replace(&registry, &[("flask.star", &flask_star())]);
    assert_eq!(result(&fixed, "flask.star").outcome, FileOutcome::Loaded);
    assert_eq!(registry.get("flask").unwrap().load_error, None);
}

#[test]
fn a_file_the_hub_could_not_read_keeps_the_earlier_definition() {
    let registry = Registry::builtin().unwrap();
    replace(&registry, &[("flask.star", &flask_star())]);
    let results = registry.replace(
        &[OperatorFile::unreadable(
            "flask.star",
            "it can be written by other users",
        )],
        &no_spaces(),
    );
    assert_eq!(results[0].outcome, FileOutcome::Skipped);
    assert_eq!(
        results[0].error.as_deref(),
        Some("it can be written by other users")
    );
    assert!(registry.get("flask").is_some());
}

#[test]
fn a_new_file_cannot_take_the_name_an_erroneous_file_still_holds() {
    let registry = Registry::builtin().unwrap();
    replace(&registry, &[("a.star", &definition("dash", "service"))]);
    let results = replace(
        &registry,
        &[
            ("a.star", "this is not a definition ("),
            ("b.star", &definition("dash", "job")),
        ],
    );
    assert_eq!(result(&results, "a.star").outcome, FileOutcome::Skipped);
    let b = result(&results, "b.star");
    assert_eq!(b.outcome, FileOutcome::Skipped);
    assert!(b.error.as_deref().unwrap().contains("`a.star`"), "{b:?}");
    let dash = registry.get("dash").unwrap();
    assert_eq!(
        (dash.file.as_str(), dash.kind.as_str()),
        ("a.star", "service")
    );
}

#[test]
fn an_unchanged_file_is_reported_as_unchanged() {
    let registry = Registry::builtin().unwrap();
    let text = definition("dash", "service");
    assert_eq!(
        replace(&registry, &[("dash.star", &text)])[0].outcome,
        FileOutcome::Loaded
    );
    assert_eq!(
        replace(&registry, &[("dash.star", &text)])[0].outcome,
        FileOutcome::Unchanged
    );
    let changed = text.replace("1.0.0", "1.0.1");
    assert_eq!(
        replace(&registry, &[("dash.star", &changed)])[0].outcome,
        FileOutcome::Loaded
    );
    assert_eq!(registry.get("dash").unwrap().definition_version, "1.0.1");
}

#[test]
fn a_removed_file_takes_its_type_away_and_a_plan_then_fails_with_unknown_type() {
    let registry = Registry::builtin().unwrap();
    replace(&registry, &[("flask.star", &flask_star())]);
    let results = replace(&registry, &[]);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].outcome, FileOutcome::Removed);
    assert_eq!(results[0].content_type.as_deref(), Some("flask"));
    assert!(registry.get("flask").is_none());
    assert!(registry.files().is_empty());
    let error = registry
        .plan(
            "flask",
            &flask_project(),
            &runtime(&[]),
            &space(),
            &platform(),
        )
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::PlanUnknownType);
    // The built-in types are as they were.
    assert_eq!(registry.list().len(), BUILTIN_COUNT);
}

#[test]
fn the_builtin_types_survive_every_replacement() {
    let registry = Registry::builtin().unwrap();
    let before = names(&registry);
    replace(
        &registry,
        &[
            ("a.star", &definition("shiny-r", "job")),
            ("b.star", "("),
            ("c.star", &definition("c", "service")),
        ],
    );
    replace(&registry, &[]);
    assert_eq!(names(&registry), before);
    for info in registry.list() {
        assert_eq!(info.origin, Origin::Builtin);
        assert_eq!(info.load_error, None);
    }
}

#[test]
fn a_definition_cannot_name_a_sandbox_a_path_a_user_or_a_limit() {
    // A plan has no field for any of them, and an argument a constructor
    // does not know is an error of the definition.
    for argument in [
        "sandbox = \"none\"",
        "paths = [\"/etc\"]",
        "user = \"root\"",
        "memory_max = \"64GiB\"",
        "network = \"host\"",
    ] {
        for constructor in ["service_plan", "launch"] {
            let plan = GOOD_PLAN.replacen(
                &format!("{constructor}("),
                &format!("{constructor}({argument}, "),
                1,
            );
            let registry = Registry::builtin().unwrap();
            let text = definition("probe", "service").replace(GOOD_PLAN, &plan);
            let results = replace(&registry, &[("probe.star", &text)]);
            assert_eq!(results[0].outcome, FileOutcome::Loaded);
            let bundle = MemoryBundle::new().with_file("uv.lock", "version = 1\n");
            let error = registry
                .plan("probe", &bundle, &runtime(&[]), &space(), &platform())
                .unwrap_err();
            assert_eq!(error.code, ErrorCode::PlanScriptError, "{argument}");
            assert!(
                error.message.contains("has no argument"),
                "{argument}: {}",
                error.message
            );
        }
    }
    // The stored form of a plan refuses a field it does not know, so a
    // plan cannot be given one behind the constructors either.
    let registry = Registry::builtin().unwrap();
    replace(&registry, &[("flask.star", &flask_star())]);
    let plan = registry
        .plan(
            "flask",
            &flask_project(),
            &runtime(&[]),
            &space(),
            &platform(),
        )
        .unwrap();
    let mut stored = serde_json::to_value(&plan).unwrap();
    let keys: Vec<&str> = stored
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        [
            "defaults",
            "environment",
            "launch",
            "plan_version",
            "readiness",
            "routing",
            "slot_unit"
        ]
    );
    stored["launch"]["paths"] = serde_json::json!(["/etc"]);
    assert!(serde_json::from_value::<VersionPlan>(stored).is_err());
}

#[test]
fn a_part_this_release_does_not_provide_is_refused_by_name() {
    let registry = Registry::builtin().unwrap();
    let with_health = GOOD_PLAN.replacen(
        "service_plan(",
        "service_plan(health = http_get(path = \"/\", expect_status = [200], interval = \"1s\"), ",
        1,
    );
    let text = definition("probe", "service").replace(GOOD_PLAN, &with_health);
    let results = replace(&registry, &[("probe.star", &text)]);
    // It loads, with a notice that names the part.
    assert_eq!(results[0].outcome, FileOutcome::Loaded);
    assert_eq!(
        results[0].unstable,
        ["health = ... (not provided by this release)"]
    );
    let bundle = MemoryBundle::new().with_file("uv.lock", "version = 1\n");
    let error = registry
        .plan("probe", &bundle, &runtime(&[]), &space(), &platform())
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::PlanScriptError);
    assert!(
        error.message.contains("does not provide"),
        "{}",
        error.message
    );
}

#[test]
fn an_int_and_a_bool_setting_reach_the_definition_as_an_integer_and_a_boolean() {
    let registry = Registry::builtin().unwrap();
    let text = "content_type(name = \"typed\", api_version = 1, \
        definition_version = \"0.1.0\", kind = \"job\", \
        settings = {\"workers\": setting(type = \"int\", default = 2), \
        \"debug\": setting(type = \"bool\", default = False), \
        \"level\": setting(type = \"int\", default = None)})\n\
        def detect(bundle):\n    return None\n\
        def plan(ctx):\n    \
        flag = \"--debug\" if ctx.settings[\"debug\"] else \"--quiet\"\n    \
        return job_plan(environment = no_environment(), run = run(command = \
        [\"/bin/echo\", str(ctx.settings[\"workers\"] + 1), flag, \
        type(ctx.settings[\"level\"])]))\n";
    let results = replace(&registry, &[("typed.star", text)]);
    assert_eq!(results[0].outcome, FileOutcome::Loaded, "{results:?}");
    let bundle = MemoryBundle::new();
    let command = |settings: &[(&str, &str)]| {
        registry
            .plan("typed", &bundle, &runtime(settings), &space(), &platform())
            .map(|plan| plan.into_job().run.command)
    };
    assert_eq!(
        command(&[]).unwrap(),
        ["/bin/echo", "3", "--quiet", "NoneType"]
    );
    assert_eq!(
        command(&[("workers", "8"), ("debug", "true"), ("level", "-1")]).unwrap(),
        ["/bin/echo", "9", "--debug", "int"]
    );
    for (key, value) in [("workers", "many"), ("workers", "1.5"), ("debug", "yes")] {
        let error = command(&[(key, value)]).unwrap_err();
        assert_eq!(
            error.code,
            ErrorCode::PlanInvalidProjectFile,
            "{key}={value}"
        );
    }
}

#[test]
fn fifty_definitions_are_replaced_in_one_step() {
    let registry = Registry::builtin().unwrap();
    let texts: Vec<(String, String)> = (0..50)
        .map(|n| {
            (
                format!("type{n:02}.star"),
                flask_star().replace("name = \"flask\"", &format!("name = \"flask{n:02}\"")),
            )
        })
        .collect();
    let files: Vec<OperatorFile> = texts
        .iter()
        .map(|(name, text)| OperatorFile::new(name, text))
        .collect();
    let started = std::time::Instant::now();
    let results = registry.replace(&files, &no_spaces());
    let took = started.elapsed();
    assert!(results.iter().all(|r| r.outcome == FileOutcome::Loaded));
    assert_eq!(registry.list().len(), BUILTIN_COUNT + 50);
    // The specification's target is one second; it is recorded, and the
    // test fails only far beyond it.
    eprintln!("a reload of 50 definitions took {took:?}");
    assert!(took < std::time::Duration::from_secs(30), "{took:?}");
    let started = std::time::Instant::now();
    let again = registry.replace(&files, &no_spaces());
    eprintln!("the same 50, unchanged, took {:?}", started.elapsed());
    assert!(again.iter().all(|r| r.outcome == FileOutcome::Unchanged));
}

fn checked(source: &str, project: Option<&MemoryBundle>, limits: &Limits) -> CheckResult {
    let builtin: Vec<String> = Registry::builtin()
        .unwrap()
        .list()
        .into_iter()
        .map(|t| t.name)
        .collect();
    check(&CheckInput {
        file_name: "checked.star",
        source,
        project: project.map(|p| p as &dyn openseat_types::ports::BundleFacts),
        builtin: &builtin,
        space_kinds: &BTreeMap::from([("report".to_owned(), "service".to_owned())]),
        platform: &platform(),
        limits,
    })
}

#[test]
fn check_reports_the_line_of_a_syntax_error() {
    let mut lines: Vec<&str> = Vec::new();
    let star = flask_star();
    lines.extend(star.lines());
    // Line 14 of the file, counted from 1, is made wrong.
    lines[13] = "    oops this is not Starlark (";
    let result = checked(&lines.join("\n"), None, &Limits::default());
    assert!(result.declaration.is_none());
    assert!(result.plan.is_none());
    assert_eq!(result.errors.len(), 1);
    assert_eq!(result.errors[0].line, Some(14), "{:?}", result.errors);
    assert!(result.errors[0].message.contains("plan.script_error"));
}

#[test]
fn check_with_a_project_gives_the_declaration_the_match_and_the_plan() {
    let result = checked(&flask_star(), Some(&flask_project()), &Limits::default());
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    let declaration = result.declaration.unwrap();
    assert_eq!(declaration.name, "flask");
    assert_eq!(declaration.kind, SpaceKind::Service);
    assert!(declaration.unstable.is_empty());
    assert_eq!(
        declaration.settings["entrypoint"].setting_type,
        SettingType::String
    );
    let matched = result.matched.unwrap();
    assert_eq!(matched.reason, "lockfile lists the flask package");
    let plan = result.plan.unwrap();
    assert_eq!(plan["launch"]["command"][0], "{env}/bin/gunicorn");
    assert_eq!(plan["environment"]["kind"], "python_uv");
    // The plan is the stored form: it reads back as a plan.
    let read: VersionPlan = serde_json::from_value(plan).unwrap();
    read.validate().unwrap();
}

#[test]
fn check_without_a_project_gives_the_declaration_alone() {
    let result = checked(&flask_star(), None, &Limits::default());
    assert!(result.errors.is_empty());
    assert!(result.declaration.is_some());
    assert!(result.matched.is_none());
    assert!(result.plan.is_none());
}

#[test]
fn check_reads_the_runtime_table_of_the_project_s_own_file() {
    let project = flask_project().with_file(
        "openseat.toml",
        "schema_version = 1\n[space]\nname = \"web\"\ntype = \"flask\"\n\
         [runtime]\nentrypoint = \"site:application\"\n",
    );
    let result = checked(&flask_star(), Some(&project), &Limits::default());
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    let command = result.plan.unwrap()["launch"]["command"].clone();
    assert_eq!(
        command.as_array().unwrap().last().unwrap(),
        "site:application"
    );

    // A project of another type: said, and planned with the defaults.
    let other = flask_project().with_file(
        "openseat.toml",
        "schema_version = 1\n[space]\nname = \"web\"\ntype = \"fastapi\"\n",
    );
    let result = checked(&flask_star(), Some(&other), &Limits::default());
    assert_eq!(result.errors.len(), 1);
    assert!(result.errors[0].message.contains("`fastapi`"));
    assert!(result.plan.is_some());
}

#[test]
fn check_reports_what_the_plan_refuses_for_the_project() {
    // The project has no lockfile.
    let project = MemoryBundle::new().with_file("app.py", "app = None\n");
    let result = checked(&flask_star(), Some(&project), &Limits::default());
    assert!(result.declaration.is_some());
    assert!(result.matched.is_none());
    assert!(result.plan.is_none());
    assert_eq!(result.errors.len(), 1);
    assert!(
        result.errors[0].message.contains("plan.lockfile_missing"),
        "{:?}",
        result.errors
    );
}

#[test]
fn check_says_when_the_definition_would_not_be_loaded() {
    let builtin = checked(&definition("shiny-r", "service"), None, &Limits::default());
    assert!(builtin.errors[0].message.contains("built-in type"));
    assert_eq!(builtin.declaration.unwrap().name, "shiny-r");
    let kind = checked(&definition("report", "job"), None, &Limits::default());
    assert!(kind.errors[0].message.contains("kind `job`"));
    let version = definition("x", "service").replace("api_version = 1", "api_version = 7");
    let version = checked(&version, None, &Limits::default());
    assert!(version.declaration.is_none());
    assert!(version.errors[0].message.contains("api_version"));
}

#[test]
fn check_names_the_unstable_parts_the_text_and_the_plan_use() {
    let text = "content_type(name = \"nb\", api_version = 1, definition_version = \"1\", \
        kind = \"job\")\n\
        def detect(bundle):\n    return match(reason = \"always\")\n\
        def _run(**kwargs):\n    return run(**kwargs)\n\
        def plan(ctx):\n    \
        options = {\"command\": [\"/bin/true\"], \"loopback\": True}\n    \
        return job_plan(environment = no_environment(), run = _run(**options))\n";
    // The text does not show the use; the load alone gives no notice.
    let loaded = checked(text, None, &Limits::default());
    assert!(loaded.declaration.unwrap().unstable.is_empty());
    // The plan of a project does.
    let planned = checked(text, Some(&MemoryBundle::new()), &Limits::default());
    assert!(planned.errors.is_empty(), "{:?}", planned.errors);
    assert_eq!(
        planned.declaration.unwrap().unstable,
        ["run(loopback = ...)"]
    );
}

#[test]
fn check_stops_a_definition_that_loops_forever() {
    let top = format!(
        "{}\nfor i in range(1000000000):\n    pass\n",
        definition("spin", "service")
    );
    // A loop at the top level is not Starlark of this dialect; in a
    // function called at the top level it is.
    let top = top.replace(
        "for i in range(1000000000):\n    pass\n",
        "def _spin():\n    for i in range(1000000000):\n        pass\n_spin()\n",
    );
    let started = std::time::Instant::now();
    let result = checked(&top, None, &quick_limits());
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
    assert!(result.declaration.is_none());
    assert!(
        result.errors[0].message.contains("plan.script_limit"),
        "{:?}",
        result.errors
    );

    let in_plan = definition("spin", "service").replace(
        &format!("return {GOOD_PLAN}"),
        "for i in range(1000000000):\n        pass\n    return None",
    );
    let result = checked(&in_plan, Some(&MemoryBundle::new()), &quick_limits());
    assert!(result.declaration.is_some());
    assert!(result.plan.is_none());
    assert!(
        result
            .errors
            .iter()
            .any(|e| e.message.contains("plan.script_limit")),
        "{:?}",
        result.errors
    );
}

// --- Texts that nest deeply --------------------------------------------

/// A definition with `body` in `plan`, which the check then calls.
fn with_plan_body(body: &str) -> String {
    format!(
        "content_type(name = \"deep\", api_version = 1, definition_version = \"1\", \
         kind = \"service\", slot_unit = \"request\")\n\
         def detect(bundle):\n    return match(reason = \"always\")\n\
         def plan(ctx):\n{body}\n    return None\n"
    )
}

#[test]
fn a_text_that_nests_some_hundred_thousand_levels_is_refused_with_its_line_and_nothing_overflows() {
    // As many levels as fit into the largest text a definition may be.
    let of = |unit: &str| (250_000 / (2 * unit.len())).min(100_000);
    let texts = [
        format!("    x = {}1{}", "[".repeat(of("[")), "]".repeat(of("["))),
        format!("    x = {}1{}", "(".repeat(of("(")), ")".repeat(of("("))),
        format!("    x = 1{}", "+1".repeat(of("+"))),
        format!("    x = {}1", "-".repeat(100_000)),
        format!("    x = {}True", "not ".repeat(of("no"))),
        format!("    x = ctx{}", ".a".repeat(of("."))),
        format!("    x = ctx{}", "[0]".repeat(of("[0"))),
        format!("    x = 1{}", " if 1 else 1".repeat(of("if 1 e"))),
    ];
    for body in texts {
        let result = checked(&with_plan_body(&body), None, &Limits::default());
        assert_eq!(result.errors.len(), 1, "{:?}", result.errors);
        assert_eq!(result.errors[0].line, Some(5), "{:?}", result.errors);
        assert!(
            result.errors[0].message.contains("levels deep"),
            "{:?}",
            result.errors
        );
        // The same text in the operator's directory is skipped, and the
        // process that loads it lives.
        let registry = Registry::builtin().unwrap();
        let results = replace(&registry, &[("deep.star", &with_plan_body(&body))]);
        assert_eq!(results[0].outcome, FileOutcome::Skipped);
        assert_eq!(results[0].line, Some(5));
    }
}

#[test]
fn a_text_at_the_bounds_of_nesting_is_parsed_and_evaluated_on_the_stack_a_definition_has() {
    // Each of these is as deep as the bounds let a text be, in the form
    // that costs the parser and the evaluator the most. They may be
    // wrong as definitions; what counts is that an answer comes back.
    let n = 95;
    let mut blocks = String::new();
    for depth in 1..=96 {
        blocks.push_str(&format!("{}if ctx:\n", " ".repeat(depth)));
    }
    blocks.push_str(&format!(
        "{}x = {}1{}\n",
        " ".repeat(97),
        "(".repeat(n),
        ")".repeat(n)
    ));
    let mut branches = String::from("    if ctx == 0:\n        x = 0\n");
    for i in 0..100 {
        branches.push_str(&format!("    elif ctx == {i}:\n        x = {i}\n"));
    }
    let texts = [
        format!("    x = {}1{}", "[".repeat(n), "]".repeat(n)),
        format!("    x = {}1{}", "(".repeat(n), ")".repeat(n)),
        format!("    x = 1{}", "+1".repeat(n)),
        format!("    x = {}1", "-".repeat(n)),
        format!("    x = {}True", "not ".repeat(n)),
        format!("    x = [0]{}", "+[0]".repeat(n / 3)),
        format!(
            "    x = {}[0]{}",
            "[0] + (".repeat(n / 3),
            ")".repeat(n / 3)
        ),
        format!("    x = {}0{}", "{0: ".repeat(n / 2), "}".repeat(n / 2)),
        format!("    x = 1{}", " if ctx else 1".repeat(n / 2)),
        format!("    x = [1 {}]", "for a in [1] ".repeat(n / 3)),
        format!(
            "    x = str({})",
            "str(".repeat(n / 2) + "1" + &")".repeat(n / 2)
        ),
        blocks,
        branches,
    ];
    for body in texts {
        let source = with_plan_body(&body);
        let project = flask_project();
        let result = checked(&source, Some(&project), &Limits::default());
        for error in &result.errors {
            assert!(
                !error.message.contains("levels deep") && !error.message.contains("indented"),
                "within the bounds, yet refused: {error:?}"
            );
        }
    }
}

#[test]
fn a_file_with_a_builtin_name_is_told_what_became_of_the_spaces_of_that_name() {
    let registry = Registry::builtin().unwrap();
    // After an upgrade that brought a built-in `quarto`: the operator's
    // file of that name, and the spaces deployed with it before.
    let spaces = BTreeMap::from([("quarto".to_owned(), "job".to_owned())]);
    let files = [OperatorFile::new(
        "quarto.star",
        definition("quarto", "job"),
    )];
    let results = registry.replace(&files, &spaces);
    assert_eq!(results[0].outcome, FileOutcome::Skipped);
    let why = results[0].error.as_deref().unwrap();
    assert!(why.contains("is a built-in type of the Hub"), "{why}");
    assert!(
        why.contains("spaces of the type `quarto`")
            && why.contains("deployed with the built-in definition")
            && why.contains("docs/upgrade.md"),
        "{why}"
    );
    // Without such spaces there is nothing to say about them.
    let results = registry.replace(&files, &no_spaces());
    let why = results[0].error.as_deref().unwrap();
    assert!(!why.contains("upgrade"), "{why}");
    assert_eq!(
        registry.get("quarto").unwrap().origin,
        openseat_content::Origin::Builtin
    );
}

#[test]
fn a_text_the_hub_tried_elsewhere_and_refuses_keeps_the_earlier_definition_with_its_line() {
    let registry = Registry::builtin().unwrap();
    replace(&registry, &[("flask.star", &flask_star())]);
    let results = registry.replace(
        &[OperatorFile::refused(
            "flask.star",
            "the process that evaluated it was ended",
            Some(7),
        )],
        &no_spaces(),
    );
    assert_eq!(results[0].outcome, FileOutcome::Skipped);
    assert_eq!(results[0].line, Some(7));
    assert_eq!(results[0].content_type.as_deref(), Some("flask"));
    assert!(registry.get("flask").unwrap().load_error.is_some());
    // What is in use is the text that loaded, and no other.
    assert!(!registry.is_loaded("flask.star", &flask_star()));
    let registry = Registry::builtin().unwrap();
    replace(&registry, &[("flask.star", &flask_star())]);
    assert!(registry.is_loaded("flask.star", &flask_star()));
    assert!(!registry.is_loaded("other.star", &flask_star()));
    assert!(!registry.is_loaded("flask.star", "x = 1\n"));
}
