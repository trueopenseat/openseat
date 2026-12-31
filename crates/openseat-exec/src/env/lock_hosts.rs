//! What a lockfile names: the hosts packages are downloaded from, and the
//! sources that are not package repositories.
//!
//! A frozen restore downloads from the URLs recorded in the lockfile, so
//! the lockfile is read before a build and refused when it names a host
//! outside `repositories.allowed_hosts`.

use crate::backend::EnvKind;
use openseat_types::config::repository_port;
use openseat_types::error::{Error, ErrorCode, Result};
use std::collections::BTreeSet;

/// The largest lockfile read. Larger ones are refused, not parsed.
pub const MAX_LOCKFILE_BYTES: u64 = 16 * 1024 * 1024;

/// What a lockfile says that matters before a build.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LockInfo {
    /// The Python requirement the lockfile records, such as `>=3.11`.
    pub requires_python: Option<String>,
    /// The R version an `renv.lock` records.
    pub r_version: Option<String>,
    /// The name of the bundle's own project, from a `uv.lock`.
    pub project_name: Option<String>,
    /// Every host a download URL names, lower-case.
    pub hosts: BTreeSet<String>,
    /// Packages taken from a local path, other than the project itself.
    pub local_paths: Vec<String>,
    /// Packages taken from a version-control URL.
    pub vcs: Vec<String>,
    /// Packages taken from a URL that is not a repository's.
    pub direct_urls: Vec<String>,
    /// Download URLs that cannot be used at all, each with the reason.
    pub unusable: Vec<String>,
}

/// The kind of a lockfile, from its file name.
pub fn kind_of(file_name: &str) -> Option<EnvKind> {
    match file_name {
        "uv.lock" => Some(EnvKind::PythonUvLock),
        "renv.lock" => Some(EnvKind::RRenv),
        "pylock.toml" => Some(EnvKind::PythonPylock),
        name => {
            let middle = name.strip_prefix("pylock.")?.strip_suffix(".toml")?;
            (!middle.is_empty() && !middle.contains('.')).then_some(EnvKind::PythonPylock)
        }
    }
}

/// Reads a lockfile of the given kind.
pub fn read(kind: EnvKind, text: &str) -> Result<LockInfo> {
    match kind {
        EnvKind::PythonUvLock => read_uv_lock(text),
        EnvKind::PythonPylock => read_pylock(text),
        EnvKind::RRenv => read_renv_lock(text),
        EnvKind::RustCargo => Err(super::rust_cargo::not_built_yet()),
        // Read by `mix_lock`, which answers with another structure.
        EnvKind::ElixirMix => Err(super::elixir_mix::built_in_two_phases()),
        // It has no lockfile.
        EnvKind::PrebuiltBinary => Err(super::uploaded_program_refused()),
    }
}

fn unreadable(file: &str, why: impl std::fmt::Display) -> Error {
    Error::new(
        ErrorCode::RestorePackageBuildFailed,
        format!("`{file}` cannot be read as a lockfile: {why}. Make it again with its tool"),
    )
}

fn package_name(package: &toml::Table) -> String {
    package
        .get("name")
        .and_then(toml::Value::as_str)
        .unwrap_or("(unnamed)")
        .to_owned()
}

fn parse_toml(file: &str, text: &str) -> Result<toml::Table> {
    text.parse::<toml::Table>()
        .map_err(|e| unreadable(file, e.message()))
}

fn tables(value: Option<&toml::Value>) -> impl Iterator<Item = &toml::Table> {
    value
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(toml::Value::as_table)
}

