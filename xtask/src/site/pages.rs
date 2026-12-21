//! The pages made from the README, the changelog and the example
//! configuration, which are not documents of `docs/`.

use super::markdown::{fenced_lines, github_id, headings};

/// A part of a file: its text, and the line (counted from 0) where the text
/// begins, so that a problem found in it can name the line of the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Piece {
    pub heading: String,
    /// The line of the heading.
    pub heading_line: usize,
    pub text: String,
    pub line: usize,
}

/// The README split in its lead and its `## ` sections.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Readme {
    /// The first paragraph after the `# ` title.
    pub lead: String,
    /// Each `## ` heading and the text below it, up to the next one.
    pub sections: Vec<(String, String)>,
}

/// One version of the changelog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangelogPage {
    pub version: String,
    pub slug: String,
    pub body: String,
}

/// The text of `lines[from..to]` without blank lines at either end, and the
/// line where it begins.
fn trimmed(lines: &[&str], from: usize, to: usize) -> (String, usize) {
    let mut a = from;
    let mut b = to;
    while a < b && lines[a].trim().is_empty() {
        a += 1;
    }
    while b > a && lines[b - 1].trim().is_empty() {
        b -= 1;
    }
    (lines[a..b].join("\n"), a)
}

/// The `## ` sections of a document, outside fenced blocks.
pub fn sections(md: &str) -> Vec<Piece> {
    let lines: Vec<&str> = md.lines().collect();
    let fenced = fenced_lines(md);
    let starts: Vec<(usize, String)> = lines
        .iter()
        .enumerate()
        .filter(|(n, l)| !fenced[*n] && l.starts_with("## "))
        .map(|(n, l)| (n, l[3..].trim().trim_end_matches('#').trim().to_owned()))
        .collect();
    let mut out = Vec::new();
    for (i, (at, heading)) in starts.iter().enumerate() {
        let end = starts.get(i + 1).map_or(lines.len(), |(n, _)| *n);
        let (text, line) = trimmed(&lines, at + 1, end);
        out.push(Piece {
            heading: heading.clone(),
            heading_line: *at,
            text,
            line,
        });
    }
    out
}

/// The first paragraph after the `# ` title (or from the top when there is
/// none): the text up to the first blank line, and where it begins.
pub fn lead(md: &str) -> Piece {
    let lines: Vec<&str> = md.lines().collect();
    let fenced = fenced_lines(md);
    let title = lines
        .iter()
        .enumerate()
        .find(|(n, l)| !fenced[*n] && l.starts_with("# "));
    let from = title.map_or(0, |(n, _)| n + 1);
    let mut a = from;
    while a < lines.len() && lines[a].trim().is_empty() {
        a += 1;
    }
    let mut b = a;
    while b < lines.len() && !lines[b].trim().is_empty() && !lines[b].starts_with('#') {
        b += 1;
    }
    Piece {
        heading: title
            .map(|(_, l)| l[2..].trim().to_owned())
            .unwrap_or_default(),
        heading_line: title.map_or(0, |(n, _)| n),
        text: lines[a..b].join("\n"),
        line: a,
    }
}

#[cfg(test)]
pub fn readme(md: &str) -> Readme {
    Readme {
        lead: lead(md).text,
        sections: sections(md)
            .into_iter()
            .map(|p| (p.heading, p.text))
            .collect(),
    }
}

/// The slug of a changelog heading: `unreleased`, or the version with its
/// dots as `-`.
fn slug(heading: &str) -> String {
    let word = heading
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_matches(['[', ']']);
    let mut out = String::new();
    for c in word.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_matches('-').to_owned()
}

/// One page for each `## ` section of the changelog, each with its line.
pub fn changelog_parts(md: &str) -> Vec<(ChangelogPage, usize, usize)> {
    sections(md)
        .into_iter()
        .map(|p| {
            (
                ChangelogPage {
                    slug: slug(&p.heading),
                    version: p.heading,
                    body: p.text,
                },
                p.line,
                p.heading_line,
            )
        })
        .collect()
}

#[cfg(test)]
pub fn changelog(md: &str) -> Vec<ChangelogPage> {
    changelog_parts(md).into_iter().map(|(p, _, _)| p).collect()
}

/// A `### ` group of a changelog version: its title and its lines in the
/// file, from the heading to the next group (`end` is exclusive).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    pub heading: String,
    pub start: usize,
    pub end: usize,
}

