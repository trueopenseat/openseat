//! The `r_renv` restore procedure.
//!
//! Run with R 4.3.3 and renv 1.0.3 against a repository of pre-built and
//! source packages; the record is the specification repository's
//! `docs/research/experiments-r.md`.
//!
//! ```text
//! download renv_<tools.renv_version>.tar.gz from repositories.r (its
//!   current packages, then its archive) and install it into
//!   <build>/bootstrap-lib
//! renv::restore(lockfile = "renv.lock", library = "<env>/library",
//!               prompt = FALSE, clean = TRUE)
//! ```
//!
//! Only the lockfile is taken from the bundle. R is started with
//! `--vanilla` in a directory that holds nothing else, the cache is
//! private to the build, packages are copied out of it, and the host's
//! site library is hidden so that the restored library is complete by
//! itself. The Hub then writes its launch scripts into the environment.

use super::{BuildInputs, BuildJob, BuildStep};
use crate::backend::io_error;
use openseat_types::error::Result;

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
        extra: Vec::new(),
        bundle: None,
        disk_limit: None,
        watch: None,
        cache: None,
        rust: None,
        elixir: None,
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
    let bootstrap = r_string(&inputs.build_dir.join("bootstrap-lib").to_string_lossy());
    let library = r_string(&inputs.env_dir.join("library").to_string_lossy());
    let repo = r_string(inputs.settings.r_repository.trim_end_matches('/'));
    let wanted = r_string(&inputs.settings.renv_version);
    // A Package Manager repository serves pre-built Linux packages only to
    // a user agent that names the R version and the platform.
    let agent = "options(HTTPUserAgent = sprintf(\"R/%s R (%s)\", getRversion(), \
                 paste(getRversion(), R.version[[\"platform\"]], R.version[[\"arch\"]], \
                 R.version[[\"os\"]])))";
    // The exact renv version, wherever the repository keeps it: a plain
    // `install.packages("renv")` gives whatever is newest that day.
    let install = format!(
        "{agent}; repo <- {repo}; wanted <- {wanted}; lib <- {bootstrap}; \
         name <- paste0(\"renv_\", wanted, \".tar.gz\"); \
         file <- file.path(tempdir(), name); got <- FALSE; why <- \"\"; \
         note <- function(c) {{ why <<- conditionMessage(c); FALSE }}; \
         for (url in paste0(repo, c(\"/src/contrib/\", \"/src/contrib/Archive/renv/\"), name)) {{ \
         got <- tryCatch(utils::download.file(url, file, quiet = TRUE, mode = \"wb\") == 0, \
         error = note, warning = note); if (got) break }}; \
         if (!got) stop(\"renv \", wanted, \" (tools.renv_version) could not be fetched from \", repo, \
         \" (repositories.r): \", why); \
         utils::install.packages(file, repos = NULL, type = \"source\", lib = lib); \
         if (as.character(utils::packageVersion(\"renv\", lib.loc = lib)) != wanted) \
         stop(\"the repository's renv_\", wanted, \".tar.gz holds another version\")"
    );
    let restore = format!(
        "{agent}; library(renv, lib.loc = {bootstrap}); \
         renv::restore(lockfile = \"renv.lock\", library = {library}, prompt = FALSE, clean = TRUE)"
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
    let dir = |name: &str| inputs.build_dir.join(name).to_string_lossy().into_owned();
    // R's own downloads read the certificate file from this name, not from
    // `SSL_CERT_FILE`, which is the one the operator sets.
    if let Some(file) = env.get("SSL_CERT_FILE").cloned() {
        env.entry("CURL_CA_BUNDLE".to_owned()).or_insert(file);
    }
    env.insert("RENV_PATHS_CACHE".to_owned(), dir("cache"));
    // Real files in the library, no links into the cache.
    env.insert("RENV_CONFIG_CACHE_SYMLINKS".to_owned(), "FALSE".to_owned());
    env.insert(
        "RENV_CONFIG_REPOS_OVERRIDE".to_owned(),
        inputs.settings.r_repository.clone(),
    );
    // renv turns the address of a Package Manager repository into the one
    // that serves pre-built packages for this distribution, and leaves
    // every other address as it is.
    if !inputs.settings.r_platform.is_empty() {
        env.insert(
            "RENV_PPM_PLATFORM".to_owned(),
            inputs.settings.r_platform.clone(),
        );
    }
    // The bundle's renv files must not run.
    env.insert(
        "RENV_CONFIG_AUTOLOADER_ENABLED".to_owned(),
        "FALSE".to_owned(),
    );
    // Packages installed on the host are not seen, so a package the
    // lockfile leaves out is missing here and not at the first request.
    env.insert("R_LIBS_SITE".to_owned(), dir("bootstrap-lib"));
    env.insert("R_LIBS_USER".to_owned(), dir("bootstrap-lib"));
    env
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{EnvKind, EnvironmentSpec, Interpreter};
    use crate::env::BuildSettings;
    use crate::env::lock_hosts::LockInfo;
    use openseat_types::id::{BuildId, SpaceId};
    use std::path::Path;

    // These tests check the shape of the commands. That R accepts them is
    // shown by the Hub's end-to-end tests for R.

    #[test]
    fn r_strings_cannot_be_broken_out_of() {
        assert_eq!(r_string("plain"), "\"plain\"");
        assert_eq!(r_string("a\"); system(\"id"), "\"a\\\"); system(\\\"id\"");
        assert_eq!(r_string("back\\slash\n"), "\"back\\\\slash\\n\"");
        assert_eq!(r_string("\u{1}"), "\"\\u{0001}\"");
    }

    fn spec() -> EnvironmentSpec {
        EnvironmentSpec {
            steps: Vec::new(),
            bundle: None,
            before_replacing: None,
            taking_up: None,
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
            image: None,
            rust: None,
            prebuilt: None,
            elixir: None,
        }
    }

    fn settings() -> BuildSettings {
        BuildSettings {
            r_repository: "https://packages.example/cran/latest/".to_owned(),
            ..BuildSettings::default()
        }
    }

    fn inputs<'a>(
        spec: &'a EnvironmentSpec,
        info: &'a LockInfo,
        settings: &'a BuildSettings,
        build_dir: &'a Path,
    ) -> BuildInputs<'a> {
        BuildInputs {
            spec,
            info,
            lockfile_text: "{}",
            env_dir: Path::new("/data/envs/aaaa"),
            build_dir,
            log: Path::new("/data/logs/b.log"),
            proxy_port: 4321,
            settings,
        }
    }

    #[test]
    fn the_commands_and_variables_are_those_of_the_procedure() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("project")).unwrap();
        let (spec, info, settings) = (spec(), LockInfo::default(), settings());
        let job = job(&inputs(&spec, &info, &settings, dir.path())).unwrap();
        assert_eq!(job.steps.len(), 2);
        for step in &job.steps {
            assert_eq!(step.program, Path::new("/opt/R/4.4.1/bin/Rscript"));
            assert_eq!(step.args[..2], ["--vanilla", "-e"]);
        }
        let install = &job.steps[0].args[2];
        assert!(install.contains("repo <- \"https://packages.example/cran/latest\";"));
        assert!(install.contains(&format!("wanted <- \"{}\";", settings.renv_version)));
        assert!(install.contains("\"/src/contrib/Archive/renv/\""));
        assert!(job.steps[1].args[2].contains("library = \"/data/envs/aaaa/library\""));
        assert!(job.steps[1].args[2].contains("prompt = FALSE, clean = TRUE"));
        assert_eq!(job.env["RENV_CONFIG_CACHE_SYMLINKS"], "FALSE");
        assert_eq!(job.env["RENV_CONFIG_AUTOLOADER_ENABLED"], "FALSE");
        assert_eq!(job.env["RENV_CONFIG_REPOS_OVERRIDE"], settings.r_repository);
        assert_eq!(job.env["RENV_PPM_PLATFORM"], "noble");
        assert!(job.env["RENV_PATHS_CACHE"].ends_with("/cache"));
        assert!(job.env["R_LIBS_SITE"].ends_with("/bootstrap-lib"));
        assert_eq!(job.env["R_LIBS_SITE"], job.env["R_LIBS_USER"]);
        assert!(!job.env.contains_key("CURL_CA_BUNDLE"));
        assert!(job.workdir.join("renv.lock").exists());
        assert!(dir.path().join("bootstrap-lib").is_dir());
    }

    #[test]
    fn hostile_settings_stay_text_inside_the_r_code() {
        let mut settings = settings();
        settings.renv_version = "1\"); system(\"id".to_owned();
        settings.r_repository = "https://x/\"; q()#".to_owned();
        let (spec, info) = (spec(), LockInfo::default());
        let steps = steps(&inputs(&spec, &info, &settings, Path::new("/b")));
        assert!(steps[0].args[2].contains("wanted <- \"1\\\"); system(\\\"id\";"));
        assert!(steps[0].args[2].contains("repo <- \"https://x/\\\"; q()#\";"));
    }

    #[test]
    fn the_operators_certificate_file_reaches_r_and_cannot_unhide_the_host_library() {
        let mut settings = settings();
        settings.r_platform = String::new();
        for (name, value) in [
            ("SSL_CERT_FILE", "/etc/ca.pem"),
            ("R_LIBS_SITE", "/usr/lib/R/site-library"),
            ("RENV_CONFIG_CACHE_SYMLINKS", "TRUE"),
        ] {
            settings.extra_env.insert(name.into(), value.into());
        }
        let (spec, info) = (spec(), LockInfo::default());
        let env = env(&inputs(&spec, &info, &settings, Path::new("/b")));
        assert_eq!(env["CURL_CA_BUNDLE"], "/etc/ca.pem");
        assert_eq!(env["R_LIBS_SITE"], "/b/bootstrap-lib");
        assert_eq!(env["RENV_CONFIG_CACHE_SYMLINKS"], "FALSE");
        assert!(!env.contains_key("RENV_PPM_PLATFORM"));
    }
}
