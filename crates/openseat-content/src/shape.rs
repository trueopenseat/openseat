//! A bound on how deeply the text of a definition nests, checked before
//! the text is parsed.
//!
//! The parser and the evaluator work through an expression by calling
//! themselves once per level, and neither has a limit: a text with some
//! thousand opening brackets, or one sum of some thousand terms, would
//! use up the stack of the thread and end the whole process. This pass
//! reads the characters once, without building anything, and refuses
//! such a text with a message that names the line.
//!
//! It bounds from above, and does not parse: it counts every opening
//! bracket and every operator of an expression that is still open as a
//! level, which is at least as many levels as the parser makes of them.
//! A definition written by hand stays far below the bounds.

/// The most levels one expression may have: the brackets that are open
/// plus the operators of each open bracket's expression. A comma starts
/// the count of its bracket again, since the items of a list are beside
/// each other and not inside each other.
pub(crate) const MAX_EXPRESSION_LEVELS: u32 = 100;

/// The most characters a line may be indented by, outside brackets. A
/// block inside a block is indented by at least one more character.
pub(crate) const MAX_INDENTATION: usize = 100;

/// The most `elif` branches one `if` may have. Each is a level to the
/// parser.
pub(crate) const MAX_ELIF_BRANCHES: u32 = 100;

/// A text that nests too deeply: what to say, and the line, from 1.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct TooDeep {
    pub message: String,
    pub line: u32,
}

const WORD_OPERATORS: [&str; 8] = ["and", "or", "not", "in", "if", "else", "for", "lambda"];

struct Scan {
    line: u32,
    /// The count of each open bracket's expression; the first is the
    /// statement's own.
    levels: Vec<u32>,
    /// The sum of `levels`.
    total: u32,
    /// The `elif` branches seen at each indentation since an `if` there.
    elif: Vec<u32>,
}

impl Scan {
    fn count(&mut self) -> Result<(), TooDeep> {
        *self.levels.last_mut().expect("the statement's own level") += 1;
        self.total += 1;
        if self.total > MAX_EXPRESSION_LEVELS {
            return Err(TooDeep {
                message: format!(
                    "an expression nests more than {MAX_EXPRESSION_LEVELS} levels deep \
                     (brackets inside brackets, or one chain of that many operators); a \
                     definition cannot have one. Split it into several statements"
                ),
                line: self.line,
            });
        }
        Ok(())
    }

    /// The items before and after a comma, and two statements, are beside
    /// each other.
    fn start_again(&mut self) {
        let level = self.levels.last_mut().expect("the statement's own level");
        self.total -= *level;
        *level = 0;
    }
}

