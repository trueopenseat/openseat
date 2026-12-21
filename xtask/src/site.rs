//! `cargo xtask site`: gathers the documents of the repository into the
//! content directory of the documentation site. It reads and writes files
//! only; it compiles and runs nothing of the Hub.

mod contrast;
mod links;
mod markdown;
mod nav;
mod pages;
mod tools;
mod urls;
mod versions;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use nav::Entry;

/// What one gathering needs.
pub struct Options {
    /// The repository's root.
    pub repo: PathBuf,
    /// `dev` or a release such as `0.1`.
    pub version: String,
    /// The commit the pages are made from.
    pub commit: String,
    /// The commit's date, `YYYY-MM-DD`.
    pub date: String,
    /// The address that holds `versions.json` and every version of the site.
    pub site_root: Option<String>,
    /// A changelog version whose text is more than this many bytes gzipped
    /// is cut into a page for each `###` heading.
    pub changelog_budget: usize,
    /// The built rustdoc of this version (`<crate>/index.html`, and a file
    /// `COMMIT`), or none: the Rust API page then says it is not built.
    pub rust_dir: Option<PathBuf>,
    /// The version that holds the API documentation when this one does not
    /// publish it (`dev` and the newest release only): the Rust API page
    /// then says so and links there.
    pub api_in: Option<String>,
}

/// The crates of the workspace whose rustdoc is in `dir`, as their
/// directory names (`openseat_types`).
fn rustdoc_crates(repo: &Path, dir: &Path) -> Vec<String> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(repo.join("crates"))
        .into_iter()
        .flatten()
        .flatten()
    {
        let Ok(text) = std::fs::read_to_string(entry.path().join("Cargo.toml")) else {
            continue;
        };
        let Ok(manifest) = text.parse::<toml::Table>() else {
            continue;
        };
        let Some(name) = manifest
            .get("package")
            .and_then(|p| p.get("name"))
            .and_then(toml::Value::as_str)
        else {
            continue;
        };
        let dir_name = name.replace('-', "_");
        if dir.join(&dir_name).join("index.html").is_file() {
            names.push(dir_name);
        }
    }
    names.sort();
    names
}

/// The body of the Rust API page: links to the crates' rustdoc, or why
/// there is none.
fn rust_api_text(o: &Options) -> String {
    if let Some(home) = o.api_in.as_deref() {
        let base = o.site_root.as_deref().unwrap_or("/").trim_end_matches('/');
        let which = if home == "dev" {
            "the development version".to_owned()
        } else {
            format!("the newest release, {home}")
        };
        return format!(
            "API documentation is published only for the development version and the newest release, not for every version. Read the [API documentation of {which}]({base}/{home}/project/rust-api/). The types of the HTTP API are in the page on the HTTP routes, and the source of this version is in the repository.\n"
        );
    }
    let crates = o
        .rust_dir
        .as_deref()
        .map(|d| (d, rustdoc_crates(&o.repo, d)))
        .filter(|(_, c)| !c.is_empty());
    let Some((dir, crates)) = crates else {
        return if o.version == "dev" {
            "The API documentation of `dev` is built every week, and it is not there yet. Until then, the types of the HTTP API are in the page on the HTTP routes, and the source is in the repository.\n".to_owned()
        } else {
            "The API documentation is not built for this version. The types of the HTTP API are in the page on the HTTP routes, and the source of this version is in the repository.\n".to_owned()
        };
    };
    let commit = std::fs::read_to_string(dir.join("COMMIT")).unwrap_or_default();
    let commit = commit.trim();
    let commit = if !commit.is_empty() && commit.chars().all(|c| c.is_ascii_hexdigit()) {
        commit.chars().take(12).collect::<String>()
    } else {
        "an unknown commit".to_owned()
    };
    let base = o.site_root.as_deref().unwrap_or("/").trim_end_matches('/');
    let mut text = format!(
        "The API documentation of the crates of this workspace, made by rustdoc from {commit}. Each page has a bar that leads back to these documents.\n\n"
    );
    for c in crates {
        text.push_str(&format!(
            "- [`{c}`]({base}/{}/api/{c}/index.html)\n",
            o.version
        ));
    }
    text
}

/// A TOML string with its quotes, escaped.
fn quote(s: &str) -> String {
    toml::Value::String(s.to_owned()).to_string()
}

