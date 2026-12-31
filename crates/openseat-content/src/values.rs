//! The values a definition receives: `bundle` and `ctx`. They are built from
//! the file list and from file contents read through the host; a script can
//! change neither the bundle nor anything outside its own heap.

use crate::engine::{Host, PlanInput};
use starlark::environment::{Globals, GlobalsBuilder};
use starlark::eval::Evaluator;
use starlark::starlark_module;
use starlark::values::structs::AllocStruct;
use starlark::values::{Heap, Value};
use std::collections::BTreeSet;
use std::sync::OnceLock;

/// The longest pattern `glob` accepts.
const MAX_PATTERN: usize = 256;

/// Parsed JSON and TOML take more room than their text. The charge against
/// the memory limit is the text's size times this.
const PARSED_COST: u64 = 4;

/// The functions behind `bundle.has` and its siblings. They are not global
/// names: a script reaches them only as members of `bundle`.
fn members() -> &'static Globals {
    static MEMBERS: OnceLock<Globals> = OnceLock::new();
    MEMBERS.get_or_init(|| GlobalsBuilder::new().with(bundle_members).build())
}

/// Builds `bundle`: `files` and the reader functions.
pub(crate) fn bundle_value<'v>(heap: Heap<'v>, host: &Host) -> starlark::Result<Value<'v>> {
    let mut files = Vec::with_capacity(host.listing().files.len());
    for entry in &host.listing().files {
        let size = i64::try_from(entry.size).unwrap_or(i64::MAX);
        files.push(heap.alloc(AllocStruct([
            ("path", heap.alloc(entry.path.as_str())),
            ("size", heap.alloc(size)),
            ("mode", heap.alloc(i64::from(entry.mode))),
        ])));
    }
    let mut fields: Vec<(String, Value<'v>)> = vec![("files".to_owned(), heap.alloc(files))];
    for (name, function) in members().iter() {
        fields.push((name.to_owned(), function.to_value()));
    }
    Ok(heap.alloc(AllocStruct(fields)))
}

/// Builds `ctx` for `plan`.
pub(crate) fn ctx_value<'v>(heap: Heap<'v>, bundle: Value<'v>, input: &PlanInput) -> Value<'v> {
    let texts = |list: &[String]| {
        heap.alloc(
            list.iter()
                .map(|v| heap.alloc(v.as_str()))
                .collect::<Vec<_>>(),
        )
    };
    let space = heap.alloc(AllocStruct([
        ("name", heap.alloc(input.space_name.as_str())),
        ("base_path", heap.alloc(input.base_path.as_str())),
    ]));
    let platform = heap.alloc(AllocStruct([
        ("os", heap.alloc(input.platform.os.as_str())),
        ("os_version", heap.alloc(input.platform.os_version.as_str())),
        ("arch", heap.alloc(input.platform.arch.as_str())),
        ("python_versions", texts(&input.platform.python_versions)),
        ("r_versions", texts(&input.platform.r_versions)),
        ("tools", texts(&input.platform.tools)),
        ("rust", texts(&input.platform.rust_versions)),
        ("elixir", texts(&input.platform.elixir_versions)),
    ]));
    // Name to type, such as {"region": "string"}; empty without
    // declarations.
    let params: serde_json::Map<String, serde_json::Value> = input
        .params
        .iter()
        .map(|(name, kind)| (name.clone(), serde_json::Value::from(kind.as_str())))
        .collect();
    heap.alloc(AllocStruct([
        ("bundle", bundle),
        ("settings", heap.alloc(&input.settings)),
        ("settings_given", texts(&input.settings_given)),
        ("space", space),
        ("platform", platform),
        ("params", heap.alloc(&params)),
    ]))
}

