//! Reads the glue, the text that `wasm-bindgen` wrote between the module and
//! the page. Its table of imports is all that the module can do in the page, so
//! each import is listed with its whole body, and what the design refuses
//! (frontend design §3.5) is refused here, before any list is looked at.
//!
//! The text is cut into words and signs, without the blanks. That is enough for
//! code which a tool writes; a form that we do not know is refused.

use super::tools::sha256;
use std::collections::BTreeSet;

/// What stands before the first import and after the last one.
const TABLE: [&str; 3] = [
    "function __wbg_get_imports() {",
    "    const import0 = {",
    "        __proto__: null,",
];
const TABLE_END: [&str; 6] = [
    "    };",
    "    return {",
    "        __proto__: null,",
    "        \"./app_bg.js\": import0,",
    "    };",
    "}",
];

/// The module that the imports are of, as the module itself names it.
pub const MODULE: &str = "./app_bg.js";

/// Words that no glue of ours has, wherever they stand.
const WORDS: &[(&str, &str)] = &[
    ("Reflect", "Reflect"),
    ("defineProperty", "a property made by name"),
    ("defineProperties", "a property made by name"),
    ("setPrototypeOf", "a property made by name"),
    ("eval", "eval"),
    ("postMessage", "postMessage"),
    ("Worker", "Worker"),
    ("SharedWorker", "Worker"),
    ("serviceWorker", "Worker"),
    ("importScripts", "importScripts"),
    ("setAttributeNS", "setAttributeNS"),
    ("setAttributeNodeNS", "setAttributeNS"),
    // Markup from strings under names without `HTML`.
    ("createContextualFragment", "markup from a string"),
    ("parseFromString", "markup from a string"),
];

/// Of each of these one import: the getter that one file of ours uses.
const ONE_EACH: [&str; 2] = ["localStorage", "sessionStorage"];

/// The one line of the glue's own code that looks like a call of `Function`: it
/// writes the name of a function for a message.
const NAME_OF_A_FUNCTION: &str = "            ? `Function(${val.name})`";

