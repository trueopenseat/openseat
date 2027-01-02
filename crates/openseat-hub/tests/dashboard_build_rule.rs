//! The build rule for foreign text (design `dashboard.md` §6, decisions
//! DB-20 and DB-29 (6), C8): the dashboard's code puts text on the page only
//! through its text-only constructor (`dashboard/src/dom.ts`). This test
//! reads the TypeScript and the file the Hub serves, and fails on any call
//! that makes markup, an address, a style or an event handler from text, or
//! that leaves the places a call may be made. It needs no browser, no Node and
//! no network.
//!
//! The source is cut into tokens (comments dropped, strings, templates and
//! regular expressions each one token), so that spacing, line breaks and
//! comments between the parts of a call change nothing. The rule then
//! forbids: bare words (`eval`, `Function`, `Reflect`, `setTimeout`,
//! anything with `HTML` in it...), forms (`document.write`, `Object.assign`,
//! the assignment of `.href`, `.src`, `.action`...), computed member access by
//! a string or a template or a concatenation outside `dom.ts`, and the
//! concatenation of two literals (a name cannot be built to dodge a word).
//!
//! The two scripts of the Rust dashboard, the one that starts the module and
//! the theme's, follow the same rule. Its Rust sources are read by
//! `cargo xtask check-dashboard`.
//!
//! The rule has its own tests: a table of evasions, each of which is refused,
//! and the real sources, which pass.

use std::collections::BTreeSet;
use std::path::PathBuf;

fn dashboard_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../dashboard")
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Ident,
    Number,
    /// A string or a template, quotes included.
    Str,
    Regex,
    Punct,
}

#[derive(Clone, Debug)]
struct Tok {
    kind: Kind,
    text: String,
}

fn is_ident_start(c: char) -> bool {
    c.is_alphabetic() || c == '_' || c == '$'
}

