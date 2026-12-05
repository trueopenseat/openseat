//! Pins SQLite's SQL as it was when the Postgres store was written beside
//! it (stage 5): the SHA-256 of every migration in `migrations/sqlite`, and
//! of the SQL texts of every file of `src/sqlite`. A change to SQLite's SQL
//! fails here, so that it is made on purpose and in both stores.
//!
//! After a deliberate change, run this test, check that the change is the
//! one intended, and copy the printed table into `PINS`.

use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::path::Path;

/// File, number of SQL texts (0 for a migration), and SHA-256.
const PINS: &[(&str, usize, &str)] = &[];

/// The words that make a text of the source SQL.
const SQL_WORDS: &[&str] = &[
    "SELECT", "INSERT", "UPDATE", "DELETE", "CREATE", "ALTER", "DROP", "PRAGMA", "BEGIN", "COMMIT",
    "ROLLBACK", "REPLACE", "VACUUM", "WITH",
];

/// The string literals of a Rust source, in order, as written between their
/// quotes. Comments and character literals are skipped.
fn literals(source: &str) -> Vec<String> {
    let bytes = source.as_bytes();
    let mut found = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i += 2;
            }
            b'\'' => {
                // A character literal, or a lifetime.
                if bytes.get(i + 1) == Some(&b'\\') {
                    i += 2;
                    while i < bytes.len() && bytes[i] != b'\'' {
                        i += 1;
                    }
                    i += 1;
                } else if bytes.get(i + 2) == Some(&b'\'') {
                    i += 3;
                } else {
                    i += 1;
                }
            }
            b'r' if matches!(bytes.get(i + 1), Some(b'"' | b'#'))
                && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_')) =>
            {
                let mut j = i + 1;
                let mut hashes = 0;
                while bytes.get(j) == Some(&b'#') {
                    hashes += 1;
                    j += 1;
                }
                if bytes.get(j) != Some(&b'"') {
                    i += 1;
                    continue;
                }
                let start = j + 1;
                let close = format!("\"{}", "#".repeat(hashes));
                let end = start + source[start..].find(&close).expect("a closed raw text");
                found.push(source[start..end].to_owned());
                i = end + close.len();
            }
            b'"' => {
                let start = i + 1;
                let mut j = start;
                while bytes[j] != b'"' {
                    j += if bytes[j] == b'\\' { 2 } else { 1 };
                }
                found.push(source[start..j].to_owned());
                i = j + 1;
            }
            _ => i += 1,
        }
    }
    found
}

/// Whether a text names one of the SQL words as a whole word.
fn is_sql(text: &str) -> bool {
    text.split(|c: char| !c.is_ascii_alphabetic())
        .any(|word| SQL_WORDS.contains(&word))
}

fn hex(digest: &[u8]) -> String {
    digest.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

/// Every pinned file, with its count of SQL texts and its hash, in order.
fn measured(root: &Path) -> Vec<(String, usize, String)> {
    let mut rows = Vec::new();
    for (dir, extension) in [("migrations/sqlite", "sql"), ("src/sqlite", "rs")] {
        let mut files: Vec<_> = std::fs::read_dir(root.join(dir))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|x| x == extension))
            .collect();
        files.sort();
        for file in files {
            let text = std::fs::read_to_string(&file).unwrap();
            let name = format!("{dir}/{}", file.file_name().unwrap().to_string_lossy());
            if extension == "sql" {
                rows.push((name, 0, hex(&Sha256::digest(text.as_bytes()))));
                continue;
            }
            let mut hasher = Sha256::new();
            let mut count = 0;
            for literal in literals(&text).iter().filter(|l| is_sql(l)) {
                // Each text with its length, so that two cannot run together.
                hasher.update((literal.len() as u64).to_be_bytes());
                hasher.update(literal.as_bytes());
                count += 1;
            }
            rows.push((name, count, hex(&hasher.finalize())));
        }
    }
    rows
}

#[test]
fn literals_are_read_as_written() {
    let source = r##"
        // "not this"
        const A: &str = "SELECT a FROM t WHERE b = \"x\"";
        /* "nor this" */
        let c = '"';
        fn f<'a>(x: &'a str) {}
        const B: &str = r#"DELETE FROM "t""#;
    "##;
    let found = literals(source);
    assert_eq!(
        found,
        [r#"SELECT a FROM t WHERE b = \"x\""#, r#"DELETE FROM "t""#]
    );
    assert!(is_sql(&found[0]) && !is_sql("selected"));
}

#[test]
fn sqlite_sql_is_as_pinned() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let now = measured(root);
    let pinned: Vec<(String, usize, String)> = PINS
        .iter()
        .map(|(f, n, h)| ((*f).to_owned(), *n, (*h).to_owned()))
        .collect();
    if now != pinned {
        let mut table = String::new();
        for (file, count, hash) in &now {
            let _ = writeln!(table, "    (\"{file}\", {count}, \"{hash}\"),");
        }
        let changed: Vec<&str> = now
            .iter()
            .filter(|row| !pinned.contains(row))
            .map(|(f, _, _)| f.as_str())
            .chain(
                pinned
                    .iter()
                    .filter(|(f, _, _)| !now.iter().any(|(g, _, _)| g == f))
                    .map(|(f, _, _)| f.as_str()),
            )
            .collect();
        panic!(
            "SQLite's SQL changed in {changed:?}. If that is intended, make the same change \
             in the Postgres store and pin the new table:\n{table}"
        );
    }
}
