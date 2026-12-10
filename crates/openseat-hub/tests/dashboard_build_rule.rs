//! The build rule for foreign text (design `dashboard.md` §6, decision
//! DB-20, C8): the dashboard's code puts text on the page only through its
//! text-only constructor (`dashboard/src/dom.ts`). This test reads the
//! TypeScript and the file the Hub serves, and fails on any call that makes
//! markup, an address, a style or an event handler from text, or that leaves
//! the places a call may be made. It needs no browser and no Node.
//!
//! The rule has its own tests: each forbidden form, written out, is found.

use std::collections::BTreeSet;
use std::path::PathBuf;

fn dashboard_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../dashboard")
}

/// The code of a file without its comments. Strings are kept (a word in a
/// string is a word on the page, or a rule broken); the escape of a
/// character is skipped whole, so a `/` in a regular expression is not a
/// comment.
fn code_of(source: &str) -> String {
    let chars: Vec<char> = source.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    let mut quote: Option<char> = None;
    while i < chars.len() {
        let c = chars[i];
        if let Some(q) = quote {
            out.push(c);
            if c == '\\' && i + 1 < chars.len() {
                out.push(chars[i + 1]);
                i += 1;
            } else if c == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match c {
            '"' | '\'' | '`' => {
                quote = Some(c);
                out.push(c);
            }
            '\\' if i + 1 < chars.len() => {
                out.push(c);
                out.push(chars[i + 1]);
                i += 1;
            }
            '/' if chars.get(i + 1) == Some(&'/') => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
                continue;
            }
            '/' if chars.get(i + 1) == Some(&'*') => {
                i += 2;
                while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                    i += 1;
                }
                i += 2;
                continue;
            }
            _ => out.push(c),
        }
        i += 1;
    }
    out
}

/// What no file of the dashboard may hold, however it is written.
const NEVER: &[&str] = &[
    "innerHTML",
    "outerHTML",
    "insertAdjacentHTML",
    "insertAdjacentElement",
    "insertAdjacentText",
    "document.write",
    "createContextualFragment",
    "setHTML",
    "DOMParser",
    "srcdoc",
    "eval(",
    "Function(",
    "setTimeout(",
    "setInterval(",
    "setImmediate(",
    "importScripts",
    "Worker(",
    "import(",
    "XMLHttpRequest",
    "WebSocket",
    "EventSource",
    "sendBeacon",
    "localStorage",
    "document.cookie",
    "document.domain",
    "window.open",
    "postMessage",
    "javascript:",
    "<script",
    "<iframe",
    ".style",
    "cssText",
    "adoptedStyleSheets",
    "createElementNS",
    ".formAction",
    ".action =",
    ".href =",
    ".src =",
    ".href=",
    ".src=",
    "location.href",
    "location.replace",
    "location.host",
    "location =",
    "location=",
];

