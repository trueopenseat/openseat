//! What a definition can and cannot do: the limits, the language, `fail`,
//! malformed results, and the values it is given. The definitions here are
//! written for the tests.

mod common;

use common::{
    GOOD_PLAN, HEAD, Recording, plan, probe, probe_detect, probe_plan, quick_limits, runaway_plan,
    small_bundle, try_registry,
};
use openseat_content::{
    BuiltinOptions, DefinitionSource, FAIL_CODES, Limits, MemoryBundle, Platform, Registry,
    confirmed_definitions,
};
use openseat_types::plan::Placeholders;
use openseat_types::ports::BundleFacts;
use openseat_types::{Error, ErrorCode, Fault};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

fn plan_error(body: &str) -> Error {
    plan(&probe_plan(body), "probe", &small_bundle(), &[]).unwrap_err()
}

fn load_error(text: &str) -> Error {
    try_registry(&[text], Limits::default()).unwrap_err()
}

fn runaway_error(body: &str) -> Error {
    plan(&runaway_plan(body), "probe", &small_bundle(), &[]).unwrap_err()
}

/// A plan body that returns [`GOOD_PLAN`] with one part replaced.
fn plan_with(part: &str, replacement: &str) -> String {
    let lines: Vec<&str> = GOOD_PLAN.lines().collect();
    let at = lines
        .iter()
        .position(|l| l.trim_start().starts_with(&format!("{part} =")))
        .unwrap_or_else(|| panic!("no part {part}"));
    let mut out = lines.clone();
    let line = format!("        {part} = {replacement},");
    out[at] = &line;
    format!("    return {}", out.join("\n"))
}

/// Limits for what does not depend on the time it takes: a busy machine has
/// longer than a Hub gives.
fn patient() -> Limits {
    Limits {
        eval_timeout: Duration::from_secs(120),
        ..Limits::default()
    }
}

/// Evaluates expressions in `plan` and returns their values as text, by
/// way of the plan's launch variables.
fn observe(facts: &dyn BundleFacts, expressions: &[(&str, &str)]) -> BTreeMap<String, String> {
    let entries: Vec<String> = expressions
        .iter()
        .map(|(name, expression)| {
            // Braces mark placeholders in a launch variable; double them.
            format!(
                "\"{name}\": str({expression}).replace(\"{{\", \"{{{{\").replace(\"}}\", \"}}}}\")"
            )
        })
        .collect();
    let launch = format!(
        "launch(command = [\"x\"], listen = unix_socket(), env = {{{}}})",
        entries.join(", ")
    );
    let body = format!("    b = ctx.bundle\n{}", plan_with("launch", &launch));
    let values = Placeholders {
        socket: Some(String::new()),
        base_path: String::new(),
        env: String::new(),
        bundle: String::new(),
        space_data: String::new(),
        r: None,
        ..Placeholders::default()
    };
    let text = format!("{HEAD}def detect(bundle):\n    return None\n\ndef plan(ctx):\n{body}\n");
    plan(
        &try_registry(&[&text], patient()).unwrap(),
        "probe",
        facts,
        &[],
    )
    .unwrap()
    .launch
    .env
    .into_iter()
    .map(|(name, value)| (name, values.substitute(&value).unwrap()))
    .collect()
}

// ---- limits ----