#[derive(Debug, PartialEq, Eq)]
pub struct Import {
    /// As the module asks for it.
    pub name: String,
    /// The line of the list: the name and the whole body, without the hashes
    /// and numbers that change from build to build.
    pub line: String,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Glue {
    pub imports: Vec<Import>,
    /// The SHA-256 of everything beside the table of imports, without the hashes
    /// and the documentation.
    pub rest: String,
    pub exports: Vec<String>,
    pub classes: Vec<String>,
    /// The module's own exports that the glue uses.
    pub uses: BTreeSet<String>,
}

/// Reads a glue. The problems are what cannot be read and what is refused
/// whatever `glue-allow.txt` says.
pub fn glue(text: &str) -> Result<Glue, Vec<String>> {
    let lines: Vec<&str> = text.lines().collect();
    let (table, outside) = split(&lines).map_err(|e| vec![e])?;
    let mut problems = Vec::new();
    let entries = entries(table).map_err(|e| vec![e])?;

    let mut imports: Vec<Import> = Vec::new();
    let mut storages = Vec::new();
    for entry in &entries {
        let stem = stem(entry.name);
        let code = entry.lines.join("\n");
        let tokens = tokens(&code);
        for why in refused(&tokens) {
            problems.push(format!("refused: import {stem} ({why})"));
        }
        if code.contains("/*") || code.contains('`') {
            problems.push(format!("refused: import {stem} (a comment or a template)"));
        }
        if code.contains('\\') {
            problems.push(format!("refused: import {stem} (a spelling with `\\`)"));
        }
        // `x[name]`, and `x?.[name]`.
        if tokens.windows(3).any(|t| {
            t[2] == "[" && (is_value(t[1]) || (t[1] == "." && t[0] == "?")) && t[1] != "return"
        }) {
            problems.push(format!(
                "refused: import {stem} (a property by a name given at run time)"
            ));
        }
        for storage in ONE_EACH {
            if tokens.contains(&storage) {
                storages.push(storage);
            }
        }
        if imports.iter().any(|other| other.name == entry.name) {
            problems.push(format!("cannot read the imports: {} twice", entry.name));
        }
        imports.push(Import {
            name: entry.name.to_owned(),
            line: entry.line(),
        });
    }
    for storage in ONE_EACH {
        let count = storages.iter().filter(|s| **s == storage).count();
        if count > 1 {
            problems.push(format!("refused: {count} imports of {storage}"));
        }
    }

    if text.contains(['\r', '\u{2028}', '\u{2029}']) {
        problems.push("the glue has an end of a line that is not `\\n`".to_owned());
    }
    let whole = without_docs(&outside).map_err(|e| vec![e])?;
    let rest = sha256(without_hashes(&whole.join("\n")).as_bytes());
    let code: Vec<&str> = whole
        .into_iter()
        .filter(|line| !line.trim_start().starts_with("//") && *line != NAME_OF_A_FUNCTION)
        .collect();
    let code = code.join("\n");
    let tokens = tokens(&code);
    for why in refused(&tokens) {
        problems.push(format!("refused beside the imports: {why}"));
    }
    for storage in ONE_EACH.into_iter().filter(|s| tokens.contains(s)) {
        problems.push(format!("refused beside the imports: {storage}"));
    }
    if code.contains("\\u") || code.contains("\\x") {
        problems.push("refused beside the imports: a spelling with `\\`".to_owned());
    }
    for pair in tokens.windows(2) {
        let (word, next) = (pair[0], pair[1]);
        let argument = |w: &str| {
            w.strip_prefix("arg")
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        };
        if next == "[" && (argument(word) || word == "wasm") {
            problems.push(format!("refused beside the imports: `{word}[`"));
        }
        if word == "import" && next != "." {
            problems.push("refused beside the imports: another file".to_owned());
        }
        if word
            .strip_prefix("import")
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        {
            problems.push("cannot read the imports: there is more than one table".to_owned());
        }
    }
    let exports = exports(&code);
    for name in exports.iter().filter(|name| *name != "start") {
        problems.push(format!("refused: export {name}"));
    }
    if exports.iter().filter(|name| *name == "start").count() != 1 {
        problems.push("the glue does not give away `start` once".to_owned());
    }
    if !problems.is_empty() {
        return Err(problems);
    }
    Ok(Glue {
        imports,
        rest,
        exports,
        classes: tokens
            .windows(2)
            .filter(|t| t[0] == "class")
            .map(|t| t[1].to_owned())
            .collect(),
        uses: self::tokens(text)
            .windows(3)
            .filter(|t| t[0] == "wasm" && t[1] == ".")
            .map(|t| t[2].to_owned())
            .collect(),
    })
}

/// The glue without the imports that the module does not have. `wasm-opt` takes
/// calls out that nothing reaches, and then the glue gives more than is asked.
pub fn keep_imports(text: &str, asked: &BTreeSet<&str>) -> Result<String, String> {
    let lines: Vec<&str> = text.lines().collect();
    let (table, _) = split(&lines)?;
    let unused: BTreeSet<&str> = entries(table)?
        .iter()
        .map(|entry| entry.name)
        .filter(|name| !asked.contains(name))
        .collect();
    let mut out = String::with_capacity(text.len());
    let mut dropping = false;
    for line in lines {
        // Only an import has its name here with this depth; `entries` has seen
        // that each one ends with a line of the same depth.
        if let Some((name, _)) = line.trim_start().split_once(": function(") {
            dropping |= line.starts_with("        __wb") && unused.contains(name);
        }
        if !dropping {
            out.push_str(line);
            out.push('\n');
        } else if line.starts_with("        }") {
            dropping = false;
        }
    }
    Ok(out)
}

/// The lines of the table, and all others.
fn split<'a>(lines: &[&'a str]) -> Result<(Vec<&'a str>, Vec<&'a str>), String> {
    let at =
        |want: &[&str], from: usize| (from..lines.len()).find(|i| lines[*i..].starts_with(want));
    let problem = || "cannot read the imports: no table of them in the form we know".to_owned();
    let begin = at(&TABLE, 0).ok_or_else(problem)?;
    let first = begin + TABLE.len();
    let end = at(&TABLE_END, first).ok_or_else(problem)?;
    if end == first {
        return Err("cannot read the imports: the table is empty".to_owned());
    }
    let mut outside = lines[..begin].to_vec();
    outside.extend(&lines[end + TABLE_END.len()..]);
    Ok((lines[first..end].to_vec(), outside))
}

struct Entry<'a> {
    name: &'a str,
    /// From its first line to its last, without comments.
    lines: Vec<&'a str>,
}

impl Entry<'_> {
    fn line(&self) -> String {
        let name = stem(self.name);
        let text: Vec<&str> = self.lines.iter().map(|line| line.trim()).collect();
        let text = without_hashes(&text.join(" "));
        let (_, body) = text.split_once(": ").unwrap_or(("", &text));
        format!("{name}: {}", body.trim_end_matches(','))
    }
}

