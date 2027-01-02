//! What stands in `ui!`: tags and attributes of fixed lists, and values that
//! end where a reader thinks they do.

use super::Door;
use super::tokens::{Found, Token, end_of};

pub const TAGS: &[&str] = &[
    "a", "bdi", "button", "caption", "code", "dd", "details", "dialog", "div", "dl", "dt",
    "fieldset", "form", "h1", "h2", "h3", "h4", "header", "input", "kbd", "label", "legend", "li",
    "main", "nav", "ol", "option", "p", "pre", "section", "select", "small", "span", "summary",
    "table", "tbody", "td", "th", "thead", "time", "tr", "ul",
];

/// Made once, in the kit (FE-50), and used from there.
const KIT_TAGS: &[&str] = &["dialog", "fieldset", "form", "select", "table"];
const KIT: &str = "app/src/kit/";

pub const ATTRIBUTES: &[&str] = &[
    "aria-busy",
    "aria-controls",
    "aria-current",
    "aria-describedby",
    "aria-expanded",
    "aria-hidden",
    "aria-invalid",
    "aria-label",
    "aria-labelledby",
    "aria-live",
    "aria-selected",
    "autocomplete",
    "checked",
    "class",
    "data-1p-ignore",
    "data-lpignore",
    "data-name",
    "data-state",
    "datetime",
    "disabled",
    "for",
    "hidden",
    "href",
    "id",
    "inputmode",
    "max",
    "min",
    "name",
    "open",
    "placeholder",
    "readonly",
    "rel",
    "required",
    "role",
    "scope",
    "step",
    "tabindex",
    "title",
    "type",
    "value",
];

/// Drawings, in one file.
pub const SVG_TAGS: &[&str] = &["circle", "path", "rect", "svg"];
pub const SVG_ATTRIBUTES: &[&str] = &[
    "cx",
    "cy",
    "d",
    "focusable",
    "height",
    "r",
    "rx",
    "viewBox",
    "width",
    "x",
    "y",
];
const ICONS: &str = "app/src/icons.rs";

/// The components of Leptos that were read (FE-13).
const COMPONENTS: &[&str] = &["ErrorBoundary", "For", "Show", "Suspense"];

/// Checks the tokens between the braces of one `ui!`.
pub fn check(file: &str, tokens: &[Token], found: &mut Found) {
    let mut rest = tokens;
    while let Some(first) = rest.first() {
        rest = match first {
            Token::Text(_) => &rest[1..],
            Token::Open('{') => {
                let end = end_of(rest);
                if rest.get(1) == Some(&Token::Sign('.')) {
                    found.add(Door::Views, "a spread, `{..}`".to_owned());
                }
                &rest[end + 1..]
            }
            Token::Sign('<') => match element(file, &rest[1..], found) {
                Some(after) => after,
                None => return,
            },
            other => {
                found.add(
                    Door::Views,
                    format!("`{other}` where a tag, a text or `{{…}}` stands"),
                );
                return;
            }
        };
    }
}

