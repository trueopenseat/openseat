//! `cargo xtask site`: gathers the documents of the repository into the
//! content directory of the documentation site. It reads and writes files
//! only; it compiles and runs nothing of the Hub.

mod links;
mod markdown;
mod nav;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use nav::{Entry, Nav};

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
    /// The address the site is served at (used by the deploy, not here).
    #[allow(dead_code)]
    pub site_root: Option<String>,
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
    // The first pass: where each document goes, and its heading ids.
    let mut map = links::PageMap::new(&o.repo);
    let mut sources: Vec<(PathBuf, String, String)> = Vec::new(); // (source, zola_path, text)
    let mut zola_paths = BTreeSet::new();
    for section in &nav.sections {
        for entry in &section.pages {
            let Entry::Doc { path, aliases, .. } = entry else {
                continue; // README parts and generated text pages: Task S2
            };
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let zola_path = format!("{}/{stem}.md", section.id);
            if !zola_paths.insert(zola_path.clone()) {
                problems.push(format!(
                    "{} gives the page {zola_path} twice",
                    path.display()
                ));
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
            sources.push((path.clone(), zola_path, text));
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
    for (source, zola_path, text) in &sources {
        // The first steps keep every line where it is, so that a problem
        // names the line of the document; callouts and ids come after.
        let md = match markdown::escape_shortcodes(text) {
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
        let md = markdown::with_ids(&md);
        let (section, weight, nav_title, aliases) = placement(&nav, source);
        let title = markdown::first_title(text).unwrap_or_else(|| source.display().to_string());
        let mut front = format!("title = {}\nweight = {weight}\n", quote(&title));
        if !aliases.is_empty() {
            let list: Vec<String> = aliases
                .iter()
                .filter_map(|a| a.file_stem().and_then(|s| s.to_str()))
                .map(|stem| quote(&format!("{section}/{stem}/")))
                .collect();
            front.push_str(&format!("aliases = [{}]\n", list.join(", ")));
        }
        front.push_str("\n[extra]\n");
        let src = source.display();
        front.push_str(&format!("source = {}\n", quote(&src.to_string())));
        front.push_str(&format!(
            "source_url = {}\n",
            quote(&format!("{repo_url}/blob/{}/{src}", o.commit))
        ));
        let generated = source.starts_with("docs/reference");
        if o.version == "dev" && !generated {
            front.push_str(&format!(
                "edit_url = {}\n",
                quote(&format!("{repo_url}/edit/main/{src}"))
            ));
        }
        if generated {
            front.push_str("generated = true\n");
        }
        if let Some(t) = nav_title {
            front.push_str(&format!("nav_title = {}\n", quote(&t)));
        }
        pages.push(Out {
            zola_path: zola_path.clone(),
            body: format!("+++\n{front}+++\n\n{}", md.trim_start_matches('\n')),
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
        std::fs::write(content.join(&p.zola_path), &p.body)
            .map_err(|e| io(&format!("cannot write {}", p.zola_path), e))?;
    }
    let data = o.repo.join("site/data");
    std::fs::create_dir_all(&data).map_err(|e| io("cannot create site/data", e))?;
    let build = format!(
        "version = {}\ncommit = {}\ndate = {}\n",
        quote(&o.version),
        quote(&o.commit),
        quote(&o.date)
    );
    std::fs::write(data.join("build.toml"), build).map_err(|e| io("cannot write build.toml", e))?;
    Ok(())
}

/// The section id, the weight, the menu title and the aliases of a placed
/// document. The weight steps by 10 with the entry's place in its section.
fn placement(nav: &Nav, source: &Path) -> (String, usize, Option<String>, Vec<PathBuf>) {
    for s in &nav.sections {
        for (n, e) in s.pages.iter().enumerate() {
            if let Entry::Doc {
                path,
                nav_title,
                aliases,
            } = e
                && path == source
            {
                return (
                    s.id.clone(),
                    (n + 1) * 10,
                    nav_title.clone(),
                    aliases.clone(),
                );
            }
        }
    }
    (String::new(), 10, None, Vec::new())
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
    while let Some(a) = args.next() {
        let mut value = |name: &str| {
            args.next()
                .ok_or_else(|| vec![format!("{name} needs a value")])
        };
        match a.as_str() {
            "--version" => version = value("--version")?,
            "--commit" => commit = Some(value("--commit")?),
            "--site-root" => site_root = Some(value("--site-root")?),
            other => {
                return Err(vec![format!(
                    "unknown argument {other}; usage: cargo xtask site [--version <v>] [--commit <sha>] [--site-root <url>]"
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
    })
}

#[cfg(test)]
mod tests;
