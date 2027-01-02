//! A source as tokens, and the doors that need no more than these: macros,
//! attributes, the spelling of names, and the names themselves.

use super::{Door, Problem, view};
use proc_macro2::{Delimiter, TokenStream, TokenTree};
use std::collections::BTreeSet;
use std::fmt;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Token {
    Name(String),
    /// A string, a byte string or a character, as written.
    Text(String),
    Number(String),
    Sign(char),
    Open(char),
    Close(char),
}

impl fmt::Display for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Token::Name(t) | Token::Text(t) | Token::Number(t) => f.write_str(t),
            Token::Sign(c) | Token::Open(c) | Token::Close(c) => write!(f, "{c}"),
        }
    }
}

/// The tokens of a source. A comment for the documentation is an attribute
/// here, as it is for the compiler; other comments are gone.
pub fn read(source: &str) -> Result<Vec<Token>, String> {
    // The compiler takes `#!` and what is not an attribute behind it for the line
    // of a shell, and leaves the line out; here a comment may begin in it. It also
    // does not count a byte order mark, which may stand before.
    if source.starts_with('\u{feff}') {
        return Err("a byte order mark".to_owned());
    }
    if source.starts_with("#!") && !source.starts_with("#![") {
        return Err("a first line with `#!`".to_owned());
    }
    let stream: TokenStream = source.parse().map_err(|e| format!("not Rust: {e}"))?;
    let mut tokens = Vec::new();
    flatten(stream, &mut tokens);
    Ok(tokens)
}

fn flatten(stream: TokenStream, out: &mut Vec<Token>) {
    for tree in stream {
        match tree {
            TokenTree::Ident(name) => out.push(Token::Name(name.to_string())),
            TokenTree::Punct(sign) => out.push(Token::Sign(sign.as_char())),
            TokenTree::Literal(literal) => {
                let text = literal.to_string();
                out.push(if text.starts_with(|c: char| c.is_ascii_digit()) {
                    Token::Number(text)
                } else {
                    Token::Text(text)
                });
            }
            TokenTree::Group(group) => {
                let (open, close) = match group.delimiter() {
                    Delimiter::Parenthesis => ('(', ')'),
                    Delimiter::Brace => ('{', '}'),
                    Delimiter::Bracket => ('[', ']'),
                    Delimiter::None => (' ', ' '),
                };
                out.push(Token::Open(open));
                flatten(group.stream(), out);
                out.push(Token::Close(close));
            }
        }
    }
}

/// Where the group that opens first in `tokens` closes.
pub fn end_of(tokens: &[Token]) -> usize {
    let mut depth = 0_usize;
    for (at, token) in tokens.iter().enumerate() {
        match token {
            Token::Open(_) => depth += 1,
            Token::Close(_) => depth = depth.saturating_sub(1),
            _ => {}
        }
        if depth == 0 {
            return at;
        }
    }
    tokens.len().saturating_sub(1)
}

/// The problems of one file, each once.
pub struct Found<'a> {
    file: &'a str,
    problems: Vec<Problem>,
}

impl Found<'_> {
    pub fn add(&mut self, door: Door, what: String) {
        let problem = Problem {
            door,
            file: self.file.to_owned(),
            what,
        };
        if !self.problems.contains(&problem) {
            self.problems.push(problem);
        }
    }
}

const UI: &str = "app/src/ui.rs";
const LIB: &str = "app/src/lib.rs";
const SESSION: &str = "app/src/session.rs";
const TRANSPORT: &str = "app/src/transport.rs";
const PREFS: &str = "app/src/prefs.rs";
const CLOCK: &str = "app/src/clock.rs";
const ANSWERS: &str = "core/src/answers/";

/// The one definition of a macro.
const DEFINITION: &str = r#"
macro_rules! ui {
    ($($view:tt)*) => {
        ::leptos::prelude::view! { class = "os", $($view)* }
    };
}
"#;

pub const MACROS: &[&str] = &[
    "assert",
    "assert_eq",
    "assert_ne",
    "debug_assert",
    "debug_assert_eq",
    "debug_assert_ne",
    "format",
    "matches",
    "thread_local",
    "ui",
    "vec",
    "write",
];