/// What only one file may do.
const ONLY_IN: &[(&str, &[&str])] = &[
    (
        "dom.ts",
        &[
            "createElement(",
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

/// A handler set by name: `x.onclick = ...`, or `onclick="..."` in text.
fn sets_a_handler(code: &str) -> bool {
    let bytes = code.as_bytes();
    let mut i = 0;
    while i + 2 < bytes.len() {
        let boundary = i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
        let after_dot = i > 0 && bytes[i - 1] == b'.';
        if (boundary || after_dot) && bytes[i] == b'o' && bytes[i + 1] == b'n' {
            let mut j = i + 2;
            while j < bytes.len() && bytes[j].is_ascii_lowercase() {
                j += 1;
            }
            if j > i + 2 {
                let mut k = j;
                while k < bytes.len() && bytes[k] == b' ' {
                    k += 1;
                }
                if k < bytes.len()
                    && bytes[k] == b'='
                    && bytes.get(k + 1) != Some(&b'=')
                    && bytes.get(k + 1) != Some(&b'>')
                {
                    return true;
                }
            }
            i = j;
        } else {
            i += 1;
        }
    }
    false
}

fn violations(file: &str, source: &str) -> Vec<String> {
    let code = code_of(source);
    let mut found = Vec::new();
    for bad in NEVER {
        if code.contains(bad) {
            found.push(format!("{file}: `{bad}`"));
        }
    }
    if sets_a_handler(&code) {
        found.push(format!("{file}: an event handler set by name"));
    }
    for (only, words) in ONLY_IN {
        if file != *only {
            for word in *words {
                if code.contains(word) {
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
    let mut found = Vec::new();
    let code = code_of(&built);
    for bad in NEVER {
        if code.contains(bad) {
            found.push(format!("app.js: `{bad}`"));
        }
    }
    if sets_a_handler(&code) {
        found.push("app.js: an event handler set by name".to_owned());
    }
    assert!(found.is_empty(), "{}", found.join("\n"));
    // The calls that make nodes are the ones of dom.ts, no more.
    let dom = sources().into_iter().find(|s| s.0 == "dom.ts").unwrap().1;
    for call in ["createElement(", "setAttribute(", "createTextNode("] {
        assert_eq!(
            code.matches(call).count(),
            code_of(&dom).matches(call).count(),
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
        "aria-label",
        "aria-live",
        "aria-selected",
        "class",
        "disabled",
        "hidden",
        "href",
        "id",
        "open",
        "placeholder",
        "rel",
        "role",
        "scope",
        "tabindex",
        "title",
        "type",
        "value",
        "data-state",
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
    let code = code_of(&dom);
    assert!(code.contains("checkedHref(value)"));
}

#[test]
fn each_forbidden_form_is_found() {
    let cases = [
        ("a.ts", "el.innerHTML = text;"),
        ("a.ts", "el.outerHTML = x"),
        ("a.ts", "el.insertAdjacentHTML('beforeend', x)"),
        ("a.ts", "document.write(x)"),
        ("a.ts", "range.createContextualFragment(x)"),
        ("a.ts", "iframe.srcdoc = x"),
        ("a.ts", "eval(x)"),
        ("a.ts", "new Function('return 1')"),
        ("a.ts", "setTimeout('x()', 1)"),
        ("a.ts", "a.href = text"),
        ("a.ts", "img.src = text"),
        ("a.ts", "el.style.color = 'red'"),
        ("a.ts", "el.onclick = f"),
        ("a.ts", "const s = 'onerror = x'"),
        ("a.ts", "el.setAttribute('href', x)"),
        ("a.ts", "document.createElement('div')"),
        ("a.ts", "parent.appendChild(n)"),
        ("a.ts", "window.location.assign(x)"),
        ("a.ts", "fetch(x)"),
        ("a.ts", "window.sessionStorage.getItem(x)"),
        ("a.ts", "localStorage.setItem(a, b)"),
        ("a.ts", "document.cookie = x"),
        ("a.ts", "window.open(x)"),
        ("a.ts", "const u = 'javascript:alert(1)'"),
        ("a.ts", "new Worker(x)"),
        ("a.ts", "import('x')"),
        ("a.ts", "new WebSocket(x)"),
        ("a.ts", "const t = '<script>'"),
    ];
    for (file, source) in cases {
        assert!(!violations(file, source).is_empty(), "not found: {source}");
    }
    // The places a call may be made are not found, and a word in a comment
    // is no code.
    assert!(violations("dom.ts", "document.createElement(tag)").is_empty());
    assert!(violations("api.ts", "await fetch(url)").is_empty());
    assert!(violations("session.ts", "window.location.assign(x)").is_empty());
    assert!(violations("a.ts", "// el.innerHTML = x\n/* eval(x) */ const ok = 1;").is_empty());
    assert!(
        violations(
            "a.ts",
            "const r = s.replace(/\\//g, '_'); const on = 1; a == b; f => g"
        )
        .is_empty()
    );
    assert!(!violations("a.ts", "x = '/* eval(x) */'; eval(y)").is_empty());
}

#[test]
fn the_first_screen_fits_the_size_the_design_gives_it() {
    // Design §9: at most 200 KB compressed. The files as they are, without
    // compression, are the stricter count and are far below it.
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("dashboard");
    let mut total = 0;
    for name in ["app.js", "app.css", "index.html"] {
        total += std::fs::metadata(dir.join(name)).unwrap().len();
    }
    assert!(total < 200 * 1024, "{total} bytes");
}