#[starlark_module]
fn bundle_members(builder: &mut GlobalsBuilder) {
    /// True if the bundle has a file with exactly this path.
    fn has(#[starlark(require = pos)] path: &str) -> starlark::Result<bool> {
        Ok(Host::current().listing().get(path).is_some())
    }

    /// The paths that fit a pattern, sorted. `*` stands for any text inside
    /// one directory, `**` for any text, `?` for one character.
    fn glob(#[starlark(require = pos)] pattern: &str) -> starlark::Result<Vec<String>> {
        let host = Host::current();
        if pattern.len() > MAX_PATTERN {
            return crate::engine::ScriptFault::err(format!(
                "bundle.glob(): the pattern is longer than {MAX_PATTERN} bytes"
            ));
        }
        let pattern = Pattern::parse(pattern);
        let prefix = pattern.literal_prefix();
        let mut found: Vec<String> = Vec::new();
        for (n, entry) in host.listing().files.iter().enumerate() {
            // The cost of a glob is files times pattern times path length:
            // the clock is looked at every thousand files.
            if n % 1000 == 0 {
                host.check_time()?;
            }
            if entry.path.starts_with(&prefix) && pattern.matches(&entry.path) {
                found.push(entry.path.clone());
            }
        }
        found.sort();
        host.charge(found.iter().map(|p| p.len() as u64 + 32).sum())?;
        Ok(found)
    }

    /// The content of a file as text, or `None`.
    fn text<'v>(
        #[starlark(require = pos)] path: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let host = Host::current();
        let Some(text) = host.read(path).and_then(|b| String::from_utf8(b).ok()) else {
            return Ok(Value::new_none());
        };
        host.charge(text.len() as u64)?;
        Ok(eval.heap().alloc(text.as_str()))
    }

    /// The content of a JSON file, or `None`.
    fn json<'v>(
        #[starlark(require = pos)] path: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let host = Host::current();
        let Some(bytes) = host.read(path) else {
            return Ok(Value::new_none());
        };
        host.charge(bytes.len() as u64 * PARSED_COST)?;
        match parse_json(&bytes) {
            Some(value) => Ok(eval.heap().alloc(&value)),
            None => Ok(Value::new_none()),
        }
    }

    /// The content of a TOML file, or `None`.
    fn toml<'v>(
        #[starlark(require = pos)] path: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let host = Host::current();
        let Some(bytes) = host.read(path) else {
            return Ok(Value::new_none());
        };
        host.charge(bytes.len() as u64 * PARSED_COST)?;
        match parse_toml(&bytes) {
            Some(value) => Ok(eval.heap().alloc(&value)),
            None => Ok(Value::new_none()),
        }
    }

    /// The package names in a `uv.lock`, `pylock.toml` or `renv.lock`, or
    /// `None`.
    fn locked_packages<'v>(
        #[starlark(require = pos)] path: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        let host = Host::current();
        let Some(kind) = LockKind::of(path) else {
            return Ok(Value::new_none());
        };
        let Some(bytes) = host.read(path) else {
            return Ok(Value::new_none());
        };
        let Some(names) = locked_package_names(kind, &bytes) else {
            return Ok(Value::new_none());
        };
        host.charge(names.iter().map(|n| n.len() as u64 + 32).sum())?;
        Ok(eval.heap().alloc(names))
    }
}

/// True for a relative path that stays inside the bundle. A path that fails
/// this is still listed in `bundle.files`, but is never read.
pub(crate) fn is_plain_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 4096
        && !path.starts_with('/')
        && !path.contains('\\')
        && !path.chars().any(char::is_control)
        && path.split('/').all(|part| part != "..")
}

/// How deep the brackets of a JSON or TOML file may nest. The parsers
/// recurse, and a stack that overflows ends the whole process.
const MAX_NESTING: usize = 64;

