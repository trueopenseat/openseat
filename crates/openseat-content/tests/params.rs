//! Parameters (stage 3d): what each built-in type plans with and without
//! `[params]`, and what it refuses.

mod common;

use openseat_content::{MemoryBundle, Registry, SpaceInfo};
use openseat_types::ErrorCode;
use openseat_types::params::ParamDecls;
use openseat_types::plan::{JobPlan, ParamDelivery, VersionPlan};
use openseat_types::project::ProjectFile;

const UV_LOCK: &str = "version = 1\nrequires-python = \">=3.12\"\n\n[[package]]\nname = \"ipykernel\"\nversion = \"6.29.5\"\n";

fn renv_lock(packages: &[&str]) -> String {
    let packages: std::collections::BTreeMap<&str, serde_json::Value> = packages
        .iter()
        .map(|name| {
            (
                *name,
                serde_json::json!({"Package": name, "Version": "1.0.0", "Source": "Repository"}),
            )
        })
        .collect();
    serde_json::json!({"R": {"Version": "4.3.3"}, "Packages": packages}).to_string()
}

/// One project of each built-in type, with the label of its case.
fn cases() -> Vec<(&'static str, &'static str, MemoryBundle)> {
    vec![
        ("fastapi", "fastapi", common::bundle("fastapi")),
        ("plumber", "plumber", common::bundle("plumber")),
        (
            "shiny-python",
            "shiny-python",
            common::bundle("shiny-python"),
        ),
        ("shiny-r", "shiny-r", common::bundle("shiny-r")),
        ("streamlit", "streamlit", common::bundle("streamlit")),
        (
            "static",
            "static",
            MemoryBundle::new().with_file("index.html", "<p>hi</p>\n"),
        ),
        (
            "script-python",
            "script-python",
            MemoryBundle::new()
                .with_file("main.py", "print('hello')\n")
                .with_file("uv.lock", UV_LOCK),
        ),
        (
            "script-r",
            "script-r",
            MemoryBundle::new()
                .with_file("main.R", "cat('hello')\n")
                .with_file("renv.lock", renv_lock(&["jsonlite"])),
        ),
        (
            "script-bash",
            "script-bash",
            MemoryBundle::new().with_file("main.sh", "echo hello\n"),
        ),
        (
            "quarto-r",
            "quarto",
            MemoryBundle::new()
                .with_file("report.qmd", "---\ntitle: Report\n---\n")
                .with_file("renv.lock", renv_lock(&["knitr", "rmarkdown"])),
        ),
        (
            "quarto-python",
            "quarto",
            MemoryBundle::new()
                .with_file("report.qmd", "---\njupyter: python3\n---\n")
                .with_file("uv.lock", UV_LOCK),
        ),
        (
            "quarto-project",
            "quarto",
            MemoryBundle::new()
                .with_file("_quarto.yml", "project:\n  type: default\n")
                .with_file("index.qmd", "---\ntitle: Home\n---\n"),
        ),
        (
            "rmarkdown",
            "rmarkdown",
            MemoryBundle::new()
                .with_file("report.Rmd", "---\ntitle: Report\n---\n")
                .with_file("renv.lock", renv_lock(&["rmarkdown"])),
        ),
    ]
}

/// One parameter of each type, as a project file declares them.
fn declared() -> ParamDecls {
    let text = "schema_version = 1\n[space]\nname = \"demo\"\ntype = \"quarto\"\n\
                [params.region]\ntype = \"string\"\ndefault = \"EMEA\"\n\
                choices = [\"EMEA\", \"APAC\"]\n\
                [params.year]\ntype = \"integer\"\ndefault = 2026\n\
                [params.share]\ntype = \"number\"\ndefault = 0.5\n\
                [params.draft]\ntype = \"boolean\"\ndefault = false\n\
                [params.day]\ntype = \"date\"\ndefault = 2026-01-01\n";
    ProjectFile::parse(text).unwrap().params().unwrap()
}

fn with_params() -> SpaceInfo {
    SpaceInfo {
        params: declared(),
        ..common::space()
    }
}

fn plan_for(
    registry: &Registry,
    content_type: &str,
    bundle: &MemoryBundle,
    space: &SpaceInfo,
) -> openseat_types::Result<VersionPlan> {
    registry.plan(
        content_type,
        bundle,
        &Default::default(),
        space,
        &common::platform(),
    )
}

fn job_with_params(content_type: &str, bundle: &MemoryBundle) -> JobPlan {
    let plan = plan_for(&common::all_types(), content_type, bundle, &with_params())
        .unwrap()
        .into_job();
    plan.validate().unwrap();
    plan
}

fn refused(content_type: &str, bundle: &MemoryBundle) -> openseat_types::Error {
    plan_for(&common::all_types(), content_type, bundle, &with_params()).unwrap_err()
}