/// Words of Rust after which `!` is a "not".
const BEFORE_NOT: &[&str] = &[
    "break", "else", "if", "in", "match", "move", "return", "while",
];

const DERIVED: &[&str] = &[
    "Clone",
    "Copy",
    "Debug",
    "Default",
    "Deserialize",
    "Eq",
    "Hash",
    "Ord",
    "PartialEq",
    "PartialOrd",
    "Serialize",
];

/// What `#[serde(…)]` may say. Nothing that names a function or a type.
const SERDE: &[&str] = &[
    "default",
    "deny_unknown_fields",
    "content",
    "flatten",
    "other",
    "rename",
    "rename_all",
    "skip",
    "tag",
    "transparent",
    "untagged",
];

/// Names that no file has, as code or as a word of a text: each a way to make
/// markup, code, an address or a handler from text, or to reach one under
/// another name. Each as `web-sys` spells it, and as the page does.
const WORDS: &[&str] = &[
    "eval",
    "Reflect",
    "constructor",
    "__proto__",
    "defineProperty",
    "define_property",
    "defineProperties",
    "define_properties",
    "setPrototypeOf",
    "set_prototype_of",
    "get_property",
    "set_property",
    "setAttribute",
    "set_attribute",
    "setAttributeNS",
    "set_attribute_ns",
    "setAttributeNode",
    "set_attribute_node",
    "setAttributeNodeNS",
    "set_attribute_node_ns",
    "createAttribute",
    "create_attribute",
    "createAttributeNS",
    "create_attribute_ns",
    "createElementNS",
    "create_element_ns",
    "insertAdjacentElement",
    "insert_adjacent_element",
    "insertAdjacentText",
    "insert_adjacent_text",
    "createContextualFragment",
    "create_contextual_fragment",
    "DOMParser",
    "DomParser",
    "parseFromString",
    "parse_from_string",
    "srcdoc",
    "set_srcdoc",
    "srcset",
    "set_srcset",
    "set_src",
    "setImmediate",
    "set_immediate",
    "importScripts",
    "import_scripts",
    "SharedWorker",
    "shared_worker",
    "ServiceWorker",
    "serviceWorker",
    "service_worker",
    "XMLHttpRequest",
    "XmlHttpRequest",
    "xml_http_request",
    "WebSocket",
    "web_socket",
    "EventSource",
    "event_source",
    "sendBeacon",
    "send_beacon",
    "postMessage",
    "post_message",
    "cssText",
    "css_text",
    "set_css_text",
    "adoptedStyleSheets",
    "adopted_style_sheets",
    "set_style",
    "formAction",
    "form_action",
    "set_form_action",
    "set_action",
    "createObjectURL",
    "create_object_url",
    "set_cookie",
    "set_domain",
    "inline_js",
    "js_name",
    "js_namespace",
    "raw_module",
    "js_sys",
    "CustomAttribute",
    "custom_attribute",
    "PropAttribute",
    "StyleAttribute",
    "DirectiveAttribute",
    "BindAttribute",
    "SystemTime",
    "AddAnyAttr",
    "GlobalAttributes",
    "GlobalOnAttributes",
    "OnAttribute",
    "OnTargetAttribute",
    "ActionForm",
    "MultiActionForm",
];

/// Names that may be a word of a sentence, but are no name in the code.
const NAMES: &[&str] = &[
    "Blob",
    "Function",
    "Instant",
    "Worker",
    "cookie",
    "into_inner",
    "on_target",
    "ping",
    "push_state",
    "worker",
];

/// The beginnings of the events' names: `onclick`, `set_onerror`. Leptos has a
/// method for each, which takes a text, and `web-sys` a setter.
const EVENTS: &[&str] = &[
    "abort",
    "after",
    "animation",
    "auxclick",
    "before",
    "blur",
    "cancel",
    "canplay",
    "change",
    "click",
    "close",
    "command",
    "context",
    "copy",
    "cue",
    "cut",
    "dblclick",
    "drag",
    "drop",
    "duration",
    "emptied",
    "ended",
    "error",
    "focus",
    "formdata",
    "fullscreen",
    "gotpointer",
    "hash",
    "input",
    "invalid",
    "key",
    "language",
    "load",
    "lostpointer",
    "message",
    "mouse",
    "offline",
    "online",
    "page",
    "paste",
    "pause",
    "play",
    "pointer",
    "popstate",
    "progress",
    "ratechange",
    "rejection",
    "reset",
    "resize",
    "scroll",
    "security",
    "seek",
    "select",
    "slot",
    "stalled",
    "storage",
    "submit",
    "suspend",
    "timeupdate",
    "toggle",
    "touch",
    "transition",
    "unhandled",
    "unload",
    "volumechange",
    "waiting",
    "webkit",
    "wheel",
];

