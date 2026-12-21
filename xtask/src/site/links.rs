//! Rewriting the relative links of the documents into Zola's internal
//! links, and failing on a link to a file or a heading that does not exist.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

/// One gathered page of a source file: its Zola path and its heading ids
/// (`None`: the ids are not known, so an anchor is not checked).
struct Page {
    zola_path: String,
    ids: Option<BTreeSet<String>>,
}

/// Where each source file went.
pub struct PageMap {
    root: PathBuf,
    pages: BTreeMap<PathBuf, Vec<Page>>,
}

impl PageMap {
    /// `root` is the repository, used to see that a linked file exists.
    pub fn new(root: &Path) -> Self {
        PageMap {
            root: root.to_path_buf(),
            pages: BTreeMap::new(),
        }
    }

    /// A source file that became the page `zola_path` (`section/page.md`).
    /// A source may become several pages (the README's sections).
    pub fn insert(&mut self, source: &Path, zola_path: &str, ids: BTreeSet<String>) {
        self.pages
            .entry(source.to_path_buf())
            .or_default()
            .push(Page {
                zola_path: zola_path.to_owned(),
                ids: Some(ids),
            });
    }

    /// A source file that is only an alias of the page `zola_path`.
    pub fn insert_alias(&mut self, source: &Path, zola_path: &str) {
        self.pages
            .entry(source.to_path_buf())
            .or_default()
            .push(Page {
                zola_path: zola_path.to_owned(),
                ids: None,
            });
    }

    /// Rewrites the inline links, the reference definitions and the images of
    /// `md`, which is the file `from`. `outside` gives the address of a file
    /// that is not gathered (and of a README anchor that is not a gathered
    /// section); its last argument is true for an image, which wants the raw
    /// file. A problem names the 1-based line of `md`, so `md` must still be
    /// the document's own text, with its lines in their places.
    pub fn rewrite(
        &self,
        md: &str,
        from: &Path,
        outside: &dyn Fn(&Path, Option<&str>, bool) -> String,
    ) -> Result<String, Vec<String>> {
        let fenced = super::markdown::fenced_lines(md);
        let mut problems = Vec::new();
        let mut out = String::with_capacity(md.len());
        // A paragraph: code spans may run over its line ends.
        let mut para = String::new();
        let mut para_line = 1;
        for (n, line) in md.lines().enumerate() {
            let def = if fenced[n] {
                None
            } else {
                ref_definition(line)
            };
            if fenced[n] || line.trim().is_empty() || def.is_some() {
                self.rewrite_para(&para, para_line, from, outside, &mut out, &mut problems);
                para.clear();
                match def {
                    Some((head, dest, tail)) => {
                        out.push_str(head);
                        match self.map_link(dest, from, n + 1, false, outside) {
                            Ok(new) => out.push_str(&new),
                            Err(p) => {
                                problems.push(p);
                                out.push_str(dest);
                            }
                        }
                        out.push_str(tail);
                    }
                    None => out.push_str(line),
                }
                out.push('\n');
            } else {
                if para.is_empty() {
                    para_line = n + 1;
                }
                para.push_str(line);
                para.push('\n');
            }
        }
        self.rewrite_para(&para, para_line, from, outside, &mut out, &mut problems);
        if problems.is_empty() {
            Ok(out)
        } else {
            Err(problems)
        }
    }

    fn rewrite_para(
        &self,
        text: &str,
        first_line: usize,
        from: &Path,
        outside: &dyn Fn(&Path, Option<&str>, bool) -> String,
        out: &mut String,
        problems: &mut Vec<String>,
    ) {
        let mut rest = text;
        let mut line = first_line;
        while !rest.is_empty() {
            // The text up to the next code span, and the code span itself.
            let (plain, code, after) = split_code(rest);
            let mut p = plain;
            let mut done = String::new();
            while let Some(i) = p.find("](") {
                done.push_str(&p[..i + 2]);
                let image = is_image(&done[..done.len() - 2]);
                let dest_and_rest = &p[i + 2..];
                let end = dest_and_rest
                    .find([')', ' ', '\t', '\n'])
                    .unwrap_or(dest_and_rest.len());
                let dest = &dest_and_rest[..end];
                let at = line + done.matches('\n').count();
                match self.map_link(dest, from, at, image, outside) {
                    Ok(new) => done.push_str(&new),
                    Err(problem) => {
                        problems.push(problem);
                        done.push_str(dest);
                    }
                }
                p = &dest_and_rest[end..];
            }
            done.push_str(p);
            line += plain.matches('\n').count() + code.matches('\n').count();
            out.push_str(&done);
            out.push_str(code);
            rest = after;
        }
    }

