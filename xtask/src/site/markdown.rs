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
    let mut out = String::new();
    for (i, &(c, code)) in chars.iter().enumerate() {
        if c == '_' && !code {
            // Emphasis: an underscore at the edge of a word.
            let before = i
                .checked_sub(1)
                .and_then(|j| chars.get(j))
                .is_some_and(|p| p.0.is_alphanumeric());
            let after = chars.get(i + 1).is_some_and(|n| n.0.is_alphanumeric());
            if !(before && after) {
                continue;
            }
        }
        if c.is_alphabetic() || c.is_numeric() || c == '_' || c == '-' {
            out.extend(c.to_lowercase());
        } else if c == ' ' {
            out.push('-');
        }
    }
    out
}

/// The text of inline Markdown as a reader sees it: links give their text,
/// tags go, code spans keep their text. The flag marks code.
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
            out.push((cs[i + 1], false));
            i += 2;
            continue;
        }
        if c == '<'
            && cs
                .get(i + 1)
                .is_some_and(|n| n.is_ascii_alphabetic() || *n == '/')
            && let Some(off) = cs[i..].iter().position(|&x| x == '>')
        {
            i += off + 1;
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
    if j >= cs.len() || cs.get(j + 1) != Some(&'(') {
        return None;
    }
    let close = cs[j + 2..].iter().position(|&x| x == ')')?;
    Some((j, j + 2 + close + 1))
}

/// The ATX headings outside fenced blocks, with their GitHub ids; a repeated
/// id gets `-1`, `-2` in document order.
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
pub fn with_ids(md: &str) -> String {
    let hs = headings(md);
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

/// The shortcodes the gatherer writes itself.
const OWN_SHORTCODES: &[&str] = &["callout"];

/// A `{{ name(` or `{% name(` that is not the gatherer's own would be run by
/// Zola. It becomes Zola's escaped form, which shows the text. This is done
/// everywhere, code blocks included, because Zola reads shortcodes there.
pub fn escape_shortcodes(md: &str) -> String {
    let mut out = String::with_capacity(md.len());
    let mut rest = md;
    while let Some(pos) = rest.find('{') {
        out.push_str(&rest[..pos]);
        let here = &rest[pos..];
        let (close, open_len) = match here.as_bytes().get(1) {
            Some(b'{') => ("}}", 2),
            Some(b'%') => ("%}", 2),
            _ => {
                out.push('{');
                rest = &here[1..];
                continue;
            }
        };
        let after = &here[open_len..];
        let name_part = after.trim_start();
        let name: String = name_part
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        let is_call = !name.is_empty()
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && name_part[name.len()..].trim_start().starts_with('(');
        if is_call
            && !OWN_SHORTCODES.contains(&name.as_str())
            && let Some(end) = after.find(close)
        {
            let inner = after[..end].trim();
            let opener = &here[..open_len];
            out.push_str(&format!("{opener}/* {inner} */{close}"));
            rest = &after[end + close.len()..];
            continue;
        }
        out.push_str(&here[..open_len]);
        rest = after;
    }
    out.push_str(rest);
    out
}
