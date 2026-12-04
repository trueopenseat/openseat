//! An `renv.lock` written from a manifest's `packages` (C18, E19).
//!
//! Only `platform` and `packages` are read. No `Hash` and no dependency
//! fields are written: renv reads dependencies from the packages it
//! downloads.

use super::manifest::{Manifest, Package, invalid};
use super::{Refusal, codes, refusal, shown};
use serde::Serialize;
use std::collections::BTreeMap;

/// The longest repository name accepted.
const MAX_REPOSITORY_NAME: usize = 100;
/// The longest repository address accepted.
const MAX_ADDRESS: usize = 2048;
/// The longest value of a `Remote…` field accepted.
const MAX_REMOTE: usize = 1024;
/// How many refused packages a message names.
const NAMED: usize = 20;

#[derive(Serialize)]
struct Lockfile {
    #[serde(rename = "R")]
    r: RSection,
    #[serde(rename = "Packages")]
    packages: BTreeMap<String, Record>,
}

#[derive(Serialize)]
struct RSection {
    #[serde(rename = "Version")]
    version: String,
    #[serde(rename = "Repositories")]
    repositories: Vec<Repository>,
}

#[derive(Serialize)]
struct Repository {
    #[serde(rename = "Name")]
    name: String,
    #[serde(rename = "URL")]
    url: String,
}

/// One package's record. A `BTreeMap` would sort the fields; renv writes
/// them in this order, and so does the research's converter.
#[derive(Serialize)]
struct Record {
    #[serde(rename = "Package")]
    package: String,
    #[serde(rename = "Version")]
    version: String,
    #[serde(rename = "Source")]
    source: &'static str,
    #[serde(rename = "Repository", skip_serializing_if = "Option::is_none")]
    repository: Option<String>,
    #[serde(flatten)]
    remotes: RemoteFields,
}

/// The `Remote…` fields, in the order of `REMOTE_FIELDS`.
struct RemoteFields(Vec<(&'static str, String)>);

impl Serialize for RemoteFields {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (name, value) in &self.0 {
            map.serialize_entry(name, value)?;
        }
        map.end()
    }
}

/// What was generated.
pub(crate) struct Generated {
    pub bytes: Vec<u8>,
    pub notes: Vec<String>,
}

/// Whether a text is an R package name: a letter, then letters, digits
/// and dots, not ending in a dot.
fn package_name(name: &str) -> bool {
    let mut chars = name.chars();
    name.len() >= 2
        && name.len() <= 100
        && chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '.')
        && !name.ends_with('.')
}

/// Whether a text is an R package version: at least two numbers separated
/// by `.` or `-`.
fn package_version(version: &str) -> bool {
    let parts: Vec<&str> = version.split(['.', '-']).collect();
    version.len() <= 64
        && parts.len() >= 2
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

/// Whether a text is an R version, as the `r` type setting accepts it.
pub(crate) fn interpreter_version(version: &str) -> bool {
    let parts: Vec<&str> = version.split('.').collect();
    parts.len() <= 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.len() <= 4 && p.bytes().all(|b| b.is_ascii_digit()))
}

fn plain_text(value: &str, max: usize) -> bool {
    !value.is_empty() && value.len() <= max && !value.chars().any(char::is_control)
}

fn address(url: &str) -> bool {
    (url.starts_with("https://") || url.starts_with("http://"))
        && url.len() <= MAX_ADDRESS
        && !url.chars().any(|c| c.is_control() || c.is_whitespace())
}

/// The lockfile's `Source` for a package from version control.
fn version_control(source: &str) -> Option<&'static str> {
    match source.to_ascii_lowercase().as_str() {
        "github" => Some("GitHub"),
        "gitlab" => Some("GitLab"),
        "bitbucket" => Some("Bitbucket"),
        _ => None,
    }
}

fn names(list: &[String]) -> String {
    let mut text: Vec<String> = list.iter().take(NAMED).map(|n| format!("`{n}`")).collect();
    if list.len() > NAMED {
        text.push(format!("and {} more", list.len() - NAMED));
    }
    text.join(", ")
}

