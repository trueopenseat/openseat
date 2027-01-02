//! Repository tasks. `cargo xtask check-deps` enforces the dependency rule:
//! a crate may depend only on the workspace crates listed for it; a few
//! outside crates may be used only by the crates listed for them; and no
//! crate turns on a test-only feature of another in its normal
//! dependencies. `cargo xtask check-kinds` enforces kind-neutral code
//! (C37, C53): only the code of a backend kind names that kind. `cargo xtask
//! dashboard` builds the Rust dashboard, and `check-dashboard` checks what is
//! committed of it.

#[cfg(unix)]
mod dashboard;
mod site;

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
    // The shim's library: the `podman` kind's archives and trees (4.3-M).
    // And the agent's library: the Hub's side of the connection to an agent
    // (stage 6, 6.1-B).
    (
        "openseat-exec",
        &[
            "openseat-types",
            "openseat-telemetry",
            "openseat-shim",
            "openseat-agent",
        ],
    ),
    ("openseat-helper", &["openseat-types", "openseat-shim"]),
    // The first process of every container (stage 4, C82): no workspace
    // crate, and only `rustix` and `nix` outside (`SOLE_DEPENDENCIES`).
    ("openseat-shim", &[]),
    // The agent of the Kubernetes kind (stage 6, 6.1-A1): the launcher
    // socket's frames come from the shim's library.
    ("openseat-agent", &["openseat-shim"]),
    // The root program of host-account sign-in (S3C-11).
    ("openseat-pam", &["openseat-types"]),
    // The program of an Elixir build's fetch phase (EL-23): it opens
    // archives of strangers in the build's sandbox, apart from the Hub.
    ("openseat-mix", &[]),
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
    // The shim's library: the rules for opening an entry of an output
    // (`beneath`), which the helper takes over by the same ones.
    (
        "openseat-proxy",
        &[
            "openseat-types",
            "openseat-telemetry",
            "openseat-dispatch",
            "openseat-shim",
        ],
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

/// Workspace crates a crate may depend on for its tests alone
/// (dev-dependencies), beside what [`ALLOWED`] gives it. The dispatcher's
/// tests check its in-memory places against the store's own rules
/// (`tests/rules_agree.rs`); the dispatcher itself never reaches the store.
/// The tests of Elixir builds check that what the Hub writes is what
/// `openseat-mix` reads; the Hub itself never links it (EL-23).
const ALLOWED_IN_TESTS: &[(&str, &[&str])] = &[
    ("openseat-dispatch", &["openseat-store"]),
    ("openseat-exec", &["openseat-mix"]),
];

/// Outside crates that only the listed workspace crates may depend on.
const RESTRICTED: &[(&str, &[&str])] = &[
    // SAML (S3C-9): an alpha, pinned; the Hub reaches it through
    // `openseat_auth::saml` only.
    ("saml", &["openseat-auth"]),
    // PAM (S3C-11): links the host's libpam; only the root program
    // `openseat-pam` calls it.
    ("nonstick", &["openseat-pam"]),
    // The filter of the units' first program (GX-29): only the helper
    // installs one.
    ("seccompiler", &["openseat-helper"]),
];

/// Crates of [`RESTRICTED`] that more workspace crates may use for their
/// tests alone (dev-dependencies). The tests of what runs in the Hub's own
/// units give `openat2` the answer systemd gives it there.
const RESTRICTED_BUT_IN_TESTS: &[(&str, &[&str])] = &[(
    "seccompiler",
    &["openseat-exec", "openseat-proxy", "openseat-shim"],
)];

/// Workspace crates whose normal and build dependencies may be only the
/// crates listed, each with the features listed: `None` means any
/// features; `Some` means only those, and without the crate's default
/// features. The shim is the first process of every container and is
/// built static: it depends on `rustix`, and on `nix` for the signals it
/// passes on and the descriptors it closes, safe there (C82).
type Allowed = &'static [(&'static str, Option<&'static [&'static str]>)];
const SOLE_DEPENDENCIES: &[(&str, Allowed)] = &[(
    "openseat-shim",
    &[
        ("rustix", None),
        // `signal` turns `process` on in nix itself: both are named, so
        // that the rule says what is compiled in.
        ("nix", Some(&["signal", "process"])),
    ],
)];

/// Features that are for tests only: (crate, feature). A dev-dependency may
/// turn them on; a normal or build dependency may not.
const TEST_ONLY_FEATURES: &[(&str, &str)] = &[
    ("openseat-auth", "testing"),
    ("openseat-store", "race-hooks"),
    // Test stores on the server `OPENSEAT_TEST_POSTGRES` names, and the
    // store that loses answers (5.1-C2).
    ("openseat-store", "testing"),
    // The `test` kind of backend: a release build does not know it.
    ("openseat-exec", "test-kind"),
    // The host-pod kind and the doubles of a remote kind (6.1-B).
    ("openseat-exec", "host-pod"),
    ("openseat-types", "test-kind"),
    // The serial a binary compares releases by, from the environment: the
    // upgrade tests (5.2e2).
    ("openseat-types", "test-serial"),
    // The hooks of the tests of several nodes: a stand-in storage layer, a
    // mount table that a file adds to, a node without a deadline (5.2e2).
    ("openseat-hub", "test-hooks"),
];

/// The names that only the code of a backend kind may use (C37, C53): the
/// kinds' types, the kinds by variant, the helper's socket, and the
/// methods of `BackendKind` that tell kinds apart. Other code reaches a
/// backend through the set of backends, and displays a kind by its name
/// (`BackendKind::as_str`), never by matching it.
const KIND_NAMES: &[&str] = &[
    "ProcessBackend",
    "SystemdBackend",
    "FakeBackend",
    "BackendKind::",
    "HELPER_SOCKET",
    ".testing_only(",
    ".is_test(",
    ".uses_helper(",
    ".uses_host_limits(",
    ".ran_earlier_stages(",
];