fn is_ident_part(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// Words after which a `/` starts a regular expression, not a division.
const BEFORE_REGEX: &[&str] = &[
    "return", "typeof", "case", "in", "of", "void", "delete", "throw", "else", "do", "yield",
    "await", "new",
];

fn regex_allowed(prev: Option<&Tok>) -> bool {
    match prev {
        None => true,
        Some(t) => match t.kind {
            Kind::Ident => BEFORE_REGEX.contains(&t.text.as_str()),
            Kind::Number | Kind::Str | Kind::Regex => false,
            Kind::Punct => !matches!(t.text.as_str(), ")" | "]"),
        },
    }
}

/// The end (exclusive) of the template literal that starts at `start` (a
/// backtick), with `${ ... }` parts, which may hold strings and templates.
fn template_end(chars: &[char], start: usize) -> usize {
    let mut i = start + 1;
    while i < chars.len() {
        match chars[i] {
            '\\' => i += 2,
            '`' => return i + 1,
            '$' if chars.get(i + 1) == Some(&'{') => {
                i += 2;
                let mut depth = 1;
                while i < chars.len() && depth > 0 {
                    match chars[i] {
                        '{' => depth += 1,
                        '}' => depth -= 1,
                        '"' | '\'' => i = quoted_end(chars, i) - 1,
                        '`' => i = template_end(chars, i) - 1,
                        _ => {}
                    }
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
    chars.len()
}

/// The end (exclusive) of the string that starts at `start` with a quote. A
/// line break ends it (a string cannot span lines without a backslash).
fn quoted_end(chars: &[char], start: usize) -> usize {
    let quote = chars[start];
    let mut i = start + 1;
    while i < chars.len() {
        match chars[i] {
            '\\' => i += 2,
            c if c == quote => return i + 1,
            '\n' => return i,
            _ => i += 1,
        }
    }
    chars.len()
}

fn regex_end(chars: &[char], start: usize) -> usize {
    let mut i = start + 1;
    let mut class = false;
    while i < chars.len() {
        match chars[i] {
            '\\' => i += 1,
            '[' => class = true,
            ']' => class = false,
            '/' if !class => {
                i += 1;
                while i < chars.len() && is_ident_part(chars[i]) {
                    i += 1;
                }
                return i;
            }
            '\n' => return i,
            _ => {}
        }
        i += 1;
    }
    chars.len()
}

/// The tokens of a source, without comments and white space.
fn lex(source: &str) -> Vec<Tok> {
    let chars: Vec<char> = source.chars().collect();
    let mut out: Vec<Tok> = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let start = i;
        let kind = if c.is_whitespace() {
            i += 1;
            continue;
        } else if c == '/' && chars.get(i + 1) == Some(&'/') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        } else if c == '/' && chars.get(i + 1) == Some(&'*') {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i += 2;
            continue;
        } else if is_ident_start(c) {
            while i < chars.len() && is_ident_part(chars[i]) {
                i += 1;
            }
            Kind::Ident
        } else if c.is_ascii_digit() {
            while i < chars.len() && (is_ident_part(chars[i]) || chars[i] == '.') {
                i += 1;
            }
            Kind::Number
        } else if c == '"' || c == '\'' {
            i = quoted_end(&chars, i);
            Kind::Str
        } else if c == '`' {
            i = template_end(&chars, i);
            Kind::Str
        } else if c == '/' && regex_allowed(out.last()) {
            i = regex_end(&chars, i);
            Kind::Regex
        } else {
            i += 1;
            Kind::Punct
        };
        let end = i.min(chars.len());
        out.push(Tok {
            kind,
            text: chars[start..end].iter().collect(),
        });
    }
    out
}

/// The code with its tokens one space apart: no comment, no run of white
/// space, whatever the source had between its parts.
fn code_of(source: &str) -> String {
    lex(source)
        .iter()
        .map(|t| t.text.as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The code with no white space between tokens at all, for the forms
/// (`document.write`, `createElement(`) that must be found however they are
/// spaced.
fn squashed(tokens: &[Tok]) -> String {
    tokens.iter().map(|t| t.text.as_str()).collect()
}

/// Words that may not appear anywhere in the dashboard, as code or inside a
/// string: each a way to make markup, code, an address or a handler from
/// text, or to reach one by another name.
const WORDS: &[&str] = &[
    "eval",
    "Function",
    "Reflect",
    "constructor",
    "__proto__",
    "defineProperty",
    "defineProperties",
    "setPrototypeOf",
    "setAttributeNS",
    "setAttributeNode",
    "setAttributeNodeNS",
    "createAttribute",
    "insertAdjacentElement",
    "insertAdjacentText",
    "createContextualFragment",
    "DOMParser",
    "srcdoc",
    "setTimeout",
    "setInterval",
    "setImmediate",
    "importScripts",
    "Worker",
    "SharedWorker",
    "serviceWorker",
    "XMLHttpRequest",
    "WebSocket",
    "EventSource",
    "sendBeacon",
    "localStorage",
    "postMessage",
    "cssText",
    "adoptedStyleSheets",
    "formAction",
];

/// A word with `HTML` in it is a way to make markup (`innerHTML`,
/// `outerHTML`, `insertAdjacentHTML`, `setHTMLUnsafe`, `createHTMLDocument`),
/// except the names of the types of elements.
const HTML_TYPES: &[&str] = &["HTMLElement", "HTMLInputElement", "HTMLButtonElement"];

/// Forms that may not appear, whatever the spacing between their parts (the
/// code is compared with no white space; it is lower case for these).
const FORMS: &[&str] = &[
    "document.write",
    "object.assign",
    "document.cookie",
    "document.domain",
    "window.open",
    "import(",
    ".style",
    "javascript:",
    "<script",
    "<iframe",
    "location.href",
    "location.replace",
    "location.host",
];

/// Names that may not be assigned to as a member (`x.href = ...`, `x.src +=
/// ...`), anywhere: an address or a document is set by the constructor, which
/// checks it. `location` may not be assigned to at all.
const ASSIGNED: &[&str] = &[
    "href",
    "src",
    "action",
    "formAction",
    "srcdoc",
    "srcset",
    "host",
    "location",
];

/// What only one file may do (compared with no white space).
const ONLY_IN: &[(&str, &[&str])] = &[
    (
        "dom.ts",
        &[
            "createElement(",
            "createElementNS(",
            "setAttribute(",
            "createTextNode(",
            "appendChild(",
            "replaceChildren(",
            "addEventListener(",
        ],
    ),
    ("api.ts", &["fetch("]),
    (
        "session.ts",
        &[
            "location.assign(",
            "sessionStorage",
            "history.replaceState(",
            "location.hash",
            "location.pathname",
        ],
    ),
];

/// The words of a token: a name, or the names inside a string.
fn words_of(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !is_ident_part(c))
        .filter(|w| !w.is_empty())
}

/// Whether an assignment operator (`=`, `+=`, `||=`, `??=`...) starts at
/// `i`, and not a comparison (`==`) or an arrow (`=>`).
fn assignment_at(tokens: &[Tok], i: usize) -> bool {
    let mut j = i;
    let mut ops = 0;
    while let Some(t) = tokens.get(j) {
        if t.kind == Kind::Punct
            && matches!(
                t.text.as_str(),
                "+" | "-" | "*" | "/" | "%" | "|" | "&" | "^" | "?" | "<" | ">"
            )
        {
            j += 1;
            ops += 1;
            if ops > 3 {
                return false;
            }
        } else {
            break;
        }
    }
    match (tokens.get(j), tokens.get(j + 1)) {
        (Some(eq), next) if eq.kind == Kind::Punct && eq.text == "=" => {
            !matches!(next, Some(n) if n.kind == Kind::Punct && (n.text == "=" || n.text == ">"))
        }
        _ => false,
    }
}

/// `onclick`, `onerror`: `on` and at least one lower case letter.
fn is_handler_name(name: &str) -> bool {
    name.len() > 2 && name.starts_with("on") && name[2..].chars().all(|c| c.is_ascii_lowercase())
}

/// A handler set by name: `x.onclick = ...`, or `onclick="..."` in text.
fn sets_a_handler(tokens: &[Tok]) -> bool {
    for (i, t) in tokens.iter().enumerate() {
        match t.kind {
            Kind::Ident => {
                if is_handler_name(&t.text) && assignment_at(tokens, i + 1) {
                    return true;
                }
            }
            Kind::Str => {
                let inner = t.text.trim_matches(['\'', '"', '`']);
                let words: Vec<&str> = inner.split_whitespace().collect();
                for (k, w) in words.iter().enumerate() {
                    let name_end = w.find(|c: char| !c.is_ascii_lowercase()).unwrap_or(w.len());
                    let (name, rest) = w.split_at(name_end);
                    let equals = rest.starts_with('=')
                        || (rest.is_empty()
                            && words.get(k + 1).is_some_and(|n| n.starts_with('=')));
                    if is_handler_name(name) && equals {
                        return true;
                    }
                }
            }
            _ => {}
        }
    }
    false
}

/// Computed member access by a string, a template or a concatenation:
/// `x["a"]`, `x["in" + "ner"]`, `x[`a${b}`]`, `x?.["a"]`. An index that
/// holds no string (`a[i + 1]`) is an array's; a `[` after an operator or a
/// keyword is an array literal.
fn computed_access(tokens: &[Tok]) -> bool {
    for (i, t) in tokens.iter().enumerate() {
        if t.kind != Kind::Punct || t.text != "[" || i == 0 {
            continue;
        }
        let prev = &tokens[i - 1];
        let indexing = match prev.kind {
            Kind::Ident => !BEFORE_REGEX.contains(&prev.text.as_str()),
            Kind::Str | Kind::Number | Kind::Regex => true,
            Kind::Punct => matches!(prev.text.as_str(), ")" | "]" | "."),
        };
        if !indexing {
            continue;
        }
        let mut depth = 0;
        for inner in &tokens[i..] {
            if inner.kind == Kind::Punct {
                match inner.text.as_str() {
                    "[" | "(" | "{" => depth += 1,
                    "]" | ")" | "}" => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    _ => {}
                }
            } else if inner.kind == Kind::Str {
                return true;
            }
        }
    }
    false
}

/// Two literals joined by `+`: a name built to dodge a word.
fn joins_literals(tokens: &[Tok]) -> bool {
    tokens.windows(3).any(|w| {
        w[0].kind == Kind::Str
            && w[1].kind == Kind::Punct
            && w[1].text == "+"
            && w[2].kind == Kind::Str
    })
}

/// What no file may hold, whichever it is (the served file included).
fn common_violations(file: &str, tokens: &[Tok]) -> Vec<String> {
    let mut found = Vec::new();
    let mut seen = BTreeSet::new();
    for t in tokens {
        if t.kind == Kind::Number || t.kind == Kind::Punct {
            continue;
        }
        for word in words_of(&t.text) {
            // The one place that makes SVG is dom.ts (`icon`), from fixed path
            // data; the served file holds that code and no other.
            let svg = word == "createElementNS" && (file == "dom.ts" || file == "app.js");
            let bad = !svg
                && (WORDS.contains(&word)
                    || word == "createElementNS"
                    || (word.contains("HTML") && !HTML_TYPES.contains(&word)));
            if bad && seen.insert(word.to_owned()) {
                found.push(format!("{file}: the word `{word}`"));
            }
        }
    }
    let flat = squashed(tokens).to_lowercase();
    for form in FORMS {
        if flat.contains(form) {
            found.push(format!("{file}: `{form}`"));
        }
    }
    for (i, t) in tokens.iter().enumerate() {
        if t.kind != Kind::Ident || !ASSIGNED.contains(&t.text.as_str()) {
            continue;
        }
        let member = i > 0 && tokens[i - 1].kind == Kind::Punct && tokens[i - 1].text == ".";
        if (member || t.text == "location") && assignment_at(tokens, i + 1) {
            found.push(format!("{file}: `{}` is assigned to", t.text));
        }
    }
    if sets_a_handler(tokens) {
        found.push(format!("{file}: an event handler set by name"));
    }
    found
}

/// What no file but the constructor may hold.
fn member_violations(file: &str, tokens: &[Tok]) -> Vec<String> {
    let mut found = Vec::new();
    if computed_access(tokens) {
        found.push(format!("{file}: computed member access by a string"));
    }
    if joins_literals(tokens) {
        found.push(format!("{file}: two literals joined by `+`"));
    }
    found
}

fn violations(file: &str, source: &str) -> Vec<String> {
    let tokens = lex(source);
    let mut found = common_violations(file, &tokens);
    if file != "dom.ts" {
        found.extend(member_violations(file, &tokens));
    }
    let flat = squashed(&tokens);
    for (only, words) in ONLY_IN {
        if file != *only {
            for word in *words {
                if flat.contains(word) {
                    found.push(format!("{file}: `{word}` is for {only} alone"));
                }
            }
        }
    }
    found
}

fn sources() -> Vec<(String, String)> {
    let dir = dashboard_dir().join("src");
    let mut out = Vec::new();
    for entry in std::fs::read_dir(&dir).expect("dashboard/src") {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "ts") {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            out.push((name, std::fs::read_to_string(&path).unwrap()));
        }
    }
    out.sort();
    assert!(
        out.len() >= 6,
        "{:?}",
        out.iter().map(|o| &o.0).collect::<Vec<_>>()
    );
    out
}

/// The names in a `const NAME = [ ... ] as const;` list of `dom.ts`.
fn list_of(dom: &str, name: &str) -> BTreeSet<String> {
    let code = code_of(dom);
    let start = code
        .find(&format!("const {name} = ["))
        .unwrap_or_else(|| panic!("dom.ts has no {name}"));
    let rest = &code[start..];
    let end = rest.find("] as const").expect("the list ends");
    rest[..end]
        .split('"')
        .skip(1)
        .step_by(2)
        .map(str::to_owned)
        .collect()
}

#[test]
fn no_file_of_the_dashboard_makes_markup_or_acts_on_text() {
    let mut all = Vec::new();
    for (name, text) in sources() {
        all.extend(violations(&name, &text));
    }
    assert!(
        all.is_empty(),
        "the build rule is broken:\n{}",
        all.join("\n")
    );
}

#[test]
fn the_file_the_hub_serves_has_the_same_clean_code_and_one_constructor() {
    let built =
        std::fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("dashboard/app.js"))
            .unwrap();
    // The served file is every source in one: the rules that do not depend on
    // the file apply to it whole.
    let tokens = lex(&built);
    let mut found = common_violations("app.js", &tokens);
    found.extend(member_violations("app.js", &tokens));
    assert!(found.is_empty(), "{}", found.join("\n"));
    // The calls that make nodes are the ones of dom.ts, no more.
    let dom = sources().into_iter().find(|s| s.0 == "dom.ts").unwrap().1;
    let (code, dom_code) = (squashed(&tokens), squashed(&lex(&dom)));
    for call in [
        "createElement(",
        "createElementNS(",
        "setAttribute(",
        "createTextNode(",
    ] {
        assert_eq!(
            code.matches(call).count(),
            dom_code.matches(call).count(),
            "{call}"
        );
    }
}

#[test]
fn the_constructor_has_a_fixed_list_of_tags_and_attributes() {
    let dom = sources().into_iter().find(|s| s.0 == "dom.ts").unwrap().1;
    let tags = list_of(&dom, "TAGS");
    for never in [
        "script", "style", "iframe", "frame", "object", "embed", "form", "img", "svg", "math",
        "link", "meta", "base", "template", "audio", "video", "source", "textarea", "select",
    ] {
        assert!(!tags.contains(never), "the tag {never} is on the list");
    }
    assert!(
        tags.contains("a") && tags.contains("div") && tags.len() < 40,
        "{tags:?}"
    );
    let attributes = list_of(&dom, "ATTRIBUTES");
    let allowed: BTreeSet<&str> = [
        "aria-busy",
        "aria-current",
        "aria-describedby",
        "aria-hidden",
        "aria-invalid",
        "aria-label",
        "aria-live",
        "aria-selected",
        "checked",
        "class",
        "disabled",
        "hidden",
        "href",
        "id",
        "name",
        "open",
        "placeholder",
        "readonly",
        "rel",
        "role",
        "scope",
        "tabindex",
        "title",
        "type",
        "value",
        "data-state",
        "data-name",
        "autocomplete",
        "data-1p-ignore",
        "data-lpignore",
    ]
    .into_iter()
    .collect();
    for name in &attributes {
        assert!(
            allowed.contains(name.as_str()),
            "the attribute {name} is not allowed"
        );
        assert!(
            !name.starts_with("on")
                && !matches!(
                    name.as_str(),
                    "style" | "src" | "srcdoc" | "action" | "formaction"
                )
        );
    }
    // A link is made through the check of its address, and only there.
    assert!(squashed(&lex(&dom)).contains("checkedHref(value)"));
}

/// The icons (FE-38) are the one place that makes SVG: the shapes and the
/// attributes are fixed lists, the namespace is written once, in `dom.ts`, and
/// an icon is chosen by a name from a table of drawings, never by text.
#[test]
fn the_icons_are_drawn_from_fixed_shapes() {
    let dom = sources().into_iter().find(|s| s.0 == "dom.ts").unwrap().1;
    let shapes: BTreeSet<String> = ["circle", "path", "rect"].map(String::from).into();
    assert_eq!(list_of(&dom, "SVG_SHAPES"), shapes);
    let attributes: BTreeSet<String> = ["cx", "cy", "d", "height", "r", "rx", "width", "x", "y"]
        .map(String::from)
        .into();
    assert_eq!(list_of(&dom, "SVG_ATTRIBUTES"), attributes);
    let flat = squashed(&lex(&dom));
    assert!(flat.contains("document.createElementNS(SVG_NAMESPACE,\"svg\")"));
    assert!(flat.contains("document.createElementNS(SVG_NAMESPACE,shape)"));
    assert!(flat.contains("drawing:[SvgShape,SvgAttrs][]=ICONS[name]"));
    for (name, text) in sources() {
        let n = text.matches("http://www.w3.org/2000/svg").count();
        assert_eq!(n, usize::from(name == "dom.ts"), "{name}");
    }
    // `icon` sets two attributes on the svg and no more, and the drawings are
    // literals: no call, no sum, no template.
    let body = flat
        .split("functionicon(")
        .nth(1)
        .and_then(|rest| rest.split("returnsvg;").next())
        .expect("the icon function");
    assert_eq!(body.matches("svg.setAttribute(").count(), 2, "{body}");
    assert!(body.contains("svg.setAttribute(\"viewBox\",\"0 0 24 24\")"));
    assert!(body.contains("svg.setAttribute(\"aria-hidden\",\"true\")"));
    let table = flat
        .split("constICONS={")
        .nth(1)
        .and_then(|rest| rest.split("}satisfies").next())
        .expect("the table of icons");
    for bad in ["(", ")", "+", "`", "=>"] {
        assert!(!table.contains(bad), "the table of icons holds `{bad}`");
    }
}

/// `aria-hidden` is for a tile or an avatar: a span, and `"true"`. Every
/// spelling of the name is counted in the raw text, so a single-quoted key or a
/// computed one is one more than the uses checked here and fails.
#[test]
fn aria_hidden_is_true_and_on_a_span_only() {
    for (name, text) in sources() {
        let flat = squashed(&lex(&text));
        let mut checked = 0;
        let mut from = 0;
        while let Some(at) = flat[from..].find("\"aria-hidden\":") {
            let at = from + at;
            from = at + 1;
            let before = &flat[..at];
            let start = before.rfind("h(").expect("a call of h");
            assert!(
                before[start..].starts_with("h(\"span\",{") && !before[start..].contains('}'),
                "{name}: aria-hidden on something that is not a span"
            );
            assert!(
                flat[at..].starts_with("\"aria-hidden\":\"true\""),
                "{name}: aria-hidden is not true"
            );
            checked += 1;
        }
        // In dom.ts (and the file built from it) the name is also in the list of
        // attributes and in the one call that sets it on the svg.
        let allowed = if name == "dom.ts" || name == "app.js" {
            2
        } else {
            0
        };
        let all = text.matches("aria-hidden").count();
        assert_eq!(
            all,
            checked + allowed,
            "{name}: aria-hidden is spelled some other way"
        );
    }
}

/// Ways to make markup, code, an address or a handler from text, written to
/// get past a list of words. Each is refused, in a file that has no leave to
/// make nodes.
const EVASIONS: &[&str] = &[
    // The first seven of the review.
    r#"el["inner"+"HTML"]=x"#,
    r#"Reflect.set(el,"innerHTML",x)"#,
    r#"el.setAttributeNS(null,"href",x)"#,
    r#"Object.assign(el,{onclick:f})"#,
    r#"(0,eval)(x)"#,
    r#"setTimeout (s)"#,
    r#"a.href  = x"#,
    // The plain forms.
    "el.innerHTML = text;",
    "el.outerHTML = x",
    "el.insertAdjacentHTML('beforeend', x)",
    "el.insertAdjacentHTML\n  ('beforeend', x)",
    "el . innerHTML = x",
    "document.write(x)",
    "document\n  .write(x)",
    "document . writeln(x)",
    "range.createContextualFragment(x)",
    "iframe.srcdoc = x",
    "eval(x)",
    "eval (x)",
    "new Function('return 1')",
    "new (Function)('return 1')",
    "setTimeout('x()', 1)",
    "globalThis.setInterval ('x()', 1)",
    "a.href = text",
    "a.href\n=\ntext",
    "a.href += text",
    "a.href ||= text",
    "img.src = text",
    "img.src  =  text",
    "form.action = text",
    "btn.formAction = text",
    "el.style.color = 'red'",
    "el . style . color = 'red'",
    "el.onclick = f",
    "el.onclick  =  f",
    "el.onerror\n= f",
    "const s = 'onerror = x'",
    "const s = '<img onerror=x>'; const t = 'onload=\"x()\"'",
    "el.setAttribute('href', x)",
    "el.setAttribute ('href', x)",
    "el.setAttributeNode(a)",
    "document.createAttribute('onclick')",
    "document.createElement('div')",
    "document . createElement ('div')",
    "parent.appendChild(n)",
    "window.location.assign(x)",
    "window.location . assign (x)",
    "location = x",
    "window.location = x",
    "location.href = x",
    "fetch(x)",
    "fetch (x)",
    "window.sessionStorage.getItem(x)",
    "localStorage.setItem(a, b)",
    "document.cookie = x",
    "window.open(x)",
    "const u = 'javascript:alert(1)'",
    "const u = 'JavaScript:alert(1)'",
    "new Worker(x)",
    "import('x')",
    "import ('x')",
    "new WebSocket(x)",
    "const t = '<script>'",
    // Words built from parts, or reached by name.
    r#"el["innerHTML"] = x"#,
    r#"el['innerHTML'] = x"#,
    r#"el[`innerHTML`] = x"#,
    r#"el[`inner${"HTML"}`] = x"#,
    r#"el["inner" + k] = x"#,
    r#"el[k + "HTML"] = x"#,
    r#"el?.["onclick"] = f"#,
    r#"window["ev"+"al"](x)"#,
    r#"window["location"] = x"#,
    r#"el[("inner" + "HTML")] = x"#,
    r#"const k = "innerHT" + "ML"; el[k] = x"#,
    r#"const k = `innerHT` + `ML`; el[k] = x"#,
    r#"Object.defineProperty(el, "innerHTML", { set: f })"#,
    r#"Object.defineProperty(el, "on" + "click", { value: f })"#,
    r#"Object . assign (el, { onclick: f })"#,
    r#"(() => {}).constructor("alert(1)")()"#,
    r#"x.__proto__.y = 1"#,
    r#"Reflect . apply(f, null, [])"#,
    r#"new DOMParser().parseFromString(x, "text/html")"#,
    r#"document.implementation.createHTMLDocument(x)"#,
    r#"el.setHTMLUnsafe(x)"#,
    r#"el.setHTML(x)"#,
    r#"const HTML = 1"#,
    r#"navigator.sendBeacon(u, d)"#,
    r#"new XMLHttpRequest()"#,
    "el.onclick=f",
    "el.onclick   = f",
];

/// What the real sources hold, written the ways the rule must not refuse.
const FINE: &[&str] = &[
    "const row = rows[i + 1]; const c = counts.get(key) ?? 0; chars[0]",
    "const TABS: [string, string][] = [[\"status\", \"Status\"], [\"logs\", \"Logs\"]];",
    "function f() { return [\"a\", \"b\"]; }",
    "const x = [\"a\"].map((s) => s); for (const [a, b] of [[\"x\", \"y\"]]) { f(a, b); }",
    "if (a.href == b || a.href === c || a.href != d) { f(); }",
    "const f = (x) => x; el.hidden = true; el.value = x; a.hash = y",
    "const m: { [code: number]: string } = {}; const n = m[code];",
    "x = a / b / c; const r = s.replace(/\\//g, '_').replace(/['\"]/g, '');",
    "const html = 'a'; const t = el instanceof HTMLElement; const i = el as HTMLInputElement;",
    "// el.innerHTML = x\n/* eval(x) */ const ok = 1;",
    "const label = \"Sign out at the Hub\"; const words = \"on click\";",
    "const on = 1; a == b; f => g; c.online",
    "el.textContent = `line ${n}`; const u = `${a}/${b}`;",
];

#[test]
fn each_evasion_is_refused() {
    for source in EVASIONS {
        assert!(
            !violations("a.ts", source).is_empty(),
            "not refused: {source}"
        );
    }
    // The same forms are refused in each file that has leave for some calls,
    // as far as the form is not that file's own.
    for source in [
        r#"el["inner"+"HTML"]=x"#,
        "Reflect.set(el,'innerHTML',x)",
        "(0,eval)(x)",
        "setTimeout (s)",
        "a.href  = x",
        "Object.assign(el,{onclick:f})",
    ] {
        for file in ["api.ts", "session.ts", "screens.ts", "main.ts", "text.ts"] {
            assert!(!violations(file, source).is_empty(), "{file}: {source}");
        }
    }
    // The served file is judged by the same words.
    for source in EVASIONS.iter().take(7) {
        let tokens = lex(source);
        let mut found = common_violations("app.js", &tokens);
        found.extend(member_violations("app.js", &tokens));
        assert!(!found.is_empty(), "app.js: not refused: {source}");
    }
}

/// Whether the theme's script does the one thing it may: it reads the choice
/// that is kept, sets it as an attribute, and says that scripts run.
fn theme_script_problems(source: &str) -> Vec<String> {
    let mut found = violations("theme-init.js", source);
    let code = squashed(&lex(source));
    for (may, call, word) in [
        (
            "theme-init.js: the word `localStorage`",
            "localStorage.getItem(\"os-theme\")",
            "localStorage",
        ),
        (
            "theme-init.js: `setAttribute(` is for dom.ts alone",
            "root.setAttribute(\"data-theme\",t)",
            "setAttribute",
        ),
    ] {
        if code.matches(word).count() == 1 && code.contains(call) {
            found.retain(|problem| problem != may);
        }
    }
    found
}

#[test]
fn the_start_and_the_themes_script_follow_the_rule() {
    use sha2::{Digest, Sha256};
    let read = |file: &str| std::fs::read_to_string(dashboard_dir().join(file)).unwrap();
    let start = read("app/src/start.js");
    assert_eq!(violations("start.js", &start), Vec::<String>::new());
    let theme = read("static/theme-init.js");
    assert_eq!(theme_script_problems(&theme), Vec::<String>::new());
    assert!(lex(&start).len() > 50 && lex(&theme).len() > 50);

    // What is allowed in the theme's script is allowed there alone, and once.
    assert_eq!(violations("start.js", &theme).len(), 2);
    for more in [
        "localStorage.getItem(\"other\");",
        "localStorage.setItem(\"os-theme\", \"x\");",
        "document.body.setAttribute(\"title\", t);",
        "document.body.innerHTML = t;",
    ] {
        assert!(
            !theme_script_problems(&format!("{theme}{more}")).is_empty(),
            "{more}"
        );
    }
    let other = theme.replace("os-theme", "token");
    assert!(!theme_script_problems(&other).is_empty());

    let sum = Sha256::digest(theme.as_bytes());
    let sum: String = sum.iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(
        theme_record()["sha256"]["theme-init.js"].as_str(),
        Some(sum.as_str())
    );
}

#[test]
fn what_the_sources_hold_is_not_refused() {
    for source in FINE {
        let found = violations("a.ts", source);
        assert!(found.is_empty(), "{source}: {found:?}");
    }
    // The places a call may be made are not found.
    assert!(violations("dom.ts", "document.createElement(tag)").is_empty());
    assert!(violations("dom.ts", "el.setAttribute(name, value)").is_empty());
    assert!(violations("api.ts", "await fetch(url)").is_empty());
    assert!(violations("session.ts", "window.location.assign(x)").is_empty());
    // A word in a string is a word on the page, and in a string a comment
    // does not start.
    assert!(!violations("a.ts", "x = '/* eval(x) */'; eval(y)").is_empty());
    assert!(!violations("a.ts", "const s = \"//\"; el.innerHTML = s").is_empty());
}

#[test]
fn the_first_screen_fits_the_size_the_design_gives_it() {
    // Design §9: at most 200 KB compressed. The files as they are, without
    // compression, are counted against 274 KiB: 220 KiB (S2B-28, the design
    // lead's decision of 2026-12-22: the reworked Integrations screen, and an
    // output that is not minified), 38 KiB for the Galaxies screens, 8 KiB for
    // migrations and the cancelling of a deployment (EL5) and 8 KiB for states
    // that show their value and the Integrations screens (FE-46).
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("dashboard");
    let mut total = 0;
    for name in ["app.js", "app.css", "tokens.css", "index.html"] {
        total += std::fs::metadata(dir.join(name)).unwrap().len();
    }
    assert!(total < 274 * 1024, "{total} bytes");
}

/// The theme's record, `dashboard/static/theme.toml`.
fn theme_record() -> toml::Value {
    let text = std::fs::read_to_string(dashboard_dir().join("static/theme.toml"))
        .expect("dashboard/static/theme.toml");
    toml::Value::Table(text.parse::<toml::Table>().expect("theme.toml is TOML"))
}

#[test]
fn the_themes_tokens_are_the_release_the_record_names() {
    use sha2::{Digest, Sha256};
    let record = theme_record();
    assert_eq!(record["name"].as_str(), Some("site-theme"));
    let version = record["version"].as_str().expect("version");
    let numbers: Vec<&str> = version.split('.').collect();
    assert_eq!(numbers.len(), 3, "{version}");
    assert!(
        numbers
            .iter()
            .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())),
        "{version}"
    );
    let commit = record["commit"].as_str().expect("commit");
    assert!(
        commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit()),
        "{commit}"
    );
    let want = record["sha256"]["tokens.css"].as_str().expect("sha256");
    assert!(
        want.len() == 64 && want.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "{want}"
    );
    let source = std::fs::read(dashboard_dir().join("static/tokens.css")).unwrap();
    let hex = |bytes: &[u8]| -> String {
        Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    };
    assert_eq!(hex(&source), want, "tokens.css is not the recorded release");
    let served =
        std::fs::read(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("dashboard/tokens.css"))
            .expect("the Hub's copy of tokens.css");
    assert_eq!(source, served, "the Hub's copy differs: run the build");
}