/// Every `docs/*.md` and `docs/reference/*.md`, as repository paths.
fn list_docs(repo: &Path) -> Result<Vec<PathBuf>, Vec<String>> {
    let mut out = Vec::new();
    for dir in ["docs", "docs/reference"] {
        let Ok(rd) = std::fs::read_dir(repo.join(dir)) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().is_some_and(|x| x == "md")
                && p.is_file()
                && let Some(name) = p.file_name()
            {
                out.push(Path::new(dir).join(name));
            }
        }
    }
    out.sort();
    Ok(out)
}

/// `workspace.package.repository` of the repository's `Cargo.toml`.
fn repository_url(repo: &Path) -> Result<String, Vec<String>> {
    let text = std::fs::read_to_string(repo.join("Cargo.toml"))
        .map_err(|e| vec![format!("cannot read Cargo.toml: {e}")])?;
    let table: toml::Table = text
        .parse()
        .map_err(|e| vec![format!("Cargo.toml is not valid TOML: {e}")])?;
    table
        .get("workspace")
        .and_then(|w| w.get("package"))
        .and_then(|p| p.get("repository"))
        .and_then(|r| r.as_str())
        .map(|s| s.trim_end_matches('/').to_owned())
        .ok_or_else(|| vec!["Cargo.toml has no workspace.package.repository".to_owned()])
}

/// One page to write.
struct Out {
    /// `section/page.md`, below `site/content/`.
    zola_path: String,
    body: String,
}

/// The example configuration that the page `hub.toml by table` is made from.
const HUB_EXAMPLE: &str = "crates/openseat-types/hub.example.toml";

/// The gzipped size of a changelog version's Markdown above which it is cut
/// into pages. The page the theme makes of it is a little larger (its
/// markup and its frame), and a docs page must stay under 100 KB.
const CHANGELOG_BUDGET: usize = 60 * 1024;

/// What a page is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Page,
    /// A section's `_index.md`.
    Section,
    /// The root `_index.md`.
    Landing,
}

/// One page to write, before its text is rewritten.
struct Item {
    kind: Kind,
    /// The file or the example the text is from.
    source: PathBuf,
    /// `section/page.md`, below `site/content/`.
    zola_path: String,
    /// The text, with its lines where they are in the source (blank lines
    /// stand for those above it), so that a problem names its line.
    text: String,
    title: String,
    weight: usize,
    nav_title: Option<String>,
    aliases: Vec<String>,
    /// The sentence that says the page is generated.
    generated: Option<String>,
    /// Whether an "Edit this page" link makes sense.
    editable: bool,
}

/// The headings of a whole file with the ids GitHub gives them there, where
/// a repeated heading is numbered across the file.
struct GithubIds(Vec<markdown::Heading>);

impl GithubIds {
    /// The ids of the headings on the lines `from..to`, in order.
    fn range(&self, from: usize, to: usize) -> Vec<String> {
        self.0
            .iter()
            .filter(|h| h.line >= from && h.line < to)
            .map(|h| h.id.clone())
            .collect()
    }

    /// The id of the heading on `line`.
    fn at(&self, line: usize) -> Option<String> {
        self.0.iter().find(|h| h.line == line).map(|h| h.id.clone())
    }
}

/// Text placed at the lines it has in its source: each part is a line
/// number (from 0) and its text, in order. The lines between are blank.
fn overlay(parts: &[(usize, &str)]) -> String {
    let mut out = String::new();
    let mut at = 0;
    for (line, text) in parts {
        while at < *line {
            out.push('\n');
            at += 1;
        }
        out.push_str(text);
        out.push('\n');
        at += text.lines().count().max(1);
    }
    out
}

fn read_file(repo: &Path, file: &str, problems: &mut Vec<String>) -> Option<String> {
    match std::fs::read_to_string(repo.join(file)) {
        Ok(t) => Some(t),
        Err(e) => {
            problems.push(format!("cannot read {file}: {e}"));
            None
        }
    }
}

const GENERATED_FROM_CODE: &str =
    "This page is generated from the code. It is not edited by hand, and it has no edit link.";