/// Where those names may be used: a file, or every file under a directory
/// (ending in `/`), relative to the repository.
const KIND_CODE: &[&str] = &[
    "crates/openseat-exec/src/process.rs",
    "crates/openseat-exec/src/systemd/",
    "crates/openseat-exec/src/fake.rs",
    "crates/openseat-exec/src/fake_remote.rs",
    "crates/openseat-exec/src/host_pod.rs",
    "crates/openseat-exec/src/kinds.rs",
    "crates/openseat-exec/src/kubernetes/kind.rs",
    "crates/openseat-types/src/config.rs",
    "crates/openseat-types/src/helper_protocol.rs",
    "crates/openseat-helper/",
];

/// Uses allowed elsewhere: (file, name, how many uses, why). The count is
/// exact: one use more is reported, and so is one use less, so that the
/// exception never covers a use nobody looked at.
const KIND_EXCEPTIONS: &[(&str, &str, usize, &str)] = &[
    (
        "crates/openseat-hub/src/startup.rs",
        "HELPER_SOCKET",
        2,
        "the refusal of a testing backend beside the helper only looks for the socket (C22): \
         its import and its one use",
    ),
    (
        "crates/openseat-hub/src/startup.rs",
        ".testing_only(",
        1,
        "the refusal of a testing backend beside the helper looks for the kind that offers no \
         protection (C22)",
    ),
    (
        "crates/openseat-hub/src/backend_records.rs",
        ".ran_earlier_stages(",
        1,
        "the assignment at the first start after migration 17 gives the rows of earlier stages \
         only to a default backend of the kind those stages ran (C60)",
    ),
];

/// One dependency of a workspace crate, as `cargo metadata` lists it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Dep {
    name: String,
    /// `None` for a normal dependency, else `dev` or `build`.
    kind: Option<String>,
    features: BTreeSet<String>,
    /// Whether the crate's default features are on.
    default_features: bool,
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
        Some("check-cluster-tests") => match check_cluster_tests() {
            Ok(()) => ExitCode::SUCCESS,
            Err(problems) => {
                for p in problems {
                    eprintln!("check-cluster-tests: {p}");
                }
                ExitCode::FAILURE
            }
        },
        #[cfg(unix)]
        Some("dashboard") => dashboard::main(std::env::args().skip(2)),
        #[cfg(unix)]
        Some("check-dashboard") => dashboard::check_main(),
        #[cfg(unix)]
        Some("site-theme") => dashboard::theme::main(),
        #[cfg(not(unix))]
        Some("dashboard" | "check-dashboard" | "site-theme") => {
            eprintln!(
                "this command does not run on Windows; the dashboard is built and checked on Linux, and a build on macOS was never compared"
            );
            ExitCode::FAILURE
        }
        Some("site") => site::main(std::env::args().skip(2)),
        Some("site-urls") => site::urls_main(std::env::args().skip(2)),
        Some("site-tools") => site::tools_main(),
        Some("site-versions") => site::versions_main(std::env::args().skip(2)),
        Some("site-assemble") => site::assemble_main(std::env::args().skip(2)),
        _ => {
            eprintln!(
                "usage: cargo xtask check-deps | check-kinds | check-cluster-tests | dashboard | check-dashboard | site | site-urls | site-tools | site-versions | site-assemble"
            );
            ExitCode::FAILURE
        }
    }
}

