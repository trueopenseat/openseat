//! Each built-in definition against its fixtures. The expected results are
//! JSON files beside the fixtures; a change to a definition or to the
//! conversion shows up as a difference here.
//!
//! To write the expected files anew after an intended change, run the tests
//! with `OPENSEAT_UPDATE_SNAPSHOTS=1` and read the differences before
//! keeping them.

mod common;

use common::{Recording, all_types, bundle, fixtures, plan, platform, runtime, space};
use openseat_content::{
    BuiltinOptions, Limits, MemoryBundle, RUN_PLUMBER, RUN_SHINY_R, RUN_STREAMLIT, RUNTIME_SCRIPTS,
    Registry, ScriptLanguage,
};
use openseat_types::ErrorCode;
use openseat_types::plan::{EnvironmentPlan, Placeholders, Plan, Readiness, SlotUnit};
use openseat_types::settings::{OperatorLimits, ServerDefaults, SpaceSettings, resolve};
use serde_json::{Value, json};

/// Compares `actual` with the stored file, or stores it when asked to.
fn assert_snapshot(case: &str, name: &str, actual: &Value) {
    let path = fixtures().join(case).join(name);
    let text = serde_json::to_string_pretty(actual).unwrap() + "\n";
    if std::env::var_os("OPENSEAT_UPDATE_SNAPSHOTS").is_some() {
        std::fs::write(&path, text).unwrap();
        return;
    }
    let stored = std::fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "{}: {e}; run with OPENSEAT_UPDATE_SNAPSHOTS=1 to write it",
            path.display()
        )
    });
    let stored: Value = serde_json::from_str(&stored).unwrap();
    assert_eq!(
        *actual,
        stored,
        "{} differs; the result now is:\n{text}",
        path.display()
    );
}

fn detection(registry: &Registry, case: &str) -> Value {
    let report = registry.detect_report(&bundle(case));
    assert!(report.skipped.is_empty(), "{:?}", report.skipped);
    serde_json::to_value(report.matches).unwrap()
}

/// Detects and plans a fixture for a type and compares both with the
/// stored results.
fn check(case: &str, content_type: &str, settings: &[(&str, &str)]) -> Plan {
    let registry = all_types();
    assert_snapshot(case, "detect.json", &detection(&registry, case));
    let plan = plan(&registry, content_type, &bundle(case), settings).unwrap();
    assert_snapshot(
        case,
        &format!("plan.{content_type}.json"),
        &serde_json::to_value(&plan).unwrap(),
    );
    // What is stored reads back as the same plan, and is still valid.
    let stored: Plan = serde_json::from_value(serde_json::to_value(&plan).unwrap()).unwrap();
    assert_eq!(stored, plan);
    stored.validate().unwrap();
    plan
}

fn placeholders() -> Placeholders {
    Placeholders {
        socket: Some("/run/openseat/i/abc/s".to_owned()),
        base_path: String::new(),
        env: "/var/lib/openseat/envs/e1".to_owned(),
        bundle: "/var/lib/openseat/bundles/b1".to_owned(),
        space_data: "/var/lib/openseat/spaces/s1/data".to_owned(),
        r: None,
        ..Placeholders::default()
    }
}

fn command(plan: &Plan, values: &Placeholders) -> Vec<String> {
    plan.launch
        .command
        .iter()
        .map(|argument| values.substitute(argument).unwrap())
        .collect()
}

#[test]
fn a_fastapi_project_is_detected_and_planned() {
    let plan = check("fastapi", "fastapi", &[]);
    assert_eq!(plan.slot_unit, SlotUnit::Request);
    assert_eq!(
        command(&plan, &placeholders()),
        [
            "/var/lib/openseat/envs/e1/bin/uvicorn",
            "main:app",
            "--uds",
            "/run/openseat/i/abc/s",
            "--root-path",
            ""
        ]
    );
    assert_eq!(plan.defaults.capacity.slots_per_instance, Some(50));
}

#[test]
fn a_fastapi_project_with_a_pylock_file_is_planned_from_it() {
    let plan = check("fastapi-pylock", "fastapi", &[]);
    assert_eq!(
        plan.environment,
        EnvironmentPlan::PythonUv {
            lockfile: "pylock.toml".to_owned(),
            python: None
        }
    );
}

#[test]
fn a_shiny_for_python_project_is_detected_and_planned() {
    let plan = check("shiny-python", "shiny-python", &[]);
    assert_eq!(plan.slot_unit, SlotUnit::Session);
    assert!(plan.routing.websocket);
}

#[test]
fn a_streamlit_project_is_planned_with_the_launch_script_the_crate_ships() {
    let plan = check("streamlit", "streamlit", &[]);
    let command = command(&plan, &placeholders());
    assert_eq!(command[0], "/var/lib/openseat/envs/e1/bin/python");
    // The plan names the script where the deployer installs it.
    assert_eq!(
        command[1],
        format!(
            "/var/lib/openseat/envs/e1/{}/{}",
            openseat_content::ENV_SCRIPT_DIR,
            RUN_STREAMLIT.file_name
        )
    );
    assert_eq!(&command[2..], ["app.py", "/run/openseat/i/abc/s"]);
    assert_eq!(
        RUNTIME_SCRIPTS,
        [
            RUN_STREAMLIT,
            RUN_SHINY_R,
            RUN_PLUMBER,
            openseat_content::RENDER_RMD
        ]
    );
    assert_eq!(RUN_STREAMLIT.language, ScriptLanguage::Python);
    assert_eq!(RUN_STREAMLIT.content_type, "streamlit");
    assert!(RUN_STREAMLIT.text.contains("server._bind_socket = _bind"));
    assert!(RUN_STREAMLIT.text.contains("socket.AF_UNIX"));
}

fn r_placeholders() -> Placeholders {
    Placeholders {
        r: Some("/opt/R/4.5.1/bin".to_owned()),
        ..placeholders()
    }
}

#[test]
fn a_shiny_for_r_project_is_planned_with_the_launch_script_the_crate_ships() {
    let plan = check("shiny-r", "shiny-r", &[]);
    assert_eq!(
        plan.environment,
        EnvironmentPlan::RRenv {
            lockfile: "renv.lock".to_owned(),
            r: None
        }
    );
    assert_eq!(plan.slot_unit, SlotUnit::Session);
    assert!(plan.routing.websocket);
    assert_eq!(
        command(&plan, &r_placeholders()),
        [
            "/opt/R/4.5.1/bin/Rscript",
            // Nothing of the bundle runs as R starts.
            "--vanilla",
            "/var/lib/openseat/envs/e1/openseat/run-shiny.R",
            ".",
            "/run/openseat/i/abc/s"
        ]
    );
    assert_eq!(RUN_SHINY_R.content_type, "shiny-r");
    assert_eq!(RUN_SHINY_R.language, ScriptLanguage::R);
    assert_eq!(RUN_SHINY_R.file_name, "run-shiny.R");
    // A path with a mask is how Shiny is told to listen on a socket.
    assert!(RUN_SHINY_R.text.contains("mask = Sys.umask(NA)"));
    assert!(
        RUN_SHINY_R
            .text
            .contains("shiny::runApp(args[[1]], port = port")
    );
}

#[test]
fn a_shiny_for_r_project_in_two_files_or_in_a_subdirectory_is_planned() {
    let lock = {
        use openseat_types::ports::BundleFacts;
        String::from_utf8(bundle("shiny-r").read("renv.lock", 1 << 20).unwrap()).unwrap()
    };
    let two_files = MemoryBundle::new()
        .with_file("ui.R", "")
        .with_file("server.R", "")
        .with_file("renv.lock", lock.clone());
    let registry = all_types();
    assert_eq!(registry.detect(&two_files)[0].content_type, "shiny-r");
    let only_ui = MemoryBundle::new()
        .with_file("ui.R", "")
        .with_file("renv.lock", lock.clone());
    assert!(registry.detect(&only_ui).is_empty());
    let plan = plan(&registry, "shiny-r", &two_files, &[("appdir", "apps/one")]).unwrap();
    assert_eq!(command(&plan, &r_placeholders())[3], "apps/one");
    // A path that leaves the bundle is not a setting value.
    let e = common::plan(&registry, "shiny-r", &two_files, &[("appdir", "../x")]).unwrap_err();
    assert_eq!(e.code, ErrorCode::PlanInvalidProjectFile, "{}", e.message);
}

#[test]
fn an_r_lockfile_without_the_types_package_is_refused_with_the_package_named() {
    let registry = all_types();
    let facts = MemoryBundle::new()
        .with_file("app.R", "")
        .with_file("plumber.R", "")
        .with_file(
            "renv.lock",
            r#"{"R": {"Version": "4.5.1"}, "Packages": {"R6": {"Package": "R6"}}}"#,
        );
    // Detection of Shiny does not read the lockfile: the publisher learns
    // what is missing when they deploy. Plumber is told from Shiny by it.
    let names: Vec<String> = registry
        .detect(&facts)
        .into_iter()
        .map(|m| m.content_type)
        .collect();
    assert_eq!(names, ["shiny-r"]);
    for (content_type, package) in [("shiny-r", "shiny"), ("plumber", "plumber")] {
        let e = plan(&registry, content_type, &facts, &[]).unwrap_err();
        assert_eq!(e.code, ErrorCode::PlanMissingPackage, "{content_type}");
        assert!(e.message.contains(package), "{}", e.message);
    }
}