/// What `site/config.toml` says about the accent colours, checked against
/// the theme's tokens; writes `site/static/accent.css`.
fn accent(repo: &Path) -> Result<Option<(PathBuf, String)>, Vec<String>> {
    let Ok(text) = std::fs::read_to_string(repo.join("site/config.toml")) else {
        return Ok(None);
    };
    let table: toml::Table = text
        .parse()
        .map_err(|e| vec![format!("site/config.toml is not valid TOML: {e}")])?;
    let extra = table.get("extra").and_then(|e| e.as_table());
    let key = |name: &str| extra.and_then(|e| e.get(name));
    if key("accent_light").is_none() && key("accent_dark").is_none() {
        return Ok(None);
    }
    let tokens_css = std::fs::read_to_string(repo.join("site/themes/site-theme/static/tokens.css"))
        .map_err(|_| {
            vec![
                "site/themes/site-theme is empty. Run: git submodule update --init site/themes/site-theme"
                    .to_owned(),
            ]
        })?;
    let t = contrast::tokens(&tokens_css).map_err(|e| vec![e])?;
    let mut colours = Vec::new();
    let mut problems = Vec::new();
    for (name, map) in [("accent_light", &t.light), ("accent_dark", &t.dark)] {
        match key(name) {
            None => colours.push(map["accent"]),
            Some(v) => match v.as_str().and_then(contrast::hex) {
                Some(c) => colours.push(c),
                None => {
                    problems.push(format!("{name} must be a colour like #0b6e4f"));
                    colours.push(map["accent"]);
                }
            },
        }
    }
    if !problems.is_empty() {
        return Err(problems);
    }
    contrast::check_accent(&t, colours[0], colours[1])?;
    Ok(Some((
        PathBuf::from("site/static/accent.css"),
        contrast::accent_css(colours[0], colours[1]),
    )))
}

