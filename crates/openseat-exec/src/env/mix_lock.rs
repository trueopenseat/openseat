//! `mix.lock`: what an Elixir build would download, and from where (EL1).
//!
//! A `mix.lock` is Elixir text, and Mix evaluates it. The Hub never does:
//! it reads the few forms of data that Mix and Hex write (maps, tuples,
//! lists, strings, atoms and whole numbers) and refuses all others. Every
//! part that is used later, as a file name, an address or an argument of
//! `git`, is checked here first.

use super::lock_hosts::{host_of, port_problem};
use openseat_types::config::https_url_host;
use openseat_types::error::{Error, ErrorCode, Result};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

/// The largest `mix.lock` read: the most a definition can read.
pub const MAX_BYTES: usize = 1 << 20;
/// The deepest nesting read. The parser calls itself once for each level.
pub const MAX_DEPTH: usize = 32;

/// The longest application name, package name and version.
const MAX_NAME: usize = 128;
/// The longest Git address and path. Both become arguments of a program.
const MAX_ARGUMENT: usize = 1024;
/// How much of a publisher's text a message repeats, in bytes and with
/// special characters already written out.
const MAX_QUOTED: usize = 64;
/// The longest message, in bytes.
const MAX_MESSAGE: usize = 64 << 10;
/// What a cut message keeps free for its words after the list.
const ROOM_FOR_REST: usize = 256;

const WRITE_AGAIN: &str = "write the entry again with `mix deps.get`";

/// A package of the public Hex repository. Its fields, and those of
/// [`GitPackage`], are written for `openseat-mix` as they are named here.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct HexPackage {
    /// The application: the directory in `deps/`.
    pub app: String,
    /// The package: the name of the archive. Often the same as `app`.
    pub name: String,
    pub version: String,
    /// The outer checksum: SHA-256 of the archive as it is downloaded.
    pub sha256: String,
}

/// A dependency taken from a Git repository. A `subdir` is checked and not
/// carried: the whole checkout is there, and Mix finds the directory in it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct GitPackage {
    /// The application: the directory in `deps/`.
    pub app: String,
    /// `https://`, as the lockfile writes it.
    pub url: String,
    /// The full commit.
    pub rev: String,
    /// The only path of the repository that is checked out.
    pub sparse: Option<String>,
}

/// The dependencies of a `mix.lock`, each list sorted by `app`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MixLock {
    pub hex: Vec<HexPackage>,
    pub git: Vec<GitPackage>,
}

/// Reads a `mix.lock` as data. Every entry that is refused is named in one
/// message, with its reason, as far as [`MAX_MESSAGE`] allows.
pub fn read(text: &str) -> Result<MixLock> {
    let unreadable = |why: String| {
        Error::new(
            ErrorCode::RestoreUnsupportedSource,
            format!(
                "`mix.lock` cannot be read: {why}. The Hub reads the file as data and never runs it. Restore it, or write it again with `mix deps.get`"
            ),
        )
    };
    if text.len() > MAX_BYTES {
        return Err(unreadable(format!(
            "it is larger than {} MiB",
            MAX_BYTES >> 20
        )));
    }
    // Mix looks for these marks in the same way.
    if ["<<<<<<<", "=======", ">>>>>>>"]
        .iter()
        .any(|mark| text.contains(mark))
    {
        return Err(unreadable("it holds the marks of a merge conflict".into()));
    }
    let entries = Parser::new(text).file().map_err(|fault| {
        let line = 1 + text.as_bytes()[..fault.at]
            .iter()
            .filter(|b| **b == b'\n')
            .count();
        unreadable(format!("line {line}: {}", fault.why))
    })?;

    let mut lock = MixLock::default();
    let mut refused = Refusals::default();
    let mut seen = BTreeSet::new();
    for (app, value) in &entries {
        if !seen.insert(app) {
            refused.add(app, "is in the file twice: keep one of the entries");
            continue;
        }
        if !is_name(app) {
            refused.add(
                app,
                "is not accepted: its application name must be 1 to 128 lower-case letters, digits and `_`, with a letter first",
            );
        }
        match value {
            Value::Tuple(parts) if parts.first().is_some_and(|p| p.is_atom("hex")) => {
                lock.hex.extend(hex_package(app, parts, &mut refused));
            }
            Value::Tuple(parts) if parts.first().is_some_and(|p| p.is_atom("git")) => {
                lock.git.extend(git_package(app, parts, &mut refused));
            }
            _ => refused.add(
                app,
                "is neither a Hex package nor a Git dependency: take it from Hex, from Git over `https://`, or from a `path:` inside the bundle",
            ),
        }
    }
    refused.into_result()?;
    lock.hex.sort_by(|a, b| a.app.cmp(&b.app));
    lock.git.sort_by(|a, b| a.app.cmp(&b.app));
    Ok(lock)
}