/// A cheap bound on nesting: the deepest run of open brackets, counted
/// without regard to strings. It may refuse an odd file that is in fact
/// shallow; it never lets a deep one through.
fn nests_too_deep(bytes: &[u8]) -> bool {
    let mut depth = 0usize;
    for b in bytes {
        match b {
            b'[' | b'{' => {
                depth += 1;
                if depth > MAX_NESTING {
                    return true;
                }
            }
            b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    false
}

pub(crate) fn parse_json(bytes: &[u8]) -> Option<serde_json::Value> {
    if nests_too_deep(bytes) {
        return None;
    }
    serde_json::from_slice(bytes).ok()
}

pub(crate) fn parse_toml(bytes: &[u8]) -> Option<serde_json::Value> {
    if nests_too_deep(bytes) {
        return None;
    }
    let table: toml::Table = std::str::from_utf8(bytes).ok()?.parse().ok()?;
    Some(toml_to_json(toml::Value::Table(table)))
}

fn toml_to_json(value: toml::Value) -> serde_json::Value {
    use serde_json::Value as Json;
    match value {
        toml::Value::String(s) => Json::String(s),
        toml::Value::Integer(n) => Json::from(n),
        toml::Value::Float(f) => serde_json::Number::from_f64(f).map_or(Json::Null, Json::Number),
        toml::Value::Boolean(b) => Json::Bool(b),
        // A script has no date type; it gets the text.
        toml::Value::Datetime(d) => Json::String(d.to_string()),
        toml::Value::Array(items) => Json::Array(items.into_iter().map(toml_to_json).collect()),
        toml::Value::Table(table) => Json::Object(
            table
                .into_iter()
                .map(|(key, item)| (key, toml_to_json(item)))
                .collect(),
        ),
    }
}

/// The lockfile formats whose package names can be listed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LockKind {
    Uv,
    Pylock,
    Renv,
}

impl LockKind {
    /// Decided by the file's name, as the tools that write the files do.
    pub fn of(path: &str) -> Option<LockKind> {
        let name = path.rsplit('/').next().unwrap_or(path);
        match name {
            "uv.lock" => Some(LockKind::Uv),
            "renv.lock" => Some(LockKind::Renv),
            "pylock.toml" => Some(LockKind::Pylock),
            // PEP 751 also allows `pylock.<name>.toml`.
            _ if name.starts_with("pylock.") && name.ends_with(".toml") && name.len() > 12 => {
                Some(LockKind::Pylock)
            }
            _ => None,
        }
    }
}

/// The package names of a lockfile, sorted, each once. Python names are in
/// their normalised form (lower case, with `-`), so that a definition can
/// test `"fastapi" in names`. `None` if the file is not a lockfile of the
/// kind.
pub(crate) fn locked_package_names(kind: LockKind, bytes: &[u8]) -> Option<Vec<String>> {
    let mut names = BTreeSet::new();
    match kind {
        LockKind::Uv | LockKind::Pylock => {
            let document = parse_toml(bytes)?;
            // `marker` is a key every lockfile of the kind has; it tells
            // a lockfile without packages from some other TOML file.
            let (key, marker) = if kind == LockKind::Uv {
                ("package", "version")
            } else {
                ("packages", "lock-version")
            };
            match document.get(key) {
                Some(packages) => {
                    for package in packages.as_array()? {
                        names.insert(normalise_python_name(package.get("name")?.as_str()?));
                    }
                }
                None => {
                    document.get(marker)?;
                }
            }
        }
        LockKind::Renv => {
            let document = parse_json(bytes)?;
            let packages = document.get("Packages")?.as_object()?;
            for (key, package) in packages {
                let name = package
                    .get("Package")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(key);
                names.insert(name.to_owned());
            }
        }
    }
    Some(names.into_iter().collect())
}

/// The normalised form of a Python package name: lower case, and each run of
/// `-`, `_` and `.` as one `-`.
fn normalise_python_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut separator = false;
    for c in name.chars() {
        if matches!(c, '-' | '_' | '.') {
            separator = true;
        } else {
            if separator && !out.is_empty() {
                out.push('-');
            }
            separator = false;
            out.extend(c.to_lowercase());
        }
    }
    out
}

/// A parsed `glob` pattern.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Pattern(Vec<Token>);

#[derive(Debug, PartialEq, Eq)]
enum Token {
    Literal(char),
    /// `?`: one character that is not `/`.
    One,
    /// `*`: any text without `/`.
    Segment,
    /// `**`: any text.
    Any,
    /// `**/`: nothing, or any text that ends with `/`.
    Directories,
}

impl Pattern {
    /// The text every path that fits must begin with: the literal
    /// characters before the first wildcard.
    fn literal_prefix(&self) -> String {
        self.0
            .iter()
            .map_while(|token| match token {
                Token::Literal(c) => Some(*c),
                _ => None,
            })
            .collect()
    }