#[test]
fn a_plumber_project_is_planned_with_the_launch_script_the_crate_ships() {
    let plan = check("plumber", "plumber", &[("r", "4.5")]);
    assert_eq!(plan.slot_unit, SlotUnit::Request);
    assert_eq!(plan.defaults.capacity.slots_per_instance, Some(1));
    assert_eq!(
        plan.environment,
        EnvironmentPlan::RRenv {
            lockfile: "renv.lock".to_owned(),
            r: Some("4.5".to_owned())
        }
    );
    assert_eq!(
        command(&plan, &r_placeholders()),
        [
            "/opt/R/4.5.1/bin/Rscript",
            "--vanilla",
            "/var/lib/openseat/envs/e1/openseat/run-plumber.R",
            "plumber.R",
            "/run/openseat/i/abc/s"
        ]
    );
    assert_eq!(RUN_PLUMBER.content_type, "plumber");
    assert_eq!(RUN_PLUMBER.language, ScriptLanguage::R);
    assert!(RUN_PLUMBER.text.contains("httpuv::startPipeServer"));
}

#[test]
fn a_plumber_entrypoint_that_is_not_in_the_bundle_is_refused() {
    let e = plan(
        &all_types(),
        "plumber",
        &bundle("plumber"),
        &[("entrypoint", "api/main.R")],
    )
    .unwrap_err();
    assert_eq!(e.code, ErrorCode::PlanInvalidProjectFile);
    assert!(e.message.contains("api/main.R"), "{}", e.message);
}

#[test]
fn type_settings_reach_the_plan() {
    let plan = check(
        "shiny-and-fastapi",
        "fastapi",
        &[
            ("entrypoint", "service.api:application"),
            ("python", "3.13"),
        ],
    );
    assert_eq!(plan.launch.command[1], "service.api:application");
    assert_eq!(
        plan.environment,
        EnvironmentPlan::PythonUv {
            lockfile: "uv.lock".to_owned(),
            python: Some("3.13".to_owned())
        }
    );
}

#[test]
fn a_project_that_fits_two_types_offers_the_higher_priority_first() {
    let matches = all_types().detect(&bundle("shiny-and-fastapi"));
    let names: Vec<(&str, i32)> = matches
        .iter()
        .map(|m| (m.content_type.as_str(), m.priority))
        .collect();
    assert_eq!(
        names,
        [("shiny-python", 1), ("fastapi", 0), ("script-python", -10)]
    );
    assert!(matches[0].reason.contains("shiny"));
}

