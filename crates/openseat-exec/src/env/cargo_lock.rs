//! `Cargo.lock`: what a Rust build would download, and from where (RS3).
//!
//! The lockfile is read before a build. Every source must be one the Hub
//! can fetch from, and every host it needs must be allowed. A build never
//! changes the lockfile.

use super::crate_store::Wanted;
use super::lock_hosts::{self, MAX_LOCKFILE_BYTES};
use openseat_types::config::{
    CRATES_IO_HOSTS, DEFAULT_CARGO_REPOSITORY, cargo_registry_host, https_url_host, repository_port,
};
use openseat_types::error::{Error, ErrorCode, Result};
use std::collections::BTreeSet;
use std::fmt::Write;

/// How Cargo writes the source of a package from crates.io, whether the
/// index is sparse or not.
pub const CRATES_IO_SOURCE: &str = "registry+https://github.com/rust-lang/crates.io-index";

/// What a git source asks for besides the commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GitRef {
    Branch(String),
    Tag(String),
    Rev(String),
    Default,
}

/// Where a locked package comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LockSource {
    CratesIo,
    /// A registry other than crates.io. `url` keeps its `sparse+` or
    /// `registry+` prefix, as Cargo writes it.
    Registry {
        url: String,
    },
    Git {
        url: String,
        host: String,
        reference: GitRef,
        /// Empty when the lockfile names none.
        commit: String,
    },
    /// A source the Hub does not install from, such as `git+ssh://...`.
    /// `check` refuses it.
    Other {
        text: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockedPackage {
    pub name: String,
    pub version: String,
    /// `None` for a package of the bundle itself (a path package).
    pub source: Option<LockSource>,
    pub checksum: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CargoLock {
    pub version: u32,
    pub packages: Vec<LockedPackage>,
}

/// A git source of the lockfile, without its commit: what a vendored build
/// replaces.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct GitSource {
    pub url: String,
    pub reference: GitRef,
}

impl PartialOrd for GitRef {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for GitRef {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        let key = |r: &GitRef| match r {
            GitRef::Branch(v) => (0, v.clone()),
            GitRef::Tag(v) => (1, v.clone()),
            GitRef::Rev(v) => (2, v.clone()),
            GitRef::Default => (3, String::new()),
        };
        key(self).cmp(&key(other))
    }
}

/// A registry the operator lists besides crates.io.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CargoRegistry {
    pub name: String,
    pub index: String,
    /// Whether a `token_file` is configured for it. The Hub never reads
    /// the file; the helper gives its token to the fetch step.
    pub token: bool,
}

/// What `CargoLock::check` judges the sources and hosts against.
#[derive(Clone, Debug)]
pub struct CargoRepositories<'a> {
    /// `repositories.cargo`.
    pub cargo: &'a str,
    pub registries: &'a [CargoRegistry],
    pub allowed_hosts: &'a [String],
    /// The ports the build's proxy serves.
    pub ports: &'a [u16],
}

fn missing(why: impl std::fmt::Display) -> Error {
    Error::new(
        ErrorCode::PlanLockfileMissing,
        format!("`Cargo.lock` cannot be read: {why}. Make it again with `cargo generate-lockfile`"),
    )
}

