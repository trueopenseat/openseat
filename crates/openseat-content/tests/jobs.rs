//! The six built-in job types: what each detects and the plan it makes.

mod common;

use common::{all_types, plan_any, platform, runtime, space};
use openseat_content::{DefinitionSource, Limits, MemoryBundle, Platform, Registry};
use openseat_types::ErrorCode;
use openseat_types::plan::{EnvironmentPlan, JobPlan, Placeholders, Tools, VersionPlan, Workdir};
use serde_json::json;
use std::collections::BTreeMap;

const UV_LOCK: &str = r#"version = 1
requires-python = ">=3.12"

[[package]]
name = "ipykernel"
version = "6.29.5"

[[package]]
name = "matplotlib"
version = "3.10.0"
"#;

fn renv_lock(packages: &[&str]) -> String {
    let packages: BTreeMap<&str, serde_json::Value> = packages
        .iter()
        .map(|name| {
            (
                *name,
                json!({"Package": name, "Version": "1.0.0", "Source": "Repository"}),
            )
        })
        .collect();
    json!({"R": {"Version": "4.3.3"}, "Packages": packages}).to_string()
}

fn job(content_type: &str, bundle: &MemoryBundle, settings: &[(&str, &str)]) -> JobPlan {
    let plan = plan_any(&all_types(), content_type, bundle, settings).unwrap();
    // What is stored reads back as the same plan, and as a job's.
    let stored: VersionPlan = serde_json::from_value(serde_json::to_value(&plan).unwrap()).unwrap();
    assert_eq!(stored, plan);
    stored.validate().unwrap();
    plan.into_job()
}

fn detected(bundle: &MemoryBundle) -> Vec<String> {
    let report = all_types().detect_report(bundle);
    assert!(report.skipped.is_empty(), "{:?}", report.skipped);
    report.matches.into_iter().map(|m| m.content_type).collect()
}

fn values() -> Placeholders {
    Placeholders {
        socket: None,
        base_path: String::new(),
        env: "/envs/e1".into(),
        bundle: "/bundles/b1".into(),
        space_data: "/spaces/s1/data".into(),
        r: Some("/opt/R/4.3.3/bin".into()),
        output: Some("/runs/r1/output".into()),
        tools: Tools::Listed(BTreeMap::from([
            ("quarto".to_owned(), "/opt/quarto/1.11.9/bin".to_owned()),
            ("pandoc".to_owned(), "/opt/pandoc/3.9/bin".to_owned()),
        ])),
        params: None,
    }
}

fn command(plan: &JobPlan) -> Vec<String> {
    plan.run
        .command
        .iter()
        .map(|part| values().substitute(part).unwrap())
        .collect()
}

#[test]
fn a_python_script_is_detected_and_planned() {
    let bundle = MemoryBundle::new()
        .with_file("main.py", "print('hello')\n")
        .with_file("uv.lock", UV_LOCK);
    assert_eq!(detected(&bundle), ["script-python"]);
    let plan = job("script-python", &bundle, &[]);
    assert_eq!(command(&plan), ["/envs/e1/bin/python", "./main.py"]);
    assert_eq!(
        plan.environment,
        Some(EnvironmentPlan::PythonUv {
            lockfile: "uv.lock".into(),
            python: None
        })
    );
    // A script publishes nothing, works in the read-only bundle and is
    // not run when it is deployed.
    assert_eq!(plan.outputs, None);
    assert_eq!(plan.run.workdir, Workdir::Bundle);
    assert!(!plan.run_on_deploy && !plan.run.loopback);

    let other = bundle.with_file("jobs/nightly.py", "");
    let plan = job(
        "script-python",
        &other,
        &[("entrypoint", "jobs/nightly.py")],
    );
    assert_eq!(command(&plan)[1], "./jobs/nightly.py");
    let e = plan_any(
        &all_types(),
        "script-python",
        &other,
        &[("entrypoint", "missing.py")],
    )
    .unwrap_err();
    assert_eq!(e.code, ErrorCode::PlanInvalidProjectFile);
    assert!(e.message.contains("missing.py"), "{}", e.message);
    let e = plan_any(
        &all_types(),
        "script-python",
        &MemoryBundle::new().with_file("main.py", ""),
        &[],
    )
    .unwrap_err();
    assert_eq!(e.code, ErrorCode::PlanLockfileMissing);
}

