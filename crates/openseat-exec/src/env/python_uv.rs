//! The `python_uv` restore procedure.
//!
//! Only the lockfile is taken from the bundle. For `uv.lock` the Hub writes
//! a minimal project file of its own beside a copy of the lockfile, holding
//! the project name and Python requirement that the lockfile records, so
//! nothing in the bundle's `pyproject.toml` can change what is built.
//!
//! ```text
//! uv.lock:      uv venv --python <interpreter> <env>
//!               uv sync --frozen --no-install-project --no-editable
//!                       --python <interpreter> --compile-bytecode
//!               with UV_PROJECT_ENVIRONMENT=<env>
//!
//! pylock.toml:  uv venv --python <interpreter> <env>
//!               uv pip sync --require-hashes --compile-bytecode pylock.toml
//!               with VIRTUAL_ENV=<env>
//! ```
//!
//! Both run with a cache directory private to the build, copy link mode and
//! interpreter downloads off. `uv sync --frozen` checks every download
//! against the hash in the lockfile; a lockfile entry without a hash is
//! refused before the build starts.

use super::{BuildInputs, BuildJob, BuildStep};
use crate::backend::{EnvKind, io_error};
use openseat_types::error::{Error, ErrorCode, Result};

/// The name of the lockfile copy inside the build's project directory.
fn lockfile_name(kind: EnvKind) -> &'static str {
    match kind {
        EnvKind::PythonPylock => "pylock.toml",
        _ => "uv.lock",
    }
}

/// The project file the Hub writes beside a `uv.lock`.
pub fn project_file(project_name: &str, requires_python: Option<&str>) -> String {
    let mut project = toml::Table::new();
    project.insert("name".to_owned(), project_name.into());
    project.insert("version".to_owned(), "0".into());
    if let Some(requires) = requires_python {
        project.insert("requires-python".to_owned(), requires.into());
    }
    let mut root = toml::Table::new();
    root.insert("project".to_owned(), toml::Value::Table(project));
    // The TOML writer quotes the values, so a hostile name stays a name.
    root.to_string()
}

/// Writes the build's project directory and returns the commands to run.
pub fn job(inputs: &BuildInputs<'_>) -> Result<BuildJob> {
    let kind = inputs.spec.kind;
    let project_dir = inputs.build_dir.join("project");
    let write = |name: &str, content: &str| {
        std::fs::write(project_dir.join(name), content)
            .map_err(|e| io_error("cannot write the build's project directory", &e))
    };
    write(lockfile_name(kind), inputs.lockfile_text)?;
    if kind == EnvKind::PythonUvLock {
        let name = inputs.info.project_name.as_deref().ok_or_else(|| {
            Error::new(
                ErrorCode::RestorePackageBuildFailed,
                "`uv.lock` does not record the project it was made for, so its packages \
                 cannot be told from the project. Make it again with `uv lock` in the \
                 project directory",
            )
        })?;
        write(
            "pyproject.toml",
            &project_file(name, inputs.info.requires_python.as_deref()),
        )?;
    }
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
    let uv = &inputs.settings.uv;
    let interpreter = inputs.spec.interpreter.path.to_string_lossy().into_owned();
    let env_dir = inputs.env_dir.to_string_lossy().into_owned();
    let step = |args: &[&str]| BuildStep {
        program: uv.clone(),
        args: args.iter().map(|a| (*a).to_owned()).collect(),
    };
    let venv = step(&["venv", "--python", &interpreter, &env_dir]);
    let sync = match inputs.spec.kind {
        EnvKind::PythonPylock => step(&[
            "pip",
            "sync",
            "--require-hashes",
            "--compile-bytecode",
            "pylock.toml",
        ]),
        _ => step(&[
            "sync",
            "--frozen",
            "--no-install-project",
            "--no-editable",
            "--python",
            &interpreter,
            "--compile-bytecode",
        ]),
    };
    vec![venv, sync]
}

/// The command of a resolution (stage 3b): the package file
/// `requirements.txt` in the working directory becomes `out`, a
/// `pylock.toml`, for the interpreter's version. A package that has only
/// a source archive is built to read its metadata, in the same sandbox,
/// with the same limits and network, as the build that installs it later
/// would. `--quiet`: the lockfile goes to `out` only, not also into the
/// log; uv's errors are still written. The helper holds the same command
/// for its resolution unit.
pub fn resolve_steps(
    uv: &std::path::Path,
    interpreter: &std::path::Path,
    python_version: &str,
    out: &std::path::Path,
) -> Vec<BuildStep> {
    let args = [
        "pip",
        "compile",
        openseat_types::requirements::FILE_NAME,
        "--format",
        "pylock.toml",
        "--python",
        &interpreter.to_string_lossy(),
        "--python-version",
        python_version,
        "--no-header",
        "--quiet",
        "-o",
        &out.to_string_lossy(),
    ];
    vec![BuildStep {
        program: uv.to_path_buf(),
        args: args.iter().map(|a| (*a).to_owned()).collect(),
    }]
}