/// Calls of a method that no file has: the builders of Leptos, which take what
/// `ui!` refuses, and the page's own.
const CALLS: &[&str] = &[
    "action",
    "add_any_attr",
    "attr",
    "bind",
    "directive",
    "domain",
    "formaction",
    "href",
    "on",
    "open",
    "prop",
    "src",
    "style",
    "writeln",
];

/// Names that only some files have, and in them too only what the other doors
/// let through. Where the second is true, a text may not hold the word either.
const ONLY_IN: &[(&[&str], bool, &[&str])] = &[
    (&["web_sys"], true, &[UI, SESSION, TRANSPORT, PREFS, CLOCK]),
    (
        &["wasm_bindgen"],
        true,
        &[UI, LIB, SESSION, TRANSPORT, PREFS, CLOCK],
    ),
    (
        &[
            "JsCast",
            "dyn_into",
            "dyn_ref",
            "unchecked_into",
            "unchecked_ref",
        ],
        true,
        &[UI, TRANSPORT],
    ),
    (&["JsValue"], true, &[UI, SESSION, TRANSPORT, PREFS]),
    (
        &[
            "create_element",
            "create_text_node",
            "append_child",
            "insert_before",
            "replace_children",
            "set_text_content",
        ],
        true,
        &[UI],
    ),
    (&["Window"], false, &[SESSION, TRANSPORT, PREFS, CLOCK]),
    (&["fetch", "Request", "RequestInit"], false, &[TRANSPORT]),
    (&["localStorage", "local_storage"], true, &[PREFS]),
    (&["sessionStorage", "session_storage"], true, &[SESSION]),
    (
        &[
            "set_href",
            "location_hash",
            "location_pathname",
            "window_event_listener",
            "window_event_listener_untyped",
        ],
        true,
        &[SESSION],
    ),
    (
        &[
            "debounce",
            "queue_microtask",
            "AnimationFrameRequestHandle",
            "IdleCallbackHandle",
        ],
        true,
        &[CLOCK],
    ),
    (&["replaceState", "replace_state"], true, &[SESSION]),
    (
        &[
            "Deserialize",
            "DeserializeOwned",
            "Deserializer",
            "serde_json",
        ],
        true,
        &[ANSWERS],
    ),
];

/// The same for the beginnings of names: `set_timeout_with_callback_and_…`.
const BEGIN: &[(&str, &[&str])] = &[
    ("set_timeout", &[CLOCK]),
    ("setTimeout", &[CLOCK]),
    ("set_interval", &[CLOCK]),
    ("setInterval", &[CLOCK]),
    ("request_animation_frame", &[CLOCK]),
    ("request_idle_callback", &[CLOCK]),
    ("fetch_with_", &[TRANSPORT]),
    ("post_message_with_", &[]),
    ("send_beacon_with_", &[]),
    ("create_object_url_with_", &[]),
    ("open_with_url", &[]),
    ("replace_state_with_", &[SESSION]),
    ("push_state_with_", &[]),
    ("create_element_with_", &[]),
    ("create_element_ns_with_", &[]),
    ("insert_adjacent_", &[]),
    ("replace_children_with_", &[UI]),
    ("append_with_", &[]),
    ("add_event_listener", &[UI]),
];

/// The page's own objects, each a function of Leptos's prelude or a method. The
/// same word may be the name of a module, a field or a route of ours.
const OBJECTS: &[(&str, &[&str])] = &[
    ("document", &[UI]),
    ("window", &[SESSION, TRANSPORT, PREFS, CLOCK]),
    ("location", &[SESSION]),
    ("history", &[SESSION]),
];