/// Reads a `Cargo.lock`. A file without `version` is version 1.
pub fn read(text: &str) -> Result<CargoLock> {
    if text.len() as u64 > MAX_LOCKFILE_BYTES {
        return Err(missing(format!(
            "it is larger than {} MiB",
            MAX_LOCKFILE_BYTES / (1024 * 1024)
        )));
    }
    let table: toml::Table = text
        .parse()
        .map_err(|e: toml::de::Error| missing(e.message()))?;
    let version = match table.get("version") {
        None => 1,
        Some(toml::Value::Integer(n)) if (1..=4).contains(n) => *n as u32,
        Some(toml::Value::Integer(n)) => {
            return Err(Error::new(
                ErrorCode::RestoreLockfileVersion,
                format!(
                    "`Cargo.lock` has version {n}, which this Hub does not read (it reads 1 to 4, so a newer one is too new); write it with a Cargo of 1.97 or older"
                ),
            ));
        }
        Some(_) => return Err(missing("`version` is not a number")),
    };
    let metadata = table.get("metadata").and_then(toml::Value::as_table);
    let mut packages = Vec::new();
    for entry in table
        .get("package")
        .and_then(toml::Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
    {
        let Some(entry) = entry.as_table() else {
            return Err(missing("a package is not a table"));
        };
        let text_of = |key: &str| entry.get(key).and_then(toml::Value::as_str);
        let (Some(name), Some(package_version)) = (text_of("name"), text_of("version")) else {
            return Err(missing("a package has no `name` or no `version`"));
        };
        let source = text_of("source").map(parse_source);
        let checksum = text_of("checksum").map(str::to_owned).or_else(|| {
            // Version 1 keeps the checksums in `[metadata]`.
            let source = text_of("source")?;
            metadata?
                .get(&format!("checksum {name} {package_version} ({source})"))?
                .as_str()
                .map(str::to_owned)
        });
        packages.push(LockedPackage {
            name: name.to_owned(),
            version: package_version.to_owned(),
            source,
            checksum,
        });
    }
    Ok(CargoLock { version, packages })
}

fn parse_source(text: &str) -> LockSource {
    let other = || LockSource::Other {
        text: text.escape_debug().to_string(),
    };
    if text.bytes().any(unsafe_in_source) {
        return other();
    }
    if text == CRATES_IO_SOURCE {
        return LockSource::CratesIo;
    }
    if text.starts_with("registry+") || text.starts_with("sparse+") {
        return LockSource::Registry {
            url: text.to_owned(),
        };
    }
    if let Some(rest) = text.strip_prefix("git+https://") {
        let (before, commit) = rest.split_once('#').unwrap_or((rest, ""));
        let (location, query) = before.split_once('?').unwrap_or((before, ""));
        let url = format!("https://{location}");
        // The host is read as the configuration reads a registry's: no
        // user name, a numeric port, a host name.
        let Some(host) = https_url_host(&url) else {
            return other();
        };
        let mut reference = GitRef::Default;
        for pair in query.split('&') {
            let make: fn(String) -> GitRef = match pair.split_once('=') {
                Some(("branch", _)) => GitRef::Branch,
                Some(("tag", _)) => GitRef::Tag,
                Some(("rev", _)) => GitRef::Rev,
                _ => continue,
            };
            let Some(value) = pair.split_once('=').and_then(|(_, v)| percent_decoded(v)) else {
                return other();
            };
            reference = make(value);
        }
        return LockSource::Git {
            url,
            host,
            reference,
            commit: commit.to_owned(),
        };
    }
    other()
}

/// A byte a source may not hold, raw or decoded: whitespace, a control
/// character, a quote or a backslash. The Hub writes sources into a Cargo
/// configuration, where these could end a string.
fn unsafe_in_source(b: u8) -> bool {
    b.is_ascii_whitespace() || b.is_ascii_control() || b == b'"' || b == b'\\'
}

/// `%XX` read as the byte it stands for (Cargo writes a reference so).
/// `None` when the result is not UTF-8 or holds a byte of
/// [`unsafe_in_source`].
fn percent_decoded(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        if bytes[at] == b'%'
            && at + 2 < bytes.len()
            && let (Some(high), Some(low)) = (hex(bytes[at + 1]), hex(bytes[at + 2]))
        {
            out.push((high * 16 + low) as u8);
            at += 3;
        } else {
            out.push(bytes[at]);
            at += 1;
        }
    }
    if out.iter().copied().any(unsafe_in_source) {
        return None;
    }
    String::from_utf8(out).ok()
}

/// The host of a registry URL, read as `hub.toml` reads `repositories.cargo`.
fn host_of_index(index: &str) -> Option<String> {
    cargo_registry_host(index).map(str::to_owned)
}

fn bare_index(index: &str) -> &str {
    index
        .strip_prefix("sparse+")
        .or_else(|| index.strip_prefix("registry+"))
        .unwrap_or(index)
        .trim_end_matches('/')
}