#[test]
fn the_style_sheet_takes_every_colour_from_the_theme() {
    let css = std::fs::read_to_string(dashboard_dir().join("static/app.css")).unwrap();
    let tokens = std::fs::read_to_string(dashboard_dir().join("static/tokens.css")).unwrap();
    let bytes = css.as_bytes();
    for (i, b) in bytes.iter().enumerate() {
        if *b == b'#' {
            let run = bytes[i + 1..]
                .iter()
                .take_while(|c| c.is_ascii_hexdigit())
                .count();
            assert!(
                !(run == 3 || run == 6),
                "a colour of its own at byte {i}: {}",
                &css[i..i + 1 + run]
            );
        }
    }
    assert!(!css.contains("rgb("), "app.css holds rgb(");
    assert!(
        !css.replace("var(--", "").contains("--"),
        "app.css declares a custom property"
    );
    let mut rest = css.as_str();
    let mut used = 0;
    while let Some(at) = rest.find("var(--") {
        let name: String = rest[at + 4..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
            .collect();
        assert!(
            tokens.contains(&format!("{name}:")),
            "{name} is not declared in tokens.css"
        );
        used += 1;
        rest = &rest[at + 6..];
    }
    assert!(used > 20, "{used}");
}

/// The site's address as the README gives it, and the entry of a code in
/// the page of the documentation that explains the codes.
#[test]
fn a_codes_link_is_its_entry_in_the_troubleshooting_page() {
    use openseat_types::error::ErrorCode;
    let readme =
        std::fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../README.md"))
            .unwrap();
    let site = readme
        .split("The documentation website is at <")
        .nth(1)
        .and_then(|rest| rest.split('>').next())
        .expect("the README gives the site's address");
    assert!(
        site.starts_with("https://") && site.ends_with('/'),
        "{site}"
    );
    let text = std::fs::read_to_string(dashboard_dir().join("src/text.ts")).unwrap();
    let line = text
        .lines()
        .find(|l| l.starts_with("const TROUBLESHOOTING = \""))
        .expect("text.ts has TROUBLESHOOTING");
    let address = line.split('"').nth(1).unwrap();
    assert_eq!(address, format!("{site}dev/reference/troubleshooting/#"));

    let page = std::fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs/troubleshooting.md"),
    )
    .unwrap();
    let form = |code: &str| {
        let part = |p: &str| {
            (1..=40).contains(&p.len())
                && p.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        };
        matches!(code.split_once('.'), Some((a, b)) if part(a) && part(b))
    };
    for code in ErrorCode::ALL {
        let code = code.as_str();
        assert!(form(code), "{code} does not have the form of a code");
        // GitHub's and the site's anchor of the heading is the code without
        // its dot.
        assert!(
            page.contains(&format!("### `{code}`\n")),
            "docs/troubleshooting.md has no entry for {code}"
        );
        assert!(!code.replace('.', "").contains('.'));
    }
    // Every code a hint is for is a code of the Hub.
    let start = text.find("function hintFor(").expect("hintFor");
    let body = &text[start..];
    let body = &body[..body.find("\n}\n").expect("hintFor ends")];
    let mut named = 0;
    for part in body.split('"').skip(1).step_by(2) {
        if form(part) {
            named += 1;
            assert!(
                ErrorCode::ALL.iter().any(|c| c.as_str() == part),
                "hintFor names {part}, which is no code"
            );
        }
    }
    assert!(named >= 3, "{named}");
}