#[test]
fn an_r_script_is_detected_and_planned() {
    let bundle = MemoryBundle::new()
        .with_file("main.R", "cat('hello\\n')\n")
        .with_file("renv.lock", renv_lock(&["jsonlite"]));
    assert_eq!(detected(&bundle), ["script-r"]);
    let plan = job("script-r", &bundle, &[]);
    assert_eq!(
        command(&plan),
        ["/opt/R/4.3.3/bin/Rscript", "--vanilla", "./main.R"]
    );
    assert!(matches!(
        plan.environment,
        Some(EnvironmentPlan::RRenv { .. })
    ));
    assert_eq!(plan.outputs, None);
}

#[test]
fn a_shell_script_has_no_environment() {
    let bundle = MemoryBundle::new().with_file("main.sh", "echo hello\n");
    assert_eq!(detected(&bundle), ["script-bash"]);
    let plan = job("script-bash", &bundle, &[]);
    assert_eq!(command(&plan), ["/bin/bash", "./main.sh"]);
    assert_eq!(plan.environment, None);
    // With a lockfile beside it, the script belongs to that project.
    let locked = bundle.with_file("uv.lock", UV_LOCK);
    assert!(!detected(&locked).contains(&"script-bash".to_owned()));
}

#[test]
fn a_quarto_document_with_r_is_rendered_into_the_output_with_a_working_copy() {
    let bundle = MemoryBundle::new()
        .with_file("report.qmd", "---\ntitle: Report\n---\n")
        .with_file("renv.lock", renv_lock(&["knitr", "rmarkdown"]));
    assert_eq!(detected(&bundle), ["quarto"]);
    let plan = job("quarto", &bundle, &[]);
    assert_eq!(
        command(&plan),
        [
            "/opt/quarto/1.11.9/bin/quarto",
            "render",
            "./report.qmd",
            "--output-dir",
            "/runs/r1/output"
        ]
    );
    assert_eq!(plan.run.env["QUARTO_R"], "{r}");
    assert_eq!(plan.run.workdir, Workdir::Copy);
    assert!(plan.run_on_deploy);
    assert!(plan.outputs.is_some());
    // R needs no loopback interface.
    assert!(!plan.run.loopback);
    assert_eq!(plan.tools(), ["quarto"]);

    let without = MemoryBundle::new()
        .with_file("report.qmd", "")
        .with_file("renv.lock", renv_lock(&["knitr"]));
    let e = plan_any(&all_types(), "quarto", &without, &[]).unwrap_err();
    assert_eq!(e.code, ErrorCode::PlanMissingPackage);
    assert!(e.message.contains("rmarkdown"), "{}", e.message);
}

#[test]
fn a_quarto_document_with_python_gets_a_loopback_interface() {
    let bundle = MemoryBundle::new()
        .with_file("report.qmd", "---\njupyter: python3\n---\n")
        .with_file("uv.lock", UV_LOCK);
    assert_eq!(detected(&bundle), ["quarto"]);
    let plan = job("quarto", &bundle, &[]);
    assert!(plan.run.loopback);
    assert_eq!(plan.run.env["QUARTO_PYTHON"], "{env}/bin/python");
    // The stored form: `kind` marks the plan as a job's.
    assert_eq!(
        serde_json::to_value(VersionPlan::Job(plan)).unwrap(),
        json!({
            "kind": "job",
            "plan_version": 1,
            "environment": {"kind": "python_uv", "lockfile": "uv.lock"},
            "run": {
                "command": ["{tool:quarto}/quarto", "render", "./report.qmd",
                            "--output-dir", "{output}"],
                "env": {"QUARTO_PYTHON": "{env}/bin/python"},
                "workdir": "copy",
                "loopback": true
            },
            "outputs": {},
            "run_on_deploy": true,
            "defaults": {"capacity": {}, "launch": {}, "resources": {}, "retention": {},
                         "session": {}}
        })
    );
    let e = plan_any(
        &all_types(),
        "quarto",
        &MemoryBundle::new()
            .with_file("report.qmd", "")
            .with_file("uv.lock", "version = 1\n"),
        &[],
    )
    .unwrap_err();
    assert_eq!(e.code, ErrorCode::PlanMissingPackage);
}

