//! Connect's application modes and the Hub content types they become.

use super::manifest::{Manifest, invalid};
use super::paths::{Archive, field_refusal, named_file, normalise, setting_path_problem};
use super::{Refusal, codes, refusal, shown};
use std::collections::{BTreeMap, BTreeSet};

/// The modes of applications, milestone 3b.1.
pub const APPLICATION_MODES: &[&str] = &[
    "shiny",
    "api",
    "python-shiny",
    "python-fastapi",
    "python-streamlit",
];

/// The modes of documents with a Hub type, milestone 3b.2.
pub const DOCUMENT_MODES: &[&str] = &["quarto-static", "rmd-static"];

/// The mode of finished HTML, served by the `static` type.
pub const STATIC_MODE: &str = "static";

/// The Hub's content type for finished files.
pub const STATIC_TYPE: &str = "static";

/// The longest Python entry point accepted.
const MAX_ENTRYPOINT: usize = 200;

/// Which language's packages a bundle needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Language {
    R,
    Python,
    Neither,
}

/// What a mode becomes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Target {
    pub content_type: &'static str,
    pub settings: BTreeMap<String, String>,
    pub language: Language,
    /// Files the settings name, which must be kept.
    pub needs: BTreeSet<String>,
}

impl Target {
    fn new(content_type: &'static str, language: Language) -> Self {
        Self {
            content_type,
            settings: BTreeMap::new(),
            language,
            needs: BTreeSet::new(),
        }
    }

    fn set(&mut self, name: &str, value: &str) {
        self.settings.insert(name.to_owned(), value.to_owned());
    }
}

fn unsupported(mode: &str, static_type: bool) -> Refusal {
    let mut modes: Vec<&str> = APPLICATION_MODES
        .iter()
        .chain(DOCUMENT_MODES)
        .copied()
        .collect();
    if static_type {
        modes.push(STATIC_MODE);
    }
    refusal(
        codes::MODE_UNSUPPORTED,
        format!(
            "the bundle's mode is `{}`, and the Hub has no content type for it. The modes the \
             Hub publishes: {}",
            shown(mode),
            modes.join(", ")
        ),
        Some(shown(mode)),
    )
}