fn entries<'a>(table: Vec<&'a str>) -> Result<Vec<Entry<'a>>, String> {
    let mut entries: Vec<Entry> = Vec::new();
    let mut open = false;
    for line in table {
        let unknown = || Err(format!("cannot read the import: `{}`", line.trim()));
        if line.starts_with("            ") {
            if !open {
                return unknown();
            }
            if let (false, Some(entry)) = (line.trim_start().starts_with("//"), entries.last_mut())
            {
                entry.lines.push(line);
            }
        } else if open && (line == "        }," || line == "        }, arguments); },") {
            if let Some(entry) = entries.last_mut() {
                entry.lines.push(line);
            }
            open = false;
        } else {
            let name = line
                .strip_prefix("        ")
                .and_then(|rest| rest.split_once(": function("))
                .map(|(name, _)| name)
                .filter(|name| name.starts_with("__wb"))
                .filter(|name| name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'));
            let (false, Some(name), true) = (open, name, line.ends_with('{')) else {
                return unknown();
            };
            entries.push(Entry {
                name,
                lines: vec![line],
            });
            open = true;
        }
    }
    if open {
        return Err("cannot read the imports: the last one has no end".to_owned());
    }
    Ok(entries)
}

/// The name of an import without its hash and what `wasm-bindgen` puts first.
fn stem(name: &str) -> String {
    let name = without_hashes(name);
    name.strip_prefix("__wbg_").unwrap_or(&name).to_owned()
}

/// Without each `_` with sixteen hexadecimal digits after it.
fn without_hashes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('_') {
        let (before, from) = rest.split_at(at);
        out.push_str(before);
        let digits = from[1..]
            .bytes()
            .take_while(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            .count();
        let after = from.as_bytes().get(17);
        let ends = after.is_none_or(|b| *b == b'_' || !b.is_ascii_alphanumeric());
        if digits >= 16 && ends {
            rest = &from[17..];
        } else {
            out.push('_');
            rest = &from[1..];
        }
    }
    out + rest
}

/// These lines without the documentation that `wasm-bindgen` copies from sources.
/// A comment has one form: `/**`, lines that begin with `*`, and `*/`. Another is
/// an error, because what stands behind a comment that ended early is code.
pub fn without_docs<'a>(lines: &[&'a str]) -> Result<Vec<&'a str>, String> {
    let mut comment = false;
    let mut out = Vec::new();
    for line in lines {
        let text = line.trim();
        match (comment, text) {
            (false, "/**") => comment = true,
            (true, "*/") => comment = false,
            (true, _) if (text == "*" || text.starts_with("* ")) && !text.contains("*/") => {}
            (false, _) if !text.contains("/*") && !text.contains("*/") => out.push(*line),
            _ => {
                return Err(format!(
                    "the glue has a comment in a form that we do not know: `{text}`"
                ));
            }
        }
    }
    if comment {
        return Err("the glue has a comment without an end".to_owned());
    }
    Ok(out)
}

fn exports(code: &str) -> Vec<String> {
    let mut names = Vec::new();
    for line in code.lines() {
        let tokens = tokens(line);
        for (at, _) in tokens.iter().enumerate().filter(|(_, t)| **t == "export") {
            match &tokens[at + 1..] {
                // The one form that stays; of any other, the whole line is named.
                ["function", name, "(", ..] if at == 0 => names.push((*name).to_owned()),
                _ => names.push(line.trim().to_owned()),
            }
        }
    }
    names
}

/// Words of letters, digits, `_` and `$`, and every other sign alone.
fn tokens(text: &str) -> Vec<&str> {
    let word = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    let mut out = Vec::new();
    let mut rest = text.trim_start();
    while let Some(first) = rest.chars().next() {
        let len = match rest.find(|c| !word(c)) {
            Some(0) => first.len_utf8(),
            Some(len) => len,
            None => rest.len(),
        };
        out.push(&rest[..len]);
        rest = rest[len..].trim_start();
    }
    out
}

fn is_value(token: &str) -> bool {
    token == ")"
        || token == "]"
        || token
            .chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '$')
}

/// Why this code is refused.
fn refused(tokens: &[&str]) -> Vec<&'static str> {
    let mut found = BTreeSet::new();
    for (at, token) in tokens.iter().enumerate() {
        if let Some((_, why)) = WORDS.iter().find(|(word, _)| word == token) {
            found.insert(*why);
        }
        let member = at > 0 && tokens[at - 1] == ".";
        let called = tokens.get(at + 1) == Some(&"(");
        let made = at > 0 && tokens[at - 1] == "new";
        match *token {
            "Function" if called || made => {
                found.insert("Function as a constructor");
            }
            "constructor" if member => {
                found.insert("Function as a constructor");
            }
            "write" | "writeln" if member => {
                found.insert("write");
            }
            "open" if called => {
                found.insert("open");
            }
            name if name.contains("HTML")
                && !(name.starts_with("HTML") && name.ends_with("Element")) =>
            {
                found.insert("markup from a string");
            }
            _ => {}
        }
    }
    found.into_iter().collect()
}