    fn map_link(
        &self,
        dest: &str,
        from: &Path,
        line: usize,
        image: bool,
        outside: &dyn Fn(&Path, Option<&str>, bool) -> String,
    ) -> Result<String, String> {
        let fail = |what: String| {
            format!(
                "{}:{line}: the link {dest} names {what}, which does not exist",
                from.display()
            )
        };
        if dest.is_empty() || has_scheme(dest) {
            return Ok(dest.to_owned());
        }
        let (path, frag) = match dest.split_once('#') {
            Some((p, f)) => (p, Some(f).filter(|f| !f.is_empty())),
            None => (dest, None),
        };
        // An anchor on the same page.
        if path.is_empty() {
            let Some(frag) = frag else {
                return Ok(dest.to_owned());
            };
            let known = self.pages.get(from).and_then(|v| v.first());
            if let Some(Page { ids: Some(ids), .. }) = known
                && !ids.contains(frag)
            {
                return Err(fail(format!("the heading {frag} of {}", from.display())));
            }
            return Ok(dest.to_owned());
        }
        let Some(target) = resolve(from, path) else {
            return Err(format!(
                "{}:{line}: the link {dest} climbs above the repository's root",
                from.display()
            ));
        };
        let readme = target == Path::new("README.md");
        if let Some(pages) = self.pages.get(&target) {
            let hit = match frag {
                None => pages.first(),
                Some(f) => pages
                    .iter()
                    .find(|p| p.ids.as_ref().is_none_or(|ids| ids.contains(f))),
            };
            match hit {
                Some(page) => {
                    return Ok(match frag {
                        Some(f) => format!("@/{}#{f}", page.zola_path),
                        None => format!("@/{}", page.zola_path),
                    });
                }
                // An anchor of the README that is not a gathered section.
                None if readme => return Ok(outside(&target, frag, image)),
                None => {
                    return Err(fail(format!(
                        "the heading {} of {}",
                        frag.unwrap_or_default(),
                        target.display()
                    )));
                }
            }
        }
        if !self.root.join(&target).exists() {
            return Err(fail(format!("the file {}", target.display())));
        }
        Ok(outside(&target, frag, image))
    }
}

/// `scheme:` before any `/` or `#`: `https:`, `mailto:`.
fn has_scheme(dest: &str) -> bool {
    let head = dest.split(['/', '#']).next().unwrap_or("");
    match head.split_once(':') {
        Some((s, _)) => {
            s.starts_with(|c: char| c.is_ascii_alphabetic())
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
        }
        None => false,
    }
}

/// The repository-relative path of `link`, written in the file `from`; None
/// when it climbs above the repository.
fn resolve(from: &Path, link: &str) -> Option<PathBuf> {
    let mut parts: Vec<std::ffi::OsString> = from
        .parent()
        .map(|d| {
            d.components()
                .filter_map(|c| match c {
                    Component::Normal(s) => Some(s.to_owned()),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();
    for seg in link.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            s => parts.push(s.into()),
        }
    }
    Some(parts.iter().collect())
}

/// Splits a line at its first code span: the text before it, the span with
/// its backquotes, and what follows. With no code span the whole line is
/// the text.
fn split_code(line: &str) -> (&str, &str, &str) {
    let Some(start) = line.find('`') else {
        return (line, "", "");
    };
    let run = line[start..].chars().take_while(|&c| c == '`').count();
    let body = &line[start + run..];
    let mut from = 0;
    while let Some(i) = body[from..].find('`') {
        let at = from + i;
        let n = body[at..].chars().take_while(|&c| c == '`').count();
        if n == run {
            let end = start + run + at + n;
            return (&line[..start], &line[start..end], &line[end..]);
        }
        from = at + n;
    }
    // No closing run: the backquotes are text. Go on after them.
    let cut = start + run;
    (&line[..cut], "", &line[cut..])
}

/// Whether the text before a `](` ends with an image's `![alt`.
fn is_image(before: &str) -> bool {
    let mut depth = 0usize;
    for (i, c) in before.char_indices().rev() {
        match c {
            ']' => depth += 1,
            '[' if depth == 0 => return before[..i].ends_with('!'),
            '[' => depth -= 1,
            _ => {}
        }
    }
    false
}

/// A reference definition `[label]: destination "title"`: what precedes the
/// destination, the destination, and what follows it.
fn ref_definition(line: &str) -> Option<(&str, &str, &str)> {
    let indent = line.len() - line.trim_start_matches(' ').len();
    if indent > 3 {
        return None;
    }
    let t = &line[indent..];
    let close = t.strip_prefix('[')?.find("]:")? + 1;
    let after = &t[close + 2..];
    let ws = after.len() - after.trim_start().len();
    let rest = &after[ws..];
    let end = rest.find([' ', '\t']).unwrap_or(rest.len());
    if end == 0 {
        return None;
    }
    let start = indent + close + 2 + ws;
    Some((
        &line[..start],
        &line[start..start + end],
        &line[start + end..],
    ))
}