#[test]
fn finished_pages_are_copied_into_the_output_and_served_from_there() {
    let site = MemoryBundle::new()
        .with_file("index.html", "<p>hello</p>\n")
        .with_file("img/a.svg", "<svg/>")
        .with_file("openseat.toml", "");
    assert_eq!(detected(&site), ["static"]);
    let plan = job("static", &site, &[]);
    assert_eq!(
        command(&plan),
        ["/bin/cp", "-R", "-P", "--", "./.", "/runs/r1/output"]
    );
    assert_eq!(plan.environment, None);
    // The bundle is read where it is; the deployment copies, and its
    // output is what the space serves, with the page named as the index.
    assert_eq!(plan.run.workdir, Workdir::Bundle);
    assert!(plan.run_on_deploy && !plan.run.loopback);
    assert_eq!(
        plan.outputs.as_ref().and_then(|o| o.index.as_deref()),
        Some("index.html")
    );
    assert!(plan.build.is_empty());

    // A directory of the bundle, and another page as the index.
    let below = MemoryBundle::new()
        .with_file("site/report.html", "")
        .with_file("site/img/a.svg", "")
        .with_file("notes.txt", "");
    assert!(detected(&below).is_empty());
    let plan = job(
        "static",
        &below,
        &[("directory", "site"), ("index", "report.html")],
    );
    assert_eq!(command(&plan)[4], "site/.");
    assert_eq!(
        plan.outputs.as_ref().and_then(|o| o.index.as_deref()),
        Some("report.html")
    );

    // The page must be there, as a regular file of the bundle.
    for (settings, missing) in [
        (&[][..], "index.html"),
        (&[("directory", "site")][..], "site/index.html"),
        (&[("directory", "img")][..], "img/report.html"),
    ] {
        let mut settings = settings.to_vec();
        if missing.ends_with("report.html") {
            settings.push(("index", "report.html"));
        }
        let e = plan_any(&all_types(), "static", &below, &settings).unwrap_err();
        assert_eq!(e.code, ErrorCode::PlanInvalidProjectFile, "{settings:?}");
        assert!(e.message.contains(missing), "{}", e.message);
    }
    // The index is a name in the directory, not a path.
    let e = plan_any(
        &all_types(),
        "static",
        &below,
        &[("index", "site/report.html")],
    )
    .unwrap_err();
    assert_eq!(e.code, ErrorCode::PlanInvalidProjectFile);
    assert!(e.message.contains("without `/`"), "{}", e.message);
    // Paths that leave the bundle, or could be options or placeholders,
    // are not settings.
    for (name, value) in [
        ("directory", "../etc"),
        ("directory", "/etc"),
        ("directory", "site/../.."),
        ("directory", "{output}"),
        ("index", "../index.html"),
        ("index", "a b.html"),
        ("index", ".."),
    ] {
        let e = plan_any(&all_types(), "static", &site, &[(name, value)]).unwrap_err();
        assert_ne!(
            e.code,
            ErrorCode::PlanScriptError,
            "{name} = {value}: {e:?}"
        );
    }
}

#[test]
fn a_page_beside_code_or_a_lockfile_is_that_project_not_a_static_site() {
    let page = MemoryBundle::new().with_file("index.html", "");
    for lock in [
        "uv.lock",
        "pylock.toml",
        "renv.lock",
        // Code without a lockfile yet: its sources are not a site.
        "requirements.txt",
        "pyproject.toml",
        "main.py",
        "app.py",
        "app.R",
        "plumber.R",
        "DESCRIPTION",
    ] {
        let locked = page.clone().with_file(lock, "");
        assert!(!detected(&locked).contains(&"static".to_owned()), "{lock}");
    }
    // Every other type that fits comes first.
    let script = page.clone().with_file("main.sh", "");
    assert_eq!(detected(&script), ["script-bash", "static"]);
    let quarto = page.with_file("_quarto.yml", "");
    assert_eq!(detected(&quarto), ["quarto", "static"]);
}

