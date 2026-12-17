//! No message of the workspace carries a run of spaces where a line
//! continuation (`\` at the end of a line) was meant: the text of an error
//! must read as one sentence, with one space between its words.

use std::fs;
use std::path::Path;

fn sources(dir: &Path, found: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if path.file_name().is_some_and(|n| n != "target") {
                sources(&path, found);
            }
        } else if path.extension().is_some_and(|e| e == "rs") {
            found.push(path);
        }
    }
}

/// True when a word is followed by eight spaces or more and another word,
/// on a line that is a plain string (no `\n` in it, so not a table, a
/// script or a file's text) and not a comment.
fn joined_with_spaces(line: &str) -> bool {
    let text = line.trim_start();
    if text.starts_with("//")
        || line.contains("\\n")
        || line.contains("local_address")
        || !line.contains('"')
    {
        return false;
    }
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b' ' {
            let start = i;
            while i < bytes.len() && bytes[i] == b' ' {
                i += 1;
            }
            if i - start >= 8
                && start > 0
                && i < bytes.len()
                && !bytes[start - 1].is_ascii_whitespace()
                && !matches!(bytes[start - 1], b'"' | b':')
                && bytes[i] != b'"'
                && line[..start].matches('"').count() % 2 == 1
            {
                return true;
            }
        } else {
            i += 1;
        }
    }
    false
}

#[test]
fn a_message_has_one_space_between_its_words() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = Vec::new();
    sources(&root, &mut files);
    assert!(files.len() > 100, "found {} sources", files.len());
    let mut bad = Vec::new();
    for file in files {
        let Ok(text) = fs::read_to_string(&file) else {
            continue;
        };
        for (n, line) in text.lines().enumerate() {
            if joined_with_spaces(line) {
                bad.push(format!("{}:{}", file.display(), n + 1));
            }
        }
    }
    assert!(bad.is_empty(), "runs of spaces inside a string: {bad:#?}");
}
