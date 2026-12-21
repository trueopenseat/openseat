//! The versions of the site: which tags are built, `versions.json`, the
//! redirects at the root and the root 404 page.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::process::Command;

/// How many minor versions are built besides `dev`.
const MINORS_BUILT: usize = 5;

/// A release tag `vX.Y.Z` and whether the tagged tree holds `site/nav.toml`.
pub struct Tag {
    pub name: String,
    pub has_site: bool,
}

/// One version to build: its id (`dev`, `0.2`) and the git ref it is built from.
#[derive(Debug, PartialEq)]
pub struct Built {
    pub id: String,
    pub git_ref: String,
}

#[derive(Debug, PartialEq)]
pub struct Versions {
    /// `dev` first, then the releases, newest first.
    pub built: Vec<Built>,
    /// The minors that are not built: id and the address of `docs/` at the tag.
    pub older: Vec<(String, String)>,
}

impl Versions {
    /// The newest release, if there is one.
    pub fn newest(&self) -> Option<&str> {
        self.built.get(1).map(|b| b.id.as_str())
    }
}

/// `vX.Y.Z` with no pre-release or build part, as numbers.
fn parse(tag: &str) -> Option<(u64, u64, u64)> {
    let rest = tag.strip_prefix('v')?;
    let mut parts = rest.split('.');
    let mut num = || {
        let p = parts.next()?;
        (!p.is_empty() && p.chars().all(|c| c.is_ascii_digit())).then(|| p.parse().ok())?
    };
    let (a, b, c) = (num()?, num()?, num()?);
    parts.next().is_none().then_some((a, b, c))
}

pub fn select(tags: &[Tag], repository: &str) -> Versions {
    // The newest patch of each minor.
    let mut minors: BTreeMap<(u64, u64), (u64, &Tag)> = BTreeMap::new();
    for t in tags {
        if let Some((a, b, c)) = parse(&t.name) {
            let e = minors.entry((a, b)).or_insert((c, t));
            if c >= e.0 {
                *e = (c, t);
            }
        }
    }
    let mut built = vec![Built {
        id: "dev".to_owned(),
        git_ref: "main".to_owned(),
    }];
    let mut older = Vec::new();
    for ((a, b), (_, t)) in minors.iter().rev() {
        let id = format!("{a}.{b}");
        if t.has_site && built.len() <= MINORS_BUILT {
            built.push(Built {
                id,
                git_ref: t.name.clone(),
            });
        } else {
            let repository = repository.trim_end_matches('/');
            older.push((id, format!("{repository}/tree/{}/docs", t.name)));
        }
    }
    Versions { built, older }
}

fn git(repo: &Path, args: &[&str]) -> Result<std::process::Output, String> {
    Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .map_err(|e| format!("cannot run git: {e}"))
}

/// The versions of this repository, from its tags.
pub fn from_repository(repo: &Path) -> Result<Versions, String> {
    let out = git(repo, &["tag", "--list", "v*"])?;
    if !out.status.success() {
        return Err("git tag --list failed".to_owned());
    }
    let mut tags = Vec::new();
    for name in String::from_utf8_lossy(&out.stdout).lines() {
        if parse(name).is_none() {
            continue;
        }
        let has_site = git(repo, &["cat-file", "-e", &format!("{name}:site/nav.toml")])?
            .status
            .success();
        tags.push(Tag {
            name: name.to_owned(),
            has_site,
        });
    }
    let config = std::fs::read_to_string(repo.join("site/config.toml"))
        .map_err(|e| format!("cannot read site/config.toml: {e}"))?;
    let config: toml::Table = config
        .parse()
        .map_err(|e| format!("site/config.toml: {e}"))?;
    let repository = config
        .get("extra")
        .and_then(|e| e.get("repository"))
        .and_then(toml::Value::as_str)
        .ok_or("site/config.toml has no extra.repository")?;
    Ok(select(&tags, repository))
}

