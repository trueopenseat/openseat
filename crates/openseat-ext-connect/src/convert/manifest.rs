//! Reading `manifest.json`.
//!
//! Tolerant of fields it does not use, which both clients add over time;
//! strict about the type of every field it uses. A field the Hub does not
//! act on but a publisher may expect to matter gives a note for the log.

use super::{Refusal, codes, refusal, shown};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

/// The longest text read from a used field. Paths are checked again with
/// their own limit.
const MAX_TEXT: usize = 4096;

/// The `description` fields copied into a lockfile record of a package from
/// version control, in the order renv writes them.
pub(crate) const REMOTE_FIELDS: &[&str] = &[
    "RemoteType",
    "RemoteHost",
    "RemoteUsername",
    "RemoteRepo",
    "RemoteRef",
    "RemoteSha",
    "RemoteSubdir",
    "RemoteUrl",
];

/// What the converter uses of a manifest.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Manifest {
    pub appmode: String,
    pub entrypoint: Option<String>,
    pub primary_rmd: Option<String>,
    pub primary_html: Option<String>,
    /// The R version.
    pub platform: Option<String>,
    pub python: Option<Python>,
    pub quarto_engines: Vec<String>,
    pub packages: BTreeMap<String, Package>,
    /// The keys of `files`, as written.
    pub files: Vec<String>,
    /// Lines for the log: what the manifest asks for and the Hub does not do.
    pub ignored: Vec<String>,
}

/// The `python` section.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Python {
    pub version: Option<String>,
    /// `package_manager.name`: `pip`, `uv` or `none`.
    pub package_manager: Option<String>,
    pub package_file: Option<String>,
}

/// One entry of `packages`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Package {
    /// The repository's name, or `github`, `gitlab`, `bitbucket`,
    /// `Bioconductor`.
    pub source: Option<String>,
    /// The repository's address.
    pub repository: Option<String>,
    /// `description.Package`.
    pub name: Option<String>,
    /// `description.Version`.
    pub version: Option<String>,
    /// The `Remote…` fields of `description` that are present.
    pub remotes: Vec<(&'static str, String)>,
}

pub(crate) fn invalid(field: &str, why: impl std::fmt::Display) -> Refusal {
    refusal(
        codes::MANIFEST_INVALID,
        format!("manifest.json: `{field}` {why}"),
        Some(field.to_owned()),
    )
}

fn object<'a>(
    value: Option<&'a Value>,
    field: &str,
) -> Result<Option<&'a Map<String, Value>>, Refusal> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(map)) => Ok(Some(map)),
        Some(_) => Err(invalid(field, "must be an object")),
    }
}

fn text(value: Option<&Value>, field: &str) -> Result<Option<String>, Refusal> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.len() > MAX_TEXT => Err(invalid(
            field,
            format_args!("is longer than {MAX_TEXT} bytes"),
        )),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(invalid(field, "must be a text")),
    }
}

/// Whether a field is present with a value that asks for something.
fn asks(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
        Some(_) => true,
    }
}