/// The plans of a release before parameters, as stored: one line per
/// case, its label and the JSON text.
fn plans_before() -> Vec<(String, String)> {
    std::fs::read_to_string(common::fixtures().join("plans-without-params.tsv"))
        .unwrap()
        .lines()
        .map(|line| {
            let (label, json) = line.split_once('\t').unwrap();
            (label.to_owned(), json.to_owned())
        })
        .collect()
}

#[test]
fn a_space_without_parameters_has_the_plan_it_had_before_byte_for_byte() {
    let registry = common::all_types();
    let before = plans_before();
    let cases = cases();
    assert_eq!(before.len(), cases.len());
    for ((label, stored), (case, content_type, bundle)) in before.into_iter().zip(cases) {
        assert_eq!(label, case);
        let plan = plan_for(&registry, content_type, &bundle, &common::space()).unwrap();
        assert_eq!(serde_json::to_string(&plan).unwrap(), stored, "{case}");
        // And a stored plan of before reads back as the same plan.
        let read: VersionPlan = serde_json::from_str(&stored).unwrap();
        assert_eq!(read, plan, "{case}");
    }
}

#[test]
fn scripts_get_one_variable_per_parameter() {
    for (case, content_type, bundle) in cases() {
        if !content_type.starts_with("script-") {
            continue;
        }
        let plain = plan_for(
            &common::all_types(),
            content_type,
            &bundle,
            &common::space(),
        )
        .unwrap()
        .into_job();
        let plan = job_with_params(content_type, &bundle);
        assert_eq!(plan.params, Some(ParamDelivery::Env), "{case}");
        // Nothing else changes: no value is on the command line.
        assert_eq!(plan.run, plain.run, "{case}");
        assert_eq!(
            JobPlan {
                params: None,
                ..plan
            },
            plain,
            "{case}"
        );
    }
}

#[test]
fn quarto_reads_the_values_from_the_file() {
    let all = cases();
    let bundle = |label: &str| all.iter().find(|c| c.0 == label).unwrap().2.clone();
    let plan = job_with_params("quarto", &bundle("quarto-r"));
    assert_eq!(plan.params, Some(ParamDelivery::File));
    assert_eq!(
        plan.run.command,
        [
            "{tool:quarto}/quarto",
            "render",
            "./report.qmd",
            "--execute-params",
            "{params}",
            "--output-dir",
            "{output}"
        ]
    );
    // A whole project: after `render`.
    let plan = job_with_params("quarto", &bundle("quarto-project"));
    assert_eq!(
        plan.run.command,
        [
            "{tool:quarto}/quarto",
            "render",
            "--execute-params",
            "{params}",
            "--output-dir",
            "{output}"
        ]
    );
    // With Python, papermill passes the values; without it every render
    // with values fails, so the plan does.
    let e = refused("quarto", &bundle("quarto-python"));
    assert_eq!(e.code, ErrorCode::PlanMissingPackage);
    assert!(e.message.contains("papermill"), "{}", e.message);
    let locked = bundle("quarto-python").with_file(
        "uv.lock",
        format!("{UV_LOCK}\n[[package]]\nname = \"papermill\"\nversion = \"2.7.0\"\n"),
    );
    let plan = job_with_params("quarto", &locked);
    assert_eq!(plan.params, Some(ParamDelivery::File));
    assert!(plan.run.loopback);
    // Without parameters papermill is not needed.
    plan_for(
        &common::all_types(),
        "quarto",
        &bundle("quarto-python"),
        &common::space(),
    )
    .unwrap();
}

#[test]
fn r_markdown_passes_the_file_to_its_script() {
    let all = cases();
    let bundle = all.iter().find(|c| c.0 == "rmarkdown").unwrap().2.clone();
    let plan = job_with_params("rmarkdown", &bundle);
    assert_eq!(plan.params, Some(ParamDelivery::File));
    assert_eq!(
        plan.run.command,
        [
            "{r}/Rscript",
            "--vanilla",
            "{env}/openseat/render-rmd.R",
            "./report.Rmd",
            "{output}",
            "{params}"
        ]
    );
}

#[test]
fn types_that_take_no_parameters_refuse_them() {
    for (case, content_type, bundle) in cases() {
        let takes = content_type.starts_with("script-")
            || content_type == "quarto"
            || content_type == "rmarkdown";
        if takes {
            continue;
        }
        let e = refused(content_type, &bundle);
        assert_eq!(e.code, ErrorCode::ParamsInvalid, "{case}: {}", e.message);
    }
    let e = refused("fastapi", &common::bundle("fastapi"));
    assert!(e.message.contains("service"), "{}", e.message);
    let e = refused(
        "static",
        &MemoryBundle::new().with_file("index.html", "<p>hi</p>\n"),
    );
    assert!(e.message.contains("takes no parameters"), "{}", e.message);
}