/// Reads every `.rs` file of the workspace that is built into a program
/// or a library (each crate's `src`, `build.rs`, `benches` and `examples`,
/// and the `xtask`), and reports each use of a kind's name outside the
/// kind's code. Tests (`tests/` directories and `#[cfg(test)]` modules)
/// are not read.
fn check_kinds() -> Result<(), Vec<String>> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| vec!["cannot find the repository".to_owned()])?;
    let crates = std::fs::read_dir(root.join("crates"))
        .map_err(|e| vec![format!("cannot read the crates: {e}")])?;
    let mut files = Vec::new();
    for entry in crates.flatten() {
        let dir = entry.path();
        for part in ["src", "benches", "examples"] {
            rust_files(&dir.join(part), &mut files);
        }
        let build = dir.join("build.rs");
        if build.is_file() {
            files.push(build);
        }
    }
    rust_files(&root.join("xtask").join("src"), &mut files);
    files.sort();
    let mut problems = Vec::new();
    for file in files {
        let relative = file
            .strip_prefix(&root)
            .unwrap_or(&file)
            .to_string_lossy()
            .replace('\\', "/");
        match std::fs::read_to_string(&file) {
            Ok(text) => problems.extend(kind_problems(&relative, &text)),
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
/// or the use is one of its exceptions. Comments, string and character
/// literals are not read, and neither is a `#[cfg(test)]` module, wherever
/// it is in the file: the code after it is read.
#[cfg(test)]
fn kind_violations(path: &str, text: &str) -> Vec<String> {
    kind_uses(path, text).0
}

/// The violations of [`kind_violations`], and how many times each name is
/// used in the file.
fn kind_uses(path: &str, text: &str) -> (Vec<String>, BTreeMap<&'static str, usize>) {
    if KIND_CODE
        .iter()
        .any(|allowed| path == *allowed || (allowed.ends_with('/') && path.starts_with(allowed)))
    {
        return (Vec::new(), BTreeMap::new());
    }
    let code = code_only(text);
    let lines: Vec<&str> = code.lines().collect();
    let mut problems = Vec::new();
    let mut used: BTreeMap<&'static str, usize> = BTreeMap::new();
    // The lines that are read: all but those of test modules, with their
    // numbers.
    let mut kept: Vec<(usize, &str)> = Vec::new();
    let mut at = 0;
    while at < lines.len() {
        if let Some(end) = test_module_end(&lines, at) {
            at = end + 1;
            continue;
        }
        kept.push((at + 1, lines[at]));
        at += 1;
    }
    // What spans lines: a rename or an alias of the kind, and an `impl`
    // for it, read as words whatever the line breaks.
    for (number, why) in kind_items(&kept) {
        problems.push(format!("{path}:{number}: {why}"));
    }
    for &(number, line) in &kept {
        for name in KIND_NAMES {
            for _ in 0..uses(line, name) {
                let count = used.entry(name).or_default();
                *count += 1;
                let allowed = KIND_EXCEPTIONS
                    .iter()
                    .find(|(file, allowed, _, _)| *file == path && allowed == name)
                    .map_or(0, |(_, _, count, _)| *count);
                if *count > allowed {
                    problems.push(format!(
                        "{path}:{number}: `{name}` is named outside the code of a backend kind: \
                         reach the backend through the set of backends (C37, C53){}",
                        exception_note(path, name)
                    ));
                }
            }
        }
    }
    (problems, used)
}

/// The beginnings of the names of the systemd kind's units (C156). Every
/// such name derives from the prefix of `openseat_types::paths::Prefix`; a
/// string literal that spells one out would name the default installation's
/// units whatever `isolation.namespace` says.
const UNIT_LITERALS: &[&str] = &["openseat-i-", "openseat-r-", "openseat-b-"];

/// Where those literals may be written: the naming code of the types, and
/// the code of the backend kinds (C37).
const UNIT_LITERAL_CODE: &[&str] = &[
    "crates/openseat-types/src/paths.rs",
    // This lint names them.
    "xtask/src/main.rs",
];

/// One message per string literal in `text` (not in a test module, not in
/// a comment) that spells out the beginning of a unit's name, unless
/// `path` is where that is allowed. A literal is found as the quote count
/// before it being odd on its line; a literal that continues from an
/// earlier line is not read.
fn unit_literal_problems(path: &str, text: &str) -> Vec<String> {
    let allowed = |list: &[&str]| {
        list.iter()
            .any(|a| path == *a || (a.ends_with('/') && path.starts_with(a)))
    };
    if allowed(KIND_CODE) || allowed(UNIT_LITERAL_CODE) {
        return Vec::new();
    }
    let code = code_only(text);
    let code_lines: Vec<&str> = code.lines().collect();
    let originals: Vec<&str> = text.lines().collect();
    let mut problems = Vec::new();
    let mut at = 0;
    while at < code_lines.len() {
        if let Some(end) = test_module_end(&code_lines, at) {
            at = end + 1;
            continue;
        }
        let line = originals.get(at).copied().unwrap_or("");
        if !line.trim_start().starts_with("//") {
            for literal in UNIT_LITERALS {
                for (index, _) in line.match_indices(literal) {
                    if line[..index].matches('"').count() % 2 == 1 {
                        problems.push(format!(
                            "{path}:{}: the literal `{literal}` spells out a unit's name: \
                             derive it from the prefix (`openseat_types::paths::Prefix`, C156)",
                            at + 1
                        ));
                    }
                }
            }
        }
        at += 1;
    }
    problems
}

/// What [`kind_violations`] reports, and each exception of the file that
/// allows more uses than the file has.
fn kind_problems(path: &str, text: &str) -> Vec<String> {
    let (mut problems, used) = kind_uses(path, text);
    problems.extend(unit_literal_problems(path, text));
    for (file, name, count, why) in KIND_EXCEPTIONS {
        let found = used.get(name).copied().unwrap_or(0);
        if *file == path && found < *count {
            problems.push(format!(
                "{path}: the exception for `{name}` allows {count} uses and {found} are left: \
                 lower it in `KIND_EXCEPTIONS` (it was for this: {why})"
            ));
        }
    }
    problems
}

/// For a name that has an exception in the file: how many uses it allows
/// there, and why, for the lint's message. Empty for any other.
fn exception_note(path: &str, name: &str) -> String {
    KIND_EXCEPTIONS
        .iter()
        .find(|(file, allowed, _, _)| *file == path && *allowed == name)
        .map_or_else(String::new, |(_, _, count, why)| {
            format!(". The exception allows {count} use(s) here, for this reason: {why}")
        })
}

/// If a `#[cfg(test)]` module begins at line `at` (its attribute, any
/// attributes after it, and the `mod` item), the line where it ends:
/// where its braces close, or the `mod` line itself for `mod name;`.
/// `lines` is code with comments and literals blanked.
fn test_module_end(lines: &[&str], at: usize) -> Option<usize> {
    if lines[at].trim() != "#[cfg(test)]" {
        return None;
    }
    let mut next = at + 1;
    while next < lines.len() && {
        let line = lines[next].trim();
        line.is_empty() || line.starts_with("#[")
    } {
        next += 1;
    }
    let item = lines.get(next)?.trim_start();
    let item = item
        .strip_prefix("pub(crate) ")
        .or_else(|| item.strip_prefix("pub(super) "))
        .or_else(|| item.strip_prefix("pub "))
        .unwrap_or(item);
    if !item.starts_with("mod ") {
        return None;
    }
    let mut depth = 0usize;
    let mut opened = false;
    for (index, line) in lines.iter().enumerate().skip(next) {
        for c in line.chars() {
            match c {
                '{' => {
                    depth += 1;
                    opened = true;
                }
                '}' => depth = depth.saturating_sub(1),
                ';' if !opened => return Some(index),
                _ => {}
            }
        }
        if opened && depth == 0 {
            return Some(index);
        }
    }
    // A module that never closes runs to the end of the file.
    Some(lines.len() - 1)
}

/// The items of `lines` (numbered code lines, comments and literals
/// blanked) that give `BackendKind` another name or code of its own,
/// read as a stream of words and `;` `{` so that line breaks do not
/// matter: `BackendKind as K` in a `use`; a `type` alias of it; and an
/// `impl … for BackendKind` (whose `Self::Systemd` would match a kind
/// unseen). Each with the line of `BackendKind` and why.
fn kind_items(lines: &[(usize, &str)]) -> Vec<(usize, &'static str)> {
    let ident = |c: char| c.is_alphanumeric() || c == '_';
    let mut tokens: Vec<(usize, &str)> = Vec::new();
    for &(number, line) in lines {
        let mut start = None;
        let mut colon = false;
        for (at, c) in line.char_indices() {
            if ident(c) {
                start.get_or_insert(at);
                continue;
            }
            if let Some(from) = start.take() {
                tokens.push((number, &line[from..at]));
            }
            if matches!(c, ';' | '{' | '}') {
                tokens.push((number, &line[at..at + 1]));
            }
            // `::` joins the parts of a path.
            if c == ':' && colon {
                tokens.push((number, "::"));
                colon = false;
            } else {
                colon = c == ':';
            }
        }
        if let Some(from) = start {
            tokens.push((number, &line[from..]));
        }
    }
    let mut found = Vec::new();
    for (i, &(number, word)) in tokens.iter().enumerate() {
        if word != "BackendKind" {
            continue;
        }
        let next = tokens.get(i + 1).map(|t| t.1);
        // The word before the whole path that ends in `BackendKind`.
        let mut first = i;
        while first >= 2 && tokens[first - 1].1 == "::" {
            first -= 2;
        }
        let before = first.checked_sub(1).map(|b| tokens[b].1);
        if next == Some("as") {
            found.push((
                number,
                "`BackendKind` is given another name: name it as it is, so that a match on its \
                 variants is seen (C37)",
            ));
        } else if matches!(before, Some("for" | "impl")) {
            found.push((
                number,
                "code is implemented for `BackendKind` outside the kinds' code, where `Self::` \
                 could match its variants unseen: add it to `BackendKind` in the configuration \
                 (C37)",
            ));
        } else if tokens[..i]
            .iter()
            .rev()
            .take_while(|t| !matches!(t.1, ";" | "{" | "}"))
            .any(|t| t.1 == "type")
        {
            found.push((
                number,
                "`BackendKind` is given another name by a `type` alias: name it as it is, so that \
                 a match on its variants is seen (C37)",
            ));
        }
    }
    found
}

/// How many times `code` uses `name` as a whole identifier, path or method
/// call: a name that begins or ends with a letter must not be part of a
/// longer identifier there.
fn uses(code: &str, name: &str) -> usize {
    let ident = |c: char| c.is_alphanumeric() || c == '_';
    let open_start = name.starts_with(ident);
    let open_end = name.ends_with(ident);
    code.match_indices(name)
        .filter(|(at, _)| {
            let before = code[..*at].chars().next_back();
            let after = code[at + name.len()..].chars().next();
            !(open_start && before.is_some_and(ident)) && !(open_end && after.is_some_and(ident))
        })
        .count()
}

/// `text` with its comments and its string and character literals made
/// spaces, line breaks kept: what is left is code.
fn code_only(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let blank = |c: char| if c == '\n' { '\n' } else { ' ' };
    let ident = |c: char| c.is_alphanumeric() || c == '_';
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        // A line comment.
        if c == '/' && next == Some('/') {
            while i < chars.len() && chars[i] != '\n' {
                out.push(' ');
                i += 1;
            }
            continue;
        }
        // A block comment, which may hold others.
        if c == '/' && next == Some('*') {
            let mut depth = 0usize;
            while i < chars.len() {
                if chars[i] == '/' && chars.get(i + 1) == Some(&'*') {
                    depth += 1;
                    out.push_str("  ");
                    i += 2;
                } else if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    out.push_str("  ");
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    out.push(blank(chars[i]));
                    i += 1;
                }
            }
            continue;
        }
        let starts_word = i == 0 || !ident(chars[i - 1]);
        // A raw string: `r"…"`, `r#"…"#`, and the same after `b` or `c`.
        if starts_word && (c == 'r' || ((c == 'b' || c == 'c') && next == Some('r'))) {
            let mut j = if c == 'r' { i + 1 } else { i + 2 };
            let mut hashes = 0;
            while chars.get(j) == Some(&'#') {
                hashes += 1;
                j += 1;
            }
            if chars.get(j) == Some(&'"') {
                out.extend(&chars[i..=j]);
                i = j + 1;
                while i < chars.len() {
                    if chars[i] == '"' && (1..=hashes).all(|h| chars.get(i + h) == Some(&'#')) {
                        out.push('"');
                        out.extend(std::iter::repeat_n('#', hashes));
                        i += 1 + hashes;
                        break;
                    }
                    out.push(blank(chars[i]));
                    i += 1;
                }
                continue;
            }
        }
        // A string.
        if c == '"' {
            out.push('"');
            i += 1;
            while i < chars.len() && chars[i] != '"' {
                if chars[i] == '\\' {
                    out.push(' ');
                    i += 1;
                }
                if let Some(&escaped) = chars.get(i) {
                    out.push(blank(escaped));
                }
                i += 1;
            }
            if i < chars.len() {
                out.push('"');
                i += 1;
            }
            continue;
        }
        // A character literal; a lifetime is code.
        if c == '\'' {
            let end = if next == Some('\\') {
                (i + 2..chars.len().min(i + 12)).find(|&k| chars[k] == '\'')
            } else if chars.get(i + 2) == Some(&'\'') {
                Some(i + 2)
            } else {
                None
            };
            if let Some(end) = end {
                out.push('\'');
                for _ in i + 1..end {
                    out.push(' ');
                }
                i = end;
                out.push('\'');
                i += 1;
                continue;
            }
        }
        out.push(c);
        i += 1;
    }
    out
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
                default_features: d["uses_default_features"].as_bool().unwrap_or(true),
            })
            .collect();
        deps.insert(
            name.clone(),
            list.iter()
                .filter(|d| !allowed_in_tests(&name, d))
                .map(|d| d.name.clone())
                .collect(),
        );
        detailed.insert(name, list);
    }
    let mut problems = violations(&deps);
    problems.extend(outside_violations(&detailed));
    problems.extend(sole_violations(&detailed));
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

