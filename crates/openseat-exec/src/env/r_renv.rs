//! The `r_renv` restore procedure.
//!
//! NOT VERIFIED. This is the intended procedure of the specification
//! written as code. It has never been run: the machine it was written on
//! has no R. Treat every command here as a draft until it has been run
//! against a real `renv.lock`.
//!
//! ```text
//! install renv <tools.renv_version> into <build>/bootstrap-lib from repositories.r
//! renv::restore(lockfile = "renv.lock", library = "<env>/library",
//!               prompt = FALSE, clean = TRUE)
//! write <env>/openseat/run-shiny.R
//! ```

use super::{BuildInputs, BuildJob, BuildStep};
use crate::backend::io_error;
use openseat_types::error::Result;
use std::path::Path;

/// The launch script `shiny-r` starts instances with. Its arguments are the
/// application directory and the socket path.
pub const RUN_SHINY: &str = "\
# Written by the Hub. Starts a Shiny application on a Unix socket.
args <- commandArgs(trailingOnly = TRUE)
shiny::runApp(args[[1]], host = paste0(\"unix:\", args[[2]]), launch.browser = FALSE)
";

/// An R string literal. R code is passed on a command line, so every value
/// that goes into it is quoted here and nowhere else.
pub fn r_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c if c.is_control() => out.push_str(&format!("\\u{{{:04x}}}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Writes the build's project directory and returns the commands to run.
pub fn job(inputs: &BuildInputs<'_>) -> Result<BuildJob> {
    let project_dir = inputs.build_dir.join("project");
    std::fs::write(project_dir.join("renv.lock"), inputs.lockfile_text)
        .map_err(|e| io_error("cannot write the build's project directory", &e))?;
    std::fs::create_dir_all(inputs.build_dir.join("bootstrap-lib"))
        .map_err(|e| io_error("cannot create the build's bootstrap library", &e))?;
    Ok(BuildJob {
        build_id: inputs.spec.build_id,
        kind: inputs.spec.kind,
        environment_key: inputs.spec.key.clone(),
        interpreter: inputs.spec.interpreter.path.clone(),
        proxy_port: inputs.proxy_port,
        steps: steps(inputs),
        env: env(inputs),
        workdir: project_dir,
        log: inputs.log.to_path_buf(),
        timeout: inputs.settings.timeout,
    })
}

/// The commands of the procedure.
pub fn steps(inputs: &BuildInputs<'_>) -> Vec<BuildStep> {
    // `interpreters.r` lists the `R` binary; `Rscript` is beside it.
    let rscript = inputs.spec.interpreter.path.with_file_name("Rscript");
    let bootstrap = inputs.build_dir.join("bootstrap-lib");
    let library = inputs.env_dir.join("library");
    let repo = r_string(&inputs.settings.r_repository);
    let wanted = r_string(&inputs.settings.renv_version);
    // P3M serves pre-built Linux packages only to a user agent that names
    // the R version and the platform.
    let agent = "options(HTTPUserAgent = sprintf(\"R/%s R (%s)\", getRversion(), \
                 paste(getRversion(), R.version[[\"platform\"]], R.version[[\"arch\"]], \
                 R.version[[\"os\"]])))";
    let install = format!(
        "{agent}; options(repos = c(CRAN = {repo})); \
         install.packages(\"renv\", lib = {lib}); \
         got <- as.character(utils::packageVersion(\"renv\", lib.loc = {lib})); \
         if (got != {wanted}) stop(\"the repository gave renv \", got, \", the server wants \", {wanted})",
        lib = r_string(&bootstrap.to_string_lossy()),
    );
    let restore = format!(
        "{agent}; library(renv, lib.loc = {lib}); \
         renv::restore(lockfile = \"renv.lock\", library = {library}, prompt = FALSE, clean = TRUE)",
        lib = r_string(&bootstrap.to_string_lossy()),
        library = r_string(&library.to_string_lossy()),
    );
    let step = |code: String| BuildStep {
        program: rscript.clone(),
        args: vec!["--vanilla".to_owned(), "-e".to_owned(), code],
    };
    vec![step(install), step(restore)]
}

/// The whole environment of the build's commands.
pub fn env(inputs: &BuildInputs<'_>) -> std::collections::BTreeMap<String, String> {
    let mut env = inputs.base_env();
    let cache = inputs
        .build_dir
        .join("cache")
        .to_string_lossy()
        .into_owned();
    env.insert("RENV_PATHS_CACHE".to_owned(), cache);
    // Real files in the library, no links into the cache.
    env.insert("RENV_CONFIG_CACHE_SYMLINKS".to_owned(), "FALSE".to_owned());
    env.insert(
        "RENV_CONFIG_REPOS_OVERRIDE".to_owned(),
        inputs.settings.r_repository.clone(),
    );
    // The bundle's renv files must not run.
    env.insert(
        "RENV_CONFIG_AUTOLOADER_ENABLED".to_owned(),
        "FALSE".to_owned(),
    );
    env
}

/// What the Hub adds to a restored library: the launch script. A link a
/// build left in its place is not followed.
pub fn finish(env_dir: &Path) -> std::io::Result<()> {
    super::write_in_env(
        env_dir,
        Some(super::SCRIPT_DIR),
        "run-shiny.R",
        RUN_SHINY.as_bytes(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{EnvKind, EnvironmentSpec, Interpreter};
    use crate::env::BuildSettings;
    use crate::env::lock_hosts::LockInfo;
    use openseat_types::id::{BuildId, SpaceId};

    // These tests check the shape of the commands. They do not show that R
    // accepts them.

    #[test]
    fn r_strings_cannot_be_broken_out_of() {
        assert_eq!(r_string("plain"), "\"plain\"");
        assert_eq!(r_string("a\"); system(\"id"), "\"a\\\"); system(\\\"id\"");
        assert_eq!(r_string("back\\slash\n"), "\"back\\\\slash\\n\"");
        assert_eq!(r_string("\u{1}"), "\"\\u{0001}\"");
    }

    #[test]
    fn the_commands_and_variables_follow_the_intended_procedure() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("project")).unwrap();
        let spec = EnvironmentSpec {
            key: "a".repeat(64),
            kind: EnvKind::RRenv,
            lockfile: "/bundle/renv.lock".into(),
            interpreter: Interpreter {
                version: "4.4.1".into(),
                path: "/opt/R/4.4.1/bin/R".into(),
            },
            build_id: BuildId::new(),
            space_id: SpaceId::new(),
            private_space_id: None,
        };
        let (info, settings) = (LockInfo::default(), BuildSettings::default());
        let inputs = BuildInputs {
            spec: &spec,
            info: &info,
            lockfile_text: "{}",
            env_dir: Path::new("/data/envs/aaaa"),
            build_dir: dir.path(),
            log: Path::new("/data/logs/b.log"),
            proxy_port: 4321,
            settings: &settings,
        };
        let job = job(&inputs).unwrap();
        assert_eq!(job.steps.len(), 2);
        for step in &job.steps {
            assert_eq!(step.program, Path::new("/opt/R/4.4.1/bin/Rscript"));
            assert_eq!(step.args[..2], ["--vanilla", "-e"]);
        }
        assert!(job.steps[0].args[2].contains("install.packages(\"renv\""));
        assert!(job.steps[1].args[2].contains("library = \"/data/envs/aaaa/library\""));
        assert!(job.steps[1].args[2].contains("prompt = FALSE, clean = TRUE"));
        assert_eq!(job.env["RENV_CONFIG_CACHE_SYMLINKS"], "FALSE");
        assert_eq!(job.env["RENV_CONFIG_REPOS_OVERRIDE"], settings.r_repository);
        assert!(job.env["RENV_PATHS_CACHE"].ends_with("/cache"));
        assert!(job.workdir.join("renv.lock").exists());
    }

    #[test]
    fn the_launch_script_is_written_into_the_environment() {
        let dir = tempfile::tempdir().unwrap();
        finish(dir.path()).unwrap();
        let script = std::fs::read_to_string(dir.path().join("openseat/run-shiny.R")).unwrap();
        assert!(script.contains("shiny::runApp"));
    }
}
