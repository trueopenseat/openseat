//! Repository tasks. `cargo xtask check-deps` enforces the dependency rule:
//! a crate may depend only on the workspace crates listed for it.

use std::collections::{BTreeMap, BTreeSet};
use std::process::{Command, ExitCode};

/// The workspace crates each crate may depend on.
const ALLOWED: &[(&str, &[&str])] = &[
    ("openseat-types", &[]),
    ("openseat-telemetry", &[]),
    ("openseat-store", &["openseat-types", "openseat-telemetry"]),
    (
        "openseat-secrets",
        &["openseat-types", "openseat-telemetry"],
    ),
    (
        "openseat-content",
        &["openseat-types", "openseat-telemetry"],
    ),
    ("openseat-exec", &["openseat-types", "openseat-telemetry"]),
    ("openseat-helper", &["openseat-types"]),
    (
        "openseat-dispatch",
        &["openseat-types", "openseat-telemetry", "openseat-exec"],
    ),
    (
        "openseat-auth",
        &[
            "openseat-types",
            "openseat-telemetry",
            "openseat-store",
            "openseat-secrets",
        ],
    ),
    (
        "openseat-proxy",
        &["openseat-types", "openseat-telemetry", "openseat-dispatch"],
    ),
    (
        "openseat-deploy",
        &[
            "openseat-types",
            "openseat-telemetry",
            "openseat-store",
            "openseat-secrets",
            "openseat-content",
            "openseat-exec",
            "openseat-dispatch",
        ],
    ),
    ("openseat-mail", &["openseat-types"]),
    // The Connect extension acts only through the Hub's API and converts
    // only what it is handed (C2, C3).
    ("openseat-ext-connect", &["openseat-types"]),
    (
        "openseat-integrations",
        &[
            "openseat-types",
            "openseat-telemetry",
            "openseat-store",
            "openseat-secrets",
        ],
    ),
    (
        "openseat-hub",
        &[
            "openseat-types",
            "openseat-telemetry",
            "openseat-store",
            "openseat-secrets",
            "openseat-content",
            "openseat-exec",
            "openseat-dispatch",
            "openseat-auth",
            "openseat-proxy",
            "openseat-deploy",
            "openseat-integrations",
            "openseat-mail",
            "openseat-ext-connect",
        ],
    ),
    (
        "openseat-cli",
        &[
            "openseat-types",
            "openseat-telemetry",
            "openseat-ext-connect",
        ],
    ),
    ("openseat-e2e", &["openseat-types"]),
    ("xtask", &[]),
];

fn main() -> ExitCode {
    let task = std::env::args().nth(1);
    match task.as_deref() {
        Some("check-deps") => match check_deps() {
            Ok(()) => ExitCode::SUCCESS,
            Err(problems) => {
                for p in problems {
                    eprintln!("check-deps: {p}");
                }
                ExitCode::FAILURE
            }
        },
        _ => {
            eprintln!("usage: cargo xtask check-deps");
            ExitCode::FAILURE
        }
    }
}

fn check_deps() -> Result<(), Vec<String>> {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let output = Command::new(cargo)
        .args(["metadata", "--format-version", "1", "--no-deps"])
        .output()
        .map_err(|e| vec![format!("cannot run cargo metadata: {e}")])?;
    if !output.status.success() {
        return Err(vec![format!(
            "cargo metadata failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )]);
    }
    let metadata: serde_json::Value = serde_json::from_slice(&output.stdout)
        .map_err(|e| vec![format!("cannot read cargo metadata: {e}")])?;
    let mut deps = BTreeMap::new();
    for package in metadata["packages"].as_array().into_iter().flatten() {
        let name = package["name"].as_str().unwrap_or_default().to_owned();
        let on: BTreeSet<String> = package["dependencies"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|d| d["name"].as_str())
            .map(str::to_owned)
            .collect();
        deps.insert(name, on);
    }
    let problems = violations(&deps);
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

/// Returns one message per breach of the rule. `deps` maps each workspace
/// crate to the names of everything it depends on.
fn violations(deps: &BTreeMap<String, BTreeSet<String>>) -> Vec<String> {
    let mut problems = Vec::new();
    for (name, on) in deps {
        let Some((_, allowed)) = ALLOWED.iter().find(|(n, _)| n == name) else {
            problems.push(format!(
                "crate `{name}` is not listed in the dependency rule"
            ));
            continue;
        };
        for dep in on {
            if deps.contains_key(dep) && !allowed.contains(&dep.as_str()) {
                problems.push(format!("crate `{name}` may not depend on `{dep}`"));
            }
        }
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;

    fn graph(edges: &[(&str, &[&str])]) -> BTreeMap<String, BTreeSet<String>> {
        edges
            .iter()
            .map(|(n, d)| ((*n).to_owned(), d.iter().map(|s| (*s).to_owned()).collect()))
            .collect()
    }

    #[test]
    fn allowed_dependencies_pass() {
        let g = graph(&[
            ("openseat-types", &["serde"]),
            ("openseat-exec", &["openseat-types"]),
            ("openseat-dispatch", &["openseat-types", "openseat-exec"]),
        ]);
        assert!(violations(&g).is_empty());
    }

    #[test]
    fn a_forbidden_dependency_is_reported() {
        let g = graph(&[
            ("openseat-types", &[]),
            ("openseat-store", &["openseat-types"]),
            ("openseat-proxy", &["openseat-store"]),
        ]);
        assert_eq!(
            violations(&g),
            ["crate `openseat-proxy` may not depend on `openseat-store`"]
        );
    }

    #[test]
    fn types_may_depend_on_no_workspace_crate() {
        let g = graph(&[
            ("openseat-telemetry", &[]),
            ("openseat-types", &["openseat-telemetry"]),
        ]);
        assert_eq!(violations(&g).len(), 1);
    }

    #[test]
    fn the_connect_extension_may_not_depend_on_the_store() {
        let g = graph(&[
            ("openseat-types", &[]),
            ("openseat-store", &["openseat-types"]),
            (
                "openseat-ext-connect",
                &["openseat-types", "openseat-store", "serde"],
            ),
        ]);
        assert_eq!(
            violations(&g),
            ["crate `openseat-ext-connect` may not depend on `openseat-store`"]
        );
    }

    #[test]
    fn an_unlisted_crate_is_reported() {
        let g = graph(&[("openseat-surprise", &[])]);
        assert_eq!(violations(&g).len(), 1);
    }
}