/// Whether `dep` is a dev-dependency of `name` that [`ALLOWED_IN_TESTS`]
/// names. Such a dependency is left out of the rule of [`ALLOWED`].
fn allowed_in_tests(name: &str, dep: &Dep) -> bool {
    dep.kind.as_deref() == Some("dev")
        && ALLOWED_IN_TESTS
            .iter()
            .any(|(n, on)| *n == name && on.contains(&dep.name.as_str()))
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
                && !(dep.kind.as_deref() == Some("dev")
                    && RESTRICTED_BUT_IN_TESTS
                        .iter()
                        .any(|(n, on)| *n == dep.name && on.contains(&name.as_str())))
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

/// Breaches of [`SOLE_DEPENDENCIES`]. `deps` maps each workspace crate to
/// its dependencies.
fn sole_violations(deps: &BTreeMap<String, Vec<Dep>>) -> Vec<String> {
    let mut problems = Vec::new();
    for (krate, allowed) in SOLE_DEPENDENCIES {
        let Some(on) = deps.get(*krate) else {
            problems.push(format!("crate `{krate}` is not in the workspace"));
            continue;
        };
        for dep in on {
            if dep.kind.as_deref() == Some("dev") {
                continue;
            }
            let Some((_, features)) = allowed.iter().find(|(name, _)| *name == dep.name) else {
                let names: Vec<&str> = allowed.iter().map(|(name, _)| *name).collect();
                problems.push(format!(
                    "crate `{krate}` may depend only on {names:?}, not on `{}`",
                    dep.name
                ));
                continue;
            };
            let Some(features) = features else {
                continue;
            };
            if dep.default_features {
                problems.push(format!(
                    "crate `{krate}` may use `{}` only without its default features",
                    dep.name
                ));
            }
            for feature in &dep.features {
                if !features.contains(&feature.as_str()) {
                    problems.push(format!(
                        "crate `{krate}` may use `{}` only with the features {features:?}, not `{feature}`",
                        dep.name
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
    fn a_dependency_for_tests_alone_passes_only_where_it_is_named_and_only_as_dev() {
        let dep = |kind: Option<&str>| Dep {
            name: "openseat-store".to_owned(),
            kind: kind.map(str::to_owned),
            features: BTreeSet::new(),
            default_features: false,
        };
        assert!(allowed_in_tests("openseat-dispatch", &dep(Some("dev"))));
        assert!(!allowed_in_tests("openseat-dispatch", &dep(None)));
        assert!(!allowed_in_tests("openseat-dispatch", &dep(Some("build"))));
        assert!(!allowed_in_tests("openseat-proxy", &dep(Some("dev"))));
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
            default_features: false,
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
    fn the_filter_library_is_the_helpers_and_some_tests() {
        let mut g = BTreeMap::new();
        g.insert(
            "openseat-helper".to_owned(),
            vec![dep("seccompiler", None, &[])],
        );
        g.insert(
            "openseat-proxy".to_owned(),
            vec![dep("seccompiler", Some("dev"), &[])],
        );
        assert!(outside_violations(&g).is_empty());
        g.insert(
            "openseat-proxy".to_owned(),
            vec![dep("seccompiler", None, &[])],
        );
        g.insert(
            "openseat-hub".to_owned(),
            vec![dep("seccompiler", Some("dev"), &[])],
        );
        assert_eq!(
            outside_violations(&g),
            [
                "crate `openseat-hub` may not depend on `seccompiler`",
                "crate `openseat-proxy` may not depend on `seccompiler`",
            ]
        );
    }

    #[test]
    fn the_shim_depends_on_rustix_and_nix_with_signal_and_process_only() {
        let mut g = BTreeMap::new();
        let shim = |list: Vec<Dep>| ("openseat-shim".to_owned(), list);
        let (k, v) = shim(vec![
            dep("rustix", None, &["fs", "process"]),
            dep("nix", None, &["signal", "process"]),
            dep("tempfile", Some("dev"), &[]),
        ]);
        g.insert(k, v);
        assert!(sole_violations(&g).is_empty());
        let (k, v) = shim(vec![
            dep("rustix", None, &[]),
            dep("libc", Some("build"), &[]),
        ]);
        g.insert(k, v);
        assert_eq!(
            sole_violations(&g),
            ["crate `openseat-shim` may depend only on [\"rustix\", \"nix\"], not on `libc`"]
        );
        let (k, v) = shim(vec![dep("nix", None, &["signal", "user"])]);
        g.insert(k, v);
        assert_eq!(
            sole_violations(&g),
            [
                "crate `openseat-shim` may use `nix` only with the features [\"signal\", \"process\"], not `user`"
            ]
        );
        let mut with_defaults = dep("nix", None, &["signal"]);
        with_defaults.default_features = true;
        let (k, v) = shim(vec![with_defaults]);
        g.insert(k, v);
        assert_eq!(
            sole_violations(&g),
            ["crate `openseat-shim` may use `nix` only without its default features"]
        );
        g.clear();
        assert_eq!(sole_violations(&g).len(), 1);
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
    fn a_unit_name_is_spelled_out_only_in_the_naming_code() {
        let line = "let unit = \"openseat-i-abc.service\";\n";
        for path in [
            "crates/openseat-types/src/paths.rs",
            "crates/openseat-types/src/helper_protocol.rs",
            "crates/openseat-exec/src/systemd/mod.rs",
            "crates/openseat-helper/src/unit.rs",
        ] {
            assert!(unit_literal_problems(path, line).is_empty(), "{path}");
        }
        let hub = "crates/openseat-hub/src/startup.rs";
        for name in ["openseat-i-", "openseat-r-", "openseat-b-"] {
            let line = format!("let unit = format!(\"{name}{{id}}.service\");\n");
            let found = unit_literal_problems(hub, &line);
            assert_eq!(found.len(), 1, "{name}: {found:?}");
            assert!(found[0].starts_with(&format!("{hub}:1:")), "{found:?}");
        }
        // Comments, other names, and test modules are not read.
        assert!(unit_literal_problems(hub, "// the unit \"openseat-i-x\"\n").is_empty());
        assert!(unit_literal_problems(hub, "let a = \"openseat-p-x\";\n").is_empty());
        assert!(unit_literal_problems(hub, "let a = 1; // openseat-i-x\n").is_empty());
        let in_test = "#[cfg(test)]\nmod tests {\n    const A: &str = \"openseat-i-x\";\n}\n";
        assert!(unit_literal_problems(hub, in_test).is_empty());
        let after = format!("{in_test}const B: &str = \"openseat-b-x\";\n");
        assert_eq!(unit_literal_problems(hub, &after).len(), 1);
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

    /// The exceptions as the tree has them: exactly that many uses.
    const STARTUP: &str = "crates/openseat-hub/src/startup.rs";
    const STARTUP_USES: &str = "use openseat_types::helper_protocol::HELPER_SOCKET;\n\
                                let t = config.backends.iter().find(|b| b.kind.testing_only());\n\
                                connect(HELPER_SOCKET);\n";

    #[test]
    fn an_exception_is_for_a_number_of_uses_not_for_the_file() {
        assert!(kind_problems(STARTUP, STARTUP_USES).is_empty());
        // One use more is reported, at its line.
        let more = format!("{STARTUP_USES}let again = HELPER_SOCKET;\n");
        let found = kind_violations(STARTUP, &more);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].starts_with(&format!("{STARTUP}:4:")), "{found:?}");
        let more = format!("{STARTUP_USES}if kind.testing_only() {{}}\n");
        assert_eq!(kind_violations(STARTUP, &more).len(), 1);
        // One use less leaves the exception wider than the code.
        let less = STARTUP_USES.replace("connect(HELPER_SOCKET);", "");
        let found = kind_problems(STARTUP, &less);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].contains("allows 2 uses and 1 are left"),
            "{found:?}"
        );
        // Elsewhere, the same uses are reported.
        let found = kind_violations("crates/openseat-hub/src/check.rs", STARTUP_USES);
        assert_eq!(found.len(), 3, "{found:?}");
    }

    #[test]
    fn a_renamed_kind_is_reported() {
        let path = "crates/openseat-hub/src/state.rs";
        for line in [
            "use openseat_types::config::BackendKind as K;",
            "use openseat_types::config::{BackendKind as Kind, Protection};",
            "type K = openseat_types::config::BackendKind;",
            "pub(crate) type K = BackendKind;",
        ] {
            assert_eq!(kind_violations(path, line).len(), 1, "{line}");
        }
        // Named as it is, and displayed by its name: not a match.
        for line in [
            "use openseat_types::config::BackendKind;",
            "pub kind: BackendKind,",
            "let name = kind.as_str();",
            "fn kind(&self) -> BackendKind { self.kind }",
            "for entry in kinds { let k: BackendKind = entry; }",
        ] {
            assert!(kind_violations(path, line).is_empty(), "{line}");
        }
    }

    #[test]
    fn a_rename_split_across_lines_is_reported() {
        let path = "crates/openseat-hub/src/state.rs";
        let text = "use openseat_types::config::{\n    BackendKind\n        as K,\n};\n";
        let found = kind_violations(path, text);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].starts_with(&format!("{path}:2:")), "{found:?}");
        let text = "type K =\n    openseat_types::config::\n    BackendKind;\n";
        let found = kind_violations(path, text);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].starts_with(&format!("{path}:3:")), "{found:?}");
        // A comment between the words changes nothing.
        let text = "use openseat_types::config::BackendKind // the kind\n    as K;\n";
        assert_eq!(kind_violations(path, text).len(), 1);
    }

    #[test]
    fn code_implemented_for_the_kind_elsewhere_is_reported() {
        let path = "crates/openseat-deploy/src/backends.rs";
        let text = "trait Strong {\n    fn strong(self) -> bool;\n}\n\
                    impl Strong for BackendKind {\n    fn strong(self) -> bool {\n        \
                    matches!(self, Self::Systemd)\n    }\n}\n";
        let found = kind_violations(path, text);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].starts_with(&format!("{path}:4:")), "{found:?}");
        // Split across lines, and with a path.
        let text = "impl Strong\n    for\n    openseat_types::config::BackendKind {}\n";
        assert_eq!(kind_violations(path, text).len(), 1);
        let text = "impl<T> From<T> for BackendKind {}\n";
        assert_eq!(kind_violations(path, text).len(), 1);
    }

    #[test]
    fn the_assignment_of_earlier_stages_is_the_one_exception_of_its_method() {
        let call = "if unassigned > 0 && !default.kind.ran_earlier_stages() {\n}\n";
        let records = "crates/openseat-hub/src/backend_records.rs";
        assert!(kind_problems(records, call).is_empty());
        // Elsewhere, it is a match of the kind like the others.
        let found = kind_problems("crates/openseat-hub/src/state.rs", call);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("`.ran_earlier_stages(`"), "{found:?}");
        // A second use in its file is refused, and the message says why
        // the first is allowed.
        let twice = format!("{call}{call}");
        let found = kind_problems(records, &twice);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].starts_with(&format!("{records}:3:")), "{found:?}");
        assert!(
            found[0].contains("allows 1 use(s) here, for this reason: the assignment"),
            "{found:?}"
        );
        // None left: the exception asks to be lowered, and says what it was for.
        let found = kind_problems(records, "fn f() {}\n");
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("(C60)"), "{found:?}");
    }

    #[test]
    fn the_methods_that_tell_kinds_apart_are_matches() {
        let path = "crates/openseat-hub/src/state.rs";
        for line in [
            "if entry.kind.testing_only() {",
            "let shared = kind.is_test();",
            "if kind.uses_helper() {",
            "let own = !kind.uses_host_limits();",
        ] {
            assert_eq!(kind_violations(path, line).len(), 1, "{line}");
        }
        // A field of the same name, such as a capability, is not one.
        assert!(kind_violations(path, "caps.testing_only = true;").is_empty());
        assert!(kind_violations(path, "if caps.testing_only {").is_empty());
    }

    #[test]
    fn code_after_a_string_or_a_test_module_is_read() {
        let path = "crates/openseat-hub/src/state.rs";
        // `//` inside a string does not end the line's code.
        let line = r#"let url = "https://example.test/"; let b = FakeBackend::new();"#;
        assert_eq!(kind_violations(path, line).len(), 1);
        let line = r##"let s = r#"a // b"#; let b = FakeBackend::new();"##;
        assert_eq!(kind_violations(path, line).len(), 1);
        // A name inside a string or a character literal is not a use.
        assert!(kind_violations(path, r#"let s = "FakeBackend";"#).is_empty());
        assert!(kind_violations(path, "let s = r\"use FakeBackend\";").is_empty());
        assert!(kind_violations(path, "let c = '{'; let d = '\\'';").is_empty());
        // A test module early in the file hides nothing after it.
        let text = "#[cfg(test)]\nmod tests {\n    fn f() { let s = \"}\"; }\n    use \
                    FakeBackend;\n}\n\nfn real() { FakeBackend::new(); }\n";
        let found = kind_violations(path, text);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].starts_with(&format!("{path}:7:")), "{found:?}");
        // A test module in a file of its own is one line here.
        let text = "#[cfg(test)]\nmod tests;\nuse FakeBackend;\n";
        assert_eq!(kind_violations(path, text).len(), 1);
        // Attributes between `cfg(test)` and the module are passed over.
        let text = "#[cfg(test)]\n#[allow(dead_code)]\npub(crate) mod t {\n    use \
                    FakeBackend;\n}\n";
        assert!(kind_violations(path, text).is_empty());
        // A block comment, nested, is not read; the code after it is.
        let text = "/* a /* FakeBackend */ b */ let x = FakeBackend::new();";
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

/// `cargo xtask check-cluster-tests` enforces that every test program of
/// the Hub that needs the cluster's server (`tests/cluster_*.rs`) is
/// built and run by the job `cluster` of the hosted workflow (C136(1)), and
/// that every test program that the job `postgres` names is built and run in
/// one part of it.
fn check_cluster_tests() -> Result<(), Vec<String>> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| vec!["cannot find the repository".to_owned()])?;
    let dir = root.join("crates").join("openseat-hub").join("tests");
    let entries =
        std::fs::read_dir(&dir).map_err(|e| vec![format!("cannot read the Hub's tests: {e}")])?;
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter_map(|name| name.strip_suffix(".rs").map(str::to_owned))
        .filter(|name| name.starts_with("cluster_"))
        .collect();
    names.sort();
    let workflow = std::fs::read_to_string(root.join(".github").join("workflows").join("ci.yml"))
        .map_err(|e| vec![format!("cannot read the workflow: {e}")])?;
    let mut problems = test_problems("cluster", &names, &workflow);
    let of_postgres = tests_named(job_text("postgres", &workflow).unwrap_or(""));
    problems.extend(test_problems("postgres", &of_postgres, &workflow));
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

