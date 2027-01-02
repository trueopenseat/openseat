//! The manifests are compared whole with what is written here. So a crate, a
//! feature, a build script, a patch and a path come in only with a change of
//! this file, which a reviewer sees.

use super::{Door, Problem};
use std::collections::{BTreeMap, BTreeSet};
use toml::{Table, Value};

const WORKSPACE: &str = r#"
[workspace]
resolver = "3"
members = ["core", "app"]

[workspace.package]
version = "0.0.0"
edition = "2024"
license = "Apache-2.0"
publish = false

[workspace.dependencies]
dashboard-core = { path = "core" }
openseat-types = { path = "../crates/openseat-types" }
leptos = { version = "=0.8.23", default-features = false, features = ["csr"] }
wasm-bindgen = "=0.2.130"
web-sys = { version = "=0.3.107", features = ["Document", "Element", "HtmlElement", "Node"] }

[workspace.lints.rust]
unsafe_code = "forbid"

[workspace.lints.clippy]
all = { level = "warn", priority = -1 }

[profile.release]
opt-level = "z"
lto = true
codegen-units = 1
panic = "abort"
"#;

const CORE: &str = r#"
[package]
name = "dashboard-core"
description = "What the dashboard decides without a browser."
version.workspace = true
edition.workspace = true
license.workspace = true
publish.workspace = true

[dependencies]
openseat-types.workspace = true

[lints]
workspace = true
"#;

const APP: &str = r#"
[package]
name = "dashboard-app"
description = "The dashboard's page: a module for the browser."
version.workspace = true
edition.workspace = true
license.workspace = true
publish.workspace = true

[lib]
crate-type = ["cdylib", "rlib"]

[dependencies]
dashboard-core.workspace = true
leptos.workspace = true
wasm-bindgen.workspace = true
web-sys.workspace = true

[lints]
workspace = true
"#;

/// The channel is compared with the root's elsewhere.
const TOOLCHAIN: [&str; 3] = ["channel", "components", "targets"];

/// The name of every crate of the lock, so that a review sees a new one.
const CRATES: &str = "crates.txt";

/// The crates of the repository; each other one is from crates.io.
const OURS: [&str; 3] = ["dashboard-app", "dashboard-core", "openseat-types"];
const REGISTRY: &str = "registry+https://github.com/rust-lang/crates.io-index";

pub fn check(sources: &BTreeMap<String, String>) -> Vec<Problem> {
    let mut problems = Vec::new();
    let mut problem = |file: &str, what: String| {
        problems.push(Problem {
            door: Door::Manifests,
            file: file.to_owned(),
            what,
        });
    };
    let read = |file: &str| -> Result<Table, String> {
        let text = sources.get(file).ok_or("it is not there")?;
        text.parse().map_err(|e: toml::de::Error| e.to_string())
    };
    for (file, want) in [
        ("Cargo.toml", WORKSPACE),
        ("core/Cargo.toml", CORE),
        ("app/Cargo.toml", APP),
    ] {
        let want: Table = match want.parse() {
            Ok(want) => want,
            Err(e) => {
                return vec![Problem {
                    door: Door::Manifests,
                    file: file.to_owned(),
                    what: format!("the rule's own copy of it cannot be read: {e}"),
                }];
            }
        };
        match read(file) {
            Ok(table) => {
                for place in differences("", &table, &want) {
                    problem(
                        file,
                        format!("`{place}` is not as the rule has it (rule/manifests.rs)"),
                    );
                }
            }
            Err(e) => problem(file, e),
        }
    }
    match read("rust-toolchain.toml") {
        Ok(table) => {
            let toolchain = table.get("toolchain").and_then(Value::as_table);
            let keys = toolchain.into_iter().flat_map(|t| t.keys());
            for key in keys.filter(|key| !TOOLCHAIN.contains(&key.as_str())) {
                problem("rust-toolchain.toml", format!("`{key}` is not expected"));
            }
        }
        Err(e) => problem("rust-toolchain.toml", e),
    }
    match read("Cargo.lock") {
        Ok(table) => {
            let packages = table.get("package").and_then(Value::as_array);
            if packages.is_none_or(Vec::is_empty) {
                problem("Cargo.lock", "it names no crate".to_owned());
            }
            let names = packages.into_iter().flatten();
            let names = names.filter_map(|p| p.get("name").and_then(Value::as_str));
            let there: BTreeSet<&str> = names.collect();
            let listed = sources.get(CRATES).map_or("", String::as_str);
            let listed: BTreeSet<&str> = listed
                .lines()
                .filter(|line| !line.is_empty() && !line.starts_with('#'))
                .collect();
            for name in there.symmetric_difference(&listed) {
                let what = if there.contains(name) {
                    "is new: a crate comes in by a decision (FE-6); then add it"
                } else {
                    "is no longer in the lock"
                };
                problem(CRATES, format!("{name} {what}"));
            }
            for package in packages.into_iter().flatten() {
                let text = |key: &str| package.get(key).and_then(Value::as_str);
                let name = text("name").unwrap_or("?");
                let known = match text("source") {
                    None => OURS.contains(&name),
                    Some(source) => source == REGISTRY && text("checksum").is_some(),
                };
                if !known {
                    problem("Cargo.lock", format!("{name} is not from crates.io"));
                }
            }
        }
        Err(e) => problem("Cargo.lock", e),
    }
    problems
}

/// The places where two tables differ, as far down as both have a table.
fn differences(at: &str, have: &Table, want: &Table) -> Vec<String> {
    let mut found = Vec::new();
    let more = have.keys().filter(|key| !want.contains_key(*key));
    for key in want.keys().chain(more) {
        let place = if at.is_empty() {
            key.clone()
        } else {
            format!("{at}.{key}")
        };
        match (have.get(key), want.get(key)) {
            (Some(Value::Table(a)), Some(Value::Table(b))) => {
                found.extend(differences(&place, a, b));
            }
            (a, b) if a == b => {}
            _ => found.push(place),
        }
    }
    found
}