/// Whether docs/cli.md writes the command as a command: in a fenced block (a
/// line that starts with it), in a heading, or in inline code. A word of
/// ordinary text does not count.
fn in_the_reference(cli: &str, command: &str) -> bool {
    let ends = |rest: &str| {
        rest.chars()
            .next()
            .is_none_or(|c| !(c.is_alphanumeric() || c == '-'))
    };
    let mut fenced = false;
    for line in cli.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            if line.trim_start().strip_prefix(command).is_some_and(ends) {
                return true;
            }
        } else if line.starts_with('#') {
            if line.contains(&format!("`{command}")) {
                return true;
            }
        } else {
            // In inline code, with or without the program's name (a table of
            // commands leaves it out).
            let bare = command.strip_prefix("openseat ").unwrap_or(command);
            for name in [command, bare] {
                if line.contains(&format!("`{name}`")) || line.contains(&format!("`{name} ")) {
                    return true;
                }
            }
        }
    }
    false
}

/// Every command the dashboard names is a literal argument of `command(`, and
/// the command reference knows it.
#[test]
fn every_command_the_dashboard_names_is_in_the_command_reference() {
    let cli = std::fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs/cli.md"),
    )
    .unwrap();
    let mut found = 0;
    for (name, text) in sources() {
        let tokens = lex(&text);
        for (i, window) in tokens.windows(3).enumerate() {
            let [call, open, arg] = window else { continue };
            if call.kind != Kind::Ident || call.text != "command" || open.text != "(" {
                continue;
            }
            // The definition in dom.ts has a name where a call has a literal.
            if arg.kind != Kind::Str {
                assert!(name == "dom.ts", "{name}: command( takes a literal");
                continue;
            }
            let next = tokens.get(i + 3).map(|t| t.text.as_str());
            assert_eq!(next, Some(")"), "{name}: command( takes one literal");
            let literal = arg.text.trim_matches('"');
            found += 1;
            if literal.starts_with("openseat ") {
                assert!(
                    in_the_reference(&cli, literal),
                    "{name}: `{literal}` is not written as a command in docs/cli.md"
                );
            } else {
                assert!(literal.starts_with('['), "{name}: {literal}");
            }
        }
    }
    assert!(found >= 12, "{found} commands");
}

