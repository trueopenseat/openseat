//! The contrast of a product's accent colours against the theme's tokens
//! (WS-13), and the `accent.css` that sets them.

use std::collections::BTreeMap;

/// WCAG relative luminance of an sRGB colour.
fn luminance(c: [u8; 3]) -> f64 {
    let f = |v: u8| {
        let s = f64::from(v) / 255.0;
        if s <= 0.039_28 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * f(c[0]) + 0.7152 * f(c[1]) + 0.0722 * f(c[2])
}

/// The WCAG contrast ratio of two colours, from 1 to 21.
pub fn ratio(a: [u8; 3], b: [u8; 3]) -> f64 {
    let (la, lb) = (luminance(a), luminance(b));
    let (hi, lo) = if la > lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// `#rrggbb` as three bytes.
pub fn hex(s: &str) -> Option<[u8; 3]> {
    let h = s.trim().strip_prefix('#')?;
    if h.len() != 6 || !h.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let byte = |i: usize| u8::from_str_radix(&h[i..i + 2], 16).ok();
    Some([byte(0)?, byte(2)?, byte(4)?])
}

/// The colour tokens of the theme's `tokens.css`, by scheme. A token the
/// dark scheme does not set has its light value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tokens {
    pub light: BTreeMap<String, [u8; 3]>,
    pub dark: BTreeMap<String, [u8; 3]>,
}

/// The `--os-name: #rrggbb;` declarations of the block that begins at
/// `opener` (up to its closing brace).
fn block_colours(css: &str, opener: &str) -> Result<BTreeMap<String, [u8; 3]>, String> {
    let start = css
        .find(opener)
        .ok_or_else(|| format!("tokens.css has no block `{opener}`"))?;
    let body = &css[start + opener.len()..];
    let end = body
        .find('}')
        .ok_or_else(|| format!("the block `{opener}` of tokens.css is not closed"))?;
    let mut out = BTreeMap::new();
    for decl in body[..end].split(';') {
        let Some((name, value)) = decl.split_once(':') else {
            continue;
        };
        let name = name.trim();
        if let (Some(n), Some(c)) = (name.strip_prefix("--os-"), hex(value)) {
            out.insert(n.to_owned(), c);
        }
    }
    Ok(out)
}

/// Reads the colours of the theme's `tokens.css`.
pub fn tokens(css: &str) -> Result<Tokens, String> {
    let light = block_colours(css, ":root {")?;
    let mut dark = light.clone();
    dark.extend(block_colours(css, ":root[data-theme=\"dark\"] {")?);
    for needed in ["bg", "surface", "on-accent", "accent"] {
        if !light.contains_key(needed) || !dark.contains_key(needed) {
            return Err(format!("tokens.css has no --os-{needed}"));
        }
    }
    Ok(Tokens { light, dark })
}

fn show(c: [u8; 3]) -> String {
    format!("#{:02x}{:02x}{:02x}", c[0], c[1], c[2])
}

/// The accent against `bg` and `surface`, and `on-accent` against the
/// accent, in each scheme, at 4.5:1. Every failure is named.
pub fn check_accent(t: &Tokens, light: [u8; 3], dark: [u8; 3]) -> Result<(), Vec<String>> {
    let mut problems = Vec::new();
    for (key, map, accent) in [
        ("accent_light", &t.light, light),
        ("accent_dark", &t.dark, dark),
    ] {
        for other in ["bg", "surface"] {
            let r = ratio(accent, map[other]);
            if r < 4.5 {
                problems.push(format!(
                    "{key} {} on {other} {} is {r:.2}:1; it needs 4.5:1",
                    show(accent),
                    show(map[other])
                ));
            }
        }
        let r = ratio(map["on-accent"], accent);
        if r < 4.5 {
            problems.push(format!(
                "on-accent {} on {key} {} is {r:.2}:1; it needs 4.5:1",
                show(map["on-accent"]),
                show(accent)
            ));
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

/// The text of `accent.css`: the three accent tokens in the light scheme,
/// in the dark scheme by preference, and in the dark scheme by the button.
pub fn accent_css(light: [u8; 3], dark: [u8; 3]) -> String {
    let set = |c: [u8; 3]| {
        let c = show(c);
        format!("--os-accent:{c};--os-link:{c};--os-focus:{c};")
    };
    format!(
        "/* Written by cargo xtask site. */\n:root{{{l}}}\n@media (prefers-color-scheme: dark){{:root:not([data-theme=\"light\"]){{{d}}}}}\n:root[data-theme=\"dark\"]{{{d}}}\n",
        l = set(light),
        d = set(dark)
    )
}