/// The refused entries. Entries with the same reason share one text, and an
/// entry is named once for each reason.
#[derive(Default)]
struct Refusals {
    by_reason: BTreeMap<String, BTreeSet<String>>,
    /// Entries that only a newer Hex can have written.
    newer: BTreeSet<String>,
}

impl Refusals {
    fn add(&mut self, app: &str, why: impl Into<String>) {
        self.by_reason
            .entry(why.into())
            .or_default()
            .insert(quoted(app));
    }

    fn into_result(mut self) -> Result<()> {
        let code = if !self.by_reason.is_empty() {
            ErrorCode::RestoreUnsupportedSource
        } else if !self.newer.is_empty() {
            ErrorCode::RestoreLockfileVersion
        } else {
            return Ok(());
        };
        if !self.newer.is_empty() {
            self.by_reason.insert(
                "has more parts than this Hub reads, so a newer Hex wrote it: remove the entry and run `mix deps.get` with Hex 2.8 or older".into(),
                self.newer,
            );
        }
        let mut message = "`mix.lock` holds dependencies the Hub does not build from. ".to_owned();
        let mut left_out: BTreeSet<&str> = BTreeSet::new();
        let mut first = true;
        for (why, apps) in &self.by_reason {
            let apps: Vec<&str> = apps.iter().map(String::as_str).collect();
            let between = if first { "" } else { "; " };
            let joint = if apps.len() == 1 { " " } else { ": each " };
            let around = between.len() + joint.len() + why.len();
            let room = (MAX_MESSAGE - ROOM_FOR_REST).saturating_sub(message.len() + around);
            let (names, shown) = joined(&apps, room);
            left_out.extend(&apps[shown..]);
            if shown > 0 {
                message.extend([between, &names, joint, why]);
                first = false;
            }
        }
        if !left_out.is_empty() {
            message.push_str(&format!(
                "; {} more refused entries are not shown in full",
                left_out.len()
            ));
        }
        Err(Error::new(code, message))
    }
}

/// The first of the items that fit into `room` bytes, with commas between
/// them, and how many they are.
fn joined(items: &[&str], room: usize) -> (String, usize) {
    let mut text = String::new();
    for (n, item) in items.iter().enumerate() {
        let comma = if n == 0 { "" } else { ", " };
        if text.len() + comma.len() + item.len() > room {
            return (text, n);
        }
        text.extend([comma, item]);
    }
    (text, items.len())
}

