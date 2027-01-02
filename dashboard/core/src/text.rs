//! Foreign text as the page shows it, as `dashboard/src/text.ts` does:
//! control characters and characters that turn the text round are made
//! visible, and what is long is cut. Nothing here makes markup.

/// Whether a character would act on the page or on the text around it.
fn acts(c: char) -> bool {
    matches!(c,
        '\0'..='\x1f'
        | '\x7f'..='\u{9f}'
        | '\u{61c}'
        | '\u{200e}'
        | '\u{200f}'
        | '\u{202a}'..='\u{202e}'
        | '\u{2066}'..='\u{2069}')
}

/// The text with a visible mark for each character that must not act.
pub fn visible(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\x7f' => out.push('\u{2421}'),
            // The pictures of the control characters, in their order.
            '\0'..='\x1f' => out.push(char::from_u32(0x2400 + u32::from(c)).unwrap_or('?')),
            c if acts(c) => out.push_str(&format!("\u{27e8}{:x}\u{27e9}", u32::from(c))),
            c => out.push(c),
        }
    }
    out
}

/// The first `max` characters, and `…` when there are more.
pub fn cut(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        None => text.to_owned(),
        Some((at, _)) => format!("{}\u{2026}", &text[..at]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `visible` of `text.ts` says of the same text.
    #[test]
    fn the_marks_are_those_of_the_classic_dashboard() {
        for (text, shown) in [
            ("", ""),
            ("Sales, 2027: 100 % \u{fc}nï", "Sales, 2027: 100 % \u{fc}nï"),
            ("a\tb", "a␉b"),
            ("\x1b[31mred\x1b[0m", "␛[31mred␛[0m"),
            ("one\r\ntwo", "one␍␊two"),
            ("\0", "␀"),
            ("\x1f ", "␟ "),
            ("~\x7f", "~␡"),
            ("\u{80}\u{9f}\u{a0}", "⟨80⟩⟨9f⟩\u{a0}"),
            (
                "The quota is \u{202e}not in force yet.",
                "The quota is ⟨202e⟩not in force yet.",
            ),
            ("  the second\u{202e}", "  the second⟨202e⟩"),
            ("\u{61c}\u{200e}\u{200f}", "⟨61c⟩⟨200e⟩⟨200f⟩"),
            ("\u{202a}\u{2066}\u{2069}", "⟨202a⟩⟨2066⟩⟨2069⟩"),
            // The neighbours of each range are ordinary text.
            (
                "\u{200d}\u{2010}\u{2029}\u{202f}\u{2065}\u{206a}",
                "\u{200d}\u{2010}\u{2029}\u{202f}\u{2065}\u{206a}",
            ),
            // Markup is text.
            (
                "<img src=x onerror=alert(1)>",
                "<img src=x onerror=alert(1)>",
            ),
        ] {
            assert_eq!(visible(text), shown, "{text:?}");
        }
    }

    #[test]
    fn a_long_text_is_cut_by_characters_as_the_classic_dashboard_cuts_it() {
        assert_eq!(cut("four", 4), "four");
        assert_eq!(cut("fours", 4), "four…");
        assert_eq!(cut("", 0), "");
        assert_eq!(cut("a", 0), "…");
        // Characters, not bytes and not the units of JavaScript.
        assert_eq!(cut("ü𝄞ü", 3), "ü𝄞ü");
        assert_eq!(cut("ü𝄞ü", 2), "ü𝄞…");
    }
}
