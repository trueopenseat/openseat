//! Repository tasks. `cargo xtask check-deps` enforces the dependency rule:
//! a crate may depend only on the workspace crates listed for it; a few
//! outside crates may be used only by the crates listed for them; and no
//! crate turns on a test-only feature of another in its normal
//! dependencies.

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
    // The root program of host-account sign-in (S3C-11).
    ("openseat-pam", &["openseat-types"]),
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

/// Outside crates that only the listed workspace crates may depend on.
const RESTRICTED: &[(&str, &[&str])] = &[
    // SAML (S3C-9): an alpha, pinned; the Hub reaches it through
    // `openseat_auth::saml` only.
    ("saml", &["openseat-auth"]),
    // PAM (S3C-11): links the host's libpam; only the root program
    // `openseat-pam` calls it.
    ("nonstick", &["openseat-pam"]),
];

/// Features that are for tests only: (crate, feature). A dev-dependency may
/// turn them on; a normal or build dependency may not.
const TEST_ONLY_FEATURES: &[(&str, &str)] = &[
    ("openseat-auth", "testing"),
    ("openseat-store", "race-hooks"),
];

/// One dependency of a workspace crate, as `cargo metadata` lists it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Dep {
    name: String,
    /// `None` for a normal dependency, else `dev` or `build`.
    kind: Option<String>,
    features: BTreeSet<String>,
}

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
    let mut detailed = BTreeMap::new();
    for package in metadata["packages"].as_array().into_iter().flatten() {
        let name = package["name"].as_str().unwrap_or_default().to_owned();
        let list: Vec<Dep> = package["dependencies"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|d| Dep {
                name: d["name"].as_str().unwrap_or_default().to_owned(),
                kind: d["kind"].as_str().map(str::to_owned),
                features: d["features"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|f| f.as_str())
                    .map(str::to_owned)
                    .collect(),
            })
            .collect();
        deps.insert(name.clone(), list.iter().map(|d| d.name.clone()).collect());
        detailed.insert(name, list);
    }
    let mut problems = violations(&deps);
    problems.extend(outside_violations(&detailed));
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
            // A crate's dev-dependency on itself turns on its own test
            // features for its integration tests.
            if dep == name {
                continue;
            }
            if deps.contains_key(dep) && !allowed.contains(&dep.as_str()) {
                problems.push(format!("crate `{name}` may not depend on `{dep}`"));
            }
        }
    }
    problems
}

/// Breaches of [`RESTRICTED`] and [`TEST_ONLY_FEATURES`]. `deps` maps each
/// workspace crate to its dependencies.
fn outside_violations(deps: &BTreeMap<String, Vec<Dep>>) -> Vec<String> {
    let mut problems = Vec::new();
    for (name, on) in deps {
        for dep in on {
            if let Some((_, allowed)) = RESTRICTED.iter().find(|(n, _)| *n == dep.name)
                && !allowed.contains(&name.as_str())
            {
                problems.push(format!("crate `{name}` may not depend on `{}`", dep.name));
            }
            if dep.kind.as_deref() == Some("dev") {
                continue;
            }
            for (krate, feature) in TEST_ONLY_FEATURES {
                if dep.name == *krate && dep.features.contains(*feature) {
                    problems.push(format!(
                        "crate `{name}` turns on the test-only feature `{feature}` of `{krate}` \
                         outside its dev-dependencies"
                    ));
                }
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

    fn dep(name: &str, kind: Option<&str>, features: &[&str]) -> Dep {
        Dep {
            name: name.to_owned(),
            kind: kind.map(str::to_owned),
            features: features.iter().map(|f| (*f).to_owned()).collect(),
        }
    }

    #[test]
    fn only_the_auth_crate_may_use_saml() {
        let mut g = BTreeMap::new();
        g.insert("openseat-auth".to_owned(), vec![dep("saml", None, &[])]);
        assert!(outside_violations(&g).is_empty());
        g.insert("openseat-hub".to_owned(), vec![dep("saml", None, &[])]);
        assert_eq!(
            outside_violations(&g),
            ["crate `openseat-hub` may not depend on `saml`"]
        );
    }

    #[test]
    fn only_the_pam_program_may_use_nonstick() {
        let mut g = BTreeMap::new();
        g.insert("openseat-pam".to_owned(), vec![dep("nonstick", None, &[])]);
        assert!(outside_violations(&g).is_empty());
        g.insert("openseat-auth".to_owned(), vec![dep("nonstick", None, &[])]);
        assert_eq!(
            outside_violations(&g),
            ["crate `openseat-auth` may not depend on `nonstick`"]
        );
    }

    #[test]
    fn a_test_only_feature_is_for_dev_dependencies() {
        let mut g = BTreeMap::new();
        g.insert(
            "openseat-hub".to_owned(),
            vec![dep("openseat-auth", Some("dev"), &["testing"])],
        );
        assert!(outside_violations(&g).is_empty());
        g.insert(
            "openseat-hub".to_owned(),
            vec![dep("openseat-auth", None, &["testing"])],
        );
        assert_eq!(outside_violations(&g).len(), 1);
        g.insert(
            "openseat-hub".to_owned(),
            vec![dep("openseat-auth", Some("build"), &["testing"])],
        );
        assert_eq!(outside_violations(&g).len(), 1);
    }
}
