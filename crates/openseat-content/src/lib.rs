//! Content types: the Starlark engine, the registry and the built-in
//! definitions.
//!
//! A content type is one Starlark file that declares its settings and two
//! functions: `detect(bundle)` says whether the type fits a project, and
//! `plan(ctx)` returns how a bundle is restored, launched and checked. A
//! script reads nothing but its arguments and changes nothing: its whole
//! effect is the value it returns, which this crate turns into a
//! [`openseat_types::plan::Plan`].
//!
//! ```
//! use openseat_content::{MemoryBundle, Platform, Registry, SpaceInfo};
//!
//! let registry = Registry::builtin().unwrap();
//! let bundle = MemoryBundle::new()
//!     .with_file("main.py", "from fastapi import FastAPI\napp = FastAPI()\n")
//!     .with_file(
//!         "uv.lock",
//!         "version = 1\n[[package]]\nname = \"fastapi\"\n[[package]]\nname = \"uvicorn\"\n",
//!     );
//! assert_eq!(registry.detect(&bundle)[0].content_type, "fastapi");
//! let plan = registry
//!     .plan(
//!         "fastapi",
//!         &bundle,
//!         &Default::default(),
//!         &SpaceInfo { name: "api".into(), ..Default::default() },
//!         &Platform::default(),
//!     )
//!     .unwrap()
//!     .into_service();
//! assert_eq!(plan.launch.command[0], "{env}/bin/uvicorn");
//! ```

mod builtins;
mod convert;
mod engine;
mod memory;
mod operator;
mod outside;
mod registry;
mod shape;
mod unstable;
mod values;

pub use convert::{API_VERSION, SettingInfo, SettingType};
pub use engine::Limits;
pub use memory::{BundleListing, ListedFile, MemoryBundle};
pub use operator::{
    CheckInput, FileOutcome, FileResult, MAX_OPERATOR_DEFINITIONS, OperatorFile, check, load_error,
};
pub use outside::{Outside, OutsideAnswer, OutsideCall, OutsideWork, answer as answer_outside};
pub use registry::{
    BuiltinOptions, DefinitionSource, Detection, FAIL_CODES, Match, Origin, Platform, Registry,
    Skipped, SpaceInfo, TypeInfo, is_takes_no_params,
};

/// The language of the environment a launch script is written into.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScriptLanguage {
    Python,
    R,
}

/// A file the Hub installs into an environment for a content type's launch
/// command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RuntimeScript {
    /// The content type whose plans name the script.
    pub content_type: &'static str,
    /// Environments of this language get the script as they are built.
    pub language: ScriptLanguage,
    /// The file's name. A plan refers to it as
    /// `{env}/<ENV_SCRIPT_DIR>/<file_name>`.
    pub file_name: &'static str,
    pub text: &'static str,
}

/// The directory inside an environment that holds the Hub's launch scripts.
pub const ENV_SCRIPT_DIR: &str = "openseat";

/// Starts Streamlit on the instance's Unix socket. Confirmed for Streamlit
/// 1.67.0 on Python 3.13 only; it stops with a message on a version it
/// does not fit.
pub const RUN_STREAMLIT: RuntimeScript = RuntimeScript {
    content_type: "streamlit",
    language: ScriptLanguage::Python,
    file_name: "run-streamlit.py",
    text: include_str!("../runtime/run-streamlit.py"),
};

/// Starts a Shiny for R application on the instance's Unix socket.
/// Confirmed for shiny 1.8.0 with httpuv 1.6.14 on R 4.3.3.
pub const RUN_SHINY_R: RuntimeScript = RuntimeScript {
    content_type: "shiny-r",
    language: ScriptLanguage::R,
    file_name: "run-shiny.R",
    text: include_str!("../runtime/run-shiny.R"),
};

/// Starts a Plumber API on the instance's Unix socket. Confirmed for
/// plumber 1.2.1 with httpuv 1.6.14 on R 4.3.3.
pub const RUN_PLUMBER: RuntimeScript = RuntimeScript {
    content_type: "plumber",
    language: ScriptLanguage::R,
    file_name: "run-plumber.R",
    text: include_str!("../runtime/run-plumber.R"),
};

/// Renders an R Markdown document beside its source and copies the page
/// and what it refers to into the run's output directory. Confirmed for
/// rmarkdown 2.32 on R 4.3.3 with pandoc 3.9 (experiment E14 of stage 2a).
pub const RENDER_RMD: RuntimeScript = RuntimeScript {
    content_type: "rmarkdown",
    language: ScriptLanguage::R,
    file_name: "render-rmd.R",
    text: include_str!("../runtime/render-rmd.R"),
};

/// Every launch script the built-in types need. The procedure that restores
/// an environment writes the scripts of its language into it.
pub const RUNTIME_SCRIPTS: &[RuntimeScript] =
    &[RUN_STREAMLIT, RUN_SHINY_R, RUN_PLUMBER, RENDER_RMD];

/// The built-in definitions. Each is confirmed for launching on a Unix
/// socket.
///
/// Their text is the specification's, with these changes: `streamlit.star`
/// fails with `plan.invalid_project_file` when its entrypoint is absent,
/// because the code the specification's text uses there,
/// `plan.entrypoint_missing`, is not an error code; `shiny-r.star` has the
/// launch command the experiments found and asks for the shiny package in
/// the lockfile; `plumber.star` has no text in the specification.
pub fn confirmed_definitions() -> Vec<DefinitionSource> {
    vec![
        DefinitionSource::new("elixir.star", include_str!("../builtin/elixir.star")),
        DefinitionSource::new("fastapi.star", include_str!("../builtin/fastapi.star")),
        DefinitionSource::new("plumber.star", include_str!("../builtin/plumber.star")),
        DefinitionSource::new("quarto.star", include_str!("../builtin/quarto.star")),
        DefinitionSource::new("rmarkdown.star", include_str!("../builtin/rmarkdown.star")),
        DefinitionSource::new("rust.star", include_str!("../builtin/rust.star")),
        DefinitionSource::new(
            "script-bash.star",
            include_str!("../builtin/script-bash.star"),
        ),
        DefinitionSource::new(
            "script-python.star",
            include_str!("../builtin/script-python.star"),
        ),
        DefinitionSource::new("script-r.star", include_str!("../builtin/script-r.star")),
        DefinitionSource::new(
            "script-rust.star",
            include_str!("../builtin/script-rust.star"),
        ),
        DefinitionSource::new(
            "shiny-python.star",
            include_str!("../builtin/shiny-python.star"),
        ),
        DefinitionSource::new("shiny-r.star", include_str!("../builtin/shiny-r.star")),
        DefinitionSource::new("static.star", include_str!("../builtin/static.star")),
        DefinitionSource::new("streamlit.star", include_str!("../builtin/streamlit.star")),
    ]
}