#[test]
fn a_quarto_project_and_the_input_setting() {
    // A project is rendered whole.
    let project = MemoryBundle::new()
        .with_file("_quarto.yml", "project:\n  type: website\n")
        .with_file("index.qmd", "")
        .with_file("about.qmd", "");
    assert_eq!(detected(&project), ["quarto"]);
    let plan = job("quarto", &project, &[]);
    assert_eq!(
        plan.run.command,
        ["{tool:quarto}/quarto", "render", "--output-dir", "{output}"]
    );
    // A document without code needs no environment.
    assert_eq!(plan.environment, None);

    // Two documents and no project: the publisher says which.
    let two = MemoryBundle::new()
        .with_file("a.qmd", "")
        .with_file("b.qmd", "");
    let e = plan_any(&all_types(), "quarto", &two, &[]).unwrap_err();
    assert_eq!(e.code, ErrorCode::PlanInvalidProjectFile);
    assert!(e.message.contains("[runtime] input"), "{}", e.message);
    let plan = job("quarto", &two, &[("input", "b.qmd")]);
    assert_eq!(plan.run.command[2], "./b.qmd");
    let e = plan_any(&all_types(), "quarto", &two, &[("input", "c.qmd")]).unwrap_err();
    assert_eq!(e.code, ErrorCode::PlanInvalidProjectFile);

    // R and Python in one space are refused.
    let both = MemoryBundle::new()
        .with_file("report.qmd", "")
        .with_file("renv.lock", renv_lock(&["knitr", "rmarkdown"]))
        .with_file("uv.lock", UV_LOCK);
    let e = plan_any(&all_types(), "quarto", &both, &[]).unwrap_err();
    assert_eq!(e.code, ErrorCode::PlanInvalidProjectFile);
    assert!(e.message.contains("not both"), "{}", e.message);
}

#[test]
fn an_r_markdown_document_is_rendered_by_the_crates_script() {
    let bundle = MemoryBundle::new()
        .with_file("report.Rmd", "---\ntitle: Report\n---\n")
        .with_file("renv.lock", renv_lock(&["rmarkdown", "knitr"]));
    assert_eq!(detected(&bundle), ["rmarkdown"]);
    let plan = job("rmarkdown", &bundle, &[]);
    assert_eq!(
        command(&plan),
        [
            "/opt/R/4.3.3/bin/Rscript".to_owned(),
            "--vanilla".to_owned(),
            format!(
                "/envs/e1/{}/{}",
                openseat_content::ENV_SCRIPT_DIR,
                openseat_content::RENDER_RMD.file_name
            ),
            "./report.Rmd".to_owned(),
            "/runs/r1/output".to_owned(),
        ]
    );
    assert_eq!(plan.run.env["RSTUDIO_PANDOC"], "{tool:pandoc}");
    assert_eq!(plan.tools(), ["pandoc"]);
    assert_eq!(plan.run.workdir, Workdir::Copy);
    assert!(plan.run_on_deploy && plan.outputs.is_some());
    // The script renders in place and copies: `output_dir` would write
    // absolute paths into the page (experiment E14).
    assert!(!openseat_content::RENDER_RMD.text.contains("output_dir ="));
    assert!(
        openseat_content::RENDER_RMD
            .text
            .contains("find_external_resources")
    );

    // With `_quarto.yml` the project is Quarto's.
    let quarto = bundle.clone().with_file("_quarto.yml", "");
    assert_eq!(detected(&quarto), ["quarto"]);
    let e = plan_any(
        &all_types(),
        "rmarkdown",
        &MemoryBundle::new()
            .with_file("report.Rmd", "")
            .with_file("renv.lock", renv_lock(&["knitr"])),
        &[],
    )
    .unwrap_err();
    assert_eq!(e.code, ErrorCode::PlanMissingPackage);
}