/// The first sentences of the empty lists, which the browser scripts wait for.
const EMPTY_SENTENCES: &[&str] = &[
    "You have no spaces.",
    "No instance runs.",
    "No version yet.",
    "No deployment yet.",
    "Nothing to show.",
    "No run yet.",
    "No schedule is set.",
    "The active version declares no parameters.",
    "This space has no variants.",
    "The space has no address.",
    "No rule gives a user or a group a role.",
    "No integration is connected to the space.",
    "This Hub has no integration.",
    "The space has no Git source.",
    "The space has no notification. When a run or a deployment of it ends, nobody is told.",
    "No variable is set for the launch command.",
    "The space has no secret.",
    "There are no users.",
    "There are no groups.",
    "There are no integrations.",
    "There are no backends.",
    "There are no images.",
    "There are no content types.",
    "There are no nodes.",
    "There are no events in this window.",
    "You have no API tokens.",
    "The role has no permissions.",
    "You are in no galaxy.",
    "The galaxy has no members.",
    "The galaxy has no volumes.",
];

#[test]
fn an_empty_list_is_drawn_by_the_constructor() {
    let mut given: BTreeSet<String> = BTreeSet::new();
    for (name, text) in sources() {
        let tokens = lex(&text);
        for w in tokens.windows(7) {
            let literal = |t: &Tok| t.text.trim_matches('"').to_owned();
            // `h("p", null, "<sentence>"`: a paragraph that is a sentence of a list.
            if w[0].text == "h"
                && w[1].text == "("
                && w[2].text == "\"p\""
                && w[3].text == ","
                && w[4].text == "null"
                && w[5].text == ","
                && w[6].kind == Kind::Str
            {
                let sentence = literal(&w[6]);
                assert!(
                    name == "dom.ts" || !EMPTY_SENTENCES.contains(&sentence.as_str()),
                    "{name}: `{sentence}` is a paragraph of its own: use emptyState"
                );
            }
            if w[0].text == "emptyState" && w[1].text == "(" && w[2].kind == Kind::Str {
                given.insert(literal(&w[2]));
            }
        }
    }
    // Each sentence is the first argument of one call of the constructor.
    for sentence in EMPTY_SENTENCES {
        assert!(
            given.contains(*sentence),
            "{sentence} is not given to emptyState"
        );
    }
}

