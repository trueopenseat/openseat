//! Foreign text as the page shows it, as `dashboard/src/text.ts` does: what
//! acts on the page or turns the text round is made visible, and what is long
//! is cut.

// A build that leaves screens out to weigh them leaves some of this unused.
#![cfg_attr(not(feature = "sample-log"), allow(dead_code))]

fn acts(c: char) -> bool {
    matches!(c,
        '\0'..='\x1f' | '\x7f'..='\u{9f}' | '\u{61c}' | '\u{200e}' | '\u{200f}'
        | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

pub fn visible(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\x7f' => out.push('\u{2421}'),
            '\0'..='\x1f' => out.push(char::from_u32(0x2400 + u32::from(c)).unwrap_or('?')),
            c if acts(c) => out.push_str(&format!("\u{27e8}{:x}\u{27e9}", u32::from(c))),
            c => out.push(c),
        }
    }
    out
}

pub fn cut(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        None => text.to_owned(),
        Some((at, _)) => format!("{}\u{2026}", &text[..at]),
    }
}

/// Foreign text of one line.
pub fn shown(text: &str, max: usize) -> String {
    visible(&cut(text, max))
}

/// An RFC 3339 time as the day and the second, in UTC.
pub fn when(stamp: &str) -> String {
    match (stamp.get(..10), stamp.get(10..11), stamp.get(11..19)) {
        (Some(day), Some("T"), Some(time)) => format!("{day} {time} UTC"),
        _ => shown(stamp, 40),
    }
}

/// A state, or another word of the API, in words.
pub fn words(state: &str) -> String {
    shown(&state.replace('_', " "), 40)
}
