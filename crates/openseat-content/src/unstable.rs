//! Which unstable parts of the interface a definition's text names.
//!
//! A definition is evaluated once when it is loaded, and its `plan`
//! function is not called then. What `plan` would use is therefore read
//! from the text: keyword arguments and calls by their names, outside
//! comments and strings. The reading can name a part the definition never
//! reaches; it is the ground of a notice, and of nothing else.

/// The keyword arguments that are unstable parts, with how each is named
/// in a notice.
const ARGUMENTS: &[(&str, &str)] = &[
    ("loopback", "run(loopback = ...)"),
    ("build", "build = [step(...)]"),
    ("health", "health = http_get(...)"),
    ("warmup", "warmup = http_get(...)"),
    ("base_path_header", "routing(base_path_header = ...)"),
    ("allow_empty", "setting(allow_empty = ...)"),
];

/// The functions that are unstable parts.
const CALLS: &[(&str, &str)] = &[
    ("step", "build = [step(...)]"),
    ("rust_cargo", "rust_cargo(...)"),
    ("prebuilt_binary", "prebuilt_binary(...)"),
    ("elixir_mix", "elixir_mix(...)"),
];

/// The attributes that are unstable parts: the name of the object, the
/// attribute, and how a notice names it. `platform.rust` is read from
/// `ctx.platform.rust`.
const ATTRIBUTES: &[(&str, &str, &str)] = &[
    ("platform", "rust", "ctx.platform.rust"),
    ("platform", "elixir", "ctx.platform.elixir"),
    ("ctx", "settings_given", "ctx.settings_given"),
];

/// The name that ends just before the `.` at `dot`: `platform` in
/// `ctx.platform.rust`.
fn object_before(text: &str, dot: usize) -> &str {
    let bytes = text.as_bytes();
    let mut start = dot;
    while start > 0 && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_') {
        start -= 1;
    }
    &text[start..dot]
}

/// Skips a string literal that starts at `at`, where `bytes[at]` is its
/// quote. Returns the index after it.
fn skip_string(bytes: &[u8], at: usize) -> usize {
    let quote = bytes[at];
    let triple = bytes.len() >= at + 3 && bytes[at + 1] == quote && bytes[at + 2] == quote;
    let mut i = at + if triple { 3 } else { 1 };
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b if b == quote => {
                if !triple {
                    return i + 1;
                }
                if bytes.len() >= i + 3 && bytes[i + 1] == quote && bytes[i + 2] == quote {
                    return i + 3;
                }
                i += 1;
            }
            // A string of one line ends with the line, closed or not.
            b'\n' if !triple => return i + 1,
            _ => i += 1,
        }
    }
    bytes.len()
}

/// The unstable parts the text names, sorted, each once.
pub(crate) fn scan(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut found: Vec<String> = Vec::new();
    let mut depth = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'#' => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'"' | b'\'' => i = skip_string(bytes, i),
            b'(' | b'[' | b'{' => {
                depth += 1;
                i += 1;
            }
            b')' | b']' | b'}' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            _ if b.is_ascii_alphabetic() || b == b'_' => {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                let word = &text[start..i];
                // An attribute, as in `ctx.build`, is not a name.
                let attribute = start > 0 && bytes[start - 1] == b'.';
                let mut next = i;
                while next < bytes.len() && (bytes[next] == b' ' || bytes[next] == b'\t') {
                    next += 1;
                }
                let follows = bytes.get(next).copied();
                let assigns = follows == Some(b'=') && bytes.get(next + 1) != Some(&b'=');
                let part = if attribute {
                    ATTRIBUTES
                        .iter()
                        .find(|(object, name, _)| {
                            *name == word && *object == object_before(text, start - 1)
                        })
                        .map(|(_, _, part)| *part)
                } else if depth > 0 && assigns {
                    ARGUMENTS
                        .iter()
                        .find(|(name, _)| *name == word)
                        .map(|(_, part)| *part)
                } else if follows == Some(b'(') {
                    CALLS
                        .iter()
                        .find(|(name, _)| *name == word)
                        .map(|(_, part)| *part)
                } else {
                    None
                };
                if let Some(part) = part
                    && !found.iter().any(|f| f == part)
                {
                    found.push(part.to_owned());
                }
            }
            _ => i += 1,
        }
    }
    found.sort();
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_keyword_argument_that_is_unstable_is_found() {
        let text =
            "def plan(ctx):\n    return job_plan(run = run(command = [\"x\"], loopback = True))\n";
        assert_eq!(scan(text), ["run(loopback = ...)"]);
        let text = "p = service_plan(\n    health=http_get(path = \"/\"),\n    warmup = None,\n)";
        assert_eq!(
            scan(text),
            ["health = http_get(...)", "warmup = http_get(...)"]
        );
        assert_eq!(
            scan("x = [step(command = [\"make\"])]"),
            ["build = [step(...)]"]
        );
        assert_eq!(scan("e = rust_cargo(bin = \"x\")"), ["rust_cargo(...)"]);
        assert_eq!(
            scan("e = prebuilt_binary(path = \"x\")"),
            ["prebuilt_binary(...)"]
        );
        assert_eq!(scan("e = elixir_mix()"), ["elixir_mix(...)"]);
        assert_eq!(scan("v = ctx.platform.elixir\n"), ["ctx.platform.elixir"]);
        assert_eq!(scan("n = ctx.settings_given\n"), ["ctx.settings_given"]);
        assert!(scan("n = other.settings_given\n").is_empty());
    }

    #[test]
    fn a_name_in_a_comment_a_string_or_a_comparison_is_not_found() {
        assert!(scan("# loopback = True\n").is_empty());
        assert!(scan("x = f(a = \"loopback = True\")\n").is_empty());
        assert!(scan("x = f(a = '''\nrun(loopback = True)\n''')\n").is_empty());
        assert!(scan("x = f(loopback == True)\n").is_empty());
        // A variable of the definition's own, outside any call.
        assert!(scan("build = 3\nhealth = 4\n").is_empty());
        assert!(scan("x = f(ctx.build)\ny = g(a.step(1))\n").is_empty());
        assert!(scan("x = f(my_loopback = 1, loopbacks = 2)\n").is_empty());
    }

    #[test]
    fn a_text_that_ends_inside_a_string_is_read_to_its_end() {
        assert!(scan("x = \"abc").is_empty());
        assert!(scan("x = '''abc").is_empty());
        assert!(scan("x = \"abc\\").is_empty());
        assert_eq!(
            scan("f(loopback = 1, loopback = 2)"),
            ["run(loopback = ...)"]
        );
    }
}
