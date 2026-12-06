//! Every write of the Postgres store goes through a transaction, which the
//! `hub` lease fences (C56, C57(1)): no transaction begins once the local
//! deadline has passed, and none commits unless the lease row, read last,
//! still names this holder. This test reads the store's source, so that a
//! write method added later is caught without anyone listing it:
//!
//! - every method of a repository that runs a transaction
//!   (`with_retry!`) is in `kinds.rs`, whose test on a server runs it and
//!   checks that it begins a transaction;
//! - every other method of a repository sends no `INSERT`, `UPDATE` or
//!   `DELETE` and calls no `execute`: it only reads;
//! - the store's read helpers, which run outside a transaction, are never
//!   given a writing statement.

#![cfg(feature = "postgres")]

use openseat_store::postgres::kinds::KINDS;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

fn sources() -> BTreeMap<String, String> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/postgres");
    let mut files = BTreeMap::new();
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "rs") {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            files.insert(name, std::fs::read_to_string(&path).unwrap());
        }
    }
    assert!(files.len() > 20, "the store's sources were not found");
    files
}

/// The statements written as `const NAME: &str = "...";`, by name.
fn statements(files: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut found = BTreeMap::new();
    for text in files.values() {
        let mut rest = text.as_str();
        while let Some(at) = rest.find("const ") {
            rest = &rest[at + "const ".len()..];
            let Some(colon) = rest.find(':') else { break };
            let name = rest[..colon].trim();
            if !name
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
            {
                continue;
            }
            let after = rest[colon + 1..].trim_start();
            let Some(body) = after.strip_prefix("&str =") else {
                continue;
            };
            let body = body.trim_start();
            let Some(body) = body.strip_prefix('"') else {
                continue;
            };
            let Some(end) = body.find("\";") else { break };
            found.insert(name.to_owned(), body[..end].to_owned());
        }
    }
    found
}

/// The statements written in place, as `sql("...")`.
fn inline(text: &str) -> Vec<&str> {
    let mut found = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find("sql(\"") {
        rest = &rest[at + "sql(\"".len()..];
        let end = rest.find('"').unwrap_or(rest.len());
        found.push(&rest[..end]);
        rest = &rest[end..];
    }
    found
}

/// Whether a statement changes rows: `FOR UPDATE` and its kin only lock.
fn writes(statement: &str) -> bool {
    if statement.contains("INSERT INTO") || statement.contains("DELETE FROM") {
        return true;
    }
    let words: Vec<&str> = statement.split_whitespace().collect();
    words
        .iter()
        .enumerate()
        .any(|(at, word)| *word == "UPDATE" && (at == 0 || !matches!(words[at - 1], "FOR" | "KEY")))
}

fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// Whether `name` appears in `text` as a whole word.
fn names(text: &str, name: &str) -> bool {
    text.match_indices(name).any(|(at, _)| {
        let before = text[..at].chars().next_back();
        let after = text[at + name.len()..].chars().next();
        !before.is_some_and(is_word_char) && !after.is_some_and(is_word_char)
    })
}

/// The methods of every `impl <Repo> for PgStore`, with their bodies.
fn repository_methods(files: &BTreeMap<String, String>) -> Vec<(String, String, String)> {
    let mut methods = Vec::new();
    for (file, text) in files {
        let mut rest = text.as_str();
        while let Some(at) = rest.find("\nimpl ") {
            rest = &rest[at + 1..];
            let header_end = rest.find('\n').unwrap_or(rest.len());
            let header = &rest[..header_end];
            let block_end = rest.find("\n}\n").unwrap_or(rest.len());
            let block = &rest[header_end..block_end];
            rest = &rest[block_end..];
            if !(header.ends_with(" for PgStore {") && header.contains("Repo")) {
                continue;
            }
            let mut starts: Vec<usize> = block
                .match_indices("\n    fn ")
                .chain(block.match_indices("\n    async fn "))
                .map(|(at, _)| at)
                .collect();
            starts.sort_unstable();
            for (n, start) in starts.iter().enumerate() {
                let end = starts.get(n + 1).copied().unwrap_or(block.len());
                let body = &block[*start..end];
                let name: String = body
                    .trim_start()
                    .trim_start_matches("async ")
                    .trim_start_matches("fn ")
                    .chars()
                    .take_while(|c| is_word_char(*c))
                    .collect();
                methods.push((file.clone(), name, body.to_owned()));
            }
        }
    }
    methods
}