/// Gathers the documents into `site/content/`. Every problem is collected
/// before it fails, and nothing is written when there is one.
pub fn gather(o: &Options) -> Result<(), Vec<String>> {
    let repo_url = repository_url(&o.repo)?;
    let nav_text = std::fs::read_to_string(o.repo.join("site/nav.toml"))
        .map_err(|e| vec![format!("cannot read site/nav.toml: {e}")])?;
    let nav = nav::read_nav(&nav_text)?;
    let docs = list_docs(&o.repo)?;
    let mut problems = Vec::new();
    if let Err(p) = nav::check_placement(&nav, &docs) {
        problems.extend(p);
    }
    let accent_css = match accent(&o.repo) {
        Ok(a) => a,
        Err(p) => {
            problems.extend(p);
            None
        }
    };
    let mut map = links::PageMap::new(&o.repo);
    // The ids that headings have in the whole file they are cut from, for
    // the pages that hold a part of it; and a description for a page.
    let mut explicit_ids: std::collections::BTreeMap<String, Vec<String>> =
        std::collections::BTreeMap::new();
    let mut descriptions: std::collections::BTreeMap<String, String> =
        std::collections::BTreeMap::new();
    let mut items: Vec<Item> = Vec::new();
    let mut zola_paths = BTreeSet::new();

    // The README: the landing page comes first, so that a link to the
    // README as a whole goes there.
    let readme_text = read_file(&o.repo, "README.md", &mut problems);
    let readme_path = PathBuf::from("README.md");
    let readme_ids = GithubIds(
        readme_text
            .as_deref()
            .map(markdown::headings)
            .unwrap_or_default(),
    );
    let readme_sections = readme_text
        .as_deref()
        .map(pages::sections)
        .unwrap_or_default();
    if let Some(text) = &readme_text {
        let lead = pages::lead(text);
        let mut parts = vec![(lead.line, lead.text.as_str())];
        let status = readme_sections.iter().find(|p| p.heading == "Status");
        let mut ids = Vec::new();
        if let Some(st) = status {
            parts.push((st.heading_line, "## Status"));
            parts.push((st.line, st.text.as_str()));
            ids = readme_ids.range(st.heading_line, st.line + st.text.lines().count());
        }
        map.insert(&readme_path, "_index.md", ids.iter().cloned().collect());
        explicit_ids.insert("_index.md".to_owned(), ids);
        items.push(Item {
            kind: Kind::Landing,
            source: readme_path.clone(),
            zola_path: "_index.md".to_owned(),
            text: overlay(&parts),
            title: lead.heading.clone(),
            weight: 0,
            nav_title: None,
            aliases: Vec::new(),
            generated: None,
            editable: true,
        });
    }

    let changelog_text = std::fs::read_to_string(o.repo.join("CHANGELOG.md")).ok();
    let mut newest_links: Vec<(String, String)> = Vec::new();
    // Text added to a page after its links are rewritten: its own Zola links.
    let mut tails: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();

    for section in &nav.sections {
        for (n, entry) in section.pages.iter().enumerate() {
            let weight = (n + 1) * 10;
            let mut claim = |zola_path: &str, what: &Path, problems: &mut Vec<String>| {
                let fresh = zola_paths.insert(zola_path.to_owned());
                if !fresh {
                    problems.push(format!(
                        "{} gives the page {zola_path} twice",
                        what.display()
                    ));
                }
                fresh
            };
            match entry {
                Entry::Doc {
                    path,
                    aliases,
                    nav_title,
                } => {
                    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                        continue;
                    };
                    let zola_path = format!("{}/{stem}.md", section.id);
                    if !claim(&zola_path, path, &mut problems) {
                        continue;
                    }
                    let text = match std::fs::read_to_string(o.repo.join(path)) {
                        Ok(t) => t,
                        // A file that is not there is reported by the placement.
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                        Err(e) => {
                            problems.push(format!("cannot read {}: {e}", path.display()));
                            continue;
                        }
                    };
                    let ids = markdown::headings(&text)
                        .into_iter()
                        .map(|h| h.id)
                        .collect();
                    map.insert(path, &zola_path, ids);
                    for a in aliases {
                        map.insert_alias(a, &zola_path);
                    }
                    let generated = path.starts_with("docs/reference");
                    items.push(Item {
                        kind: Kind::Page,
                        source: path.clone(),
                        zola_path,
                        title: markdown::first_title(&text)
                            .unwrap_or_else(|| path.display().to_string()),
                        text,
                        weight,
                        nav_title: nav_title.clone(),
                        aliases: aliases
                            .iter()
                            .filter_map(|a| a.file_stem().and_then(|s| s.to_str()))
                            .map(|stem| format!("{}/{stem}/", section.id))
                            .collect(),
                        generated: generated.then(|| GENERATED_FROM_CODE.to_owned()),
                        editable: !generated,
                    });
                }
                Entry::Readme { heading, nav_title } => {
                    let Some(piece) = readme_sections.iter().find(|p| &p.heading == heading) else {
                        problems.push(format!(
                            "site/nav.toml: README.md has no section `## {heading}`"
                        ));
                        continue;
                    };
                    let zola_path = format!("{}/{}.md", section.id, pages::section_slug(heading));
                    if !claim(&zola_path, &readme_path, &mut problems) {
                        continue;
                    }
                    let text = pages::demote_headings(&overlay(&[(piece.line, &piece.text)]));
                    // The section's own heading is the page's title; its id is
                    // GitHub's id of the README, so a link to it still works.
                    let ids = readme_ids.range(piece.line, piece.line + piece.text.lines().count());
                    map.insert_titled(
                        &readme_path,
                        &zola_path,
                        ids.iter().cloned().collect(),
                        readme_ids.at(piece.heading_line).unwrap_or_default(),
                    );
                    explicit_ids.insert(zola_path.clone(), ids);
                    items.push(Item {
                        kind: Kind::Page,
                        source: readme_path.clone(),
                        zola_path,
                        text,
                        title: heading.clone(),
                        weight,
                        nav_title: nav_title.clone(),
                        aliases: Vec::new(),
                        generated: None,
                        editable: true,
                    });
                }
                Entry::Special(nav::Special::Changelog) => {
                    let Some(text) = &changelog_text else {
                        problems.push("cannot read CHANGELOG.md".to_owned());
                        continue;
                    };
                    let dir = format!("{}/changelog", section.id);
                    let changelog = Path::new("CHANGELOG.md");
                    let index_path = format!("{dir}/_index.md");
                    if !claim(&index_path, changelog, &mut problems) {
                        continue;
                    }
                    // GitHub numbers repeated headings across the whole file.
                    let gids = GithubIds(markdown::headings(text));
                    let lead = pages::lead(text);
                    map.insert_titled(
                        changelog,
                        &index_path,
                        BTreeSet::new(),
                        gids.at(lead.heading_line).unwrap_or_default(),
                    );
                    items.push(Item {
                        kind: Kind::Section,
                        source: changelog.to_path_buf(),
                        zola_path: index_path,
                        text: overlay(&[(lead.line, &lead.text)]),
                        title: "Changelog".to_owned(),
                        weight,
                        nav_title: None,
                        aliases: Vec::new(),
                        generated: None,
                        editable: false,
                    });
                    let generated = Some(
                        "This page is made from CHANGELOG.md when the site is built. It has no edit link."
                            .to_owned(),
                    );
                    for (m, (page, line, heading_line)) in
                        pages::changelog_parts(text).into_iter().enumerate()
                    {
                        let weight = (m + 1) * 10;
                        let version_id = gids.at(heading_line).unwrap_or_default();
                        let count = page.body.lines().count();
                        let version_dir = format!("{dir}/{}", page.slug);
                        if pages::gzipped_len(&page.body) <= o.changelog_budget {
                            let zola_path = format!("{dir}/{}.md", page.slug);
                            if !claim(&zola_path, changelog, &mut problems) {
                                continue;
                            }
                            let body = pages::demote_headings(&overlay(&[(line, &page.body)]));
                            let ids = gids.range(line, line + count);
                            map.insert_titled(
                                changelog,
                                &zola_path,
                                ids.iter().cloned().collect(),
                                version_id,
                            );
                            if m == 0 {
                                newest_links = pages::newest(text, 5)
                                    .into_iter()
                                    .map(|(title, id)| {
                                        (title.replace('`', ""), format!("@/{zola_path}#{id}"))
                                    })
                                    .collect();
                            }
                            explicit_ids.insert(zola_path.clone(), ids);
                            items.push(Item {
                                kind: Kind::Page,
                                source: changelog.to_path_buf(),
                                zola_path,
                                text: body,
                                title: page.version.clone(),
                                weight,
                                nav_title: None,
                                aliases: Vec::new(),
                                generated: generated.clone(),
                                editable: false,
                            });
                            continue;
                        }
                        // Over the budget: a section for the version, with
                        // pages that each hold the `###` groups that fit.
                        let version_index = format!("{version_dir}/_index.md");
                        if !claim(&version_index, changelog, &mut problems) {
                            continue;
                        }
                        tails
                            .entry(format!("{dir}/_index.md"))
                            .or_default()
                            .push_str(&format!("\n- [{}](@/{version_index})", page.version));
                        let (intro, groups) = pages::subsections(&page.body, line);
                        let intro_ids =
                            gids.range(intro.line, intro.line + intro.text.lines().count());
                        map.insert_titled(
                            changelog,
                            &version_index,
                            intro_ids.iter().cloned().collect(),
                            version_id,
                        );
                        explicit_ids.insert(version_index.clone(), intro_ids);
                        items.push(Item {
                            kind: Kind::Section,
                            source: changelog.to_path_buf(),
                            zola_path: version_index,
                            text: overlay(&[(intro.line, &intro.text)]),
                            title: page.version.clone(),
                            weight,
                            nav_title: None,
                            aliases: Vec::new(),
                            generated: None,
                            editable: false,
                        });
                        let body_lines: Vec<&str> = page.body.lines().collect();
                        let slice = |a: usize, b: usize| body_lines[a - line..b - line].join("\n");
                        // Pack the groups, in order, up to the budget; a group
                        // over it has a page of its own.
                        let mut chunks: Vec<(usize, usize, usize, usize)> = Vec::new();
                        for (gi, g) in groups.iter().enumerate() {
                            match chunks.last_mut() {
                                Some((start, end, _, last))
                                    if pages::gzipped_len(&slice(*start, g.end))
                                        <= o.changelog_budget =>
                                {
                                    *end = g.end;
                                    *last = gi;
                                }
                                _ => chunks.push((g.start, g.end, gi, gi)),
                            }
                        }
                        let mut chunk_of = Vec::new();
                        for (k, (start, end, first, last)) in chunks.iter().enumerate() {
                            let zola_path = format!("{version_dir}/part-{}.md", k + 1);
                            if !claim(&zola_path, changelog, &mut problems) {
                                continue;
                            }
                            chunk_of
                                .extend(std::iter::repeat_n(zola_path.clone(), last - first + 1));
                            let body =
                                pages::demote_headings(&overlay(&[(*start, &slice(*start, *end))]));
                            let ids = gids.range(*start, *end);
                            map.insert(changelog, &zola_path, ids.iter().cloned().collect());
                            explicit_ids.insert(zola_path.clone(), ids);
                            let (a, b) = (&groups[*first].heading, &groups[*last].heading);
                            descriptions.insert(
                                zola_path.clone(),
                                if first == last {
                                    a.replace('`', "")
                                } else {
                                    format!("{} to {}", a.replace('`', ""), b.replace('`', ""))
                                },
                            );
                            items.push(Item {
                                kind: Kind::Page,
                                source: changelog.to_path_buf(),
                                zola_path,
                                text: body,
                                title: format!("Part {}", k + 1),
                                weight: (k + 1) * 10,
                                nav_title: None,
                                aliases: Vec::new(),
                                generated: generated.clone(),
                                editable: false,
                            });
                        }
                        if m == 0 {
                            newest_links = pages::newest(text, 5)
                                .into_iter()
                                .enumerate()
                                .filter_map(|(k, (title, id))| {
                                    let at = chunk_of.get(k)?;
                                    Some((title.replace('`', ""), format!("@/{at}#{id}")))
                                })
                                .collect();
                        }
                    }
                }
                Entry::Special(nav::Special::Security) => {
                    let file = PathBuf::from("SECURITY.md");
                    let zola_path = format!("{}/security.md", section.id);
                    if !claim(&zola_path, &file, &mut problems) {
                        continue;
                    }
                    let Some(text) = read_file(&o.repo, "SECURITY.md", &mut problems) else {
                        continue;
                    };
                    let ids = markdown::headings(&text)
                        .into_iter()
                        .map(|h| h.id)
                        .collect();
                    map.insert(&file, &zola_path, ids);
                    items.push(Item {
                        kind: Kind::Page,
                        source: file,
                        zola_path,
                        title: markdown::first_title(&text).unwrap_or_else(|| "Security".into()),
                        text,
                        weight,
                        nav_title: None,
                        aliases: Vec::new(),
                        generated: None,
                        editable: true,
                    });
                }
                Entry::Special(nav::Special::HubToml) => {
                    let file = PathBuf::from(HUB_EXAMPLE);
                    let zola_path = format!("{}/hub-toml.md", section.id);
                    if !claim(&zola_path, &file, &mut problems) {
                        continue;
                    }
                    let Some(example) = read_file(&o.repo, HUB_EXAMPLE, &mut problems) else {
                        continue;
                    };
                    let text = format!(
                        "Every table of the example configuration, with its keys and their defaults. The keys are explained in the page for `hub.toml`.\n\n{}",
                        pages::hub_toml(&example)
                    );
                    items.push(Item {
                        kind: Kind::Page,
                        source: file,
                        zola_path,
                        text,
                        title: "hub.toml by table".to_owned(),
                        weight,
                        nav_title: None,
                        aliases: Vec::new(),
                        generated: Some(format!(
                            "This page is made from {HUB_EXAMPLE} when the site is built. It has no edit link."
                        )),
                        editable: false,
                    });
                }
                Entry::Special(nav::Special::RustApi) => {
                    let file = PathBuf::from("Cargo.toml");
                    let zola_path = format!("{}/rust-api.md", section.id);
                    if !claim(&zola_path, &file, &mut problems) {
                        continue;
                    }
                    items.push(Item {
                        kind: Kind::Page,
                        source: file,
                        zola_path,
                        text: rust_api_text(o),
                        title: "Rust API".to_owned(),
                        weight,
                        nav_title: None,
                        aliases: Vec::new(),
                        generated: Some(
                            "This page is made from the rustdoc of the workspace when the site is built. It has no edit link."
                                .to_owned(),
                        ),
                        editable: false,
                    });
                }
            }
        }
    }

    let outside = |file: &Path, frag: Option<&str>, image: bool| -> String {
        if image {
            // The file itself, not its page.
            return format!("{repo_url}/raw/{}/{}", o.commit, file.display());
        }
        let kind = if o.repo.join(file).is_dir() {
            "tree"
        } else {
            "blob"
        };
        let mut url = format!("{repo_url}/{kind}/{}/{}", o.commit, file.display());
        if let Some(f) = frag {
            url.push('#');
            url.push_str(f);
        }
        url
    };

    // The second pass: the pages.
    let mut pages: Vec<Out> = Vec::new();
    for item in &items {
        // The first steps keep every line where it is, so that a problem
        // names the line of the document; callouts and ids come after.
        let source = &item.source;
        let md = match markdown::escape_shortcodes(&item.text) {
            Ok(m) => m,
            Err(p) => {
                problems.extend(p.into_iter().map(|p| format!("{}:{p}", source.display())));
                continue;
            }
        };
        let md = match map.rewrite(&md, source, &outside) {
            Ok(m) => m,
            Err(p) => {
                problems.extend(p);
                continue;
            }
        };
        let md = markdown::alerts_to_callouts(&md);
        let md =
            markdown::with_ids_using(&md, explicit_ids.get(&item.zola_path).map(Vec::as_slice));
        // The blank lines that kept the landing page's lines in place.
        let md = if item.kind == Kind::Landing {
            markdown::collapse_blank_lines(&md)
        } else {
            md
        };
        let mut front = format!("title = {}\n", quote(&item.title));
        if item.kind != Kind::Landing {
            front.push_str(&format!("weight = {}\n", item.weight));
        }
        if item.kind != Kind::Page {
            front.push_str("sort_by = \"weight\"\ninsert_anchor_links = \"right\"\n");
        }
        if let Some(d) = descriptions.get(&item.zola_path) {
            front.push_str(&format!("description = {}\n", quote(d)));
        }
        if !item.aliases.is_empty() {
            let list: Vec<String> = item.aliases.iter().map(|a| quote(a)).collect();
            front.push_str(&format!("aliases = [{}]\n", list.join(", ")));
        }
        front.push_str("\n[extra]\n");
        let src = source.display();
        if item.kind == Kind::Page {
            front.push_str(&format!("source = {}\n", quote(&src.to_string())));
            front.push_str(&format!(
                "source_url = {}\n",
                quote(&format!("{repo_url}/blob/{}/{src}", o.commit))
            ));
            if o.version == "dev" && item.editable {
                front.push_str(&format!(
                    "edit_url = {}\n",
                    quote(&format!("{repo_url}/edit/main/{src}"))
                ));
            }
            if let Some(g) = &item.generated {
                front.push_str(&format!("generated = {}\n", quote(g)));
            }
        }
        if let Some(t) = &item.nav_title {
            front.push_str(&format!("nav_title = {}\n", quote(t)));
        }
        if item.kind == Kind::Landing && !newest_links.is_empty() {
            let list: Vec<String> = newest_links
                .iter()
                .map(|(t, p)| format!("{{ title = {}, path = {} }}", quote(t), quote(p)))
                .collect();
            front.push_str(&format!("newest = [{}]\n", list.join(", ")));
        }
        let tail = tails.get(&item.zola_path).map_or("", String::as_str);
        pages.push(Out {
            zola_path: item.zola_path.clone(),
            body: format!("+++\n{front}+++\n\n{}{tail}\n", md.trim_start_matches('\n')),
        });
    }
    if !problems.is_empty() {
        return Err(problems);
    }

    // Writing.
    let content = o.repo.join("site/content");
    let io = |what: &str, e: std::io::Error| vec![format!("{what}: {e}")];
    if content.exists() {
        std::fs::remove_dir_all(&content).map_err(|e| io("cannot clear site/content", e))?;
    }
    for (n, s) in nav.sections.iter().enumerate() {
        let dir = content.join(&s.id);
        std::fs::create_dir_all(&dir).map_err(|e| io("cannot create site/content", e))?;
        let index = format!(
            "+++\ntitle = {t}\nweight = {w}\nsort_by = \"weight\"\ninsert_anchor_links = \"right\"\n\n[extra]\nnav_title = {t}\n+++\n",
            t = quote(&s.title),
            w = (n + 1) * 10
        );
        std::fs::write(dir.join("_index.md"), index)
            .map_err(|e| io("cannot write a section", e))?;
    }
    for p in &pages {
        let at = content.join(&p.zola_path);
        if let Some(dir) = at.parent() {
            std::fs::create_dir_all(dir).map_err(|e| io("cannot create site/content", e))?;
        }
        std::fs::write(&at, &p.body)
            .map_err(|e| io(&format!("cannot write {}", p.zola_path), e))?;
    }
    let data = o.repo.join("site/data");
    std::fs::create_dir_all(&data).map_err(|e| io("cannot create site/data", e))?;
    let mut build = format!(
        "version = {}\ncommit = {}\ndate = {}\n",
        quote(&o.version),
        quote(&o.commit),
        quote(&o.date)
    );
    if let Some(root) = &o.site_root {
        build.push_str(&format!("site_root = {}\n", quote(root)));
    }
    std::fs::write(data.join("build.toml"), build).map_err(|e| io("cannot write build.toml", e))?;
    if let Some((file, css)) = accent_css {
        let at = o.repo.join(file);
        if let Some(dir) = at.parent() {
            std::fs::create_dir_all(dir).map_err(|e| io("cannot create site/static", e))?;
        }
        std::fs::write(&at, css).map_err(|e| io("cannot write accent.css", e))?;
    }
    Ok(())
}