/// What no text holds, whatever stands around it.
const IN_TEXT: &[&str] = &["<script", "<iframe"];

/// The parts of Leptos that are used.
const LEPTOS: &[&str] = &["ev", "mount", "prelude", "task"];

/// Where `fn checked_href` is written: of the routes, and of an address that was read.
const ADDRESSES: &[&str] = &["core/src/route.rs", "core/src/safe_url.rs"];

pub fn check(file: &str, tokens: &[Token]) -> Vec<Problem> {
    let mut found = Found {
        file,
        problems: Vec::new(),
    };
    let mut starts = 0;
    let mut definitions = 0;
    let mut at = 0;
    while at < tokens.len() {
        let rest = &tokens[at..];
        // An attribute: read as one, and its texts as names.
        if let Some(len) = attribute(rest) {
            let inner = &rest[len.0..len.1];
            check_attribute(file, inner, &rest[len.1 + 1..], &mut starts, &mut found);
            let comment = matches!(inner, [Token::Name(name), Token::Sign('='), Token::Text(_)] if name == "doc");
            if comment {
                // `wasm-bindgen` copies it into a comment of the glue as it is.
                if matches!(&inner[2], Token::Text(text) if text.contains("*/")) {
                    found.add(
                        Door::Attributes,
                        "a documentation with `*/`, which ends a comment of the glue".to_owned(),
                    );
                }
                if matches!(&inner[2], Token::Text(text) if hides_a_sign(text)) {
                    found.add(Door::Spelling, "a documentation hides a sign".to_owned());
                }
            } else {
                check_words(file, inner, &mut found);
            }
            at += len.1 + 1;
            continue;
        }
        if rest[0] == Token::Sign('#') {
            found.add(Door::Spelling, "a `#` that begins no attribute".to_owned());
        }
        if let [Token::Name(name), Token::Sign('!'), ..] = rest
            && name == "macro_rules"
        {
            let known = read(DEFINITION).unwrap_or_default();
            if file == UI && definitions == 0 && !known.is_empty() && rest.starts_with(&known) {
                definitions += 1;
                at += known.len();
                continue;
            }
            found.add(
                Door::Macros,
                "`macro_rules!`: the one definition is `ui!` in `app/src/ui.rs`, as the rule has it"
                    .to_owned(),
            );
        }
        if let [Token::Name(name), Token::Sign('!'), Token::Open(_), ..] = rest
            && !BEFORE_NOT.contains(&name.as_str())
        {
            let path = tokens[..at].ends_with(&[Token::Sign(':'), Token::Sign(':')]);
            if path || !MACROS.contains(&name.as_str()) {
                found.add(Door::Macros, format!("the macro `{name}!`"));
            } else if name == "ui" {
                let end = end_of(&rest[2..]);
                view::check(file, &rest[3..2 + end], &mut found);
            }
        }
        check_names(file, tokens, at, &mut found);
        at += 1;
    }
    if file == LIB && starts == 0 {
        found.add(
            Door::Attributes,
            "no `#[wasm_bindgen] pub fn start()`".to_owned(),
        );
    }
    check_words(file, &without_attributes(tokens), &mut found);
    if file.starts_with("app/") {
        check_generic(tokens, &mut found);
    }
    found.problems
}

/// Where the inside of an attribute begins and ends, if one begins here.
fn attribute(tokens: &[Token]) -> Option<(usize, usize)> {
    let open = match tokens {
        [Token::Sign('#'), Token::Open('['), ..] => 1,
        [Token::Sign('#'), Token::Sign('!'), Token::Open('['), ..] => 2,
        _ => return None,
    };
    Some((open + 1, open + end_of(&tokens[open..])))
}

/// The code between the attributes, and without the definition of `ui!`.
fn without_attributes(tokens: &[Token]) -> Vec<Token> {
    let known = read(DEFINITION).unwrap_or_default();
    let mut out = Vec::new();
    let mut at = 0;
    while at < tokens.len() {
        if let Some((_, end)) = attribute(&tokens[at..]) {
            at += end + 1;
        } else if !known.is_empty() && tokens[at..].starts_with(&known) {
            at += known.len();
        } else {
            out.push(tokens[at].clone());
            at += 1;
        }
    }
    out
}