#[test]
fn every_write_of_the_postgres_store_runs_in_a_fenced_transaction() {
    let files = sources();
    let statements = statements(&files);
    assert!(statements.len() > 100, "the statements were not found");
    let writing: Vec<&String> = statements
        .iter()
        .filter(|(_, text)| writes(text))
        .map(|(name, _)| name)
        .collect();
    let kinds: BTreeSet<&str> = KINDS.iter().map(|(name, _, _)| *name).collect();
    let methods = repository_methods(&files);
    assert!(methods.len() > 200, "the repositories were not found");
    let mut problems = Vec::new();
    for (file, name, body) in &methods {
        if body.contains("with_retry!") {
            if !kinds.contains(name.as_str()) {
                problems.push(format!(
                    "{file}: `{name}` runs a transaction but is not in kinds.rs"
                ));
            }
            continue;
        }
        if kinds.contains(name.as_str()) {
            // Through a helper or a macro that runs the transaction; the
            // kinds test checks on a server that it begins one.
            continue;
        }
        for statement in &writing {
            if names(body, statement) {
                problems.push(format!(
                    "{file}: `{name}` sends `{statement}`, a write, outside a transaction"
                ));
            }
        }
        for statement in inline(body) {
            if writes(statement) {
                problems.push(format!(
                    "{file}: `{name}` sends a write outside a transaction: {statement}"
                ));
            }
        }
        if body.contains(".execute(") {
            problems.push(format!("{file}: `{name}` executes outside a transaction"));
        }
    }
    // The read helpers run on a connection of the pool, outside any
    // transaction.
    for (file, text) in &files {
        for helper in ["fetch_opt(", "fetch_list(", "fetch_one(", ".rows("] {
            for (at, _) in text.match_indices(helper) {
                let call = &text[at..text.len().min(at + 400)];
                let call = &call[..call.find(".await").unwrap_or(call.len())];
                if inline(call).into_iter().any(writes) {
                    problems.push(format!(
                        "{file}: a write is sent through `{helper}`, outside a transaction"
                    ));
                }
                for statement in &writing {
                    if names(call, statement) {
                        problems.push(format!(
                            "{file}: `{statement}`, a write, is sent through `{helper}`, \
                             outside a transaction"
                        ));
                    }
                }
            }
        }
    }
    assert!(problems.is_empty(), "{problems:#?}");
}

#[test]
fn the_scan_finds_a_write_outside_a_transaction() {
    // The checks above, on text that breaks them.
    assert!(writes("UPDATE spaces SET name = $1"));
    assert!(writes("WITH x AS (DELETE FROM runs RETURNING id) SELECT 1"));
    assert!(!writes(
        "SELECT 1 FROM spaces WHERE id = $1 FOR NO KEY UPDATE"
    ));
    assert!(!writes("SELECT 1 FROM spaces FOR UPDATE"));
    let mut files = BTreeMap::new();
    files.insert(
        "x.rs".to_owned(),
        "const SET_NAME: &str = \"UPDATE spaces SET name = $1\";\n\
         \nimpl SpaceRepo for PgStore {\n    async fn rename(&self) {\n        \
         self.fetch_opt(sql(SET_NAME), from).await\n    }\n}\n"
            .to_owned(),
    );
    let statements = statements(&files);
    assert!(writes(&statements["SET_NAME"]));
    let methods = repository_methods(&files);
    assert_eq!(methods.len(), 1);
    assert_eq!(methods[0].1, "rename");
    assert!(names(&methods[0].2, "SET_NAME"));
    assert_eq!(
        inline("self.rows(sql(\"DELETE FROM runs\")).await"),
        ["DELETE FROM runs"]
    );
}