#[test]
fn a_type_that_needs_a_tool_the_server_does_not_list_fails_in_the_plan_phase() {
    let registry = all_types();
    let none = Platform {
        tools: Vec::new(),
        ..platform()
    };
    let quarto = MemoryBundle::new().with_file("report.qmd", "");
    let e = registry
        .plan("quarto", &quarto, &runtime(&[]), &space(), &none)
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::PlanToolUnavailable);
    assert!(e.message.contains("`quarto`"), "{}", e.message);
    assert!(e.message.contains("[[tools.installed]]"), "{}", e.message);
    // Quarto alone does not help R Markdown, which needs pandoc.
    let only_quarto = Platform {
        tools: vec!["quarto".to_owned()],
        ..platform()
    };
    let rmd = MemoryBundle::new()
        .with_file("report.Rmd", "")
        .with_file("renv.lock", renv_lock(&["rmarkdown"]));
    let e = registry
        .plan("rmarkdown", &rmd, &runtime(&[]), &space(), &only_quarto)
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::PlanToolUnavailable);
    // A script needs no tool.
    let script = MemoryBundle::new().with_file("main.sh", "");
    registry
        .plan("script-bash", &script, &runtime(&[]), &space(), &none)
        .unwrap();
}

fn probe(plan_body: &str) -> openseat_types::Result<VersionPlan> {
    let text = format!(
        "content_type(name = \"probe\", api_version = 1, definition_version = \"1.0.0\", \
         kind = \"job\")\ndef detect(bundle):\n    return None\ndef plan(ctx):\n{plan_body}\n"
    );
    let registry = Registry::load(
        &[DefinitionSource::new("probe.star", text)],
        Limits::default(),
    )
    .unwrap();
    plan_any(&registry, "probe", &MemoryBundle::new(), &[])
}

#[test]
fn a_definition_sees_the_tools_and_a_malformed_job_plan_is_refused() {
    let good = "job_plan(environment = no_environment(), run = run(command = [\"/bin/true\"]))";
    probe(&format!("    return {good}")).unwrap();
    // `ctx.platform.tools` lists what is installed.
    let plan = probe(
        "    return job_plan(environment = no_environment(), \
         run = run(command = [\"/bin/echo\"] + ctx.platform.tools))",
    )
    .unwrap()
    .into_job();
    assert_eq!(plan.run.command, ["/bin/echo", "quarto", "pandoc"]);

    let cases = [
        // A job type returns a job plan.
        ("service_plan()", "service_plan() needs"),
        ("None", "must return job_plan(...)"),
        (
            "job_plan(run = run(command = [\"x\"]))",
            "needs `environment`",
        ),
        (
            "job_plan(environment = no_environment(), run = launch(command = [\"x\"], listen = unix_socket()))",
            "`run` must be made by run(...)",
        ),
        (
            "job_plan(environment = no_environment(), run = run(command = []))",
            "the run command is empty",
        ),
        (
            "job_plan(environment = no_environment(), run = run(command = [\"x\"], workdir = \"/etc\"))",
            "it must be `bundle` or `copy`",
        ),
        (
            "job_plan(environment = no_environment(), run = run(command = [\"x\"], loopback = \"yes\"))",
            "`loopback` must be True or False",
        ),
        (
            "job_plan(environment = no_environment(), run = run(command = [\"x\"], user = \"root\"))",
            "no argument `user`",
        ),
        // A run has no socket.
        (
            "job_plan(environment = no_environment(), run = run(command = [\"x\", \"{socket}\"]))",
            "{socket}",
        ),
        // `{env}` and `{r}` need an environment.
        (
            "job_plan(environment = no_environment(), run = run(command = [\"{env}/bin/python\"]))",
            "{env}",
        ),
        (
            "job_plan(environment = no_environment(), run = run(command = [\"{r}/Rscript\"]))",
            "{r}",
        ),
        (
            "job_plan(environment = no_environment(), run = run(command = [\"{tool:../x}/q\"]))",
            "tool",
        ),
        // Output that is published at deployment must be declared.
        (
            "job_plan(environment = no_environment(), run = run(command = [\"x\"]), run_on_deploy = True)",
            "run_on_deploy",
        ),
        (
            "job_plan(environment = no_environment(), run = run(command = [\"x\"]), outputs = outputs(index = \"../index.html\"))",
            "index",
        ),
        (
            "job_plan(environment = no_environment(), run = run(command = [\"x\"]), outputs = \"{output}\")",
            "`outputs` must be made by outputs(...)",
        ),
    ];
    for (result, expected) in cases {
        let e = probe(&format!("    return {result}")).unwrap_err();
        assert_eq!(e.code, ErrorCode::PlanScriptError, "{result}");
        assert!(e.message.contains(expected), "{result}: {}", e.message);
    }
}

