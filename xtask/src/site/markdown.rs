//! Reading and rewriting the Markdown of the documents: the heading ids
//! GitHub gives, fenced blocks, alerts and shortcodes.

/// Which lines of a document are inside a fenced block (the fence lines
/// themselves count). A fence is three or more backquotes or tildes at any
/// indentation (a fence in a list item is indented); it is closed by the
/// same character, at least as many times, with nothing after it.
pub fn fenced_lines(md: &str) -> Vec<bool> {
    let mut open: Option<(char, usize)> = None;
    let mut out = Vec::new();
    for line in md.lines() {
        let t = line.trim_start();
        let c = t.chars().next();
        let run = c.map_or(0, |c| t.chars().take_while(|&x| x == c).count());
        let fence_char = matches!(c, Some('`' | '~')) && run >= 3;
        match open {
            Some((oc, ol)) => {
                out.push(true);
                if fence_char && c == Some(oc) && run >= ol && t[run..].trim().is_empty() {
                    open = None;
                }
            }
            None => {
                // A backquote fence's info string holds no backquote.
                if let (true, Some(c)) = (fence_char, c)
                    && (c == '~' || !t[run..].contains('`'))
                {
                    open = Some((c, run));
                    out.push(true);
                    continue;
                }
                out.push(false);
            }
        }
    }
    out
}

/// One ATX heading of a document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Heading {
    /// The line, counted from 0.
    pub line: usize,
    pub level: u8,
    pub text: String,
    pub id: String,
}

/// The id GitHub gives a heading with this text.
pub fn github_id(text: &str) -> String {
    let chars: Vec<(char, bool)> = plain_text(text.trim());
    let removed = emphasis_underscores(&chars);
    let mut out = String::new();
    for (i, &(c, _)) in chars.iter().enumerate() {
        if removed[i] {
            continue;
        }
        if c.is_alphabetic() || c.is_numeric() || is_mark(c) || c == '_' || c == '-' {
            out.extend(c.to_lowercase());
        } else if c == ' ' {
            out.push('-');
        }
    }
    out
}

/// A combining mark, which GitHub keeps (`\p{Word}`). The main blocks only.
fn is_mark(c: char) -> bool {
    matches!(u32::from(c),
        0x0300..=0x036F | 0x0483..=0x0489 | 0x0591..=0x05C7 | 0x0610..=0x061A
        | 0x064B..=0x065F | 0x0670 | 0x06D6..=0x06DC | 0x0900..=0x0903
        | 0x093A..=0x093C | 0x093E..=0x094F | 0x0951..=0x0957 | 0x0E31
        | 0x0E34..=0x0E3A | 0x0E47..=0x0E4E | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF
        | 0x20D0..=0x20FF | 0x3099..=0x309A | 0xFE00..=0xFE0F | 0xFE20..=0xFE2F)
}

/// Which underscores are emphasis delimiters, by CommonMark's flanking rule:
/// `snake__case` has none, `_em_` has two. An underscore that code or an
/// escape produced, or that no other one closes, is text.
fn emphasis_underscores(chars: &[(char, bool)]) -> Vec<bool> {
    let class = |c: Option<char>| match c {
        None => 0, // the edge counts as white space
        Some(c) if c.is_whitespace() => 0,
        Some(c) if c.is_alphanumeric() => 2,
        Some(_) => 1, // punctuation
    };
    let mut removed = vec![false; chars.len()];
    // Open runs: (start, length still open).
    let mut stack: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != ('_', false) {
            i += 1;
            continue;
        }
        let start = i;
        while i < chars.len() && chars[i] == ('_', false) {
            i += 1;
        }
        let len = i - start;
        let prev = class(start.checked_sub(1).map(|j| chars[j].0));
        let next = class(chars.get(i).map(|c| c.0));
        let left = next != 0 && (next != 1 || prev != 2);
        let right = prev != 0 && (prev != 1 || next != 2);
        let can_open = left && (!right || prev == 1);
        let can_close = right && (!left || next == 1);
        let mut remaining = len;
        if can_close {
            let mut from = start;
            while remaining > 0 {
                let Some(top) = stack.last_mut() else { break };
                let k = remaining.min(top.1);
                for n in 0..k {
                    removed[top.0 + top.1 - 1 - n] = true;
                    removed[from + n] = true;
                }
                from += k;
                remaining -= k;
                top.1 -= k;
                if top.1 == 0 {
                    stack.pop();
                }
            }
        }
        if can_open && remaining > 0 {
            stack.push((start + (len - remaining), remaining));
        }
    }
    removed
}

