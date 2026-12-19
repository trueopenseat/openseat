//! Read by test (stage 5, piece 5.2b2; C97, C145, C147): no call renames or
//! removes a tree under the environments' directory outside the builder
//! (named files of the executor, and the helper, which does what the
//! builder asks) and the retention pass (`retention.rs`, with the rows of
//! remains that it works through in `remains.rs`). In particular no start,
//! no deployment and no recovery removes a tree itself: a start lets go of
//! the claims of the members it takes over and asks the retention code to
//! remove their trees, by two wrappers that only two functions call.

use std::path::{Path, PathBuf};

/// The text of a source file without its test modules: each
/// `#[cfg(test)] mod ... { ... }`, wherever it stands, with its body
/// matched by braces (a brace in a string or a comment counts as one, which
/// only makes a module longer in the reading; a body whose braces do not
/// match is cut to the end of the file). A `#[cfg(test)]` before an item
/// that is not a module (a function, a `use`) is left in the text: it is
/// code that the rules read.
fn without_tests(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("#[cfg(test)]") {
        let after = rest[at + "#[cfg(test)]".len()..].trim_start();
        let is_module = after.starts_with("mod ") || after.starts_with("pub mod ");
        let end_of_mark = at + "#[cfg(test)]".len();
        if !is_module {
            out.push_str(&rest[..end_of_mark]);
            rest = &rest[end_of_mark..];
            continue;
        }
        out.push_str(&rest[..at]);
        let body_from = rest.len() - after.len();
        let tail = &rest[body_from..];
        let semicolon = tail.find(';');
        let open = tail.find('{');
        match (open, semicolon) {
            // `mod tests;` names a file, which is skipped as a whole.
            (Some(o), Some(sc)) if sc < o => rest = &tail[sc + 1..],
            (None, Some(sc)) => rest = &tail[sc + 1..],
            (Some(o), _) => {
                let mut depth = 0usize;
                let mut end = tail.len();
                for (k, c) in tail[o..].char_indices() {
                    match c {
                        '{' => depth += 1,
                        '}' => {
                            depth -= 1;
                            if depth == 0 {
                                end = o + k + 1;
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                rest = &tail[end..];
            }
            (None, None) => rest = "",
        }
    }
    out.push_str(rest);
    out
}

/// Every source file of the workspace's crates, without the tests
/// directories and test modules: its path from the crates directory, and
/// its text up to its tests module.
fn sources() -> Vec<(String, String)> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if path.file_name().is_some_and(|name| name == "tests") {
                    continue;
                }
                walk(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "rs")
                && !path.file_name().is_some_and(|name| name == "tests.rs")
            {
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
            let name = path
                .strip_prefix(&crates)
                .expect("under the crates directory")
                .to_string_lossy()
                .replace('\\', "/");
            (name, without_tests(&text))
        })
        .collect()
}

/// The files that name `remove_environment`: the retention pass and the
/// rows of remains call it; the executor's files define it for the
/// backends (the trait, the set, the two kinds that own a builder).
fn may_remove(file: &str) -> bool {
    [
        "openseat-deploy/src/retention.rs",
        "openseat-deploy/src/remains.rs",
        "openseat-exec/src/backend.rs",
        "openseat-exec/src/set.rs",
        "openseat-exec/src/process.rs",
        "openseat-exec/src/systemd/mod.rs",
    ]
    .contains(&file)
}

/// The files that name a heal: the executor, which defines and routes it,
/// the hub's socket backend that forwards it, the deployer's start
/// (`heal_bare_environments` once, in `recover` of `deployment.rs`: counted
/// by [`violations`]) and the remains' housekeeping.
fn may_heal(file: &str) -> bool {
    file.starts_with("openseat-exec/src/")
        || file == "openseat-hub/src/hub_socket/backend.rs"
        || file == "openseat-deploy/src/deployment.rs"
        || file == "openseat-deploy/src/remains.rs"
        || file == "openseat-deploy/src/retention.rs"
        || file == "openseat-deploy/src/lib.rs"
}

/// Whether `line` calls `word` as a function or a method: `word(`, not
/// the tail of a longer name.
fn has_call(line: &str, word: &str) -> bool {
    line.match_indices(&format!("{word}(")).any(|(at, _)| {
        !line[..at]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_alphanumeric() || c == '_')
    })
}

/// The functions that may call the two wrappers of retention that remove
/// the tree of a claim a start let go, or of a build for a deleted space:
/// file and function.
const WRAPPER_CALLERS: [(&str, &str); 2] = [
    (
        "openseat-deploy/src/deployment.rs",
        "release_earlier_builds",
    ),
    ("openseat-deploy/src/deployment.rs", "left_by_build"),
];

/// The files that may touch the files of a tree: the builder (the
/// environment builder and the Podman and Kubernetes kinds' build code), the retention
/// pass and its rows of remains, the helper that
/// does what the builder asks, and the types crate that names the paths.
fn may_touch_files(file: &str) -> bool {
    [
        "openseat-exec/src/env/mod.rs",
        "openseat-exec/src/podman/build.rs",
        "openseat-exec/src/kubernetes/build.rs",
        "openseat-exec/src/hub_dir.rs",
        "openseat-deploy/src/retention.rs",
        "openseat-deploy/src/remains.rs",
    ]
    .contains(&file)
        || file.starts_with("openseat-helper/")
        || file.starts_with("openseat-types/")
}

/// The name of the function whose body holds the line `at`.
fn function_at(lines: &[&str], at: usize) -> String {
    for line in lines[..=at].iter().rev() {
        let line = line.trim_start();
        if let Some(rest) = line
            .strip_prefix("pub(crate) async fn ")
            .or_else(|| line.strip_prefix("pub async fn "))
            .or_else(|| line.strip_prefix("async fn "))
            .or_else(|| line.strip_prefix("pub(crate) fn "))
            .or_else(|| line.strip_prefix("pub fn "))
            .or_else(|| line.strip_prefix("fn "))
        {
            return rest
                .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                .next()
                .unwrap_or_default()
                .to_owned();
        }
    }
    String::new()
}

/// Whether `word` stands in `line` as a whole identifier.
fn has_word(line: &str, word: &str) -> bool {
    line.match_indices(word).any(|(at, _)| {
        let before = line[..at].chars().next_back();
        let after = line[at + word.len()..].chars().next();
        let is_id = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
        !is_id(before) && !is_id(after)
    })
}

/// The start heals what an earlier release left once: one call of
/// `heal_bare_environments`, in `recover` of the deployer's start, in all
/// the sources that were read.
fn heal_calls(files: &[(String, String)]) -> Vec<String> {
    let mut calls = Vec::new();
    for (file, text) in files {
        // The executor and the socket backend define and forward it.
        if file.starts_with("openseat-exec/") || file.starts_with("openseat-hub/src/hub_socket/") {
            continue;
        }
        let lines: Vec<&str> = text.lines().collect();
        for (at, line) in lines.iter().enumerate() {
            if has_call(line, "heal_bare_environments") && !line.contains("fn ") {
                calls.push((file.clone(), function_at(&lines, at)));
            }
        }
    }
    let wanted = [(
        "openseat-deploy/src/deployment.rs".to_owned(),
        "recover".to_owned(),
    )];
    if calls == wanted {
        Vec::new()
    } else {
        vec![format!(
            "`heal_bare_environments(` is called at {calls:?}; once, in `recover` of \
             deployment.rs, is the rule (C147(4))"
        )]
    }
}

/// What the rules find in `files`.
fn violations(files: &[(String, String)]) -> Vec<String> {
    let mut found = Vec::new();
    for (file, text) in files {
        let lines: Vec<&str> = text.lines().collect();
        // Nothing heals every environment at a start: the one heal of a
        // start is `heal_bare` of what an earlier release left (C147(4)).
        for word in ["heal_all", "heal_environments", "heal_every"] {
            if text.contains(word) {
                found.push(format!("{file}: `{word}` is gone (C145)"));
            }
        }
        // A heal puts a tree right or removes it: only the builder, the
        // backends' sets and the start's one call of `heal_bare` name it.
        if !may_heal(file) {
            for word in [
                "heal",
                "heal_key",
                "heal_bare",
                "heal_bare_environments",
                "heal_environment",
            ] {
                if lines.iter().any(|line| has_call(line, word)) {
                    found.push(format!(
                        "{file}: `{word}(` outside the builder and the start"
                    ));
                }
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
        // The two wrappers of retention: called by two functions only.
        for (at, line) in lines.iter().enumerate() {
            for call in ["discard_released_tree", "discard_tree_on"] {
                // Named, called or not: also as a value, `.map(Self::wrapper)`.
                if !has_word(line, call) || line.contains(&format!("fn {call}")) {
                    continue;
                }
                let name = function_at(&lines, at);
                if file == "openseat-deploy/src/retention.rs" {
                    continue;
                }
                if !WRAPPER_CALLERS.contains(&(file.as_str(), name.as_str())) {
                    found.push(format!(
                        "{file}:{}: `{call}` called in `{name}`, which may not remove a tree",
                        at + 1
                    ));
                }
            }
        }
        if may_touch_files(file) {
            continue;
        }
        // Names that hold a path of the environments' directory, also when
        // the call that acts on it stands in another place of the file.
        let mut paths: Vec<String> = Vec::new();
        let names_path = |text: &str| {
            text.contains(".environment(") && !text.contains("store.environment(")
                || text.contains("environment_tree(")
                || text.contains("\"envs\"")
        };
        for line in &lines {
            let line = line.trim_start();
            if let Some(rest) = line.strip_prefix("let ")
                && names_path(line)
            {
                let rest = rest.strip_prefix("mut ").unwrap_or(rest);
                if let Some(name) = rest.split([' ', ':', '=']).next()
                    && !name.is_empty()
                {
                    paths.push(name.to_owned());
                }
            }
        }
        for (at, line) in lines.iter().enumerate() {
            let acts = [
                "rename(",
                "remove_dir_all(",
                "remove_tree(",
                "remove_dir(",
                "remove_file(",
            ]
            .iter()
            .any(|call| line.contains(call));
            if !acts {
                continue;
            }
            // A rename or a removal within a few lines of a path of the
            // environments' directory, or of a note of a build.
            let from = at.saturating_sub(4);
            let near = lines[from..=at].join("\n");
            let note = [".building-", ".replaced-", ".removing-", "building-"]
                .iter()
                .any(|mark| near.contains(mark));
            let by_name = paths.iter().any(|name| has_word(line, name))
                || ["env_path", "env_dir"].iter().any(|w| has_word(line, w));
            if names_path(&near) || note || by_name {
                found.push(format!(
                    "{file}:{}: a rename or a removal near a path of the environments' \
                     directory or the note of a build",
                    at + 1
                ));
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
    let mut found = violations(&files);
    found.extend(heal_calls(&files));
    assert!(found.is_empty(), "{}", found.join("\n"));
}

/// The count of the start's heal sees a second call, and a call elsewhere.
#[test]
fn the_reading_counts_the_one_heal_of_the_start() {
    let file = |name: &str, text: &str| (name.to_owned(), text.to_owned());
    let one = "async fn recover() {\n    b.heal_bare_environments().await;\n}";
    let ok = vec![file("openseat-deploy/src/deployment.rs", one)];
    assert!(heal_calls(&ok).is_empty());
    let twice = "async fn recover() {\n    b.heal_bare_environments().await;\n    \
                 b.heal_bare_environments().await;\n}";
    assert_eq!(
        heal_calls(&[file("openseat-deploy/src/deployment.rs", twice)]).len(),
        1
    );
    let elsewhere = "async fn start() {\n    b.heal_bare_environments().await;\n}";
    assert_eq!(
        heal_calls(&[file("openseat-deploy/src/deployment.rs", elsewhere)]).len(),
        1
    );
    let other_file = vec![
        file("openseat-deploy/src/deployment.rs", one),
        file("openseat-hub/src/startup.rs", one),
    ];
    assert_eq!(heal_calls(&other_file).len(), 1);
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
    // The builder's own files.
    let builder = file(
        "openseat-exec/src/env/mod.rs",
        "let dir = layout.environment(&key);\nstd::fs::remove_dir_all(&dir)?;",
    );
    assert!(violations(&builder).is_empty());
    // Not the whole executor: another file of it is no builder.
    let other = file(
        "openseat-exec/src/mounts.rs",
        "let dir = layout.environment(&key);\nstd::fs::remove_dir_all(&dir)?;",
    );
    assert_eq!(violations(&other).len(), 1);
    // A note of a build is removed by the builder alone.
    let note = file(
        "openseat-deploy/src/other.rs",
        "let note = dir.join(\".building-x\");\nstd::fs::remove_file(&note)?;",
    );
    assert_eq!(violations(&note).len(), 1);
    // A path made in one function and removed in another of the file.
    let apart = file(
        "openseat-deploy/src/other.rs",
        "fn a() { let tree = layout.environment(&key); keep(tree); }\n\
         fn b(tree: &Path) {}\nfn c() {\n    let tree = 1;\n    std::fs::remove_dir_all(tree)?;\n}",
    );
    assert_eq!(violations(&apart).len(), 1);
}

/// The two wrappers of retention have two callers, named by file and
/// function: a call in another function of the same file is found.
#[test]
fn the_reading_finds_a_call_of_a_wrapper_in_a_function_that_may_not_remove() {
    let file = |name: &str, text: &str| vec![(name.to_owned(), text.to_owned())];
    let allowed = file(
        "openseat-deploy/src/deployment.rs",
        "async fn release_earlier_builds() {\n    self.discard_released_tree(&t).await;\n}",
    );
    assert!(violations(&allowed).is_empty());
    let other = file(
        "openseat-deploy/src/deployment.rs",
        "async fn recover() {\n    self.discard_released_tree(&t).await;\n}",
    );
    assert_eq!(violations(&other).len(), 1);
    let elsewhere = file(
        "openseat-hub/src/startup.rs",
        "fn start() { deployer.discard_tree_on(b, t); }",
    );
    assert_eq!(violations(&elsewhere).len(), 1);
}

/// A file is read without its test modules, each matched by braces,
/// wherever it stands: a test module in the middle of a file does not hide
/// the code after it, and a single test function early in a file does not
/// hide the rest of it.
#[test]
fn a_file_is_read_without_its_test_modules_wherever_they_stand() {
    let text = "fn a() {}\n#[cfg(test)]\nfn helper() {}\nfn b() { remove_environment(x); }\n\
                #[cfg(test)]\nmod early {\n    fn t() { remove_environment(y); {} }\n}\n\
                fn after() { keep(); }\n\
                #[cfg(test)]\nmod tests;\nfn last() { last_one(); }\n";
    let cut = without_tests(text);
    assert!(cut.contains("fn b()"), "{cut}");
    assert!(cut.contains("fn after()"), "{cut}");
    assert!(cut.contains("fn last()"), "{cut}");
    assert!(!cut.contains("fn t()"), "{cut}");
}

/// A heal outside the files that route it is found, and a wrapper of
/// retention named without a call (as a value) is too.
#[test]
fn the_reading_finds_a_heal_and_a_wrapper_named_as_a_value() {
    let file = |name: &str, text: &str| vec![(name.to_owned(), text.to_owned())];
    let heal = file(
        "openseat-hub/src/startup.rs",
        "let _ = backends.heal_bare().await;",
    );
    assert_eq!(violations(&heal).len(), 1);
    let ok = file(
        "openseat-deploy/src/deployment.rs",
        "inner.backends.heal_bare_environments().await;",
    );
    assert!(violations(&ok).is_empty());
    let value = file(
        "openseat-deploy/src/other.rs",
        "let each = trees.iter().map(Deployer::discard_released_tree);",
    );
    assert_eq!(violations(&value).len(), 1);
}

/// [C150(2)] A spec reads the minimum of its space before the tree it names:
/// a proof between the two reads then leaves a spec that is stale and is
/// given again, not an old tree with the new number, which no poll moves.
#[test]
fn a_spec_reads_the_minimum_of_its_space_before_the_tree() {
    let files = sources();
    let (_, text) = files
        .iter()
        .find(|(name, _)| name == "openseat-deploy/src/lib.rs")
        .expect("the deployer's source");
    let start = text.find("async fn spec_with(").expect("spec_with");
    let body = &text[start..];
    let wanted = body
        .find("self.wanted_number(")
        .expect("the minimum is read");
    let tree = body
        .find("served_tree_of(&environment)")
        .expect("the tree is read");
    assert!(wanted < tree, "the tree is read before the minimum");
    let spec_end = body.find("Ok(spec)").expect("the spec is returned");
    assert_eq!(
        body[..spec_end].matches("wanted_number(").count(),
        1,
        "the minimum is read exactly once"
    );
    let built = body
        .find("spec_builder::build(")
        .expect("the spec is built");
    let end = body.find("Ok(spec)").expect("the spec is returned");
    assert!(
        !body[built..end].contains("wanted_number("),
        "the minimum is read again after the spec is built"
    );
}

/// The text of the function that starts at `signature` in `text`, up to
/// the brace that closes it (a brace in a string or a comment counts as
/// one, which only makes the reading longer).
fn body_of<'a>(text: &'a str, signature: &str) -> &'a str {
    let at = text
        .find(signature)
        .unwrap_or_else(|| panic!("`{signature}` was not found"));
    let tail = &text[at..];
    let open = tail.find('{').expect("a body");
    let mut depth = 0usize;
    for (k, c) in tail[open..].char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return &tail[..open + k + 1];
                }
            }
            _ => {}
        }
    }
    tail
}