/// `{:hex, :name, "version", "inner checksum", [:mix], [dependencies],
/// "repository", "outer checksum"}`. An older Hex wrote fewer elements, from
/// the left. Any fault is added to `refused`.
fn hex_package(app: &str, parts: &[Value], refused: &mut Refusals) -> Option<HexPackage> {
    if parts.len() > 8 {
        refused.newer.insert(quoted(app));
        return None;
    }
    let mut sound = true;
    let mut refuse = |why: String| {
        refused.add(app, why);
        sound = false;
    };
    let name = match parts.get(1) {
        Some(Value::Atom(name)) if is_name(name) => name.as_str(),
        _ => {
            refuse(format!(
                "has a package name that is not 1 to 128 lower-case letters, digits and `_`: {WRITE_AGAIN}"
            ));
            ""
        }
    };
    let version = match parts.get(2) {
        Some(Value::Text(version)) if is_version(version) => version.as_str(),
        _ => {
            refuse(format!(
                "has a version that is not 1 to 128 letters, digits, `.`, `+` and `-`: {WRITE_AGAIN}"
            ));
            ""
        }
    };
    // The inner checksum, the build tools and the package's own dependencies
    // (elements 4 to 6) are not used: the outer checksum covers the archive,
    // and every dependency has an entry of its own.
    match parts.get(6) {
        None => {}
        Some(Value::Text(repository)) if repository == "hexpm" => {}
        Some(Value::Text(repository)) => refuse(format!(
            "comes from the private repository {}, which the Hub does not install from: use a package of the public repository, or keep its source in the bundle as a `path:` dependency",
            quoted(repository)
        )),
        Some(_) => refuse(format!("names no repository: {WRITE_AGAIN}")),
    }
    let sha256 = match parts.get(7) {
        Some(Value::Text(sum)) if is_hex(sum, &[64]) => sum.as_str(),
        Some(_) => {
            refuse(format!(
                "has an outer checksum that is not 64 lower-case hexadecimal digits: {WRITE_AGAIN}"
            ));
            ""
        }
        None => {
            refuse(
                "has no outer checksum: run `mix deps.get` with Hex 2, which adds it".to_owned(),
            );
            ""
        }
    };
    sound.then(|| HexPackage {
        app: app.to_owned(),
        name: name.to_owned(),
        version: version.to_owned(),
        sha256: sha256.to_owned(),
    })
}

/// `{:git, "url", "commit", [options]}`. Any fault is added to `refused`.
fn git_package(app: &str, parts: &[Value], refused: &mut Refusals) -> Option<GitPackage> {
    let [_, url, rev, Value::List(options)] = parts else {
        refused.add(
            app,
            format!("is not an address, a commit and a list of options: {WRITE_AGAIN}"),
        );
        return None;
    };
    let mut sound = true;
    let mut refuse = |why: String| {
        refused.add(app, why);
        sound = false;
    };
    let url = url.text().unwrap_or("");
    // The address itself is not repeated: it may carry a password.
    if let Err(why) = git_host(url) {
        refuse(format!(
            "comes from a Git address that {why}: use a plain `https://` address in `mix.exs`"
        ));
    }
    let rev = rev.text().unwrap_or("");
    if !is_hex(rev, &[40, 64]) {
        refuse(format!(
            "names no full commit of 40 or 64 lower-case hexadecimal digits: {WRITE_AGAIN}"
        ));
    }
    let sparse = git_options(options).unwrap_or_else(|why| {
        refuse(why);
        None
    });
    sound.then(|| GitPackage {
        app: app.to_owned(),
        url: url.to_owned(),
        rev: rev.to_owned(),
        sparse,
    })
}

/// The `sparse` path of the options, if there is one. An error is the first
/// fault only: a list of options can be as long as the file.
fn git_options(options: &[Value]) -> std::result::Result<Option<String>, String> {
    let mut sparse = None;
    let mut seen = BTreeSet::new();
    for option in options {
        let Some((key, value)) = option.pair() else {
            return Err(format!("has an option without a name: {WRITE_AGAIN}"));
        };
        if !seen.insert(key) {
            return Err(format!(
                "has the option {} twice: {WRITE_AGAIN}",
                quoted(key)
            ));
        }
        match key {
            // How the commit was found. The commit alone is fetched.
            "branch" | "ref" | "tag" | "depth" => {}
            "sparse" | "subdir" => match value.text() {
                Some(path) if is_inner_path(path) => {
                    if key == "sparse" {
                        sparse = Some(path.to_owned());
                    }
                }
                _ => {
                    return Err(format!(
                        "has a `{key}` path that is not a plain path inside its repository, without `..`, `\\`, `*`, `?`, `[`, `]`, `!` and `#`: change it in `mix.exs` and run `mix deps.get`"
                    ));
                }
            },
            "submodules" if value.is_atom("false") || value.is_atom("nil") => {}
            "submodules" => {
                return Err("asks for Git submodules, which the Hub does not fetch: remove `submodules` from `mix.exs` and run `mix deps.get`".to_owned());
            }
            key => {
                return Err(format!(
                    "has the option {}, which the Hub does not know: remove it from `mix.exs` and run `mix deps.get`",
                    quoted(key)
                ));
            }
        }
    }
    Ok(sparse)
}