/// The text of inline Markdown as a reader sees it: links give their text,
/// images give none, tags go, autolinks and code spans keep their text,
/// entities are decoded. The flag marks text that is never emphasis (code,
/// escapes, entities).
fn plain_text(s: &str) -> Vec<(char, bool)> {
    let cs: Vec<char> = s.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < cs.len() {
        let c = cs[i];
        if c == '`' {
            let run = cs[i..].iter().take_while(|&&x| x == '`').count();
            if let Some(end) = closing_run(&cs, i + run, run) {
                out.extend(cs[i + run..end].iter().map(|&x| (x, true)));
                i = end + run;
                continue;
            }
            // No closing run: the backquotes are plain text.
            out.extend(cs[i..i + run].iter().map(|&x| (x, false)));
            i += run;
            continue;
        }
        if c == '\\' && i + 1 < cs.len() && cs[i + 1].is_ascii_punctuation() {
            out.push((cs[i + 1], true));
            i += 2;
            continue;
        }
        if c == '&'
            && let Some((decoded, len)) = entity(&cs[i..])
        {
            out.push((decoded, true));
            i += len;
            continue;
        }
        if c == '<'
            && let Some(off) = cs[i..].iter().position(|&x| x == '>')
        {
            let inner: String = cs[i + 1..i + off].iter().collect();
            let auto = !inner.contains(char::is_whitespace)
                && (inner.contains('@')
                    || inner.split_once(':').is_some_and(|(s, _)| {
                        s.len() >= 2
                            && s.chars()
                                .all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c))
                    }));
            if auto {
                out.extend(inner.chars().map(|x| (x, true)));
                i += off + 1;
                continue;
            }
            if cs
                .get(i + 1)
                .is_some_and(|n| n.is_ascii_alphabetic() || *n == '/')
            {
                i += off + 1;
                continue;
            }
        }
        if c == '!'
            && cs.get(i + 1) == Some(&'[')
            && let Some((_, after)) = link_at(&cs, i + 1)
        {
            i = after;
            continue;
        }
        if c == '['
            && let Some((inner_end, after)) = link_at(&cs, i)
        {
            let inner: String = cs[i + 1..inner_end].iter().collect();
            out.extend(plain_text(&inner));
            i = after;
            continue;
        }
        out.push((c, false));
        i += 1;
    }
    out
}

/// An entity at the start of `cs`: the character and the length.
fn entity(cs: &[char]) -> Option<(char, usize)> {
    let end = cs.iter().take(12).position(|&c| c == ';')?;
    let body: String = cs[1..end].iter().collect();
    let decoded = if let Some(num) = body.strip_prefix('#') {
        let code = match num.strip_prefix(['x', 'X']) {
            Some(hex) => u32::from_str_radix(hex, 16).ok()?,
            None => num.parse().ok()?,
        };
        char::from_u32(code)?
    } else {
        match body.as_str() {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "apos" => '\'',
            "nbsp" => '\u{a0}',
            "copy" => '\u{a9}',
            "eacute" => '\u{e9}',
            "uuml" => '\u{fc}',
            _ => return None,
        }
    };
    Some((decoded, end + 1))
}

/// The start of the next run of exactly `run` backquotes at or after `from`.
fn closing_run(cs: &[char], from: usize, run: usize) -> Option<usize> {
    let mut i = from;
    while i < cs.len() {
        if cs[i] == '`' {
            let n = cs[i..].iter().take_while(|&&x| x == '`').count();
            if n == run {
                return Some(i);
            }
            i += n;
        } else {
            i += 1;
        }
    }
    None
}

/// `[text](url)` at `i`: where the text ends and where the link ends.
fn link_at(cs: &[char], i: usize) -> Option<(usize, usize)> {
    let mut depth = 0usize;
    let mut j = i;
    while j < cs.len() {
        match cs[j] {
            '\\' => j += 1,
            '[' => depth += 1,
            ']' => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            _ => {}
        }
        j += 1;
    }
    if j >= cs.len() {
        return None;
    }
    match cs.get(j + 1) {
        Some('(') => {
            let close = cs[j + 2..].iter().position(|&x| x == ')')?;
            Some((j, j + 2 + close + 1))
        }
        // A reference link, `[text][label]` or `[text][]`.
        Some('[') => {
            let close = cs[j + 2..].iter().position(|&x| x == ']')?;
            Some((j, j + 2 + close + 1))
        }
        _ => None,
    }
}

/// The ATX headings outside fenced blocks, with their GitHub ids; a repeated
/// id gets `-1`, `-2` in document order. A heading inside a quote or a list
/// item (it does not start the line) is not read, so it gets no id.
pub fn headings(md: &str) -> Vec<Heading> {
    let fenced = fenced_lines(md);
    let mut seen: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    let mut out = Vec::new();
    for (n, line) in md.lines().enumerate() {
        if fenced[n] {
            continue;
        }
        let Some((level, text)) = atx(line) else {
            continue;
        };
        let base = github_id(&text);
        let count = seen.entry(base.clone()).or_insert(0);
        let id = if *count == 0 {
            base
        } else {
            format!("{base}-{count}")
        };
        *count += 1;
        out.push(Heading {
            line: n,
            level,
            text,
            id,
        });
    }
    out
}

