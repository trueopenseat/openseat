//! Repository tasks. `cargo xtask check-deps` enforces the dependency rule:
//! a crate may depend only on the workspace crates listed for it; a few
//! outside crates may be used only by the crates listed for them; and no
//! crate turns on a test-only feature of another in its normal
//! dependencies. `cargo xtask check-kinds` enforces kind-neutral code
//! (C37, C53): only the code of a backend kind names that kind.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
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
    // The `test` kind of backend: a release build does not know it.
    ("openseat-exec", "test-kind"),
    ("openseat-types", "test-kind"),
];

/// The names that only the code of a backend kind may use (C37, C53): the
/// kinds' types, the kinds by variant, and the helper's socket. Other code
/// reaches a backend through the set of backends, and displays a kind by
/// its name (`BackendKind::as_str`), never by matching it.
const KIND_NAMES: &[&str] = &[
    "ProcessBackend",
    "SystemdBackend",
    "FakeBackend",
    "BackendKind::",
    "HELPER_SOCKET",
];

/// Where those names may be used: a file, or every file under a directory
/// (ending in `/`), relative to the repository.
const KIND_CODE: &[&str] = &[
    "crates/openseat-exec/src/process.rs",
    "crates/openseat-exec/src/systemd/",
    "crates/openseat-exec/src/fake.rs",
    "crates/openseat-exec/src/kinds.rs",
    "crates/openseat-types/src/config.rs",
    "crates/openseat-types/src/helper_protocol.rs",
    "crates/openseat-helper/",
];

/// Single uses allowed elsewhere: (file, name, why).
const KIND_EXCEPTIONS: &[(&str, &str, &str)] = &[(
    "crates/openseat-hub/src/startup.rs",
    "HELPER_SOCKET",
    "the refusal of a testing backend beside the helper only looks for the socket (C22)",
)];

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
        Some("check-kinds") => match check_kinds() {
            Ok(()) => ExitCode::SUCCESS,
            Err(problems) => {
                for p in problems {
                    eprintln!("check-kinds: {p}");
                }
                ExitCode::FAILURE
            }
        },
        _ => {
            eprintln!("usage: cargo xtask check-deps | check-kinds");
            ExitCode::FAILURE
        }
    }
}

/// Reads every `.rs` file under each crate's `src` and reports each use of
/// a kind's name outside the kind's code. Tests (`tests/` directories and
/// a `#[cfg(test)] mod` at the end of a file) are not read.
fn check_kinds() -> Result<(), Vec<String>> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| vec!["cannot find the repository".to_owned()])?;
    let crates = std::fs::read_dir(root.join("crates"))
        .map_err(|e| vec![format!("cannot read the crates: {e}")])?;
    let mut files = Vec::new();
    for entry in crates.flatten() {
        rust_files(&entry.path().join("src"), &mut files);
    }
    files.sort();
    let mut problems = Vec::new();
    for file in files {
        let relative = file
            .strip_prefix(&root)
            .unwrap_or(&file)
            .to_string_lossy()
            .replace('\\', "/");
        match std::fs::read_to_string(&file) {
            Ok(text) => problems.extend(kind_violations(&relative, &text)),
            Err(e) => problems.push(format!("cannot read {relative}: {e}")),
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

fn rust_files(dir: &Path, into: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, into);
        } else if path.extension().is_some_and(|e| e == "rs") {
            into.push(path);
        }
    }
}