#[test]
fn equal_priorities_are_ordered_by_name() {
    let both = MemoryBundle::new()
        .with_file("app.R", "")
        .with_file("app.py", "")
        .with_file(
            "uv.lock",
            "version = 1\n[[package]]\nname = \"shiny\"\n[[package]]\nname = \"uvicorn\"\n",
        )
        .with_file("renv.lock", r#"{"R": {}, "Packages": {}}"#);
    let names: Vec<String> = all_types()
        .detect(&both)
        .into_iter()
        .map(|m| m.content_type)
        .collect();
    assert_eq!(names, ["shiny-python", "shiny-r"]);
}

#[test]
fn the_default_registry_holds_every_built_in_type_and_each_is_confirmed() {
    let registry = Registry::builtin().unwrap();
    let names: Vec<String> = registry.list().into_iter().map(|t| t.name).collect();
    assert_eq!(
        names,
        [
            "elixir",
            "fastapi",
            "plumber",
            "quarto",
            "rmarkdown",
            "rust",
            "script-bash",
            "script-python",
            "script-r",
            "script-rust",
            "shiny-python",
            "shiny-r",
            "static",
            "streamlit"
        ]
    );
    assert!(registry.list().iter().all(|t| t.verified));
    assert_eq!(
        registry.detect(&bundle("shiny-r"))[0].content_type,
        "shiny-r"
    );
    assert_eq!(
        registry.detect(&bundle("plumber"))[0].content_type,
        "plumber"
    );
    let e = plan(&registry, "shiny-server", &bundle("shiny-r"), &[]).unwrap_err();
    assert_eq!(e.code, ErrorCode::PlanUnknownType);
}

#[test]
fn the_list_of_types_is_stable() {
    let list = serde_json::to_value(all_types().list()).unwrap();
    assert_snapshot(".", "types.json", &list);
    assert_eq!(list[1]["name"], "fastapi");
    assert_eq!(list[1]["api_version"], 1);
    assert_eq!(list[1]["kind"], "service");
    assert_eq!(list[1]["slot_unit"], "request");
    assert_eq!(
        list[1]["settings"][0],
        json!({
            "name": "entrypoint", "type": "string", "default": "main:app",
            "doc": "module:object of the ASGI application",
        })
    );
    assert_eq!(
        list[1]["settings"][1],
        json!({"name": "python", "type": "version", "default": null, "doc": null})
    );
}

#[test]
fn a_project_without_a_lockfile_matches_nothing_and_cannot_be_planned() {
    let registry = all_types();
    let facts = bundle("missing-lockfile");
    assert!(registry.detect(&facts).is_empty());
    for (content_type, needs) in [
        ("fastapi", "uv.lock or pylock.toml"),
        ("shiny-python", "uv.lock or pylock.toml"),
        ("streamlit", "uv.lock or pylock.toml"),
        ("shiny-r", "renv.lock"),
        ("plumber", "renv.lock"),
    ] {
        let e = plan(&registry, content_type, &facts, &[]).unwrap_err();
        assert_eq!(e.code, ErrorCode::PlanLockfileMissing, "{content_type}");
        assert_eq!(e.fault, openseat_types::Fault::Bundle);
        assert!(e.message.contains(needs), "{}", e.message);
    }
}

#[test]
fn a_lockfile_without_uvicorn_is_refused_with_the_package_named() {
    let registry = all_types();
    let facts = bundle("no-uvicorn");
    // Detection does not need uvicorn: the publisher learns what is missing
    // when they deploy.
    // The third match is the script type, which any Python project with a
    // `main.py` fits.
    assert_eq!(registry.detect(&facts).len(), 3);
    for content_type in ["fastapi", "shiny-python"] {
        let e = plan(&registry, content_type, &facts, &[]).unwrap_err();
        assert_eq!(e.code, ErrorCode::PlanMissingPackage, "{content_type}");
        assert!(e.message.contains("uvicorn"), "{}", e.message);
        assert_eq!(e.detail, None);
    }
}

#[test]
fn a_lockfile_listed_as_too_large_is_never_asked_for() {
    let registry = all_types();
    let facts = Recording::new(bundle("oversized-lockfile"));
    // No service is detected: no lockfile could be read. The script type
    // asks only that the lockfile is there.
    let detected = registry.detect(&facts);
    assert!(
        detected.iter().all(|m| m.content_type == "script-python"),
        "{detected:?}"
    );
    let e = plan(&registry, "fastapi", &facts, &[]).unwrap_err();
    assert_eq!(facts.asked(), Vec::<String>::new());
    // The definition sees no packages and says so; the message adds why.
    assert_eq!(e.code, ErrorCode::PlanMissingPackage);
    assert!(
        e.message.contains("could not read `uv.lock`"),
        "{}",
        e.message
    );
    assert!(
        e.message.contains("content_types.max_file"),
        "{}",
        e.message
    );
    assert_eq!(
        e.detail,
        Some(json!({"unreadable_files": ["uv.lock"], "max_file": 1_048_576}))
    );
}

#[test]
fn a_lockfile_larger_than_the_limit_reads_as_absent() {
    // A real lockfile of more than 1 MiB, with fastapi and uvicorn in it.
    let mut lock = String::from("version = 1\n");
    for n in 0..12_000 {
        lock.push_str(&format!(
            "\n[[package]]\nname = \"filler-{n}\"\nversion = \"1.0.0\"\nsource = {{ registry = \"https://pypi.org/simple\" }}\n"
        ));
    }
    lock.push_str("\n[[package]]\nname = \"fastapi\"\n\n[[package]]\nname = \"uvicorn\"\n");
    assert!(lock.len() > 1024 * 1024);
    let facts = MemoryBundle::new()
        .with_file("main.py", "")
        .with_file("uv.lock", lock.clone());

    let registry = Registry::builtin().unwrap();
    // No service is detected: no lockfile could be read. The script type
    // asks only that the lockfile is there.
    let detected = registry.detect(&facts);
    assert!(
        detected.iter().all(|m| m.content_type == "script-python"),
        "{detected:?}"
    );
    let e = plan(&registry, "fastapi", &facts, &[]).unwrap_err();
    assert_eq!(e.code, ErrorCode::PlanMissingPackage);
    assert!(e.message.contains("larger than 1024 KiB"), "{}", e.message);

    // With a higher limit the same bundle is planned.
    let roomy = Registry::builtin_with(BuiltinOptions {
        limits: Limits {
            max_file: 4 * 1024 * 1024,
            ..Limits::default()
        },
    })
    .unwrap();
    assert_eq!(roomy.detect(&facts)[0].content_type, "fastapi");
    plan(&roomy, "fastapi", &facts, &[]).unwrap();
}

#[test]
fn a_bundle_that_lies_about_a_file_size_does_not_get_the_file_read() {
    // Listed as small, but the content is over the limit.
    struct Liar(MemoryBundle, Vec<openseat_types::ports::FileEntry>);
    impl openseat_types::ports::BundleFacts for Liar {
        fn files(&self) -> &[openseat_types::ports::FileEntry] {
            &self.1
        }
        fn read(&self, path: &str, _max_bytes: u64) -> Option<Vec<u8>> {
            self.0.read(path, u64::MAX)
        }
    }
    let big = format!(
        "version = 1\n[[package]]\nname = \"fastapi\"\n# {}\n",
        "x".repeat(2 * 1024 * 1024)
    );
    let inner = MemoryBundle::new().with_file("uv.lock", big);
    let listed = vec![openseat_types::ports::FileEntry {
        path: "uv.lock".to_owned(),
        size: 10,
        mode: 0o644,
    }];
    assert!(
        Registry::builtin()
            .unwrap()
            .detect(&Liar(inner, listed))
            .is_empty()
    );
}

#[test]
fn an_unknown_type_is_refused_with_the_known_ones_listed() {
    let registry = Registry::builtin().unwrap();
    for name in ["django", "", "FastAPI", "fastapi ", "fast\napi"] {
        let e = plan(&registry, name, &bundle("fastapi"), &[]).unwrap_err();
        assert_eq!(e.code, ErrorCode::PlanUnknownType, "{name:?}");
        assert!(e.message.contains(
            "`elixir`, `fastapi`, `plumber`, `quarto`, `rmarkdown`, `rust`, `script-bash`, \
                 `script-python`, `script-r`, `script-rust`, `shiny-python`, `shiny-r`, \
                 `static`, `streamlit`"
        ));
        assert!(!e.message.contains('\n'));
    }
}

#[test]
fn a_runtime_key_the_type_does_not_declare_is_refused() {
    let e = plan(
        &all_types(),
        "fastapi",
        &bundle("fastapi"),
        &[("entry_point", "main:app")],
    )
    .unwrap_err();
    assert_eq!(e.code, ErrorCode::PlanInvalidProjectFile);
    assert!(
        e.message.contains("`[runtime] entry_point`"),
        "{}",
        e.message
    );
    assert!(
        e.message.contains("`entrypoint`, `python`"),
        "{}",
        e.message
    );
}

#[test]
fn a_runtime_value_of_the_wrong_form_is_refused() {
    let registry = all_types();
    let cases: &[(&str, &str, &str, &str)] = &[
        ("fastapi", "fastapi", "python", "three"),
        ("fastapi", "fastapi", "python", ">=3.12"),
        ("fastapi", "fastapi", "python", "3.13.1.2"),
        ("fastapi", "fastapi", "python", ""),
        ("fastapi", "fastapi", "entrypoint", ""),
        ("fastapi", "fastapi", "entrypoint", "main:app\n--reload"),
        ("fastapi", "fastapi", "entrypoint", "{space_data}"),
        ("streamlit", "streamlit", "entrypoint", "../app.py"),
        ("streamlit", "streamlit", "entrypoint", "/etc/passwd"),
        ("streamlit", "streamlit", "entrypoint", "pages/../../x.py"),
        ("streamlit", "streamlit", "entrypoint", "app.py; rm -rf /"),
        ("streamlit", "streamlit", "entrypoint", "app$(id).py"),
        ("streamlit", "streamlit", "entrypoint", "a//b.py"),
        ("streamlit", "streamlit", "entrypoint", "{socket}"),
        ("shiny-r", "shiny-r", "appdir", "./../x"),
        ("shiny-r", "shiny-r", "r", "4.5-devel"),
    ];
    for (case, content_type, key, value) in cases {
        let e = plan(&registry, content_type, &bundle(case), &[(key, value)]).unwrap_err();
        assert_eq!(
            e.code,
            ErrorCode::PlanInvalidProjectFile,
            "{key} = {value:?}"
        );
        assert!(
            e.message.contains(&format!("[runtime] {key}")),
            "{}",
            e.message
        );
        assert!(!e.message.contains('\n'), "{:?}", e.message);
    }
}

#[test]
fn a_streamlit_entrypoint_in_a_subdirectory_is_accepted_when_the_file_exists() {
    let registry = all_types();
    let facts = bundle("streamlit");
    let plan_ok = plan(
        &registry,
        "streamlit",
        &facts,
        &[("entrypoint", "pages/details.py")],
    );
    assert_eq!(plan_ok.unwrap().launch.command[2], "pages/details.py");

    let e = plan(
        &registry,
        "streamlit",
        &facts,
        &[("entrypoint", "missing.py")],
    )
    .unwrap_err();
    assert_eq!(e.code, ErrorCode::PlanInvalidProjectFile);
    assert_eq!(e.message, "no such file: missing.py");
}

#[test]
fn hostile_file_names_are_listed_but_never_read() {
    let registry = all_types();
    let facts = Recording::new(bundle("hostile-names"));
    assert_eq!(facts.files_len(), 12);

    let report = registry.detect_report(&facts);
    assert!(report.skipped.is_empty(), "{:?}", report.skipped);
    assert_snapshot(
        "hostile-names",
        "detect.json",
        &serde_json::to_value(&report.matches).unwrap(),
    );
    let planned = plan(&registry, "streamlit", &facts, &[]).unwrap();
    assert_snapshot(
        "hostile-names",
        "plan.streamlit.json",
        &serde_json::to_value(&planned).unwrap(),
    );
    // No name from the bundle is in the plan.
    let text = serde_json::to_string(&planned).unwrap();
    for name in ["passwd", "shadow", "rm -rf", "gnp.exe"] {
        assert!(!text.contains(name));
    }
    // Only the real lockfile was read, whatever else the bundle offered.
    let mut asked = facts.asked();
    asked.sort();
    asked.dedup();
    assert_eq!(asked, ["uv.lock"]);
}

impl Recording {
    fn files_len(&self) -> usize {
        use openseat_types::ports::BundleFacts;
        self.files().len()
    }
}

#[test]
fn a_plan_merges_with_the_settings_of_a_space() {
    // The type's defaults are a `SpaceSettings` the settings code accepts.
    let plan = check("shiny-python", "shiny-python", &[]);
    let effective = resolve(
        &SpaceSettings::default(),
        &plan.defaults,
        &ServerDefaults::default(),
        &OperatorLimits::default(),
    )
    .unwrap();
    assert_eq!(effective.slots_per_instance, 20);
}

#[test]
fn planning_twice_gives_the_same_plan() {
    let registry = all_types();
    for (case, content_type) in [
        ("fastapi", "fastapi"),
        ("shiny-python", "shiny-python"),
        ("streamlit", "streamlit"),
        ("shiny-r", "shiny-r"),
    ] {
        let facts = bundle(case);
        let first = plan(&registry, content_type, &facts, &[]).unwrap();
        let second = registry
            .plan(content_type, &facts, &runtime(&[]), &space(), &platform())
            .unwrap()
            .into_service();
        assert_eq!(first, second);
    }
}

#[test]
fn a_registry_is_shared_between_threads() {
    let registry = std::sync::Arc::new(all_types());
    let handles: Vec<_> = ["fastapi", "shiny-python", "streamlit", "fastapi"]
        .into_iter()
        .map(|case| {
            let registry = std::sync::Arc::clone(&registry);
            std::thread::spawn(move || {
                let case = if case == "fastapi" { "fastapi" } else { case };
                let best = registry.detect(&bundle(case)).remove(0);
                plan(&registry, &best.content_type, &bundle(case), &[]).unwrap();
                best.content_type
            })
        })
        .collect();
    let detected: Vec<String> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    assert_eq!(
        detected,
        ["fastapi", "shiny-python", "streamlit", "fastapi"]
    );
}

fn rust_of(plan: &Plan) -> &EnvironmentPlan {
    &plan.environment
}

#[test]
fn a_rust_service_is_detected_by_its_framework_and_planned() {
    let registry = all_types();
    let found = registry.detect(&bundle("rust-workspace"));
    let names: Vec<(&str, i32)> = found
        .iter()
        .map(|m| (m.content_type.as_str(), m.priority))
        .collect();
    assert_eq!(names, [("rust", 0), ("script-rust", -10)]);
    assert_eq!(found[0].reason, "Cargo.toml names axum");

    let plan = check(
        "rust-workspace",
        "rust",
        &[("package", "web"), ("bin", "web-server")],
    );
    assert_eq!(
        *rust_of(&plan),
        EnvironmentPlan::RustCargo {
            lockfile: "Cargo.lock".into(),
            package: Some("web".into()),
            bin: "web-server".into(),
            features: vec![],
            default_features: true,
            profile: "release".into(),
            rust: None,
            vendor: None,
        }
    );
    assert_eq!(plan.slot_unit, SlotUnit::Request);
    assert_eq!(plan.launch.command, ["{env}/bin/web-server"]);
    assert_eq!(
        plan.readiness,
        Readiness::HttpGet {
            path: "/".into(),
            expect_status: vec![200, 204, 301, 302, 303, 307, 308, 401, 403, 404],
            interval: "500ms".parse().unwrap(),
            timeout: None,
        }
    );
    assert!(plan.health.is_none());
    assert_eq!(plan.defaults.capacity.slots_per_instance, Some(100));
    assert!(plan.routing.websocket && plan.routing.strip_prefix);

    let registry = all_types();
    let plan = plan_of(
        &registry,
        "rust-workspace",
        "rust",
        &[
            ("package", "web"),
            ("bin", "web-server"),
            ("health", "/healthz"),
        ],
    );
    assert_eq!(
        plan.readiness,
        Readiness::HttpGet {
            path: "/healthz".into(),
            expect_status: vec![200],
            interval: "500ms".parse().unwrap(),
            timeout: None,
        }
    );
    assert_eq!(
        plan.health,
        Some(Readiness::HttpGet {
            path: "/healthz".into(),
            expect_status: vec![200],
            interval: "10s".parse().unwrap(),
            timeout: Some("2s".parse().unwrap()),
        })
    );

    // The choices of the environment.
    let plan = plan_of(
        &registry,
        "rust-workspace",
        "rust",
        &[
            ("package", "web"),
            ("bin", "web-server"),
            ("features", " a, serde/derive "),
            ("default_features", "false"),
            ("profile", "dev"),
            ("vendor", "vendor"),
        ],
    );
    let EnvironmentPlan::RustCargo {
        features,
        default_features,
        profile,
        vendor,
        ..
    } = plan.environment
    else {
        panic!("not a Rust environment")
    };
    assert_eq!(features, ["a", "serde/derive"]);
    assert!(!default_features);
    assert_eq!(
        (profile.as_str(), vendor.as_deref()),
        ("dev", Some("vendor"))
    );
}

fn plan_of(registry: &Registry, case: &str, content_type: &str, settings: &[(&str, &str)]) -> Plan {
    plan(registry, content_type, &bundle(case), settings).unwrap()
}

#[test]
fn a_cli_whose_lockfile_holds_hyper_is_a_script() {
    let registry = all_types();
    let found = registry.detect(&bundle("rust-cli-reqwest"));
    let names: Vec<&str> = found.iter().map(|m| m.content_type.as_str()).collect();
    assert_eq!(names, ["script-rust"]);
    // A Cargo.toml and nothing else is a script too.
    let names: Vec<String> = registry
        .detect(&bundle("rust-two-bins"))
        .into_iter()
        .map(|m| m.content_type)
        .collect();
    assert_eq!(names, ["script-rust"]);
    // A project without a Cargo.toml is neither.
    assert!(
        registry
            .detect(&bundle("fastapi"))
            .iter()
            .all(|m| !m.content_type.contains("rust"))
    );
}

fn refusal(case: &str, content_type: &str, settings: &[(&str, &str)]) -> openseat_types::Error {
    plan(&all_types(), content_type, &bundle(case), settings).unwrap_err()
}

#[test]
fn the_plan_names_the_choices_it_cannot_make() {
    let e = refusal("rust-workspace", "rust", &[]);
    assert_eq!(e.code, ErrorCode::PlanInvalidProjectFile);
    assert!(
        e.message.contains("`tool`") && e.message.contains("`web`"),
        "{}",
        e.message
    );
    // `front` is excluded from the workspace and is not offered.
    assert!(!e.message.contains("front"), "{}", e.message);
    let e = refusal("rust-workspace", "rust", &[("package", "web")]);
    assert_eq!(e.code, ErrorCode::PlanInvalidProjectFile);
    assert!(
        e.message.contains("`web-admin`") && e.message.contains("`web-server`"),
        "{}",
        e.message
    );
    let e = refusal("rust-workspace", "script-rust", &[("package", "nothing")]);
    assert_eq!(e.code, ErrorCode::PlanInvalidProjectFile);
    assert!(e.message.contains("`nothing`"), "{}", e.message);
    let e = refusal("rust-two-bins", "script-rust", &[]);
    assert_eq!(e.code, ErrorCode::PlanInvalidProjectFile);
    assert!(
        e.message.contains("`one`") && e.message.contains("`two`"),
        "{}",
        e.message
    );
    for content_type in ["rust", "script-rust"] {
        assert_eq!(
            refusal("rust-no-lock", content_type, &[]).code,
            ErrorCode::PlanLockfileMissing
        );
        let e = refusal("rust-std", content_type, &[("profile", "bench")]);
        assert_eq!(e.code, ErrorCode::PlanInvalidProjectFile);
        // A name Cargo could read as an option is the script's fault, not a choice.
        let e = refusal("rust-std", content_type, &[("bin", "-x")]);
        assert_eq!(e.code, ErrorCode::PlanInvalidProjectFile);
    }
}

#[test]
fn the_toolchain_comes_from_the_setting_the_file_or_the_minimum() {
    let registry = all_types();
    let rust =
        |case: &str, settings: &[(&str, &str)]| match plan_of(&registry, case, "rust", settings)
            .environment
        {
            EnvironmentPlan::RustCargo { rust, .. } => rust,
            other => panic!("{other:?}"),
        };
    // A file wins over rust-version.
    assert_eq!(rust("rust-toolchain-file", &[]).as_deref(), Some("1.97"));
    assert_eq!(
        rust("rust-toolchain-file", &[("rust", "1.96")]).as_deref(),
        Some("1.96")
    );
    assert_eq!(rust("rust-std", &[]).as_deref(), Some(">=1.85"));
    assert_eq!(rust("rust-two-bins", &[("bin", "one")]), None);
}

#[test]
fn a_toolchain_file_without_toml_names_its_channel_on_the_first_line() {
    let files = |name: &str, text: &str| {
        MemoryBundle::new()
            .with_file(
                "Cargo.toml",
                "[package]\nname = \"x\"\nversion = \"0.1.0\"\n",
            )
            .with_file("Cargo.lock", "version = 4\n")
            .with_file("src/main.rs", "fn main() {}\n")
            .with_file(name, text)
    };
    let rust = |bundle: MemoryBundle| match openseat_types::plan::VersionPlan::into_job(
        common::plan_any(&all_types(), "script-rust", &bundle, &[]).unwrap(),
    )
    .environment
    {
        Some(EnvironmentPlan::RustCargo { rust, .. }) => rust,
        other => panic!("{other:?}"),
    };
    assert_eq!(
        rust(files("rust-toolchain", "nightly-2026-11-01\n")).as_deref(),
        Some("nightly-2026-11-01")
    );
    assert_eq!(
        rust(files("rust-toolchain", "[toolchain]\nchannel = \"beta\"\n")).as_deref(),
        Some("beta")
    );
    assert_eq!(
        rust(files(
            "rust-toolchain.toml",
            "[toolchain]\ncomponents = []\n"
        )),
        None
    );
}

/// A project of the given files, with a lockfile.
fn cargo_project(files: &[(&str, &str)]) -> MemoryBundle {
    files.iter().fold(
        MemoryBundle::new().with_file("Cargo.lock", "version = 4\n"),
        |b, (p, c)| b.with_file(*p, *c),
    )
}

const MAIN: &str = "fn main() {}\n";

fn package(name: &str, extra: &str) -> String {
    format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n{extra}")
}

/// What a Rust type plans: the command it runs and its environment.
fn rust_plan(
    bundle: &MemoryBundle,
    content_type: &str,
    settings: &[(&str, &str)],
) -> openseat_types::Result<Planned> {
    common::plan_any(&all_types(), content_type, bundle, settings).map(|plan| match plan {
        openseat_types::plan::VersionPlan::Service(plan) => Planned {
            command: plan.launch.command,
            environment: plan.environment,
        },
        openseat_types::plan::VersionPlan::Job(plan) => Planned {
            command: plan.run.command,
            environment: plan.environment.unwrap(),
        },
    })
}

#[derive(Debug)]
struct Planned {
    command: Vec<String>,
    environment: EnvironmentPlan,
}

fn detected_types(bundle: &MemoryBundle) -> Vec<String> {
    all_types()
        .detect(bundle)
        .into_iter()
        .map(|m| m.content_type)
        .collect()
}

#[test]
fn a_member_pattern_a_dependency_table_and_a_rename_are_read_as_cargo_reads_them() {
    // `members = ["crates/*"]`, and a dependency written as a table.
    let wild = cargo_project(&[
        ("Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n"),
        ("crates/a/Cargo.toml", &package("a", "")),
        ("crates/a/src/main.rs", MAIN),
        (
            "crates/web/Cargo.toml",
            &package("web", "\n[dependencies.axum]\nversion = \"0.8\"\n"),
        ),
        ("crates/web/src/main.rs", MAIN),
    ]);
    assert_eq!(detected_types(&wild), ["rust", "script-rust"]);
    let plan = rust_plan(&wild, "rust", &[("package", "web")]).unwrap();
    assert_eq!(plan.command, ["{env}/bin/web"]);
    // A renamed dependency, and one inherited from the workspace.
    for dependencies in [
        "web-lib = { package = \"axum\", version = \"0.8\" }",
        "axum = { workspace = true }",
        "axum.workspace = true",
    ] {
        let bundle = cargo_project(&[
            (
                "Cargo.toml",
                &package("app", &format!("\n[dependencies]\n{dependencies}\n")),
            ),
            ("src/main.rs", MAIN),
        ]);
        assert_eq!(detected_types(&bundle)[0], "rust", "{dependencies}");
    }
    // `./web` and `web/` are the directory `web`.
    for member in ["./web", "web/"] {
        let bundle = cargo_project(&[
            (
                "Cargo.toml",
                &format!("[workspace]\nmembers = [\"{member}\"]\n"),
            ),
            (
                "web/Cargo.toml",
                &package("web", "\n[dependencies]\nwarp = \"0.3\"\n"),
            ),
            ("web/src/main.rs", MAIN),
        ]);
        assert_eq!(detected_types(&bundle)[0], "rust", "{member}");
    }
    // A workspace of no package of its own and no member that has one.
    let empty = cargo_project(&[("Cargo.toml", "[workspace]\nmembers = []\n")]);
    for content_type in ["rust", "script-rust"] {
        let e = rust_plan(&empty, content_type, &[]).unwrap_err();
        assert_eq!(e.code, ErrorCode::PlanInvalidProjectFile);
    }
    // A package of its own beside members: the root one is the default.
    let both = cargo_project(&[
        (
            "Cargo.toml",
            &format!(
                "{}\n[workspace]\nmembers = [\"tool\"]\n",
                package("root", "")
            ),
        ),
        ("src/main.rs", MAIN),
        ("tool/Cargo.toml", &package("tool", "")),
        ("tool/src/main.rs", MAIN),
    ]);
    assert_eq!(
        rust_plan(&both, "script-rust", &[]).unwrap().command,
        ["{env}/bin/root"]
    );
    assert_eq!(
        rust_plan(&both, "script-rust", &[("package", "tool")])
            .unwrap()
            .command,
        ["{env}/bin/tool"]
    );
}

#[test]
fn a_bin_that_names_the_main_file_is_one_program_and_autobins_can_be_off() {
    let main_named = cargo_project(&[
        (
            "Cargo.toml",
            &package(
                "hello",
                "\n[[bin]]\nname = \"greeter\"\npath = \"src/main.rs\"\n",
            ),
        ),
        ("src/main.rs", MAIN),
    ]);
    assert_eq!(
        rust_plan(&main_named, "script-rust", &[]).unwrap().command,
        ["{env}/bin/greeter"]
    );
    let off = cargo_project(&[
        (
            "Cargo.toml",
            &package(
                "hello",
                "autobins = false\n\n[[bin]]\nname = \"one\"\npath = \"src/bin/x.rs\"\n",
            ),
        ),
        ("src/main.rs", MAIN),
        ("src/bin/x.rs", MAIN),
        ("src/bin/y.rs", MAIN),
    ]);
    assert_eq!(
        rust_plan(&off, "script-rust", &[]).unwrap().command,
        ["{env}/bin/one"]
    );
    // The minimum version of the workspace.
    let inherited = cargo_project(&[
        (
            "Cargo.toml",
            &format!(
                "{}\n[workspace.package]\nrust-version = \"1.88\"\n",
                package("hello", "rust-version.workspace = true\n")
            ),
        ),
        ("src/main.rs", MAIN),
    ]);
    match rust_plan(&inherited, "script-rust", &[])
        .unwrap()
        .environment
    {
        EnvironmentPlan::RustCargo { rust, .. } => assert_eq!(rust.as_deref(), Some(">=1.88")),
        other => panic!("{other:?}"),
    }
}

#[test]
fn what_the_publisher_wrote_wrongly_is_the_publishers_to_fix() {
    let project = |extra: &[(&str, &str)]| {
        let mut files = vec![
            ("Cargo.toml", package("hello", "")),
            ("src/main.rs", MAIN.to_owned()),
        ];
        files.extend(extra.iter().map(|(p, c)| (*p, (*c).to_owned())));
        files.iter().fold(
            MemoryBundle::new().with_file("Cargo.lock", "version = 4\n"),
            |b, (p, c)| b.with_file(*p, c.as_str()),
        )
    };
    let invalid = |bundle: &MemoryBundle, settings: &[(&str, &str)], word: &str| {
        for content_type in ["rust", "script-rust"] {
            let e = rust_plan(bundle, content_type, settings).unwrap_err();
            assert_eq!(
                e.code,
                ErrorCode::PlanInvalidProjectFile,
                "{word}: {}",
                e.message
            );
            assert!(e.message.contains(word), "{word} is not in: {}", e.message);
        }
    };
    let plain = project(&[]);
    for (settings, word) in [
        (vec![("bin", "-x")], "`[runtime] bin`"),
        (vec![("bin", "a b")], "`[runtime] bin`"),
        (vec![("package", "--x")], "`[runtime] package`"),
        (vec![("features", "a,,b")], "`[runtime] features`"),
        (vec![("features", "a/b/c")], "`[runtime] features`"),
        (vec![("profile", "-x")], "`[runtime] profile`"),
        (vec![("rust", "1.9 7")], "`[runtime] rust`"),
    ] {
        invalid(&plain, &settings, word);
    }
    // A program named by a file name.
    invalid(
        &project(&[("src/bin/my tool.rs", MAIN)]).clone(),
        &[("bin", "-x")],
        "bin",
    );
    let odd = cargo_project(&[
        ("Cargo.toml", &package("hello", "")),
        ("src/bin/my tool.rs", MAIN),
    ]);
    invalid(&odd, &[], "src/bin/my tool.rs");
    // A toolchain file that names a channel Cargo.toml cannot take here.
    for (file, text, word) in [
        (
            "rust-toolchain.toml",
            "[toolchain]\nchannel = \"stable-x86_64-unknown-linux-gnu\"\n",
            "`rust-toolchain.toml` channel",
        ),
        (
            "rust-toolchain",
            "stable x\n",
            "first line of `rust-toolchain`",
        ),
    ] {
        invalid(&project(&[(file, text)]), &[], word);
    }
    // The health path follows the rule of probe paths.
    for health in ["healthz", "//x", "/\u{e9}", "/a b", "/a\u{1}"] {
        let e = rust_plan(&plain, "rust", &[("health", health)]).unwrap_err();
        assert_eq!(e.code, ErrorCode::PlanInvalidProjectFile, "{health:?}");
        assert!(e.message.contains("health"), "{}", e.message);
    }
    let e = rust_plan(
        &plain,
        "rust",
        &[("health", &format!("/{}", "a".repeat(1024)))],
    )
    .unwrap_err();
    assert_eq!(e.code, ErrorCode::PlanInvalidProjectFile);
    rust_plan(&plain, "rust", &[("health", "/healthz?x=1")]).unwrap();
    // `.` is not a vendor directory.
    let e = rust_plan(&plain, "rust", &[("vendor", ".")]).unwrap_err();
    assert_eq!(e.code, ErrorCode::PlanInvalidProjectFile);
    assert!(e.message.contains("vendor"), "{}", e.message);
}

/// Every refusal of `rust_cargo(...)` arguments in the Hub, met with a value
/// that comes from a bundle, must reach the publisher as
/// `invalid_project_file` through both built-in types, and never as the
/// operator's `script_error`. When a rule is added to the Hub's check, a
/// case is added here.
#[test]
fn every_refusal_of_rust_cargo_is_met_by_the_built_ins_with_a_project_error() {
    let base = || cargo_project(&[("Cargo.toml", &package("hello", "")), ("src/main.rs", MAIN)]);
    let long = "a".repeat(65);
    let many = (0..65)
        .map(|n| format!("f{n}"))
        .collect::<Vec<_>>()
        .join(",");
    let settings: Vec<(&str, String)> = vec![
        ("bin", "-x".into()),
        ("bin", "a b".into()),
        ("bin", long.clone()),
        ("bin", "a/b".into()),
        ("package", "--x".into()),
        ("package", long.clone()),
        ("features", "a,,b".into()),
        ("features", "a/b/c".into()),
        ("features", "-x".into()),
        ("features", many),
        ("profile", "test".into()),
        ("profile", "bench".into()),
        ("profile", "-x".into()),
        ("profile", "a b".into()),
        ("rust", "1.97 ".into()),
        ("rust", "stable_x".into()),
        ("rust", "stable-x86_64-unknown-linux-gnu".into()),
        ("rust", long.clone()),
        ("rust", "\u{e9}".into()),
        ("vendor", ".".into()),
    ];
    for (key, value) in &settings {
        for content_type in ["rust", "script-rust"] {
            let e = rust_plan(&base(), content_type, &[(*key, value.as_str())])
                .expect_err(&format!("{key}={value:?}"));
            assert_ne!(
                e.code,
                ErrorCode::PlanScriptError,
                "{key}={value:?}: {}",
                e.message
            );
            assert_eq!(
                e.code,
                ErrorCode::PlanInvalidProjectFile,
                "{key}={value:?}: {}",
                e.message
            );
        }
    }
    // Values from files of the bundle.
    for (file, text) in [
        (
            "rust-toolchain.toml",
            "[toolchain]\nchannel = \"stable-x86_64-unknown-linux-gnu\"\n",
        ),
        ("rust-toolchain.toml", "[toolchain]\nchannel = \"a b\"\n"),
        ("rust-toolchain", "stable_x\n"),
        ("src/bin/my tool.rs", MAIN),
        ("src/bin/-x.rs", MAIN),
    ] {
        let bundle = if file.starts_with("src/bin") {
            cargo_project(&[("Cargo.toml", &package("hello", "")), (file, text)])
        } else {
            cargo_project(&[
                ("Cargo.toml", &package("hello", "")),
                ("src/main.rs", MAIN),
                (file, text),
            ])
        };
        for content_type in ["rust", "script-rust"] {
            let e = rust_plan(&bundle, content_type, &[]).expect_err(file);
            assert_eq!(
                e.code,
                ErrorCode::PlanInvalidProjectFile,
                "{file}: {}",
                e.message
            );
        }
    }
    // A minimum version that is not a version.
    let bundle = cargo_project(&[
        (
            "Cargo.toml",
            &package("hello", "rust-version = \"1.9 7\"\n"),
        ),
        ("src/main.rs", MAIN),
    ]);
    for content_type in ["rust", "script-rust"] {
        let e = rust_plan(&bundle, content_type, &[]).unwrap_err();
        assert_eq!(e.code, ErrorCode::PlanInvalidProjectFile, "{}", e.message);
    }
}

#[test]
fn a_very_long_list_of_members_and_a_long_pattern_do_not_end_the_plan() {
    let members: Vec<String> = (0..500).map(|n| format!("\"m{n}\"")).collect();
    let long = "x".repeat(300);
    let bundle = cargo_project(&[
        (
            "Cargo.toml",
            &format!(
                "{}\n[workspace]\nmembers = [{}, \"{long}\", \"{long}/**/y\", \"a/**\", \"../x\", \"\", \".\"]\n",
                package("root", ""),
                members.join(", ")
            ),
        ),
        ("src/main.rs", MAIN),
    ]);
    assert_eq!(detected_types(&bundle), ["script-rust"]);
    assert_eq!(
        rust_plan(&bundle, "script-rust", &[]).unwrap().command,
        ["{env}/bin/root"]
    );
}

/// The plans of the Rust fixtures as the release before the setting `binary`
/// stored them, byte for byte.
#[test]
fn a_project_without_binary_plans_what_it_planned() {
    /// A fixture, a type and the settings.
    type Case = (
        &'static str,
        &'static str,
        &'static [(&'static str, &'static str)],
    );
    let cases: &[Case] = &[
        ("rust-std", "rust", &[]),
        ("rust-std", "rust", &[("health", "/healthz")]),
        ("rust-std", "script-rust", &[]),
        (
            "rust-std",
            "script-rust",
            &[
                ("features", "a, b"),
                ("default_features", "false"),
                ("profile", "dev"),
                ("rust", ">=1.85"),
                ("vendor", "vendor"),
            ],
        ),
        (
            "rust-std",
            "rust",
            &[("profile", "release"), ("default_features", "true")],
        ),
        ("rust-cli-reqwest", "script-rust", &[]),
        ("rust-toolchain-file", "rust", &[]),
        ("rust-two-bins", "script-rust", &[("bin", "two")]),
        (
            "rust-workspace",
            "rust",
            &[("package", "web"), ("bin", "web-server")],
        ),
    ];
    let mut plans = serde_json::Map::new();
    for (case, content_type, settings) in cases {
        let plan = common::plan_any(&all_types(), content_type, &bundle(case), settings).unwrap();
        plans.insert(
            format!("{case} as {content_type} with {settings:?}"),
            Value::from(serde_json::to_string(&plan).unwrap()),
        );
    }
    assert_eq!(plans.len(), cases.len());
    assert_snapshot(".", "plans-rust-without-binary.json", &plans.into());
}

/// A project with a finished program and nothing that Cargo reads.
fn with_program(path: &str) -> MemoryBundle {
    MemoryBundle::new()
        .with_file("openseat.toml", "schema_version = 1\n")
        .with_listed(path, 6_500_000, 0o755)
}

#[test]
fn a_binary_setting_plans_an_uploaded_program() {
    let bundle = with_program("dist/hello");
    let expected = EnvironmentPlan::PrebuiltBinary {
        path: "dist/hello".to_owned(),
        checked: None,
    };
    for content_type in ["rust", "script-rust"] {
        let planned = rust_plan(&bundle, content_type, &[("binary", "dist/hello")]).unwrap();
        assert_eq!(planned.environment, expected, "{content_type}");
        assert_eq!(planned.command, ["{env}/bin/hello"], "{content_type}");
    }
    // The program is started and checked as a built one is.
    let built = plan(&all_types(), "rust", &self::bundle("rust-std"), &[]).unwrap();
    let uploaded = plan(&all_types(), "rust", &bundle, &[("binary", "dist/hello")]).unwrap();
    assert_eq!(
        uploaded,
        Plan {
            environment: expected,
            ..built
        }
    );
    // `health` is still used, and its rule holds.
    let healthy = plan(
        &all_types(),
        "rust",
        &bundle,
        &[("binary", "dist/hello"), ("health", "/healthz")],
    )
    .unwrap();
    for check in [Some(healthy.readiness), healthy.health] {
        let Some(Readiness::HttpGet {
            path,
            expect_status,
            ..
        }) = check
        else {
            panic!("no health check")
        };
        assert_eq!((path.as_str(), expect_status), ("/healthz", vec![200]));
    }
    let e = rust_plan(
        &bundle,
        "rust",
        &[("binary", "dist/hello"), ("health", "healthz")],
    )
    .unwrap_err();
    assert_eq!(e.code, ErrorCode::PlanInvalidProjectFile, "{}", e.message);
    // Source beside the program is not read, not even where it is broken.
    let beside = with_program("hello-1.2").with_file("Cargo.toml", "not toml ][");
    let planned = rust_plan(&beside, "rust", &[("binary", "hello-1.2")]).unwrap();
    assert_eq!(planned.command, ["{env}/bin/hello-1.2"]);
    // Without the setting, a program in the bundle changes nothing.
    let e = rust_plan(&bundle, "rust", &[]).unwrap_err();
    assert_eq!(e.code, ErrorCode::PlanLockfileMissing, "{}", e.message);
}

#[test]
fn a_binary_with_a_build_setting_is_refused() {
    // Each one also with the value that is its default: the file sets it,
    // and it would do nothing.
    let settings = [
        ("package", "web"),
        ("bin", "hello"),
        ("features", "a"),
        ("default_features", "true"),
        ("default_features", "false"),
        ("profile", "release"),
        ("profile", "dev"),
        ("rust", "1.97"),
        ("vendor", "vendor"),
    ];
    for content_type in ["rust", "script-rust"] {
        for (key, value) in settings {
            let e = rust_plan(
                &with_program("dist/hello"),
                content_type,
                &[("binary", "dist/hello"), (key, value)],
            )
            .expect_err(key);
            assert_eq!(e.code, ErrorCode::PlanInvalidProjectFile, "{}", e.message);
            assert!(
                e.message.contains(&format!("`{key}`")) && e.message.contains("`[runtime] binary`"),
                "{key}: {}",
                e.message
            );
        }
        // Several are named together. `health` is never one of them.
        let mut given = vec![("binary", "dist/hello"), ("rust", "1.97"), ("bin", "x")];
        if content_type == "rust" {
            given.push(("health", "/healthz"));
        }
        let e = rust_plan(&with_program("dist/hello"), content_type, &given).unwrap_err();
        assert!(e.message.contains("`bin`, `rust`"), "{}", e.message);
        assert!(!e.message.contains("health"), "{}", e.message);
    }
}

#[test]
fn a_binary_that_is_not_in_the_bundle_is_refused() {
    for content_type in ["rust", "script-rust"] {
        // `dist` is a directory of the bundle and no file of it.
        for path in ["target/release/hello", "dist"] {
            let e = rust_plan(
                &with_program("dist/hello"),
                content_type,
                &[("binary", path)],
            )
            .expect_err(path);
            assert_eq!(e.code, ErrorCode::PlanInvalidProjectFile, "{}", e.message);
            assert!(e.message.contains(&format!("`{path}`")), "{}", e.message);
            assert!(
                e.message.contains("`target/` may be left out"),
                "{}",
                e.message
            );
        }
    }
}

/// Every refusal of `prebuilt_binary(...)` in the Hub reaches the publisher
/// as `invalid_project_file` through both built-in types, also where the
/// bundle has a file of that name. When a rule is added to
/// `uploaded_path_refused`, a case is added here.
#[test]
fn every_refusal_of_prebuilt_binary_is_met_by_the_built_ins_with_a_project_error() {
    let long_name = "a".repeat(65);
    let long_path = format!("{}hello", "d/".repeat(254));
    for path in [
        ".",
        "/bin/true",
        "../hello",
        "dist//hello",
        "dist/",
        "dist/a b",
        "dist/-x",
        "dist/.hello",
        "dist/hello.",
        long_name.as_str(),
        long_path.as_str(),
    ] {
        for content_type in ["rust", "script-rust"] {
            let e =
                rust_plan(&with_program(path), content_type, &[("binary", path)]).expect_err(path);
            assert_eq!(
                e.code,
                ErrorCode::PlanInvalidProjectFile,
                "{path}: {}",
                e.message
            );
            assert!(
                e.message.contains("`[runtime] binary"),
                "{path}: {}",
                e.message
            );
        }
    }
    // The longest name and path that are accepted.
    let name = "a".repeat(64);
    let path = format!("{}{name}", "d/".repeat(224));
    assert_eq!(path.len(), 512);
    let planned = rust_plan(&with_program(&path), "rust", &[("binary", &path)]).unwrap();
    assert_eq!(planned.command, [format!("{{env}}/bin/{name}")]);
}

/// A small Elixir project: a `mix.exs` with these lines of aliases, a lock
/// that names Bandit, and further files.
fn elixir_project(aliases: &str, files: &[(&str, &str)]) -> MemoryBundle {
    let mix = format!(
        "defmodule Hello.MixProject do\n  defp aliases do\n    [\n{aliases}\n    ]\n  end\nend\n"
    );
    let mut bundle = MemoryBundle::new()
        .with_file("mix.exs", mix)
        .with_file("mix.lock", locked(&["bandit"]));
    for (path, text) in files {
        bundle = bundle.with_file(*path, *text);
    }
    bundle
}

/// The text of a `mix.lock` with these packages.
fn locked(names: &[&str]) -> String {
    let lines: String = names
        .iter()
        .map(|name| {
            format!("  \"{name}\": {{:hex, :{name}, \"1.0.0\", \"aa\", [:mix], [{{:plug, \"~> 1.0\", [hex: :plug, repo: \"hexpm\", optional: false]}}, {{:phoenix, \"~> 1.7\", [hex: :phoenix, repo: \"hexpm\", optional: true]}}], \"hexpm\", \"bb\"}},\n")
        })
        .collect();
    format!("%{{\n{lines}}}\n")
}

/// The options of an Elixir project's environment.
struct Mix {
    elixir: Option<String>,
    tool_versions: Option<String>,
    release: Option<String>,
    assets: Option<String>,
}

fn elixir(bundle: &MemoryBundle, settings: &[(&str, &str)]) -> openseat_types::Result<Mix> {
    match plan(&all_types(), "elixir", bundle, settings)?.environment {
        EnvironmentPlan::ElixirMix {
            lockfile,
            elixir,
            tool_versions,
            release,
            assets,
        } => {
            assert_eq!(lockfile, "mix.lock");
            Ok(Mix {
                elixir,
                tool_versions,
                release,
                assets,
            })
        }
        other => panic!("not an Elixir environment: {other:?}"),
    }
}

const DEPLOY: &str = "      \"assets.deploy\": [\"phx.digest\"]";

#[test]
fn elixir_is_detected_by_its_web_library() {
    let with_lock = |lock: String| {
        MemoryBundle::new()
            .with_file("mix.exs", "defmodule Hello.MixProject do\nend\n")
            .with_file("mix.lock", lock)
    };
    for (names, reason) in [
        (&["phoenix"][..], "mix.lock names phoenix"),
        (&["bandit", "jason"], "mix.lock names bandit"),
        (&["jason", "plug_cowboy"], "mix.lock names plug_cowboy"),
        (&["bandit", "phoenix"], "mix.lock names phoenix"),
    ] {
        let found = all_types().detect(&with_lock(locked(names)));
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].content_type, "elixir");
        assert_eq!(found[0].priority, 0);
        assert_eq!(found[0].reason, reason);
    }
    // The dependencies of a package are no entries, and neither is a package
    // whose name only holds one of the names.
    for names in [&["jason"][..], &["phoenix_html", "plug", "my_bandit"], &[]] {
        let found = detected_types(&with_lock(locked(names)));
        assert!(found.is_empty(), "{names:?}: {found:?}");
    }
    // An entry begins its line, or stands behind the `%{` that does: a
    // comment, or a text inside another entry, is none.
    for (lock, found) in [
        ("%{\n\t\"phoenix\": {:hex}\n}\n", true),
        ("%{\r\n  \"phoenix\": {:hex},\r\n}\r\n", true),
        ("%{\"phoenix\": {:hex}}", true),
        ("  %{ \"phoenix\": {:hex}}", true),
        ("%{\n  # \"phoenix\": {:hex},\n}\n", false),
        ("# %{\"phoenix\": {:hex}}\n%{\n}\n", false),
        ("%{\n  \"jason\": {:hex}, # \"phoenix\": {:hex}\n}\n", false),
    ] {
        let types = detected_types(&with_lock(lock.to_owned()));
        assert_eq!(types == ["elixir"], found, "{lock}");
    }
    // Both files are at the root.
    for (exs, lock) in [("mix.exs", "x/mix.lock"), ("x/mix.exs", "mix.lock")] {
        let bundle = MemoryBundle::new()
            .with_file(exs, "")
            .with_file(lock, locked(&["phoenix"]));
        assert!(detected_types(&bundle).is_empty(), "{exs} {lock}");
    }
    // An umbrella project has both there too.
    assert_eq!(detected_types(&bundle("elixir-umbrella")), ["elixir"]);
}