fn git(repo: &Path, args: &[&str]) -> Result<String, Vec<String>> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .map_err(|e| vec![format!("cannot run git: {e}")])?;
    if !out.status.success() {
        return Err(vec![format!("git {} failed", args.join(" "))]);
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// `cargo xtask site [--version <v>] [--commit <sha>] [--site-root <url>]`.
pub fn main(args: impl Iterator<Item = String>) -> ExitCode {
    match run(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(problems) => {
            for p in problems {
                eprintln!("site: {p}");
            }
            ExitCode::FAILURE
        }
    }
}

fn run(mut args: impl Iterator<Item = String>) -> Result<(), Vec<String>> {
    let (mut version, mut commit, mut site_root) = ("dev".to_owned(), None, None);
    let mut rust_dir = None;
    let mut api_in = None;
    while let Some(a) = args.next() {
        let mut value = |name: &str| {
            args.next()
                .ok_or_else(|| vec![format!("{name} needs a value")])
        };
        match a.as_str() {
            "--version" => version = value("--version")?,
            "--commit" => commit = Some(value("--commit")?),
            "--site-root" => site_root = Some(value("--site-root")?),
            "--rust-dir" => rust_dir = Some(PathBuf::from(value("--rust-dir")?)),
            "--api-in" => api_in = Some(value("--api-in")?),
            other => {
                return Err(vec![format!(
                    "unknown argument {other}; usage: cargo xtask site [--version <v>] [--commit <sha>] [--site-root <url>] [--rust-dir <dir>] [--api-in <version>]"
                )]);
            }
        }
    }
    let repo = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| vec!["cannot find the repository".to_owned()])?;
    let commit = match commit {
        Some(c) => c,
        None => git(&repo, &["rev-parse", "HEAD"])?,
    };
    let date = git(&repo, &["show", "-s", "--format=%cs", &commit])?;
    gather(&Options {
        repo,
        version,
        commit,
        date,
        site_root,
        changelog_budget: CHANGELOG_BUDGET,
        rust_dir,
        api_in,
    })
}