/// Names that decide by a role's name what a person may do.
const BY_NAME: &[&str] = &[
    "signedInRole",
    "mayRun",
    "isOwner",
    "mayChange",
    "mayAdminister",
];

/// Whether `===` or `!==` starts at `i`.
fn compares_at(tokens: &[Tok], i: usize) -> bool {
    tokens.get(i..i + 3).is_some_and(|w| {
        matches!(w[0].text.as_str(), "=" | "!") && w[1].text == "=" && w[2].text == "="
    })
}

/// Whether the member whose last name is at `i` (`space.my_role`) stands on
/// one side of a comparison.
fn is_compared(tokens: &[Tok], i: usize) -> bool {
    let mut start = i;
    while start > 0 {
        let t = &tokens[start - 1];
        if t.kind == Kind::Ident || matches!(t.text.as_str(), "." | "?") {
            start -= 1;
        } else {
            break;
        }
    }
    compares_at(tokens, i + 1) || (start >= 3 && compares_at(tokens, start - 3))
}

/// The strings between the bracket at `open` and the one that closes it,
/// without their quotes.
fn strings_in(tokens: &[Tok], open: usize) -> Vec<&str> {
    let mut depth = 0;
    let mut out = Vec::new();
    for t in &tokens[open..] {
        match (t.kind, t.text.as_str()) {
            (Kind::Punct, "[" | "(" | "{") => depth += 1,
            (Kind::Punct, "]" | ")" | "}") => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            (Kind::Str, text) => out.push(text.trim_matches(['\'', '"', '`'])),
            _ => {}
        }
    }
    out
}