/// Reads a `uv.lock`.
pub fn read_uv_lock(text: &str) -> Result<LockInfo> {
    let root = parse_toml("uv.lock", text)?;
    let mut info = LockInfo {
        requires_python: root
            .get("requires-python")
            .and_then(toml::Value::as_str)
            .map(str::to_owned),
        ..LockInfo::default()
    };
    let packages = root.get("package");
    if packages.is_some_and(|p| !p.is_array()) {
        return Err(unreadable("uv.lock", "`package` is not a list of tables"));
    }
    for package in tables(packages) {
        let name = package_name(package);
        let source = package.get("source").and_then(toml::Value::as_table);
        let get = |key: &str| {
            source
                .and_then(|s| s.get(key))
                .and_then(toml::Value::as_str)
        };
        if let Some(url) = get("git") {
            info.vcs.push(format!("{name} from {url}"));
        } else if let Some(url) = get("url") {
            info.direct_urls.push(format!("{name} from {url}"));
            info.note_url(&name, url);
        } else if let Some(path) = get("path")
            .or_else(|| get("directory"))
            .or_else(|| get("editable"))
            .or_else(|| get("virtual"))
        {
            // Every uv.lock records the project itself with a local source.
            // That entry is not a dependency on a local path.
            let is_project = path == "." && (get("editable").is_some() || get("virtual").is_some());
            if is_project && info.project_name.is_none() {
                info.project_name = Some(name.clone());
            } else {
                info.local_paths.push(format!("{name} from {path}"));
            }
        } else if let Some(registry) = get("registry") {
            if registry.contains("://") {
                info.note_url(&name, registry);
            } else {
                // A registry that is a directory of files on the publisher's
                // machine.
                info.local_paths.push(format!("{name} from {registry}"));
            }
        } else {
            info.unusable.push(format!(
                "{name}: its source is of a form this server does not know"
            ));
        }
        let sdist = package.get("sdist").and_then(toml::Value::as_table);
        let wheels = tables(package.get("wheels"));
        for artifact in sdist.into_iter().chain(wheels) {
            match artifact.get("url").and_then(toml::Value::as_str) {
                Some(url) => {
                    info.note_url(&name, url);
                    if artifact.get("hash").and_then(toml::Value::as_str).is_none() {
                        info.unusable.push(format!("{name}: {url} has no hash"));
                    }
                }
                None => {
                    if let Some(path) = artifact.get("path").and_then(toml::Value::as_str) {
                        info.local_paths.push(format!("{name} from {path}"));
                    }
                }
            }
        }
    }
    Ok(info)
}

/// Reads a `pylock.toml`.
pub fn read_pylock(text: &str) -> Result<LockInfo> {
    let root = parse_toml("pylock.toml", text)?;
    let mut info = LockInfo {
        requires_python: root
            .get("requires-python")
            .and_then(toml::Value::as_str)
            .map(str::to_owned),
        ..LockInfo::default()
    };
    let packages = root.get("packages");
    if packages.is_some_and(|p| !p.is_array()) {
        return Err(unreadable(
            "pylock.toml",
            "`packages` is not a list of tables",
        ));
    }
    for package in tables(packages) {
        let name = package_name(package);
        let table = |key: &str| package.get(key).and_then(toml::Value::as_table);
        if let Some(index) = package.get("index").and_then(toml::Value::as_str) {
            info.note_url(&name, index);
        }
        if let Some(vcs) = table("vcs") {
            let url = vcs.get("url").and_then(toml::Value::as_str).unwrap_or("?");
            info.vcs.push(format!("{name} from {url}"));
        }
        if let Some(directory) = table("directory") {
            let path = directory
                .get("path")
                .and_then(toml::Value::as_str)
                .unwrap_or("?");
            info.local_paths.push(format!("{name} from {path}"));
        }
        let archive = table("archive");
        if let Some(archive) = archive {
            match archive.get("url").and_then(toml::Value::as_str) {
                Some(url) => info.direct_urls.push(format!("{name} from {url}")),
                None => info
                    .local_paths
                    .push(format!("{name} from a local archive")),
            }
        }
        let wheels = tables(package.get("wheels"));
        for artifact in table("sdist").into_iter().chain(archive).chain(wheels) {
            match artifact.get("url").and_then(toml::Value::as_str) {
                Some(url) => {
                    info.note_url(&name, url);
                    let hashed = artifact
                        .get("hashes")
                        .and_then(toml::Value::as_table)
                        .is_some_and(|h| !h.is_empty());
                    if !hashed {
                        info.unusable.push(format!("{name}: {url} has no hash"));
                    }
                }
                None => {
                    if artifact.get("path").is_some() && archive.is_none() {
                        info.local_paths.push(format!("{name} from a local file"));
                    }
                }
            }
        }
    }
    Ok(info)
}