/// The environment of a resolution's command: a build's, without an
/// environment to install into.
pub fn resolve_env(
    base: std::collections::BTreeMap<String, String>,
    build_dir: &std::path::Path,
) -> std::collections::BTreeMap<String, String> {
    let mut env = base;
    let cache = build_dir.join("cache").to_string_lossy().into_owned();
    env.insert("UV_CACHE_DIR".to_owned(), cache);
    env.insert("UV_PYTHON_DOWNLOADS".to_owned(), "never".to_owned());
    // No `uv.toml` or `pyproject.toml` of the host, of the Hub's user or
    // of the bundle changes the index or anything else.
    env.insert("UV_NO_CONFIG".to_owned(), "1".to_owned());
    env.insert("UV_NO_PROGRESS".to_owned(), "1".to_owned());
    env
}

/// The whole environment of the build's commands.
pub fn env(inputs: &BuildInputs<'_>) -> std::collections::BTreeMap<String, String> {
    let mut env = inputs.base_env();
    let env_dir = inputs.env_dir.to_string_lossy().into_owned();
    let cache = inputs
        .build_dir
        .join("cache")
        .to_string_lossy()
        .into_owned();
    env.insert("UV_CACHE_DIR".to_owned(), cache);
    // Real files in the environment, no links into the cache.
    env.insert("UV_LINK_MODE".to_owned(), "copy".to_owned());
    env.insert("UV_PYTHON_DOWNLOADS".to_owned(), "never".to_owned());
    // No configuration file of the host or of the Hub's user is read.
    env.insert("UV_NO_CONFIG".to_owned(), "1".to_owned());
    env.insert("UV_NO_PROGRESS".to_owned(), "1".to_owned());
    match inputs.spec.kind {
        // `UV_PROJECT_ENVIRONMENT` has no effect on `uv pip sync`.
        EnvKind::PythonPylock => env.insert("VIRTUAL_ENV".to_owned(), env_dir),
        _ => env.insert("UV_PROJECT_ENVIRONMENT".to_owned(), env_dir),
    };
    env
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{EnvironmentSpec, Interpreter};
    use crate::env::BuildSettings;
    use crate::env::lock_hosts::{self, LockInfo};
    use openseat_types::id::{BuildId, SpaceId};
    use std::path::Path;

    fn spec(kind: EnvKind) -> EnvironmentSpec {
        EnvironmentSpec {
            steps: Vec::new(),
            bundle: None,
            before_replacing: None,
            taking_up: None,
            key: "a".repeat(64),
            kind,
            lockfile: "/bundle/uv.lock".into(),
            interpreter: Interpreter {
                version: "3.13.1".into(),
                path: "/opt/python/3.13.1/bin/python3".into(),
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

    fn inputs<'a>(
        spec: &'a EnvironmentSpec,
        info: &'a LockInfo,
        settings: &'a BuildSettings,
        build_dir: &'a Path,
    ) -> BuildInputs<'a> {
        BuildInputs {
            spec,
            info,
            lockfile_text: "version = 1\n",
            env_dir: Path::new("/data/envs/aaaa"),
            build_dir,
            log: Path::new("/data/logs/builds/b.log"),
            proxy_port: 4321,
            settings,
        }
    }

    #[test]
    fn the_commands_for_uv_lock_are_those_of_the_specification() {
        let (spec, info, settings) = (
            spec(EnvKind::PythonUvLock),
            LockInfo::default(),
            BuildSettings::default(),
        );
        let inputs = inputs(&spec, &info, &settings, Path::new("/data/builds/b"));
        let steps = steps(&inputs);
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0].program, Path::new("/usr/lib/openseat/uv"));
        assert_eq!(
            steps[0].args,
            [
                "venv",
                "--python",
                "/opt/python/3.13.1/bin/python3",
                "/data/envs/aaaa"
            ]
        );
        assert_eq!(
            steps[1].args,
            [
                "sync",
                "--frozen",
                "--no-install-project",
                "--no-editable",
                "--python",
                "/opt/python/3.13.1/bin/python3",
                "--compile-bytecode"
            ]
        );
        let env = env(&inputs);
        assert_eq!(env["UV_PROJECT_ENVIRONMENT"], "/data/envs/aaaa");
        assert!(!env.contains_key("VIRTUAL_ENV"));
        assert_eq!(env["UV_CACHE_DIR"], "/data/builds/b/cache");
        assert_eq!(env["UV_LINK_MODE"], "copy");
        assert_eq!(env["UV_PYTHON_DOWNLOADS"], "never");
        assert_eq!(env["HTTPS_PROXY"], "http://127.0.0.1:4321");
        assert_eq!(env["NO_PROXY"], "");
        assert_eq!(env["HOME"], "/data/builds/b/home");
    }

    #[test]
    fn the_commands_for_pylock_use_the_virtual_environment_variable() {
        let (spec, info, settings) = (
            spec(EnvKind::PythonPylock),
            LockInfo::default(),
            BuildSettings::default(),
        );
        let inputs = inputs(&spec, &info, &settings, Path::new("/data/builds/b"));
        assert_eq!(
            steps(&inputs)[1].args,
            [
                "pip",
                "sync",
                "--require-hashes",
                "--compile-bytecode",
                "pylock.toml"
            ]
        );
        let env = env(&inputs);
        assert_eq!(env["VIRTUAL_ENV"], "/data/envs/aaaa");
        assert!(!env.contains_key("UV_PROJECT_ENVIRONMENT"));
    }

    #[test]
    fn the_operator_cannot_replace_the_builds_own_variables_by_accident() {
        let mut settings = BuildSettings::default();
        settings
            .extra_env
            .insert("SSL_CERT_FILE".into(), "/etc/ca.pem".into());
        settings
            .extra_env
            .insert("HTTPS_PROXY".into(), "http://elsewhere:1".into());
        settings
            .extra_env
            .insert("UV_LINK_MODE".into(), "symlink".into());
        let (spec, info) = (spec(EnvKind::PythonUvLock), LockInfo::default());
        let env = env(&inputs(&spec, &info, &settings, Path::new("/b")));
        assert_eq!(env["SSL_CERT_FILE"], "/etc/ca.pem");
        assert_eq!(env["HTTPS_PROXY"], "http://127.0.0.1:4321");
        assert_eq!(env["UV_LINK_MODE"], "copy");
    }

    #[test]
    fn the_project_file_holds_only_what_the_lockfile_records() {
        let text = project_file("tiny-app", Some(">=3.11"));
        let parsed: toml::Table = text.parse().unwrap();
        assert_eq!(parsed["project"]["name"].as_str(), Some("tiny-app"));
        assert_eq!(
            parsed["project"]["requires-python"].as_str(),
            Some(">=3.11")
        );
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed["project"].as_table().unwrap().len(), 3);
    }

    #[test]
    fn a_hostile_project_name_stays_a_name() {
        let name = "x\"\n[tool.uv]\nindex-url = \"https://evil.example\"\n#";
        let parsed: toml::Table = project_file(name, None).parse().unwrap();
        assert_eq!(parsed["project"]["name"].as_str(), Some(name));
        assert!(!parsed.contains_key("tool"));
    }

    #[test]
    fn the_project_directory_gets_the_lockfile_and_the_hubs_project_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("project")).unwrap();
        let text = include_str!("../../tests/fixtures/uv/uv.lock");
        let info = lock_hosts::read_uv_lock(text).unwrap();
        let (spec, settings) = (spec(EnvKind::PythonUvLock), BuildSettings::default());
        let mut inputs = inputs(&spec, &info, &settings, dir.path());
        inputs.lockfile_text = text;
        let job = job(&inputs).unwrap();
        assert_eq!(job.workdir, dir.path().join("project"));
        assert_eq!(
            std::fs::read_to_string(job.workdir.join("uv.lock")).unwrap(),
            text
        );
        let project = std::fs::read_to_string(job.workdir.join("pyproject.toml")).unwrap();
        assert!(project.contains("tiny-app"));
        assert_eq!(job.timeout, settings.timeout);
    }

    #[test]
    fn a_uv_lock_without_its_project_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("project")).unwrap();
        let (spec, info, settings) = (
            spec(EnvKind::PythonUvLock),
            LockInfo::default(),
            BuildSettings::default(),
        );
        let err = job(&inputs(&spec, &info, &settings, dir.path())).unwrap_err();
        assert_eq!(err.code, ErrorCode::RestorePackageBuildFailed);
        assert!(err.message.contains("uv lock"));
    }
}