fn check_attribute(
    file: &str,
    inner: &[Token],
    after: &[Token],
    starts: &mut usize,
    found: &mut Found,
) {
    let written: String = inner.iter().map(ToString::to_string).collect();
    let Some(Token::Name(name)) = inner.first() else {
        found.add(Door::Attributes, format!("the attribute `{written}`"));
        return;
    };
    // What stands in `name(…)`, and nothing behind it.
    let list = match &inner[1..] {
        [Token::Open('('), list @ .., Token::Close(')')]
            if end_of(&inner[1..]) + 2 == inner.len() =>
        {
            Some(list)
        }
        _ => None,
    };
    let all = |list: &[Token], good: &dyn Fn(&[Token]) -> bool| {
        list.split(|token| *token == Token::Sign(','))
            .filter(|part| !part.is_empty())
            .all(good)
    };
    let fine = match (name.as_str(), list) {
        ("doc" | "must_use", None) => {
            inner.len() == 1 && name == "must_use"
                || matches!(&inner[1..], [Token::Sign('='), Token::Text(_)])
        }
        ("test" | "default", None) => inner.len() == 1,
        ("cfg", Some(list)) => matches!(list, [Token::Name(what)] if what == "test"),
        ("derive", Some(list)) => all(
            list,
            &|part| matches!(part, [Token::Name(what)] if DERIVED.contains(&what.as_str())),
        ),
        ("allow", Some(list)) => all(
            list,
            &|part| matches!(part, [Token::Name(tool), Token::Sign(':'), Token::Sign(':'), Token::Name(_)] if tool == "clippy"),
        ),
        ("serde", Some(list)) => all(list, &|part| match part {
            [Token::Name(key)] => SERDE.contains(&key.as_str()),
            // `default = "…"` names a function.
            [Token::Name(key), Token::Sign('='), Token::Text(_)] => {
                SERDE.contains(&key.as_str()) && key != "default"
            }
            _ => false,
        }),
        ("wasm_bindgen", None) => {
            let start = ["pub", "fn", "start", "(", ")", "{"];
            *starts += 1;
            inner.len() == 1
                && file == LIB
                && *starts == 1
                && after.len() > start.len()
                && after.iter().zip(start).all(|(a, b)| a.to_string() == b)
        }
        _ => false,
    };
    if !fine {
        found.add(Door::Attributes, format!("the attribute `{written}`"));
    }
}