fn source_of(name: &str) -> String {
    sources()
        .into_iter()
        .find(|(file, _)| file == name)
        .unwrap_or_else(|| panic!("{name} was not found"))
        .1
}

/// The calls that read a path of the shared data directory on the thread
/// that makes them.
fn direct_reads(body: &str) -> Vec<&'static str> {
    [
        ".is_dir()",
        ".exists()",
        ".is_file()",
        "std::fs::",
        "fs::metadata",
    ]
    .into_iter()
    .filter(|call| body.contains(call))
    .collect()
}

/// [C144(5)] What `lacks` and `platform_changed` read of the shared data
/// directory goes through the guarded calls, which the runtime awaits (C74,
/// C103): no direct look at a path on a thread of the runtime.
#[test]
fn lacks_and_platform_changed_read_the_shared_directory_through_the_guarded_calls() {
    let lib = source_of("openseat-deploy/src/lib.rs");
    let lacks = body_of(&lib, "async fn lacks(");
    assert!(
        direct_reads(lacks).is_empty(),
        "`lacks` looks at a path directly: {:?}",
        direct_reads(lacks)
    );
    assert!(
        lacks.contains("shared::files::"),
        "`lacks` uses the guarded calls"
    );
    let set = source_of("openseat-exec/src/set.rs");
    let changed = body_of(&set, "pub async fn platform_changed(");
    assert!(
        direct_reads(changed).is_empty(),
        "`platform_changed` looks at a path directly: {:?}",
        direct_reads(changed)
    );
    assert!(
        changed.contains("shared::files::call"),
        "`platform_changed` reads the record in a guarded call"
    );
    // The reading catches what it is there for.
    assert_eq!(direct_reads("if !path.is_dir() { }"), vec![".is_dir()"]);
}

/// [C126(1), C144(2), C150(2)] The number of a space is read before its
/// settings (`wanted_spec`), and before the tree it will name (`spec_with`):
/// a write between the two reads then leaves a stale spec that the next poll
/// gives again, never old settings with the new number.
#[test]
fn the_number_is_read_before_the_settings_and_the_tree() {
    let lib = source_of("openseat-deploy/src/lib.rs");
    let wanted = body_of(&lib, "async fn wanted_spec_numbered(");
    let number = wanted
        .find("self.wanted_number(")
        .expect("the number is read");
    let settings = wanted.find("self.space(").expect("the space is read");
    assert!(number < settings, "the number is read before the space");
    assert!(
        number < wanted.find("self.open_secrets(").expect("secrets"),
        "the number is read before the secrets"
    );
    let with = body_of(&lib, "async fn spec_with(");
    let number = with
        .find("self.wanted_number(")
        .expect("the number is read");
    let tree = with.find("self.served_tree_of(").expect("the tree is read");
    assert!(number < tree, "the number is read before the tree");
}
