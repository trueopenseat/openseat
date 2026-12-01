//! `openseat-hub check`: validates the configuration and tests the host
//! without starting the server.

use crate::api::admin::tool_version;
use crate::state::{established_text, has_protection, warnings};
use crate::{config, listener, startup};
use openseat_types::config::{HubConfig, Interpreter, Protection};
use std::fmt::Write;
use std::path::Path;

/// What provides a protection, for the operator who must add it.
fn provided_by(protection: Protection) -> &'static str {
    match protection {
        Protection::FsIsolation => {
            "the `systemd` backend: each instance's unit sees only its own files \
             (mount namespaces; needs the helper and systemd)"
        }
        Protection::DistinctIdentity => {
            "the `systemd` backend: the helper gives each space a user id from \
             `isolation.uid_range`"
        }
        Protection::ResourceLimits => {
            "cgroup v2, mounted and delegated to systemd: CPU, memory and process limits of \
             each unit"
        }
        Protection::PeerIsolation => {
            "the `systemd` backend: private network namespaces and per-instance socket \
             directories"
        }
        Protection::NetworkPolicy => {
            "the `systemd` backend: network namespaces and address filters per unit"
        }
        Protection::SurvivesHubRestart => {
            "systemd as the service manager: instances are units of their own, not children \
             of the Hub"
        }
    }
}

/// The version an interpreter reports, if it runs.
async fn interpreter_version(kind: &str, path: &Path) -> Option<String> {
    let mut command = tokio::process::Command::new(path);
    if kind == "python" {
        command.args(["-c", "import platform; print(platform.python_version())"]);
    } else {
        command.arg("--version");
    }
    let output = command
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).into_owned()
        + &String::from_utf8_lossy(&output.stderr);
    text.split_whitespace()
        .find(|word| word.as_bytes().first().is_some_and(u8::is_ascii_digit) && word.contains('.'))
        .map(str::to_owned)
}

async fn check_interpreters(
    out: &mut String,
    kind: &str,
    list: &[Interpreter],
    problems: &mut u32,
) {
    for interpreter in list {
        let path = interpreter.path.display();
        match interpreter_version(kind, &interpreter.path).await {
            // `3.13` in the file fits an interpreter that reports `3.13.1`.
            Some(found)
                if found == interpreter.version
                    || found.starts_with(&format!("{}.", interpreter.version)) =>
            {
                let _ = writeln!(
                    out,
                    "  {kind} {}: found at {path} ({found})",
                    interpreter.version
                );
            }
            Some(found) => {
                *problems += 1;
                let _ = writeln!(
                    out,
                    "  {kind} {}: WRONG VERSION: {path} is {found}; correct `version` or `path` \
                     in [[interpreters.{kind}]]",
                    interpreter.version
                );
            }
            None => {
                *problems += 1;
                let _ = writeln!(
                    out,
                    "  {kind} {}: NOT FOUND: {path} does not run; install it or correct the \
                     path (`openseat-hub detect-interpreters` lists what is installed)",
                    interpreter.version
                );
            }
        }
    }
}