/// The doors that look at the tokens around a name.
fn check_names(file: &str, tokens: &[Token], at: usize, found: &mut Found) {
    let Token::Name(name) = &tokens[at] else {
        return;
    };
    let rest = &tokens[at + 1..];
    let before = at.checked_sub(1).map(|i| &tokens[i]);
    if name.starts_with("r#") || !name.is_ascii() {
        found.add(Door::Spelling, format!("the name `{name}` is spelt oddly"));
    }
    if matches!(name.as_str(), "extern" | "unsafe" | "macro") {
        found.add(Door::Spelling, format!("the word `{name}`"));
    }
    let member = before == Some(&Token::Sign('.'));
    let of_path = tokens[..at].ends_with(&[Token::Sign(':'), Token::Sign(':')]);
    let in_use = use_before(tokens, at);
    let called = matches!(rest, [Token::Open('('), ..]);
    let goes_on = matches!(rest, [Token::Sign(':'), Token::Sign(':'), ..]);
    if CALLS.contains(&name.as_str())
        && (member && (called || goes_on) || of_path && !goes_on && in_use.is_none())
    {
        found.add(Door::Names, format!("the call of `{name}`"));
    }
    for (object, files) in OBJECTS {
        // A module, a part of a path, a field, or what a `use` of ours brings.
        let ours = before == Some(&Token::Name("mod".to_owned()))
            || matches!(rest, [Token::Sign(':'), ..])
            || member
            || in_use.is_some_and(|item| !item.contains(&Token::Name("prelude".to_owned())));
        if object == name && !files.contains(&file) && (called || !ours) {
            let files = files.join(", ");
            found.add(
                Door::Names,
                format!("`{name}` of the page is for {files} alone"),
            );
        }
    }
    let event = name.strip_prefix("set_").unwrap_or(name).strip_prefix("on");
    if event.is_some_and(|event| EVENTS.iter().any(|begin| event.starts_with(begin))) {
        found.add(Door::Names, format!("the handler `{name}`"));
    }
    if name == "create_element" {
        let known = matches!(rest, [Token::Open('('), Token::Text(tag), Token::Close(')'), ..]
            if view::TAGS.contains(&tag.trim_matches('"')));
        if !known {
            found.add(
                Door::Names,
                "`create_element` without the name of a tag of the list as a text".to_owned(),
            );
        }
    }
    if member
        && name == "checked_href"
        && !matches!(rest, [Token::Open('('), Token::Close(')'), ..])
    {
        found.add(
            Door::Names,
            "`.checked_href()` with an argument, or not called".to_owned(),
        );
    }
    match name.as_str() {
        "leptos" if !is_known_part(rest) => found.add(
            Door::Names,
            format!("of `leptos` only {} are used", LEPTOS.join(", ")),
        ),
        "use" if rest.first() != Some(&Token::Sign('<')) => {
            let end = rest.iter().position(|t| *t == Token::Sign(';'));
            let item = &rest[..end.unwrap_or(rest.len())];
            let renamed = item.windows(2).any(
                |pair| matches!(pair, [Token::Name(a), Token::Name(b)] if a == "as" && b != "_"),
            );
            if renamed {
                found.add(Door::Names, "a `use` with another name (`as`)".to_owned());
            }
            for name in macros_brought(rest, |path| is_our_ui(file, path)) {
                found.add(
                    Door::Macros,
                    format!("a `use` that brings another `{name}`"),
                );
            }
        }
        "fn" if matches!(rest.first(), Some(Token::Name(made)) if made == "checked_href")
            && !ADDRESSES.contains(&file) =>
        {
            found.add(
                Door::Names,
                format!("`fn checked_href` is for {} alone", ADDRESSES.join(" and ")),
            );
        }
        // `JobId::new()`; with an argument it reads one that is there.
        id if id.ends_with("Id")
            && matches!(rest, [Token::Sign(':'), Token::Sign(':'), Token::Name(new), Token::Open('('), Token::Close(')'), ..] if new == "new") =>
        {
            found.add(Door::Small, format!("`{id}::new()`: the page makes no id"));
        }
        "new_v4" | "now_v7" | "new_v7" => {
            found.add(Door::Small, format!("`{name}`: the page makes no id"));
        }
        _ => {}
    }
}

/// What stands between a `use` and the token at `at`, if one is not yet ended.
fn use_before(tokens: &[Token], at: usize) -> Option<&[Token]> {
    for from in (0..at).rev() {
        match &tokens[from] {
            Token::Sign(';') => return None,
            Token::Name(word) if word == "use" => {
                let import = tokens[from + 1] != Token::Sign('<');
                return import.then(|| &tokens[from..at]);
            }
            _ => {}
        }
    }
    None
}

/// What a `use` that begins at `rest` brings: the path of each name, and the name
/// by which it is called then. `use<'a>` in a type is not an import. A `*` gives
/// no name: of `leptos::prelude` that was read in the pinned release, and our own
/// crates give no macro away.
pub fn imports(rest: &[Token]) -> Vec<(Vec<&str>, &str)> {
    let mut found = Vec::new();
    if rest.first() != Some(&Token::Sign('<')) {
        let end = rest.iter().position(|t| *t == Token::Sign(';'));
        imports_of(&rest[..end.unwrap_or(rest.len())], &[], &mut found);
    }
    found
}