/// Writes the lockfile. The caller has checked that `packages` is not
/// empty.
pub(crate) fn generate(m: &Manifest) -> Result<Generated, Refusal> {
    let platform = m.platform.as_deref().ok_or_else(|| {
        invalid(
            "platform",
            "is missing: the R version is needed to write renv.lock",
        )
    })?;
    if !interpreter_version(platform) {
        return Err(invalid(
            "platform",
            format_args!("is `{}`, not an R version such as `4.3.3`", shown(platform)),
        ));
    }
    let mut repositories: Vec<Repository> = Vec::new();
    let mut packages = BTreeMap::new();
    let mut refused = Vec::new();
    let mut from_version_control = Vec::new();
    for (key, entry) in &m.packages {
        let field = format!("packages.{}", shown(key));
        if !package_name(key) {
            return Err(invalid(&field, "is not an R package name"));
        }
        let Package {
            source,
            repository,
            name,
            version,
            remotes,
        } = entry;
        if name.as_deref() != Some(key.as_str()) {
            return Err(invalid(
                &format!("{field}.description.Package"),
                format_args!("must be `{key}`"),
            ));
        }
        let version = version.as_deref().unwrap_or_default();
        if !package_version(version) {
            return Err(invalid(
                &format!("{field}.description.Version"),
                format_args!(
                    "is `{}`, not a package version such as `1.2.3`",
                    shown(version)
                ),
            ));
        }
        let source = source.as_deref().unwrap_or_default();
        let repository = repository.as_deref().filter(|r| !r.is_empty());
        let mut record = Record {
            package: key.clone(),
            version: version.to_owned(),
            source: "Repository",
            repository: None,
            remotes: RemoteFields(Vec::new()),
        };
        if let Some(vcs) = version_control(source) {
            for (name, value) in remotes {
                if !plain_text(value, MAX_REMOTE) {
                    return Err(invalid(
                        &format!("{field}.description.{name}"),
                        "must be a text of one line",
                    ));
                }
            }
            record.source = vcs;
            record.remotes = RemoteFields(remotes.clone());
            from_version_control.push(key.clone());
        } else if source.eq_ignore_ascii_case("bioconductor") {
            refused.push(key.clone());
            continue;
        } else if let (true, Some(url)) = (!source.is_empty(), repository) {
            if !plain_text(source, MAX_REPOSITORY_NAME) {
                return Err(invalid(
                    &format!("{field}.Source"),
                    "is not a repository name",
                ));
            }
            if !address(url) {
                return Err(invalid(
                    &format!("{field}.Repository"),
                    format_args!("is `{}`, not an http or https address", shown(url)),
                ));
            }
            match repositories.iter().find(|r| r.name == source) {
                Some(known) if known.url != url => {
                    return Err(refusal(
                        codes::MANIFEST_INVALID,
                        format!(
                            "manifest.json names the repository `{}` with two addresses: `{}` \
                             and `{}`",
                            shown(source),
                            shown(&known.url),
                            shown(url)
                        ),
                        Some(format!("{field}.Repository")),
                    ));
                }
                Some(_) => {}
                None => repositories.push(Repository {
                    name: source.to_owned(),
                    url: url.to_owned(),
                }),
            }
            record.repository = Some(source.to_owned());
        } else {
            refused.push(key.clone());
            continue;
        }
        packages.insert(key.clone(), record);
    }
    if !refused.is_empty() {
        return Err(refusal(
            codes::PACKAGE_SOURCE_UNSUPPORTED,
            format!(
                "the Hub cannot install {}: they come from Bioconductor, from a repository \
                 without an address, or from an unknown source. Install them from CRAN or a \
                 CRAN-like repository, or publish with an renv.lock",
                names(&refused)
            ),
            Some(
                refused
                    .iter()
                    .take(NAMED)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(","),
            ),
        ));
    }
    let mut notes = vec![format!(
        "the bundle has no renv.lock; one was written from manifest.json for R {platform} with \
         {} packages",
        packages.len()
    )];
    for r in &repositories {
        notes.push(format!(
            "packages of the repository `{}` ({}) are looked for in the server's R repositories",
            shown(&r.name),
            shown(&r.url)
        ));
    }
    if !from_version_control.is_empty() {
        notes.push(format!(
            "{} come from version control; the lockfile records them as renv would",
            names(&from_version_control)
        ));
    }
    let lockfile = Lockfile {
        r: RSection {
            version: platform.to_owned(),
            repositories,
        },
        packages,
    };
    let mut bytes = serde_json::to_vec_pretty(&lockfile).map_err(|e| {
        refusal(
            codes::MANIFEST_INVALID,
            format!("renv.lock could not be written: {e}"),
            None,
        )
    })?;
    bytes.push(b'\n');
    Ok(Generated { bytes, notes })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_versions() {
        assert!(package_name("R6"));
        assert!(package_name("data.table"));
        assert!(!package_name("a"));
        assert!(!package_name("6R"));
        assert!(!package_name("x\"y"));
        assert!(!package_name("ab."));
        assert!(package_version("0.1-3"));
        assert!(package_version("1.15.0"));
        assert!(!package_version("1"));
        assert!(!package_version("1.0; rm"));
        assert!(!package_version(""));
        assert!(interpreter_version("4.3.3"));
        assert!(!interpreter_version("4.3.3.1"));
        assert!(!interpreter_version("R 4.3"));
        assert!(address("https://packagemanager.posit.co/cran/latest"));
        assert!(!address("file:///srv/cran"));
        assert!(!address("https://a b"));
    }
}