/// What a source holds that decides by the name of a role.
fn asks_by_name(file: &str, source: &str) -> BTreeSet<String> {
    let tokens = lex(source);
    let mut found = BTreeSet::new();
    for (i, t) in tokens.iter().enumerate() {
        if t.kind == Kind::Ident && BY_NAME.contains(&t.text.as_str()) {
            found.insert(format!("{file}: `{}`", t.text));
        }
        if words_of(&t.text).any(|w| w == "my_role") {
            if file != "screens.ts" {
                found.insert(format!("{file}: `my_role`"));
            } else if is_compared(&tokens, i) {
                found.insert(format!("{file}: `my_role` is compared"));
            }
        }
        if t.kind == Kind::Punct && t.text == "[" {
            let held = strings_in(&tokens, i);
            for names in [
                &["admin", "publisher", "viewer"][..],
                &["viewer", "collaborator"][..],
            ] {
                if names.iter().all(|n| held.contains(n)) {
                    found.insert(format!("{file}: a list of the roles {names:?}"));
                }
            }
        }
    }
    found
}

/// A button or a tab follows a permission and never the name of a role: a
/// custom role has a name the dashboard does not know.
#[test]
fn no_screen_asks_for_a_role_by_name() {
    for (file, source, bad) in [
        ("a.ts", "if (mayRun(space)) { f(); }", true),
        ("a.ts", "fact(space.my_role)", true),
        ("screens.ts", "fact(space.my_role)", false),
        ("screens.ts", "space.my_role = await f()", false),
        ("screens.ts", "row?.my_role ?? null", false),
        ("screens.ts", "space.my_role === \"owner\"", true),
        ("screens.ts", "\"owner\" !== space.my_role", true),
        (
            "a.ts",
            "for (const r of ['viewer', 'collaborator']) {}",
            true,
        ),
        ("a.ts", "f(['admin', 'publisher', 'viewer'])", true),
        ("a.ts", "f(['viewer'], ['collaborator'])", false),
    ] {
        assert_eq!(!asks_by_name(file, source).is_empty(), bad, "{source}");
    }
    let mut all = Vec::new();
    for (name, text) in sources() {
        if name == "permissions.ts" {
            continue;
        }
        all.extend(asks_by_name(&name, &text));
    }
    assert!(
        all.is_empty(),
        "ask may() or can() for a permission:\n{}",
        all.join("\n")
    );
}

