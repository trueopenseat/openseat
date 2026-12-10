//! Read by test (stage 5, piece 5.2b2; C97, C145): no call renames or
//! removes a tree under the environments' directory outside the builder
//! (the executor crate and the helper, which does what the builder asks)
//! and the retention pass (`retention.rs`, with the rows of remains that
//! it works through in `remains.rs`). In particular no start, no
//! deployment and no recovery removes a tree itself: a start lets go of
//! the claims of the members it takes over and asks the retention code to
//! remove their trees.

use std::path::{Path, PathBuf};

/// Every source file of the workspace's crates, without the tests
/// directories: its path from the crates directory, and its text up to the
/// first test module.
fn sources() -> Vec<(String, String)> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                out.push(path);
            }
        }
    }
    let crates = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("the crates directory")
        .to_path_buf();
    let mut found = Vec::new();
    for entry in std::fs::read_dir(&crates).expect("the crates").flatten() {
        walk(&entry.path().join("src"), &mut found);
    }
    found.sort();
    found
        .into_iter()
        .map(|path| {
            let text = std::fs::read_to_string(&path).expect("a source file");
            let text = match text.find("#[cfg(test)]") {
                Some(at) => text[..at].to_owned(),
                None => text,
            };
            let name = path
                .strip_prefix(&crates)
                .expect("under the crates directory")
                .to_string_lossy()
                .replace('\\', "/");
            (name, text)
        })
        .collect()
}

/// The files that may ask a backend to remove an environment's tree: the
/// executor, which is the builder's side, and the retention pass.
fn may_remove(file: &str) -> bool {
    file.starts_with("openseat-exec/src/")
        || file == "openseat-deploy/src/retention.rs"
        || file == "openseat-deploy/src/remains.rs"
}

/// The crates that may touch the files of a tree: the executor builds and
/// removes it, the helper does it for the executor, the types crate names
/// the paths.
fn may_touch_files(file: &str) -> bool {
    ["openseat-exec/", "openseat-helper/", "openseat-types/"]
        .iter()
        .any(|prefix| file.starts_with(prefix))
}

/// What the rules find in `files`.
fn violations(files: &[(String, String)]) -> Vec<String> {
    let mut found = Vec::new();
    for (file, text) in files {
        // Nothing heals every environment at a start any more.
        for word in ["heal_all", "heal_environments"] {
            if text.contains(word) {
                found.push(format!("{file}: `{word}` is gone (C145)"));
            }
        }
        if !may_remove(file) {
            for call in ["remove_environment(", "remove_environment_on("] {
                if text.contains(call) {
                    found.push(format!(
                        "{file}: `{call}` outside the builder and the retention pass"
                    ));
                }
            }
        }
        if !may_touch_files(file) {
            // A rename or a removal of files within a few lines of a path
            // of the environments' directory.
            let lines: Vec<&str> = text.lines().collect();
            for (at, line) in lines.iter().enumerate() {
                let acts = ["rename(", "remove_dir_all(", "remove_tree(", "remove_dir("]
                    .iter()
                    .any(|call| line.contains(call));
                if !acts {
                    continue;
                }
                let from = at.saturating_sub(4);
                let near = lines[from..=at].join("\n");
                if near.contains(".environment(") && !near.contains("store.environment(")
                    || near.contains("environment_tree(")
                    || near.contains("\"envs\"")
                {
                    found.push(format!(
                        "{file}:{}: a rename or a removal near a path of the environments' \
                         directory",
                        at + 1
                    ));
                }
            }
        }
    }
    found
}

#[test]
fn no_call_renames_or_removes_a_tree_outside_the_builder_and_the_retention_pass() {
    let files = sources();
    assert!(
        files
            .iter()
            .any(|(name, _)| name == "openseat-deploy/src/retention.rs"),
        "the sources were not found"
    );
    let found = violations(&files);
    assert!(found.is_empty(), "{}", found.join("\n"));
}

/// The rules see what they are meant to: a start that removes a tree
/// itself, a removal that is not the retention pass's, and a heal of every
/// key.
#[test]
fn the_reading_finds_a_removal_outside_the_builder_and_the_retention_pass() {
    let file = |name: &str, text: &str| vec![(name.to_owned(), text.to_owned())];
    let start = file(
        "openseat-deploy/src/deployment.rs",
        "let _ = inner.backends.remove_environment(&tree, None).await;",
    );
    assert_eq!(violations(&start).len(), 1);
    let retention = file(
        "openseat-deploy/src/retention.rs",
        "inner.backends.remove_environment(&old.name, None).await",
    );
    assert!(violations(&retention).is_empty());
    let heal = file(
        "openseat-deploy/src/deployment.rs",
        "backends.heal_all().await",
    );
    assert_eq!(violations(&heal).len(), 1);
    let by_hand = file(
        "openseat-hub/src/startup.rs",
        "let dir = layout.environment(&key);\nlet gone = std::fs::remove_dir_all(&dir);",
    );
    assert_eq!(violations(&by_hand).len(), 1);
    let renamed = file(
        "openseat-deploy/src/other.rs",
        "let from = data.join(\"envs\").join(&key);\nstd::fs::rename(&from, &to)?;",
    );
    assert_eq!(violations(&renamed).len(), 1);
    // The executor is the builder's side.
    let builder = file(
        "openseat-exec/src/env/mod.rs",
        "let dir = layout.environment(&key);\nstd::fs::remove_dir_all(&dir)?;",
    );
    assert!(violations(&builder).is_empty());
}