/// Reads an `renv.lock`. Not verified against renv: no R on the machine
/// this was written on.
pub fn read_renv_lock(text: &str) -> Result<LockInfo> {
    let root: serde_json::Value =
        serde_json::from_str(text).map_err(|e| unreadable("renv.lock", e))?;
    let mut info = LockInfo {
        r_version: root["R"]["Version"].as_str().map(str::to_owned),
        ..LockInfo::default()
    };
    // The repository URLs of the lockfile are not used: the restore
    // overrides them with the server's `repositories.r`.
    let Some(packages) = root["Packages"].as_object() else {
        return Err(unreadable("renv.lock", "it has no `Packages`"));
    };
    for (name, package) in packages {
        let source = package["Source"].as_str().unwrap_or("unknown");
        match source {
            "Repository" => {}
            "Local" => info.local_paths.push(format!("{name} from a local file")),
            "GitHub" | "GitLab" | "Bitbucket" | "git2r" | "Git" => {
                let from = package["RemoteUrl"]
                    .as_str()
                    .or(package["RemoteRepo"].as_str())
                    .unwrap_or(source);
                info.vcs.push(format!("{name} from {from}"));
            }
            "URL" => {
                let url = package["RemoteUrl"].as_str().unwrap_or("?");
                info.direct_urls.push(format!("{name} from {url}"));
                info.note_url(name, url);
            }
            other => info.unusable.push(format!(
                "{name}: source `{other}` is not restored by this server"
            )),
        }
    }
    Ok(info)
}

impl LockInfo {
    fn note_url(&mut self, package: &str, url: &str) {
        match host_of(url) {
            Ok(host) => {
                self.hosts.insert(host);
            }
            Err(why) => self.unusable.push(format!("{package}: {url} {why}")),
        }
    }

    /// Whether an environment from this lockfile is private to its space:
    /// it names something that is not a package of a repository.
    pub fn is_private(&self) -> bool {
        !self.local_paths.is_empty() || !self.vcs.is_empty() || !self.direct_urls.is_empty()
    }

    /// Checks the lockfile against the allowed hosts and against what this
    /// release can restore.
    ///
    /// * A version-control source, a local path or an unusable URL fails
    ///   with `restore.unsupported_source`.
    /// * A host that is not allowed fails with `restore.repository_denied`,
    ///   naming the host.
    pub fn check(&self, allowed_hosts: &[String]) -> Result<()> {
        let unsupported = |what: &str, items: &[String], advice: &str| {
            Error::new(
                ErrorCode::RestoreUnsupportedSource,
                format!("the lockfile takes {what}: {}. {advice}", items.join("; ")),
            )
            .with_detail(items)
        };
        if !self.vcs.is_empty() {
            return Err(unsupported(
                "packages from version control, which this server does not fetch",
                &self.vcs,
                "Publish the package to a repository the server allows and lock again",
            ));
        }
        if !self.local_paths.is_empty() {
            return Err(unsupported(
                "packages from local paths, and a build is given the lockfile only",
                &self.local_paths,
                "Publish the package to a repository the server allows and lock again",
            ));
        }
        if !self.unusable.is_empty() {
            return Err(unsupported(
                "downloads this server cannot make",
                &self.unusable,
                "Lock again against an https repository that gives hashes",
            ));
        }
        let allowed: BTreeSet<String> = allowed_hosts
            .iter()
            .map(|h| h.trim().to_ascii_lowercase())
            .collect();
        let denied: Vec<&str> = self
            .hosts
            .iter()
            .filter(|h| !allowed.contains(*h))
            .map(String::as_str)
            .collect();
        if let Some(first) = denied.first() {
            return Err(Error::new(
                ErrorCode::RestoreRepositoryDenied,
                format!(
                    "the lockfile downloads from `{first}`, which is not in \
                     `repositories.allowed_hosts`. Add the host there, or make the lockfile \
                     against an allowed repository"
                ),
            )
            .with_detail(serde_json::json!({ "hosts": denied })));
        }
        Ok(())
    }
}