/// The test programs that a job names, each once.
fn tests_named(job: &str) -> Vec<String> {
    let mut names: Vec<String> = job
        .split("--test ")
        .skip(1)
        .filter_map(|rest| rest.split_whitespace().next().map(str::to_owned))
        .collect();
    names.sort();
    names.dedup();
    names
}

/// What a workflow text lacks for the test programs `names`: the job
/// `job_name`, and in one part of it a step that builds and a step that
/// runs each. A step is of the part that its `if` names, and of every
/// part without one; a step that builds `${{ matrix.programs }}` builds
/// what its part lists. A step of a part that the job does not have never
/// runs, and is a problem.
fn test_problems(job_name: &str, names: &[String], workflow: &str) -> Vec<String> {
    let Some(job) = job_text(job_name, workflow) else {
        return vec![format!("the workflow has no job named `{job_name}`")];
    };
    let parts = matrix_parts(job);
    // Not what stands before the steps: the matrix names every test.
    let steps = steps(&job[job.find("\n    steps:").unwrap_or(0)..]);
    let mut problems = Vec::new();
    for step in &steps {
        if let Some(part) = part_of(step)
            && !parts.iter().any(|(name, _)| *name == part)
        {
            problems.push(format!(
                "a step of the job `{job_name}` is of the part `{part}`, which the job's matrix does \
                 not have: the step never runs"
            ));
        }
    }
    for name in names {
        let needle = format!("--test {name}");
        let (mut built, mut run) = (false, false);
        let mut both = false;
        for (part, programs) in &parts {
            let (mut built_here, mut run_here) = (false, false);
            for step in &steps {
                if part_of(step).is_some_and(|of| of != *part) {
                    continue;
                }
                let listed =
                    step.contains("${{ matrix.programs }}") && names_test(programs, &needle);
                if !listed && !names_test(step, &needle) {
                    continue;
                }
                if step.contains("--no-run") {
                    built_here = true;
                } else {
                    run_here = true;
                }
            }
            built |= built_here;
            run |= run_here;
            both |= built_here && run_here;
        }
        if !built {
            problems.push(format!(
                "the job `{job_name}` does not build the test `{name}`: add `--test {name}` to \
                 the programs of a part, or to a step that builds the tests"
            ));
        }
        if !run {
            problems.push(format!(
                "the job `{job_name}` does not run the test `{name}`: add a step that runs it"
            ));
        }
        if built && run && !both {
            problems.push(format!(
                "the job `{job_name}` builds the test `{name}` in one part and runs it in another"
            ));
        }
    }
    problems
}

