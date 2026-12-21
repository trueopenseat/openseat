//! The versions of the site: which tags are built, `versions.json`, the
//! redirects at the root and the root 404 page.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::process::Command;

/// How many minor versions are built besides `dev`.
const MINORS_BUILT: usize = 5;

/// A release tag `vX.Y.Z` and whether its tree can build a release of the
/// site: it holds the files of this versions logic (`BUILDABLE_MARKER`).
pub struct Tag {
    pub name: String,
    pub buildable: bool,
}

/// A file that exists from the piece that built versions on. A tag cut
/// before it cannot be rebuilt by the workflow, so it is only linked.
const BUILDABLE_MARKER: &str = "xtask/src/site/versions.rs";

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
    /// The address of the repository, for the links of `older`.
    pub repository: String,
}

impl Versions {
    /// The newest release, if there is one.
    pub fn newest(&self) -> Option<&str> {
        self.built.get(1).map(|b| b.id.as_str())
    }

    /// The version whose API documentation is the one to read: the newest
    /// release, or `dev` when there is no release.
    pub fn api_home(&self) -> &str {
        self.newest().unwrap_or("dev")
    }

    /// Whether the rustdoc of this version is published: only `dev` and the
    /// newest release have it, which keeps the site under the size limit of
    /// GitHub Pages.
    pub fn has_api(&self, id: &str) -> bool {
        id == "dev" || self.newest() == Some(id)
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

pub fn select(tags: &[Tag], repository: &str, dev_ref: &str) -> Versions {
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
        git_ref: dev_ref.to_owned(),
    }];
    let mut older = Vec::new();
    for ((a, b), (_, t)) in minors.iter().rev() {
        let id = format!("{a}.{b}");
        if t.buildable && built.len() <= MINORS_BUILT {
            built.push(Built {
                id,
                git_ref: format!("refs/tags/{}", t.name),
            });
        } else {
            let repository = repository.trim_end_matches('/');
            older.push((id, format!("{repository}/tree/{}/docs", t.name)));
        }
    }
    Versions {
        built,
        older,
        repository: repository.trim_end_matches('/').to_owned(),
    }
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
pub fn from_repository(repo: &Path, dev_ref: &str) -> Result<Versions, String> {
    let out = git(repo, &["tag", "--list", "v*"])?;
    if !out.status.success() {
        return Err("git tag --list failed".to_owned());
    }
    let mut tags = Vec::new();
    for name in String::from_utf8_lossy(&out.stdout).lines() {
        if parse(name).is_none() {
            continue;
        }
        let buildable = git(
            repo,
            &["cat-file", "-e", &format!("{name}:{BUILDABLE_MARKER}")],
        )?
        .status
        .success();
        tags.push(Tag {
            name: name.to_owned(),
            buildable,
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
    Ok(select(&tags, repository, dev_ref))
}

/// The matrix of the workflow:
/// `{"include":[{"id":"dev","ref":"main","api":true,"api_in":"0.2"},…]}`.
/// `api` says whether the rustdoc of that version is built and published;
/// `api_in` is the version that holds the API documentation to read.
pub fn matrix(v: &Versions) -> String {
    let items: Vec<String> = v
        .built
        .iter()
        .map(|b| {
            format!(
                "{{\"id\":\"{}\",\"ref\":\"{}\",\"api\":{},\"api_in\":\"{}\"}}",
                b.id,
                b.git_ref,
                v.has_api(&b.id),
                v.api_home()
            )
        })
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

/// The plan for the assembling job: the versions to build and the ones that are not.
pub fn plan_json(v: &Versions) -> String {
    let built: Vec<_> = v
        .built
        .iter()
        .map(|b| serde_json::json!({"id": b.id, "ref": b.git_ref}))
        .collect();
    let older: Vec<_> = v
        .older
        .iter()
        .map(|(id, url)| serde_json::json!({"id": id, "url": url}))
        .collect();
    serde_json::json!({"repository": v.repository, "built": built, "older": older}).to_string()
}

pub fn plan_from_json(text: &str) -> Result<Versions, String> {
    let j: serde_json::Value = serde_json::from_str(text).map_err(|e| format!("the plan: {e}"))?;
    let text_of = |v: &serde_json::Value, k: &str| {
        v.get(k)
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| format!("the plan has no `{k}`"))
    };
    let list = |k: &str| {
        j.get(k)
            .and_then(serde_json::Value::as_array)
            .cloned()
            .ok_or_else(|| format!("the plan has no `{k}`"))
    };
    let mut built = Vec::new();
    for b in list("built")? {
        built.push(Built {
            id: text_of(&b, "id")?,
            git_ref: text_of(&b, "ref")?,
        });
    }
    let mut older = Vec::new();
    for o in list("older")? {
        older.push((text_of(&o, "id")?, text_of(&o, "url")?));
    }
    if built.first().map(|b| b.id.as_str()) != Some("dev") {
        return Err("the plan does not start with dev".to_owned());
    }
    Ok(Versions {
        built,
        older,
        repository: text_of(&j, "repository")?,
    })
}

fn copy_dir(from: &Path, to: &Path) -> io::Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let (f, t) = (e.path(), to.join(e.file_name()));
        if e.file_type()?.is_dir() {
            copy_dir(&f, &t)?;
        } else {
            std::fs::copy(&f, &t)?;
        }
    }
    Ok(())
}

/// The numbers of an id `X.Y`, for ordering.
fn minor_of(id: &str) -> (u64, u64) {
    let mut p = id.split('.').map(|n| n.parse().unwrap_or(0));
    (p.next().unwrap_or(0), p.next().unwrap_or(0))
}

/// Copies each version's built pages, from `<artifacts>/site-<id>/<id>/` (or
/// `<artifacts>/<id>/` when a single artifact was downloaded), into
/// `out`. `dev` must be there. A release whose build failed is left out and
/// is linked to its documents at its tag, like an older one. Returns the
/// versions that are on the site and the ids that were dropped.
pub fn collect(
    plan: &Versions,
    artifacts: &Path,
    out: &Path,
) -> Result<(Versions, Vec<String>), String> {
    let mut built = Vec::new();
    let mut older = plan.older.clone();
    let mut dropped = Vec::new();
    for b in &plan.built {
        // Several artifacts download to `<artifacts>/site-<id>/`; when there
        // is only one, the download step unpacks it into `<artifacts>/`.
        let nested = artifacts.join(format!("site-{}", b.id)).join(&b.id);
        let flat = artifacts.join(&b.id);
        let from = if nested.join("index.html").is_file() {
            nested
        } else {
            flat
        };
        if from.join("index.html").is_file() {
            copy_dir(&from, &out.join(&b.id)).map_err(|e| format!("copying {}: {e}", b.id))?;
            built.push(Built {
                id: b.id.clone(),
                git_ref: b.git_ref.clone(),
            });
        } else if b.id == "dev" {
            return Err("dev was not built; nothing is published".to_owned());
        } else {
            let tag = b.git_ref.trim_start_matches("refs/tags/");
            older.push((b.id.clone(), format!("{}/tree/{tag}/docs", plan.repository)));
            dropped.push(b.id.clone());
        }
    }
    older.sort_by_key(|(id, _)| std::cmp::Reverse(minor_of(id)));
    Ok((
        Versions {
            built,
            older,
            repository: plan.repository.clone(),
        },
        dropped,
    ))
}