/// Which of the repositories of `hub.toml` a build cannot fetch from because
/// their address names a port its proxy does not serve, and what to do; each
/// is a key and its value. `ports` is `BuildSettings::proxy_ports`, which is
/// 443 on a server. `None` when there is none.
pub fn port_problem(repositories: &[(&str, &str)], ports: &[u16]) -> Option<String> {
    let named: Vec<String> = repositories
        .iter()
        .filter(|(_, url)| {
            repository_port(url).is_some_and(|port| !ports.iter().any(|p| u32::from(*p) == port))
        })
        .map(|(key, url)| format!("`{key}` is `{url}`"))
        .collect();
    (!named.is_empty()).then(|| {
        format!(
            "{}, and a build reaches port 443 only. The operator serves the repository on port \
             443, for example behind a reverse proxy, and corrects the address in `hub.toml`",
            named.join(", ")
        )
    })
}

/// Why nothing can be fetched from `repositories.r`, and what to do, if
/// that is so. Otherwise its host.
pub fn r_host(url: &str) -> std::result::Result<String, String> {
    host_of(url).map_err(|why| {
        port_problem(&[("repositories.r", url)], &[443]).unwrap_or_else(|| {
            format!("`repositories.r` is `{url}`, which {why}; set it to an https URL")
        })
    })
}