/// The parts of the job's matrix, each with the text of its entry; one
/// part without a name for a job without a matrix of parts.
fn matrix_parts(job: &str) -> Vec<(&str, &str)> {
    const PART: &str = "- part: ";
    let head = &job[..job.find("\n    steps:").unwrap_or(job.len())];
    // The entries end where the next key of the job begins.
    let head = &head[..head.find("\n    env:").unwrap_or(head.len())];
    let parts: Vec<(&str, &str)> = head
        .split(PART)
        .skip(1)
        .map(|entry| (entry.lines().next().unwrap_or("").trim(), entry))
        .collect();
    if parts.is_empty() {
        vec![("", "")]
    } else {
        parts
    }
}

/// The part of the matrix that the `if` of a step names.
fn part_of(step: &str) -> Option<&str> {
    let line = step
        .lines()
        .find(|line| line.trim_start().starts_with("if:") && line.contains("matrix.part"))?;
    line.split('\'').nth(1)
}

/// The text of the job `name` in a workflow: from its name to the
/// next job or the next key of the top level.
fn job_text<'a>(name: &str, workflow: &'a str) -> Option<&'a str> {
    let first = format!("  {name}:");
    let mut start = None;
    let mut end = workflow.len();
    let mut offset = 0;
    for line in workflow.lines() {
        if start.is_none() {
            if line == first {
                start = Some(offset);
            }
        } else if (!line.is_empty() && !line.starts_with(' ')) || is_job_line(line) {
            end = offset;
            break;
        }
        offset += line.len() + 1;
    }
    start.map(|start| &workflow[start..end])
}