/// A NIF in Rust has its Cargo.toml below `native/`, and a Rust project may
/// hold an Elixir client: what is at the root decides.
#[test]
fn a_project_of_rust_and_elixir_is_what_its_root_says() {
    let cargo = "[package]\nname = \"web\"\nversion = \"0.1.0\"\n[dependencies]\naxum = \"0.8\"\n";
    let rust = MemoryBundle::new()
        .with_file("Cargo.toml", cargo)
        .with_file("Cargo.lock", "version = 4\n")
        .with_file("client/mix.exs", "")
        .with_file("client/mix.lock", locked(&["phoenix"]));
    assert_eq!(detected_types(&rust), ["rust", "script-rust"]);

    let nif = elixir_project("", &[("native/fast/Cargo.toml", cargo)]);
    assert_eq!(detected_types(&nif), ["elixir"]);

    // Both at the root. The two services fit equally well, so both are
    // offered, and `openseat init` asks.
    let both = elixir_project(
        "",
        &[("Cargo.toml", cargo), ("Cargo.lock", "version = 4\n")],
    );
    let found = all_types().detect(&both);
    let names: Vec<(&str, i32)> = found
        .iter()
        .map(|m| (m.content_type.as_str(), m.priority))
        .collect();
    assert_eq!(names, [("elixir", 0), ("rust", 0), ("script-rust", -10)]);
    // A Cargo workspace for the NIFs alone names no web framework.
    let workspace = "[workspace]\nmembers = [\"native/fast\"]\n";
    let nifs = elixir_project("", &[("Cargo.toml", workspace)]);
    assert_eq!(detected_types(&nifs), ["elixir", "script-rust"]);
}