/// The host of an `https` URL on the default port, lower-case. Anything
/// else is an error that says why, to follow the URL in a message.
pub fn host_of(url: &str) -> std::result::Result<String, &'static str> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("HTTPS://"))
        .ok_or("is not an https URL")?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains('@') {
        return Err("carries a user name or password");
    }
    if authority.contains(['[', ']']) {
        return Err("names an address, not a host name");
    }
    let host = match authority.rsplit_once(':') {
        Some((host, "443")) => host,
        Some(_) => return Err("names a port other than 443"),
        None => authority,
    };
    let valid = !host.is_empty()
        && host.len() <= 253
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
        && !host.starts_with(['.', '-'])
        && !host.ends_with('-');
    if !valid {
        return Err("does not name a valid host");
    }
    Ok(host.trim_end_matches('.').to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    const UV_LOCK: &str = include_str!("../../tests/fixtures/uv/uv.lock");
    const PYLOCK: &str = include_str!("../../tests/fixtures/pylock/pylock.toml");

    fn pypi() -> Vec<String> {
        vec!["pypi.org".into(), "files.pythonhosted.org".into()]
    }

    fn hosts(info: &LockInfo) -> Vec<&str> {
        info.hosts.iter().map(String::as_str).collect()
    }

    #[test]
    fn a_real_uv_lock_names_its_hosts_and_its_project() {
        let info = read_uv_lock(UV_LOCK).unwrap();
        assert_eq!(hosts(&info), ["files.pythonhosted.org", "pypi.org"]);
        assert_eq!(info.project_name.as_deref(), Some("tiny-app"));
        assert_eq!(info.requires_python.as_deref(), Some(">=3.11"));
        // The project's own entry has a local source and does not count.
        assert!(!info.is_private());
        info.check(&pypi()).unwrap();
    }

    #[test]
    fn a_real_pylock_names_its_hosts() {
        let info = read_pylock(PYLOCK).unwrap();
        assert_eq!(hosts(&info), ["files.pythonhosted.org"]);
        assert!(info.requires_python.is_some());
        assert!(!info.is_private());
        info.check(&pypi()).unwrap();
    }

    #[test]
    fn a_host_that_is_not_allowed_is_denied_by_name() {
        let info = read_uv_lock(UV_LOCK).unwrap();
        let err = info.check(&["pypi.org".to_owned()]).unwrap_err();
        assert_eq!(err.code, ErrorCode::RestoreRepositoryDenied);
        assert!(
            err.message.contains("`files.pythonhosted.org`"),
            "{}",
            err.message
        );
        assert_eq!(err.detail.unwrap()["hosts"][0], "files.pythonhosted.org");
        // The allow-list is compared without regard to case.
        info.check(&["PyPI.org".to_owned(), " files.pythonhosted.org ".to_owned()])
            .unwrap();
    }

    #[test]
    fn a_host_is_not_allowed_because_it_ends_like_an_allowed_one() {
        let lock = UV_LOCK.replace(
            "files.pythonhosted.org",
            "evil-files.pythonhosted.org.attacker.example",
        );
        let err = read_uv_lock(&lock).unwrap().check(&pypi()).unwrap_err();
        assert_eq!(err.code, ErrorCode::RestoreRepositoryDenied);
        assert!(err.message.contains("attacker.example"));
    }

    fn uv_lock_with(source: &str) -> String {
        format!(
            "version = 1\nrequires-python = \">=3.12\"\n\n[[package]]\nname = \"dep\"\n\
             version = \"1.0\"\nsource = {source}\n\n[[package]]\nname = \"app\"\n\
             version = \"0.1\"\nsource = {{ editable = \".\" }}\n"
        )
    }

    #[test]
    fn version_control_sources_are_unsupported() {
        let lock = uv_lock_with("{ git = \"https://github.com/a/b?rev=1#abc\" }");
        let info = read_uv_lock(&lock).unwrap();
        assert!(info.is_private());
        assert!(info.hosts.is_empty(), "a git host is never contacted");
        let err = info.check(&pypi()).unwrap_err();
        assert_eq!(err.code, ErrorCode::RestoreUnsupportedSource);
        assert!(err.message.contains("dep from https://github.com/a/b"));
    }

    #[test]
    fn local_paths_make_an_environment_private_and_are_not_restored() {
        for source in [
            "{ path = \"../dep\" }",
            "{ directory = \"vendor/dep\" }",
            "{ editable = \"libs/dep\" }",
            "{ virtual = \"libs/dep\" }",
            "{ path = \".\" }",
            "{ registry = \"../wheels\" }",
        ] {
            let info = read_uv_lock(&uv_lock_with(source)).unwrap();
            assert!(info.is_private(), "{source}");
            assert_eq!(info.project_name.as_deref(), Some("app"), "{source}");
            let err = info.check(&pypi()).unwrap_err();
            assert_eq!(err.code, ErrorCode::RestoreUnsupportedSource, "{source}");
        }
    }

    #[test]
    fn a_second_entry_that_claims_to_be_the_project_counts_as_a_local_path() {
        let lock = uv_lock_with("{ virtual = \".\" }");
        let info = read_uv_lock(&lock).unwrap();
        assert_eq!(info.project_name.as_deref(), Some("dep"));
        assert_eq!(info.local_paths, ["app from ."]);
    }

    #[test]
    fn a_direct_url_is_checked_like_any_host_and_makes_the_environment_private() {
        let lock = uv_lock_with("{ url = \"https://downloads.example.com/dep-1.0.tar.gz\" }");
        let info = read_uv_lock(&lock).unwrap();
        assert!(info.is_private());
        let err = info.check(&pypi()).unwrap_err();
        assert_eq!(err.code, ErrorCode::RestoreRepositoryDenied);
        assert!(err.message.contains("downloads.example.com"));
        let mut allowed = pypi();
        allowed.push("downloads.example.com".into());
        info.check(&allowed).unwrap();
    }

    #[test]
    fn urls_that_are_not_plain_https_are_unusable() {
        for (url, why) in [
            ("http://pypi.org/simple", "not an https URL"),
            ("https://user:pw@pypi.org/simple", "user name"),
            ("https://pypi.org:8443/simple", "port other than 443"),
            ("https://[::1]/simple", "an address"),
            ("https:///simple", "valid host"),
            ("https://pypi.org%2eevil.example/x", "valid host"),
            ("file:///etc/passwd", "not an https URL"),
        ] {
            let lock = uv_lock_with(&format!("{{ registry = \"{url}\" }}"));
            let err = read_uv_lock(&lock).unwrap().check(&pypi()).unwrap_err();
            assert_eq!(err.code, ErrorCode::RestoreUnsupportedSource, "{url}");
            assert!(err.message.contains(why), "{url}: {}", err.message);
        }
        assert_eq!(host_of("https://PyPI.org:443/simple").unwrap(), "pypi.org");
        assert_eq!(host_of("https://pypi.org.").unwrap(), "pypi.org");
    }

    #[test]
    fn an_artifact_without_a_hash_is_refused() {
        let lock = UV_LOCK.replace(
            ", hash = \"sha256:946d195a0d259cbba61165e88e65941f16e9b36ea6ddb97f00452bae8b1287d3\"",
            "",
        );
        assert_ne!(lock, UV_LOCK);
        let err = read_uv_lock(&lock).unwrap().check(&pypi()).unwrap_err();
        assert_eq!(err.code, ErrorCode::RestoreUnsupportedSource);
        assert!(err.message.contains("has no hash"));

        let pylock = PYLOCK.replace("hashes = { sha256 = \"946d195a0d259cbba61165e88e65941f16e9b36ea6ddb97f00452bae8b1287d3\" }", "hashes = { }");
        assert_ne!(pylock, PYLOCK);
        let err = read_pylock(&pylock).unwrap().check(&pypi()).unwrap_err();
        assert!(err.message.contains("has no hash"));
    }

    #[test]
    fn pylock_sources_are_classified() {
        let lock = "lock-version = \"1.0\"\ncreated-by = \"x\"\n\n\
            [[packages]]\nname = \"a\"\nvcs = { type = \"git\", url = \"https://github.com/a/a\", commit-id = \"1\" }\n\n\
            [[packages]]\nname = \"b\"\ndirectory = { path = \"./b\" }\n\n\
            [[packages]]\nname = \"c\"\nindex = \"https://mirror.example/simple\"\n\
            archive = { url = \"https://dl.example/c.zip\", hashes = { sha256 = \"00\" } }\n";
        let info = read_pylock(lock).unwrap();
        assert_eq!(info.vcs.len(), 1);
        assert_eq!(info.local_paths, ["b from ./b"]);
        assert_eq!(info.direct_urls.len(), 1);
        assert_eq!(hosts(&info), ["dl.example", "mirror.example"]);
        assert_eq!(
            info.check(&pypi()).unwrap_err().code,
            ErrorCode::RestoreUnsupportedSource
        );
    }

    #[test]
    fn lockfiles_that_are_not_lockfiles_are_refused() {
        for text in ["not toml [", "package = 3", "\u{0}"] {
            let err = read_uv_lock(text).unwrap_err();
            assert_eq!(err.code, ErrorCode::RestorePackageBuildFailed, "{text:?}");
        }
        assert!(read_pylock("packages = \"x\"").is_err());
        assert!(read_renv_lock("{}").is_err());
        assert!(read_renv_lock("[").is_err());
        // An empty lockfile names nothing and is allowed.
        read_uv_lock("version = 1").unwrap().check(&[]).unwrap();
    }

    #[test]
    fn an_renv_lock_is_classified() {
        let lock = r#"{
          "R": { "Version": "4.4.1", "Repositories": [{ "Name": "CRAN", "URL": "https://cloud.r-project.org" }] },
          "Packages": {
            "shiny": { "Package": "shiny", "Version": "1.9.1", "Source": "Repository", "Repository": "CRAN" },
            "mine": { "Package": "mine", "Version": "0.1", "Source": "GitHub", "RemoteRepo": "mine" }
          }
        }"#;
        let info = read_renv_lock(lock).unwrap();
        assert_eq!(info.r_version.as_deref(), Some("4.4.1"));
        assert_eq!(info.vcs, ["mine from mine"]);
        assert!(
            info.hosts.is_empty(),
            "the lockfile's repository URL is overridden"
        );
        let only_cran = lock.replace("GitHub", "Repository");
        read_renv_lock(&only_cran).unwrap().check(&[]).unwrap();
    }

    #[test]
    fn the_kind_follows_the_file_name() {
        assert_eq!(kind_of("uv.lock"), Some(EnvKind::PythonUvLock));
        assert_eq!(kind_of("pylock.toml"), Some(EnvKind::PythonPylock));
        assert_eq!(kind_of("pylock.prod.toml"), Some(EnvKind::PythonPylock));
        assert_eq!(kind_of("renv.lock"), Some(EnvKind::RRenv));
        for name in [
            "pylock..toml",
            "pylock.a.b.toml",
            "requirements.txt",
            "poetry.lock",
            "",
        ] {
            assert_eq!(kind_of(name), None, "{name}");
        }
    }
}