/// `cargo xtask site-urls <version>`: four lines for `site/build.sh`, from
/// the environment's `SITE_BASE_URL`.
pub fn urls_main(mut args: impl Iterator<Item = String>) -> ExitCode {
    let version = args.next().unwrap_or_default();
    let raw = std::env::var("SITE_BASE_URL").unwrap_or_default();
    match urls::lines(&raw, &version) {
        Ok(text) => {
            print!("{text}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("site-urls: {e}");
            ExitCode::FAILURE
        }
    }
}

/// `cargo xtask site-tools`: one tab-separated line per pinned tool.
pub fn tools_main() -> ExitCode {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../site/tools.toml");
    let result = std::fs::read_to_string(&path)
        .map_err(|e| vec![format!("cannot read site/tools.toml: {e}")])
        .and_then(|text| tools::lines(&text));
    match result {
        Ok(text) => {
            print!("{text}");
            ExitCode::SUCCESS
        }
        Err(problems) => {
            for p in problems {
                eprintln!("site-tools: {p}");
            }
            ExitCode::FAILURE
        }
    }
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

/// `cargo xtask site-versions [--plan] [--dev-ref <ref>]`: the matrix of the
/// workflow, as JSON, or with `--plan` the whole plan (the matrix and the
/// versions that are only linked).
pub fn versions_main(mut args: impl Iterator<Item = String>) -> ExitCode {
    let (mut plan, mut dev_ref) = (false, "refs/heads/main".to_owned());
    while let Some(a) = args.next() {
        match a.as_str() {
            "--plan" => plan = true,
            "--dev-ref" => match args.next() {
                Some(r) => dev_ref = r,
                None => {
                    eprintln!("site-versions: --dev-ref needs a value");
                    return ExitCode::FAILURE;
                }
            },
            other => {
                eprintln!("site-versions: unknown argument {other}");
                return ExitCode::FAILURE;
            }
        }
    }
    match versions::from_repository(&repo_root(), &dev_ref) {
        Ok(v) => {
            println!(
                "{}",
                if plan {
                    versions::plan_json(&v)
                } else {
                    versions::matrix(&v)
                }
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("site-versions: {e}");
            ExitCode::FAILURE
        }
    }
}

/// `cargo xtask site-assemble <out> <artifacts>`: collects the built versions
/// from `<artifacts>/site-<id>/<id>/` into `<out>` and writes the files of the
/// root, from `SITE_BASE_URL` and the plan in `SITE_PLAN` (the workflow's
/// `site-versions --plan`). A release that did not build is left out and
/// named on the standard output; a missing `dev` fails.
pub fn assemble_main(mut args: impl Iterator<Item = String>) -> ExitCode {
    let result = (|| -> Result<(), String> {
        let usage = "usage: cargo xtask site-assemble <out> <artifacts>";
        let out = PathBuf::from(args.next().ok_or(usage)?);
        let artifacts = PathBuf::from(args.next().ok_or(usage)?);
        let root = urls::site_root(&std::env::var("SITE_BASE_URL").unwrap_or_default())?;
        let plan = versions::plan_from_json(&std::env::var("SITE_PLAN").unwrap_or_default())?;
        std::fs::create_dir_all(&out).map_err(|e| e.to_string())?;
        let (v, dropped) = versions::collect(&plan, &artifacts, &out)?;
        for id in &dropped {
            println!(
                "Version {id} was left out: its build failed. It is linked to its documents at its tag."
            );
        }
        versions::assemble(&out, &v, &root).map_err(|e| e.to_string())
    })();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("site-assemble: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests;