/// A misspelt permission would hide a button for ever.
#[test]
fn every_permission_the_dashboard_names_is_in_the_catalogue() {
    use openseat_types::permissions::{CATALOGUE, Kind as PermKind};
    let of = |kind: PermKind| -> BTreeSet<&str> {
        CATALOGUE
            .iter()
            .filter(|e| e.kind == kind)
            .map(|e| e.name)
            .collect()
    };
    let (space, server) = (of(PermKind::Space), of(PermKind::Server));
    let galaxy = of(PermKind::Galaxy);
    let all = sources();
    let own = &all
        .iter()
        .find(|s| s.0 == "permissions.ts")
        .expect("dashboard/src/permissions.ts")
        .1;
    // The two types name every permission of their kind and no other.
    let tokens = lex(own);
    for (name, want) in [
        ("SpacePermission", &space),
        ("ServerPermission", &server),
        ("GalaxyPermission", &galaxy),
    ] {
        let at = tokens
            .windows(3)
            .position(|w| w[0].text == "type" && w[1].text == name && w[2].text == "=")
            .unwrap_or_else(|| panic!("permissions.ts has no type {name}"));
        let named: BTreeSet<&str> = tokens[at..]
            .iter()
            .take_while(|t| t.text != ";")
            .filter(|t| t.kind == Kind::Str)
            .map(|t| t.text.trim_matches('"'))
            .collect();
        assert_eq!(&named, want, "{name}");
    }
    // Each literal a screen asks for.
    let mut asked = 0;
    for (name, text) in &all {
        let tokens = lex(text);
        for (i, pair) in tokens.windows(2).enumerate() {
            let kind = match pair[0].text.as_str() {
                "may" => &server,
                "can" => &space,
                "within" => &galaxy,
                _ => continue,
            };
            if pair[0].kind != Kind::Ident || pair[1].text != "(" {
                continue;
            }
            for literal in strings_in(&tokens, i + 1) {
                asked += 1;
                assert!(
                    kind.contains(literal),
                    "{name}: {}() asks for `{literal}`, which is not in the catalogue",
                    pair[0].text
                );
            }
        }
    }
    assert!(asked >= 2, "{asked}");
}