/// Chooses the content type and its settings. `static_type`: whether the
/// Hub has the `static` type.
pub(crate) fn target(
    m: &Manifest,
    archive: &Archive<'_>,
    static_type: bool,
) -> Result<Target, Refusal> {
    match m.appmode.as_str() {
        "shiny" => {
            let mut t = Target::new("shiny-r", Language::R);
            if archive.has("app.R") {
                t.needs.insert("app.R".to_owned());
            } else if archive.has("ui.R") && archive.has("server.R") {
                t.needs.extend(["ui.R".to_owned(), "server.R".to_owned()]);
            } else {
                return Err(refusal(
                    codes::MANIFEST_INVALID,
                    "a Shiny bundle must hold `app.R`, or `ui.R` and `server.R`, at its top",
                    Some("files".to_owned()),
                ));
            }
            t.set("appdir", ".");
            Ok(t)
        }
        "api" => {
            let mut t = Target::new("plumber", Language::R);
            let Some(file) = ["plumber.R", "entrypoint.R"]
                .into_iter()
                .find(|f| archive.has(f))
            else {
                return Err(refusal(
                    codes::MANIFEST_INVALID,
                    "a Plumber bundle must hold `plumber.R` or `entrypoint.R` at its top",
                    Some("files".to_owned()),
                ));
            };
            t.set("entrypoint", file);
            t.needs.insert(file.to_owned());
            Ok(t)
        }
        "python-shiny" | "python-fastapi" => {
            let content_type = if m.appmode == "python-shiny" {
                "shiny-python"
            } else {
                "fastapi"
            };
            let mut t = Target::new(content_type, Language::Python);
            let (entrypoint, file) = python_entrypoint(m, archive)?;
            t.set("entrypoint", &entrypoint);
            t.needs.extend(file);
            Ok(t)
        }
        "python-streamlit" => {
            let mut t = Target::new("streamlit", Language::Python);
            let file = streamlit_entrypoint(m, archive)?;
            t.set("entrypoint", &file);
            t.needs.insert(file);
            Ok(t)
        }
        "quarto-static" => {
            let language = quarto_language(m, archive)?;
            let mut t = Target::new("quarto", language);
            if let Some(input) = quarto_input(m, archive)? {
                t.set("input", &input);
                t.needs.insert(input);
            } else {
                t.needs.insert("_quarto.yml".to_owned());
            }
            Ok(t)
        }
        "rmd-static" => {
            let mut t = Target::new("rmarkdown", Language::R);
            let (field, raw) = match (&m.primary_rmd, &m.entrypoint) {
                (Some(rmd), _) => ("metadata.primary_rmd", rmd),
                (None, Some(entry)) => ("metadata.entrypoint", entry),
                (None, None) => {
                    return Err(invalid(
                        "metadata.primary_rmd",
                        "is missing: the manifest names no document to render",
                    ));
                }
            };
            let input = named_file(archive, field, raw)?;
            t.set("input", &input);
            t.needs.insert(input);
            Ok(t)
        }
        STATIC_MODE if static_type => {
            let mut t = Target::new(STATIC_TYPE, Language::Neither);
            let (field, raw) = match (&m.primary_html, &m.entrypoint) {
                (Some(html), _) => ("metadata.primary_html", html),
                (None, Some(entry)) => ("metadata.entrypoint", entry),
                (None, None) => {
                    return Err(invalid(
                        "metadata.primary_html",
                        "is missing: the manifest names no page to serve",
                    ));
                }
            };
            let page = named_file(archive, field, raw)?;
            let (directory, index) = match page.rsplit_once('/') {
                Some((directory, index)) => (directory, index),
                None => (".", page.as_str()),
            };
            t.set("directory", directory);
            t.set("index", index);
            t.needs.insert(page.clone());
            Ok(t)
        }
        other => Err(unsupported(other, static_type)),
    }
}