/// Refuses a text that nests more deeply than the bounds of this module.
pub(crate) fn check(text: &str) -> Result<(), TooDeep> {
    let bytes = text.as_bytes();
    let mut scan = Scan {
        line: 1,
        levels: vec![0],
        total: 0,
        elif: vec![0; MAX_INDENTATION + 1],
    };
    let mut at = 0;
    // Where a statement may begin: at the start of a line outside
    // brackets.
    let mut line_start = true;
    while at < bytes.len() {
        if line_start {
            line_start = false;
            let begin = at;
            while at < bytes.len() && (bytes[at] == b' ' || bytes[at] == b'\t') {
                at += 1;
            }
            // A line of nothing but space or a comment indents nothing.
            let empty = at >= bytes.len() || matches!(bytes[at], b'\n' | b'\r' | b'#');
            if !empty {
                let indentation = at - begin;
                if indentation > MAX_INDENTATION {
                    return Err(TooDeep {
                        message: format!(
                            "a line is indented by more than {MAX_INDENTATION} characters; \
                             blocks cannot nest that deeply in a definition"
                        ),
                        line: scan.line,
                    });
                }
                let word_end = bytes[at..]
                    .iter()
                    .position(|b| !(b.is_ascii_alphanumeric() || *b == b'_'))
                    .map_or(bytes.len(), |n| at + n);
                match &bytes[at..word_end] {
                    b"if" => scan.elif[indentation] = 0,
                    b"elif" => {
                        scan.elif[indentation] += 1;
                        if scan.elif[indentation] > MAX_ELIF_BRANCHES {
                            return Err(TooDeep {
                                message: format!(
                                    "an `if` has more than {MAX_ELIF_BRANCHES} `elif` \
                                     branches; use a dict to look the value up"
                                ),
                                line: scan.line,
                            });
                        }
                    }
                    _ => {}
                }
            }
            continue;
        }
        let byte = bytes[at];
        match byte {
            b'#' => {
                while at < bytes.len() && bytes[at] != b'\n' {
                    at += 1;
                }
            }
            b'\n' => {
                scan.line += 1;
                at += 1;
                if scan.levels.len() == 1 {
                    scan.start_again();
                    line_start = true;
                }
            }
            b'\\' => {
                // A line that goes on: the next line is not a statement
                // of its own.
                at += 1;
                if bytes.get(at) == Some(&b'\r') {
                    at += 1;
                }
                if bytes.get(at) == Some(&b'\n') {
                    scan.line += 1;
                    at += 1;
                }
            }
            b'\'' | b'"' => {
                let triple = bytes.get(at + 1) == Some(&byte) && bytes.get(at + 2) == Some(&byte);
                at += if triple { 3 } else { 1 };
                loop {
                    match bytes.get(at) {
                        None => break,
                        Some(b'\\') => {
                            if bytes.get(at + 1) == Some(&b'\n') {
                                scan.line += 1;
                            }
                            at += 2;
                        }
                        Some(b'\n') => {
                            scan.line += 1;
                            at += 1;
                            if !triple {
                                // The parser will say that the text does
                                // not end; the line is over for it too.
                                break;
                            }
                        }
                        Some(b) if *b == byte => {
                            if !triple {
                                at += 1;
                                break;
                            }
                            if bytes.get(at + 1) == Some(&byte) && bytes.get(at + 2) == Some(&byte)
                            {
                                at += 3;
                                break;
                            }
                            at += 1;
                        }
                        Some(_) => at += 1,
                    }
                }
            }
            b'(' | b'[' | b'{' => {
                // A level of the expression around it, as a call or an
                // index after another is, and a level of its own.
                scan.count()?;
                scan.levels.push(0);
                at += 1;
            }
            b')' | b']' | b'}' => {
                if scan.levels.len() > 1 {
                    let closed = scan.levels.pop().expect("more than one level");
                    scan.total -= closed;
                }
                at += 1;
            }
            b',' | b';' => {
                scan.start_again();
                at += 1;
            }
            b'+' | b'-' | b'*' | b'/' | b'%' | b'|' | b'&' | b'^' | b'~' | b'<' | b'>' | b'.'
            | b'=' | b'!' | b':' => {
                scan.count()?;
                at += 1;
            }
            b if b.is_ascii_alphanumeric() || b == b'_' => {
                let begin = at;
                while at < bytes.len() && (bytes[at].is_ascii_alphanumeric() || bytes[at] == b'_') {
                    at += 1;
                }
                if WORD_OPERATORS
                    .iter()
                    .any(|word| word.as_bytes() == &bytes[begin..at])
                {
                    scan.count()?;
                }
            }
            _ => at += 1,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(text: &str) -> TooDeep {
        check(text).expect_err("the text is refused")
    }

    #[test]
    fn brackets_inside_brackets_are_bounded_whatever_their_kind() {
        for (open, close) in [("(", ")"), ("[", "]"), ("{1: ", "}")] {
            let fits = format!("x = {}1{}\n", open.repeat(40), close.repeat(40));
            assert_eq!(check(&fits), Ok(()));
            let deep = format!(
                "\n\nx = {}1{}\n",
                open.repeat(100_000),
                close.repeat(100_000)
            );
            let error = refused(&deep);
            assert_eq!(error.line, 3);
            assert!(error.message.contains("levels deep"), "{}", error.message);
        }
    }

    #[test]
    fn one_chain_of_operators_is_bounded_whatever_the_operator() {
        for operator in [
            "+",
            "-",
            " and ",
            " or ",
            "==",
            "<",
            ".a",
            "(1)",
            "[0]",
            " if 1 else ",
            "|",
            "%",
        ] {
            let chain = format!("x = 1{}\n", format!("{operator}1").repeat(100_000));
            assert!(check(&chain).is_err(), "{operator}");
        }
        for prefix in ["-", "not ", "~", "+", "lambda: "] {
            let chain = format!("x = {}1\n", prefix.repeat(100_000));
            assert!(check(&chain).is_err(), "{prefix}");
        }
    }

    #[test]
    fn items_beside_each_other_and_statements_after_each_other_are_not_levels() {
        let list = format!("x = [{}]\n", "a + [b] + f(c), ".repeat(100_000));
        assert_eq!(check(&list), Ok(()));
        let statements = "x = (a + b) * c[0].d\n".repeat(100_000);
        assert_eq!(check(&statements), Ok(()));
        let one_line = format!("{}\n", "x = a + b; ".repeat(100_000));
        assert_eq!(check(&one_line), Ok(()));
        let dict = format!("x = {{{}}}\n", "\"k\": [1, 2] + y,\n    ".repeat(50_000));
        assert_eq!(check(&dict), Ok(()));
    }

    #[test]
    fn what_stands_in_a_text_or_a_comment_is_not_counted() {
        let brackets = "(".repeat(1000);
        for text in [
            format!("x = \"{brackets}\"\n"),
            format!("x = '{brackets} \\' {brackets}'\n"),
            format!("x = \"\"\"{brackets}\n\"{brackets}\n\"\"\"\n"),
            format!("x = 1 # {brackets}\n"),
            format!("# {brackets}\nx = r\"\\\"{brackets}\"\n"),
        ] {
            assert_eq!(check(&text), Ok(()), "{}", &text[..20]);
        }
        // And after such a text the count goes on.
        let after = format!("x = \"(\" + {}1\n", "(".repeat(200));
        assert!(check(&after).is_err());
    }

    #[test]
    fn the_levels_of_open_brackets_add_up() {
        // Sixty brackets, and in the innermost a chain of sixty.
        let text = format!(
            "x = {}1{}{}\n",
            "(".repeat(60),
            "+1".repeat(60),
            ")".repeat(60)
        );
        assert!(check(&text).is_err());
        // A chain that is closed no longer counts.
        let text = format!(
            "x = [({}), ({})]\n",
            "1+".repeat(60) + "1",
            "1+".repeat(60) + "1"
        );
        assert_eq!(check(&text), Ok(()));
    }

    #[test]
    fn blocks_inside_blocks_are_bounded_by_their_indentation() {
        let mut text = String::from("def f():\n");
        for depth in 1..=1000 {
            text.push_str(&format!("{}if x:\n", " ".repeat(depth)));
        }
        let error = refused(&text);
        assert_eq!(error.line, 102);
        assert!(error.message.contains("indented"), "{}", error.message);
        // Inside brackets a line may stand anywhere.
        let inside = format!("x = [\n{}1,\n]\n", " ".repeat(500));
        assert_eq!(check(&inside), Ok(()));
        // As may a line of nothing, or a comment.
        let blank = format!("x = 1\n{}\n{}# far\n", " ".repeat(500), "\t".repeat(500));
        assert_eq!(check(&blank), Ok(()));
    }

    #[test]
    fn the_branches_of_one_if_are_bounded_and_an_if_inside_does_not_hide_them() {
        let mut text = String::from("def f(x):\n    if x == 0:\n        pass\n");
        for n in 0..100_000 {
            text.push_str(&format!(
                "    elif x == {n}:\n        if x:\n            pass\n"
            ));
        }
        let error = refused(&text);
        assert!(error.message.contains("`elif`"), "{}", error.message);
        // Two `if`s after each other each have their own.
        let mut text = String::from("def f(x):\n");
        for _ in 0..50 {
            text.push_str("    if x == 0:\n        pass\n");
            for n in 0..90 {
                text.push_str(&format!("    elif x == {n}:\n        pass\n"));
            }
        }
        assert_eq!(check(&text), Ok(()));
    }

    #[test]
    fn a_text_that_ends_in_the_middle_is_left_to_the_parser() {
        for text in ["x = (", "x = \"", "x = '''", "x = 1 \\", "))))", "x = 1 +"] {
            assert_eq!(check(text), Ok(()), "{text}");
        }
    }
}
