//! `openseat-hub detect-interpreters`: finds the Python and R
//! installations of the host and prints them as configuration to paste.
//! The Hub never scans at start: the operator decides what is listed.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Where interpreters are looked for besides the `PATH`.
const EXTRA_DIRS: &[&str] = &[
    "/usr/local/bin",
    "/usr/bin",
    "/opt/python",
    "/opt/R",
    "/usr/lib/R/bin",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub version: String,
    pub path: PathBuf,
}

fn is_python_name(name: &str) -> bool {
    name == "python3"
        || name
            .strip_prefix("python3.")
            .is_some_and(|minor| !minor.is_empty() && minor.bytes().all(|b| b.is_ascii_digit()))
}

/// The directories to look in: the `PATH`, the usual places, and one
/// level below `/opt/python` and `/opt/R` (`/opt/python/3.13.1/bin`).
fn search_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect())
        .unwrap_or_default();
    for extra in EXTRA_DIRS {
        let extra = Path::new(extra);
        dirs.push(extra.to_owned());
        if let Ok(entries) = std::fs::read_dir(extra) {
            dirs.extend(entries.flatten().map(|e| e.path().join("bin")));
        }
    }
    dirs
}

fn run(program: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .ok()?;
    output.status.success().then(|| {
        String::from_utf8_lossy(&output.stdout).into_owned()
            + &String::from_utf8_lossy(&output.stderr)
    })
}

/// The first word that looks like a version: `4.5.1` in `R version 4.5.1`.
pub fn version_in(text: &str) -> Option<String> {
    text.split_whitespace()
        .find(|word| {
            word.as_bytes().first().is_some_and(u8::is_ascii_digit)
                && word.contains('.')
                && word.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        })
        .map(str::to_owned)
}

/// The interpreters in `dirs`: one per version, the first found.
pub fn detect_in(dirs: &[PathBuf]) -> (Vec<Found>, Vec<Found>) {
    let mut python: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut r: BTreeMap<String, PathBuf> = BTreeMap::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut names: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        names.sort();
        for path in names {
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !path.is_absolute() || !path.is_file() {
                continue;
            }
            if is_python_name(name) {
                let version = run(
                    &path,
                    &["-c", "import platform; print(platform.python_version())"],
                )
                .and_then(|text| version_in(&text));
                if let Some(version) = version {
                    python.entry(version).or_insert(path);
                }
            } else if name == "R"
                && let Some(version) = run(&path, &["--version"]).and_then(|t| version_in(&t))
            {
                r.entry(version).or_insert(path);
            }
        }
    }
    let list = |found: BTreeMap<String, PathBuf>| {
        found
            .into_iter()
            .map(|(version, path)| Found { version, path })
            .collect()
    };
    (list(python), list(r))
}

fn quoted(text: &str) -> String {
    toml::Value::String(text.to_owned()).to_string()
}

/// The `[[interpreters.*]]` tables for what was found.
pub fn to_toml(python: &[Found], r: &[Found]) -> String {
    let mut out = String::new();
    for (kind, list) in [("python", python), ("r", r)] {
        for found in list {
            out.push_str(&format!(
                "[[interpreters.{kind}]]\nversion = {}\npath = {}\n\n",
                quoted(&found.version),
                quoted(&found.path.to_string_lossy())
            ));
        }
    }
    out
}

/// What the command prints.
pub fn run_command() -> String {
    let (python, r) = detect_in(&search_dirs());
    if python.is_empty() && r.is_empty() {
        return "# No Python or R interpreter was found on the PATH or in the usual places.\n\
                # Install one, then list it in hub.toml:\n\
                #\n\
                # [[interpreters.python]]\n\
                # version = \"3.13\"\n\
                # path = \"/usr/bin/python3.13\"\n"
            .to_owned();
    }
    let mut out = format!(
        "# Paste into hub.toml, and remove what publishers should not use.\n\n{}",
        to_toml(&python, &r)
    );
    if !r.is_empty() {
        out.push_str(R_REPOSITORY_NOTE);
    }
    out
}

/// Printed when R is found: R content also needs a repository, and that
/// setting has no default.
pub const R_REPOSITORY_NOTE: &str = "\
# R content also needs a package repository, which has no default. Set it,
# and allow its host, for example:
#
# [repositories]
# r = \"https://<a CRAN-like repository>\"
# allowed_hosts = [\"pypi.org\", \"files.pythonhosted.org\", \"<its host>\"]
#
# `Rscript` must be in the same directory as each `R` listed above.
";