/// Whether a text is a dotted Python name: letters, digits and `_`
/// between single dots.
fn dotted_name(text: &str) -> bool {
    !text.is_empty()
        && text.split('.').all(|part| {
            !part.is_empty() && part.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
}

/// The `module:object` of an ASGI application. A bare module `m` becomes
/// `m:app`, Connect's default. Also returns the module's file, where it is
/// in the archive.
fn python_entrypoint(
    m: &Manifest,
    archive: &Archive<'_>,
) -> Result<(String, Option<String>), Refusal> {
    const FIELD: &str = "metadata.entrypoint";
    let raw = m.entrypoint.as_deref().ok_or_else(|| {
        invalid(
            FIELD,
            "is missing: name the module, such as `app` or `app:app`",
        )
    })?;
    let bad = || {
        field_refusal(
            FIELD,
            raw,
            "must be a module or `module:object`: letters, digits, `_`, `.` and at most one `:`",
        )
    };
    if raw.len() > MAX_ENTRYPOINT || raw.matches(':').count() > 1 {
        return Err(bad());
    }
    let (module, object) = raw.split_once(':').unwrap_or((raw, "app"));
    // A file name, as a publisher may write it: `app.py` is the module
    // `app` when the file is there.
    // `src/main.py` is the module `src.main`.
    let from_file;
    let module = match module.strip_suffix(".py") {
        Some(stem) if archive.has(module) => {
            from_file = stem.replace('/', ".");
            from_file.as_str()
        }
        _ => module,
    };
    if !dotted_name(module) || !dotted_name(object) {
        return Err(bad());
    }
    let file = format!("{}.py", module.replace('.', "/"));
    let file = archive.has(&file).then_some(file);
    Ok((format!("{module}:{object}"), file))
}

/// Streamlit runs a file: `metadata.entrypoint` if it names one, else the
/// bare module `m` as `m.py`.
fn streamlit_entrypoint(m: &Manifest, archive: &Archive<'_>) -> Result<String, Refusal> {
    const FIELD: &str = "metadata.entrypoint";
    let raw = m.entrypoint.as_deref().ok_or_else(|| {
        invalid(
            FIELD,
            "is missing: name the application's file, such as `app.py`",
        )
    })?;
    let path = normalise(raw);
    if archive.has(path) {
        return named_file(archive, FIELD, raw);
    }
    if raw.len() <= MAX_ENTRYPOINT && dotted_name(raw) {
        let file = format!("{}.py", raw.replace('.', "/"));
        if archive.has(&file) {
            return named_file(archive, FIELD, &file);
        }
    }
    Err(refusal(
        codes::MANIFEST_INVALID,
        format!(
            "manifest.json: `{FIELD}` is `{}`, which names no file of the bundle",
            shown(raw)
        ),
        Some(FIELD.to_owned()),
    ))
}

/// Whether a path names a document Quarto renders.
fn is_document(path: &str) -> bool {
    path.ends_with(".qmd") || path.ends_with(".Rmd") || path.ends_with(".rmd")
}

/// The document a Quarto bundle renders, or `None` for a project. The
/// rules of §4, in order: `primary_rmd`; `entrypoint` if it names a
/// document or a notebook; the only document among the listed files; a
/// project with `_quarto.yml`.
fn quarto_input(m: &Manifest, archive: &Archive<'_>) -> Result<Option<String>, Refusal> {
    if let Some(rmd) = &m.primary_rmd {
        return named_file(archive, "metadata.primary_rmd", rmd).map(Some);
    }
    if let Some(entry) = &m.entrypoint {
        let path = normalise(entry);
        if is_document(path) || path.ends_with(".ipynb") {
            return named_file(archive, "metadata.entrypoint", entry).map(Some);
        }
    }
    let documents: BTreeSet<&str> = m
        .files
        .iter()
        .map(|f| normalise(f))
        .filter(|f| is_document(f))
        .collect();
    if documents.len() == 1 {
        let only = documents.into_iter().next().unwrap_or_default();
        if let Some(problem) = setting_path_problem(only) {
            return Err(field_refusal("files", only, problem));
        }
        return named_file(archive, "files", only).map(Some);
    }
    if archive.has("_quarto.yml") {
        return Ok(None);
    }
    Err(invalid(
        "metadata.primary_rmd",
        format_args!(
            "is missing, and the bundle has {} .qmd or .Rmd files and no _quarto.yml: the \
             manifest names no document to render. Publish the document itself, or add \
             _quarto.yml",
            documents.len()
        ),
    ))
}

/// The language of a Quarto bundle: R when it carries R packages, Python
/// when it has a Python section, neither for a document without code.
/// With both, the engines decide.
fn quarto_language(m: &Manifest, archive: &Archive<'_>) -> Result<Language, Refusal> {
    let r = archive.has("renv.lock") || !m.packages.is_empty();
    let python = m.python.is_some();
    match (r, python) {
        (true, false) => Ok(Language::R),
        (false, true) => Ok(Language::Python),
        (false, false) => Ok(Language::Neither),
        (true, true) => {
            let knitr = m.quarto_engines.iter().any(|e| e == "knitr");
            let jupyter = m.quarto_engines.iter().any(|e| e == "jupyter");
            match (knitr, jupyter) {
                (true, false) => Ok(Language::R),
                (false, true) => Ok(Language::Python),
                _ => Err(refusal(
                    codes::MANIFEST_INVALID,
                    "the manifest names R packages and Python, and a Quarto space uses one of \
                     them. Publish the document with one language",
                    Some("quarto.engines".to_owned()),
                )),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_names() {
        assert!(dotted_name("app"));
        assert!(dotted_name("pkg.sub_1"));
        assert!(!dotted_name(""));
        assert!(!dotted_name("a..b"));
        assert!(!dotted_name(".a"));
        assert!(!dotted_name("a-b"));
        assert!(!dotted_name("--help"));
    }
}