/// The host of a Git address, lower-case. An error says why the address is
/// refused, to follow "an address that".
fn git_host(url: &str) -> std::result::Result<String, &'static str> {
    // `host_of` also takes `HTTPS://`, which `git` does not.
    if !url.starts_with("https://") {
        return Err("is not an https URL");
    }
    if url.len() > MAX_ARGUMENT {
        return Err("is longer than 1024 bytes");
    }
    if !url
        .bytes()
        .all(|b| b.is_ascii_graphic() && b != b'"' && b != b'\\')
    {
        return Err("holds a character that an address cannot have");
    }
    if url.contains(['?', '#']) {
        return Err("carries a query or a fragment");
    }
    host_of(url)
}

fn is_name(text: &str) -> bool {
    text.len() <= MAX_NAME
        && text.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && text
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

fn is_version(text: &str) -> bool {
    (1..=MAX_NAME).contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'-'))
}

fn is_hex(text: &str, lengths: &[usize]) -> bool {
    lengths.contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

/// A relative path that stays inside its directory and is no option of a
/// program. A control character could begin a second line in a file of Git,
/// which also reads a sparse path as a pattern: its signs are refused.
fn is_inner_path(path: &str) -> bool {
    (1..=MAX_ARGUMENT).contains(&path.len())
        && !path.starts_with(['/', '-'])
        && !path.contains(|c: char| {
            matches!(c, '\\' | '*' | '?' | '[' | ']' | '!' | '#') || c.is_control()
        })
        && path.split('/').all(|part| part != "..")
}

/// A publisher's text for a message: special characters are written out, and
/// the result is cut at [`MAX_QUOTED`] bytes.
fn quoted(text: &str) -> String {
    let mut out = "`".to_owned();
    for c in text.chars() {
        let written = c.escape_debug();
        // The opening sign is not counted.
        if out.len() - 1 + written.clone().map(char::len_utf8).sum::<usize>() > MAX_QUOTED {
            out.push_str("...");
            break;
        }
        out.extend(written);
    }
    out.push('`');
    out
}

impl MixLock {
    /// The hosts the fetch phase needs, sorted, each once. A host that is
    /// not in `allowed_hosts` is refused; the message names all of them, as
    /// far as [`MAX_MESSAGE`] allows.
    /// `hex_repository` is `repositories.hex`, and `ports` are those the
    /// build's proxy serves.
    pub fn check(
        &self,
        hex_repository: &str,
        allowed_hosts: &[String],
        ports: &[u16],
    ) -> Result<Vec<String>> {
        let mut hosts = BTreeSet::new();
        if !self.hex.is_empty() {
            // Read as the configuration reads the other repositories.
            hosts.insert(https_url_host(hex_repository).ok_or_else(|| {
                Error::new(
                    ErrorCode::RestoreRepositoryDenied,
                    "`repositories.hex` is not an `https://` address with a host. The operator corrects it in `hub.toml`",
                )
            })?);
            if let Some(why) = port_problem(&[("repositories.hex", hex_repository)], ports) {
                return Err(Error::new(ErrorCode::RestoreRepositoryDenied, why));
            }
        }
        for package in &self.git {
            hosts.insert(git_host(&package.url).map_err(|why| {
                Error::new(
                    ErrorCode::RestoreUnsupportedSource,
                    format!(
                        "{} comes from a Git address that {why}",
                        quoted(&package.app)
                    ),
                )
            })?);
        }
        let denied: Vec<String> = hosts
            .iter()
            .filter(|host| {
                !allowed_hosts
                    .iter()
                    .any(|allowed| allowed.trim().eq_ignore_ascii_case(host))
            })
            .map(|host| format!("`{host}`"))
            .collect();
        if !denied.is_empty() {
            let denied: Vec<&str> = denied.iter().map(String::as_str).collect();
            let (mut list, shown) = joined(&denied, MAX_MESSAGE - ROOM_FOR_REST);
            if shown < denied.len() {
                list.push_str(&format!(" and {} more", denied.len() - shown));
            }
            return Err(Error::new(
                ErrorCode::RestoreRepositoryDenied,
                format!(
                    "`mix.lock` needs hosts that are not in `repositories.allowed_hosts`: {list}. The operator adds them there"
                ),
            ));
        }
        Ok(hosts.into_iter().collect())
    }
}

/// A value of the lockfile.
#[derive(Debug)]
enum Value {
    /// Checked, but no entry the Hub accepts uses one.
    Map,
    Tuple(Vec<Value>),
    /// `key: value` in a list is a tuple of an atom and the value, as in
    /// Elixir.
    List(Vec<Value>),
    Text(String),
    /// Also `true`, `false` and `nil`, which are atoms in Elixir.
    Atom(String),
    Integer,
}

impl Value {
    fn is_atom(&self, name: &str) -> bool {
        matches!(self, Value::Atom(atom) if atom == name)
    }

    fn text(&self) -> Option<&str> {
        match self {
            Value::Text(text) => Some(text),
            _ => None,
        }
    }

    fn pair(&self) -> Option<(&str, &Value)> {
        match self {
            Value::Tuple(parts) => match parts.as_slice() {
                [Value::Atom(key), value] => Some((key, value)),
                _ => None,
            },
            _ => None,
        }
    }
}

/// Where the text stops being data, and why.
struct Fault {
    at: usize,
    why: String,
}

type Parsed<T> = std::result::Result<T, Fault>;

/// Reads the text once, from left to right. `at` is always on a character
/// boundary, because the parser steps over ASCII bytes or whole strings.
struct Parser<'a> {
    text: &'a str,
    at: usize,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn new(text: &'a str) -> Self {
        Parser {
            text,
            at: 0,
            depth: 0,
        }
    }

    /// The whole file: one map, with nothing after it.
    fn file(mut self) -> Parsed<Vec<(String, Value)>> {
        self.space();
        if !self.take("%{") {
            return Err(self.unexpected("the file must be one map, `%{...}`"));
        }
        let entries = self.items("}", Self::entry)?;
        self.space();
        if self.at < self.text.len() {
            return Err(self.unexpected("nothing may follow the map"));
        }
        Ok(entries)
    }

    fn peek(&self) -> Option<u8> {
        self.text.as_bytes().get(self.at).copied()
    }

    fn take(&mut self, expected: &str) -> bool {
        let found = self.text.as_bytes()[self.at..].starts_with(expected.as_bytes());
        if found {
            self.at += expected.len();
        }
        found
    }

    fn space(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.at += 1;
        }
    }

    fn fault<T>(&self, why: impl Into<String>) -> Parsed<T> {
        Err(Fault {
            at: self.at,
            why: why.into(),
        })
    }

    fn unexpected(&self, expected: &str) -> Fault {
        let why = match self.text[self.at..].chars().next() {
            None => "the file ends too early".to_owned(),
            Some(c) => format!(
                "{} is not expected here, {expected}",
                quoted(&c.to_string())
            ),
        };
        Fault { at: self.at, why }
    }

    /// The items of a map, a tuple or a list, to its closing sign. The
    /// opening one is already read. Every nesting goes through here.
    fn items<T>(&mut self, close: &str, item: fn(&mut Self) -> Parsed<T>) -> Parsed<Vec<T>> {
        if self.depth == MAX_DEPTH {
            return self.fault(format!("it is nested deeper than {MAX_DEPTH} levels"));
        }
        self.depth += 1;
        let mut items = Vec::new();
        loop {
            self.space();
            if self.take(close) {
                break;
            }
            items.push(item(self)?);
            self.space();
            if !self.take(",") && self.peek() != close.bytes().next() {
                return Err(self.unexpected(&format!("only `,` or `{close}`")));
            }
        }
        self.depth -= 1;
        Ok(items)
    }

    /// `"key": value` or `"key" => value` of a map.
    fn entry(&mut self) -> Parsed<(String, Value)> {
        if !self.take("\"") {
            return Err(self.unexpected("only a name in quotes"));
        }
        let key = self.string()?;
        if !self.colon() {
            self.space();
            if !self.take("=>") {
                return Err(self.unexpected("only `:` and a space, or `=>`"));
            }
        }
        self.space();
        Ok((key, self.value()?))
    }

    /// The `:` that ends a key. As in Elixir, white space follows it.
    fn colon(&mut self) -> bool {
        let found = matches!(
            self.text.as_bytes()[self.at..],
            [b':', b' ' | b'\t' | b'\r' | b'\n', ..]
        );
        if found {
            self.at += 1;
        }
        found
    }

    /// A value of a list, or `key: value`.
    fn list_item(&mut self) -> Parsed<Value> {
        let start = self.at;
        let key = if self.take("\"") {
            Some(self.string()?)
        } else {
            self.word().map(str::to_owned)
        };
        if let Some(key) = key
            && self.colon()
        {
            self.space();
            return Ok(Value::Tuple(vec![Value::Atom(key), self.value()?]));
        }
        self.at = start;
        self.value()
    }

    fn value(&mut self) -> Parsed<Value> {
        if self.take("%{") {
            self.items("}", Self::entry)?;
            return Ok(Value::Map);
        }
        if self.take("{") {
            return Ok(Value::Tuple(self.items("}", Self::value)?));
        }
        if self.take("[") {
            return Ok(Value::List(self.items("]", Self::list_item)?));
        }
        if self.take("\"") {
            return Ok(Value::Text(self.string()?));
        }
        if self.take(":") {
            if self.take("\"") {
                return Ok(Value::Atom(self.string()?));
            }
            return match self.word() {
                Some(word) => Ok(Value::Atom(word.to_owned())),
                None => Err(self.unexpected("only the name of an atom")),
            };
        }
        let start = self.at;
        if let Some(word) = self.word() {
            if matches!(word, "true" | "false" | "nil") {
                return Ok(Value::Atom(word.to_owned()));
            }
            self.at = start;
            return self.fault(format!("{} is code, not data", quoted(word)));
        }
        self.take("-");
        let digits = self.at;
        while self.peek().is_some_and(|b| b.is_ascii_digit()) {
            self.at += 1;
        }
        if self.at > digits {
            return Ok(Value::Integer);
        }
        Err(self.unexpected("only a string, an atom, a number, a list, a tuple or a map"))
    }

    /// A name without quotes, such as `hexpm`, `valid?` or `true`.
    fn word(&mut self) -> Option<&'a str> {
        let start = self.at;
        if !self
            .peek()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        {
            return None;
        }
        while self
            .peek()
            .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'@')
        {
            self.at += 1;
        }
        if matches!(self.peek(), Some(b'?' | b'!')) {
            self.at += 1;
        }
        Some(&self.text[start..self.at])
    }

    /// The rest of a string whose opening quote is read.
    fn string(&mut self) -> Parsed<String> {
        let mut out = String::new();
        loop {
            let rest = &self.text[self.at..];
            let Some(plain) = rest.find(['"', '\\', '#']) else {
                self.at = self.text.len();
                return self.fault("the file ends too early, inside a string");
            };
            out.push_str(&rest[..plain]);
            self.at += plain;
            if self.take("\"") {
                return Ok(out);
            }
            let (written, meant) = match rest.as_bytes()[plain..] {
                [b'\\', b'"', ..] => (2, '"'),
                [b'\\', b'\\', ..] => (2, '\\'),
                [b'\\', b'n', ..] => (2, '\n'),
                [b'\\', b't', ..] => (2, '\t'),
                [b'\\', ..] => {
                    return self.fault(
                        "a string holds an escape other than `\\\"`, `\\\\`, `\\n` and `\\t`",
                    );
                }
                [b'#', b'{', ..] => return self.fault("a string holds code, `#{...}`"),
                _ => (1, '#'),
            };
            out.push(meant);
            self.at += written;
        }
    }
}

#[cfg(test)]
mod tests;