impl CargoLock {
    /// Refuses a source the Hub cannot trust, and a host that is not
    /// allowed, each with every fault of its kind at once. Returns the
    /// hosts the fetch phase needs, sorted, each once. With `vendored`
    /// the sources are checked and no host is needed.
    pub fn check(&self, repos: &CargoRepositories<'_>, vendored: bool) -> Result<Vec<String>> {
        let mut unsupported: Vec<String> = Vec::new();
        let mut hosts: BTreeSet<String> = BTreeSet::new();
        let mut crates_io = false;
        for package in &self.packages {
            let who = format!("`{} {}`", package.name, package.version);
            match &package.source {
                None => {}
                Some(LockSource::CratesIo) => {
                    if package.checksum.is_none() {
                        unsupported.push(format!("{who} has no checksum"));
                    }
                    crates_io = true;
                    hosts.extend(host_of_index(repos.cargo));
                    if repos.cargo == DEFAULT_CARGO_REPOSITORY {
                        hosts.extend(CRATES_IO_HOSTS.iter().map(|h| (*h).to_owned()));
                    }
                }
                Some(LockSource::Registry { url }) => {
                    let listed = repos
                        .registries
                        .iter()
                        .any(|r| bare_index(&r.index) == bare_index(url));
                    if !listed {
                        unsupported.push(format!(
                            "{who} comes from the registry `{}`, which `hub.toml` does not list",
                            bare_index(url)
                        ));
                    } else {
                        if package.checksum.is_none() {
                            unsupported.push(format!("{who} has no checksum"));
                        }
                        match host_of_index(url) {
                            Some(host) => {
                                hosts.insert(host);
                            }
                            None => unsupported.push(format!(
                                "{who} comes from `{}`, whose host cannot be read",
                                bare_index(url)
                            )),
                        }
                    }
                }
                Some(LockSource::Git { commit, host, .. }) => {
                    let exact = commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit());
                    if exact {
                        hosts.insert(host.clone());
                    } else {
                        unsupported.push(format!(
                            "{who} comes from a git source that names no commit of 40 hexadecimal characters"
                        ));
                    }
                }
                Some(LockSource::Other { text }) => {
                    unsupported.push(format!(
                        "{who} comes from `{text}`, which is neither crates.io, a listed registry nor `git+https://`"
                    ));
                }
            }
        }
        if !unsupported.is_empty() {
            return Err(Error::new(
                ErrorCode::RestoreUnsupportedSource,
                format!(
                    "`Cargo.lock` holds sources the Hub does not build from: {}. Use crates.io, a registry the operator lists, or `git+https://` with a locked commit",
                    unsupported.join("; ")
                ),
            ));
        }
        if vendored {
            return Ok(Vec::new());
        }
        let mut used: Vec<(&str, &str)> = Vec::new();
        if crates_io {
            used.push(("repositories.cargo", repos.cargo));
        }
        let keys: Vec<String> = (0..repos.registries.len())
            .map(|n| format!("repositories.cargo_registries[{n}].index"))
            .collect();
        for (key, registry) in keys.iter().zip(repos.registries) {
            if !self
                .used_registries(std::slice::from_ref(registry))
                .is_empty()
            {
                used.push((key, &registry.index));
            }
        }
        if let Some(why) = lock_hosts::port_problem(&used, repos.ports) {
            return Err(Error::new(
                ErrorCode::RestoreRepositoryDenied,
                format!(
                    "{why}. Or the project vendors its packages with `cargo vendor` and sets `[runtime] vendor`"
                ),
            ));
        }
        let other_port: Vec<String> = self
            .packages
            .iter()
            .filter_map(|p| match &p.source {
                Some(LockSource::Git { url, .. }) => {
                    let port = repository_port(url)?;
                    let served = repos.ports.iter().any(|p| u32::from(*p) == port);
                    (!served).then(|| format!("`{} {}` comes from `{url}`", p.name, p.version))
                }
                _ => None,
            })
            .collect();
        if !other_port.is_empty() {
            return Err(Error::new(
                ErrorCode::RestoreRepositoryDenied,
                format!(
                    "{}, and a build reaches port 443 only. The Git repository is served on port 443, for example behind a reverse proxy, and the project names that address. Or the project vendors its packages with `cargo vendor` and sets `[runtime] vendor`",
                    other_port.join(", ")
                ),
            ));
        }
        let denied: Vec<&String> = hosts
            .iter()
            .filter(|host| {
                !repos
                    .allowed_hosts
                    .iter()
                    .any(|allowed| allowed.eq_ignore_ascii_case(host))
            })
            .collect();
        if !denied.is_empty() {
            let mut list = String::new();
            for (n, host) in denied.iter().enumerate() {
                let _ = write!(list, "{}`{host}`", if n == 0 { "" } else { ", " });
            }
            return Err(Error::new(
                ErrorCode::RestoreRepositoryDenied,
                format!(
                    "`Cargo.lock` needs the hosts {list}, which are not in `repositories.allowed_hosts`. The operator adds them, or the project is vendored"
                ),
            ));
        }
        Ok(hosts.into_iter().collect())
    }

    /// Version 4 needs Cargo 1.78 or later.
    pub fn needs_cargo_178(&self) -> bool {
        self.version == 4
    }

    /// The git sources of the lockfile, each once, in order.
    pub fn git_sources(&self) -> Vec<GitSource> {
        let found: BTreeSet<GitSource> = self
            .packages
            .iter()
            .filter_map(|p| match &p.source {
                Some(LockSource::Git { url, reference, .. }) => Some(GitSource {
                    url: url.clone(),
                    reference: reference.clone(),
                }),
                _ => None,
            })
            .collect();
        found.into_iter().collect()
    }

    /// The listed registries the lockfile takes packages from, each once,
    /// in the order of the list. The index of each is the lockfile's own
    /// text of its source, so that Cargo matches it as it wrote it (the
    /// `sparse+` prefix and the trailing slash), whatever the operator
    /// wrote.
    pub fn used_registries(&self, listed: &[CargoRegistry]) -> Vec<CargoRegistry> {
        listed
            .iter()
            .filter_map(|registry| {
                self.packages.iter().find_map(|p| match &p.source {
                    Some(LockSource::Registry { url })
                        if bare_index(url) == bare_index(&registry.index) =>
                    {
                        Some(CargoRegistry {
                            name: registry.name.clone(),
                            index: url.clone(),
                            token: registry.token,
                        })
                    }
                    _ => None,
                })
            })
            .collect()
    }

    /// The crates the lockfile takes from a registry, each once: also those
    /// of other platforms, because Cargo asks a directory of crates for
    /// every one.
    pub fn wanted_archives(&self, listed: &[CargoRegistry]) -> Vec<Wanted> {
        let wanted: BTreeSet<Wanted> = self
            .packages
            .iter()
            .filter_map(|p| {
                let registry = match &p.source {
                    Some(LockSource::CratesIo) => "crates-io",
                    // `check` has refused one that is not listed; its empty
                    // name is one that the store does not take.
                    Some(LockSource::Registry { url }) => listed
                        .iter()
                        .find(|r| bare_index(&r.index) == bare_index(url))
                        .map_or("", |r| r.name.as_str()),
                    _ => return None,
                };
                Some(Wanted {
                    name: p.name.clone(),
                    version: p.version.clone(),
                    sha256: p.checksum.clone().unwrap_or_default(),
                    registry: registry.to_owned(),
                })
            })
            .collect();
        wanted.into_iter().collect()
    }

    /// The hosts of the git sources, sorted, each once.
    pub fn git_hosts(&self) -> Vec<String> {
        let hosts: BTreeSet<&String> = self
            .packages
            .iter()
            .filter_map(|p| match &p.source {
                Some(LockSource::Git { host, .. }) => Some(host),
                _ => None,
            })
            .collect();
        hosts.into_iter().cloned().collect()
    }

    /// The number of packages from a registry, for the log.
    pub fn registry_packages(&self) -> usize {
        self.packages
            .iter()
            .filter(|p| {
                matches!(
                    p.source,
                    Some(LockSource::CratesIo | LockSource::Registry { .. })
                )
            })
            .count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SUM: &str = "0000000000000000000000000000000000000000000000000000000000000001";
    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

    fn allowed(hosts: &[&str]) -> Vec<String> {
        hosts.iter().map(|h| (*h).to_owned()).collect()
    }

    fn repos<'a>(
        cargo: &'a str,
        registries: &'a [CargoRegistry],
        allowed_hosts: &'a [String],
    ) -> CargoRepositories<'a> {
        CargoRepositories {
            cargo,
            registries,
            allowed_hosts,
            ports: &[443],
        }
    }

    fn lock(version: Option<u32>, metadata: bool) -> String {
        let mut text = String::new();
        if let Some(v) = version {
            let _ = writeln!(text, "version = {v}\n");
        }
        let _ = write!(
            text,
            "[[package]]\nname = \"rust-std\"\nversion = \"0.1.0\"\n\n\
             [[package]]\nname = \"itoa\"\nversion = \"1.0.11\"\n\
             source = \"{CRATES_IO_SOURCE}\"\n"
        );
        if metadata {
            let _ = write!(
                text,
                "\n[metadata]\n\"checksum itoa 1.0.11 ({CRATES_IO_SOURCE})\" = \"{SUM}\"\n"
            );
        } else {
            let _ = writeln!(text, "checksum = \"{SUM}\"");
        }
        text
    }

    fn itoa(lock: &CargoLock) -> &LockedPackage {
        lock.packages.iter().find(|p| p.name == "itoa").unwrap()
    }

    #[test]
    fn each_lockfile_version_is_read_with_its_checksums() {
        let one = read(&lock(None, true)).unwrap();
        let two = read(&lock(Some(2), false)).unwrap();
        let three = read(&lock(Some(3), false)).unwrap();
        let four = read(&lock(Some(4), false)).unwrap();
        assert_eq!(
            [one.version, two.version, three.version, four.version],
            [1, 2, 3, 4]
        );
        for found in [&one, &two, &three, &four] {
            assert_eq!(itoa(found).checksum.as_deref(), Some(SUM));
            assert_eq!(itoa(found).source, Some(LockSource::CratesIo));
            assert_eq!(found.packages[0].source, None);
            assert_eq!(found.packages, one.packages);
        }
        assert!(four.needs_cargo_178() && !three.needs_cargo_178());
        assert_eq!(four.registry_packages(), 1);

        // Version 1 without its `[metadata]` entry has no checksum.
        let bare = read(&lock(None, false).replace("checksum", "unchecked")).unwrap();
        assert_eq!(itoa(&bare).checksum, None);
        let list = allowed(&["index.crates.io", "static.crates.io"]);
        let e = bare
            .check(&repos(DEFAULT_CARGO_REPOSITORY, &[], &list), false)
            .unwrap_err();
        assert_eq!(e.code, ErrorCode::RestoreUnsupportedSource);
        assert!(e.message.contains("itoa 1.0.11"), "{}", e.message);

        let e = read(&lock(Some(5), false)).unwrap_err();
        assert_eq!(e.code, ErrorCode::RestoreLockfileVersion);
        assert!(e.message.contains("version 5"), "{}", e.message);
    }

    fn mixed() -> CargoLock {
        read(&format!(
            "version = 3\n\n\
             [[package]]\nname = \"itoa\"\nversion = \"1.0.11\"\nsource = \"{CRATES_IO_SOURCE}\"\nchecksum = \"{SUM}\"\n\n\
             [[package]]\nname = \"gitdep\"\nversion = \"0.2.0\"\nsource = \"git+https://Git.Example.Test/a/b?rev=x#{COMMIT}\"\n\n\
             [[package]]\nname = \"corpdep\"\nversion = \"1.0.0\"\nsource = \"sparse+https://cargo.example.test/index/\"\nchecksum = \"{SUM}\"\n"
        ))
        .unwrap()
    }

    #[test]
    fn every_missing_host_is_named_at_once() {
        let lock = mixed();
        let corp = [CargoRegistry {
            name: "corp".into(),
            index: "sparse+https://cargo.example.test/index/".into(),
            token: false,
        }];
        let none = allowed(&["pypi.org"]);
        let e = lock
            .check(&repos(DEFAULT_CARGO_REPOSITORY, &corp, &none), false)
            .unwrap_err();
        assert_eq!(e.code, ErrorCode::RestoreRepositoryDenied);
        for host in [
            "index.crates.io",
            "static.crates.io",
            "git.example.test",
            "cargo.example.test",
        ] {
            assert!(e.message.contains(host), "{host}: {}", e.message);
        }
        let all = allowed(&[
            "index.crates.io",
            "STATIC.crates.io",
            "git.example.test",
            "cargo.example.test",
        ]);
        assert_eq!(
            lock.check(&repos(DEFAULT_CARGO_REPOSITORY, &corp, &all), false)
                .unwrap(),
            [
                "cargo.example.test",
                "git.example.test",
                "index.crates.io",
                "static.crates.io"
            ]
        );
        // A mirror's download host is learned when it is fetched from.
        let mirror = allowed(&[
            "mirror.example.test",
            "git.example.test",
            "cargo.example.test",
        ]);
        assert_eq!(
            lock.check(
                &repos("sparse+https://mirror.example.test/index/", &corp, &mirror),
                false
            )
            .unwrap(),
            [
                "cargo.example.test",
                "git.example.test",
                "mirror.example.test"
            ]
        );
        // Path packages need nothing.
        let paths = read(&lock_text_of_paths()).unwrap();
        assert_eq!(
            paths
                .check(&repos(DEFAULT_CARGO_REPOSITORY, &[], &[]), false)
                .unwrap(),
            Vec::<String>::new()
        );
        // A vendored project needs no host.
        assert!(
            lock.check(&repos(DEFAULT_CARGO_REPOSITORY, &corp, &[]), true)
                .unwrap()
                .is_empty()
        );
    }

    fn lock_text_of_paths() -> String {
        "version = 3\n\n[[package]]\nname = \"a\"\nversion = \"0.1.0\"\n".to_owned()
    }

    #[test]
    fn a_source_the_hub_cannot_trust_is_refused_naming_the_package() {
        let check = |source: &str, checksum: bool| {
            let text = format!(
                "version = 3\n\n[[package]]\nname = \"odd\"\nversion = \"9.9.9\"\nsource = \"{source}\"\n{}",
                if checksum {
                    format!("checksum = \"{SUM}\"\n")
                } else {
                    String::new()
                }
            );
            read(&text)
                .unwrap()
                .check(&repos(DEFAULT_CARGO_REPOSITORY, &[], &[]), false)
                .unwrap_err()
        };
        for e in [
            check("registry+https://other.example.test/index", true),
            check("git+https://git.example.test/a/b?branch=main", false),
            check(&format!("git+ssh://git.example.test/a/b#{COMMIT}"), false),
            check("git+https://git.example.test/a/b#abc", false),
            check(CRATES_IO_SOURCE, false),
        ] {
            assert_eq!(e.code, ErrorCode::RestoreUnsupportedSource, "{}", e.message);
            assert!(e.message.contains("odd 9.9.9"), "{}", e.message);
        }
        let e = read("this is = not toml [").unwrap_err();
        assert_eq!(e.code, ErrorCode::PlanLockfileMissing);
        let big = format!("# {}\n", "x".repeat(17 * 1024 * 1024));
        let e = read(&big).unwrap_err();
        assert_eq!(e.code, ErrorCode::PlanLockfileMissing);
        let e = read("[[package]]\nname = \"x\"\n").unwrap_err();
        assert_eq!(e.code, ErrorCode::PlanLockfileMissing);
    }

    #[test]
    fn a_git_source_keeps_its_reference_and_commit() {
        let lock = mixed();
        let git = lock.packages.iter().find(|p| p.name == "gitdep").unwrap();
        assert_eq!(
            git.source,
            Some(LockSource::Git {
                url: "https://Git.Example.Test/a/b".into(),
                host: "git.example.test".into(),
                reference: GitRef::Rev("x".into()),
                commit: COMMIT.into(),
            })
        );
    }

    fn git_lock(source: &str) -> CargoLock {
        read(&format!(
            "version = 3\n\n[[package]]\nname = \"gitdep\"\nversion = \"0.2.0\"\nsource = \"{source}\"\n"
        ))
        .unwrap()
    }

    /// A build's proxy serves port 443 only, so a fetch from another port
    /// could not succeed. All such packages are named at once.
    #[test]
    fn a_git_source_on_another_port_is_refused() {
        let git = allowed(&["git.example.test"]);
        let source = |name: &str, port: &str| {
            format!(
                "[[package]]\nname = \"{name}\"\nversion = \"0.2.0\"\n\
                 source = \"git+https://git.example.test{port}/{name}?rev=x#{COMMIT}\"\n\n"
            )
        };
        let lock = read(&format!(
            "version = 3\n\n{}{}{}",
            source("one", ":8443"),
            source("two", ":80"),
            source("three", "")
        ))
        .unwrap();
        let on = |ports: &'static [u16]| CargoRepositories {
            ports,
            ..repos(DEFAULT_CARGO_REPOSITORY, &[], &git)
        };
        let e = lock.check(&on(&[443]), false).unwrap_err();
        assert_eq!(e.code, ErrorCode::RestoreRepositoryDenied, "{}", e.message);
        for part in [
            "`one 0.2.0` comes from `https://git.example.test:8443/one`",
            "`two 0.2.0` comes from `https://git.example.test:80/two`",
            "a build reaches port 443 only",
            "`[runtime] vendor`",
        ] {
            assert!(e.message.contains(part), "{part}: {}", e.message);
        }
        assert!(!e.message.contains("three"), "{}", e.message);
        // A vendored project fetches nothing.
        assert!(lock.check(&on(&[443]), true).unwrap().is_empty());
        assert_eq!(
            lock.check(&on(&[80, 443, 8443]), false).unwrap(),
            ["git.example.test"]
        );
    }

    #[test]
    fn a_git_host_is_read_as_strictly_as_a_registry_host() {
        let git = allowed(&["allowed.test", "git.example.test"]);
        let check = |source: &str| {
            git_lock(source).check(&repos(DEFAULT_CARGO_REPOSITORY, &[], &git), false)
        };
        // A user name does not move the host.
        let e = check(&format!("git+https://allowed.test:x@evil.test/r#{COMMIT}")).unwrap_err();
        assert_eq!(e.code, ErrorCode::RestoreUnsupportedSource, "{}", e.message);
        let e = check(&format!("git+https://allowed.test@evil.test/r#{COMMIT}")).unwrap_err();
        assert_eq!(e.code, ErrorCode::RestoreUnsupportedSource);
        // A port is digits only, and is not part of the host.
        assert_eq!(
            check(&format!("git+https://git.example.test:443/r#{COMMIT}")).unwrap(),
            ["git.example.test"]
        );
        for bad in [
            "git.example.test:",
            "git.example.test:80a",
            "git.example.test:123456",
        ] {
            let e = check(&format!("git+https://{bad}/r#{COMMIT}")).unwrap_err();
            assert_eq!(e.code, ErrorCode::RestoreUnsupportedSource, "{bad}");
        }
        // The host is lower case.
        assert_eq!(
            check(&format!("git+https://GIT.Example.TEST/r#{COMMIT}")).unwrap(),
            ["git.example.test"]
        );
        // A quote, a space or a control character anywhere is refused.
        for bad in [
            format!("git+https://git.example.test/r\"x#{COMMIT}"),
            format!("git+https://git.example.test/r x#{COMMIT}"),
            format!("git+https://git.example.test/r\nx#{COMMIT}"),
            format!("git+https://git.example.test/r?branch=a\"b#{COMMIT}"),
        ] {
            let lock = git_lock(&bad.replace('\n', "\\n").replace('"', "\\\""));
            let e = lock
                .check(&repos(DEFAULT_CARGO_REPOSITORY, &[], &git), false)
                .unwrap_err();
            assert_eq!(e.code, ErrorCode::RestoreUnsupportedSource, "{bad:?}");
            assert!(!e.message.contains('\n'), "{}", e.message);
        }
    }

    #[test]
    fn a_git_reference_is_percent_decoded() {
        let lock = git_lock(&format!(
            "git+https://git.example.test/a/b?branch=release%2F1.0#{COMMIT}"
        ));
        let Some(LockSource::Git { reference, .. }) = &lock.packages[0].source else {
            panic!("not git");
        };
        assert_eq!(reference, &GitRef::Branch("release/1.0".into()));
        let lock = git_lock(&format!(
            "git+https://git.example.test/a/b?tag=v%31%2e0&x=%zz#{COMMIT}"
        ));
        let Some(LockSource::Git { reference, .. }) = &lock.packages[0].source else {
            panic!("not git");
        };
        assert_eq!(reference, &GitRef::Tag("v1.0".into()));
        assert_eq!(percent_decoded("a%2").as_deref(), Some("a%2"));
        assert_eq!(percent_decoded("%").as_deref(), Some("%"));
        // A decoded quote, newline, backslash, space or a byte that is not
        // UTF-8 makes the source one the Hub does not fetch.
        for bad in ["a%22b", "a%0Ab", "a%5Cb", "a%20b", "a%FFb"] {
            let lock = git_lock(&format!(
                "git+https://git.example.test/a/b?branch={bad}#{COMMIT}"
            ));
            assert!(
                matches!(lock.packages[0].source, Some(LockSource::Other { .. })),
                "{bad}: {:?}",
                lock.packages[0].source
            );
        }
    }

    #[test]
    fn a_version_that_is_not_read_is_said_as_it_is_written() {
        for (written, shown) in [
            ("-1", "-1"),
            ("0", "0"),
            ("5", "5"),
            ("99999999999", "99999999999"),
        ] {
            let e = read(&format!("version = {written}\n")).unwrap_err();
            assert_eq!(e.code, ErrorCode::RestoreLockfileVersion);
            assert!(
                e.message.contains(&format!("version {shown},")),
                "{}",
                e.message
            );
        }
    }

    #[test]
    fn a_lockfile_of_version_two_has_inline_checksums_and_no_version_key() {
        // Cargo wrote version 2 with no `version` key and a `checksum` in
        // each package. It reads as version 1, whose checksums are taken
        // from the package first and from `[metadata]` only when missing.
        let text = format!(
            "# This file is automatically @generated by Cargo.\n# It is not intended for manual editing.\n\
             [[package]]\nname = \"itoa\"\nversion = \"1.0.11\"\nsource = \"{CRATES_IO_SOURCE}\"\nchecksum = \"{SUM}\"\n\n\
             [[package]]\nname = \"rust-std\"\nversion = \"0.1.0\"\ndependencies = [\n \"itoa\",\n]\n"
        );
        let lock = read(&text).unwrap();
        assert_eq!(lock.version, 1);
        assert_eq!(itoa(&lock).checksum.as_deref(), Some(SUM));
        assert_eq!(lock.registry_packages(), 1);
    }

    #[test]
    fn a_registry_source_matches_a_sparse_index_of_the_configuration() {
        let lock = read(&format!(
            "version = 3\n\n[[package]]\nname = \"corpdep\"\nversion = \"1.0.0\"\n\
             source = \"registry+https://cargo.example.test/index\"\nchecksum = \"{SUM}\"\n"
        ))
        .unwrap();
        let corp = [CargoRegistry {
            name: "corp".into(),
            index: "sparse+https://cargo.example.test/index/".into(),
            token: false,
        }];
        let hosts = allowed(&["cargo.example.test"]);
        assert_eq!(
            lock.check(&repos(DEFAULT_CARGO_REPOSITORY, &corp, &hosts), false)
                .unwrap(),
            ["cargo.example.test"]
        );
        let e = lock
            .check(&repos(DEFAULT_CARGO_REPOSITORY, &[], &hosts), false)
            .unwrap_err();
        assert_eq!(e.code, ErrorCode::RestoreUnsupportedSource);
    }
}