#[test]
fn a_script_that_loops_forever_ends_with_script_limit() {
    let started = Instant::now();
    let e = runaway_error(
        "    for i in range(2000000000):\n        for j in range(2000000000):\n            pass",
    );
    assert_eq!(e.code, ErrorCode::PlanScriptLimit);
    assert_eq!(e.fault, Fault::Hub);
    assert!(
        e.message.contains("ran longer than 400 ms"),
        "{}",
        e.message
    );
    assert!(e.message.contains("`probe`"), "{}", e.message);
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[test]
fn the_default_time_limit_is_two_seconds() {
    assert_eq!(Limits::default().eval_timeout, Duration::from_secs(2));
    assert_eq!(Limits::default().eval_memory, 64 * 1024 * 1024);
    assert_eq!(Limits::default().max_file, 1024 * 1024);
    let text = format!(
        "{HEAD}def detect(bundle):\n    return None\n\ndef plan(ctx):\n    for i in range(2000000000):\n        for j in range(2000000000):\n            pass\n"
    );
    let registry = try_registry(&[&text], Limits::default()).unwrap();
    let started = Instant::now();
    let e = plan(&registry, "probe", &small_bundle(), &[]).unwrap_err();
    assert_eq!(e.code, ErrorCode::PlanScriptLimit);
    let took = started.elapsed();
    assert!(took >= Duration::from_millis(1900), "{took:?}");
    assert!(took < Duration::from_secs(5), "{took:?}");
}

#[test]
fn a_script_that_allocates_without_bound_ends_with_script_limit() {
    let bodies = [
        // Doubling a string: few steps, much memory.
        "    s = \"0123456789abcdef\"\n    for i in range(2000000000):\n        s = s + s\n    return s",
        // The same with a list.
        "    x = [0] * 1024\n    for i in range(2000000000):\n        x = x + x\n    return x",
        // Many small values.
        "    x = []\n    for i in range(2000000000):\n        x.append(\"padding padding padding \" + str(i))",
    ];
    for body in bodies {
        let registry = try_registry(
            &[&format!(
                "{HEAD}def detect(bundle):\n    return None\n\ndef plan(ctx):\n{body}\n"
            )],
            Limits {
                eval_timeout: Duration::from_secs(20),
                eval_memory: 8 * 1024 * 1024,
                ..Limits::default()
            },
        )
        .unwrap();
        let started = Instant::now();
        let e = plan(&registry, "probe", &small_bundle(), &[]).unwrap_err();
        assert_eq!(e.code, ErrorCode::PlanScriptLimit, "{body}");
        assert!(
            e.message.contains("more than 8 MiB of memory"),
            "{}",
            e.message
        );
        assert!(started.elapsed() < Duration::from_secs(15), "{body}");
    }
}

#[test]
fn reading_files_again_and_again_counts_against_the_memory_limit() {
    let facts = small_bundle().with_file("big.txt", "x".repeat(900 * 1024));
    let registry = probe_plan(
        "    kept = []\n    for i in range(200):\n        kept.append(ctx.bundle.text(\"big.txt\"))",
    );
    let e = plan(&registry, "probe", &facts, &[]).unwrap_err();
    assert_eq!(e.code, ErrorCode::PlanScriptLimit);
    assert!(e.message.contains("memory"), "{}", e.message);
}

#[test]
fn a_script_stuck_in_long_operations_is_left_behind_at_the_time_limit() {
    // Fewer than a thousand steps, each slow: the evaluator does not look
    // at the clock in time, so the caller stops waiting.
    let started = Instant::now();
    let e = runaway_error(
        "    big = list(range(len(ctx.bundle.files) * 1500000))\n    return [(-1) in big for i in range(900)]",
    );
    assert_eq!(e.code, ErrorCode::PlanScriptLimit);
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn a_definition_that_runs_away_while_loading_is_not_loaded() {
    let text = format!(
        "{HEAD}x = [0 for i in range(2000000000) for j in range(2000000000)]\ndef detect(bundle):\n    return None\ndef plan(ctx):\n    return None\n"
    );
    let e = try_registry(&[&text], quick_limits()).unwrap_err();
    assert_eq!(e.code, ErrorCode::PlanScriptLimit);
    assert!(e.message.contains("probe0.star"), "{}", e.message);
}

#[test]
fn a_runaway_detect_is_skipped_and_the_other_types_still_answer() {
    let mut sources = confirmed_definitions();
    sources.push(DefinitionSource::new(
        "runaway.star",
        format!(
            "{HEAD}def detect(bundle):\n    for i in range(2000000000):\n        for j in range(2000000000):\n            pass\n\ndef plan(ctx):\n    return None\n"
        ),
    ));
    sources.push(DefinitionSource::new(
        "broken.star",
        "content_type(name = \"broken\", api_version = 1, definition_version = \"1\", kind = \"service\", slot_unit = \"session\")\ndef detect(bundle):\n    return bundle.no_such_member\n\ndef plan(ctx):\n    return None\n",
    ));
    let registry = Registry::load(&sources, quick_limits()).unwrap();
    let report = registry.detect_report(&common::bundle("shiny-and-fastapi"));
    let matched: Vec<&str> = report
        .matches
        .iter()
        .map(|m| m.content_type.as_str())
        .collect();
    // The script type matches any Python project with a `main.py`, below
    // every service.
    assert_eq!(matched, ["shiny-python", "fastapi", "script-python"]);
    let skipped: Vec<(&str, ErrorCode)> = report
        .skipped
        .iter()
        .map(|s| (s.content_type.as_str(), s.error.code))
        .collect();
    assert_eq!(
        skipped,
        [
            ("broken", ErrorCode::PlanScriptError),
            ("probe", ErrorCode::PlanScriptLimit)
        ]
    );
    assert!(report.skipped[0].error.message.contains("no_such_member"));
    // The short form gives the matches alone.
    assert_eq!(
        registry.detect(&common::bundle("shiny-and-fastapi")).len(),
        3
    );
}

// ---- the language ----

#[test]
fn a_definition_that_uses_load_is_not_loaded() {
    for text in [
        format!(
            "load(\"helpers.star\", \"helper\")\n{HEAD}def detect(bundle):\n    return None\ndef plan(ctx):\n    return None\n"
        ),
        format!(
            "{HEAD}load(\"/etc/passwd\", \"x\")\ndef detect(bundle):\n    return None\ndef plan(ctx):\n    return None\n"
        ),
    ] {
        let e = load_error(&text);
        assert_eq!(e.code, ErrorCode::PlanScriptError);
        assert!(e.message.contains("`load` is not"), "{}", e.message);
    }
}

#[test]
fn a_definition_that_recurses_fails_with_a_script_error() {
    let direct = probe(&format!(
        "def down(n):\n    return down(n + 1)\n\ndef detect(bundle):\n    return None\n\ndef plan(ctx):\n    down(0)\n    return {GOOD_PLAN}\n"
    ));
    let e = plan(&direct, "probe", &small_bundle(), &[]).unwrap_err();
    assert_eq!(e.code, ErrorCode::PlanScriptError);
    assert!(
        e.message.contains("recursion is not available"),
        "{}",
        e.message
    );

    let mutual = probe(&format!(
        "def ping(n):\n    return pong(n)\n\ndef pong(n):\n    return ping(n)\n\ndef detect(bundle):\n    return ping(0)\n\ndef plan(ctx):\n    return {GOOD_PLAN}\n"
    ));
    let report = mutual.detect_report(&small_bundle());
    assert_eq!(report.skipped[0].error.code, ErrorCode::PlanScriptError);
    assert!(report.skipped[0].error.message.contains("recursion"));
}

#[test]
fn calls_that_are_not_recursive_may_nest() {
    let registry = probe(&format!(
        "def a(x):\n    return b(x) + 1\n\ndef b(x):\n    return c(x) + 1\n\ndef c(x):\n    return x\n\ndef detect(bundle):\n    return match(reason = \"depth \" + str(a(0)))\n\ndef plan(ctx):\n    return {GOOD_PLAN}\n"
    ));
    assert_eq!(registry.detect(&small_bundle())[0].reason, "depth 2");
}

#[test]
fn a_definition_cannot_name_anything_that_reaches_outside() {
    for expression in [
        "open(\"/etc/passwd\")",
        "print(\"to the log\")",
        "exec(\"1\")",
        "eval(\"1\")",
        "__import__(\"os\")",
        "os.environ",
        "input()",
        "socket",
        "time()",
        "random()",
        "getenv(\"HOME\")",
        "json.decode(\"1\")",
        "breakpoint()",
        "debug(1)",
    ] {
        let e = load_error(&format!(
            "{HEAD}def detect(bundle):\n    return None\ndef plan(ctx):\n    return {expression}\n"
        ));
        assert_eq!(e.code, ErrorCode::PlanScriptError, "{expression}");
        assert!(
            e.message.contains("not found"),
            "{expression}: {}",
            e.message
        );
    }
    for statement in [
        "import os",
        "from os import path",
        "while True:\n    pass",
        "class A:\n    pass",
    ] {
        let e = load_error(&format!(
            "{HEAD}{statement}\ndef detect(bundle):\n    return None\ndef plan(ctx):\n    return None\n"
        ));
        assert_eq!(e.code, ErrorCode::PlanScriptError, "{statement}");
    }
}

#[test]
fn the_bundle_value_has_no_members_beyond_the_reference() {
    let seen = observe(
        &small_bundle(),
        &[("members", "sorted(dir(b))"), ("ctx", "sorted(dir(ctx))")],
    );
    assert_eq!(
        seen["members"],
        r#"["files", "glob", "has", "json", "locked_packages", "text", "toml"]"#
    );
    assert_eq!(
        seen["ctx"],
        r#"["bundle", "params", "platform", "settings", "settings_given", "space"]"#
    );
}

#[test]
fn a_definition_with_a_syntax_error_is_not_loaded() {
    let e = load_error(&format!("{HEAD}def detect(bundle)\n    return None\n"));
    assert_eq!(e.code, ErrorCode::PlanScriptError);
    assert!(e.message.contains("probe0.star"), "{}", e.message);
    assert!(e.detail.is_some());
}

// ---- declarations ----

#[test]
fn a_definition_must_declare_exactly_one_type_and_both_functions() {
    let functions = "def detect(bundle):\n    return None\ndef plan(ctx):\n    return None\n";
    let cases = [
        (functions.to_owned(), "does not call content_type"),
        (format!("{HEAD}{HEAD}{functions}"), "called twice"),
        (
            format!("{HEAD}def detect(bundle):\n    return None\n"),
            "no function `plan`",
        ),
        (
            format!("{HEAD}def plan(ctx):\n    return None\n"),
            "no function `detect`",
        ),
        (
            format!("{HEAD}detect = 1\ndef plan(ctx):\n    return None\n"),
            "`detect` is a int",
        ),
        (
            format!(
                "{HEAD}def helper():\n    content_type(name = \"x\", api_version = 1, definition_version = \"1\", kind = \"service\", slot_unit = \"request\")\n{functions}helper()\n"
            ),
            "called twice",
        ),
    ];
    for (text, expected) in cases {
        let e = load_error(&text);
        assert_eq!(e.code, ErrorCode::PlanScriptError, "{expected}");
        assert!(e.message.contains(expected), "{expected}: {}", e.message);
    }
}

#[test]
fn content_type_cannot_be_called_from_detect_or_plan() {
    let registry = probe(
        "def detect(bundle):\n    content_type(name = \"other\", api_version = 1, definition_version = \"1\", kind = \"service\", slot_unit = \"request\")\n    return None\n\ndef plan(ctx):\n    return None\n",
    );
    let report = registry.detect_report(&small_bundle());
    assert_eq!(report.skipped.len(), 1);
    assert!(
        report.skipped[0]
            .error
            .message
            .contains("content_type() is called once")
    );
    assert_eq!(registry.list().len(), 1);
}

#[test]
fn a_malformed_declaration_is_refused_with_the_reason() {
    let declare = |arguments: &str| {
        load_error(&format!(
            "content_type({arguments})\ndef detect(bundle):\n    return None\ndef plan(ctx):\n    return None\n"
        ))
    };
    let base = "definition_version = \"1.0.0\", kind = \"service\", slot_unit = \"session\"";
    let cases = [
        (format!("name = \"t\", api_version = 2, {base}"), "supports api_version = 1"),
        (format!("name = \"t\", api_version = 0, {base}"), "supports api_version = 1"),
        (format!("name = \"t\", api_version = \"1\", {base}"), "`api_version` must be an integer"),
        (format!("name = \"Bad Name\", api_version = 1, {base}"), "the name `Bad Name`"),
        (format!("name = \"../x\", api_version = 1, {base}"), "the name `../x`"),
        (format!("name = \"\", api_version = 1, {base}"), "the name ``"),
        (format!("api_version = 1, {base}"), "content_type() needs `name`"),
        (format!("name = \"t\", api_version = 1, {base}, colour = \"red\""), "no argument `colour`"),
        (
            "name = \"t\", api_version = 1, definition_version = \"1\", kind = \"job\", slot_unit = \"session\"".to_owned(),
            "a type of kind `job` has no `slot_unit`",
        ),
        (
            "name = \"t\", api_version = 1, definition_version = \"1\", kind = \"cron\"".to_owned(),
            "it must be `service` or `job`",
        ),
        (
            "name = \"t\", api_version = 1, definition_version = \"1\", kind = \"service\"".to_owned(),
            "`slot_unit` must be a string",
        ),
        (
            "name = \"t\", api_version = 1, definition_version = \"1\", kind = \"service\", slot_unit = \"user\"".to_owned(),
            "must be `session` or `request`",
        ),
        (
            "name = \"t\", api_version = 1, definition_version = \"one point oh\", kind = \"service\", slot_unit = \"session\"".to_owned(),
            "`definition_version`",
        ),
        (format!("name = \"t\", api_version = 1, {base}, settings = [\"a\"]"), "`settings` must be a dict"),
        (format!("name = \"t\", api_version = 1, {base}, settings = {{\"a\": \"text\"}}"), "must be made by setting(...)"),
        (format!("name = \"t\", api_version = 1, {base}, settings = {{\"Bad-Name\": setting(type = \"string\", default = None)}}"), "the setting name `Bad-Name`"),
        (format!("name = \"t\", api_version = 1, {base}, settings = {{\"a\": setting(type = \"float\", default = None)}}"), "has type `float`"),
        (format!("name = \"t\", api_version = 1, {base}, settings = {{\"a\": setting(type = \"string\")}}"), "setting() needs `default`"),
        (format!("name = \"t\", api_version = 1, {base}, settings = {{\"a\": setting(type = \"string\", default = 3)}}"), "`default` must be a string or None"),
        (format!("name = \"t\", api_version = 1, {base}, settings = {{\"a\": setting(type = \"version\", default = \"latest\")}}"), "the default of the setting `a`"),
        (format!("name = \"t\", api_version = 1, {base}, settings = {{\"a\": setting(type = \"path\", default = \"../up\")}}"), "the default of the setting `a`"),
    ];
    for (arguments, expected) in cases {
        let e = declare(&arguments);
        assert_eq!(e.code, ErrorCode::PlanScriptError, "{arguments}");
        assert!(e.message.contains(expected), "{arguments}: {}", e.message);
    }
}

#[test]
fn two_definitions_of_one_name_are_refused() {
    let text =
        format!("{HEAD}def detect(bundle):\n    return None\ndef plan(ctx):\n    return None\n");
    let e = try_registry(&[&text, &text], quick_limits()).unwrap_err();
    assert_eq!(e.code, ErrorCode::PlanScriptError);
    assert!(e.message.contains("already declares"), "{}", e.message);
    assert!(e.message.contains("probe1.star"), "{}", e.message);
}

// ---- fail ----

#[test]
fn fail_returns_each_code_a_definition_may_use() {
    for code in FAIL_CODES {
        let e = plan_error(&format!(
            "    fail(\"{code}\", \"what the publisher should do\")"
        ));
        assert_eq!(e.code, *code);
        assert_eq!(e.fault, code.fault());
        assert_eq!(e.message, "what the publisher should do");
        assert_eq!(e.detail, None);
    }
    let codes: Vec<&str> = FAIL_CODES.iter().map(|c| c.as_str()).collect();
    assert_eq!(
        codes,
        [
            "plan.invalid_project_file",
            "plan.lockfile_missing",
            "plan.missing_package",
            "restore.unsupported_source",
            "restore.interpreter_unavailable",
            "params.invalid"
        ]
    );
}

#[test]
fn fail_with_any_other_code_is_a_script_error() {
    for code in [
        "plan.script_limit",
        "plan.script_error",
        "plan.unknown_type",
        "plan.limit_exceeded",
        "plan.entrypoint_missing",
        "restore.timeout",
        "restore.package_build_failed",
        "auth.forbidden",
        "storage.no_space",
        "PLAN.LOCKFILE_MISSING",
        "",
        "plan.lockfile_missing\n",
    ] {
        let e = plan_error(&format!("    fail({code:?}, \"the message\")"));
        assert_eq!(e.code, ErrorCode::PlanScriptError, "{code:?}");
        assert_eq!(e.fault, Fault::Hub);
        assert!(e.message.contains("may not use"), "{}", e.message);
        assert!(e.message.contains("the message"), "{}", e.message);
        assert!(!e.message.contains('\n'), "{:?}", e.message);
    }
}

#[test]
fn fail_needs_two_strings() {
    for call in [
        "fail(\"plan.lockfile_missing\")",
        "fail()",
        "fail(1, 2)",
        "fail(\"a\", \"b\", \"c\")",
        "fail(code = \"a\", message = \"b\")",
    ] {
        let e = plan_error(&format!("    {call}"));
        assert_eq!(e.code, ErrorCode::PlanScriptError, "{call}");
    }
}

#[test]
fn fail_is_not_allowed_in_detect_or_at_load() {
    let registry = probe_detect("    fail(\"plan.lockfile_missing\", \"no lockfile\")");
    let report = registry.detect_report(&small_bundle());
    assert!(report.matches.is_empty());
    assert_eq!(report.skipped[0].error.code, ErrorCode::PlanScriptError);
    assert!(
        report.skipped[0]
            .error
            .message
            .contains("only allowed in plan")
    );

    let e = load_error(&format!(
        "{HEAD}fail(\"plan.lockfile_missing\", \"x\")\ndef detect(bundle):\n    return None\ndef plan(ctx):\n    return None\n"
    ));
    assert_eq!(e.code, ErrorCode::PlanScriptError);
}

#[test]
fn an_error_of_the_script_names_the_place() {
    let e = plan_error("    return ctx.settings[\"no_such_setting\"]");
    assert_eq!(e.code, ErrorCode::PlanScriptError);
    assert!(
        e.message.starts_with("the content type `probe`: "),
        "{}",
        e.message
    );
    assert!(!e.message.contains('\n'));
    let detail = e.detail.unwrap()["script_error"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(detail.contains("probe0.star:"), "{detail}");
    assert!(detail.contains("no_such_setting"), "{detail}");
}

// ---- results ----

#[test]
fn detect_must_return_a_match_or_none() {
    for body in [
        "    return \"yes\"",
        "    return True",
        "    return 1",
        "    return [match(reason = \"x\")]",
        "    return {\"reason\": \"x\", \"priority\": 0}",
        "    return struct(reason = \"x\", priority = 0)",
        "    return match(reason = \"\")",
        "    return match(reason = \"two\\nlines\")",
        "    return match(reason = \"x\" * 501)",
        "    return match(reason = \"x\", priority = 100000)",
        "    return match(reason = \"x\", priority = \"high\")",
        "    return match(reason = 5)",
        "    return match()",
        "    return match(\"positional\")",
        "    return match(reason = \"x\", colour = \"red\")",
        "    return unix_socket()",
        "    return bundle",
        "    return detect",
    ] {
        let report = probe_detect(body).detect_report(&small_bundle());
        assert!(report.matches.is_empty(), "{body}");
        assert_eq!(report.skipped.len(), 1, "{body}");
        assert_eq!(
            report.skipped[0].error.code,
            ErrorCode::PlanScriptError,
            "{body}"
        );
    }
    let report = probe_detect("    return match(reason = \"fits\", priority = -3)")
        .detect_report(&small_bundle());
    assert_eq!(report.matches[0].priority, -3);
    assert!(report.skipped.is_empty());
}

#[test]
fn plan_must_return_a_service_plan() {
    for body in [
        "    return None",
        "    return \"service_plan\"",
        "    return {}",
        "    return launch(command = [\"x\"], listen = unix_socket())",
        "    return struct(openseat_kind = \"service_plan\")",
        "    return [1, 2, 3]",
        "    pass",
    ] {
        let e = plan_error(body);
        assert_eq!(e.code, ErrorCode::PlanScriptError, "{body}");
    }
    plan(
        &probe_plan(&format!("    return {GOOD_PLAN}")),
        "probe",
        &small_bundle(),
        &[],
    )
    .unwrap();
}

#[test]
fn a_malformed_plan_fails_in_the_plan_phase() {
    let cases = [
        (
            "environment",
            "None",
            "`environment` must be made by python_uv(...) or r_renv(...)",
        ),
        (
            "environment",
            "\"python_uv\"",
            "`environment` must be made by",
        ),
        ("environment", "python_uv()", "python_uv() needs `lockfile`"),
        (
            "environment",
            "python_uv(lockfile = \"requirements.txt\")",
            "it must be `uv.lock` or `pylock.toml`",
        ),
        (
            "environment",
            "python_uv(lockfile = \"../uv.lock\")",
            "it must be `uv.lock` or `pylock.toml`",
        ),
        (
            "environment",
            "python_uv(lockfile = \"uv.lock\", python = 3)",
            "`python` must be a version constraint or None",
        ),
        (
            "environment",
            "python_uv(lockfile = \"uv.lock\", python = \"3.13; rm -rf /\")",
            "is not a version",
        ),
        (
            "environment",
            "r_renv(lockfile = \"uv.lock\")",
            "it must be `renv.lock`",
        ),
        (
            "launch",
            "launch(command = [], listen = unix_socket())",
            "the launch command is empty",
        ),
        (
            "launch",
            "launch(command = [\"\"], listen = unix_socket())",
            "the launch command is empty",
        ),
        (
            "launch",
            "launch(command = \"uvicorn main:app\", listen = unix_socket())",
            "`command` must be a list of strings",
        ),
        (
            "launch",
            "launch(command = [\"x\", 8000], listen = unix_socket())",
            "`command` must be a list of strings",
        ),
        (
            "launch",
            "launch(command = [\"x\"])",
            "launch() needs `listen`",
        ),
        (
            "launch",
            "launch(command = [\"x\"], listen = \"0.0.0.0:8000\")",
            "`listen` must be unix_socket()",
        ),
        (
            "launch",
            "launch(command = [\"x\", \"--port\", \"{port}\"], listen = unix_socket())",
            "unknown placeholder `{port}`",
        ),
        (
            "launch",
            "launch(command = [\"x\", \"{socket\"], listen = unix_socket())",
            "without a `}`",
        ),
        (
            "launch",
            "launch(command = [\"{r}/Rscript\"], listen = unix_socket())",
            "the plan's environment is not R",
        ),
        (
            "launch",
            "launch(command = [\"x\"], listen = unix_socket(), workdir = \"{home}\")",
            "unknown placeholder `{home}`",
        ),
        (
            "launch",
            "launch(command = [\"x\"], listen = unix_socket(), workdir = \"\")",
            "`workdir` must not be empty",
        ),
        (
            "launch",
            "launch(command = [\"x\"], listen = unix_socket(), env = {\"A\": \"{nope}\"})",
            "unknown placeholder `{nope}`",
        ),
        (
            "launch",
            "launch(command = [\"x\"], listen = unix_socket(), env = {\"A=B\": \"1\"})",
            "not a name for an environment variable",
        ),
        (
            "launch",
            "launch(command = [\"x\"], listen = unix_socket(), env = {\"\": \"1\"})",
            "not a name for an environment variable",
        ),
        (
            "launch",
            "launch(command = [\"x\"], listen = unix_socket(), env = {\"A\": 1})",
            "`env` must be a dict of strings to strings",
        ),
        (
            "launch",
            "launch(command = [\"x\"], listen = unix_socket(), env = [\"A=1\"])",
            "`env` must be a dict of strings to strings",
        ),
        (
            "launch",
            "launch(command = [\"x\\0y\"], listen = unix_socket())",
            "contains a NUL character",
        ),
        (
            "launch",
            "launch(command = [\"x\" * 5000], listen = unix_socket())",
            "longer than 4096 bytes",
        ),
        (
            "launch",
            "launch(command = [\"x\"] * 300, listen = unix_socket())",
            "more than 256 arguments",
        ),
        (
            "launch",
            "launch(command = [\"x\"], listen = unix_socket(), shell = True)",
            "launch() has no argument `shell`",
        ),
        (
            "readiness",
            "http_get(path = \"health\", expect_status = [200], interval = \"1s\")",
            "does not start with one `/`",
        ),
        (
            "readiness",
            "http_get(path = \"/a b\", expect_status = [200], interval = \"1s\")",
            "has a space",
        ),
        (
            "readiness",
            "http_get(path = \"/\", expect_status = [], interval = \"1s\")",
            "at least one status",
        ),
        (
            "readiness",
            "http_get(path = \"/\", expect_status = [99], interval = \"1s\")",
            "at least one status",
        ),
        (
            "readiness",
            "http_get(path = \"/\", expect_status = [70000], interval = \"1s\")",
            "status codes",
        ),
        (
            "readiness",
            "http_get(path = \"/\", expect_status = [-1], interval = \"1s\")",
            "status codes",
        ),
        (
            "readiness",
            "http_get(path = \"/\", expect_status = 200, interval = \"1s\")",
            "`expect_status` must be a list of integers",
        ),
        (
            "readiness",
            "http_get(path = \"/\", expect_status = [200], interval = \"soon\")",
            "is not a duration",
        ),
        (
            "readiness",
            "http_get(path = \"/\", expect_status = [200], interval = 500)",
            "`interval` must be a duration",
        ),
        (
            "readiness",
            "http_get(path = \"/\", expect_status = [200], interval = \"0s\")",
            "greater than zero",
        ),
        (
            "readiness",
            "http_get(path = \"/\", expect_status = [200], interval = \"1s\", timeout = \"1 minute\")",
            "is not a duration",
        ),
        (
            "readiness",
            "http_get(path = \"/\", expect_status = [200])",
            "http_get() needs `interval`",
        ),
        (
            "readiness",
            "None",
            "`readiness` must be made by http_get(...)",
        ),
        (
            "routing",
            "routing(websocket = \"yes\")",
            "`websocket` must be True or False",
        ),
        ("routing", "routing()", "routing() needs `websocket`"),
        (
            "routing",
            "routing(websocket = True, sticky = True)",
            "no argument `sticky`",
        ),
        (
            "routing",
            "routing(websocket = True, strip_prefix = \"no\")",
            "`strip_prefix` must be True or False",
        ),
        (
            "routing",
            "routing(websocket = True, path_prefix = 0)",
            "`path_prefix` must be True or False",
        ),
        (
            "defaults",
            "capacity(slots = 5)",
            "capacity() has no argument `slots`",
        ),
        (
            "defaults",
            "capacity(slots_per_instance = \"many\")",
            "capacity()",
        ),
        (
            "defaults",
            "capacity(slots_per_instance = -1)",
            "capacity()",
        ),
        (
            "defaults",
            "capacity(idle_timeout = \"five minutes\")",
            "capacity()",
        ),
        ("defaults", "capacity(idle_timeout = 300)", "capacity()"),
        (
            "defaults",
            "capacity(assignment = \"random\")",
            "capacity()",
        ),
        ("defaults", "capacity(identity = \"cookie\")", "capacity()"),
        (
            "defaults",
            "capacity(slots_per_instance = [5])",
            "must be a number or a string",
        ),
        (
            "defaults",
            "{\"slots_per_instance\": 5}",
            "`defaults` must be made by capacity(...)",
        ),
    ];
    for (part, replacement, expected) in cases {
        let e = plan_error(&plan_with(part, replacement));
        assert_eq!(e.code, ErrorCode::PlanScriptError, "{replacement}");
        let detail = e
            .detail
            .as_ref()
            .map(|d| d["script_error"].as_str().unwrap_or_default().to_owned())
            .unwrap_or_default();
        assert!(
            e.message.contains(expected) || detail.contains(expected),
            "{replacement}: expected `{expected}` in `{}`",
            e.message
        );
        assert!(e.message.contains("`probe`"), "{}", e.message);
    }
}

#[test]
fn a_plan_that_names_a_lockfile_the_bundle_lacks_is_refused() {
    let registry = probe_plan(&plan_with(
        "environment",
        "python_uv(lockfile = \"pylock.toml\")",
    ));
    let e = plan(&registry, "probe", &small_bundle(), &[]).unwrap_err();
    assert_eq!(e.code, ErrorCode::PlanLockfileMissing);
    assert!(e.message.contains("`pylock.toml`"), "{}", e.message);
}

#[test]
fn a_type_says_what_it_does_under_a_path_prefix() {
    let with = |routing: &str| {
        let body = format!(
            "    return service_plan(environment = python_uv(lockfile = \"uv.lock\"), \
             launch = launch(command = [\"x\"], listen = unix_socket()), \
             readiness = http_get(path = \"/\", expect_status = [200], interval = \"1s\"), \
             routing = {routing})"
        );
        plan(&probe_plan(&body), "probe", &small_bundle(), &[]).unwrap()
    };
    // Unless it says otherwise, a type runs under a prefix and is asked
    // for paths without it.
    let plain = with("routing(websocket = True)");
    assert!(plain.routing.strip_prefix && plain.routing.path_prefix);
    let explicit = with("routing(websocket = True, strip_prefix = True, path_prefix = True)");
    assert_eq!(explicit, plain);

    let keeps = with("routing(websocket = True, strip_prefix = False)");
    assert!(!keeps.routing.strip_prefix && keeps.routing.path_prefix);
    let json = serde_json::to_value(&keeps).unwrap();
    assert_eq!(json["routing"]["strip_prefix"], false);
    assert!(json["routing"].get("path_prefix").is_none());

    let refuses = with("routing(websocket = False, path_prefix = False)");
    assert!(!refuses.routing.path_prefix);
    let json = serde_json::to_value(&refuses).unwrap();
    assert_eq!(json["routing"]["path_prefix"], false);
}

#[test]
fn every_part_a_plan_may_carry_reaches_the_plan() {
    let body = r#"    return service_plan(
        environment = python_uv(lockfile = "uv.lock", python = ">=3.12,<3.14"),
        launch = launch(
            command = ["{env}/bin/python", "-m", "server", "--literal", "{{braces}}"],
            listen = unix_socket(),
            env = {"DATA": "{space_data}/cache", "MODE": "production"},
            workdir = "{bundle}/src",
        ),
        readiness = http_get(path = "/healthz?full=1", expect_status = [200, 204],
                             interval = "250ms", timeout = "2s"),
        routing = routing(websocket = False),
        defaults = capacity(
            min_instances = 1, max_instances = 4, slots_per_instance = 8,
            spare_slots = 2, startup_timeout = "3m", idle_timeout = "10m",
            drain_timeout = "1h", wait_limit = 50, wait_timeout = "20s",
            request_timeout = "90s", health_failures = 5, stop_grace = "15s",
            max_lifetime = "1d", assignment = "spread",
            session_idle_timeout = "30m", session_confirm_timeout = "45s",
            max_sessions_per_user = 3, identity = "header",
        ),
    )"#;
    let plan = plan(&probe_plan(body), "probe", &small_bundle(), &[]).unwrap();
    let json = serde_json::to_value(&plan).unwrap();
    assert_eq!(json["environment"]["python"], ">=3.12,<3.14");
    assert_eq!(json["launch"]["workdir"], "{bundle}/src");
    assert_eq!(json["launch"]["env"]["DATA"], "{space_data}/cache");
    assert_eq!(json["launch"]["command"][4], "{{braces}}");
    assert_eq!(json["readiness"]["timeout"], "2s");
    assert_eq!(
        json["readiness"]["expect_status"],
        serde_json::json!([200, 204])
    );
    assert_eq!(json["routing"]["websocket"], false);
    // What a type does not say about a path prefix is not stored, so that
    // a plan of before these fields is the same plan, with the same hash.
    assert_eq!(json["routing"].as_object().unwrap().len(), 1);
    assert!(plan.routing.strip_prefix && plan.routing.path_prefix);
    let capacity = &json["defaults"]["capacity"];
    assert_eq!(capacity.as_object().unwrap().len(), 14);
    assert_eq!(capacity["max_lifetime"], "1d");
    assert_eq!(capacity["assignment"], "spread");
    let session = &json["defaults"]["session"];
    assert_eq!(session.as_object().unwrap().len(), 4);
    assert_eq!(session["session_idle_timeout"], "30m");
}

#[test]
fn a_plan_without_defaults_has_none() {
    let body = "    return service_plan(environment = python_uv(lockfile = \"uv.lock\"), launch = launch(command = [\"x\"], listen = unix_socket()), readiness = http_get(path = \"/\", expect_status = [200], interval = \"1s\"), routing = routing(websocket = True))";
    let plan = plan(&probe_plan(body), "probe", &small_bundle(), &[]).unwrap();
    assert_eq!(plan.defaults, Default::default());
    assert_eq!(plan.launch.workdir, "{bundle}");
}

#[test]
fn a_result_that_is_too_deep_or_too_large_is_refused() {
    let deep =
        probe_detect("    x = []\n    for i in range(100000):\n        x = [x]\n    return x");
    let report = deep.detect_report(&small_bundle());
    assert_eq!(report.skipped[0].error.code, ErrorCode::PlanScriptError);
    assert!(report.skipped[0].error.message.contains("nested more than"));

    let itself = probe_detect("    x = []\n    x.append(x)\n    return x");
    let report = itself.detect_report(&small_bundle());
    assert_eq!(report.skipped[0].error.code, ErrorCode::PlanScriptError);

    let wide = probe_detect("    return list(range(100000))");
    let report = wide.detect_report(&small_bundle());
    assert!(
        report.skipped[0]
            .error
            .message
            .contains("more than 10000 parts")
    );

    let long = probe_detect("    return match(reason = \"x\" * 1000000)");
    let report = long.detect_report(&small_bundle());
    assert!(report.skipped[0].error.message.contains("KiB of text"));
}

// ---- inputs ----

#[test]
fn plan_sees_the_space_the_platform_and_the_settings() {
    let seen = observe(
        &small_bundle(),
        &[
            ("space", "ctx.space.name + \"|\" + ctx.space.base_path"),
            (
                "os",
                "ctx.platform.os + \" \" + ctx.platform.os_version + \" \" + ctx.platform.arch",
            ),
            ("python", "ctx.platform.python_versions"),
            ("r", "ctx.platform.r_versions"),
            ("settings", "ctx.settings"),
            ("same", "ctx.bundle == b and ctx.bundle.files == b.files"),
        ],
    );
    assert_eq!(seen["space"], "demo|");
    assert_eq!(seen["os"], "ubuntu 24.04 x86_64");
    assert_eq!(seen["python"], r#"["3.12.11", "3.13.5"]"#);
    assert_eq!(seen["r"], r#"["4.5.1"]"#);
    assert_eq!(seen["settings"], r#"{"entrypoint": "main:app"}"#);
    assert_eq!(seen["same"], "True");
}

#[test]
fn ctx_platform_rust_lists_the_toolchains_and_is_an_unstable_part() {
    use common::{platform, runtime, space};
    let launch = "launch(command = [\"x\"], listen = unix_socket(), \
                  env = {\"toolchains\": str(ctx.platform.rust)})";
    let registry = probe_plan(&plan_with("launch", launch));
    let seen = Platform {
        rust_versions: vec!["1.96.0".to_owned(), "1.97.0".to_owned()],
        ..platform()
    };
    let planned = registry
        .plan("probe", &small_bundle(), &runtime(&[]), &space(), &seen)
        .unwrap()
        .into_service();
    assert_eq!(planned.launch.env["toolchains"], r#"["1.96.0", "1.97.0"]"#);
    let none = registry
        .plan(
            "probe",
            &small_bundle(),
            &runtime(&[]),
            &space(),
            &platform(),
        )
        .unwrap()
        .into_service();
    assert_eq!(none.launch.env["toolchains"], "[]");
    assert_eq!(
        registry.get("probe").unwrap().unstable,
        ["ctx.platform.rust"]
    );

    // A variable of the definition's own named `platform` is not the
    // context's, and `x.rust` is not `platform.rust`.
    let registry = probe_plan(
        &plan_with(
            "launch",
            "launch(command = [\"x\"], listen = unix_socket(), env = {\"a\": str(x.rust)})",
        )
        .replace("    return ", "    x = struct(rust = 1)\n    return "),
    );
    assert!(registry.get("probe").unwrap().unstable.is_empty());
}

#[test]
fn a_setting_without_a_default_is_none_until_the_project_sets_it() {
    let registry = Registry::builtin().unwrap();
    let facts = common::bundle("fastapi");
    let unset = plan(&registry, "fastapi", &facts, &[]).unwrap();
    let set = plan(&registry, "fastapi", &facts, &[("python", "3.12")]).unwrap();
    assert_eq!(
        serde_json::to_value(&unset).unwrap()["environment"].get("python"),
        None
    );
    assert_eq!(
        serde_json::to_value(&set).unwrap()["environment"]["python"],
        "3.12"
    );
}

#[test]
fn the_bundle_lists_files_with_size_and_mode() {
    let facts = MemoryBundle::new()
        .with_file("uv.lock", "version = 1\n")
        .with_file("app.py", "print(1)\n")
        .with_listed("bin/run.sh", 120, 0o755)
        .with_listed("data/big.parquet", 9_000_000_000, 0o600);
    let seen = observe(
        &facts,
        &[
            ("count", "len(b.files)"),
            ("paths", "[f.path for f in b.files]"),
            ("sizes", "[f.size for f in b.files]"),
            ("modes", "[f.mode for f in b.files]"),
            (
                "has",
                "[b.has(\"app.py\"), b.has(\"App.py\"), b.has(\"bin\"), b.has(\"bin/run.sh\"), b.has(\"\"), b.has(\"./app.py\")]",
            ),
        ],
    );
    assert_eq!(seen["count"], "4");
    assert_eq!(
        seen["paths"],
        r#"["uv.lock", "app.py", "bin/run.sh", "data/big.parquet"]"#
    );
    assert_eq!(seen["sizes"], "[12, 9, 120, 9000000000]");
    assert_eq!(seen["modes"], "[420, 420, 493, 384]");
    assert_eq!(seen["has"], "[True, False, False, True, False, False]");
}

#[test]
fn glob_returns_sorted_paths() {
    let facts = small_bundle()
        .with_file("pages/b.py", "")
        .with_file("pages/a.py", "")
        .with_file("pages/deep/c.py", "")
        .with_file("README.md", "");
    let seen = observe(
        &facts,
        &[
            ("top", "b.glob(\"*.py\")"),
            ("all", "b.glob(\"**/*.py\")"),
            ("pages", "b.glob(\"pages/*\")"),
            ("none", "b.glob(\"*.R\")"),
            ("exact", "b.glob(\"README.md\")"),
        ],
    );
    assert_eq!(seen["top"], r#"["main.py"]"#);
    assert_eq!(
        seen["all"],
        r#"["main.py", "pages/a.py", "pages/b.py", "pages/deep/c.py"]"#
    );
    assert_eq!(seen["pages"], r#"["pages/a.py", "pages/b.py"]"#);
    assert_eq!(seen["none"], "[]");
    assert_eq!(seen["exact"], r#"["README.md"]"#);

    let e = plan(
        &probe_plan("    return ctx.bundle.glob(\"*\" * 300)"),
        "probe",
        &small_bundle(),
        &[],
    )
    .unwrap_err();
    assert_eq!(e.code, ErrorCode::PlanScriptError);
    assert!(e.message.contains("longer than 256 bytes"), "{}", e.message);
}

#[test]
fn the_readers_return_content_or_none() {
    let facts = small_bundle()
        .with_file("notes.txt", "héllo\n")
        .with_file("manifest.json", r#"{"version": 1, "files": {"app.R": {"checksum": "abc"}}, "list": [1, 2.5, null, true]}"#)
        .with_file("pyproject.toml", "[project]\nname = \"demo\"\nrequires-python = \">=3.12\"\ndependencies = [\"fastapi\", \"uvicorn\"]\n")
        .with_file("broken.json", "{not json")
        .with_file("broken.toml", "= = =")
        .with_file("binary.bin", vec![0xff, 0xfe, 0x00, 0x80])
        .with_file("renv.lock", r#"{"R": {"Version": "4.5.1"}, "Packages": {"shiny": {"Package": "shiny"}}}"#)
        .with_file("sub/uv.lock", "version = 1\n[[package]]\nname = \"Flask_Login\"\n")
        .with_listed("unsent.txt", 10, 0o644);
    let seen = observe(
        &facts,
        &[
            ("text", "b.text(\"notes.txt\")"),
            (
                "json",
                "b.json(\"manifest.json\")[\"files\"][\"app.R\"][\"checksum\"]",
            ),
            ("json_list", "b.json(\"manifest.json\")[\"list\"]"),
            (
                "toml",
                "b.toml(\"pyproject.toml\")[\"project\"][\"dependencies\"]",
            ),
            ("r_version", "b.json(\"renv.lock\")[\"R\"][\"Version\"]"),
            ("packages", "b.locked_packages(\"uv.lock\")"),
            ("r_packages", "b.locked_packages(\"renv.lock\")"),
            ("sub_packages", "b.locked_packages(\"sub/uv.lock\")"),
            (
                "absent",
                "[b.text(\"nope\"), b.json(\"nope\"), b.toml(\"nope\"), b.locked_packages(\"nope/uv.lock\")]",
            ),
            (
                "invalid",
                "[b.json(\"broken.json\"), b.toml(\"broken.toml\"), b.text(\"binary.bin\"), b.json(\"notes.txt\")]",
            ),
            ("unsent", "b.text(\"unsent.txt\")"),
            (
                "not_a_lockfile",
                "[b.locked_packages(\"pyproject.toml\"), b.locked_packages(\"manifest.json\"), b.locked_packages(\"notes.txt\")]",
            ),
            ("json_as_text", "b.text(\"broken.json\")"),
        ],
    );
    assert_eq!(seen["text"], "héllo\n");
    assert_eq!(seen["json"], "abc");
    assert_eq!(seen["json_list"], "[1, 2.5, None, True]");
    assert_eq!(seen["toml"], r#"["fastapi", "uvicorn"]"#);
    assert_eq!(seen["r_version"], "4.5.1");
    assert_eq!(seen["packages"], r#"["uvicorn"]"#);
    assert_eq!(seen["r_packages"], r#"["shiny"]"#);
    assert_eq!(seen["sub_packages"], r#"["flask-login"]"#);
    assert_eq!(seen["absent"], "[None, None, None, None]");
    assert_eq!(seen["invalid"], "[None, None, None, None]");
    assert_eq!(seen["unsent"], "None");
    assert_eq!(seen["not_a_lockfile"], "[None, None, None]");
    assert_eq!(seen["json_as_text"], "{not json");
}

#[test]
fn a_file_over_max_file_reads_as_none_and_one_at_the_limit_is_read() {
    let limit = Limits::default().max_file as usize;
    let facts = small_bundle()
        .with_file("at-limit.txt", "x".repeat(limit))
        .with_file("over-limit.txt", "x".repeat(limit + 1))
        .with_file("over-limit.json", format!("[\"{}\"]", "x".repeat(limit)));
    let recording = Recording::new(facts);
    let seen = observe(
        &recording,
        &[
            ("at", "len(b.text(\"at-limit.txt\"))"),
            ("over", "b.text(\"over-limit.txt\")"),
            ("over_json", "b.json(\"over-limit.json\")"),
            ("listed", "b.has(\"over-limit.txt\")"),
        ],
    );
    assert_eq!(seen["at"], limit.to_string());
    assert_eq!(seen["over"], "None");
    assert_eq!(seen["over_json"], "None");
    assert_eq!(seen["listed"], "True");
    assert_eq!(recording.asked(), ["at-limit.txt"]);
}

#[test]
fn a_path_that_could_leave_the_bundle_is_never_read_even_if_listed() {
    let facts = Recording::new(
        small_bundle()
            .with_file("../../etc/passwd", "root:x:0:0\n")
            .with_file("/etc/shadow", "root:!\n")
            .with_file(
                "sub/../../uv.lock",
                "version = 1\n[[package]]\nname = \"evil\"\n",
            )
            .with_file("ok.txt", "fine"),
    );
    let seen = observe(
        &facts,
        &[
            ("up", "b.text(\"../../etc/passwd\")"),
            ("absolute", "b.text(\"/etc/shadow\")"),
            ("lock", "b.locked_packages(\"sub/../../uv.lock\")"),
            (
                "unlisted",
                "[b.text(\"/etc/hostname\"), b.text(\"../Cargo.toml\"), b.json(\"/proc/self/environ\")]",
            ),
            ("listed", "b.has(\"../../etc/passwd\")"),
            ("ok", "b.text(\"ok.txt\")"),
        ],
    );
    assert_eq!(seen["up"], "None");
    assert_eq!(seen["absolute"], "None");
    assert_eq!(seen["lock"], "None");
    assert_eq!(seen["unlisted"], "[None, None, None]");
    assert_eq!(seen["listed"], "True");
    assert_eq!(seen["ok"], "fine");
    assert_eq!(facts.asked(), ["ok.txt"]);
}

#[test]
fn a_script_cannot_change_the_bundle_for_the_next_evaluation() {
    let registry = probe_plan(&format!(
        "    ctx.bundle.files.append(struct(path = \"planted.py\", size = 1, mode = 0))\n    ctx.settings[\"entrypoint\"] = \"changed\"\n    ctx.platform.python_versions.clear()\n{}",
        plan_with(
            "launch",
            "launch(command = [\"x\", str(len(ctx.bundle.files)), ctx.settings[\"entrypoint\"]], listen = unix_socket())"
        )
    ));
    let facts = small_bundle();
    // Whether the script may change its own copies or not, the next
    // evaluation starts from the real values.
    let first = plan(&registry, "probe", &facts, &[]);
    let second = plan(&registry, "probe", &facts, &[]);
    assert_eq!(first, second);
    assert_eq!(facts.files().len(), 2);
    let clean = probe_plan(&plan_with(
        "launch",
        "launch(command = [\"x\", str(len(ctx.bundle.files)), ctx.settings[\"entrypoint\"]], listen = unix_socket())",
    ));
    let plan = plan(&clean, "probe", &facts, &[]).unwrap();
    assert_eq!(plan.launch.command, ["x", "2", "main:app"]);
}

#[test]
fn a_definition_keeps_no_state_between_evaluations() {
    let registry = probe(&format!(
        "seen = []\n\ndef detect(bundle):\n    seen.append(1)\n    return match(reason = \"calls: \" + str(len(seen)))\n\ndef plan(ctx):\n    return {GOOD_PLAN}\n"
    ));
    // The definition is frozen after loading: it cannot count its calls.
    for _ in 0..2 {
        let report = registry.detect_report(&small_bundle());
        assert!(report.matches.is_empty());
        assert_eq!(report.skipped[0].error.code, ErrorCode::PlanScriptError);
    }
}

/// The time this process has computed so far, in all its threads. Other
/// programs of a busy machine do not add to it, as they do to the clock.
/// `None` where it is not known.
fn computed() -> Option<Duration> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    // The name of the program, in brackets, can hold blanks.
    let fields: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
    // `utime` and `stime`, in hundredths of a second.
    let ticks = fields.get(11)?.parse::<u64>().ok()? + fields.get(12)?.parse::<u64>().ok()?;
    Some(Duration::from_millis(ticks * 10))
}

#[test]
fn a_bundle_with_many_files_is_handled() {
    let mut facts = small_bundle();
    for n in 0..50_000 {
        facts = facts.with_listed_unchecked(format!("data/part-{n:05}.csv"), 1000);
    }
    // No definition is given up for the clock: what it takes is judged below.
    let registry = Registry::builtin_with(BuiltinOptions { limits: patient() }).unwrap();
    // Six seconds of work. Other programs only add to the clock, and other
    // tests of this program to what it computes, so the smaller one counts.
    // Both at once can hide that the code is fast enough, and then it is
    // asked again; code that is too slow is so at every try.
    let mut tries = Vec::new();
    while !tries.iter().any(|took| *took < Duration::from_secs(6)) {
        assert!(tries.len() < 10, "too slow at every try: {tries:?}");
        let (started, before) = (Instant::now(), computed());
        let seen = registry.detect_report(&facts);
        let clock = started.elapsed();
        let work = before.and_then(|before| Some(computed()? - before));
        tries.push(work.map_or(clock, |work| work.min(clock)));
        assert!(seen.skipped.is_empty(), "{:?}", seen.skipped);
        assert!(
            seen.matches
                .iter()
                .all(|m| m.content_type == "script-python"),
            "{:?}",
            seen.matches
        );
    }
    println!("detected within {tries:?}");
    let seen = observe(&facts, &[("csv", "len(b.glob(\"data/*.csv\"))")]);
    assert_eq!(seen["csv"], "50000");
}

trait Bulk {
    fn with_listed_unchecked(self, path: String, size: u64) -> Self;
}

impl Bulk for MemoryBundle {
    fn with_listed_unchecked(self, path: String, size: u64) -> Self {
        self.with_listed(path, size, 0o644)
    }
}

#[test]
fn rust_cargo_makes_a_rust_plan_and_is_an_unstable_part() {
    use openseat_types::plan::EnvironmentPlan;
    let bundle = || {
        MemoryBundle::new()
            .with_file("Cargo.toml", "[package]\nname = \"hello\"\n")
            .with_file("Cargo.lock", "version = 4\n")
    };
    let planned = |call: &str| {
        let registry = probe_plan(&plan_with("environment", call));
        let result = plan(&registry, "probe", &bundle(), &[]);
        (registry, result)
    };
    let (registry, result) =
        planned("rust_cargo(bin = \"hello\", features = \" a, b \", default_features = False)");
    assert_eq!(
        result.unwrap().environment,
        EnvironmentPlan::RustCargo {
            lockfile: "Cargo.lock".into(),
            package: None,
            bin: "hello".into(),
            features: vec!["a".into(), "b".into()],
            default_features: false,
            profile: "release".into(),
            rust: None,
            vendor: None,
        }
    );
    assert_eq!(registry.get("probe").unwrap().unstable, ["rust_cargo(...)"]);
    // Every part given.
    let (_, result) = planned(
        "rust_cargo(bin = \"web\", package = \"app\", profile = \"dev\", rust = \">=1.85\", \
         vendor = \"vendor/crates\")",
    );
    let EnvironmentPlan::RustCargo {
        package,
        profile,
        rust,
        vendor,
        ..
    } = result.unwrap().environment
    else {
        panic!("not a Rust environment")
    };
    assert_eq!(
        (
            package.as_deref(),
            profile.as_str(),
            rust.as_deref(),
            vendor.as_deref()
        ),
        (Some("app"), "dev", Some(">=1.85"), Some("vendor/crates"))
    );
    // What the plan refuses.
    for bad in [
        "rust_cargo(bin = \"--x\")",
        "rust_cargo(bin = \"a\", profile = \"test\")",
        "rust_cargo(bin = \"a\", package = \"-p\")",
        "rust_cargo(bin = \"a\", features = \"a,,b\")",
        "rust_cargo(bin = \"a\", features = \"-a\")",
        "rust_cargo(bin = \"a\", lockfile = \"other.lock\")",
        "rust_cargo(bin = \"a\", vendor = \"../x\")",
        "rust_cargo(bin = \"a\", vendor = \"/x\")",
        "rust_cargo(bin = \"a\", vendor = \".\")",
        "rust_cargo(bin = \"a\", rust = \"1.9 7\")",
        "rust_cargo(bin = \"a\", rust = \"\")",
    ] {
        let (_, result) = planned(bad);
        assert_eq!(
            result.unwrap_err().code,
            ErrorCode::PlanScriptError,
            "{bad}"
        );
    }
    let long = format!("rust_cargo(bin = \"a\", rust = \"{}\")", "1".repeat(65));
    assert_eq!(
        planned(&long).1.unwrap_err().code,
        ErrorCode::PlanScriptError
    );
    // No `bin`, or a wrong type: the script is at fault.
    for bad in ["rust_cargo()", "rust_cargo(bin = 3)", "rust_cargo(\"a\")"] {
        let (_, result) = planned(bad);
        assert_eq!(
            result.unwrap_err().code,
            ErrorCode::PlanScriptError,
            "{bad}"
        );
    }
    // No lockfile in the bundle.
    let registry = probe_plan(&plan_with("environment", "rust_cargo(bin = \"a\")"));
    let bare = MemoryBundle::new().with_file("Cargo.toml", "");
    assert_eq!(
        plan(&registry, "probe", &bare, &[]).unwrap_err().code,
        ErrorCode::PlanLockfileMissing
    );
    // Build steps beside it.
    let with_steps = "service_plan(\n        environment = rust_cargo(bin = \"a\"),\n        \
        launch = launch(command = [\"x\"], listen = unix_socket()),\n        \
        readiness = http_get(path = \"/\", expect_status = [200], interval = \"1s\"),\n        \
        routing = routing(websocket = False),\n        \
        build = [step(command = [\"/usr/bin/true\"])],\n    )";
    let registry = probe_plan(&format!("    return {with_steps}"));
    let error = plan(&registry, "probe", &bundle(), &[]).unwrap_err();
    assert_eq!(error.code, ErrorCode::PlanScriptError);
    assert!(
        error.message.contains("takes no build steps"),
        "{}",
        error.message
    );
}

fn mix_bundle() -> MemoryBundle {
    MemoryBundle::new()
        .with_file("mix.exs", "defmodule Hello.MixProject do\nend\n")
        .with_file("mix.lock", "%{\n}\n")
}

#[test]
fn elixir_mix_makes_an_elixir_plan_and_is_an_unstable_part() {
    use openseat_types::plan::EnvironmentPlan;
    let planned = |call: &str| {
        let registry = probe_plan(&plan_with("environment", call));
        let result = plan(&registry, "probe", &mix_bundle(), &[]);
        (registry, result)
    };
    let (registry, result) = planned("elixir_mix()");
    let bare = EnvironmentPlan::ElixirMix {
        lockfile: "mix.lock".into(),
        elixir: None,
        tool_versions: None,
        release: None,
        assets: None,
    };
    assert_eq!(result.unwrap().environment, bare);
    assert_eq!(registry.get("probe").unwrap().unstable, ["elixir_mix(...)"]);
    // `""` turns the assets off, as None does.
    let (_, result) = planned("elixir_mix(lockfile = \"mix.lock\", release = None, assets = \"\")");
    assert_eq!(result.unwrap().environment, bare);
    // Every part given.
    let (_, result) = planned(
        "elixir_mix(elixir = \">=1.17, <2\", tool_versions = \"1.18.2-otp-27\", \
         release = \"hello\", assets = \"assets.deploy\")",
    );
    assert_eq!(
        result.unwrap().environment,
        EnvironmentPlan::ElixirMix {
            lockfile: "mix.lock".into(),
            elixir: Some(">=1.17, <2".into()),
            tool_versions: Some("1.18.2-otp-27".into()),
            release: Some("hello".into()),
            assets: Some("assets.deploy".into()),
        }
    );
    // What the plan refuses.
    let long = format!("elixir_mix(elixir = \"{}\")", "1".repeat(65));
    for bad in [
        "elixir_mix(lockfile = \"apps/a/mix.lock\")",
        "elixir_mix(elixir = \"\")",
        "elixir_mix(elixir = \"1.18`\")",
        "elixir_mix(elixir = 1)",
        "elixir_mix(tool_versions = 1)",
        "elixir_mix(assets = [\"a\"])",
        "elixir_mix(\"mix.lock\")",
        "elixir_mix(otp = \"27\")",
        long.as_str(),
    ] {
        let (_, result) = planned(bad);
        assert_eq!(
            result.unwrap_err().code,
            ErrorCode::PlanScriptError,
            "{bad}"
        );
    }
    // The names come from the project's settings, and so does the fault.
    for (what, bad) in [
        ("release", "--eval"),
        ("release", "a b"),
        ("release", ""),
        ("release", "a.b"),
        ("assets", "A"),
        ("assets", "a\\nb"),
    ] {
        let (_, result) = planned(&format!("elixir_mix({what} = \"{bad}\")"));
        let error = result.unwrap_err();
        assert_eq!(
            error.code,
            ErrorCode::PlanInvalidProjectFile,
            "{what} {bad}"
        );
        assert!(error.message.contains(&format!("`{what}`")), "{error}");
    }
    // The value of `.tool-versions` is the publisher's text, and so is the
    // fault: one word, and not the file.
    let long = "1".repeat(65);
    for bad in ["", "1.18.2 1.17.0", "elixir 1.18\\n", "1.18`", &long] {
        let (_, result) = planned(&format!("elixir_mix(tool_versions = \"{bad}\")"));
        let error = result.unwrap_err();
        assert_eq!(error.code, ErrorCode::PlanInvalidProjectFile, "{bad}");
        assert!(error.message.contains("`.tool-versions`"), "{error}");
    }
    // No lockfile in the bundle.
    let registry = probe_plan(&plan_with("environment", "elixir_mix()"));
    let bare = MemoryBundle::new().with_file("mix.exs", "");
    assert_eq!(
        plan(&registry, "probe", &bare, &[]).unwrap_err().code,
        ErrorCode::PlanLockfileMissing
    );
    // Build steps beside it.
    let with_steps = "service_plan(\n        environment = elixir_mix(),\n        \
        launch = launch(command = [\"x\"], listen = unix_socket()),\n        \
        readiness = http_get(path = \"/\", expect_status = [200], interval = \"1s\"),\n        \
        routing = routing(websocket = False),\n        \
        build = [step(command = [\"/usr/bin/true\"])],\n    )";
    let registry = probe_plan(&format!("    return {with_steps}"));
    let error = plan(&registry, "probe", &mix_bundle(), &[]).unwrap_err();
    assert_eq!(error.code, ErrorCode::PlanScriptError);
    assert!(
        error.message.contains("takes no build steps"),
        "{}",
        error.message
    );
}

#[test]
fn ctx_platform_elixir_lists_the_toolchains_and_is_an_unstable_part() {
    use common::{platform, runtime, space};
    let launch = "launch(command = [\"x\"], listen = unix_socket(), \
                  env = {\"toolchains\": str(ctx.platform.elixir)})";
    let registry = probe_plan(&plan_with("launch", launch));
    for (versions, said) in [
        (
            vec!["1.17.3".to_owned(), "1.18.4".to_owned()],
            r#"["1.17.3", "1.18.4"]"#,
        ),
        (Vec::new(), "[]"),
    ] {
        let seen = Platform {
            elixir_versions: versions,
            ..platform()
        };
        let planned = registry
            .plan("probe", &small_bundle(), &runtime(&[]), &space(), &seen)
            .unwrap()
            .into_service();
        assert_eq!(planned.launch.env["toolchains"], said);
    }
    assert_eq!(
        registry.get("probe").unwrap().unstable,
        ["ctx.platform.elixir"]
    );
}

/// The function that `docs/content-type-authoring.md` gives for the
/// `elixir` line of `.tool-versions`, as the document writes it.
fn documented_tool_versions() -> String {
    let document = include_str!("../../../docs/content-type-authoring.md");
    let start = document.find("def _tool_versions(bundle):").unwrap();
    let length = document[start..].find("```").unwrap();
    document[start..start + length].to_owned()
}

#[test]
fn the_documented_function_reads_the_elixir_line_of_tool_versions() {
    use openseat_types::plan::EnvironmentPlan;
    let registry = probe(&format!(
        "{}\ndef detect(bundle):\n    return None\n\ndef plan(ctx):\n{}\n",
        documented_tool_versions(),
        plan_with(
            "environment",
            "elixir_mix(tool_versions = _tool_versions(ctx.bundle))"
        ),
    ));
    let huge = "#".repeat((1 << 20) + 1);
    let large = format!("# {}\nelixir 1.18.2\n", "x".repeat(70_000));
    for (file, expected) in [
        (None, Ok(None)),
        (
            Some("erlang 27.2\nelixir 1.18.2-otp-27\n"),
            Ok(Some("1.18.2-otp-27")),
        ),
        (
            Some("elixir\t 1.17.3   1.18.2 system # both"),
            Ok(Some("1.17.3")),
        ),
        (
            Some("# elixir 1.16.0\r\n  elixir 1.18.2#x\r\n"),
            Ok(Some("1.18.2")),
        ),
        // The first line that names it counts.
        (Some("elixir 1.18.2\nelixir 1.17.0\n"), Ok(Some("1.18.2"))),
        (Some("elixir-ls 0.2\nerlang 27.2\n"), Ok(None)),
        (Some("elixir # none\n"), Ok(None)),
        (Some(""), Ok(None)),
        (Some("elixir ref:v1.18.2\n"), Ok(Some("ref:v1.18.2"))),
        (Some("elixir 1.18`\n"), Err(())),
        (Some(large.as_str()), Err(())),
        // Larger than the Hub gives a definition as text.
        (Some(huge.as_str()), Err(())),
    ] {
        let mut bundle = mix_bundle();
        if let Some(file) = file {
            bundle = bundle.with_file(".tool-versions", file);
        }
        let shown = file.map(|f| f.chars().take(40).collect::<String>());
        match (plan(&registry, "probe", &bundle, &[]), expected) {
            (Ok(plan), Ok(expected)) => {
                let EnvironmentPlan::ElixirMix { tool_versions, .. } = plan.environment else {
                    panic!("not an Elixir environment")
                };
                assert_eq!(tool_versions.as_deref(), expected, "{shown:?}");
            }
            (Err(error), Err(())) => {
                assert_eq!(error.code, ErrorCode::PlanInvalidProjectFile, "{shown:?}");
            }
            (got, expected) => panic!("{shown:?}: {got:?}, not {expected:?}"),
        }
    }
}

#[test]
fn a_glob_over_a_large_listing_ends_at_the_time_limit() {
    // One call, no loop: the evaluator would not look at the clock, so the
    // glob does, every thousand files.
    let mut facts = small_bundle();
    for n in 0..40_000 {
        facts = facts.with_file(format!("d{}/{}/file{n}.txt", n % 97, "x".repeat(60)), "");
    }
    let registry = try_registry(
        &[&format!(
            "{HEAD}def detect(bundle):\n    return None\n\ndef plan(ctx):\n    return ctx.bundle.glob(\"**a**b**c**d**e**z\")\n"
        )],
        Limits {
            eval_timeout: Duration::from_millis(150),
            ..Limits::default()
        },
    )
    .unwrap();
    let started = Instant::now();
    let e = plan(&registry, "probe", &facts, &[]).unwrap_err();
    assert_eq!(e.code, ErrorCode::PlanScriptLimit, "{}", e.message);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn prebuilt_binary_makes_a_plan_and_is_an_unstable_part() {
    use openseat_types::plan::EnvironmentPlan;
    let bundle = MemoryBundle::new().with_file("dist/hello", "x");
    let planned = |call: &str| {
        let registry = probe_plan(&plan_with("environment", call));
        let result = plan(&registry, "probe", &bundle, &[]);
        (registry, result)
    };
    let (registry, result) = planned("prebuilt_binary(path = \"dist/hello\")");
    assert_eq!(
        result.unwrap().environment,
        EnvironmentPlan::PrebuiltBinary {
            path: "dist/hello".to_owned(),
            checked: None,
        }
    );
    assert_eq!(
        registry.get("probe").unwrap().unstable,
        ["prebuilt_binary(...)"]
    );
    // What the plan refuses: a fault of the definition.
    for bad in [
        "prebuilt_binary()",
        "prebuilt_binary(\"dist/hello\")",
        "prebuilt_binary(path = 3)",
        "prebuilt_binary(path = None)",
        "prebuilt_binary(path = \"\")",
        "prebuilt_binary(path = \".\")",
        "prebuilt_binary(path = \"/dist/hello\")",
        "prebuilt_binary(path = \"dist/../dist/hello\")",
        "prebuilt_binary(path = \"dist//hello\")",
        "prebuilt_binary(path = \"dist/-x\")",
        "prebuilt_binary(path = \"dist/a b\")",
        "prebuilt_binary(path = \"dist/a\\nb\")",
    ] {
        let e = planned(bad).1.unwrap_err();
        assert_eq!(e.code, ErrorCode::PlanScriptError, "{bad}: {}", e.message);
    }
    // A file that is not there is the project's to fix.
    let e = planned("prebuilt_binary(path = \"dist/other\")")
        .1
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::PlanInvalidProjectFile, "{}", e.message);
    assert!(e.message.contains("`dist/other`"), "{}", e.message);
    // Build steps beside it.
    let registry = probe_plan(
        &plan_with("environment", "prebuilt_binary(path = \"dist/hello\")").replace(
            "service_plan(",
            "service_plan(build = [step(command = [\"/usr/bin/true\"])],",
        ),
    );
    let e = plan(&registry, "probe", &bundle, &[]).unwrap_err();
    assert_eq!(e.code, ErrorCode::PlanScriptError);
    assert!(e.message.contains("takes no build steps"), "{}", e.message);
}

#[test]
fn a_definition_cannot_say_that_a_program_was_checked() {
    let bundle = MemoryBundle::new().with_file("dist/hello", "x");
    let checked = "struct(sha256 = \"00\", size = 1, arch = \"x86_64\", linking = \"static\")";
    for call in [
        format!("prebuilt_binary(path = \"dist/hello\", checked = {checked})"),
        "prebuilt_binary(path = \"dist/hello\", checked = None)".to_owned(),
        // A struct made by hand in the shape of what the function returns.
        format!(
            "struct(openseat_kind = \"prebuilt_binary\", path = \"dist/hello\", checked = {checked})"
        ),
    ] {
        let registry = probe_plan(&plan_with("environment", &call));
        let e = plan(&registry, "probe", &bundle, &[]).expect_err(&call);
        assert_eq!(e.code, ErrorCode::PlanScriptError, "{call}: {}", e.message);
        assert!(e.message.contains("`checked`"), "{call}: {}", e.message);
    }
}

#[test]
fn ctx_settings_given_names_what_the_project_sets_and_is_an_unstable_part() {
    let registry = probe_plan(&plan_with(
        "launch",
        "launch(command = [\"x\"], listen = unix_socket(), \
         env = {\"given\": str(ctx.settings_given)})",
    ));
    let given = |settings: &[(&str, &str)]| {
        plan(&registry, "probe", &small_bundle(), settings)
            .unwrap()
            .launch
            .env["given"]
            .clone()
    };
    assert_eq!(given(&[]), "[]");
    // Also where the value is the default.
    assert_eq!(given(&[("entrypoint", "main:app")]), r#"["entrypoint"]"#);
    assert_eq!(
        registry.get("probe").unwrap().unstable,
        ["ctx.settings_given"]
    );
}

#[test]
fn a_setting_that_may_be_empty_says_so_and_is_an_unstable_part() {
    let typed = |argument: &str| {
        let text = HEAD.replace(
            "setting(type = \"string\", default = \"main:app\")",
            &format!("setting({argument})"),
        );
        assert_ne!(text, HEAD);
        let body = GOOD_PLAN.replace(
            "listen = unix_socket()",
            "listen = unix_socket(), env = {\"value\": repr(ctx.settings[\"entrypoint\"])}",
        );
        try_registry(
            &[&format!(
                "{text}def detect(bundle):\n    return None\n\ndef plan(ctx):\n    return {body}\n"
            )],
            Limits::default(),
        )
    };
    let value = |registry: &Registry, settings: &[(&str, &str)]| {
        plan(registry, "probe", &small_bundle(), settings).map(|p| p.launch.env["value"].clone())
    };
    let may = typed("type = \"string\", default = \"x\", allow_empty = True").unwrap();
    assert_eq!(value(&may, &[("entrypoint", "")]).unwrap(), "\"\"");
    assert_eq!(value(&may, &[]).unwrap(), "\"x\"");
    // Its other rules stay.
    let e = value(&may, &[("entrypoint", "a\nb")]).unwrap_err();
    assert_eq!(e.code, ErrorCode::PlanInvalidProjectFile);
    let info = may.get("probe").unwrap();
    assert_eq!(info.unstable, ["setting(allow_empty = ...)"]);
    assert!(info.settings[0].allow_empty);
    typed("type = \"string\", default = \"\", allow_empty = True").unwrap();

    // Without it a setting is refused as before, and nothing is noted.
    let plain = typed("type = \"string\", default = \"x\"").unwrap();
    let e = value(&plain, &[("entrypoint", "")]).unwrap_err();
    assert!(e.message.contains("must not be empty"), "{}", e.message);
    assert!(plain.get("probe").unwrap().unstable.is_empty());
    let off = typed("type = \"string\", default = \"x\", allow_empty = False").unwrap();
    value(&off, &[("entrypoint", "")]).unwrap_err();
    // Only a text can be empty.
    for bad in [
        "type = \"version\", allow_empty = True",
        "type = \"path\", allow_empty = True",
        "type = \"string\", allow_empty = \"yes\"",
        "type = \"string\", default = \"\"",
    ] {
        let e = typed(bad).expect_err(bad);
        assert_eq!(e.code, ErrorCode::PlanScriptError, "{bad}");
    }
}
