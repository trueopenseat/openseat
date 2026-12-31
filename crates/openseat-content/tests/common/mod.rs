//! Shared by the test files.
#![allow(dead_code)]

use openseat_content::{
    BuiltinOptions, DefinitionSource, Limits, MemoryBundle, Platform, Registry, SpaceInfo,
};
use openseat_types::plan::Plan;
use openseat_types::ports::{BundleFacts, FileEntry};
use openseat_types::project::RuntimeTable;
use std::path::PathBuf;
use std::sync::Mutex;

pub fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

/// The bundle of a fixture.
pub fn bundle(case: &str) -> MemoryBundle {
    let path = fixtures().join(case).join("files.json");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    MemoryBundle::from_json(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// Every built-in type.
pub fn all_types() -> Registry {
    Registry::builtin_with(BuiltinOptions {
        limits: Limits::default(),
    })
    .unwrap()
}

pub fn space() -> SpaceInfo {
    SpaceInfo {
        name: "demo".to_owned(),
        base_path: String::new(),
        params: Default::default(),
    }
}

pub fn platform() -> Platform {
    Platform {
        os: "ubuntu".to_owned(),
        os_version: "24.04".to_owned(),
        arch: "x86_64".to_owned(),
        python_versions: vec!["3.12.11".to_owned(), "3.13.5".to_owned()],
        r_versions: vec!["4.5.1".to_owned()],
        tools: vec!["quarto".to_owned(), "pandoc".to_owned()],
        rust_versions: Vec::new(),
        elixir_versions: Vec::new(),
    }
}

pub fn runtime(pairs: &[(&str, &str)]) -> RuntimeTable {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

pub fn plan(
    registry: &Registry,
    content_type: &str,
    facts: &dyn BundleFacts,
    settings: &[(&str, &str)],
) -> openseat_types::Result<Plan> {
    plan_any(registry, content_type, facts, settings).map(|plan| plan.into_service())
}

/// The plan of a type of either kind.
pub fn plan_any(
    registry: &Registry,
    content_type: &str,
    facts: &dyn BundleFacts,
    settings: &[(&str, &str)],
) -> openseat_types::Result<openseat_types::plan::VersionPlan> {
    registry.plan(
        content_type,
        facts,
        &runtime(settings),
        &space(),
        &platform(),
    )
}

/// The first lines of a definition named `probe`, for tests that write
/// their own.
pub const HEAD: &str = r#"
content_type(
    name = "probe", api_version = 1, definition_version = "1.0.0",
    kind = "service", slot_unit = "request",
    settings = {"entrypoint": setting(type = "string", default = "main:app")},
)
"#;

/// A complete, valid plan expression.
pub const GOOD_PLAN: &str = r#"service_plan(
        environment = python_uv(lockfile = "uv.lock"),
        launch = launch(command = ["{env}/bin/python", "main.py"], listen = unix_socket()),
        readiness = http_get(path = "/", expect_status = [200], interval = "1s"),
        routing = routing(websocket = False),
        defaults = capacity(slots_per_instance = 5),
    )"#;

/// Limits with a short time limit, so that tests of runaway scripts are
/// quick. Only for scripts that never end: on a busy machine a correct
/// script may need longer than this.
pub fn quick_limits() -> Limits {
    Limits {
        eval_timeout: std::time::Duration::from_millis(400),
        ..Limits::default()
    }
}

/// A registry of the given definition texts, each under its own file name.
pub fn try_registry(texts: &[&str], limits: Limits) -> openseat_types::Result<Registry> {
    let sources: Vec<DefinitionSource> = texts
        .iter()
        .enumerate()
        .map(|(n, text)| DefinitionSource::new(format!("probe{n}.star"), *text))
        .collect();
    Registry::load(&sources, limits)
}

/// A registry with one definition named `probe`, made of [`HEAD`] and
/// `functions`.
pub fn probe(functions: &str) -> Registry {
    try_registry(&[&format!("{HEAD}{functions}")], Limits::default()).unwrap()
}

/// A registry whose `probe` type has the given body for `plan(ctx)`.
pub fn probe_plan(body: &str) -> Registry {
    probe(&format!(
        "def detect(bundle):\n    return None\n\ndef plan(ctx):\n{body}\n"
    ))
}

/// The same with a short time limit, for bodies that never end.
pub fn runaway_plan(body: &str) -> Registry {
    let text = format!("{HEAD}def detect(bundle):\n    return None\n\ndef plan(ctx):\n{body}\n");
    try_registry(&[&text], quick_limits()).unwrap()
}

/// A registry whose `probe` type has the given body for `detect(bundle)`.
pub fn probe_detect(body: &str) -> Registry {
    probe(&format!(
        "def detect(bundle):\n{body}\n\ndef plan(ctx):\n    return {GOOD_PLAN}\n"
    ))
}

/// A small valid project for `probe`.
pub fn small_bundle() -> MemoryBundle {
    MemoryBundle::new()
        .with_file("main.py", "app = None\n")
        .with_file(
            "uv.lock",
            "version = 1\n\n[[package]]\nname = \"uvicorn\"\nversion = \"0.35.0\"\n",
        )
}

/// A bundle that remembers which paths were read.
pub struct Recording {
    pub inner: MemoryBundle,
    pub asked: Mutex<Vec<String>>,
}

impl Recording {
    pub fn new(inner: MemoryBundle) -> Self {
        Self {
            inner,
            asked: Mutex::new(Vec::new()),
        }
    }

    pub fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }
}

impl BundleFacts for Recording {
    fn files(&self) -> &[FileEntry] {
        self.inner.files()
    }

    fn read(&self, path: &str, max_bytes: u64) -> Option<Vec<u8>> {
        self.asked.lock().unwrap().push(path.to_owned());
        self.inner.read(path, max_bytes)
    }
}