/// Checks a configuration that parsed. Returns the report and whether
/// the Hub would serve deployments with it.
pub async fn report(config: &HubConfig) -> (String, bool) {
    let mut out = String::new();
    let mut problems = 0u32;
    let layout = config::layout(config);
    let backend_config = config.default_backend();
    let backend = startup::backend(config, &layout).dynamic();
    let caps = backend.capabilities();

    // The standing warning of a testing-only backend is the first line.
    for warning in warnings(config, &caps) {
        let _ = writeln!(out, "warning: {warning}");
    }
    let _ = writeln!(out, "configuration: valid");
    let _ = writeln!(
        out,
        "  hub: {}   spaces: {}",
        config::hub_origin(config),
        config::deploy_config(config).address.address("<space>").url
    );

    let _ = writeln!(out, "listener:");
    match listener::tls_config(config) {
        Ok(Some(_)) => {
            let _ = writeln!(out, "  TLS on {}: certificates read", config.server.listen);
        }
        Ok(None) => {
            let _ = writeln!(
                out,
                "  plain HTTP on {}: put a TLS-terminating reverse proxy in front",
                config.server.listen
            );
        }
        Err(e) => {
            problems += 1;
            let _ = writeln!(out, "  PROBLEM: {e}");
        }
    }

    let _ = writeln!(out, "interpreters:");
    check_interpreters(
        &mut out,
        "python",
        &config.interpreters.python,
        &mut problems,
    )
    .await;
    check_interpreters(&mut out, "r", &config.interpreters.r, &mut problems).await;
    let _ = writeln!(out, "tools:");
    match tool_version(&config.tools.uv).await {
        Some(version) => {
            let _ = writeln!(
                out,
                "  uv: found at {} ({version})",
                config.tools.uv.display()
            );
        }
        None if config.interpreters.python.is_empty() => {
            let _ = writeln!(
                out,
                "  uv: not found; not needed without Python interpreters"
            );
        }
        None => {
            problems += 1;
            let _ = writeln!(
                out,
                "  uv: NOT FOUND: {} does not run; install uv there or set `tools.uv`",
                config.tools.uv.display()
            );
        }
    }

    let required = config.required_protections(backend_config);
    let _ = writeln!(
        out,
        "backend `{}` ({:?}): the six protections",
        backend_config.name, backend_config.kind
    );
    for report in &caps.protections {
        let name = report.protection.as_str();
        let protection = Protection::ALL.into_iter().find(|p| p.as_str() == name);
        let is_required = protection.is_some_and(|p| required.contains(&p));
        let present = protection.is_some_and(|p| has_protection(&caps, p));
        let _ = writeln!(
            out,
            "  {name}: instances {}; builds {}{}",
            established_text(&report.instances),
            established_text(&report.builds),
            if is_required { "" } else { " (not required)" }
        );
        if let Some(protection) = protection
            && !present
        {
            let _ = writeln!(out, "      provided by {}", provided_by(protection));
            if is_required {
                problems += 1;
                let _ = writeln!(
                    out,
                    "      REQUIRED by isolation.require: every deployment is refused with \
                     `isolation.protection_missing` until it is present"
                );
            }
        }
    }

    let ok = problems == 0;
    let _ = writeln!(
        out,
        "{}",
        if ok {
            "result: ready".to_owned()
        } else {
            format!("result: {problems} problem(s) to fix")
        }
    );
    (out, ok)
}

/// Runs the check for a configuration file. The text goes to standard
/// output; `false` means something must be fixed.
pub async fn run(config_path: &Path) -> (String, bool) {
    match config::load(config_path) {
        Ok(config) => {
            listener::install_crypto_provider();
            report(&config).await
        }
        Err(problem) => (format!("configuration: INVALID\n  {problem}\n"), false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn process_config(dir: &Path, python: &str) -> HubConfig {
        HubConfig::parse(&format!(
            "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8080\"\n\
             data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
             [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
             [tools]\nuv = \"{0}/no-uv\"\n\
             [[interpreters.python]]\nversion = \"3.1\"\npath = \"{python}\"\n\
             [[backends]]\nname = \"testing\"\nkind = \"process\"\ndefault = true\n",
            dir.display()
        ))
        .unwrap()
    }

    #[tokio::test]
    async fn the_testing_backend_is_named_first_with_every_protection_it_lacks() {
        let dir = tempfile::tempdir().unwrap();
        let (text, ok) = report(&process_config(dir.path(), "/nonexistent/python3")).await;
        assert!(
            text.starts_with("warning: TESTING ONLY: content is not isolated"),
            "{text}"
        );
        for protection in Protection::ALL {
            let line = text
                .lines()
                .find(|l| l.trim_start().starts_with(&format!("{protection}:")))
                .unwrap_or_else(|| panic!("{protection} is not reported:\n{text}"));
            assert!(line.contains("MISSING"), "{line}");
        }
        assert!(text.contains("provided by"), "{text}");
        // The interpreter and uv of this configuration do not exist.
        assert!(text.contains("python 3.1: NOT FOUND"), "{text}");
        assert!(text.contains("uv: NOT FOUND"), "{text}");
        assert!(!ok);
        assert!(text.trim_end().ends_with("problem(s) to fix"), "{text}");
    }

    #[tokio::test]
    async fn a_file_that_does_not_parse_names_the_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.toml");
        std::fs::write(&path, "[server]\nlisten = \"127.0.0.1:1\"\n").unwrap();
        let (text, ok) = run(&path).await;
        assert!(!ok);
        assert!(text.contains("server.hub_host"), "{text}");
    }
}