impl Manifest {
    /// Reads a manifest. Its size is checked by the caller.
    pub fn parse(bytes: &[u8]) -> Result<Manifest, Refusal> {
        let value: Value = serde_json::from_slice(bytes).map_err(|e| {
            refusal(
                codes::MANIFEST_INVALID,
                format!("manifest.json is not valid JSON: {e}"),
                None,
            )
        })?;
        let Value::Object(top) = value else {
            return Err(refusal(
                codes::MANIFEST_INVALID,
                "manifest.json must hold a JSON object",
                None,
            ));
        };
        match top.get("version") {
            None | Some(Value::Null) => {}
            Some(v) if v.as_u64() == Some(1) => {}
            Some(v) => {
                return Err(invalid(
                    "version",
                    format_args!(
                        "is {}; the Hub reads manifests of version 1",
                        shown(&v.to_string())
                    ),
                ));
            }
        }
        let mut m = Manifest::default();

        let metadata = object(top.get("metadata"), "metadata")?
            .ok_or_else(|| invalid("metadata", "is missing"))?;
        m.appmode = text(metadata.get("appmode"), "metadata.appmode")?
            .ok_or_else(|| invalid("metadata.appmode", "is missing"))?;
        m.entrypoint = text(metadata.get("entrypoint"), "metadata.entrypoint")?;
        m.primary_rmd = text(metadata.get("primary_rmd"), "metadata.primary_rmd")?;
        m.primary_html = text(metadata.get("primary_html"), "metadata.primary_html")?;
        if let Some(category) = text(
            metadata.get("content_category"),
            "metadata.content_category",
        )? && !category.is_empty()
        {
            m.ignored.push(format!(
                "manifest.json gives the content category `{}`; the Hub does not use it",
                shown(&category)
            ));
        }

        if metadata.get("has_parameters") == Some(&Value::Bool(true)) {
            m.ignored.push(
                "manifest.json says the document has parameters; the Hub does not read \
                 them from the document. Parameters and variants are declared in the project \
                 file, with the Hub's CLI; a publish from here keeps the declarations of the \
                 active version"
                    .to_owned(),
            );
        }

        m.platform = text(top.get("platform"), "platform")?;

        if let Some(python) = object(top.get("python"), "python")? {
            let mut p = Python {
                version: text(python.get("version"), "python.version")?,
                ..Python::default()
            };
            if let Some(pm) = object(python.get("package_manager"), "python.package_manager")? {
                p.package_manager = text(pm.get("name"), "python.package_manager.name")?;
                p.package_file = text(
                    pm.get("package_file"),
                    "python.package_manager.package_file",
                )?;
                if asks(pm.get("allow_uv")) {
                    m.ignored.push(
                        "manifest.json's `allow_uv` is not used: the Hub always builds Python \
                         environments with uv"
                            .to_owned(),
                    );
                }
            }
            m.python = Some(p);
        }

        if let Some(quarto) = object(top.get("quarto"), "quarto")? {
            if let Some(version) = text(quarto.get("version"), "quarto.version")? {
                m.ignored.push(format!(
                    "manifest.json names Quarto {}; the Hub renders with the Quarto the \
                     operator installed",
                    shown(&version)
                ));
            }
            match quarto.get("engines") {
                None | Some(Value::Null) => {}
                Some(Value::Array(engines)) => {
                    for (i, engine) in engines.iter().enumerate() {
                        let field = format!("quarto.engines[{i}]");
                        if let Some(engine) = text(Some(engine), &field)? {
                            m.quarto_engines.push(engine);
                        }
                    }
                }
                Some(_) => return Err(invalid("quarto.engines", "must be a list of texts")),
            }
        }

        if let Some(packages) = object(top.get("packages"), "packages")? {
            for (key, entry) in packages {
                let field = format!("packages.{}", shown(key));
                let entry = object(Some(entry), &field)?
                    .ok_or_else(|| invalid(&field, "must be an object"))?;
                let description_field = format!("{field}.description");
                let description = object(entry.get("description"), &description_field)?
                    .ok_or_else(|| invalid(&description_field, "is missing"))?;
                let mut package = Package {
                    source: text(entry.get("Source"), &format!("{field}.Source"))?,
                    repository: text(entry.get("Repository"), &format!("{field}.Repository"))?,
                    name: text(
                        description.get("Package"),
                        &format!("{description_field}.Package"),
                    )?,
                    version: text(
                        description.get("Version"),
                        &format!("{description_field}.Version"),
                    )?,
                    remotes: Vec::new(),
                };
                for name in REMOTE_FIELDS {
                    let value = text(
                        description.get(*name),
                        &format!("{description_field}.{name}"),
                    )?;
                    if let Some(value) = value {
                        package.remotes.push((name, value));
                    }
                }
                m.packages.insert(key.clone(), package);
            }
        }

        let files =
            object(top.get("files"), "files")?.ok_or_else(|| invalid("files", "is missing"))?;
        m.files = files.keys().cloned().collect();

        if let Some(environment) = object(top.get("environment"), "environment")? {
            // The keys the Hub does not know, named in one note: a
            // manifest must not be able to fill the log.
            let mut unknown = Vec::new();
            for (key, value) in environment {
                if !asks(Some(value)) {
                    continue;
                }
                if !matches!(
                    key.as_str(),
                    "image" | "environment_management" | "python" | "r" | "quarto"
                ) {
                    unknown.push(key);
                    continue;
                }
                m.ignored.push(match key.as_str() {
                    "image" => "manifest.json asks for an execution image; the Hub runs content \
                                in its own sandbox and does not use it"
                        .to_owned(),
                    "environment_management" => "manifest.json asks the server not to install \
                                                 packages; the Hub always installs them from \
                                                 the lockfile"
                        .to_owned(),
                    "python" | "r" | "quarto" => format!(
                        "manifest.json's `environment.{key}` requirements are not used; the \
                         version is the one the manifest names, matched against the server's"
                    ),
                    _ => continue,
                });
            }
            if !unknown.is_empty() {
                let named: Vec<String> = unknown
                    .iter()
                    .take(20)
                    .map(|key| format!("`{}`", shown(key)))
                    .collect();
                let more = match unknown.len().saturating_sub(named.len()) {
                    0 => String::new(),
                    n => format!(" and {n} more"),
                };
                m.ignored.push(format!(
                    "manifest.json's `environment` keys {}{more} are not used",
                    named.join(", ")
                ));
            }
        }
        if asks(top.get("nodejs")) {
            m.ignored
                .push("manifest.json has a Node.js section; the Hub does not use it".to_owned());
        }
        if asks(top.get("integration_requests")) {
            m.ignored.push(
                "manifest.json asks for integrations; the Hub does not set them up from a \
                 bundle. See `openseat integrations`"
                    .to_owned(),
            );
        }
        Ok(m)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code_and_detail(text: &str) -> (openseat_types::ErrorCode, Option<String>) {
        let r = Manifest::parse(text.as_bytes()).unwrap_err();
        (r.code, r.detail)
    }

    #[test]
    fn unknown_fields_are_ignored() {
        let m = Manifest::parse(
            br#"{"version": 1, "surprise": [1, 2], "metadata": {"appmode": "shiny", "new": {}},
                "files": {"app.R": {"checksum": "x", "more": 1}}, "users": null}"#,
        )
        .unwrap();
        assert_eq!(m.appmode, "shiny");
        assert_eq!(m.files, ["app.R"]);
        assert!(m.ignored.is_empty());
    }