#[test]
fn the_plan_of_a_phoenix_project() {
    let plan = check("elixir-phoenix", "elixir", &[]);
    assert_eq!(plan.slot_unit, SlotUnit::Session);
    assert_eq!(
        plan.environment,
        EnvironmentPlan::ElixirMix {
            lockfile: "mix.lock".into(),
            elixir: None,
            tool_versions: Some("1.18.2-otp-27".into()),
            release: None,
            assets: Some("assets.deploy".into()),
        }
    );
    assert_eq!(
        command(&plan, &placeholders()),
        ["/var/lib/openseat/envs/e1/bin/openseat-release", "start"]
    );
    assert_eq!(
        plan.readiness,
        Readiness::HttpGet {
            path: "/".into(),
            expect_status: vec![200, 204, 301, 302, 303, 307, 308, 401, 403, 404],
            interval: "500ms".parse().unwrap(),
            timeout: None,
        }
    );
    assert!(plan.health.is_none());
    assert!(plan.routing.websocket);

    // One instance unless the project says otherwise (EL-15, EL-25).
    let effective = |settings: SpaceSettings| {
        resolve(
            &settings,
            &plan.defaults,
            &ServerDefaults::default(),
            &OperatorLimits::default(),
        )
        .unwrap()
    };
    let mut own = SpaceSettings::default();
    assert_eq!(effective(own.clone()).max_instances, 1);
    assert_eq!(effective(own.clone()).slots_per_instance, 100);
    own.capacity.max_instances = Some(4);
    assert_eq!(effective(own).max_instances, 4);

    check("elixir-umbrella", "elixir", &[("release", "shop")]);
}

