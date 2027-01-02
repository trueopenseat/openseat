//! The first door: which files there may be. What is not a file of this list
//! would not be read by the other doors, or would be read by Cargo.

use super::{Door, Problem};
use std::collections::BTreeMap;
use std::path::Path;

/// The files of the directory itself.
const TOP: &[&str] = &[
    ".gitignore",
    ".npmrc",
    "Cargo.lock",
    "Cargo.toml",
    "build.mjs",
    "crates.txt",
    "deny.toml",
    "glue-allow.txt",
    "package-lock.json",
    "package.json",
    "rust-toolchain.toml",
    "tools.toml",
    "tsconfig.json",
];

const STATIC: &[&str] = &[
    "app.css",
    "index.html",
    "rust.html",
    "theme-init.js",
    "theme.toml",
    "tokens.css",
];

/// What tools make there. Git does not keep it, and it is not read.
const MADE: [&str; 3] = ["node_modules", "out", "target"];

/// Whether a file may be there.
pub fn allowed(path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').collect();
    let plain = |name: &str| {
        name.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'.'))
            && !name.starts_with('.')
    };
    match parts.as_slice() {
        [name] => TOP.contains(name),
        ["static", name] => STATIC.contains(name),
        // The classic dashboard, until it goes.
        ["src", name] => plain(name) && name.ends_with(".ts"),
        ["app" | "core", "Cargo.toml"] | ["app", "src", "start.js"] => true,
        ["app" | "core", "src" | "tests", rest @ ..] => {
            rest.iter().all(|name| plain(name)) && path.ends_with(".rs")
        }
        _ => false,
    }
}

/// The files that Git keeps where only tools write. They would not be read.
pub fn tracked(repo: &Path) -> Vec<Problem> {
    let problem = |file: &str, what: &str| Problem {
        door: Door::Files,
        file: file.to_owned(),
        what: what.to_owned(),
    };
    let output = std::process::Command::new("git")
        .current_dir(repo)
        .args(["ls-files", "-z", "--"])
        .args(MADE.map(|dir| format!("dashboard/{dir}")))
        .output();
    match output {
        Ok(output) if output.status.success() => output
            .stdout
            .split(|b| *b == 0)
            .filter(|name| !name.is_empty())
            .map(|name| {
                let name = String::from_utf8_lossy(name);
                let name = name.strip_prefix("dashboard/").unwrap_or(&name);
                problem(name, "a file where only tools write")
            })
            .collect(),
        Ok(output) => vec![problem("", &String::from_utf8_lossy(&output.stderr))],
        Err(e) => vec![problem("", &format!("cannot start git: {e}"))],
    }
}

/// Every file of `dashboard` that the rule reads, by its path. A link, a file
/// that may not be there and one that is no text are problems.
pub fn read(dashboard: &Path) -> Result<BTreeMap<String, String>, Vec<Problem>> {
    let mut sources = BTreeMap::new();
    let mut problems = Vec::new();
    walk(dashboard, "", &mut sources, &mut problems);
    if problems.is_empty() {
        Ok(sources)
    } else {
        Err(problems)
    }
}

fn walk(
    root: &Path,
    below: &str,
    sources: &mut BTreeMap<String, String>,
    problems: &mut Vec<Problem>,
) {
    let mut problem = |file: &str, what: String| {
        problems.push(Problem {
            door: Door::Files,
            file: file.to_owned(),
            what,
        });
    };
    let entries = match std::fs::read_dir(root.join(below)) {
        Ok(entries) => entries,
        Err(e) => return problem(below, e.to_string()),
    };
    let mut dirs = Vec::new();
    for entry in entries {
        let found = entry.and_then(|entry| Ok((entry.file_type()?, entry.file_name())));
        let (kind, name) = match found {
            Ok(found) => found,
            Err(e) => return problem(below, e.to_string()),
        };
        let Some(name) = name.to_str() else {
            problem(below, format!("the name {name:?} is not text"));
            continue;
        };
        let path = if below.is_empty() {
            name.to_owned()
        } else {
            format!("{below}/{name}")
        };
        if MADE.contains(&path.as_str()) {
            continue;
        }
        if kind.is_symlink() {
            problem(&path, "a link".to_owned());
        } else if kind.is_dir() {
            dirs.push(path);
        } else if !allowed(&path) {
            problem(&path, "a file that is not on the list".to_owned());
        } else {
            match std::fs::read_to_string(root.join(&path)) {
                Ok(text) => {
                    sources.insert(path, text);
                }
                Err(e) => problem(&path, e.to_string()),
            }
        }
    }
    for dir in dirs {
        walk(root, &dir, sources, problems);
    }
}