    pub fn parse(pattern: &str) -> Pattern {
        let chars: Vec<char> = pattern.chars().collect();
        let mut tokens = Vec::new();
        let mut at = 0;
        while at < chars.len() {
            match chars[at] {
                '*' if chars.get(at + 1) == Some(&'*') => {
                    let at_start = at == 0 || chars[at - 1] == '/';
                    if at_start && chars.get(at + 2) == Some(&'/') {
                        tokens.push(Token::Directories);
                        at += 3;
                    } else {
                        tokens.push(Token::Any);
                        at += 2;
                    }
                }
                '*' => {
                    tokens.push(Token::Segment);
                    at += 1;
                }
                '?' => {
                    tokens.push(Token::One);
                    at += 1;
                }
                c => {
                    tokens.push(Token::Literal(c));
                    at += 1;
                }
            }
        }
        Pattern(tokens)
    }

    /// Whether the whole of `path` fits. The work is bounded by the length
    /// of the pattern times the length of the path, whatever the pattern.
    pub fn matches(&self, path: &str) -> bool {
        let path: Vec<char> = path.chars().collect();
        // reach[i]: the tokens so far can consume exactly the first i
        // characters.
        let mut reach = vec![false; path.len() + 1];
        reach[0] = true;
        for token in &self.0 {
            let mut next = vec![false; path.len() + 1];
            match token {
                Token::Literal(c) => {
                    for i in 0..path.len() {
                        next[i + 1] = reach[i] && path[i] == *c;
                    }
                }
                Token::One => {
                    for i in 0..path.len() {
                        next[i + 1] = reach[i] && path[i] != '/';
                    }
                }
                Token::Segment => {
                    for i in 0..=path.len() {
                        next[i] = reach[i] || (i > 0 && next[i - 1] && path[i - 1] != '/');
                    }
                }
                Token::Any => {
                    for i in 0..=path.len() {
                        next[i] = reach[i] || (i > 0 && next[i - 1]);
                    }
                }
                Token::Directories => {
                    let mut open = false;
                    for i in 0..=path.len() {
                        next[i] = reach[i] || (open && i > 0 && path[i - 1] == '/');
                        open = open || reach[i];
                    }
                }
            }
            reach = next;
        }
        reach[path.len()]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fits(pattern: &str, path: &str) -> bool {
        Pattern::parse(pattern).matches(path)
    }

    #[test]
    fn a_star_stays_inside_one_directory() {
        assert!(fits("*.py", "app.py"));
        assert!(!fits("*.py", "src/app.py"));
        assert!(fits("src/*.py", "src/app.py"));
        assert!(!fits("src/*.py", "src/a/app.py"));
        assert!(fits("*", "app.py"));
        assert!(!fits("*", "a/b"));
    }

    #[test]
    fn two_stars_cross_directories() {
        assert!(fits("**/*.R", "app.R"));
        assert!(fits("**/*.R", "R/helpers/util.R"));
        assert!(!fits("**/*.R", "R/helpers/util.py"));
        assert!(fits("**", "a/b/c"));
        assert!(fits("src/**", "src/a/b"));
        assert!(fits("a/**/z", "a/z"));
        assert!(fits("a/**/z", "a/b/c/z"));
        assert!(!fits("a/**/z", "a/bz"));
    }

    #[test]
    fn a_question_mark_is_one_character() {
        assert!(fits("ui.?", "ui.R"));
        assert!(!fits("ui.?", "ui.Rmd"));
        assert!(!fits("a?b", "a/b"));
    }

    #[test]
    fn a_pattern_without_wildcards_is_an_exact_name() {
        assert!(fits("uv.lock", "uv.lock"));
        assert!(!fits("uv.lock", "uv.lock.bak"));
        assert!(!fits("uv.lock", "sub/uv.lock"));
        assert!(fits("", ""));
        assert!(!fits("", "a"));
    }

    #[test]
    fn a_pattern_of_many_stars_is_answered_quickly() {
        let pattern = "*a".repeat(120);
        let path = "a".repeat(4000) + "b";
        let started = std::time::Instant::now();
        assert!(!fits(&pattern, &path));
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn paths_that_could_leave_the_bundle_are_not_plain() {
        for path in [
            "",
            "/etc/passwd",
            "../secret",
            "a/../../b",
            "a/..",
            "a\\..\\b",
            "a\nb",
            "a\0b",
        ] {
            assert!(!is_plain_path(path), "{path:?}");
        }
        for path in ["app.py", "src/app.py", "a..b", "..a/b", "{socket}", "a b"] {
            assert!(is_plain_path(path), "{path:?}");
        }
    }

    #[test]
    fn package_names_are_read_from_a_uv_lockfile() {
        let text = br#"
version = 1
requires-python = ">=3.12"

[[package]]
name = "uvicorn"
version = "0.30.0"

[[package]]
name = "FastAPI"
version = "0.115.0"

[[package]]
name = "typing_extensions"
version = "4.12.0"
"#;
        assert_eq!(
            locked_package_names(LockKind::Uv, text).unwrap(),
            ["fastapi", "typing-extensions", "uvicorn"]
        );
    }

    #[test]
    fn package_names_are_read_from_a_pylock_file() {
        let text = br#"
lock-version = "1.0"
created-by = "uv"

[[packages]]
name = "shiny"
version = "1.4.0"

[[packages]]
name = "uvicorn"
version = "0.30.0"
"#;
        assert_eq!(
            locked_package_names(LockKind::Pylock, text).unwrap(),
            ["shiny", "uvicorn"]
        );
    }

    #[test]
    fn package_names_are_read_from_an_renv_lockfile() {
        let text = br#"{
  "R": {"Version": "4.5.1", "Repositories": []},
  "Packages": {
    "shiny": {"Package": "shiny", "Version": "1.9.1"},
    "R6": {"Package": "R6", "Version": "2.5.1"},
    "odd": {"Version": "1.0"}
  }
}"#;
        assert_eq!(
            locked_package_names(LockKind::Renv, text).unwrap(),
            ["R6", "odd", "shiny"]
        );
    }

    #[test]
    fn a_lockfile_without_packages_lists_none() {
        assert_eq!(
            locked_package_names(LockKind::Uv, b"version = 1\n").unwrap(),
            Vec::<String>::new()
        );
    }

    #[test]
    fn a_file_that_is_not_a_lockfile_gives_nothing() {
        for bytes in [
            &b"not toml at all ]["[..],
            b"",
            b"[project]\nname = \"x\"\n",
            b"package = \"a string\"\nversion = 1\n",
            b"version = 1\n[[package]]\nversion = \"1\"\n",
            b"\xff\xfe",
        ] {
            assert_eq!(locked_package_names(LockKind::Uv, bytes), None, "{bytes:?}");
        }
        for bytes in [&b"[]"[..], b"{}", b"{\"Packages\": []}", b"{"] {
            assert_eq!(locked_package_names(LockKind::Renv, bytes), None);
        }
    }

    #[test]
    fn the_lockfile_kind_follows_the_file_name() {
        assert_eq!(LockKind::of("uv.lock"), Some(LockKind::Uv));
        assert_eq!(LockKind::of("sub/renv.lock"), Some(LockKind::Renv));
        assert_eq!(LockKind::of("pylock.toml"), Some(LockKind::Pylock));
        assert_eq!(LockKind::of("pylock.dev.toml"), Some(LockKind::Pylock));
        assert_eq!(LockKind::of("pylock..toml"), None);
        assert_eq!(LockKind::of("requirements.txt"), None);
        assert_eq!(LockKind::of("uv.lock.bak"), None);
    }

    #[test]
    fn deeply_nested_files_are_refused_before_they_are_parsed() {
        let deep_json = "[".repeat(200_000);
        assert_eq!(parse_json(deep_json.as_bytes()), None);
        let deep_toml = format!("a = {}", "[".repeat(200_000));
        assert_eq!(parse_toml(deep_toml.as_bytes()), None);
        let fine = format!("a = {}1{}", "[".repeat(10), "]".repeat(10));
        assert!(parse_toml(fine.as_bytes()).is_some());
    }

    #[test]
    fn toml_dates_become_text() {
        let value = parse_toml(b"when = 2026-01-02T03:04:05Z\nn = 1.5\n").unwrap();
        assert_eq!(value["when"], "2026-01-02T03:04:05Z");
        assert_eq!(value["n"], 1.5);
    }
}
