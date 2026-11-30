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
//!         &SpaceInfo { name: "api".into(), base_path: String::new() },
//!         &Platform::default(),
//!     )
//!     .unwrap();
//! assert_eq!(plan.launch.command[0], "{env}/bin/uvicorn");
//! ```

mod builtins;
mod convert;
mod engine;
mod memory;
mod registry;
mod values;

pub use convert::{API_VERSION, SettingInfo, SettingType};
pub use engine::Limits;
pub use memory::{BundleListing, ListedFile, MemoryBundle};
pub use registry::{
    BuiltinOptions, DefinitionSource, Detection, FAIL_CODES, Match, Platform, Registry, Skipped,
    SpaceInfo, TypeInfo,
};

/// A file the Hub installs into an environment for a content type's launch
/// command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RuntimeScript {
    /// The content type whose plans name the script.
    pub content_type: &'static str,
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
    file_name: "run-streamlit.py",
    text: include_str!("../runtime/run-streamlit.py"),
};

/// Every launch script the built-in types need. The procedure that restores
/// a Python environment writes them into it.
pub const RUNTIME_SCRIPTS: &[RuntimeScript] = &[RUN_STREAMLIT];

/// The definitions confirmed for launching on a Unix socket.
///
/// Their text is the specification's, with one change: `streamlit.star`
/// fails with `plan.invalid_project_file` when its entrypoint is absent,
/// because the code the specification's text uses there,
/// `plan.entrypoint_missing`, is not an error code.
pub fn confirmed_definitions() -> Vec<DefinitionSource> {
    vec![
        DefinitionSource::new("fastapi.star", include_str!("../builtin/fastapi.star")),
        DefinitionSource::new(
            "shiny-python.star",
            include_str!("../builtin/shiny-python.star"),
        ),
        DefinitionSource::new("streamlit.star", include_str!("../builtin/streamlit.star")),
    ]
}

/// The R definitions. Not confirmed: their launch commands are placeholders,
/// and the launch scripts they name (`run-shiny.R`, `run-plumber.R`) do not
/// exist. The text of `plumber.star` is not from the specification, which
/// has none.
pub fn unverified_r_definitions() -> Vec<DefinitionSource> {
    vec![
        DefinitionSource::new("shiny-r.star", include_str!("../builtin/shiny-r.star")).unverified(),
        DefinitionSource::new("plumber.star", include_str!("../builtin/plumber.star")).unverified(),
    ]
}