    #[test]
    fn a_used_field_of_the_wrong_type_is_named() {
        let cases = [
            (r#"[]"#, None),
            (
                r#"{"metadata": {"appmode": 3}, "files": {}}"#,
                Some("metadata.appmode"),
            ),
            (r#"{"metadata": {"appmode": "shiny"}}"#, Some("files")),
            (
                r#"{"metadata": {"appmode": "shiny"}, "files": []}"#,
                Some("files"),
            ),
            (
                r#"{"version": 2, "metadata": {"appmode": "shiny"}, "files": {}}"#,
                Some("version"),
            ),
            (
                r#"{"metadata": {"appmode": "shiny", "entrypoint": ["a"]}, "files": {}}"#,
                Some("metadata.entrypoint"),
            ),
            (
                r#"{"metadata": {"appmode": "shiny"}, "platform": 4.3, "files": {}}"#,
                Some("platform"),
            ),
            (
                r#"{"metadata": {"appmode": "shiny"}, "files": {}, "packages": {"a": {"Source": "CRAN"}}}"#,
                Some("packages.a.description"),
            ),
            (
                r#"{"metadata": {"appmode": "shiny"}, "files": {}, "packages": {"a": {"description": {"Version": 1}}}}"#,
                Some("packages.a.description.Version"),
            ),
            (
                r#"{"metadata": {"appmode": "quarto-static"}, "files": {}, "quarto": {"engines": "knitr"}}"#,
                Some("quarto.engines"),
            ),
        ];
        for (text, field) in cases {
            let (code, detail) = code_and_detail(text);
            assert_eq!(code, codes::MANIFEST_INVALID, "{text}");
            assert_eq!(detail.as_deref(), field, "{text}");
        }
    }

    #[test]
    fn a_huge_field_is_refused() {
        let long = "a".repeat(MAX_TEXT + 1);
        let text = format!(
            r#"{{"metadata": {{"appmode": "shiny", "entrypoint": "{long}"}}, "files": {{}}}}"#
        );
        let (_, detail) = code_and_detail(&text);
        assert_eq!(detail.as_deref(), Some("metadata.entrypoint"));
    }

    #[test]
    fn what_the_hub_does_not_do_is_noted() {
        let m = Manifest::parse(
            br#"{"metadata": {"appmode": "python-fastapi", "content_category": "site"},
                "environment": {"image": "ghcr.io/x", "environment_management": {"python": false},
                                "python": {"requires": "~=3.12.0"}},
                "python": {"version": "3.12.1", "package_manager": {"name": "pip", "allow_uv": true}},
                "nodejs": {"version": "20"}, "integration_requests": [{"guid": "x"}],
                "quarto": {"version": "1.4.0"}, "files": {}}"#,
        )
        .unwrap();
        assert_eq!(m.ignored.len(), 8, "{:?}", m.ignored);
    }
}
