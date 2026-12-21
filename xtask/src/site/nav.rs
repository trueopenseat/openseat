//! `site/nav.toml`: which documents are on the site, in which section and
//! in which order.

use std::collections::BTreeSet;
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Nav {
    pub sections: Vec<Section>,
    pub held: Vec<Held>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    pub id: String,
    pub title: String,
    pub pages: Vec<Entry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    Doc {
        path: PathBuf,
        nav_title: Option<String>,
        aliases: Vec<PathBuf>,
    },
    Readme {
        heading: String,
        nav_title: Option<String>,
    },
    Special(Special),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Special {
    Changelog,
    Security,
    HubToml,
    RustApi,
}

/// A document that is placed but not published yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Held {
    pub path: PathBuf,
    pub until: String,
}

fn text<'a>(
    t: &'a toml::Table,
    key: &str,
    what: &str,
    problems: &mut Vec<String>,
) -> Option<&'a str> {
    match t.get(key) {
        Some(toml::Value::String(s)) => Some(s),
        Some(_) => {
            problems.push(format!("site/nav.toml: {what}: `{key}` must be text"));
            None
        }
        None => None,
    }
}

/// Reads the text of `site/nav.toml`. Every problem is collected.
pub fn read_nav(source: &str) -> Result<Nav, Vec<String>> {
    let table: toml::Table = source
        .parse()
        .map_err(|e| vec![format!("site/nav.toml is not valid TOML: {e}")])?;
    let mut problems = Vec::new();
    let mut sections = Vec::new();
    let mut held = Vec::new();
    for (n, value) in array(&table, "section", &mut problems).iter().enumerate() {
        let what = format!("section {}", n + 1);
        let Some(t) = value.as_table() else {
            problems.push(format!("site/nav.toml: {what} is not a table"));
            continue;
        };
        let id = text(t, "id", &what, &mut problems);
        let title = text(t, "title", &what, &mut problems);
        let (Some(id), Some(title)) = (id, title) else {
            problems.push(format!("site/nav.toml: {what} needs `id` and `title`"));
            continue;
        };
        let mut pages = Vec::new();
        for (m, entry) in array(t, "pages", &mut problems).iter().enumerate() {
            let what = format!("section {id}, page {}", m + 1);
            match entry_of(entry, &what) {
                Ok(e) => pages.push(e),
                Err(p) => problems.push(p),
            }
        }
        sections.push(Section {
            id: id.to_owned(),
            title: title.to_owned(),
            pages,
        });
    }
    for (n, value) in array(&table, "held", &mut problems).iter().enumerate() {
        let what = format!("held {}", n + 1);
        let t = value.as_table();
        let doc = t.and_then(|t| text(t, "doc", &what, &mut problems));
        let until = t.and_then(|t| text(t, "until", &what, &mut problems));
        match (doc, until) {
            (Some(d), Some(u)) => held.push(Held {
                path: PathBuf::from(d),
                until: u.to_owned(),
            }),
            _ => problems.push(format!("site/nav.toml: {what} needs `doc` and `until`")),
        }
    }
    if problems.is_empty() {
        Ok(Nav { sections, held })
    } else {
        Err(problems)
    }
}

fn array(t: &toml::Table, key: &str, problems: &mut Vec<String>) -> Vec<toml::Value> {
    match t.get(key) {
        Some(toml::Value::Array(a)) => a.clone(),
        Some(_) => {
            problems.push(format!("site/nav.toml: `{key}` must be a list"));
            Vec::new()
        }
        None => Vec::new(),
    }
}

fn entry_of(value: &toml::Value, what: &str) -> Result<Entry, String> {
    let bad = |why: &str| format!("site/nav.toml: {what}: {why}");
    let t = value.as_table().ok_or_else(|| bad("not a table"))?;
    let mut problems = Vec::new();
    let nav_title = text(t, "nav_title", what, &mut problems).map(str::to_owned);
    let doc = text(t, "doc", what, &mut problems);
    let readme = text(t, "readme", what, &mut problems);
    let special = text(t, "special", what, &mut problems);
    if let Some(p) = problems.pop() {
        return Err(p);
    }
    match (doc, readme, special) {
        (Some(d), None, None) => {
            let aliases = match t.get("aliases") {
                None => Vec::new(),
                Some(toml::Value::Array(a)) => a
                    .iter()
                    .map(|v| v.as_str().map(PathBuf::from))
                    .collect::<Option<Vec<_>>>()
                    .ok_or_else(|| bad("`aliases` must be a list of text"))?,
                Some(_) => return Err(bad("`aliases` must be a list")),
            };
            Ok(Entry::Doc {
                path: PathBuf::from(d),
                nav_title,
                aliases,
            })
        }
        (None, Some(h), None) => Ok(Entry::Readme {
            heading: h.to_owned(),
            nav_title,
        }),
        (None, None, Some(s)) => Ok(Entry::Special(match s {
            "changelog" => Special::Changelog,
            "security" => Special::Security,
            "hub-toml" => Special::HubToml,
            "rust-api" => Special::RustApi,
            other => return Err(bad(&format!("`special = \"{other}\"` is not known"))),
        })),
        _ => Err(bad("needs exactly one of `doc`, `readme` and `special`")),
    }
}

/// Every document of `docs/` and `docs/reference/` is placed exactly once
/// (as a page, an alias or held), and every placed file exists.
pub fn check_placement(nav: &Nav, docs: &[PathBuf]) -> Result<(), Vec<String>> {
    let mut placed: Vec<&PathBuf> = Vec::new();
    for s in &nav.sections {
        for e in &s.pages {
            if let Entry::Doc { path, aliases, .. } = e {
                placed.push(path);
                placed.extend(aliases);
            }
        }
    }
    placed.extend(nav.held.iter().map(|h| &h.path));
    let existing: BTreeSet<&PathBuf> = docs.iter().collect();
    let mut problems = Vec::new();
    let mut seen = BTreeSet::new();
    for p in &placed {
        if !seen.insert(*p) {
            problems.push(format!("{} is placed twice in site/nav.toml", p.display()));
        } else if !existing.contains(p) {
            problems.push(format!(
                "{} is placed in site/nav.toml and does not exist",
                p.display()
            ));
        }
    }
    for d in docs {
        if !seen.contains(d) {
            problems.push(format!("{} is not placed in site/nav.toml", d.display()));
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}
