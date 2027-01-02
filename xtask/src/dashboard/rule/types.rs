//! `crates/openseat-types` is compiled into the page too. It is read by the
//! Hub's reviews, so here is only what could open a door of this rule from
//! outside `dashboard/`: code at build time, a macro for others, a source that
//! is not read, and our method for an address that was checked.

use super::tokens::{self, Token};
use super::{Door, Problem, Read};
use std::path::Path;
use toml::{Table, Value};

/// Its crates. Each is in the page.
const CRATES: [&str; 7] = [
    "croner",
    "jiff",
    "serde",
    "serde_json",
    "sha2",
    "toml",
    "uuid",
];

/// Reads the crate at `dir`.
pub fn check(dir: &Path) -> Result<Read, Vec<Problem>> {
    let mut problems = Vec::new();
    let mut read = Read::default();
    if dir.join("build.rs").exists() {
        problems.push(problem("build.rs", "a build script".to_owned()));
    }
    match std::fs::read_to_string(dir.join("Cargo.toml")) {
        Ok(text) => problems.extend(check_manifest(&text)),
        Err(e) => problems.push(problem("Cargo.toml", e.to_string())),
    }
    walk(dir, "src", &mut read, &mut problems);
    if read.files == 0 || read.tokens == 0 {
        problems.push(problem("src", "nothing was read".to_owned()));
    }
    if problems.is_empty() {
        Ok(read)
    } else {
        Err(problems)
    }
}

fn problem(file: &str, what: String) -> Problem {
    Problem {
        door: Door::Types,
        file: format!("../crates/openseat-types/{file}"),
        what,
    }
}

pub fn check_manifest(text: &str) -> Vec<Problem> {
    let table: Table = match text.parse() {
        Ok(table) => table,
        Err(e) => return vec![problem("Cargo.toml", format!("{e}"))],
    };
    let mut problems = Vec::new();
    let mut refuse = |what: String| problems.push(problem("Cargo.toml", what));
    for key in ["build", "links"] {
        if table.get("package").and_then(|s| s.get(key)).is_some() {
            refuse(format!("`package.{key}`"));
        }
    }
    for key in ["lib", "build-dependencies", "patch", "replace"] {
        if table.contains_key(key) {
            refuse(format!("`{key}`"));
        }
    }
    let targets = table.get("target").and_then(Value::as_table);
    let of_targets = targets.into_iter().flat_map(|t| t.values());
    for section in std::iter::once(&Value::Table(table.clone())).chain(of_targets) {
        if section.get("build-dependencies").is_some() {
            refuse("`build-dependencies` of a target".to_owned());
        }
        let crates = section.get("dependencies").and_then(Value::as_table);
        for (name, how) in crates.into_iter().flatten() {
            if !CRATES.contains(&name.as_str()) {
                refuse(format!("the crate {name} is new in the page"));
            }
            // Its version and its source stand in the root's manifest.
            let keys = how.as_table().into_iter().flat_map(|t| t.keys());
            let known = ["workspace", "features", "default-features", "optional"];
            if how.get("workspace").and_then(Value::as_bool) != Some(true)
                || keys.into_iter().any(|key| !known.contains(&key.as_str()))
            {
                refuse(format!("the crate {name} is not the workspace's"));
            }
        }
    }
    problems
}

fn walk(dir: &Path, below: &str, read: &mut Read, problems: &mut Vec<Problem>) {
    let entries = match std::fs::read_dir(dir.join(below)) {
        Ok(entries) => entries,
        Err(e) => return problems.push(problem(below, e.to_string())),
    };
    for entry in entries {
        let found = entry.and_then(|entry| Ok((entry.file_type()?, entry.file_name())));
        let (kind, name) = match found {
            Ok((kind, name)) => (kind, format!("{below}/{}", name.to_string_lossy())),
            Err(e) => return problems.push(problem(below, e.to_string())),
        };
        if kind.is_dir() {
            walk(dir, &name, read, problems);
        } else if !kind.is_file() {
            problems.push(problem(&name, "a link".to_owned()));
        } else if name.ends_with(".rs") {
            let text = std::fs::read_to_string(dir.join(&name)).map_err(|e| e.to_string());
            match text.and_then(|text| tokens::read(&text)) {
                Ok(tokens) => {
                    read.files += 1;
                    read.tokens += tokens.len();
                    let found = check_source(&tokens);
                    problems.extend(found.into_iter().map(|what| problem(&name, what)));
                }
                Err(e) => problems.push(problem(&name, e)),
            }
        } else {
            problems.push(problem(&name, "a file that is not Rust".to_owned()));
        }
    }
}

pub fn check_source(tokens: &[Token]) -> Vec<String> {
    let mut found = Vec::new();
    let in_attribute = attributes(tokens);
    for (at, token) in tokens.iter().enumerate() {
        let Token::Name(name) = token else { continue };
        let rest = &tokens[at + 1..];
        let before = at.checked_sub(1).map(|i| &tokens[i]);
        if name.starts_with("r#") {
            found.push(format!("`{name}`, a name that is spelt another way"));
        }
        let gets_text = matches!(rest, [Token::Sign('='), Token::Text(_), ..]);
        match name.as_str() {
            "macro_export" => found.push("a macro for other crates (`macro_export`)".to_owned()),
            "checked_href" => found.push("`checked_href` is the dashboard's".to_owned()),
            "extern" => found.push("`extern`".to_owned()),
            // In an attribute, or given to a macro that puts it into one.
            "path"
                if in_attribute[at] && rest.first() == Some(&Token::Sign('='))
                    || gets_text && !is_variable(before) =>
            {
                found.push("a source under another name (`path`)".to_owned());
            }
            _ if in_attribute[at]
                && before == Some(&Token::Sign('$'))
                && rest.first() == Some(&Token::Sign('=')) =>
            {
                found.push("an attribute whose name is a `$` of a macro".to_owned());
            }
            // A text, which is never read as Rust.
            "include_str"
                if matches!(
                    rest,
                    [
                        Token::Sign('!'),
                        Token::Open('('),
                        Token::Text(_),
                        Token::Close(')'),
                        ..
                    ]
                ) => {}
            "include" | "include_str" | "include_bytes" => {
                found.push(format!("a source that is not read (`{name}`)"));
            }
            "use" => {
                // This crate has no `ui`.
                for name in tokens::macros_brought(rest, |_| false) {
                    found.push(format!("a `use` that brings another `{name}`"));
                }
            }
            _ => {}
        }
    }
    found
}

fn is_variable(before: Option<&Token>) -> bool {
    matches!(before, Some(Token::Name(word)) if word == "let" || word == "mut")
}

/// For each token whether it stands in the brackets of `#[…]` or `#![…]`.
fn attributes(tokens: &[Token]) -> Vec<bool> {
    let mut inside = vec![false; tokens.len()];
    for at in 0..tokens.len() {
        let open = match &tokens[at..] {
            [Token::Sign('#'), Token::Open('['), ..] => at + 1,
            [Token::Sign('#'), Token::Sign('!'), Token::Open('['), ..] => at + 2,
            _ => continue,
        };
        inside[open..=open + tokens::end_of(&tokens[open..])].fill(true);
    }
    inside
}