#[test]
fn an_elixir_project_says_which_path_is_its_health() {
    let bundle = bundle("elixir-plug");
    let at = |path| {
        plan(&all_types(), "elixir", &bundle, &[("health", path)])
            .map(|plan| (plan.readiness, plan.health))
    };
    let probe = |interval: &str, timeout: Option<&str>| Readiness::HttpGet {
        path: "/healthz?x=1".into(),
        expect_status: vec![200],
        interval: interval.parse().unwrap(),
        timeout: timeout.map(|t| t.parse().unwrap()),
    };
    assert_eq!(
        at("/healthz?x=1").unwrap(),
        (probe("500ms", None), Some(probe("10s", Some("2s"))))
    );
    let long = format!("/{}", "a".repeat(1024));
    for bad in ["healthz", "//x", "/a b", "/\u{e9}", &long] {
        let e = at(bad).unwrap_err();
        assert_eq!(e.code, ErrorCode::PlanInvalidProjectFile, "{bad}");
        assert!(e.message.contains("`[runtime] health"), "{}", e.message);
    }
}

#[test]
fn assets_are_built_only_where_mix_exs_names_the_task() {
    let assets = |bundle: &MemoryBundle, settings: &[(&str, &str)]| {
        elixir(bundle, settings).map(|mix| mix.assets)
    };
    let task = |name: &str| -> openseat_types::Result<_> { Ok(Some(name.to_owned())) };
    let with = elixir_project(DEPLOY, &[]);
    let without = elixir_project("      setup: [\"deps.get\"]", &[]);
    assert_eq!(assets(&with, &[]), task("assets.deploy"));
    assert_eq!(assets(&without, &[]), Ok(None));
    // Turned off.
    assert_eq!(assets(&with, &[("assets", "")]), Ok(None));
    assert_eq!(assets(&without, &[("assets", "")]), Ok(None));

    // An umbrella project names it in the application that has it (EL-28),
    // and only directly below `apps/`.
    let app = format!("[\n{DEPLOY}\n]\n");
    for (path, found) in [
        ("apps/web/mix.exs", true),
        ("apps/web/deps/x/mix.exs", false),
        ("deps/x/mix.exs", false),
        ("web/mix.exs", false),
        ("apps/web/lib/mix.exs", false),
    ] {
        let bundle = elixir_project("", &[(path, &app)]);
        assert_eq!(assets(&bundle, &[]).unwrap().is_some(), found, "{path}");
    }

    // A task of the project's own, as Elixir writes its keys: a name with a
    // dot is quoted, and one without need not be.
    for (aliases, name) in [
        ("      \"web.build\": [\"x\"]", "web.build"),
        ("      \"web.build\" => [\"x\"]", "web.build"),
        ("      build_web: [\"x\"]", "build_web"),
        ("      [build_web: [\"x\"]]", "build_web"),
        ("      \"build_web\": [\"x\"]", "build_web"),
        ("      a: 1,build_web: 2", "build_web"),
        ("      build_web:\n        [\"x\"]", "build_web"),
        ("      build_web:\r\n        [\"x\"]", "build_web"),
        ("      build_web:\t[\"x\"]", "build_web"),
    ] {
        let bundle = elixir_project(aliases, &[]);
        assert_eq!(
            assets(&bundle, &[("assets", name)]),
            task(name),
            "{aliases}"
        );
    }

    // One that is set and not named is a mistake, also the usual one.
    for (aliases, name) in [
        ("", "assets.deploy"),
        (DEPLOY, "assets.build"),
        ("      \"assets.deploy.all\": []", "assets.deploy"),
        ("      rebuild_web: []", "build_web"),
    ] {
        let e = assets(&elixir_project(aliases, &[]), &[("assets", name)]).unwrap_err();
        assert_eq!(e.code, ErrorCode::PlanInvalidProjectFile, "{aliases}");
        assert!(
            e.message.contains("`[runtime] assets`") && e.message.contains(&format!("`{name}`")),
            "{}",
            e.message
        );
    }
}