#[test]
fn a_service_type_cannot_return_a_job_plan() {
    let text = format!(
        "{}def detect(bundle):\n    return None\ndef plan(ctx):\n    return job_plan(environment = no_environment(), run = run(command = [\"x\"]))\n",
        common::HEAD
    );
    let registry = Registry::load(
        &[DefinitionSource::new("probe.star", text)],
        Limits::default(),
    )
    .unwrap();
    let e = plan_any(&registry, "probe", &MemoryBundle::new(), &[]).unwrap_err();
    assert_eq!(e.code, ErrorCode::PlanScriptError);
    assert!(e.message.contains("service_plan"), "{}", e.message);
}

#[test]
fn the_job_types_are_listed_as_jobs_without_a_slot_unit() {
    let registry = all_types();
    for name in [
        "quarto",
        "rmarkdown",
        "script-bash",
        "script-python",
        "script-r",
        "static",
    ] {
        let info = registry.get(name).unwrap();
        assert_eq!(info.kind, "job", "{name}");
        assert_eq!(info.slot_unit, None, "{name}");
        assert!(info.verified);
    }
    let service = registry.get("fastapi").unwrap();
    assert_eq!(service.kind, "service");
    assert!(service.slot_unit.is_some());
}

#[test]
fn a_rust_script_runs_its_program_with_its_parameters() {
    use openseat_content::SpaceInfo;
    use openseat_types::plan::ParamDelivery;
    use openseat_types::project::ProjectFile;
    let bundle = common::bundle("rust-std");
    assert_eq!(detected(&bundle), ["script-rust"]);
    let plan = job("script-rust", &bundle, &[]);
    assert_eq!(command(&plan), ["/envs/e1/bin/hello"]);
    assert!(matches!(
        plan.environment,
        Some(EnvironmentPlan::RustCargo { ref bin, .. }) if bin == "hello"
    ));
    assert_eq!(plan.params, None);
    assert_eq!(plan.outputs, None);
    assert_eq!(plan.run.workdir, Workdir::Bundle);
    assert!(!plan.run_on_deploy && !plan.run.loopback);

    // With a parameter declared, it arrives as a variable, and nothing else changes.
    let text = "schema_version = 1\n[space]\nname = \"demo\"\ntype = \"script-rust\"\n\
                [params.region]\ntype = \"string\"\ndefault = \"EMEA\"\n";
    let space = SpaceInfo {
        params: ProjectFile::parse(text).unwrap().params().unwrap(),
        ..space()
    };
    let with = all_types()
        .plan("script-rust", &bundle, &runtime(&[]), &space, &platform())
        .unwrap()
        .into_job();
    with.validate().unwrap();
    assert_eq!(with.params, Some(ParamDelivery::Env));
    assert_eq!(with.run, plan.run);
}

#[test]
fn a_job_with_an_uploaded_program_gets_its_parameters() {
    use openseat_content::SpaceInfo;
    use openseat_types::plan::ParamDelivery;
    use openseat_types::project::ProjectFile;
    let bundle = MemoryBundle::new().with_listed("dist/hello", 6_500_000, 0o755);
    let text = "schema_version = 1\n[space]\nname = \"demo\"\ntype = \"script-rust\"\n\
                [runtime]\nbinary = \"dist/hello\"\n\
                [params.region]\ntype = \"string\"\ndefault = \"EMEA\"\n";
    let project = ProjectFile::parse(text).unwrap();
    let space = SpaceInfo {
        params: project.params().unwrap(),
        ..space()
    };
    let plan = all_types()
        .plan(
            "script-rust",
            &bundle,
            &project.runtime,
            &space,
            &platform(),
        )
        .unwrap()
        .into_job();
    plan.validate().unwrap();
    assert_eq!(plan.params, Some(ParamDelivery::Env));
    assert_eq!(plan.run.command, ["{env}/bin/hello"]);
    assert_eq!(
        plan.environment,
        Some(EnvironmentPlan::PrebuiltBinary {
            path: "dist/hello".to_owned(),
            checked: None,
        })
    );
}