fn imports_of<'a>(list: &'a [Token], above: &[&'a str], found: &mut Vec<(Vec<&'a str>, &'a str)>) {
    let mut path = above.to_vec();
    let mut name = None;
    let mut at = 0;
    while at < list.len() {
        match &list[at] {
            Token::Sign(',') => {
                found.extend(name.take().map(|name| (path, name)));
                path = above.to_vec();
            }
            Token::Name(word) if word == "as" => {
                if let Some(Token::Name(other)) = list.get(at + 1) {
                    name = Some(other.as_str());
                }
                at += 1;
            }
            Token::Name(word) if word == "self" && !path.is_empty() => {
                name = path.last().copied();
            }
            Token::Name(word) => {
                path.push(word);
                name = Some(word);
            }
            // `::ui::ui` begins with the name of a crate.
            Token::Sign(':') if path.is_empty() => path.push("::"),
            Token::Open(_) => {
                let end = at + end_of(&list[at..]);
                imports_of(&list[at + 1..end], &path, found);
                name = None;
                at = end;
            }
            _ => {}
        }
        at += 1;
    }
    found.extend(name.map(|name| (path, name)));
}

/// The names of [`MACROS`] that a `use` brings: what is called by them would then
/// be something else. `ours` are the paths at which `ui` is our own.
pub fn macros_brought(rest: &[Token], ours: impl Fn(&[&str]) -> bool) -> Vec<&str> {
    imports(rest)
        .into_iter()
        .filter(|(path, name)| MACROS.contains(name) && !(*name == "ui" && ours(path)))
        .map(|(_, name)| name)
        .collect()
}

/// `ui::ui` of `lib.rs`, `crate::ui::ui` and `super::ui::ui`, and the line of
/// `ui.rs` that gives it to the others.
fn is_our_ui(file: &str, path: &[&str]) -> bool {
    match path {
        ["ui"] => file == UI,
        ["ui", "ui"] => file == LIB,
        ["crate", "ui", "ui"] => true,
        [above @ .., "ui", "ui"] => above.iter().all(|part| *part == "super"),
        _ => false,
    }
}

/// Whether what follows `leptos` is a part of it that is used: one, or a list.
fn is_known_part(rest: &[Token]) -> bool {
    let known =
        |part: &[Token]| matches!(part, [Token::Name(name), ..] if LEPTOS.contains(&name.as_str()));
    match rest {
        [Token::Sign(':'), Token::Sign(':'), list @ ..] => match list {
            [Token::Open('{'), inner @ ..] => {
                let end = end_of(list);
                let mut depth = 0;
                let mut starts = true;
                for (at, token) in inner[..end.saturating_sub(1)].iter().enumerate() {
                    if starts && depth == 0 && !known(&inner[at..]) {
                        return false;
                    }
                    starts = false;
                    match token {
                        Token::Open(_) => depth += 1,
                        Token::Close(_) => depth -= 1,
                        Token::Sign(',') if depth == 0 => starts = true,
                        _ => {}
                    }
                }
                true
            }
            _ => known(list),
        },
        _ => false,
    }
}

/// The names of the code, and the words in its texts.
fn check_words(file: &str, tokens: &[Token], found: &mut Found) {
    for token in tokens {
        match token {
            Token::Name(name) => check_word(file, name.trim_start_matches("r#"), false, found),
            Token::Text(text) => {
                if hides_a_sign(text) {
                    found.add(
                        Door::Spelling,
                        format!("the text {text} hides an ordinary sign behind `\\`"),
                    );
                }
                let lower = text.to_lowercase();
                if let Some(scheme) = begins_an_address(&lower) {
                    found.add(Door::Names, format!("a text that begins with `{scheme}`"));
                }
                for part in IN_TEXT.iter().filter(|part| lower.contains(**part)) {
                    found.add(Door::Names, format!("a text with `{part}`"));
                }
                let word = |c: char| c.is_alphanumeric() || c == '_';
                for word in text.split(|c| !word(c)).filter(|w| !w.is_empty()) {
                    check_word(file, word, true, found);
                }
            }
            _ => {}
        }
    }
}

fn check_word(file: &str, word: &str, text: bool, found: &mut Found) {
    let here = |files: &[&str]| {
        files
            .iter()
            .any(|f| *f == file || f.ends_with('/') && file.starts_with(f))
    };
    let door = match word {
        "SystemTime" | "Instant" | "Deserialize" | "DeserializeOwned" | "Deserializer"
        | "serde_json" => Door::Small,
        _ => Door::Names,
    };
    if WORDS.contains(&word) || !text && NAMES.contains(&word) || makes_markup(word, text) {
        found.add(door, format!("the word `{word}`"));
    }
    for (names, in_texts, files) in ONLY_IN {
        if names.contains(&word) && (!text || *in_texts) && !here(files) {
            let files = files.join(", ");
            found.add(door, format!("the word `{word}` is for {files} alone"));
        }
    }
    for (begin, files) in BEGIN {
        if word.starts_with(begin) && !here(files) {
            found.add(door, format!("the word `{word}`"));
        }
    }
}