/// Whether the line names a job: two spaces, a name of letters, digits,
/// `-` and `_`, and a colon.
fn is_job_line(line: &str) -> bool {
    let Some(name) = line.strip_prefix("  ") else {
        return false;
    };
    let Some(name) = name.strip_suffix(':') else {
        return false;
    };
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// The steps of a job: each from its `- name:` or `- run:` to the next.
fn steps(job: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut offset = 0;
    for line in job.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("- name:") || trimmed.starts_with("- run:") {
            if offset > start {
                out.push(&job[start..offset]);
            }
            start = offset;
        }
        offset += line.len() + 1;
    }
    if offset > start {
        out.push(&job[start..offset]);
    }
    out
}

/// Whether the text asks for the test `needle` names, as a whole word:
/// `--test cluster_members` is not `--test cluster_members_extra`.
fn names_test(text: &str, needle: &str) -> bool {
    let mut from = 0;
    while let Some(at) = text[from..].find(needle) {
        let end = from + at + needle.len();
        let next = text[end..].chars().next();
        if !next.is_some_and(|c| c.is_alphanumeric() || c == '_') {
            return true;
        }
        from = end;
    }
    false
}

#[cfg(test)]
mod cluster_test_checks {
    use super::*;

    const WORKFLOW: &str = "jobs:\n  checks:\n    steps:\n      - name: Lint\n        run: cargo clippy\n  cluster:\n    steps:\n      - name: Build the tests\n        run: |\n          cargo test -p openseat-hub --test cluster_members --no-run\n      - name: Test the members\n        run: >-\n          cargo test -p openseat-hub --test e2e_postgres\n          --test cluster_members -- --test-threads=1\n  other:\n    steps:\n      - name: Elsewhere\n        run: cargo test -p openseat-hub --test cluster_likeness\n";