/// A `mix.exs` that cannot be read may name the task: the page would lose
/// its style sheets without a word.
#[test]
fn a_mix_exs_that_cannot_be_read_is_refused_unless_the_assets_are_off() {
    let unreadable =
        |path: &str| elixir_project("", &[(path, "")]).with_file(path, vec![0xff, 0xfe]);
    for path in ["mix.exs", "apps/web/mix.exs"] {
        let e = elixir(&unreadable(path), &[]).err().expect(path);
        assert_eq!(e.code, ErrorCode::PlanInvalidProjectFile);
        assert!(e.message.contains(&format!("`{path}`")), "{}", e.message);
        assert_eq!(
            elixir(&unreadable(path), &[("assets", "")]).unwrap().assets,
            None
        );
    }
    let large = elixir_project("", &[("apps/web/mix.exs", &"#".repeat(1024 * 1024 + 1))]);
    let e = elixir(&large, &[]).err().unwrap();
    assert!(e.message.contains("larger than 1024 KiB"), "{}", e.message);
    // Named elsewhere, the task is known.
    let named = elixir_project(DEPLOY, &[]).with_file("apps/web/mix.exs", vec![0xff]);
    assert_eq!(
        elixir(&named, &[]).unwrap().assets.as_deref(),
        Some("assets.deploy")
    );
}