/// `openseat-hub detect-interpreters --image <name>` (§4, piece 4.3-I):
/// a container of the Hub, in the image of the `[[images]]` entry `name`
/// of the configuration's `podman` backend, tries the usual interpreters
/// and tools; what ran is printed as a starting list for the entry. As
/// `check`, it establishes the backend under its own label and stores
/// nothing. R is said, and not listed: the Hub does not run R on a
/// `podman` backend yet (C108).
pub async fn in_image(config_path: &Path, name: &str) -> Result<String, String> {
    use openseat_exec::backend::Backend;
    let config = crate::config::load(config_path)?;
    crate::listener::install_crypto_provider();
    // The entry of the kind with images: the one with its settings.
    let Some(entry) = config
        .backends
        .iter()
        .find(|b| b.podman_settings().is_some())
    else {
        return Err(
            "the configuration has no backend of kind `podman`: `--image` looks inside an image \
             of one. Without `--image`, the command looks at this host"
                .to_owned(),
        );
    };
    let Some(image) = config.images.iter().find(|i| i.name == name) else {
        let names: Vec<&str> = config.images.iter().map(|i| i.name.as_str()).collect();
        return Err(format!(
            "no `[[images]]` entry is named `{}`; the entries are: {}. Add the entry with its \
             `name` and `reference` first",
            name.escape_default(),
            if names.is_empty() {
                "none".to_owned()
            } else {
                names.join(", ")
            }
        ));
    };
    let (records, _, _) = crate::check::records_for_check(&config).await;
    let builds = crate::config::build_settings(&config);
    let slots = openseat_exec::env::BuildSlots::new(builds.max_concurrent);
    let settings = openseat_exec::kinds::podman_settings(
        &config,
        entry,
        &crate::config::layout(&config),
        builds,
        &slots,
        true,
        crate::config::deploy_config(&config).runs.log_limit,
    )?;
    let backend = openseat_exec::podman::PodmanBackend::installed(settings, records);
    backend.establish().await.map_err(|e| {
        format!(
            "the backend `{}` cannot be used: {} ({}). `openseat-hub check` says more",
            entry.name,
            e.message,
            e.code.as_str()
        )
    })?;
    let (id, found) = backend
        .detect_in_image(name)
        .await
        .map_err(|e| format!("{} ({})", e.message, e.code.as_str()))?;
    Ok(image_toml(name, &image.reference, &id, &found))
}