    #[test]
    fn a_test_that_the_job_cluster_neither_builds_nor_runs_is_a_problem() {
        let names = vec!["cluster_likeness".to_owned(), "cluster_members".to_owned()];
        let problems = test_problems("cluster", &names, WORKFLOW);
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(
            problems[0].contains("cluster_likeness") && problems[0].contains("build"),
            "{problems:?}"
        );
        assert!(
            problems[1].contains("cluster_likeness") && problems[1].contains("run"),
            "{problems:?}"
        );
    }

    #[test]
    fn a_longer_name_is_not_taken_for_a_shorter_one() {
        let names = vec!["cluster_members".to_owned()];
        let workflow = "  cluster:\n    steps:\n      - run: cargo test --test cluster_members_extra --no-run\n      - run: cargo test --test cluster_members_extra\n";
        assert_eq!(test_problems("cluster", &names, workflow).len(), 2);
    }

    #[test]
    fn a_workflow_without_the_job_is_a_problem() {
        let names = vec!["cluster_members".to_owned()];
        let problems = test_problems("cluster", &names, "jobs:\n  checks:\n    steps: []\n");
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("no job"), "{problems:?}");
    }

    /// A job split over parts: a test is built and run in one of them.
    #[test]
    fn a_test_of_a_split_job_is_built_and_run_in_one_part() {
        let workflow = |run_in: &str| {
            format!(
                "  cluster:\n    strategy:\n      matrix:\n        include:\n          - part: one\n            programs: --test cluster_members\n          - part: two\n            programs: >-\n              --test cluster_runs\n    env:\n      A: b\n    steps:\n      - name: Build\n        run: cargo test ${{{{ matrix.programs }}}} --no-run\n      - name: Members\n        if: matrix.part == '{run_in}'\n        run: cargo test --test cluster_members\n      - name: Runs\n        if: matrix.part == 'two'\n        run: cargo test --test cluster_runs\n"
            )
        };
        let names = vec!["cluster_members".to_owned(), "cluster_runs".to_owned()];
        assert_eq!(
            test_problems("cluster", &names, &workflow("one")),
            Vec::<String>::new()
        );
        let problems = test_problems("cluster", &names, &workflow("two"));
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("in another"), "{problems:?}");
        let problems = test_problems("cluster", &names, &workflow("three"));
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(problems[0].contains("never runs"), "{problems:?}");
        assert!(problems[1].contains("does not run"), "{problems:?}");
    }

    /// The job `postgres` is held to what it names itself: a program that a
    /// part builds and no step of that part runs is a problem.
    #[test]
    fn a_test_that_the_job_postgres_builds_and_does_not_run_is_a_problem() {
        let workflow = |run_in: &str| {
            format!(
                "  postgres:\n    strategy:\n      matrix:\n        include:\n          - part: hub\n            programs: --test sign_in\n          - part: members\n            programs: --test members\n    env:\n      A: b\n    steps:\n      - name: Build\n        run: cargo test ${{{{ matrix.programs }}}} --no-run\n      - name: Hub\n        if: matrix.part == 'hub'\n        run: cargo test ${{{{ matrix.programs }}}}\n      - name: Members\n        if: matrix.part == '{run_in}'\n        run: cargo test --test members -- --test-threads=1\n"
            )
        };
        let problems = |workflow: &str| {
            let names = tests_named(job_text("postgres", workflow).unwrap());
            assert_eq!(names, ["members", "sign_in"]);
            test_problems("postgres", &names, workflow)
        };
        assert_eq!(problems(&workflow("members")), Vec::<String>::new());
        let found = problems(&workflow("hub"));
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].contains("`postgres`") && found[0].contains("in another"),
            "{found:?}"
        );
    }

    /// The repository's own workflow builds and runs every test program
    /// of the cluster (C136(1)), and of its job `postgres`.
    #[test]
    fn the_repository_builds_and_runs_every_cluster_test() {
        assert_eq!(check_cluster_tests(), Ok(()));
    }
}

#[cfg(test)]
mod kubernetes_chart_checks {
    use std::path::Path;

    /// The chart can only read files inside itself, so it carries a copy
    /// of each AppArmor profile of `packaging/kubernetes` (piece 6.1-E,
    /// C49): the two must be the same text, name for name.
    #[test]
    fn the_chart_carries_each_apparmor_profile_unchanged() {
        let packaging = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("the repository")
            .join("packaging")
            .join("kubernetes");
        let in_chart = packaging
            .join("openseat-hub")
            .join("files")
            .join("apparmor");
        let names = |dir: &Path| -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(dir)
                .unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()))
                .flatten()
                .filter_map(|entry| entry.file_name().into_string().ok())
                .filter(|name| name.ends_with(".apparmor"))
                .collect();
            names.sort();
            names
        };
        let sources = names(&packaging);
        assert!(!sources.is_empty(), "no profile in packaging/kubernetes");
        assert_eq!(
            sources,
            names(&in_chart),
            "the chart's profiles are not those of packaging/kubernetes"
        );
        for name in sources {
            let source = std::fs::read(packaging.join(&name)).expect("the profile");
            let copy = std::fs::read(in_chart.join(&name)).expect("the chart's copy");
            assert!(
                source == copy,
                "{name}: the chart's copy differs from packaging/kubernetes/{name}"
            );
        }
    }
}