#[test]
fn frozen_and_cached_results_are_refused_with_parameters() {
    let all = cases();
    let bundle = |label: &str| all.iter().find(|c| c.0 == label).unwrap().2.clone();
    for (label, content_type, extra) in [
        (
            "quarto-project",
            "quarto",
            "_freeze/index/execute-results/html.json",
        ),
        ("quarto-r", "quarto", "chapters/report_cache/html/x.rdb"),
        ("quarto-r", "quarto", "report_cache/html/x.rdb"),
        ("quarto-r", "quarto", ".jupyter_cache/global.db"),
        ("quarto-r", "quarto", "sub/.jupyter_cache/global.db"),
        ("rmarkdown", "rmarkdown", "report_cache/html/x.rdb"),
        ("rmarkdown", "rmarkdown", "sub/report_cache/html/x.rdb"),
        ("quarto-r", "quarto", ".openseat-params.json"),
        ("quarto-r", "quarto", ".openseat-params.json/x"),
        ("rmarkdown", "rmarkdown", ".openseat-params.json"),
    ] {
        let carrying = bundle(label).with_file(extra, "x");
        let e = refused(content_type, &carrying);
        assert_eq!(e.code, ErrorCode::ParamsInvalid, "{extra}: {}", e.message);
        // Without parameters, the bundle is what it was before.
        plan_for(
            &common::all_types(),
            content_type,
            &carrying,
            &common::space(),
        )
        .unwrap_or_else(|e| panic!("{extra}: {e}"));
    }
    // `_freeze` counts at the top only; a script takes its values from
    // variables, so a file of that name is no matter to it.
    let fine = bundle("quarto-r").with_file("sub/_freeze/x.json", "x");
    job_with_params("quarto", &fine);
    let script = bundle("script-bash").with_file(".openseat-params.json", "{}");
    job_with_params("script-bash", &script);
}

const JOB_HEAD: &str = r#"
content_type(
    name = "probe", api_version = 1, definition_version = "1.0.0", kind = "job",
)

def detect(bundle):
    return None
"#;

fn probe_job(plan_body: &str) -> Registry {
    common::try_registry(
        &[&format!("{JOB_HEAD}\ndef plan(ctx):\n{plan_body}\n")],
        openseat_content::Limits::default(),
    )
    .unwrap()
}

#[test]
fn a_definition_sees_the_names_and_types_of_the_parameters() {
    let registry = probe_job(
        "    names = [\"%s=%s\" % (n, ctx.params[n]) for n in sorted(ctx.params)]\n    \
         return job_plan(environment = no_environment(),\n        \
         run = run(command = [\"/bin/echo\"] + names), params = params_env())",
    );
    let plan = plan_for(&registry, "probe", &MemoryBundle::new(), &with_params())
        .unwrap()
        .into_job();
    assert_eq!(
        plan.run.command,
        [
            "/bin/echo",
            "day=date",
            "draft=boolean",
            "region=string",
            "share=number",
            "year=integer"
        ]
    );
    // Without declarations `ctx.params` is empty, and a plan that states
    // a delivery is still accepted.
    let plain = plan_for(&registry, "probe", &MemoryBundle::new(), &common::space())
        .unwrap()
        .into_job();
    assert_eq!(plain.run.command, ["/bin/echo"]);
    assert_eq!(plain.params, Some(ParamDelivery::Env));
}

#[test]
fn the_interface_refuses_a_file_without_a_copy_and_a_placeholder_without_a_file() {
    let plan = |body: &str, space: &SpaceInfo| {
        plan_for(&probe_job(body), "probe", &MemoryBundle::new(), space)
    };
    let body = |workdir: &str, params: &str| {
        format!(
            "    return job_plan(environment = no_environment(),\n        \
             run = run(command = [\"/bin/cat\", \"{{params}}\"], workdir = \"{workdir}\"),\n        \
             params = {params})"
        )
    };
    let e = plan(&body("bundle", "params_file()"), &with_params()).unwrap_err();
    assert_eq!(e.code, ErrorCode::PlanScriptError);
    assert!(e.message.contains("copy"), "{}", e.message);
    let e = plan(&body("copy", "params_env()"), &with_params()).unwrap_err();
    assert_eq!(e.code, ErrorCode::PlanScriptError);
    let e = plan(&body("copy", "None"), &with_params()).unwrap_err();
    assert_eq!(e.code, ErrorCode::PlanScriptError);
    plan(&body("copy", "params_file()"), &with_params()).unwrap();
    // Without declarations there is no file to name.
    let e = plan(&body("copy", "params_file()"), &common::space()).unwrap_err();
    assert_eq!(e.code, ErrorCode::PlanScriptError);
    assert!(e.message.contains("{params}"), "{}", e.message);
    // Anything else as `params` is a fault of the definition.
    let e = plan(&body("copy", "\"file\""), &with_params()).unwrap_err();
    assert_eq!(e.code, ErrorCode::PlanScriptError);
    // A definition may fail with `params.invalid`.
    let e = plan(
        "    fail(\"params.invalid\", \"the type takes no date\")",
        &with_params(),
    )
    .unwrap_err();
    assert_eq!(e.code, ErrorCode::ParamsInvalid);
}