/// Returns one message per use of a kind's name in `text`, the file at
/// `path` (relative to the repository), unless that file is a kind's code
/// or the use is an exception. Comments are not read; reading stops at a
/// `#[cfg(test)]` module.
fn kind_violations(path: &str, text: &str) -> Vec<String> {
    if KIND_CODE
        .iter()
        .any(|allowed| path == *allowed || (allowed.ends_with('/') && path.starts_with(allowed)))
    {
        return Vec::new();
    }
    let mut problems = Vec::new();
    let mut lines = text.lines().enumerate().peekable();
    while let Some((number, line)) = lines.next() {
        let code = line.split("//").next().unwrap_or_default();
        if code.trim() == "#[cfg(test)]"
            && lines
                .peek()
                .is_some_and(|(_, next)| next.trim_start().starts_with("mod "))
        {
            break;
        }
        for name in KIND_NAMES {
            if !names(code, name) {
                continue;
            }
            if KIND_EXCEPTIONS
                .iter()
                .any(|(file, allowed, _)| *file == path && allowed == name)
            {
                continue;
            }
            problems.push(format!(
                "{path}:{}: `{name}` is named outside the code of a backend kind: \
                 reach the backend through the set of backends (C37, C53)",
                number + 1
            ));
        }
    }
    problems
}

/// Whether `code` uses `name` as a whole identifier (or path).
fn names(code: &str, name: &str) -> bool {
    let ident = |c: char| c.is_alphanumeric() || c == '_';
    code.match_indices(name).any(|(at, _)| {
        let before = code[..at].chars().next_back();
        let after = code[at + name.len()..].chars().next();
        !before.is_some_and(ident) && (name.ends_with(':') || !after.is_some_and(ident))
    })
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

    #[test]
    fn a_kind_is_named_only_in_its_own_code() {
        let line = "let b = openseat_exec::process::ProcessBackend::new(dir);";
        assert!(kind_violations("crates/openseat-exec/src/process.rs", line).is_empty());
        assert!(kind_violations("crates/openseat-exec/src/systemd/mod.rs", line).is_empty());
        assert!(kind_violations("crates/openseat-helper/src/main.rs", line).is_empty());
        let found = kind_violations("crates/openseat-hub/src/startup.rs", line);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].starts_with("crates/openseat-hub/src/startup.rs:1:"));
        for name in [
            "SystemdBackend::new(",
            "FakeBackend::new()",
            "BackendKind::Process =>",
        ] {
            assert_eq!(
                kind_violations("crates/openseat-deploy/src/runner.rs", name).len(),
                1,
                "{name}"
            );
        }
    }

    #[test]
    fn the_helper_socket_belongs_to_the_systemd_kind() {
        let line = "connect(HELPER_SOCKET)";
        assert_eq!(
            kind_violations("crates/openseat-exec/src/set.rs", line).len(),
            1
        );
        assert!(kind_violations("crates/openseat-types/src/helper_protocol.rs", line).is_empty());
        // The one exception: the presence check of the refusal at start.
        assert!(kind_violations("crates/openseat-hub/src/startup.rs", line).is_empty());
        assert_eq!(
            kind_violations("crates/openseat-hub/src/check.rs", line).len(),
            1
        );
    }

    #[test]
    fn comments_tests_and_longer_names_are_not_uses() {
        let path = "crates/openseat-hub/src/state.rs";
        assert!(kind_violations(path, "// once a SystemdBackend").is_empty());
        assert!(kind_violations(path, "struct SocketProcessBackendish;").is_empty());
        assert!(kind_violations(path, "let x = MY_HELPER_SOCKET_DIR;").is_empty());
        let text = "fn f() {}\n#[cfg(test)]\nmod tests {\n    use FakeBackend;\n}\n";
        assert!(kind_violations(path, text).is_empty());
        // A test attribute on one item does not end the reading.
        let text = "#[cfg(test)]\nfn helper() {}\nuse FakeBackend;\n";
        assert_eq!(kind_violations(path, text).len(), 1);
    }

    #[test]
    fn the_test_kind_is_for_dev_dependencies() {
        let mut g = BTreeMap::new();
        g.insert(
            "openseat-hub".to_owned(),
            vec![dep("openseat-exec", None, &["test-kind"])],
        );
        assert_eq!(outside_violations(&g).len(), 1);
        g.insert(
            "openseat-hub".to_owned(),
            vec![dep("openseat-exec", Some("dev"), &["test-kind"])],
        );
        assert!(outside_violations(&g).is_empty());
    }
}