/// A line that is an ATX heading: its level and its text.
fn atx(line: &str) -> Option<(u8, String)> {
    let indent = line.len() - line.trim_start_matches(' ').len();
    if indent > 3 {
        return None;
    }
    let t = &line[indent..];
    let level = t.chars().take_while(|&c| c == '#').count();
    if !(1..=6).contains(&level) {
        return None;
    }
    let rest = &t[level..];
    if !rest.is_empty() && !rest.starts_with([' ', '\t']) {
        return None;
    }
    let mut text = rest.trim();
    // A closing sequence of hashes, after a space.
    let stripped = text.trim_end_matches('#');
    if stripped.len() != text.len() && (stripped.is_empty() || stripped.ends_with([' ', '\t'])) {
        text = stripped.trim_end();
    }
    Some((u8::try_from(level).ok()?, text.to_owned()))
}

/// The text of the first `# ` heading.
pub fn first_title(md: &str) -> Option<String> {
    headings(md)
        .into_iter()
        .find(|h| h.level == 1)
        .map(|h| h.text)
}

/// The document with ` {#id}` after each heading. The first `# ` heading is
/// removed: it becomes the page's title.
/// With `given`, the ids are those, in order: the ids the headings have in a
/// larger file, which `md` is a part of. Without it, GitHub's ids of `md`.
pub fn with_ids_using(md: &str, given: Option<&[String]>) -> String {
    let mut hs = headings(md);
    if let Some(given) = given {
        for (h, id) in hs.iter_mut().zip(given) {
            h.id.clone_from(id);
        }
    }
    let first_h1 = hs.iter().find(|h| h.level == 1).map(|h| h.line);
    let mut out = String::with_capacity(md.len());
    for (n, line) in md.lines().enumerate() {
        if Some(n) == first_h1 {
            continue;
        }
        out.push_str(line);
        if let Some(h) = hs.iter().find(|h| h.line == n) {
            out.push_str(" {#");
            out.push_str(&h.id);
            out.push('}');
        }
        out.push('\n');
    }
    out
}

/// GitHub alert blocks as the theme's callout shortcode.
pub fn alerts_to_callouts(md: &str) -> String {
    let fenced = fenced_lines(md);
    let lines: Vec<&str> = md.lines().collect();
    let mut out = String::with_capacity(md.len());
    let mut n = 0;
    while n < lines.len() {
        let kind = if fenced[n] {
            None
        } else {
            alert_open(lines[n])
        };
        let Some(call) = kind else {
            out.push_str(lines[n]);
            out.push('\n');
            n += 1;
            continue;
        };
        out.push_str(&format!("{{% callout({call}) %}}\n"));
        n += 1;
        while n < lines.len() && !fenced[n] && lines[n].starts_with('>') {
            let body = &lines[n][1..];
            out.push_str(body.strip_prefix(' ').unwrap_or(body));
            out.push('\n');
            n += 1;
        }
        out.push_str("{% end %}\n");
    }
    out
}