#[test]
fn an_elixir_project_without_its_lockfile_or_mix_exs_is_refused() {
    for (path, missing) in [("mix.exs", "mix.lock"), ("mix.lock", "mix.exs")] {
        let bundle = MemoryBundle::new()
            .with_file(path, "")
            .with_file("apps/a/mix.exs", "");
        let e = elixir(&bundle, &[]).err().unwrap();
        assert_eq!(e.code, ErrorCode::PlanLockfileMissing);
        assert!(e.message.contains(missing), "{}", e.message);
    }
}

#[test]
fn the_elixir_version_is_the_setting_and_then_that_of_tool_versions() {
    let bundle = |text: &str| elixir_project("", &[(".tool-versions", text)]);
    let versions = |bundle: &MemoryBundle, settings: &[(&str, &str)]| {
        let mix = elixir(bundle, settings).unwrap();
        (mix.elixir, mix.tool_versions)
    };
    let both = bundle("erlang 27.2\nelixir 1.18.2-otp-27\n");
    assert_eq!(versions(&both, &[]), (None, Some("1.18.2-otp-27".into())));
    assert_eq!(
        versions(&both, &[("elixir", "1.17")]),
        (Some("1.17".into()), None)
    );
    assert_eq!(versions(&elixir_project("", &[]), &[]), (None, None));
    // The setting also wins over a file that says nothing usable.
    let broken = bundle("elixir 1.18`\n");
    let e = elixir(&broken, &[]).err().unwrap();
    assert_eq!(e.code, ErrorCode::PlanInvalidProjectFile);
    assert!(e.message.contains(".tool-versions"), "{}", e.message);
    versions(&broken, &[("elixir", "1.18.4")]);
}

#[test]
fn a_value_no_elixir_project_can_have_is_a_fault_of_the_project_file() {
    let long = "a".repeat(65);
    for (key, bad) in [
        ("release", "--eval"),
        ("release", "Hello"),
        ("release", "a b"),
        ("release", "a.b"),
        ("release", "a-b"),
        ("release", "1a"),
        ("release", "\u{e9}"),
        ("release", ""),
        ("release", long.as_str()),
        ("assets", "--all"),
        ("assets", "Assets.deploy"),
        ("assets", ".deploy"),
        ("assets", "assets deploy"),
        ("assets", long.as_str()),
        ("elixir", "latest"),
        ("elixir", ""),
        ("migrate", ""),
        ("health", ""),
        ("package", "x"),
    ] {
        // The task stands in `mix.exs`, so that it is not refused for that.
        let bundle = elixir_project(&format!("      \"{bad}\": []"), &[]);
        let e = elixir(&bundle, &[(key, bad)])
            .err()
            .unwrap_or_else(|| panic!("{key} {bad}"));
        assert_eq!(e.code, ErrorCode::PlanInvalidProjectFile, "{key} {bad}");
        assert!(
            e.message.contains(&format!("`[runtime] {key}")),
            "{}",
            e.message
        );
    }
    let longest = "a".repeat(64);
    let mix = elixir(
        &elixir_project(&format!("{longest}: []"), &[]),
        &[("release", &longest), ("assets", &longest)],
    )
    .unwrap();
    assert_eq!(
        (mix.release, mix.assets),
        (Some(longest.clone()), Some(longest))
    );
}

/// The function is one word of the command that a deployment runs once
/// (EL5), and is checked, because `eval` runs any Elixir it is given.
#[test]
fn a_migration_is_the_name_of_a_function_and_nothing_else() {
    let bundle = bundle("elixir-phoenix");
    let refused = |value: &str| {
        let e = elixir(&bundle, &[("migrate", value)]).err().expect(value);
        assert_eq!(e.code, ErrorCode::PlanInvalidProjectFile, "{value}");
        assert!(e.message.contains("`[runtime] migrate`"), "{}", e.message);
        e.message
    };
    let given = |settings: &[(&str, &str)]| {
        plan(&all_types(), "elixir", &bundle, settings)
            .unwrap()
            .before_start
    };
    assert_eq!(given(&[]), None);
    // 200 characters, and one more.
    let longest = format!("A.{}", "a".repeat(198));
    let long = format!("{longest}a");
    for good in [
        "Hello.Release.migrate",
        "Release.migrate",
        "A1.B_c._run2",
        "A.up!",
        "A.ok?",
        &longest,
    ] {
        assert_eq!(
            given(&[("migrate", good)]),
            Some(
                ["{env}/bin/openseat-release", "eval", good]
                    .map(str::to_owned)
                    .to_vec()
            )
        );
    }
    for bad in [
        "migrate",
        "Hello.Release",
        "hello.migrate",
        "Hello..migrate",
        ".migrate",
        "Hello.",
        "Hello.Release.migrate()",
        "Hello.Release.migrate; System.halt",
        "Hello.Release.Migrate",
        "Hello.release.migrate",
        "Hello.mi!grate",
        "Hello.!",
        "Hello.1up",
        "1Hello.up",
        "H\u{e9}llo.up",
        "Hello.\u{e9}",
        ":hello.up",
        &long,
    ] {
        let message = refused(bad);
        assert!(message.contains("Module.function"), "{bad}: {message}");
        assert!(message.len() < 400, "{}", message.len());
    }
}