/// The text of one changelog version cut at its `### ` headings: what comes
/// before the first one, and each group. `base` is the line of the
/// version's text in the file, so that each piece has its line there.
pub fn subsections(body: &str, base: usize) -> (Piece, Vec<Group>) {
    let lines: Vec<&str> = body.lines().collect();
    let fenced = fenced_lines(body);
    let starts: Vec<usize> = (0..lines.len())
        .filter(|&n| !fenced[n] && lines[n].starts_with("### "))
        .collect();
    let (text, line) = trimmed(&lines, 0, starts.first().copied().unwrap_or(lines.len()));
    let intro = Piece {
        heading: String::new(),
        heading_line: base,
        text,
        line: base + line,
    };
    let groups = starts
        .iter()
        .enumerate()
        .map(|(i, at)| Group {
            heading: lines[*at][4..].trim().to_owned(),
            start: base + at,
            end: base + starts.get(i + 1).copied().unwrap_or(lines.len()),
        })
        .collect();
    (intro, groups)
}

/// The size of `text` gzipped, in bytes.
pub fn gzipped_len(text: &str) -> usize {
    use std::io::Write;
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    // Writing to a vector does not fail.
    let _ = enc.write_all(text.as_bytes());
    enc.finish().map_or(usize::MAX, |v| v.len())
}

/// The first `n` `### ` titles of the first `## ` section, each with its id
/// as GitHub gives it in the whole file.
pub fn newest(md: &str, n: usize) -> Vec<(String, String)> {
    let all = headings(md);
    let Some(first) = all.iter().position(|h| h.level == 2) else {
        return Vec::new();
    };
    all[first + 1..]
        .iter()
        .take_while(|h| h.level != 2)
        .filter(|h| h.level == 3)
        .take(n)
        .map(|h| (h.text.clone(), h.id.clone()))
        .collect()
}

/// Every heading of the text one level up (`###` is `##`), outside fenced
/// blocks. The lines stay where they are.
pub fn demote_headings(md: &str) -> String {
    let fenced = fenced_lines(md);
    let mut out = String::with_capacity(md.len());
    for (n, line) in md.lines().enumerate() {
        if !fenced[n] && line.starts_with("###") && line.trim_start_matches('#').starts_with(' ') {
            out.push_str(&line[1..]);
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    out
}

/// A table line of the example configuration: `[t]`, `[[t]]`, or the same
/// after `#` and spaces, with nothing after the closing bracket(s). Gives
/// the name and whether it is an array of tables.
fn table_line(line: &str) -> Option<(String, bool)> {
    let t = line.trim_end();
    let t = match t.strip_prefix('#') {
        Some(c) => c.trim_start(),
        None => t,
    };
    let (inner, array) = if let Some(i) = t.strip_prefix("[[") {
        (i.strip_suffix("]]")?, true)
    } else {
        (t.strip_prefix('[')?.strip_suffix(']')?, false)
    };
    let name_ok = !inner.is_empty()
        && inner
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
    name_ok.then(|| (inner.to_owned(), array))
}

/// The example configuration as Markdown: one `## ` for each table name,
/// from the `[t]` and `[[t]]` lines and the commented ones, with the
/// lines of each in a `toml` fence. A table name that comes again adds its
/// lines to its first section.
pub fn hub_toml(example: &str) -> String {
    // (heading, lines)
    let mut blocks: Vec<(String, Vec<String>)> = Vec::new();
    let mut current: Option<usize> = None;
    for line in example.lines() {
        if let Some((name, array)) = table_line(line) {
            let heading = if array {
                format!("`[[{name}]]`")
            } else {
                format!("`[{name}]`")
            };
            let at = blocks.iter().position(|(h, _)| *h == heading);
            let at = match at {
                Some(i) => {
                    blocks[i].1.push(String::new());
                    i
                }
                None => {
                    blocks.push((heading, Vec::new()));
                    blocks.len() - 1
                }
            };
            current = Some(at);
        }
        if let Some(i) = current {
            blocks[i].1.push(line.to_owned());
        }
    }
    let mut out = String::new();
    for (heading, mut lines) in blocks {
        while lines.last().is_some_and(|l| l.trim().is_empty()) {
            lines.pop();
        }
        out.push_str(&format!("## {heading}\n\n```toml\n"));
        for l in lines {
            out.push_str(&l);
            out.push('\n');
        }
        out.push_str("```\n\n");
    }
    out
}

/// The id of a README section's heading, as its page name.
pub fn section_slug(heading: &str) -> String {
    github_id(heading)
}
