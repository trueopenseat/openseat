//! What the tests of builds on the `kubernetes` kind share: a stand-in
//! for uv that needs no network, the settings of builds that run it, and
//! a bundle to build from.

#![allow(dead_code)]

use crate::fixture::{Fixture, PYTHON};
use openseat_exec::backend::{EnvironmentSpec, Environments, Interpreter};
use openseat_exec::env::BuildSettings;
use openseat_exec::kubernetes::KubernetesBackend;
use openseat_types::id::SpaceId;
use openseat_types::plan::EnvironmentPlan;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const UV_LOCK: &str = include_str!("../fixtures/uv/uv.lock");
pub const PYLOCK: &str = include_str!("../fixtures/pylock/pylock.toml");

pub fn python_version() -> String {
    let output = std::process::Command::new(PYTHON)
        .args(["-c", "import platform; print(platform.python_version())"])
        .output()
        .expect("python runs");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// A stand-in for uv that needs no network. `venv` makes the directory
/// it is given, as uv does (and as uv, refuses one that is not empty).
/// Any other command is the restore: it must find the project the Hub
/// wrote in its working directory, a home and a cache it can write, and
/// then writes into the environment. Files in `gate` change what it
/// does: `fail`, `setuid`, `slow`, and `hold` (it waits for as long as
/// that file is there).
pub fn stand_in_uv(gate: &Path) -> PathBuf {
    let script = gate.join("uv");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             case \"$1\" in --version|-V) echo 'uv 0.0.0'; exit 0;; esac\n\
             if [ \"$1\" = venv ]; then\n\
               dir=\"$4\"\n\
               [ -z \"$(ls -A \"$dir\")\" ] || {{ echo 'the directory is not empty' >&2; exit 2; }}\n\
               mkdir -p \"$dir/bin\" \"$dir/lib\" || exit 1\n\
               echo made > \"$dir/pyvenv.cfg\"\n\
               ln -s \"$3\" \"$dir/bin/python\"\n\
               echo \"made the environment\"\n\
               exit 0\n\
             fi\n\
             env=\"${{UV_PROJECT_ENVIRONMENT:-$VIRTUAL_ENV}}\"\n\
             [ -f uv.lock ] || [ -f pylock.toml ] || {{ echo 'no project here' >&2; exit 9; }}\n\
             [ -d \"$HOME\" ] && [ -d \"$TMPDIR\" ] || {{ echo 'no home' >&2; exit 8; }}\n\
             echo cached > \"$UV_CACHE_DIR/c\" || exit 7\n\
             mkdir -p \"$env/lib/site\" || exit 6\n\
             cat uv.lock pylock.toml > \"$env/lib/site/locked\" 2>/dev/null\n\
             echo x > \"$env/lib/site/mod.py\"; chmod 755 \"$env/lib/site/mod.py\"\n\
             : > {gate}/inside\n\
             while [ -e {gate}/hold ]; do sleep 0.1; done\n\
             [ -e {gate}/setuid ] && chmod 4755 \"$env/lib/site/mod.py\"\n\
             [ -e {gate}/fail ] && {{ echo 'error: the package could not be installed' >&2; exit 3; }}\n\
             [ -e {gate}/slow ] && sleep 60\n\
             echo \"installed into the environment\"\n\
             exit 0\n",
            gate = gate.display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

pub fn builds(uv: PathBuf) -> BuildSettings {
    BuildSettings {
        uv,
        python: vec![Interpreter {
            version: python_version(),
            path: PYTHON.into(),
        }],
        timeout: Duration::from_secs(120),
        ..BuildSettings::default()
    }
}

pub fn bundle(f: &Fixture) -> PathBuf {
    let bundle = f.layout.data_dir().join("the-bundle");
    std::fs::create_dir_all(&bundle).unwrap();
    std::fs::write(bundle.join("uv.lock"), UV_LOCK).unwrap();
    std::fs::write(bundle.join("pylock.toml"), PYLOCK).unwrap();
    bundle
}

pub fn python_plan(lockfile: &str) -> EnvironmentPlan {
    EnvironmentPlan::PythonUv {
        lockfile: lockfile.into(),
        python: None,
    }
}

pub fn planned(backend: &KubernetesBackend, bundle: &Path, lockfile: &str) -> EnvironmentSpec {
    Environments::plan(backend, &python_plan(lockfile), bundle, SpaceId::new()).expect("plan")
}

/// Waits until `done`, looking every few milliseconds, for at most
/// thirty seconds.
pub async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let limit = std::time::Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(
            std::time::Instant::now() < limit,
            "waited too long for {what}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