/// Reads from behind the `<` to behind the `>`.
fn element<'a>(file: &str, tokens: &'a [Token], found: &mut Found) -> Option<&'a [Token]> {
    let mut rest = tokens;
    let closes = rest.first() == Some(&Token::Sign('/'));
    if closes {
        rest = &rest[1..];
    }
    // `<>` and `</>` hold several nodes together.
    if rest.first() == Some(&Token::Sign('>')) {
        return Some(&rest[1..]);
    }
    let Some(Token::Name(tag)) = rest.first() else {
        found.add(Door::Views, "a tag without a plain name".to_owned());
        return None;
    };
    rest = &rest[1..];
    let component = tag.starts_with(|c: char| c.is_ascii_uppercase());
    let icon = file == ICONS && SVG_TAGS.contains(&tag.as_str());
    if component {
        if !COMPONENTS.contains(&tag.as_str()) {
            found.add(Door::Views, format!("the component `{tag}`"));
        }
    } else if !icon && !TAGS.contains(&tag.as_str()) {
        found.add(Door::Views, format!("the tag `{tag}`"));
    } else if KIT_TAGS.contains(&tag.as_str()) && !file.starts_with(KIT) {
        found.add(
            Door::Small,
            format!("the tag `{tag}` is made in `{KIT}` alone"),
        );
    }
    loop {
        match rest {
            [Token::Sign('>'), after @ ..] => return Some(after),
            [Token::Sign('/'), Token::Sign('>'), after @ ..] if !closes => return Some(after),
            [Token::Open('{'), ..] => {
                found.add(Door::Views, "a spread, `{..}`".to_owned());
                return None;
            }
            [Token::Name(_), ..] if !closes => {}
            _ => {
                let what = rest
                    .first()
                    .map_or("its end".to_owned(), ToString::to_string);
                found.add(
                    Door::Views,
                    format!("in the tag `{tag}`: `{what}` where an attribute stands"),
                );
                return None;
            }
        }
        let (name, after) = attribute_name(rest);
        rest = after;
        check_name(file, component, &name, found);
        if rest.first() == Some(&Token::Sign('=')) {
            rest = &rest[1..];
            let len = match rest.first() {
                Some(Token::Text(_) | Token::Number(_) | Token::Name(_)) => 1,
                Some(Token::Open('{')) => end_of(rest) + 1,
                _ => {
                    found.add(
                        Door::Views,
                        format!("the value of `{name}` is not a literal, a name or `{{…}}`"),
                    );
                    return None;
                }
            };
            if name == "href" && !is_address(&rest[..len]) {
                found.add(
                    Door::Views,
                    "`href` is not a text that starts with `#`, or `{….checked_href()}`".to_owned(),
                );
            }
            rest = &rest[len..];
        }
    }
}

/// `aria-label`, `data-1p-ignore`, `on:click:capture`: the parts up to the value.
fn attribute_name(tokens: &[Token]) -> (String, &[Token]) {
    let mut name = String::new();
    let mut rest = tokens;
    while let [Token::Name(part) | Token::Number(part), after @ ..] = rest {
        name.push_str(part);
        rest = after;
        match rest {
            [Token::Sign(sign @ ('-' | ':')), after @ ..] => {
                name.push(*sign);
                rest = after;
            }
            _ => break,
        }
    }
    (name, rest)
}

fn check_name(file: &str, component: bool, name: &str, found: &mut Found) {
    let plain = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_lowercase());
    if let Some(event) = name.strip_prefix("on:") {
        match event.strip_suffix(":capture") {
            Some(event) if plain(event) && !component => {}
            _ => found.add(
                Door::Views,
                format!("`{name}`: a handler is `on:<event>:capture`, on an element"),
            ),
        }
    } else if component {
        // Its own parameters, and the name of what a list hands on.
        let own = name.strip_prefix("let:").unwrap_or(name);
        if !own.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') || own.is_empty() {
            found.add(Door::Views, format!("the attribute `{name}`"));
        }
    } else if !(ATTRIBUTES.contains(&name) || file == ICONS && SVG_ATTRIBUTES.contains(&name)) {
        found.add(Door::Views, format!("the attribute `{name}`"));
    }
}

/// A place in the page, or what a type of ours gives that has read the address.
/// `tokens::check` sees to it that `checked_href` is written in the files of these types
/// alone.
fn is_address(value: &[Token]) -> bool {
    match value {
        [Token::Text(text)] => text.starts_with("\"#"),
        [Token::Open('{'), inner @ .., Token::Close('}')] => {
            let call = [
                Token::Sign('.'),
                Token::Name("checked_href".to_owned()),
                Token::Open('('),
                Token::Close(')'),
            ];
            let path = |token: &Token| {
                matches!(
                    token,
                    Token::Name(_) | Token::Sign('.' | ':') | Token::Sign('&')
                )
            };
            inner
                .strip_suffix(&call)
                .is_some_and(|before| !before.is_empty() && before.iter().all(path))
        }
        _ => false,
    }
}