/// The arguments of the callout for a line `> [!KIND]` at column 0.
fn alert_open(line: &str) -> Option<&'static str> {
    let word = line.strip_prefix("> [!")?.trim_end().strip_suffix(']')?;
    Some(match word {
        "NOTE" => "kind=\"note\"",
        "TIP" => "kind=\"tip\"",
        "IMPORTANT" => "kind=\"note\", title=\"Important\"",
        "WARNING" => "kind=\"warning\"",
        "CAUTION" => "kind=\"danger\"",
        _ => return None,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Token {
    /// `{{ name(...) }}`
    Inline,
    /// `{% name(...) %}`
    Open,
    /// `{% end %}`
    End,
}

/// The shortcode token at the start of `here` (which begins with `{`): its
/// kind, the length of its opener and closer, and its total length. Only
/// what Zola reads as a shortcode counts: a name, `(`, then either nothing or
/// keyword arguments (`key=value`), then `)`. A call with positional
/// arguments, such as `{{ hashFiles('x') }}`, or a value that is not a
/// literal, such as `{{ f(a=x.y) }}`, is plain text to Zola.
fn shortcode_at(here: &str) -> Option<(Token, usize)> {
    let (close, inline) = match here.as_bytes().get(1)? {
        b'{' => ("}}", true),
        b'%' => ("%}", false),
        _ => return None,
    };
    let after = &here[2..];
    let end = after.find(close)?;
    let inner = &after[..end];
    let total = 2 + end + close.len();
    let t = inner.trim();
    if !inline && t == "end" {
        return Some((Token::End, total));
    }
    let name_len = t
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(t.len());
    let name = &t[..name_len];
    if name.is_empty() || name.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    let args = t[name_len..].trim_start().strip_prefix('(')?;
    let args = args.trim_end().strip_suffix(')')?.trim();
    if !literal_args(args) {
        return None;
    }
    let kind = if inline { Token::Inline } else { Token::Open };
    Some((kind, total))
}

/// Whether `args` is a list of `key=value` with a literal value: a string,
/// a number, a boolean or a list of literals. Anything else (`a=x.y`, a bare
/// word) is not a shortcode call to Zola.
fn literal_args(args: &str) -> bool {
    let mut rest = args.trim();
    while !rest.is_empty() {
        let key_len = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(rest.len());
        let after = rest[key_len..].trim_start();
        if key_len == 0 || !after.starts_with('=') || after.starts_with("==") {
            return false;
        }
        let value = after[1..].trim_start();
        let Some(n) = literal(value) else {
            return false;
        };
        rest = value[n..].trim_start();
        match rest.strip_prefix(',') {
            Some(r) => rest = r.trim_start(),
            None => return rest.is_empty(),
        }
    }
    true
}

/// The length of the literal at the start of `s`: a quoted string, a
/// boolean, a number, or a list of literals.
fn literal(s: &str) -> Option<usize> {
    let first = s.chars().next()?;
    match first {
        '"' | '\'' | '`' => Some(1 + s[1..].find(first)? + 1),
        '[' => {
            let mut at = 1;
            loop {
                let rest = s[at..].trim_start();
                at = s.len() - rest.len();
                if rest.starts_with(']') {
                    return Some(at + 1);
                }
                at += literal(rest)?;
                let rest = s[at..].trim_start();
                at = s.len() - rest.len();
                if rest.starts_with(',') {
                    at += 1;
                } else if !rest.starts_with(']') {
                    return None;
                }
            }
        }
        _ => {
            let end = s
                .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-' | '+')))
                .unwrap_or(s.len());
            let word = &s[..end];
            let number = word.strip_prefix('-').unwrap_or(word);
            let is_number = number.starts_with(|c: char| c.is_ascii_digit())
                && number
                    .chars()
                    .all(|c| c.is_ascii_digit() || matches!(c, '.' | 'e' | 'E' | '-' | '+'));
            (word == "true" || word == "false" || is_number).then_some(end)
        }
    }
}

/// A `{{ name(...) }}` or `{% name(...) %}` in a document would be run by
/// Zola; it becomes Zola's escaped form, which shows the text. A block
/// shortcode's `{% end %}` is escaped with it. This is done everywhere, code
/// blocks included, because Zola reads shortcodes there. A lone `{% end %}`,
/// or an opener with no `{% end %}`, is a problem, with its 1-based line.
pub fn escape_shortcodes(md: &str) -> Result<String, Vec<String>> {
    let mut tokens: Vec<(usize, usize, Token)> = Vec::new(); // (start, length, kind)
    let mut pos = 0;
    while let Some(i) = md[pos..].find('{') {
        let start = pos + i;
        match shortcode_at(&md[start..]) {
            Some((kind, total)) => {
                tokens.push((start, total, kind));
                pos = start + total;
            }
            None => pos = start + 1,
        }
    }
    let line = |at: usize| md[..at].matches('\n').count() + 1;
    let mut problems = Vec::new();
    let mut open: Vec<usize> = Vec::new();
    for &(start, _, kind) in &tokens {
        match kind {
            Token::Open => open.push(start),
            Token::End => {
                if open.pop().is_none() {
                    problems.push(format!(
                        "{}: a `{{% end %}}` closes no shortcode",
                        line(start)
                    ));
                }
            }
            Token::Inline => {}
        }
    }
    for start in open {
        problems.push(format!(
            "{}: a block shortcode is opened and never closed with `{{% end %}}`",
            line(start)
        ));
    }
    if !problems.is_empty() {
        return Err(problems);
    }
    let mut out = String::with_capacity(md.len());
    let mut at = 0;
    for (start, total, _) in tokens {
        out.push_str(&md[at..start]);
        let t = &md[start..start + total];
        out.push_str(&t[..2]);
        out.push_str("/*");
        out.push_str(&t[2..total - 2]);
        out.push_str("*/");
        out.push_str(&t[total - 2..]);
        at = start + total;
    }
    out.push_str(&md[at..]);
    Ok(out)
}

/// Runs of blank lines outside fenced blocks become one blank line.
pub fn collapse_blank_lines(md: &str) -> String {
    let fenced = fenced_lines(md);
    let mut out = String::with_capacity(md.len());
    let mut blank = false;
    for (n, line) in md.lines().enumerate() {
        let is_blank = !fenced[n] && line.trim().is_empty();
        if is_blank && blank {
            continue;
        }
        blank = is_blank;
        out.push_str(line);
        out.push('\n');
    }
    out
}