/// What `detect-interpreters --image` prints for what it found.
pub fn image_toml(
    name: &str,
    reference: &str,
    id: &str,
    found: &openseat_exec::podman::images::Detected,
) -> String {
    let mut out = format!(
        "# Found in the image `{name}` ({reference}, id {}) by a container of the Hub,\n\
         # which tried the usual paths. Put what fits into its [[images]] entry, and\n\
         # remove what publishers should not use.\n",
        &id[..id.len().min(12)]
    );
    if found.python.is_empty() {
        out.push_str("# No Python interpreter was found in the usual paths.\n");
    } else {
        let list: Vec<String> = found
            .python
            .iter()
            .map(|(version, path)| {
                format!(
                    "{{ version = {}, path = {} }}",
                    quoted(version),
                    quoted(path)
                )
            })
            .collect();
        out.push_str(&format!("python = [{}]\n", list.join(", ")));
    }
    if found.tools.is_empty() {
        out.push_str(
            "# No uv was found: a Python environment on this backend needs the tool `uv`.\n\
             # Add it to the image, for example in /opt/uv.\n",
        );
    } else {
        let list: Vec<String> = found
            .tools
            .iter()
            .map(|(tool, dir)| format!("{tool} = {}", quoted(&dir.to_string_lossy())))
            .collect();
        out.push_str(&format!("tools = {{ {} }}\n", list.join(", ")));
    }
    for (version, path) in &found.r {
        out.push_str(&format!(
            "# Found R {version} at {path}, which is not listed: the Hub does not run R on a\n\
             # `podman` backend in this release (an R bundle is `backend.image_unusable`).\n"
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn script(dir: &Path, name: &str, body: &str) {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// [4.3-I] `detect-interpreters --image` prints the entry's lines
    /// for what ran, says R and refuses to list it (C108), and says when
    /// no uv was found.
    #[test]
    fn what_is_found_in_an_image_is_printed_as_its_entry() {
        use openseat_exec::podman::images::Detected;
        let found = Detected {
            python: vec![("3.12".into(), "/usr/local/bin/python3.12".into())],
            r: vec![("4.4".into(), "/usr/bin/R".into())],
            tools: BTreeMap::from([("uv".to_owned(), PathBuf::from("/opt/uv"))]),
        };
        let id = "a".repeat(64);
        let text = image_toml("default", "localhost/py:1", &id, &found);
        assert!(text.contains("id aaaaaaaaaaaa)"), "{text}");
        assert!(
            text.contains(
                "python = [{ version = \"3.12\", path = \"/usr/local/bin/python3.12\" }]\n"
            ),
            "{text}"
        );
        assert!(text.contains("tools = { uv = \"/opt/uv\" }\n"), "{text}");
        assert!(
            text.contains("Found R 4.4 at /usr/bin/R, which is not listed"),
            "{text}"
        );
        // What is not a comment parses as the entry's keys.
        let keys: String = text
            .lines()
            .filter(|l| !l.starts_with('#'))
            .map(|l| format!("{l}\n"))
            .collect();
        let table: toml::Table = toml::from_str(&keys).unwrap();
        assert!(table.contains_key("python") && table.contains_key("tools"));
        let none = image_toml("bare", "localhost/bare:1", &id, &Detected::default());
        assert!(none.contains("No Python interpreter"), "{none}");
        assert!(none.contains("No uv was found"), "{none}");
    }

    #[test]
    fn interpreters_are_found_by_name_and_listed_once_per_version() {
        let dir = tempfile::tempdir().unwrap();
        script(dir.path(), "python3", "echo 3.13.1");
        script(dir.path(), "python3.13", "echo 3.13.1");
        script(dir.path(), "python3.12", "echo 3.12.9");
        script(dir.path(), "python3-config", "echo 9.9.9");
        script(dir.path(), "pythonw", "echo 9.9.9");
        script(
            dir.path(),
            "R",
            "echo 'R version 4.5.1 (2025-06-13) -- \"Great Square Root\"'",
        );
        script(dir.path(), "broken", "exit 1");
        let (python, r) = detect_in(&[dir.path().to_owned(), dir.path().join("absent")]);
        let versions: Vec<&str> = python.iter().map(|f| f.version.as_str()).collect();
        assert_eq!(versions, ["3.12.9", "3.13.1"]);
        // The first name in order stands for the version.
        assert_eq!(python[1].path, dir.path().join("python3"));
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].version, "4.5.1");
    }

    #[test]
    fn the_output_is_configuration_the_hub_accepts() {
        let python = [Found {
            version: "3.13.1".into(),
            path: "/opt/py \"x\"/bin/python3".into(),
        }];
        let r = [Found {
            version: "4.5.1".into(),
            path: "/usr/bin/R".into(),
        }];
        let text = format!(
            "[server]\nhub_host = \"hub.example.com\"\n[content]\nmode = \"subdomain\"\n\
             domain = \"apps.example.com\"\n{}",
            to_toml(&python, &r)
        );
        let config = openseat_types::config::HubConfig::parse(&text).unwrap();
        assert_eq!(config.interpreters.python[0].version, "3.13.1");
        assert_eq!(
            config.interpreters.python[0].path,
            PathBuf::from("/opt/py \"x\"/bin/python3")
        );
        assert_eq!(config.interpreters.r[0].path, PathBuf::from("/usr/bin/R"));
    }

    #[test]
    fn the_note_about_the_r_repository_is_only_comments() {
        assert!(R_REPOSITORY_NOTE.lines().all(|line| line.starts_with('#')));
        assert!(R_REPOSITORY_NOTE.contains("no default"));
        let parsed: toml::Table = R_REPOSITORY_NOTE.parse().unwrap();
        assert!(parsed.is_empty());
    }

    #[test]
    fn a_version_is_the_first_dotted_number() {
        assert_eq!(version_in("Python 3.13.1").as_deref(), Some("3.13.1"));
        assert_eq!(
            version_in("R version 4.5.1 (2025-06-13)").as_deref(),
            Some("4.5.1")
        );
        assert_eq!(version_in("no version here"), None);
    }
}
