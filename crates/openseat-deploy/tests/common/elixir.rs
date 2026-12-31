//! An Elixir space without Elixir: a content type of the name `elixir`, a
//! toolchain of shell scripts that the real planner reads, and an
//! environment whose programs are the files under `release/` of the bundle.
//! What takes the place of the build is that copy alone; the programs are
//! started by the backend as any others.

use openseat_content::{DefinitionSource, Limits, Registry};
use openseat_exec::env::BuildSettings;
use openseat_types::config::ElixirInterpreter;
use std::path::Path;

/// The type `elixir`, as the Hub's own set would have it, with a
/// `before_start` for a project that has the file `release/migrate`.
const TYPE: &str = r#"
content_type(
    name = "elixir", api_version = 1, definition_version = "1.0.0",
    kind = "service", slot_unit = "session", settings = {},
)

def detect(bundle):
    return None

def plan(ctx):
    migrates = ctx.bundle.has("release/migrate")
    return service_plan(
        environment = elixir_mix(),
        launch = launch(
            command = ["{env}/bin/server", "{socket}"],
            listen = unix_socket(),
            env = {"OF_THE_PLAN": "{env}", "ITS_SOCKET": "{socket}"},
        ),
        readiness = http_get(path = "/", expect_status = [200], interval = "100ms"),
        routing = routing(websocket = True),
        defaults = capacity(slots_per_instance = 5),
        before_start = ["{env}/bin/migrate", "Hello.Release.migrate"] if migrates else None,
    )
"#;

/// A job in an environment of Elixir. Its program is `release/job`.
const JOB: &str = r#"
content_type(
    name = "elixir-job", api_version = 1, definition_version = "1.0.0",
    kind = "job",
)

def detect(bundle):
    return None

def plan(ctx):
    return job_plan(
        environment = elixir_mix(),
        run = run(command = ["{env}/bin/job"]),
    )
"#;

/// A set of content types with the stand-in, the job and no other type.
pub fn registry() -> Registry {
    Registry::load(
        &[
            DefinitionSource::new("elixir.star", TYPE),
            DefinitionSource::new("elixir-job.star", JOB),
        ],
        Limits::default(),
    )
    .unwrap()
}

fn program(path: &Path, text: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// The build settings of the tests with an Elixir toolchain, made in
/// `dir`, that says its version and does nothing else.
pub fn settings(dir: &Path) -> BuildSettings {
    let dir = std::fs::canonicalize(dir).unwrap().join("elixir-tools");
    program(
        &dir.join("elixir/bin/elixir"),
        "#!/bin/sh\ncat <<'EOF'\nErlang/OTP 27 [erts-15.2.7] [source] [64-bit]\n\n\
         Elixir 1.18.4 (compiled with Erlang/OTP 27)\nEOF\n",
    );
    program(&dir.join("elixir/bin/mix"), "#!/bin/sh\nexit 1\n");
    program(&dir.join("erlang/bin/erl"), "#!/bin/sh\nexit 1\n");
    for made in [
        "elixir/lib",
        "erlang/lib",
        "mix/archives/hex-2.8.0/hex-2.8.0/ebin",
    ] {
        std::fs::create_dir_all(dir.join(made)).unwrap();
    }
    program(&dir.join("erlang/releases/27/OTP_VERSION"), "27.3.4.21\n");
    program(
        &dir.join("mix/elixir/1-18-otp-27/rebar3"),
        "#!/bin/sh\nexit 1\n",
    );
    BuildSettings {
        elixir: vec![ElixirInterpreter {
            version: "1.18.4".into(),
            path: dir.join("elixir/bin/elixir"),
            erlang: dir.join("erlang"),
            mix_home: dir.join("mix"),
        }],
        ..super::build_settings()
    }
}

/// The project file of an Elixir space, with more lines appended.
pub fn project(name: &str, more: &str) -> String {
    format!("schema_version = 1\n\n[space]\nname = \"{name}\"\ntype = \"elixir\"\n\n{more}")
}

/// The files of a project whose release has these two programs. `migrate`
/// empty: the project has no migration.
pub fn files<'a>(project: &'a str, server: &'a str, migrate: &'a str) -> Vec<(&'a str, &'a str)> {
    let mut files = vec![
        ("openseat.toml", project),
        ("mix.exs", "defmodule Hello.MixProject do\nend\n"),
        ("mix.lock", "%{\n}\n"),
        ("release/server", server),
    ];
    if !migrate.is_empty() {
        files.push(("release/migrate", migrate));
    }
    files
}

/// Lays the programs of the bundle out as an environment.
pub fn lay_out(bundle: &Path, env: &Path) {
    let bin = env.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    for entry in std::fs::read_dir(bundle.join("release")).unwrap() {
        let entry = entry.unwrap();
        let text = std::fs::read_to_string(entry.path()).unwrap();
        program(&bin.join(entry.file_name()), &text);
    }
}