/// The matrix of the workflow: `{"include":[{"id":"dev","ref":"main"},…]}`.
pub fn matrix(v: &Versions) -> String {
    let items: Vec<String> = v
        .built
        .iter()
        .map(|b| format!("{{\"id\":\"{}\",\"ref\":\"{}\"}}", b.id, b.git_ref))
        .collect();
    format!("{{\"include\":[{}]}}", items.join(","))
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

const CSP: &str = "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; img-src 'self' data:; object-src 'none'; base-uri 'self'; form-action 'self'";

/// A page of the root: the policy, the theme's files from `dev/` and a body.
fn page(root: &str, title: &str, head_extra: &str, body: &str) -> String {
    format!(
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
<meta http-equiv=\"Content-Security-Policy\" content=\"{CSP}\">\n\
<meta name=\"color-scheme\" content=\"light dark\">\n\
<title>{title}</title>\n\
<script src=\"{root}dev/theme-init.js\"></script>\n\
<link rel=\"stylesheet\" href=\"{root}dev/tokens.css\">\n\
<link rel=\"stylesheet\" href=\"{root}dev/theme.css\">\n{head_extra}</head>\n\
<body>\n<main id=\"content\">\n{body}</main>\n</body>\n</html>\n"
    )
}

fn version_list(root: &str, v: &Versions) -> String {
    let mut s = String::from("<ul>\n");
    for b in &v.built {
        let label = if b.id == "dev" {
            "dev (the development version)".to_owned()
        } else {
            b.id.clone()
        };
        s.push_str(&format!(
            "<li><a href=\"{root}{id}/\">{label}</a></li>\n",
            id = esc(&b.id),
            label = esc(&label)
        ));
    }
    for (id, url) in &v.older {
        s.push_str(&format!(
            "<li><a href=\"{}\">{} (the documents at its tag)</a></li>\n",
            esc(url),
            esc(id)
        ));
    }
    s.push_str("</ul>\n");
    s
}

fn redirect(root: &str, target: &str) -> String {
    let to = format!("{root}{target}/");
    page(
        root,
        "OpenSeat documentation",
        &format!(
            "<meta http-equiv=\"refresh\" content=\"0; url={to}\">\n<link rel=\"canonical\" href=\"{to}\">\n"
        ),
        &format!(
            "<h1>OpenSeat documentation</h1>\n<p>Go to the <a href=\"{to}\">documentation of version {}</a>.</p>\n",
            esc(target)
        ),
    )
}

/// `versions.json`: the shape the theme's switcher reads.
pub fn versions_json(v: &Versions) -> String {
    let mut items = Vec::new();
    for b in &v.built {
        items.push(format!(
            "{{\"id\":\"{id}\",\"title\":\"{id}\",\"path\":\"{id}/\"}}",
            id = b.id
        ));
    }
    let older: Vec<String> = v
        .older
        .iter()
        .map(|(id, url)| format!("{{\"id\":\"{id}\",\"url\":\"{url}\"}}"))
        .collect();
    let newest = v.newest().map_or("null".to_owned(), |n| format!("\"{n}\""));
    format!(
        "{{\"newest\":{newest},\"versions\":[{}],\"older\":[{}]}}\n",
        items.join(","),
        older.join(",")
    )
}

const SCRIPT_404: &str = r#"// Says which version a missing address was in. The page reads without it.
(function () {
  var me = document.currentScript;
  var note = document.getElementById("not-in-version");
  if (!me || !note) return;
  var root = me.src.replace(/404\.js$/, "");
  if (location.href.indexOf(root) !== 0) return;
  var id = location.href.slice(root.length).split("/")[0];
  fetch(root + "versions.json").then(function (r) { return r.json(); }).then(function (data) {
    var known = (data.versions || []).filter(function (v) { return v.id === id; })[0];
    if (!known) return;
    note.textContent = "This page is not in version " + id + ". ";
    var a = document.createElement("a");
    a.href = root + known.path;
    a.textContent = "Go to the home page of version " + id;
    note.appendChild(a);
    note.hidden = false;
  }).catch(function () {});
})();
"#;

/// Writes the files of the root into `out`, where the built versions already are.
pub fn assemble(out: &Path, v: &Versions, root: &str) -> io::Result<()> {
    for b in &v.built {
        if !out.join(&b.id).join("index.html").is_file() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "version {} was not built: {}/{}/index.html is missing",
                    b.id,
                    out.display(),
                    b.id
                ),
            ));
        }
    }
    let target = v.newest().unwrap_or("dev");
    std::fs::write(out.join("versions.json"), versions_json(v))?;
    std::fs::write(out.join("index.html"), redirect(root, target))?;
    std::fs::create_dir_all(out.join("latest"))?;
    std::fs::write(out.join("latest/index.html"), redirect(root, target))?;
    std::fs::create_dir_all(out.join("versions"))?;
    std::fs::write(
        out.join("versions/index.html"),
        page(
            root,
            "All versions",
            "",
            &format!("<h1>All versions</h1>\n{}", version_list(root, v)),
        ),
    )?;
    std::fs::write(out.join("404.js"), SCRIPT_404)?;
    std::fs::write(
        out.join("404.html"),
        page(
            root,
            "Page not found",
            &format!("<script src=\"{root}404.js\" defer></script>\n"),
            &format!(
                "<h1>Page not found</h1>\n<p id=\"not-in-version\" hidden></p>\n<p>There is no such page. These versions of the documentation exist:</p>\n{}",
                version_list(root, v)
            ),
        ),
    )?;
    Ok(())
}