/// A name with `html` in it, but the type of an element (`HtmlInputElement`).
/// In a text, a word in capitals or in small letters alone is a sentence's, or
/// the end of an address.
fn makes_markup(word: &str, text: bool) -> bool {
    let element = word
        .strip_prefix("Html")
        .or_else(|| word.strip_prefix("HTML"))
        .is_some_and(|rest| rest.ends_with("Element"));
    word.to_lowercase().contains("html")
        && !element
        && !(text && (word == "html" || word == "HTML"))
}

/// In the app nothing is made once for each type it is used with (FE-50).
fn check_generic(tokens: &[Token], found: &mut Found) {
    for (at, token) in tokens.iter().enumerate() {
        let Token::Name(word) = token else { continue };
        let rest = &tokens[at + 1..];
        let parameters = match (word.as_str(), rest) {
            ("impl", [Token::Sign('<'), list @ ..]) => list,
            (
                "fn" | "struct" | "enum" | "trait" | "type",
                [Token::Name(_), Token::Sign('<'), list @ ..],
            ) => list,
            _ => &[],
        };
        // A lifetime is a `'` and a name.
        let mut signs = BTreeSet::new();
        let mut before = None;
        for token in parameters.iter().take_while(|t| **t != Token::Sign('>')) {
            if let Token::Name(name) = token
                && before != Some(&Token::Sign('\''))
            {
                signs.insert(name.clone());
            }
            before = Some(token);
        }
        if let Some(name) = signs.first() {
            found.add(Door::Small, format!("a parameter for a type (`{name}`)"));
        }
        // `fn name(row: impl …)`, and with lifetimes before the arguments.
        if word == "fn"
            && let Some(open) = rest.iter().position(|t| matches!(t, Token::Open(_)))
            && rest[open] == Token::Open('(')
        {
            let arguments = &rest[open..=open + end_of(&rest[open..])];
            if arguments.contains(&Token::Name("impl".to_owned())) {
                found.add(Door::Small, "an argument with `impl`".to_owned());
            }
        }
    }
}

/// The scheme that a text begins with, if it is one that holds its content. In
/// the middle of a text it is a word: "No data: try again".
fn begins_an_address(text: &str) -> Option<&'static str> {
    let inside = text
        .trim_start_matches(['b', 'c', 'r', '#'])
        .strip_prefix('"')?;
    let inside = inside.trim_start();
    if inside.starts_with("javascript:") {
        return Some("javascript:");
    }
    ["data:", "blob:"].into_iter().find(|scheme| {
        inside
            .strip_prefix(scheme)
            .is_some_and(|rest| !rest.starts_with(char::is_whitespace))
    })
}

/// Whether a text spells a letter, a digit, `:`, `<`, `*` or `/` by its number, or goes on
/// in the next line behind a `\\`: then the words are not where we look.
fn hides_a_sign(text: &str) -> bool {
    if text.starts_with('r') || text.starts_with("br") {
        return false;
    }
    let mut rest = text;
    while let Some(at) = rest.find('\\') {
        let after = &rest[at + 1..];
        let number = match after.chars().next() {
            Some('x') => after.get(1..3),
            Some('u') => after[1..]
                .strip_prefix('{')
                .and_then(|number| number.split_once('}'))
                .map(|(number, _)| number),
            Some('\n' | '\r') => return true,
            _ => None,
        };
        let sign = number
            .and_then(|n| u32::from_str_radix(&n.replace('_', ""), 16).ok())
            .and_then(char::from_u32);
        if sign
            .is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | ':' | '<' | '*' | '/'))
        {
            return true;
        }
        // Over the sign behind it, which may be another `\\`.
        rest = after.get(1..).unwrap_or_default();
    }
    false
}
