//! A Rust environment: planning (RS3).
//!
//! `rust_cargo` builds a program from `Cargo.lock` with a toolchain the
//! operator lists. This file plans: the lockfile, the toolchain, the
//! selection, the digest of the sources and the key. The build itself is
//! not here yet.

use super::cargo_lock::{self, CargoRegistry, CargoRepositories, GitRef, GitSource, LockSource};
use super::crate_store::{self, CrateStore, Unpacked, Wanted};
use super::toolchain::{self, Toolchain};
use super::two_phase::{self, Kind, Limits, TwoPhase, blocking, last_lines, mib};
#[cfg(test)]
use super::two_phase::{arm_disk_watch, gib, reported_peak};
use super::{
    BuildCache, CacheScope, EnvBuilder, Flag, JobCache, JobTarget, KeyInput, PROCEDURE_VERSION,
    Platform, RustKey, environment_key, hex,
};
use crate::backend::{EnvKind, EnvironmentSpec, Interpreter, LogSink};
use crate::build_proxy::BuildProxy;
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::helper_protocol::{RustCache, RustPhase};
use openseat_types::id::{BuildId, SpaceId};
use openseat_types::plan::{EnvironmentPlan, RUST_LOCKFILE, rust_name_refused};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
#[cfg(test)]
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::time::Instant;

/// What to build from a bundle: one binary of one package, with features
/// and a profile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Selection {
    pub package: Option<String>,
    pub bin: String,
    pub features: Vec<String>,
    pub default_features: bool,
    pub profile: String,
}

impl Selection {
    /// The fields in a fixed order, one per line, with `features` sorted
    /// and without repeats. This text is part of the key.
    pub fn canonical(&self) -> String {
        let mut features = self.features.clone();
        features.sort();
        features.dedup();
        format!(
            "package={}\nbin={}\nfeatures={}\ndefault_features={}\nprofile={}\n",
            self.package.as_deref().unwrap_or(""),
            self.bin,
            features.join(","),
            self.default_features,
            self.profile
        )
    }
}

/// What a Rust environment needs besides the lockfile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RustSpec {
    pub selection: Selection,
    pub toolchain: Toolchain,
    /// The directory of the bundle that holds vendored sources.
    pub vendor: Option<String>,
    pub source_digest: String,
    /// `["crates-io <repositories.cargo>", "<name> <index>"...]` for what
    /// the lockfile uses, sorted.
    pub registries: Vec<String>,
    /// The hosts the fetch phase needs, sorted.
    pub hosts: Vec<String>,
    pub lock_version: u32,
    /// What the plan asked for (`[runtime] rust`), for the log.
    pub asked: Option<String>,
    /// What the build may use of earlier ones: for Rust alone in this release.
    pub cache: Option<BuildCache>,
    /// The digest of the vendored files, for a build with a cache. Cargo takes
    /// a vendored crate for unchanged when only its bytes changed: a `target`
    /// directory is good for the same digest alone (D22).
    pub vendor_digest: Option<String>,
}

/// A file of the bundle that a build copies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceFile {
    pub path: String,
    pub mode: u32,
    pub sha256: String,
    pub size: u64,
}

/// A part of a vendor path: 1 to 255 letters, digits, `.`, `_` and `-`, not
/// starting with `-`, and not `.` or `..`.
fn vendor_name_ok(name: &str) -> bool {
    (1..=255).contains(&name.len())
        && !name.starts_with('-')
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn invalid(why: String) -> Error {
    Error::new(ErrorCode::PlanInvalidProjectFile, why)
}

/// The directories of a bundle that a build does not copy.
#[derive(Clone, Copy, Debug)]
pub struct LeftOut {
    /// Whose build it is, for a message: `a Rust build`.
    pub build: &'static str,
    /// Left out at the root of the bundle.
    pub at_root: &'static [&'static str],
    /// Left out wherever they are.
    pub anywhere: &'static [&'static str],
}

/// What a Rust build leaves out: its target directory, and the configuration
/// Cargo would read.
pub const RUST_LEFT_OUT: LeftOut = LeftOut {
    build: "a Rust build",
    at_root: &["target"],
    anywhere: &[".cargo"],
};

/// The regular files a build copies, sorted by path. Left out: `openseat.toml`
/// at the root, and the directories of `left_out`. A link or a special file is
/// refused, naming its path.
pub fn walk_source(bundle: &Path, left_out: &LeftOut) -> Result<Vec<SourceFile>> {
    let mut files = Vec::new();
    walk(bundle, "", left_out, &mut files)?;
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(files)
}

fn walk(dir: &Path, prefix: &str, left_out: &LeftOut, out: &mut Vec<SourceFile>) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let unreadable = |path: &str, e: std::io::Error| {
        invalid(format!("the bundle's `{path}` cannot be read: {e}"))
    };
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .map_err(|e| unreadable(prefix, e))?
        .collect::<std::io::Result<_>>()
        .map_err(|e| unreadable(prefix, e))?;
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        let relative = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        let meta = std::fs::symlink_metadata(entry.path()).map_err(|e| unreadable(&relative, e))?;
        let at_root = prefix.is_empty();
        let anywhere = left_out.anywhere.contains(&name.as_str());
        if meta.is_dir() {
            if anywhere || (at_root && left_out.at_root.contains(&name.as_str())) {
                continue;
            }
            walk(&entry.path(), &relative, left_out, out)?;
        } else if meta.is_file() {
            if at_root && name == "openseat.toml" {
                continue;
            }
            let mut file =
                std::fs::File::open(entry.path()).map_err(|e| unreadable(&relative, e))?;
            let mut hasher = Sha256::new();
            std::io::copy(&mut file, &mut hasher).map_err(|e| unreadable(&relative, e))?;
            out.push(SourceFile {
                mode: if meta.mode() & 0o111 != 0 {
                    0o755
                } else {
                    0o644
                },
                sha256: hex(&hasher.finalize()),
                size: meta.len(),
                path: relative,
            });
        } else if !anywhere {
            return Err(invalid(format!(
                "the bundle holds `{relative}`, which is not a regular file or a directory; {} copies files and directories only: replace it with the file itself, or leave it out with `.openseatignore`",
                left_out.build
            )));
        }
    }
    Ok(())
}

/// SHA-256 over the path, the mode (octal) and the digest of each file,
/// each framed with its name and length as `environment_key` frames its
/// parts.
pub fn source_digest(files: &[SourceFile]) -> String {
    let mut hasher = Sha256::new();
    let mut part = |name: &str, value: &str| {
        hasher.update(name.as_bytes());
        hasher.update([0]);
        hasher.update((value.len() as u64).to_be_bytes());
        hasher.update(value.as_bytes());
    };
    part("openseat-rust-source", "1");
    part("files", &files.len().to_string());
    for file in files {
        part("path", &file.path);
        part("mode", &format!("{:o}", file.mode));
        part("sha256", &file.sha256);
    }
    hex(&hasher.finalize())
}

/// The directory of `target/` a profile builds into.
pub fn target_dir_name(profile: &str) -> &str {
    if profile == "dev" { "debug" } else { profile }
}

/// `1.77.0` or `1.99.0-nightly` to `(1, 77)`.
fn major_minor(release: &str) -> Option<(u64, u64)> {
    let mut parts = release.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor: String = parts
        .next()?
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    Some((major, minor.parse().ok()?))
}

impl EnvBuilder {
    /// The toolchain at `cargo`, probed once per path.
    fn probed_toolchain(&self, listed: &Interpreter) -> Result<Toolchain> {
        if let Some(found) = self
            .toolchains
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&listed.path)
        {
            return Ok(found.clone());
        }
        if self.toolchains_given {
            return Err(Error::new(
                ErrorCode::RestoreInterpreterUnavailable,
                format!(
                    "the Rust toolchain `{}` is not one of the image's",
                    listed.version
                ),
            ));
        }
        let mut found = toolchain::probe(&listed.path).map_err(|why| {
            Error::new(
                ErrorCode::RestoreInterpreterUnavailable,
                format!(
                    "the Rust toolchain `{}` cannot be used: {why}. The operator corrects `[[interpreters.rust]]`; `openseat-hub check` says more",
                    listed.version
                ),
            )
        })?;
        found.listed = listed.version.clone();
        self.toolchains
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(listed.path.clone(), found.clone());
        Ok(found)
    }

    /// Plans a `rust_cargo` environment: checks the selection and the
    /// lockfile, chooses the toolchain, reads the sources and computes the
    /// key. The environment is private to the space.
    pub(super) fn plan_rust(
        &self,
        plan: &EnvironmentPlan,
        bundle_dir: &Path,
        space_id: SpaceId,
        image: Option<&str>,
        cache: Option<BuildCache>,
    ) -> Result<EnvironmentSpec> {
        let EnvironmentPlan::RustCargo {
            lockfile: lockfile_name,
            package,
            bin,
            features,
            default_features,
            profile,
            rust,
            vendor,
        } = plan
        else {
            return Err(Error::new(ErrorCode::PlanScriptError, "not a Rust plan"));
        };
        if lockfile_name != RUST_LOCKFILE {
            return Err(Error::new(
                ErrorCode::PlanLockfileMissing,
                format!(
                    "`{lockfile_name}` is not the lockfile of a Rust project; it is `{RUST_LOCKFILE}` at the root of the bundle"
                ),
            ));
        }
        let checks = package
            .iter()
            .map(|p| ("package", p.as_str()))
            .chain([("bin", bin.as_str()), ("profile", profile.as_str())])
            .chain(features.iter().map(|f| ("features", f.as_str())));
        for (what, text) in checks {
            if let Some(why) = rust_name_refused(what, text) {
                return Err(invalid(why));
            }
        }
        if let Some(vendor) = vendor {
            let refused = |why: &str| {
                invalid(format!(
                    "the vendor directory `{}` {why}; name a directory relative to the bundle's root, without `..` or links",
                    vendor.escape_debug()
                ))
            };
            let relative = Path::new(vendor);
            let mut names = Vec::new();
            for component in relative.components() {
                let Component::Normal(name) = component else {
                    return Err(refused("is not a plain relative path"));
                };
                let Some(name) = name.to_str().filter(|n| vendor_name_ok(n)) else {
                    return Err(refused(
                        "has a part that is not made of letters, digits, `.`, `_` and `-`",
                    ));
                };
                names.push(name);
            }
            if names.is_empty() {
                return Err(refused("is empty"));
            }
            if names[0] == "target" || names.contains(&".cargo") {
                return Err(refused(
                    "is in a place a build does not copy (`target` or `.cargo`)",
                ));
            }
            let mut walked = bundle_dir.to_path_buf();
            for name in &names {
                walked.push(name);
                let is_dir = std::fs::symlink_metadata(&walked)
                    .map(|m| m.is_dir())
                    .unwrap_or(false);
                if !is_dir {
                    return Err(refused("is not a plain directory of the bundle"));
                }
            }
        }

        let lockfile = super::lockfile_in_bundle(bundle_dir, RUST_LOCKFILE)?;
        let text = super::read_lockfile(&lockfile)?;
        let lock = cargo_lock::read(&text)?;
        let repos = CargoRepositories {
            cargo: &self.settings.cargo_repository,
            registries: &self.settings.cargo_registries,
            allowed_hosts: &self.settings.allowed_hosts,
            ports: &self.settings.proxy_ports,
        };
        let hosts = lock.check(&repos, vendor.is_some())?;
        if vendor.is_none() && !self.secrets_kept {
            refuse_private_registry(
                &lock,
                &self.settings.cargo_registries,
                &self.settings.backend,
            )?;
        }

        let listed = super::interpreters::match_toolchain(rust.as_deref(), &self.settings.rust)
            .map_err(|e| match image {
                // The host's toolchains are not meant.
                Some(_) => Error {
                    message: e.message.replace(
                        "add it to `interpreters` in the server configuration",
                        "add it to the image, and to `rust` of its `[[images]]` entry",
                    ),
                    ..e
                },
                None => e,
            })?;
        let toolchain = self.probed_toolchain(&listed)?;
        if lock.needs_cargo_178() && major_minor(&toolchain.release).is_some_and(|v| v < (1, 78)) {
            return Err(Error::new(
                ErrorCode::RestoreLockfileVersion,
                format!(
                    "`Cargo.lock` has version 4, which needs Rust 1.78 or later, and the chosen toolchain is {}. Name a toolchain of 1.78 or later in `[runtime] rust`",
                    toolchain.release
                ),
            ));
        }

        let files = walk_source(bundle_dir, &RUST_LEFT_OUT)?;
        let source = source_digest(&files);
        let vendor_digest = match (&cache, vendor) {
            (Some(_), Some(vendor)) => {
                let vendored: Vec<SourceFile> = files
                    .iter()
                    .filter(|file| Path::new(&file.path).starts_with(vendor))
                    .cloned()
                    .collect();
                Some(source_digest(&vendored))
            }
            _ => None,
        };
        let selection = Selection {
            package: package.clone(),
            bin: bin.clone(),
            features: features.clone(),
            default_features: *default_features,
            profile: profile.clone(),
        };
        let mut registries: Vec<String> = Vec::new();
        if lock
            .packages
            .iter()
            .any(|p| matches!(p.source, Some(LockSource::CratesIo)))
        {
            registries.push(format!("crates-io {}", self.settings.cargo_repository));
        }
        // A registry of the lockfile is part of the key by its name and index.
        registries.extend(
            lock.used_registries(&self.settings.cargo_registries)
                .iter()
                .map(|r| format!("{} {}", r.name, r.index)),
        );
        registries.sort();

        let canonical = selection.canonical();
        let libc = self.platform.libc.as_ref().map_or_else(
            || "none".to_owned(),
            |l| format!("{} {}", l.name, l.version),
        );
        let key = environment_key(&KeyInput {
            kind: EnvKind::RustCargo,
            procedure_version: PROCEDURE_VERSION,
            lockfile_sha256: &hex(&Sha256::digest(text.as_bytes())),
            interpreter_version: &listed.version,
            interpreter_path: &listed.path.to_string_lossy(),
            platform: &self.platform,
            backend: &self.settings.backend,
            cache: &cache
                .as_ref()
                .map_or_else(CacheScope::none, |cache| cache.scope.clone()),
            repositories: &registries,
            tool_version: &toolchain.verbose,
            private_space_id: Some(space_id),
            image,
            rust: Some(RustKey {
                libc: &libc,
                source: &source,
                selection: &canonical,
                vendor: vendor.as_deref().unwrap_or(""),
                registries: &registries,
            }),
            elixir: None,
        });
        Ok(EnvironmentSpec {
            key,
            kind: EnvKind::RustCargo,
            lockfile,
            interpreter: listed,
            build_id: BuildId::new(),
            space_id,
            private_space_id: Some(space_id),
            steps: Vec::new(),
            bundle: Some(bundle_dir.to_path_buf()),
            image: image.map(str::to_owned),
            before_replacing: None,
            taking_up: None,
            rust: Some(RustSpec {
                selection,
                toolchain,
                vendor: vendor.clone(),
                source_digest: source,
                registries,
                hosts,
                lock_version: lock.version,
                asked: rust.clone(),
                cache,
                vendor_digest,
            }),
            prebuilt: None,
            elixir: None,
        })
    }
}

/// How many digits at the start of a slot's name are its generation.
const GENERATION_DIGITS: usize = 16;

/// The name of the kept `target` directory that a build may use, in the
/// directory of its space: the generation, so that one that no build asks for
/// any more can be told ([`slot_generation`]), and the beginning of a SHA-256 over everything that makes what an earlier
/// build compiled wrong or not its to have. Each part is framed with its name
/// and length. The package and the binary are not in it: they share what they
/// need. `vendor_digest` is that of [`RustSpec`] (D22).
pub fn target_slot(
    cache: &CacheScope,
    toolchain: &Toolchain,
    selection: &Selection,
    platform: &Platform,
    vendor_digest: Option<&str>,
) -> String {
    let mut hasher = Sha256::new();
    let mut part = |name: &str, value: &str| {
        hasher.update(name.as_bytes());
        hasher.update([0]);
        hasher.update((value.len() as u64).to_be_bytes());
        hasher.update(value.as_bytes());
    };
    part("openseat-rust-target", "1");
    part("cache.strategy", &cache.strategy);
    part("cache.scope", &cache.scope);
    part("cache.generation", &cache.generation.to_string());
    part("toolchain.verbose", &toolchain.verbose);
    part("toolchain.cargo", &toolchain.cargo.to_string_lossy());
    part("platform.os", &platform.os);
    part("platform.os_version", &platform.os_version);
    part("platform.arch", &platform.arch);
    if let Some(libc) = &platform.libc {
        part("platform.libc", &libc.name);
        part("platform.libc_version", &libc.version);
    }
    part("profile", &selection.profile);
    let features: BTreeSet<&String> = selection.features.iter().collect();
    for feature in features {
        part("feature", feature);
    }
    part("default_features", &selection.default_features.to_string());
    if let Some(digest) = vendor_digest {
        part("vendor", digest);
    }
    let digest = hex(&hasher.finalize());
    format!(
        "{:016x}{}",
        cache.generation,
        &digest[..digest.len() - GENERATION_DIGITS]
    )
}

/// The generation of a slot that [`target_slot`] named. `None` for another name.
pub fn slot_generation(slot: &str) -> Option<u64> {
    if !openseat_types::helper_protocol::is_target_slot(slot) {
        return None;
    }
    u64::from_str_radix(slot.get(..GENERATION_DIGITS)?, 16).ok()
}

/// What a build of a Rust environment says until the build exists.
pub(crate) fn not_built_yet() -> Error {
    Error::new(
        ErrorCode::PlanToolUnavailable,
        "this release does not build Rust environments yet",
    )
}

// ----- The build (RS4b) -----

/// The directories of a build's scratch: the copy of the source, Cargo's
/// home and the target directory, with the `home` and `tmp` of every build.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Scratch {
    pub root: PathBuf,
    pub project: PathBuf,
    pub cargo_home: PathBuf,
    pub target: PathBuf,
}

impl Scratch {
    pub fn of(build_dir: &Path) -> Scratch {
        Scratch {
            root: build_dir.to_path_buf(),
            project: build_dir.join("project"),
            cargo_home: build_dir.join("cargo-home"),
            target: build_dir.join("target"),
        }
    }

    fn home(&self) -> PathBuf {
        self.root.join("home")
    }

    fn tmp(&self) -> PathBuf {
        self.root.join("tmp")
    }
}

/// Copies exactly `files` from `bundle` into `into`, with their modes, and
/// returns the digest of what it copied. Each file is opened without
/// following a link, and its content must be what was planned: a file that
/// has changed since is `request.invalid`.
pub fn copy_source(bundle: &Path, files: &[SourceFile], into: &Path) -> Result<String> {
    use std::io::{Read, Write};
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let changed = || {
        Error::new(
            ErrorCode::RequestInvalid,
            "the bundle changed after it was planned; deploy again",
        )
    };
    let io = |what: &str, e: std::io::Error| super::io_error(what, &e);
    let flags = (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32;
    let mut copied = Vec::with_capacity(files.len());
    for file in files {
        let from = bundle.join(&file.path);
        let to = into.join(&file.path);
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| io("cannot make a directory of the copy", e))?;
        }
        let mut source = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(flags)
            .open(&from)
            .map_err(|_| changed())?;
        let meta = source.metadata().map_err(|_| changed())?;
        if !meta.is_file() {
            return Err(changed());
        }
        let mut target = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(file.mode)
            .open(&to)
            .map_err(|e| io("cannot write the copy", e))?;
        let mut hasher = Sha256::new();
        let mut size = 0u64;
        let mut buffer = vec![0u8; 64 * 1024];
        loop {
            let n = source.read(&mut buffer).map_err(|_| changed())?;
            if n == 0 {
                break;
            }
            hasher.update(&buffer[..n]);
            target
                .write_all(&buffer[..n])
                .map_err(|e| io("cannot write the copy", e))?;
            size += n as u64;
        }
        // The mode is set, not left to the umask.
        target
            .set_permissions(std::fs::Permissions::from_mode(file.mode))
            .map_err(|e| io("cannot set the mode of the copy", e))?;
        let sha256 = hex(&hasher.finalize());
        if sha256 != file.sha256 || size != file.size {
            return Err(changed());
        }
        copied.push(SourceFile {
            path: file.path.clone(),
            mode: file.mode,
            sha256,
            size,
        });
    }
    Ok(source_digest(&copied))
}

/// The name of the source of vendored crates.
const VENDORED: &str = "vendored";

/// What the Hub writes into `cargo-home/config.toml`.
#[derive(Clone, Debug, Default)]
pub struct CargoConfig<'a> {
    /// `repositories.cargo`.
    pub cargo_repository: &'a str,
    /// The program a registry's token is asked of: the shim. `None` is
    /// where the packages put it; only a test of the whole flow names
    /// another.
    pub shim: Option<&'a str>,
    /// The loopback port of the build's proxy, for the fetch phase.
    pub proxy_port: Option<u16>,
    /// A file of certificates the proxy's peers are checked against.
    pub cainfo: Option<&'a str>,
    /// The absolute path of the vendored sources.
    pub vendor: Option<&'a str>,
    /// `[net] offline = true`, for the compile phase.
    pub offline: bool,
    /// The git sources of the lockfile. With `vendor` each is replaced by
    /// the vendored sources.
    pub git_sources: &'a [GitSource],
    /// The listed registries the lockfile uses. Each is named in
    /// `[registries]`; with `vendor` its source is replaced as well.
    pub registries: &'a [CargoRegistry],
}

/// Refuses a lockfile that uses a registry with a token, for a backend
/// of `kind` that cannot keep the token from the build's code, or cannot give
/// it to the build at all.
fn refuse_private_registry(
    lock: &cargo_lock::CargoLock,
    listed: &[CargoRegistry],
    kind: &str,
) -> Result<()> {
    let why = match kind {
        "podman" => "has no way to give one to a build",
        _ => "cannot keep it from the build's code",
    };
    match lock.used_registries(listed).iter().find(|r| r.token) {
        Some(registry) => Err(Error::new(
            ErrorCode::RestorePrivateRegistryUnsupported,
            format!(
                "the registry `{}` needs a token, and a `{kind}` backend {why}; deploy on a `systemd` backend, or vendor the dependencies",
                registry.name
            ),
        )),
        None => Ok(()),
    }
}

/// The text of `cargo-home/config.toml`. Cargo reads no other
/// configuration: the bundle's `.cargo` is not copied.
pub fn cargo_config(c: &CargoConfig<'_>) -> String {
    use toml::Value;
    fn table<const N: usize>(pairs: [(&str, Value); N]) -> toml::Table {
        pairs
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value))
            .collect()
    }
    let text = |t: &str| Value::String(t.to_owned());
    let mut root = toml::Table::new();
    let mut source = toml::Table::new();
    let replacing = |name: &str| table([("replace-with", text(name))]);
    if let Some(vendor) = c.vendor {
        source.insert("crates-io".into(), Value::Table(replacing(VENDORED)));
        source.insert(
            VENDORED.into(),
            Value::Table(table([("directory", text(vendor))])),
        );
        for git in c.git_sources {
            let (key, value) = match &git.reference {
                GitRef::Branch(v) => (Some("branch"), v),
                GitRef::Tag(v) => (Some("tag"), v),
                GitRef::Rev(v) => (Some("rev"), v),
                GitRef::Default => (None, &git.url),
            };
            // The table's name is the source as Cargo names it, and it is
            // written by the serializer, so no string ends its key.
            let name = match key {
                Some(key) => format!("{}?{key}={value}", git.url),
                None => git.url.clone(),
            };
            let mut entry = table([("git", text(&git.url))]);
            if let Some(key) = key {
                entry.insert(key.into(), text(value));
            }
            entry.insert("replace-with".into(), text(VENDORED));
            source.insert(name, Value::Table(entry));
        }
        for registry in c.registries {
            source.insert(
                format!("{}-hub", registry.name),
                Value::Table(table([
                    ("registry", text(&registry.index)),
                    ("replace-with", text(VENDORED)),
                ])),
            );
        }
    } else if c.cargo_repository != openseat_types::config::DEFAULT_CARGO_REPOSITORY {
        source.insert("crates-io".into(), Value::Table(replacing("hub")));
        source.insert(
            "hub".into(),
            Value::Table(table([("registry", text(c.cargo_repository))])),
        );
    }
    if !c.registries.is_empty() {
        let mut registries = toml::Table::new();
        for registry in c.registries {
            let mut entry = table([("index", text(&registry.index))]);
            // The token is the helper's, given to the fetch step alone; the
            // provider is the shim, which prints it for Cargo. With vendored
            // sources nothing is fetched and no token is asked for.
            if registry.token && c.vendor.is_none() {
                entry.insert(
                    "credential-provider".into(),
                    Value::Array(
                        [
                            "cargo:token-from-stdout",
                            c.shim.unwrap_or(openseat_types::podman::SHIM_PATH),
                            "cargo-credential",
                            registry.name.as_str(),
                        ]
                        .map(text)
                        .to_vec(),
                    ),
                );
            }
            registries.insert(registry.name.clone(), Value::Table(entry));
        }
        root.insert("registries".into(), Value::Table(registries));
    }
    if !source.is_empty() {
        root.insert("source".into(), Value::Table(source));
    }
    let mut http = toml::Table::new();
    if let Some(port) = c.proxy_port {
        http.insert("proxy".into(), text(&format!("http://127.0.0.1:{port}")));
    }
    if let Some(cainfo) = c.cainfo {
        http.insert("cainfo".into(), text(cainfo));
    }
    if !http.is_empty() {
        root.insert("http".into(), Value::Table(http));
    }
    let mut net = table([("git-fetch-with-cli", Value::Boolean(false))]);
    if c.offline {
        net.insert("offline".into(), Value::Boolean(true));
    }
    root.insert("net".into(), Value::Table(net));
    root.insert(
        "term".into(),
        Value::Table(table([("color", text("never"))])),
    );
    toml::to_string(&root).unwrap_or_default()
}

/// The name of the file beside the unpacked crates that Cargo is given with
/// `--config`, and of the directory of each registry's crates.
const CRATES_CONFIG: &str = "config.toml";
const CRATES_BY_REGISTRY: &str = "registry";

/// The text of the configuration that replaces each registry with the
/// directory of its crates (RS-45). `store` has the name and the directory of
/// each; `registries` are the listed ones that the lockfile uses.
///
/// It is a file of its own, which Cargo is given with `--config` and prefers
/// to the one in its home: in a sandbox that one is no longer the Hub's to
/// write when the crates are there. An empty file changes nothing.
pub fn crates_config(store: &[(String, PathBuf)], registries: &[CargoRegistry]) -> String {
    use toml::{Table, Value};
    let text = |t: &str| Value::String(t.to_owned());
    let mut source = Table::new();
    for (name, dir) in store {
        let crates = format!("{name}-store");
        let mut replaced = Table::new();
        let key = match registries.iter().find(|r| r.name == *name) {
            // As a vendored registry is named: by the lockfile's own text.
            Some(registry) => {
                replaced.insert("registry".into(), text(&registry.index));
                format!("{name}-hub")
            }
            None => name.clone(),
        };
        replaced.insert("replace-with".into(), text(&crates));
        source.insert(key, Value::Table(replaced));
        let mut directory = Table::new();
        directory.insert("directory".into(), text(&dir.to_string_lossy()));
        source.insert(crates, Value::Table(directory));
    }
    if source.is_empty() {
        return String::new();
    }
    let mut root = Table::new();
    root.insert("source".into(), Value::Table(source));
    toml::to_string(&root).unwrap_or_default()
}

/// The names of the proxy variables a build has, and the compile phase has
/// not.
const PROXY_VARIABLES: [&str; 8] = [
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "ALL_PROXY",
    "all_proxy",
    "NO_PROXY",
    "no_proxy",
];

/// Whether an operator's variable may reach a Rust build: nothing that
/// changes where Cargo or the compiler look, or what they run.
fn extra_env_allowed(name: &str) -> bool {
    !(name.starts_with("CARGO_")
        || name.starts_with("__CARGO_")
        || name.starts_with("RUSTC")
        || name.starts_with("RUSTDOC")
        || name.starts_with("RUSTUP")
        || name == "RUSTFLAGS"
        || name == "CARGO"
        || name.starts_with("LD_"))
}

fn rust_env(
    spec: &EnvironmentSpec,
    dirs: &Scratch,
    proxy_port: u16,
    settings: &super::BuildSettings,
) -> BTreeMap<String, String> {
    let mut env = super::base_env(settings, &dirs.root, proxy_port);
    env.retain(|name, _| {
        extra_env_allowed(name) || PROXY_VARIABLES.contains(&name.as_str()) || is_base(name)
    });
    let path = |p: &Path| p.to_string_lossy().into_owned();
    env.insert("all_proxy".into(), format!("http://127.0.0.1:{proxy_port}"));
    if let Some(rust) = &spec.rust {
        let bin = rust.toolchain.cargo.parent().unwrap_or(Path::new("/"));
        env.insert("PATH".into(), format!("{}:/usr/bin:/bin", bin.display()));
        env.insert("RUSTC".into(), path(&rust.toolchain.rustc));
    }
    env.insert("CARGO_HOME".into(), path(&dirs.cargo_home));
    env.insert("CARGO_TARGET_DIR".into(), path(&dirs.target));
    env
}

fn is_base(name: &str) -> bool {
    matches!(name, "HOME" | "TMPDIR" | "PATH" | "LANG")
}

#[allow(clippy::too_many_arguments)]
fn job_of(
    spec: &EnvironmentSpec,
    rust: &RustSpec,
    dirs: &Scratch,
    log: &Path,
    proxy_port: u16,
    settings: &super::BuildSettings,
    phase: openseat_types::helper_protocol::RustPhase,
    args: Vec<String>,
    env: BTreeMap<String, String>,
) -> super::BuildJob {
    super::BuildJob {
        build_id: spec.build_id,
        kind: EnvKind::RustCargo,
        environment_key: spec.key.clone(),
        interpreter: rust.toolchain.cargo.clone(),
        proxy_port,
        steps: vec![super::BuildStep {
            program: rust.toolchain.cargo.clone(),
            args,
        }],
        env,
        workdir: dirs.project.clone(),
        log: log.to_path_buf(),
        timeout: settings.rust_limits.timeout,
        extra: Vec::new(),
        bundle: None,
        disk_limit: None,
        watch: None,
        cache: None,
        rust: Some(rust_start(rust, phase)),
        elixir: None,
    }
}

/// What the helper needs to build `rust` in `phase`.
fn rust_start(
    rust: &RustSpec,
    phase: openseat_types::helper_protocol::RustPhase,
) -> openseat_types::helper_protocol::RustStart {
    let selection = &rust.selection;
    let mut features = selection.features.clone();
    features.sort();
    features.dedup();
    openseat_types::helper_protocol::RustStart {
        phase,
        toolchain_dir: rust.toolchain.root.clone(),
        host: rust.toolchain.host.clone(),
        package: selection.package.clone(),
        bin: selection.bin.clone(),
        features,
        default_features: selection.default_features,
        profile: selection.profile.clone(),
        registry_credentials: Vec::new(),
        cache: None,
    }
}

/// The fetch phase: `cargo fetch --locked` for the host's target, through
/// the build's proxy.
pub fn fetch_job(
    spec: &EnvironmentSpec,
    dirs: &Scratch,
    proxy_port: u16,
    settings: &super::BuildSettings,
    log: &Path,
) -> Option<super::BuildJob> {
    let rust = spec.rust.as_ref()?;
    let args = [
        "fetch",
        "--locked",
        "--target",
        rust.toolchain.host.as_str(),
    ]
    .map(str::to_owned)
    .to_vec();
    let env = rust_env(spec, dirs, proxy_port, settings);
    Some(job_of(
        spec,
        rust,
        dirs,
        log,
        proxy_port,
        settings,
        RustPhase::Fetch,
        args,
        env,
    ))
}

/// The compile phase: `cargo build --frozen`, with no proxy variable at all.
pub fn compile_job(
    spec: &EnvironmentSpec,
    dirs: &Scratch,
    settings: &super::BuildSettings,
    log: &Path,
    jobs: usize,
) -> Option<super::BuildJob> {
    let rust = spec.rust.as_ref()?;
    let selection = &rust.selection;
    let mut args: Vec<String> = ["build", "--frozen", "--profile", &selection.profile]
        .map(str::to_owned)
        .to_vec();
    if let Some(package) = &selection.package {
        args.extend(["-p".to_owned(), package.clone()]);
    }
    args.extend(["--bin".to_owned(), selection.bin.clone()]);
    let mut features = selection.features.clone();
    features.sort();
    features.dedup();
    if !features.is_empty() {
        args.extend(["--features".to_owned(), features.join(",")]);
    }
    if !selection.default_features {
        args.push("--no-default-features".to_owned());
    }
    args.extend(["--jobs".to_owned(), jobs.max(1).to_string()]);
    let mut env = rust_env(spec, dirs, 0, settings);
    for name in PROXY_VARIABLES {
        env.remove(name);
    }
    Some(job_of(
        spec,
        rust,
        dirs,
        log,
        0,
        settings,
        RustPhase::Compile,
        args,
        env,
    ))
}

/// The job of a build with a cache. With unpacked crates Cargo is given their
/// configuration, where the build sees it, and the fetch is of the whole
/// lockfile: Cargo asks a directory of crates for those of other platforms
/// too, so that the store is of use only when it has them.
fn with_cache(mut job: super::BuildJob, cache: &JobCache, seen: &Path) -> super::BuildJob {
    if cache.crates.is_some() {
        let config = seen.join(CRATES_CONFIG).to_string_lossy().into_owned();
        for step in &mut job.steps {
            if let Some(at) = step.args.iter().position(|arg| arg == "--target") {
                step.args.drain(at..at + 2);
            }
            step.args.extend(["--config".to_owned(), config.clone()]);
        }
    }
    if let Some(start) = job.rust.as_mut() {
        start.cache = Some(match cache.crates {
            Some(_) => RustCache::ScratchAndCrates,
            None => RustCache::Scratch,
        });
    }
    job.cache = Some(cache.clone());
    job
}

/// The error of a failed phase. `step` 0 is the fetch and 1 the compile.
pub(crate) fn rust_failure(
    step: usize,
    code: Option<i32>,
    tail: &str,
    proxy: &super::ProxyReport,
) -> Error {
    if tail.contains("--locked was passed") || tail.contains("needs to be updated but") {
        return Error::new(
            ErrorCode::RestoreLockfileOutdated,
            "`Cargo.lock` does not match `Cargo.toml`, and a Rust build never changes it. Run `cargo update -w` locally, commit the new `Cargo.lock` and deploy again",
        );
    }
    if step != 0 {
        // The compile has no proxy, and in a sandbox no network: whatever it
        // says about one is a build script that tried to download.
        return Error::new(
            ErrorCode::RestorePackageBuildFailed,
            format!(
                "the compile of the Rust build failed. A build script must not download during the compile, and a `systemd` backend closes the network to it; vendor what it needs. Cargo's message:\n{}",
                last_lines(tail)
            ),
        );
    }
    if let Some(error) = two_phase::denied(proxy) {
        return error;
    }
    let mut error = super::classify_failure(step, code, tail, proxy);
    if error.code == ErrorCode::RestorePackageBuildFailed {
        error.message = format!(
            "the fetch of the Rust build failed. Cargo's message:\n{}",
            last_lines(tail)
        );
    }
    error
}

/// Writes `cargo-home/config.toml` anew: to a file beside it, then renamed
/// over the old one, so that Cargo never reads half of it.
fn rewrite_config(cargo_home: &Path, text: &str) -> std::io::Result<()> {
    let temporary = cargo_home.join("config.toml.new");
    std::fs::write(&temporary, text)?;
    std::fs::rename(&temporary, cargo_home.join("config.toml")).inspect_err(|_| {
        let _ = std::fs::remove_file(&temporary);
    })
}

/// The first Cargo configuration file in `dir` or a directory above it.
fn cargo_config_above(dir: &Path) -> Option<PathBuf> {
    dir.ancestors().find_map(|above| {
        ["config.toml", "config"].iter().find_map(|name| {
            let file = above.join(".cargo").join(name);
            std::fs::symlink_metadata(&file).ok().map(|_| file)
        })
    })
}

/// Whether the bundle holds a `.cargo` directory anywhere below it (not
/// below a root `target`).
fn has_dot_cargo(dir: &Path, at_root: bool) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let name = entry.file_name();
        let Ok(kind) = entry.file_type() else {
            return false;
        };
        if !kind.is_dir() {
            return false;
        }
        name == ".cargo" || (!(at_root && name == "target") && has_dot_cargo(&entry.path(), false))
    })
}

/// Whether `rust-toolchain.toml` or `rust-toolchain` of the bundle asks for
/// components, targets or a profile, which a build does not use.
fn toolchain_file_asks_for_more(bundle: &Path) -> bool {
    ["rust-toolchain.toml", "rust-toolchain"]
        .iter()
        .any(|name| {
            let Ok(meta) = std::fs::symlink_metadata(bundle.join(name)) else {
                return false;
            };
            if !meta.is_file() || meta.len() > 64 * 1024 {
                return false;
            }
            let Ok(text) = std::fs::read_to_string(bundle.join(name)) else {
                return false;
            };
            let Ok(table) = text.parse::<toml::Table>() else {
                return false;
            };
            table
                .get("toolchain")
                .and_then(toml::Value::as_table)
                .is_some_and(|t| {
                    ["components", "targets", "profile"]
                        .iter()
                        .any(|k| t.contains_key(*k))
                })
        })
}

/// The figures the helper's watch writes into the unit's output, as the
/// Hub reads them from the log: the last such line counts.
///
/// They are for the log a person reads and nothing else. The build's own
/// output shares the file, so a line forged there can change a figure of the
/// log; nothing may decide on them (no limit, no key, no error).
fn reported_fetch(log: &str) -> Option<(u64, u64)> {
    log.lines().rev().find_map(|line| {
        let rest = line.strip_prefix("openseat: fetched ")?;
        let (crates, rest) = rest.split_once(" crates, ")?;
        let bytes = rest.strip_suffix(" bytes")?;
        Some((crates.parse().ok()?, bytes.parse().ok()?))
    })
}

/// The crates and the bytes of `cargo-home/registry/cache`.
fn fetched(cargo_home: &Path) -> (u64, u64) {
    let (mut crates, mut bytes) = (0, 0);
    let Ok(registries) = std::fs::read_dir(cargo_home.join("registry/cache")) else {
        return (0, 0);
    };
    for registry in registries.flatten() {
        let Ok(files) = std::fs::read_dir(registry.path()) else {
            continue;
        };
        for file in files.flatten() {
            if let Ok(meta) = file.metadata()
                && meta.is_file()
            {
                crates += 1;
                bytes += meta.len();
            }
        }
    }
    (crates, bytes)
}

/// What the messages say of a Rust build.
const RUST: Kind = Kind {
    name: "Rust",
    keys: "builds.rust",
    less_memory: "Use fewer codegen-units or no lto in the release profile",
    less_disk: "Remove large build dependencies",
    peak_of_each: false,
};

/// The error of a build that was stopped for time, memory or disk. Each
/// says which key of `[builds.rust]` to change.
fn stop_error(outcome: &super::BuildOutcome, limits: &super::RustLimits) -> Error {
    RUST.stopped(
        outcome,
        Limits {
            timeout: limits.timeout,
            memory: limits.memory,
            disk: limits.disk,
        },
    )
}

/// The cause ([`Error::cause`]) of a failed build that had begun with the
/// `target` directory of an earlier one.
pub const KEPT_TARGET: &str = "kept_target";

/// Builds a Rust environment on a runner. A build that failed, and that would
/// perhaps have succeeded without its cache, is made once more without it, in
/// what is left of its time.
#[allow(clippy::too_many_arguments)]
pub(super) async fn build(
    builder: &EnvBuilder,
    spec: &EnvironmentSpec,
    env_dir: &Path,
    build_dir: &Path,
    log_path: &Path,
    sink: &LogSink,
    runner: &impl super::BuildRunner,
    lease: &super::Lease,
) -> Result<()> {
    let taken = Flag::default();
    // Said to the deployer, which tells the person of the way out (D25).
    let of_its_target = |error: Error| {
        if taken.get() && error.cause().is_none() {
            error.with_cause(KEPT_TARGET)
        } else {
            error
        }
    };
    let place = Place {
        env_dir,
        build_dir,
        log_path,
        taken: &taken,
    };
    let limit = builder.settings.rust_limits.timeout;
    let started = Instant::now();
    let first = Try {
        cached: true,
        timeout: limit,
        log_from: 0,
    };
    let (error, by) = match build_once(builder, spec, place, sink, runner, lease, first).await {
        Ok(()) => return Ok(()),
        Err(Stopped {
            error,
            by: Some(by),
        }) => (error, by),
        Err(stopped) => return Err(of_its_target(stopped.error)),
    };
    let left = limit.saturating_sub(started.elapsed());
    if left.is_zero() {
        return Err(of_its_target(error));
    }
    // The room the crates take is part of what this is for.
    let left_over = [
        builder.layout.cargo_crates(spec.build_id),
        builder.layout.cargo_incoming(spec.build_id),
    ];
    let _ = two_phase::long(lease, move || {
        left_over.map(|dir| super::remove_tree(&dir).is_ok())
    })
    .await;
    let line = format!(
        "{by}    the build ended with `{}`; it is made once more without the {by}",
        error.code.as_str()
    );
    let again = Try {
        cached: false,
        timeout: left,
        log_from: std::fs::metadata(log_path).map_or(0, |m| m.len()),
    };
    crate::logs::append_line(log_path, &line)
        .map_err(|e| super::io_error("cannot write the build log", &e))?;
    build_once(builder, spec, place, sink, runner, lease, again)
        .await
        .map_err(|stopped| stopped.error)
}

/// One try of a build.
#[derive(Clone, Copy)]
struct Try {
    /// Whether it may use the build's cache.
    cached: bool,
    timeout: std::time::Duration,
    /// Where it begins in the log.
    log_from: u64,
}

/// Where a build works.
#[derive(Clone, Copy)]
struct Place<'a> {
    env_dir: &'a Path,
    build_dir: &'a Path,
    log_path: &'a Path,
    /// Set when a try was given the `target` directory of an earlier build.
    taken: &'a Flag,
}

/// The store of crates: it fetches more than a build needs, and its crates take
/// room on the disk and are read-only.
const STORE: &str = "store";

/// The `target` directory of an earlier build, which takes room on the disk.
const CACHE: &str = "cache";

/// The end of a build that failed.
struct Stopped {
    error: Error,
    /// What of the cache may be why, as the log names it: [`STORE`] or
    /// [`CACHE`].
    by: Option<&'static str>,
}

impl From<Error> for Stopped {
    fn from(error: Error) -> Stopped {
        Stopped { error, by: None }
    }
}

/// The crates of the lockfile for one build: unpacked from the store, or to
/// be taken in once Cargo has downloaded them.
#[derive(Clone)]
struct Crates {
    store: CrateStore,
    wanted: Vec<Wanted>,
    /// The Hub's directory, and where the build sees it.
    dir: PathBuf,
    seen: PathBuf,
    incoming: PathBuf,
    registries: Vec<CargoRegistry>,
    max_bytes: u64,
}

impl Crates {
    /// Makes the directory, with a configuration that changes nothing.
    fn begin(&self) -> std::io::Result<()> {
        super::remove_tree(&self.dir)?;
        super::remove_tree(&self.incoming)?;
        crate_store::new_crates_dir(&self.dir)?;
        crate_store::put_shared(&self.dir.join(CRATES_CONFIG), "")
    }

    /// Unpacks the crates when the store has every one, and has Cargo use
    /// them.
    fn unpack(&self) -> std::result::Result<Option<Unpacked>, String> {
        let into = self.dir.join(CRATES_BY_REGISTRY);
        let Some(unpacked) = self
            .store
            .unpack(&self.wanted, &into, self.max_bytes)
            .map_err(|e| e.0)?
        else {
            return Ok(None);
        };
        let seen: Vec<(String, PathBuf)> = unpacked
            .registries
            .iter()
            .map(|(name, _)| {
                let dir = self.seen.join(CRATES_BY_REGISTRY).join(name);
                (name.clone(), dir)
            })
            .collect();
        let config = crates_config(&seen, &self.registries);
        crate_store::put_shared(&self.dir.join(CRATES_CONFIG), &config)
            .map_err(|e| format!("its configuration cannot be written ({})", e.kind()))?;
        Ok(Some(unpacked))
    }

    /// Takes in what Cargo downloaded, and unpacks.
    fn take_in(&self) -> std::result::Result<u64, String> {
        let new = self
            .store
            .take_in(&self.incoming, &self.wanted)
            .map_err(|e| format!("what was downloaded cannot be kept ({})", e.kind()))?;
        match self.unpack()? {
            Some(_) => Ok(new),
            None => Err("not every crate of the lockfile was among what was downloaded".into()),
        }
    }
}

/// One build: the copy, the configuration, the fetch with the build's proxy,
/// the compile with no network, and the hand-over of the one program.
/// Without `cached` it is as without a cache.
async fn build_once(
    builder: &EnvBuilder,
    spec: &EnvironmentSpec,
    place: Place<'_>,
    sink: &LogSink,
    runner: &impl super::BuildRunner,
    lease: &super::Lease,
    this: Try,
) -> std::result::Result<(), Stopped> {
    let Place {
        env_dir,
        build_dir,
        log_path,
        taken,
    } = place;
    let Try {
        cached,
        timeout,
        log_from,
    } = this;
    let fs_error = |what: &str, e: std::io::Error| super::io_error(what, &e);
    let rust = spec.rust.as_ref().ok_or_else(|| {
        Error::new(
            ErrorCode::PlanScriptError,
            "a Rust environment was planned without its Rust part",
        )
    })?;
    let bundle = spec.bundle.as_deref().ok_or_else(|| {
        Error::new(
            ErrorCode::PlanScriptError,
            "a Rust environment was planned without its bundle",
        )
    })?;
    let settings = &builder.settings;

    // The lockfile is read and checked again for what is built.
    let text = super::read_lockfile(&spec.lockfile)?;
    let lock = cargo_lock::read(&text)?;
    let repos = CargoRepositories {
        cargo: &settings.cargo_repository,
        registries: &settings.cargo_registries,
        allowed_hosts: &settings.allowed_hosts,
        ports: &settings.proxy_ports,
    };
    let hosts = lock.check(&repos, rust.vendor.is_some())?;
    let git_sources = lock.git_sources();
    let used_registries = lock.used_registries(&settings.cargo_registries);
    if rust.vendor.is_none() && !runner.keeps_secrets_from_builds() {
        refuse_private_registry(&lock, &settings.cargo_registries, &settings.backend)?;
    }

    let dirs = Scratch::of(build_dir);
    let phases = TwoPhase {
        kind: &RUST,
        settings,
        spec,
        env_dir,
        build_dir,
        log_path,
        log_from,
        sink,
        lease,
    };
    phases
        .prepare(&[
            &dirs.project,
            &dirs.cargo_home,
            &dirs.target,
            &dirs.home(),
            &dirs.tmp(),
        ])
        .await?;

    let log = |line: &str| phases.log(line);
    log(&format!(
        "restore  rust_cargo: Rust {} (asked: {})",
        rust.toolchain.release,
        rust.asked.as_deref().unwrap_or("newest")
    ))?;
    // Cargo reads `.cargo/config.toml` of every directory above its working
    // directory: one above the scratch would act in the fetch too.
    // The real place of the working directory is looked at: a link in the
    // path of the data directory must not hide what lies above its target.
    let above = dirs.project.clone();
    let found = blocking(move || {
        let real = std::fs::canonicalize(&above).unwrap_or(above);
        cargo_config_above(&real)
    })
    .await?;
    if let Some(file) = found {
        return Err(Error::new(
            ErrorCode::RestoreCargoConfigAbove,
            format!(
                "Cargo would read the configuration file `{}` above the build's directory, and it would change the build. Move the Hub's data directory, or remove that file",
                file.display()
            ),
        )
        .into());
    }
    let probe = bundle.to_path_buf();
    let (asks_more, dot_cargo) = two_phase::long(lease, move || {
        (
            toolchain_file_asks_for_more(&probe),
            has_dot_cargo(&probe, true),
        )
    })
    .await?;
    if asks_more {
        log("restore  rust-toolchain.toml: components, targets and profile are not used")?;
    }
    if dot_cargo {
        log(
            "restore  .cargo/config.toml is not read; use [runtime] vendor for a vendor directory",
        )?;
    }

    phases
        .copy(bundle, RUST_LEFT_OUT, &dirs.project, &rust.source_digest)
        .await?;

    phases.check_proxy_ports()?;
    let cache = rust.cache.as_ref().filter(|_| cached);
    let not_used = |why: &str| log(&format!("store    not used: {why}"));
    let places = match cache {
        None => None,
        Some(_) => match runner.cache_places(spec.build_id).await {
            Ok(places) => places,
            Err(e) => {
                not_used(&e.message)?;
                None
            }
        },
    };
    // The crates of a build with a cache. Whatever fails here is a line of
    // the log, and the build goes on as one without a cache.
    let mut crates = None;
    let mut found = 0;
    let mut keep_target = cache.is_some_and(|cache| cache.keep_target);
    let places = match (cache, places) {
        (Some(_), Some(places)) if rust.vendor.is_some() => {
            // The digest of these files is known, so they may keep one time:
            // Cargo then compiles them once.
            if keep_target && let (Some(vendor), Some(_)) = (&rust.vendor, &rust.vendor_digest) {
                let vendored = dirs.project.join(vendor);
                let fixed = two_phase::long(lease, move || crate_store::fix_times(&vendored));
                if let Err(e) = fixed.await? {
                    tracing::warn!("the times of vendored files cannot be set: {e}");
                    keep_target = false;
                }
            }
            Some(places)
        }
        (Some(_), Some(places)) => {
            let prepared = Crates {
                store: CrateStore::new(&builder.layout),
                wanted: lock.wanted_archives(&settings.cargo_registries),
                dir: builder.layout.cargo_crates(spec.build_id),
                seen: places.crates.clone(),
                incoming: builder.layout.cargo_incoming(spec.build_id),
                registries: used_registries.clone(),
                max_bytes: settings.rust_limits.disk,
            };
            let begun = if takes_config(&rust.toolchain.release) {
                let begin = prepared.clone();
                two_phase::long(lease, move || {
                    begin
                        .begin()
                        .map_err(|e| format!("its directory cannot be made ({})", e.kind()))?;
                    begin.unpack()
                })
                .await
                .unwrap_or_else(|e| Err(e.message))
            } else {
                Err("Cargo takes its configuration from Rust 1.63 on".to_owned())
            };
            match begun {
                Ok(unpacked) => {
                    found = unpacked.as_ref().map_or(0, |u| u.crates);
                    crates = Some((prepared, unpacked.is_some()));
                    Some(places)
                }
                Err(why) => {
                    not_used(&why)?;
                    None
                }
            }
        }
        _ => None,
    };
    let job_cache = places.as_ref().map(|_| JobCache {
        crates: crates.as_ref().map(|(crates, _)| crates.dir.clone()),
        target_lasts: Flag::default(),
        target: cache.filter(|_| keep_target).map(|cache| JobTarget {
            space: spec.space_id,
            slot: target_slot(
                &cache.scope,
                &rust.toolchain,
                &rust.selection,
                &builder.platform,
                rust.vendor_digest.as_deref(),
            ),
            generation: cache.scope.generation,
            own: std::sync::Arc::new(own_packages(&lock)),
            log_from,
            fixed: (rust.vendor.as_ref()).map(|vendor| dirs.project.join(vendor)),
            taken: taken.clone(),
            spoiled: Flag::default(),
        }),
    });
    let complete = crates.as_ref().is_some_and(|(_, complete)| *complete);
    if let Some(job_cache) = &job_cache
        && keep_target
        && (complete || rust.vendor.is_some())
    {
        job_cache.target_lasts.set();
    }
    // What the build sees, which for a build without a cache is what is there.
    let seen = places
        .as_ref()
        .map_or_else(|| dirs.clone(), |places| Scratch::of(&places.scratch));
    // The registries are not asked when the store has all of their crates.
    let hosts = if complete { lock.git_hosts() } else { hosts };
    let fetches = rust.vendor.is_none() && !(complete && git_sources.is_empty());

    // The proxy is for the fetch alone; a build that fetches nothing has none.
    let proxy = if fetches {
        Some(phases.start_proxy(runner).await?)
    } else {
        None
    };
    let proxy_port = proxy.as_ref().map_or(0, BuildProxy::port);
    let vendor_dir = rust
        .vendor
        .as_ref()
        .map(|v| seen.project.join(v).to_string_lossy().into_owned());
    let cainfo = settings.extra_env.get("SSL_CERT_FILE").cloned();
    let config = cargo_config(&CargoConfig {
        cargo_repository: &settings.cargo_repository,
        shim: Some(&settings.credential_shim),
        proxy_port: proxy.as_ref().map(|_| proxy_port),
        cainfo: cainfo.as_deref(),
        vendor: vendor_dir.as_deref(),
        offline: false,
        git_sources: &git_sources,
        registries: &used_registries,
    });
    if let Err(e) = std::fs::write(dirs.cargo_home.join("config.toml"), config) {
        if let Some(proxy) = proxy {
            let _ = proxy.stop().await;
        }
        return Err(fs_error("cannot write the Cargo configuration", e).into());
    }

    let jobs = settings.rust_limits.jobs();
    let fetch = proxy
        .as_ref()
        .and_then(|_| fetch_job(spec, &seen, proxy_port, settings, log_path));
    // The fetch step alone is given the tokens, by name; the helper finds
    // each file in its own configuration.
    let fetch = fetch.map(|mut job| {
        job.timeout = timeout;
        if let Some(start) = job.rust.as_mut()
            && !complete
        {
            start.registry_credentials = used_registries
                .iter()
                .filter(|r| r.token)
                .map(|r| r.name.clone())
                .collect();
        }
        job
    });
    let mut compile =
        compile_job(spec, &seen, settings, log_path, jobs).ok_or_else(not_built_yet)?;
    compile.timeout = timeout;
    let (fetch, compile) = match (&job_cache, &places) {
        (Some(cache), Some(places)) => (
            fetch.map(|job| with_cache(job, cache, &places.crates)),
            with_cache(compile, cache, &places.crates),
        ),
        _ => (fetch, compile),
    };
    let sandboxed = runner.sandboxed();
    let fetched = |fetch_started: Instant| {
        let (log_path, cargo_home, hosts) = (
            log_path.to_path_buf(),
            dirs.cargo_home.clone(),
            hosts.clone(),
        );
        let (repository, cainfo, vendor_dir, shim) = (
            settings.cargo_repository.clone(),
            cainfo.clone(),
            vendor_dir.clone(),
            settings.credential_shim.clone(),
        );
        let (git_sources, used_registries) = (git_sources.clone(), used_registries.clone());
        let vendored = rust.vendor.is_some();
        let lease = lease.clone();
        let crates = crates.clone();
        let target_lasts = job_cache
            .as_ref()
            .filter(|_| keep_target)
            .map(|cache| cache.target_lasts.clone());
        Box::pin(async move {
            // The compile has no proxy and no network: the configuration is
            // written again without the one and with the other closed.
            let again = cargo_config(&CargoConfig {
                cargo_repository: &repository,
                shim: Some(&shim),
                proxy_port: None,
                cainfo: cainfo.as_deref(),
                vendor: vendor_dir.as_deref(),
                offline: true,
                git_sources: &git_sources,
                registries: &used_registries,
            });
            let home = cargo_home.clone();
            // In a sandbox the scratch is the build user's, and the Hub
            // writes nothing there: the compile unit has no network and
            // Cargo is told `--frozen`, so the fetch's configuration is
            // never used for a connection.
            let (rewritten, counted): (_, Result<Option<(u64, u64)>>) = if sandboxed {
                // The build user's Cargo home is not the Hub's to read: its
                // unit's watch wrote the figures into the log.
                let from = log_path.clone();
                let counted = two_phase::long(&lease, move || {
                    let mut counted = None;
                    let _ = two_phase::for_each_line(&from, 0, |line| {
                        counted = reported_fetch(line).or(counted);
                    });
                    counted
                })
                .await;
                (Ok(()), counted)
            } else {
                let both = two_phase::long(&lease, move || {
                    (
                        rewrite_config(&home, &again).map_err(|e| e.kind().to_string()),
                        fetched(&home),
                    )
                })
                .await;
                match both {
                    Ok((rewritten, counted)) => (rewritten, Ok(Some(counted))),
                    Err(e) => (Err(e.message.clone()), Err(e)),
                }
            };
            // The compile must not run on a configuration that still names
            // the proxy and allows the network: the build ends here.
            if let Err(why) = rewritten {
                return Err(Error::new(
                    ErrorCode::RestorePackageBuildFailed,
                    format!(
                        "the Hub could not close the build's network for the compile ({why}); nothing was built"
                    ),
                ));
            }
            let line = if vendored {
                "fetch    none: vendored".to_owned()
            } else if !fetches {
                "fetch    0 crates".to_owned()
            } else {
                let from = if hosts.is_empty() {
                    String::new()
                } else {
                    format!(" from {}", hosts.join(", "))
                };
                let secs = fetch_started.elapsed().as_secs();
                match counted {
                    Ok(Some((crates, bytes))) => {
                        format!(
                            "fetch    {crates} crates{from}, {} MiB, {secs} s",
                            mib(bytes)
                        )
                    }
                    // The helper's line is missing: no figure is made up.
                    Ok(None) => format!("fetch    done{from}, {secs} s"),
                    Err(_) => format!("fetch    done{from}, {secs} s"),
                }
            };
            let Some((crates, complete)) = crates else {
                return Ok(line);
            };
            let line = format!("{line}; {found} from the store");
            if complete {
                return Ok(line);
            }
            // Before any code of the project runs: what a build script then
            // does to Cargo's own copy is too late.
            let taken = match runner.collect_crates(spec.build_id).await {
                Err(e) => Err(e.message),
                Ok(()) => two_phase::long(&lease, move || crates.take_in())
                    .await
                    .unwrap_or_else(|e| Err(e.message)),
            };
            Ok(match taken {
                Ok(new) => {
                    if let Some(flag) = target_lasts {
                        flag.set();
                    }
                    format!("{line}\nstore    {new} crates added")
                }
                // Cargo's own copy of the crates is still there.
                Err(why) => format!("{line}\nstore    not used: {why}"),
            })
        }) as crate::backend::BoxFuture<'_, Result<String>>
    };
    let limits = &settings.rust_limits;
    let ended = phases
        .run(runner, proxy, fetch, compile, limits.disk, fetched)
        .await;
    let target = job_cache.as_ref().and_then(|cache| cache.target.as_ref());
    let ended = ended.map_err(|error| Stopped {
        error,
        by: target.and_then(|target| target.spoiled.get().then_some(CACHE)),
    })?;
    let with_store = crates.is_some().then_some(STORE);
    let with_target = target.and_then(|target| target.taken.get().then_some(CACHE));
    match &ended.outcome {
        super::BuildOutcome::Succeeded => {}
        stopped @ (super::BuildOutcome::TimedOut
        | super::BuildOutcome::OutOfMemory { .. }
        | super::BuildOutcome::DiskLimit { .. }
        | super::BuildOutcome::DiskLow { .. }) => {
            let time_or_memory = matches!(
                stopped,
                super::BuildOutcome::TimedOut | super::BuildOutcome::OutOfMemory { .. }
            );
            return Err(Stopped {
                error: stop_error(stopped, limits),
                by: with_store.or(with_target).filter(|_| !time_or_memory),
            });
        }
        super::BuildOutcome::Failed { step, code } => {
            let len = std::fs::metadata(log_path).map_or(0, |m| m.len());
            let tail = super::log_tail(log_path, 4096.min(len.saturating_sub(log_from)));
            let error = rust_failure(*step, *code, &tail, &ended.report);
            // A compile that fails is the project's fault, but for a crate that
            // writes into its own source, which it cannot with the store.
            let by_the_store = with_store.is_some()
                && error.code != ErrorCode::RestoreLockfileOutdated
                && (*step == 0 || {
                    let log_path = log_path.to_path_buf();
                    two_phase::long(lease, move || says_refused(&log_path, log_from)).await?
                });
            // So may what an earlier build compiled be why, unless only the
            // project's own crates failed.
            let by_the_target = match target.filter(|target| target.taken.get()) {
                Some(target) if (*step, *code) == (1, Some(CARGO_ERROR)) => {
                    let (target, log_path) = (target.clone(), log_path.to_path_buf());
                    two_phase::long(lease, move || !target.only_its_own_failed(&log_path)).await?
                }
                _ => false,
            };
            return Err(Stopped {
                by: with_store
                    .filter(|_| by_the_store)
                    .or(with_target.filter(|_| by_the_target)),
                error,
            });
        }
    }

    // The compile's own line.
    let compile = phases.compiled(runner, &ended, Some("Compiling ")).await?;
    phases.say(&format!(
        "compile  {} crates in {}",
        compile.lines, compile.took
    ))?;

    // The hand-over: one regular file, copied.
    let selection = &rust.selection;
    let built = dirs
        .target
        .join(target_dir_name(&selection.profile))
        .join(&selection.bin);
    let program = env_dir.join("bin").join(&selection.bin);
    let (from, to, env_path) = (built, program.clone(), env_dir.to_path_buf());
    // A sandboxed build's unit installed the program, and the helper handed
    // the environment over: what is there is looked at, not copied.
    let handed = if sandboxed {
        true
    } else {
        two_phase::long(lease, move || hand_over(&from, &env_path, &to))
            .await?
            .map_err(|e| fs_error("cannot hand over the program", e))?
    };
    if !handed {
        return Err(Error::new(
            ErrorCode::RestorePackageBuildFailed,
            format!(
                "the build ended but made no program `{}`; check `[runtime] bin`",
                selection.bin
            ),
        )
        .into());
    }
    // An environment holds the program and nothing else (RS-12).
    let (checked, bin_name) = (env_dir.to_path_buf(), selection.bin.clone());
    if let Some(extra) = blocking(move || only_the_program(&checked, &bin_name)).await? {
        return Err(Error::new(
            ErrorCode::RestorePackageBuildFailed,
            format!(
                "the finished environment must hold `bin/{}` and nothing else, but it has {extra}",
                selection.bin
            ),
        )
        .into());
    }
    let facts = crate::env::elf::read_file(&program, 4 << 30);
    let binary_line = match facts {
        Ok(facts) => {
            let linking = match facts.linking {
                crate::env::elf::Linking::Static => "static",
                crate::env::elf::Linking::StaticPie => "static-pie",
                crate::env::elf::Linking::Dynamic { .. } => "dynamic",
            };
            let glibc = facts
                .glibc_needed
                .map(|v| format!(", glibc {v}"))
                .unwrap_or_default();
            format!(
                "binary   {}, {} MiB, ELF {} {linking}{glibc}",
                selection.bin,
                mib(facts.size),
                facts.arch.unwrap_or("unknown")
            )
        }
        Err(refusal) => format!("binary   {}, {}", selection.bin, refusal.says()),
    };
    phases.say(&binary_line)?;

    Ok(phases.finish(&builder.platform)?)
}

/// Whether the log of a build says that a file could not be written (D23): the
/// crates of the store are on a read-only file system and belong to another
/// user. The words are those of the C library and of Rust's own errors.
fn says_refused(log: &Path, from: u64) -> bool {
    const WORDS: [&str; 6] = [
        "Read-only file system",
        "os error 30)",
        "ReadOnlyFilesystem",
        "Permission denied",
        "os error 13)",
        "PermissionDenied",
    ];
    let mut found = false;
    let _ = two_phase::for_each_line(log, from, |line| {
        found |= WORDS.iter().any(|words| line.contains(words));
    });
    found
}

/// The status of a Cargo that ended with an error of its own.
pub const CARGO_ERROR: i32 = 101;

/// The names of the packages that the project itself holds: those of the
/// lockfile without a source, but for a name that one with a source has too.
fn own_packages(lock: &cargo_lock::CargoLock) -> BTreeSet<String> {
    let (foreign, own): (Vec<_>, Vec<_>) =
        (lock.packages.iter()).partition(|package| package.source.is_some());
    let foreign: BTreeSet<&str> = foreign
        .iter()
        .map(|package| package.name.as_str())
        .collect();
    own.into_iter()
        .filter(|package| !foreign.contains(package.name.as_str()))
        .map(|package| package.name.clone())
        .collect()
}

/// The package that Cargo says it could not compile, or whose build script
/// failed, in a line of its output.
fn failed_package(line: &str) -> Option<&str> {
    const SAYS: [&str; 2] = [
        "error: could not compile `",
        "error: failed to run custom build command for `",
    ];
    let named = SAYS.iter().find_map(|says| line.strip_prefix(says))?;
    named.split(['`', ' ']).next()
}

impl super::JobTarget {
    /// Whether the log of a compile that Cargo ended with an error names the
    /// project's own crates alone as those that failed (D28). Then what was
    /// compiled is good for the next build. Another crate can fail for the
    /// `target` directory: its build script may have written into its source,
    /// which the next build has anew, and Cargo does not run it again.
    ///
    /// Hostile code writes the log too. A line it forges costs the directory
    /// or one more build, or makes its own author's next build do the same.
    pub fn only_its_own_failed(&self, log: &Path) -> bool {
        let (mut own, mut others) = (false, false);
        let read = two_phase::for_each_line(log, self.log_from, |line| {
            if let Some(name) = failed_package(line) {
                own |= self.own.contains(name);
                others |= !self.own.contains(name);
            }
        });
        read.is_ok() && own && !others
    }
}

/// Whether the Cargo of a toolchain takes a file with `--config`.
fn takes_config(release: &str) -> bool {
    major_minor(release).is_some_and(|v| v >= (1, 63))
}

/// What an environment holds besides `bin/<bin>`, said as a short text, or
/// `None` when `bin/<bin>` is a plain file and the only entry. Nothing is
/// followed: a link is something besides.
pub(super) fn only_the_program(env_dir: &Path, bin: &str) -> Option<String> {
    let shown = |name: &std::ffi::OsStr| format!("`{}`", name.to_string_lossy());
    let top = match std::fs::read_dir(env_dir) {
        Ok(entries) => entries,
        Err(e) => return Some(format!("nothing that can be read ({e})")),
    };
    for entry in top.flatten() {
        if entry.file_name() != "bin" {
            return Some(shown(&entry.file_name()));
        }
    }
    let bin_dir = env_dir.join("bin");
    let is_dir = std::fs::symlink_metadata(&bin_dir).is_ok_and(|m| m.is_dir());
    if !is_dir {
        return Some("a `bin` that is not a directory".to_owned());
    }
    let inner = match std::fs::read_dir(&bin_dir) {
        Ok(entries) => entries,
        Err(e) => return Some(format!("a `bin` that cannot be read ({e})")),
    };
    for entry in inner.flatten() {
        if entry.file_name() != bin {
            return Some(format!("`bin/{}`", entry.file_name().to_string_lossy()));
        }
    }
    match std::fs::symlink_metadata(bin_dir.join(bin)) {
        Ok(m) if m.is_file() => None,
        Ok(_) => Some(format!("a `bin/{bin}` that is not a plain file")),
        Err(_) => Some(format!("no `bin/{bin}`")),
    }
}

/// Copies the program to `{env}/bin/<name>` with the mode `0o555`. The file
/// is opened without following a link and checked as a regular file on the
/// open handle; `Ok(false)` when it is not one (or is not there).
fn hand_over(built: &Path, env_dir: &Path, program: &Path) -> std::io::Result<bool> {
    use std::os::unix::fs::OpenOptionsExt;
    let flags = (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32;
    let mut source = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(built)
    {
        Ok(file) => file,
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                || e.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) =>
        {
            return Ok(false);
        }
        Err(e) => return Err(e),
    };
    if !source.metadata()?.is_file() {
        return Ok(false);
    }
    put_program(&mut source, env_dir, program)?;
    Ok(true)
}

/// Writes what `source` gives to the new file `program` of the environment,
/// with the mode `0o555`. Nothing else of a source file, such as a set-id
/// bit or an attribute, is taken over.
pub(super) fn put_program(
    source: &mut impl std::io::Read,
    env_dir: &Path,
    program: &Path,
) -> std::io::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    std::fs::create_dir_all(env_dir)?;
    std::fs::set_permissions(env_dir, std::fs::Permissions::from_mode(0o755))?;
    let bin = program.parent().unwrap_or(env_dir);
    std::fs::create_dir_all(bin)?;
    std::fs::set_permissions(bin, std::fs::Permissions::from_mode(0o755))?;
    let mut target = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o555)
        .open(program)?;
    std::io::copy(source, &mut target)?;
    target.set_permissions(std::fs::Permissions::from_mode(0o555))?;
    // On the disk, with the names that lead to it, before the record that
    // says the environment is finished.
    target.sync_all()?;
    for dir in [bin, env_dir] {
        std::fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}

/// Rust is not built on a backend that builds in an image (E8). Said at plan,
/// so nothing is made first.
pub fn rust_refused(kind: &str) -> Error {
    Error::new(
        ErrorCode::PlanToolUnavailable,
        format!(
            "Rust content is not built on a `{kind}` backend in this release. Deploy it on a \
             `systemd` or `process` backend"
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::toolchain::tests::fake_toolchain;
    use crate::env::{BuildSettings, Libc};
    use crate::podman::programs::ImagePrograms;
    use openseat_types::paths::Layout;
    use std::path::PathBuf;

    const SPACE: &str = "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a70";
    const LOCK: &str = "version = 3\n\n[[package]]\nname = \"rust-std\"\nversion = \"0.1.0\"\n";

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_rust_build_that_is_cut_off_leaves_no_scratch_directory() {
        use crate::env::two_phase::tests::{Cut, leaves_no_scratch};
        for at in [
            Cut::Copy,
            Cut::Fetch,
            Cut::Between,
            Cut::Compile,
            Cut::Panic,
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let root = bundle(tmp.path());
            if at == Cut::Copy {
                for n in 0..5000 {
                    let dir = root.join(format!("src/{n}"));
                    std::fs::create_dir(&dir).unwrap();
                    std::fs::write(dir.join("a.rs"), "").unwrap();
                }
            }
            let b = builder(tmp.path(), &[("1.97.0", "1.97.0")], "2.39");
            let spec = b.plan(&plan(), &root, space()).unwrap();
            leaves_no_scratch(b, spec, at).await;
        }
    }

    fn space() -> SpaceId {
        SPACE.parse().unwrap()
    }

    fn bundle(dir: &Path) -> PathBuf {
        let root = dir.join("bundle");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"rust-std\"\n").unwrap();
        std::fs::write(root.join("Cargo.lock"), LOCK).unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
        root
    }

    fn plan() -> EnvironmentPlan {
        EnvironmentPlan::RustCargo {
            lockfile: "Cargo.lock".into(),
            package: None,
            bin: "rust-std".into(),
            features: vec![],
            default_features: true,
            profile: "release".into(),
            rust: None,
            vendor: None,
        }
    }

    fn with(change: impl Fn(&mut EnvironmentPlan)) -> EnvironmentPlan {
        let mut plan = plan();
        change(&mut plan);
        plan
    }

    fn platform(libc: &str) -> Platform {
        Platform {
            os: "ubuntu".into(),
            os_version: "24.04".into(),
            arch: "x86_64".into(),
            libc: Some(Libc {
                name: "glibc".into(),
                version: libc.into(),
            }),
        }
    }

    fn builder(dir: &Path, toolchains: &[(&str, &str)], libc: &str) -> EnvBuilder {
        let mut rust = Vec::new();
        for (listed, release) in toolchains {
            let home = dir.join(format!("tc-{listed}"));
            if !home.exists() {
                fake_toolchain(&home, release);
            }
            rust.push(Interpreter {
                version: (*listed).into(),
                path: home.join("bin/cargo"),
            });
        }
        EnvBuilder::with_platform(
            Layout::new(dir.join("data"), dir.join("run")),
            BuildSettings {
                rust,
                ..BuildSettings::default()
            },
            platform(libc),
        )
    }

    /// The parts of a key in the order and the form that the release before the
    /// cache hashed them. Written out here, and not taken from
    /// [`environment_key`], because the path of the toolchain is another in
    /// each run of a test.
    fn recorded(parts: &[(&str, &str)]) -> String {
        let mut hasher = Sha256::new();
        for (name, value) in parts {
            hasher.update(name.as_bytes());
            hasher.update([0]);
            hasher.update((value.len() as u64).to_be_bytes());
            hasher.update(value.as_bytes());
        }
        hex(&hasher.finalize())
    }

    /// G-6: the projects `rust-std` and `flask`, planned without a cache, have
    /// the keys they had on `main` before there was one. This test passed there
    /// too, without the lines about `none`. A change to a value recorded here
    /// means that every environment of the kind is built again on upgrade.
    #[test]
    fn under_none_every_key_is_what_it_was() {
        use openseat_types::config::CacheStrategy;
        use openseat_types::id::UserId;
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures");
        let tmp = tempfile::tempdir().unwrap();
        let flask = EnvironmentPlan::PythonUv {
            lockfile: "uv.lock".into(),
            python: None,
        };
        for backend in ["systemd", "process"] {
            let mut b = builder(tmp.path(), &[("1.97.0", "1.97.0")], "2.39");
            b.settings.backend = backend.into();
            b.settings.python = vec![Interpreter {
                version: "3.13.1".into(),
                path: "/usr/bin/python3.13".into(),
            }];
            let b = b.with_uv_version("uv 0.11.0".into());
            let cargo = tmp.path().join("tc-1.97.0/bin/cargo");
            let program = recorded(&[
                ("openseat-env", "1"),
                ("kind", "rust_cargo/Cargo.lock"),
                ("procedure", "1"),
                (
                    "lockfile",
                    "61c09716c9d61d588a4e8fd5c378a6f1f072a7fab3ef6ce27930a046bea70014",
                ),
                ("interpreter.version", "1.97.0"),
                ("interpreter.path", cargo.to_str().unwrap()),
                ("platform.os", "ubuntu"),
                ("platform.os_version", "24.04"),
                ("platform.arch", "x86_64"),
                ("platform.libc", "glibc 2.39"),
                ("backend", backend),
                ("cache.strategy", "none"),
                ("cache.scope", "private"),
                ("cache.generation", "0"),
                ("repositories", "0"),
                ("tool", toolchain::tests::RUSTC_VV),
                ("space", SPACE),
                (
                    "source",
                    "b4ee7c8e9c924753796325c0472dd4e0c42def97ac0e8aa9d321c5d26c77f311",
                ),
                (
                    "selection",
                    "package=\nbin=rust-std\nfeatures=\ndefault_features=true\nprofile=release\n",
                ),
                ("vendor", ""),
                ("registries", "0"),
            ]);
            let python = match backend {
                "systemd" => "791357d0db805411df90dc005d7591b3ae996a5bfba6e4c282ab8499af949964",
                _ => "7eee713e3017e58f8c18e0f2bdf0081f660643fbb9b855b36c79d863e619b94c",
            };
            for (project, plan, before) in [
                ("rust-std", &plan(), program.as_str()),
                ("flask", &flask, python),
            ] {
                let root = fixtures.join(project);
                let today = b.plan(plan, &root, space()).unwrap();
                assert_eq!(today.key, before, "{project} on {backend}");
                // `none` is no cache, whoever asks and however often the cache
                // was cleared.
                let none = CacheScope::of(CacheStrategy::None, Some(UserId::new()), 4);
                let none = b.plan_with_cache(plan, &root, space(), BuildCache::of(none));
                assert_eq!(none.unwrap().key, before, "{project} on {backend}");
            }
        }
    }

    #[test]
    fn the_source_digest_leaves_out_what_cargo_must_not_read_and_refuses_links() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = bundle(tmp.path());
        let digest = |root: &Path| source_digest(&walk_source(root, &RUST_LEFT_OUT).unwrap());
        let d0 = digest(&root);
        for (path, text) in [
            ("openseat.toml", "type = \"rust\"\n"),
            ("target/release/x", "binary"),
            (".cargo/config.toml", "[build]\n"),
            ("member/.cargo/config.toml", "[build]\n"),
        ] {
            let file = root.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        }
        assert_eq!(digest(&root), d0);
        let listed: Vec<String> = walk_source(&root, &RUST_LEFT_OUT)
            .unwrap()
            .into_iter()
            .map(|f| f.path)
            .collect();
        assert_eq!(listed, ["Cargo.lock", "Cargo.toml", "src/main.rs"]);

        // `target/` below the root is the project's own.
        std::fs::create_dir_all(root.join("member/target")).unwrap();
        std::fs::write(root.join("member/target/y"), "y").unwrap();
        let d1 = digest(&root);
        assert_ne!(d1, d0);
        std::fs::write(root.join("src/main.rs"), "fn main() { }\n").unwrap();
        let d2 = digest(&root);
        assert_ne!(d2, d1);
        std::fs::set_permissions(
            root.join("src/main.rs"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        let d3 = digest(&root);
        assert_ne!(d3, d2);
        let modes: Vec<u32> = walk_source(&root, &RUST_LEFT_OUT)
            .unwrap()
            .iter()
            .map(|f| f.mode)
            .collect();
        assert!(modes.iter().all(|m| *m == 0o644 || *m == 0o755));

        std::os::unix::fs::symlink("/etc/passwd", root.join("src/l")).unwrap();
        let e = walk_source(&root, &RUST_LEFT_OUT).unwrap_err();
        assert_eq!(e.code, ErrorCode::PlanInvalidProjectFile);
        assert_eq!(
            e.message,
            "the bundle holds `src/l`, which is not a regular file or a directory; a Rust build copies files and directories only: replace it with the file itself, or leave it out with `.openseatignore`"
        );
    }

    #[test]
    fn a_selection_that_is_not_a_cargo_name_is_refused_at_plan() {
        let tmp = tempfile::tempdir().unwrap();
        let root = bundle(tmp.path());
        let b = builder(tmp.path(), &[("1.97.0", "1.97.0")], "2.39");
        b.plan(&plan(), &root, space()).unwrap();
        for plan in [
            with(|p| set_bin(p, "--config=build.rustc-wrapper='/bin/sh'")),
            with(|p| set_bin(p, "-Zunstable")),
            with(|p| set_bin(p, "a b")),
            with(|p| set_bin(p, "a\nb")),
            with(|p| set_profile(p, "bench")),
            with(|p| set_features(p, &["a/b/c"])),
            with(|p| set_features(p, &["--x"])),
            with(|p| set_package(p, "-p")),
            with(|p| set_vendor(p, "../out")),
            with(|p| set_vendor(p, "missing")),
        ] {
            let e = b.plan(&plan, &root, space()).unwrap_err();
            assert_eq!(
                e.code,
                ErrorCode::PlanInvalidProjectFile,
                "{plan:?}: {}",
                e.message
            );
        }
        let e = b
            .plan(&with(|p| set_lockfile(p, "sub/Cargo.lock")), &root, space())
            .unwrap_err();
        assert_eq!(e.code, ErrorCode::PlanLockfileMissing);
        // No build steps.
        let step = openseat_types::plan::PlanStep {
            command: vec!["make".into()],
            env: Default::default(),
        };
        let e = crate::env::refuse_steps_for_programs(&plan(), &[step]).unwrap_err();
        assert_eq!(e.code, ErrorCode::PlanScriptError);
    }

    fn set_bin(p: &mut EnvironmentPlan, v: &str) {
        if let EnvironmentPlan::RustCargo { bin, .. } = p {
            *bin = v.into();
        }
    }
    fn set_profile(p: &mut EnvironmentPlan, v: &str) {
        if let EnvironmentPlan::RustCargo { profile, .. } = p {
            *profile = v.into();
        }
    }
    fn set_features(p: &mut EnvironmentPlan, v: &[&str]) {
        if let EnvironmentPlan::RustCargo { features, .. } = p {
            *features = v.iter().map(|s| (*s).to_owned()).collect();
        }
    }
    fn set_package(p: &mut EnvironmentPlan, v: &str) {
        if let EnvironmentPlan::RustCargo { package, .. } = p {
            *package = Some(v.into());
        }
    }
    fn set_vendor(p: &mut EnvironmentPlan, v: &str) {
        if let EnvironmentPlan::RustCargo { vendor, .. } = p {
            *vendor = Some(v.into());
        }
    }
    fn set_lockfile(p: &mut EnvironmentPlan, v: &str) {
        if let EnvironmentPlan::RustCargo { lockfile, .. } = p {
            *lockfile = v.into();
        }
    }
    fn set_rust(p: &mut EnvironmentPlan, v: &str) {
        if let EnvironmentPlan::RustCargo { rust, .. } = p {
            *rust = Some(v.into());
        }
    }

    #[test]
    fn the_key_follows_each_part_and_is_private_to_the_space() {
        let tmp = tempfile::tempdir().unwrap();
        let root = bundle(tmp.path());
        let b = builder(
            tmp.path(),
            &[("1.97.0", "1.97.0"), ("1.97.1", "1.97.1")],
            "2.39",
        );
        let first = b
            .plan(&with(|p| set_rust(p, "1.97.0")), &root, space())
            .unwrap();
        assert_eq!(first.kind, EnvKind::RustCargo);
        assert_eq!(first.private_space_id, Some(space()));
        assert_eq!(first.bundle.as_deref(), Some(root.as_path()));
        let rust = first.rust.as_ref().unwrap();
        assert_eq!(rust.toolchain.release, "1.97.0");
        assert_eq!(rust.toolchain.listed, "1.97.0");
        assert_eq!(rust.lock_version, 3);
        assert!(rust.hosts.is_empty() && rust.registries.is_empty());
        let k0 = first.key.clone();
        let key = |b: &EnvBuilder, plan: &EnvironmentPlan, space: SpaceId| {
            b.plan(plan, &root, space).unwrap().key
        };
        let same = with(|p| set_rust(p, "1.97.0"));
        assert_eq!(key(&b, &same, space()), k0);

        std::fs::create_dir_all(root.join("vendor")).unwrap();
        let changes: Vec<(&str, EnvironmentPlan)> = vec![
            (
                "features",
                with(|p| {
                    set_rust(p, "1.97.0");
                    set_features(p, &["x"])
                }),
            ),
            (
                "profile",
                with(|p| {
                    set_rust(p, "1.97.0");
                    set_profile(p, "dev")
                }),
            ),
            (
                "package",
                with(|p| {
                    set_rust(p, "1.97.0");
                    set_package(p, "p")
                }),
            ),
            (
                "vendor",
                with(|p| {
                    set_rust(p, "1.97.0");
                    set_vendor(p, "vendor")
                }),
            ),
            ("toolchain", with(|p| set_rust(p, "1.97.1"))),
            (
                "default features",
                with(|p| {
                    set_rust(p, "1.97.0");
                    if let EnvironmentPlan::RustCargo {
                        default_features, ..
                    } = p
                    {
                        *default_features = false;
                    }
                }),
            ),
        ];
        let mut seen = std::collections::HashSet::from([k0.clone()]);
        for (what, plan) in &changes {
            let k = key(&b, plan, space());
            assert!(seen.insert(k), "{what} leaves the key as it was");
        }
        // The order of the features does not matter, and a repeat does not.
        let ab = with(|p| {
            set_rust(p, "1.97.0");
            set_features(p, &["a", "b"])
        });
        let ba = with(|p| {
            set_rust(p, "1.97.0");
            set_features(p, &["b", "a", "a"])
        });
        assert_eq!(key(&b, &ab, space()), key(&b, &ba, space()));

        std::fs::write(root.join("src/main.rs"), "fn main() { }\n").unwrap();
        assert_ne!(key(&b, &same, space()), k0, "a source byte");
        std::fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
        assert_eq!(key(&b, &same, space()), k0);
        let other_libc = builder(tmp.path(), &[("1.97.0", "1.97.0")], "2.40");
        assert_ne!(key(&other_libc, &same, space()), k0, "the C library");
        assert_ne!(key(&b, &same, SpaceId::new()), k0, "the space");
        // `openseat.toml` and `.cargo/` are not read (RS-21).
        std::fs::write(root.join("openseat.toml"), "type = \"x\"\n").unwrap();
        std::fs::create_dir_all(root.join(".cargo")).unwrap();
        std::fs::write(root.join(".cargo/config.toml"), "[x]\n").unwrap();
        assert_eq!(key(&b, &same, space()), k0);
    }

    fn listed(versions: &[&str]) -> Vec<Interpreter> {
        versions
            .iter()
            .map(|v| Interpreter {
                version: (*v).into(),
                path: format!("/opt/rust/{v}/bin/cargo").into(),
            })
            .collect()
    }

    #[test]
    fn the_toolchain_is_chosen_as_the_design_says() {
        use crate::env::interpreters::match_toolchain;
        let all = listed(&["1.96.0", "1.97.0", "1.97.1", "beta", "nightly-2026-11-01"]);
        let pick = |wanted: Option<&str>| match_toolchain(wanted, &all).map(|i| i.version);
        assert_eq!(pick(None).unwrap(), "1.97.1");
        assert_eq!(pick(Some("stable")).unwrap(), "1.97.1");
        assert_eq!(pick(Some("1.97")).unwrap(), "1.97.1");
        assert_eq!(pick(Some("1.97.0")).unwrap(), "1.97.0");
        assert_eq!(pick(Some(">=1.97.1")).unwrap(), "1.97.1");
        assert_eq!(pick(Some(">=1.80,<1.97")).unwrap(), "1.96.0");
        assert_eq!(pick(Some("beta")).unwrap(), "beta");
        assert_eq!(
            pick(Some("nightly-2026-11-01")).unwrap(),
            "nightly-2026-11-01"
        );
        for wanted in ["nightly", "1.95", "nightly-2026-11-02"] {
            let e = pick(Some(wanted)).unwrap_err();
            assert_eq!(e.code, ErrorCode::RestoreInterpreterUnavailable, "{wanted}");
            for version in ["1.96.0", "1.97.0", "1.97.1", "beta", "nightly-2026-11-01"] {
                assert!(e.message.contains(version), "{wanted}: {}", e.message);
            }
        }
        // Only a name that is not a release: nothing to be the newest.
        let only_beta = listed(&["beta"]);
        assert_eq!(
            match_toolchain(None, &only_beta).unwrap_err().code,
            ErrorCode::RestoreInterpreterUnavailable
        );
        assert!(match_toolchain(None, &[]).is_err());
    }

    #[test]
    fn a_lockfile_of_version_four_needs_a_toolchain_of_1_78() {
        let tmp = tempfile::tempdir().unwrap();
        let root = bundle(tmp.path());
        std::fs::write(
            root.join("Cargo.lock"),
            LOCK.replace("version = 3", "version = 4"),
        )
        .unwrap();
        let b = builder(
            tmp.path(),
            &[("1.77.0", "1.77.0"), ("1.78.0", "1.78.0")],
            "2.39",
        );
        let e = b
            .plan(&with(|p| set_rust(p, "1.77.0")), &root, space())
            .unwrap_err();
        assert_eq!(e.code, ErrorCode::RestoreLockfileVersion);
        assert!(
            e.message.contains("1.77.0") && e.message.contains("1.78"),
            "{}",
            e.message
        );
        assert!(
            b.plan(&with(|p| set_rust(p, "1.78.0")), &root, space())
                .is_ok()
        );
    }

    #[test]
    fn a_lockfile_that_needs_a_host_is_refused_before_a_toolchain_is_run() {
        let tmp = tempfile::tempdir().unwrap();
        let root = bundle(tmp.path());
        let sum = "0".repeat(63) + "1";
        std::fs::write(
            root.join("Cargo.lock"),
            format!(
                "version = 3\n\n[[package]]\nname = \"itoa\"\nversion = \"1.0.11\"\nsource = \"{}\"\nchecksum = \"{sum}\"\n",
                cargo_lock::CRATES_IO_SOURCE
            ),
        )
        .unwrap();
        let b = builder(tmp.path(), &[("1.97.0", "1.97.0")], "2.39");
        let e = b.plan(&plan(), &root, space()).unwrap_err();
        assert_eq!(e.code, ErrorCode::RestoreRepositoryDenied);
        assert!(e.message.contains("index.crates.io"), "{}", e.message);

        let mut settings = b.settings().clone();
        settings.allowed_hosts = vec!["index.crates.io".into(), "static.crates.io".into()];
        let b = EnvBuilder::with_platform(
            Layout::new(tmp.path().join("data"), tmp.path().join("run")),
            settings,
            platform("2.39"),
        );
        let spec = b.plan(&plan(), &root, space()).unwrap();
        let rust = spec.rust.unwrap();
        assert_eq!(rust.hosts, ["index.crates.io", "static.crates.io"]);
        assert_eq!(
            rust.registries,
            ["crates-io sparse+https://index.crates.io/"]
        );
    }

    #[test]
    fn a_vendor_directory_must_be_one_the_build_copies() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let root = bundle(tmp.path());
        for dir in ["vendor", "x/.cargo", "target/vendor", "a/b"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let b = builder(tmp.path(), &[("1.97.0", "1.97.0")], "2.39");
        for ok in ["vendor", "a/b"] {
            b.plan(&with(|p| set_vendor(p, ok)), &root, space())
                .unwrap();
        }
        symlink(root.join("vendor"), root.join("linked")).unwrap();
        symlink(root.join("vendor"), root.join("a/linkdir")).unwrap();
        for bad in [
            "target",
            "target/vendor",
            "x/.cargo",
            ".cargo",
            "linked",
            "a/linkdir",
            "vendor\"x",
            "vendor\nx",
            "vend or",
            "/abs",
            "a/../vendor",
            "./vendor",
            "",
        ] {
            let e = b
                .plan(&with(|p| set_vendor(p, bad)), &root, space())
                .unwrap_err();
            assert_eq!(
                e.code,
                ErrorCode::PlanInvalidProjectFile,
                "{bad:?}: {}",
                e.message
            );
            assert!(
                e.message.contains("relative to the bundle's root"),
                "{}",
                e.message
            );
            assert!(!e.message.contains('\n'), "{bad:?}");
        }
    }

    #[test]
    fn a_fifo_in_the_source_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let root = bundle(tmp.path());
        let fifo = std::ffi::CString::new(root.join("src/pipe").to_str().unwrap()).unwrap();
        assert_eq!(
            rustix::fs::mkfifoat(
                rustix::fs::CWD,
                fifo.as_c_str(),
                rustix::fs::Mode::from_raw_mode(0o600)
            ),
            Ok(())
        );
        let e = walk_source(&root, &RUST_LEFT_OUT).unwrap_err();
        assert_eq!(e.code, ErrorCode::PlanInvalidProjectFile);
        assert!(e.message.contains("src/pipe"), "{}", e.message);
    }

    #[test]
    fn a_mirror_in_the_configuration_changes_the_key() {
        let tmp = tempfile::tempdir().unwrap();
        let root = bundle(tmp.path());
        let sum = "0".repeat(63) + "1";
        std::fs::write(
            root.join("Cargo.lock"),
            format!(
                "version = 3\n\n[[package]]\nname = \"itoa\"\nversion = \"1.0.11\"\nsource = \"{}\"\nchecksum = \"{sum}\"\n",
                cargo_lock::CRATES_IO_SOURCE
            ),
        )
        .unwrap();
        let key_with = |cargo: &str, hosts: &[&str]| {
            let b = builder(tmp.path(), &[("1.97.0", "1.97.0")], "2.39");
            let mut settings = b.settings().clone();
            settings.cargo_repository = cargo.to_owned();
            settings.allowed_hosts = hosts.iter().map(|h| (*h).to_owned()).collect();
            EnvBuilder::with_platform(
                Layout::new(tmp.path().join("data"), tmp.path().join("run")),
                settings,
                platform("2.39"),
            )
            .plan(&plan(), &root, space())
            .unwrap()
            .key
        };
        let default = key_with(
            openseat_types::config::DEFAULT_CARGO_REPOSITORY,
            &["index.crates.io", "static.crates.io"],
        );
        let mirror = key_with(
            "sparse+https://mirror.example.test/index/",
            &["mirror.example.test"],
        );
        assert_ne!(default, mirror);
    }

    #[test]
    fn steps_and_an_image_are_refused_through_each_way_of_planning() {
        use crate::backend::Environments;
        let tmp = tempfile::tempdir().unwrap();
        let root = bundle(tmp.path());
        let b = builder(tmp.path(), &[("1.97.0", "1.97.0")], "2.39");
        let step = openseat_types::plan::PlanStep {
            command: vec!["make".into()],
            env: Default::default(),
        };
        let e = b
            .plan_with_steps(&plan(), &root, space(), std::slice::from_ref(&step), "b")
            .unwrap_err();
        assert_eq!(e.code, ErrorCode::PlanScriptError, "{}", e.message);
        let e = b.plan_with_steps(&plan(), &root, space(), &[], "b");
        assert!(e.is_ok(), "{e:?}");
        // In an image: refused whatever the steps.
        let e = b
            .plan_in_image(&plan(), &root, space(), "a".repeat(64).as_str())
            .unwrap_err();
        assert_eq!(e.code, ErrorCode::PlanToolUnavailable, "{}", e.message);
    }

    #[test]
    fn the_hubs_cargo_configuration_names_only_what_the_build_needs() {
        let default = openseat_types::config::DEFAULT_CARGO_REPOSITORY;
        let text = cargo_config(&CargoConfig {
            cargo_repository: default,
            proxy_port: Some(40123),
            ..CargoConfig::default()
        });
        assert!(
            text.contains("[http]\nproxy = \"http://127.0.0.1:40123\""),
            "{text}"
        );
        assert!(text.contains("git-fetch-with-cli = false"), "{text}");
        assert!(text.contains("color = \"never\""), "{text}");
        assert!(!text.contains("[source."), "{text}");
        text.parse::<toml::Table>().unwrap();

        let mirror = "sparse+https://mirror.example.test/index/";
        let text = cargo_config(&CargoConfig {
            cargo_repository: mirror,
            cainfo: Some("/etc/ssl/ca.pem"),
            ..CargoConfig::default()
        });
        let parsed: toml::Table = text.parse().unwrap();
        assert_eq!(
            parsed["source"]["crates-io"]["replace-with"].as_str(),
            Some("hub")
        );
        assert_eq!(parsed["source"]["hub"]["registry"].as_str(), Some(mirror));
        assert_eq!(parsed["http"]["cainfo"].as_str(), Some("/etc/ssl/ca.pem"));
        assert!(parsed["http"].as_table().unwrap().get("proxy").is_none());

        let text = cargo_config(&CargoConfig {
            cargo_repository: default,
            vendor: Some("/build/project/vendor"),
            ..CargoConfig::default()
        });
        let parsed: toml::Table = text.parse().unwrap();
        assert_eq!(
            parsed["source"]["vendored"]["directory"].as_str(),
            Some("/build/project/vendor")
        );
        // A quote in a value cannot end it.
        let text = cargo_config(&CargoConfig {
            cargo_repository: default,
            cainfo: Some("a\"b\nc"),
            ..CargoConfig::default()
        });
        let parsed: toml::Table = text.parse().unwrap();
        assert_eq!(parsed["http"]["cainfo"].as_str(), Some("a\"b\nc"));
    }

    #[test]
    fn the_two_jobs_have_only_the_hubs_variables() {
        let tmp = tempfile::tempdir().unwrap();
        let root = bundle(tmp.path());
        let b = builder(tmp.path(), &[("1.97.0", "1.97.0")], "2.39");
        let plan = with(|p| {
            if let EnvironmentPlan::RustCargo {
                features,
                default_features,
                package,
                bin,
                ..
            } = p
            {
                *features = vec!["b".into(), "a".into(), "a".into()];
                *default_features = false;
                *package = Some("p".into());
                *bin = "hello".into();
            }
        });
        let spec = b.plan(&plan, &root, space()).unwrap();
        let dirs = Scratch::of(&tmp.path().join("scratch"));
        let mut settings = b.settings().clone();
        settings
            .extra_env
            .insert("SSL_CERT_FILE".into(), "/etc/ca".into());
        for name in [
            "RUSTC_WRAPPER",
            "RUSTFLAGS",
            "RUSTC_WORKSPACE_WRAPPER",
            "CARGO_BUILD_RUSTC",
            "LD_PRELOAD",
        ] {
            settings.extra_env.insert(name.into(), "/evil".into());
        }
        let log = tmp.path().join("log");
        let fetch = fetch_job(&spec, &dirs, 40123, &settings, &log).unwrap();
        assert_eq!(
            fetch.steps[0].args,
            ["fetch", "--locked", "--target", "x86_64-unknown-linux-gnu"]
        );
        let names: Vec<&str> = fetch.env.keys().map(String::as_str).collect();
        let mut expected = vec![
            "ALL_PROXY",
            "all_proxy",
            "CARGO_HOME",
            "CARGO_TARGET_DIR",
            "HOME",
            "HTTPS_PROXY",
            "HTTP_PROXY",
            "LANG",
            "NO_PROXY",
            "PATH",
            "RUSTC",
            "SSL_CERT_FILE",
            "TMPDIR",
            "http_proxy",
            "https_proxy",
            "no_proxy",
        ];
        expected.sort_unstable();
        assert_eq!(names, expected);
        assert_eq!(fetch.env["HTTPS_PROXY"], "http://127.0.0.1:40123");
        assert!(fetch.env["PATH"].ends_with(":/usr/bin:/bin"));
        let compile = compile_job(&spec, &dirs, &settings, &log, 4).unwrap();
        assert_eq!(
            compile.steps[0].args,
            [
                "build",
                "--frozen",
                "--profile",
                "release",
                "-p",
                "p",
                "--bin",
                "hello",
                "--features",
                "a,b",
                "--no-default-features",
                "--jobs",
                "4"
            ]
        );
        let mut without = fetch.env.clone();
        for name in PROXY_VARIABLES {
            without.remove(name);
        }
        assert_eq!(compile.env, without);
        for env in [&fetch.env, &compile.env] {
            for name in [
                "RUSTFLAGS",
                "RUSTC_WRAPPER",
                "RUSTC_WORKSPACE_WRAPPER",
                "LD_PRELOAD",
            ] {
                assert!(!env.contains_key(name), "{name}");
            }
        }
        assert_eq!(
            compile_job(&spec, &dirs, &settings, &log, 0).unwrap().steps[0]
                .args
                .last()
                .unwrap(),
            "1"
        );
    }

    #[test]
    fn a_failure_names_its_phase_and_its_cause() {
        use crate::build_proxy::ProxyReport;
        let none = ProxyReport::default();
        let e = rust_failure(
            0,
            Some(101),
            "error: the lock file /x/Cargo.lock needs to be updated but --locked was passed to prevent this",
            &none,
        );
        assert_eq!(e.code, ErrorCode::RestoreLockfileOutdated);
        let denied = ProxyReport {
            denied: vec!["dl.example.test".into()],
            unreachable: vec![],
        };
        let e = rust_failure(0, Some(101), "", &denied);
        assert_eq!(e.code, ErrorCode::RestoreRepositoryDenied);
        assert!(e.message.contains("during the fetch"), "{}", e.message);
        assert!(e.message.contains("dl.example.test"), "{}", e.message);
        let e = rust_failure(1, Some(101), "error[E0425]: cannot find value", &none);
        assert_eq!(e.code, ErrorCode::RestorePackageBuildFailed);
        assert!(e.message.contains("compile"), "{}", e.message);
        assert!(e.message.contains("E0425"), "{}", e.message);
        let e = rust_failure(0, Some(101), "error: something else", &none);
        assert!(e.message.contains("fetch"), "{}", e.message);
    }

    #[test]
    fn a_source_that_changed_after_it_was_planned_is_not_copied() {
        let tmp = tempfile::tempdir().unwrap();
        let root = bundle(tmp.path());
        let files = walk_source(&root, &RUST_LEFT_OUT).unwrap();
        let into = tmp.path().join("copy");
        let digest = copy_source(&root, &files, &into).unwrap();
        assert_eq!(digest, source_digest(&files));
        assert_eq!(
            std::fs::read_to_string(into.join("src/main.rs")).unwrap(),
            "fn main() {}\n"
        );
        std::fs::write(root.join("src/main.rs"), "fn main() { }\n").unwrap();
        let e = copy_source(&root, &files, &tmp.path().join("copy2")).unwrap_err();
        assert_eq!(e.code, ErrorCode::RequestInvalid);
        assert!(
            e.message.contains("changed after it was planned"),
            "{}",
            e.message
        );
        // A file turned into a link is not followed.
        std::fs::remove_file(root.join("src/main.rs")).unwrap();
        std::os::unix::fs::symlink("/etc/hostname", root.join("src/main.rs")).unwrap();
        let e = copy_source(&root, &files, &tmp.path().join("copy3")).unwrap_err();
        assert_eq!(e.code, ErrorCode::RequestInvalid);
    }

    #[test]
    fn a_compile_failure_is_a_build_failure_whatever_it_says_of_the_network() {
        use crate::build_proxy::ProxyReport;
        let e = rust_failure(
            1,
            Some(101),
            "error: failed to run custom build command\nerror sending request for url\nconnection refused",
            &ProxyReport::default(),
        );
        assert_eq!(e.code, ErrorCode::RestorePackageBuildFailed);
        assert!(
            e.message.contains("must not download during the compile"),
            "{}",
            e.message
        );
        // The fetch still tells a network fault.
        let e = rust_failure(
            0,
            Some(101),
            "error sending request\nconnection refused",
            &ProxyReport::default(),
        );
        assert_eq!(e.code, ErrorCode::RestoreRepositoryUnreachable);
        // The hosts are said once.
        let denied = ProxyReport {
            denied: vec!["dl.example.test".into()],
            unreachable: vec![],
        };
        let e = rust_failure(0, None, "", &denied);
        assert_eq!(
            e.message.matches("dl.example.test").count(),
            1,
            "{}",
            e.message
        );
    }

    #[test]
    fn a_configuration_above_the_scratch_is_found() {
        let tmp = tempfile::tempdir().unwrap();
        let deep = tmp.path().join("a/b/project");
        std::fs::create_dir_all(&deep).unwrap();
        let inside = |dir: &Path| cargo_config_above(dir).filter(|f| f.starts_with(tmp.path()));
        assert_eq!(inside(&deep), None);
        std::fs::create_dir_all(tmp.path().join("a/.cargo")).unwrap();
        std::fs::write(tmp.path().join("a/.cargo/config"), "").unwrap();
        assert_eq!(inside(&deep), Some(tmp.path().join("a/.cargo/config")));
        std::fs::write(tmp.path().join("a/b/.cargo-not"), "").unwrap();
        std::fs::create_dir_all(deep.join(".cargo")).unwrap();
        std::fs::write(deep.join(".cargo/config.toml"), "").unwrap();
        assert_eq!(inside(&deep), Some(deep.join(".cargo/config.toml")));
    }

    #[test]
    fn the_hand_over_takes_a_regular_file_and_nothing_else() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let env = tmp.path().join("env");
        let program = env.join("bin/app");
        let real = tmp.path().join("real");
        std::fs::write(&real, "program").unwrap();
        assert!(hand_over(&real, &env, &program).unwrap());
        assert_eq!(
            std::fs::metadata(&program).unwrap().permissions().mode() & 0o777,
            0o555
        );
        for (name, make) in [("missing", 0), ("link", 1), ("directory", 2)] {
            let other = tmp.path().join(format!("env-{name}"));
            let built = tmp.path().join(name);
            match make {
                1 => std::os::unix::fs::symlink(&real, &built).unwrap(),
                2 => std::fs::create_dir(&built).unwrap(),
                _ => {}
            }
            assert!(
                !hand_over(&built, &other, &other.join("bin/app")).unwrap(),
                "{name}"
            );
            assert!(!other.exists(), "{name}: nothing was made");
        }
    }

    #[test]
    fn the_compile_has_no_proxy_and_the_net_closed() {
        let text = cargo_config(&CargoConfig {
            cargo_repository: openseat_types::config::DEFAULT_CARGO_REPOSITORY,
            offline: true,
            ..CargoConfig::default()
        });
        let parsed: toml::Table = text.parse().unwrap();
        assert_eq!(parsed["net"]["offline"].as_bool(), Some(true));
        assert!(parsed.get("http").is_none(), "{text}");
        assert!(!cargo_config(&CargoConfig::default()).contains("offline"));
        assert!(!extra_env_allowed(
            "__CARGO_TEST_CHANNEL_OVERRIDE_DO_NOT_USE_THIS"
        ));
    }

    fn sh(dir: &Path, name: &str, script: &str, timeout_ms: u64) -> super::super::BuildJob {
        super::super::BuildJob {
            build_id: BuildId::new(),
            kind: EnvKind::RustCargo,
            environment_key: "k".into(),
            interpreter: "/bin/sh".into(),
            proxy_port: 0,
            steps: vec![super::super::BuildStep {
                program: "/bin/sh".into(),
                args: vec!["-c".into(), script.into()],
            }],
            env: BTreeMap::new(),
            workdir: dir.to_path_buf(),
            log: dir.join(format!("{name}.log")),
            timeout: std::time::Duration::from_millis(timeout_ms),
            extra: Vec::new(),
            bundle: None,
            disk_limit: None,
            watch: None,
            cache: None,
            rust: None,
            elixir: None,
        }
    }

    #[tokio::test]
    async fn the_two_phases_run_in_order_and_a_failed_fetch_stops_the_build() {
        use super::super::{BuildOutcome, BuildRunner, LocalRunner};
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let closed = Arc::new(AtomicU64::new(0));
        let close = |closed: &Arc<AtomicU64>, mark: std::path::PathBuf| {
            let closed = Arc::clone(closed);
            Box::pin(async move {
                closed.fetch_add(1, Ordering::SeqCst);
                std::fs::write(mark, "closed").unwrap();
                Ok(())
            }) as crate::backend::BoxFuture<'static, Result<()>>
        };
        // The compile starts after `close` has finished.
        let mark = dir.join("mark");
        let fetch = sh(dir, "f1", "exit 0", 5000);
        let compile = sh(dir, "c1", &format!("test -f {}", mark.display()), 5000);
        let done = LocalRunner
            .run_two_phases(Some(&fetch), &compile, close(&closed, mark.clone()))
            .await
            .unwrap();
        assert_eq!(done, BuildOutcome::Succeeded);
        assert_eq!(closed.load(Ordering::SeqCst), 1);
        // A failed fetch is step 0; `close` and the compile do not run.
        let ran = dir.join("compile-ran");
        let fetch = sh(dir, "f2", "exit 3", 5000);
        let compile = sh(dir, "c2", &format!("touch {}", ran.display()), 5000);
        let done = LocalRunner
            .run_two_phases(Some(&fetch), &compile, close(&closed, dir.join("m2")))
            .await
            .unwrap();
        assert_eq!(
            done,
            BuildOutcome::Failed {
                step: 0,
                code: Some(3)
            }
        );
        assert!(!ran.exists());
        assert_eq!(closed.load(Ordering::SeqCst), 1, "close did not run");
        // A failed compile is step 1.
        let fetch = sh(dir, "f3", "exit 0", 5000);
        let compile = sh(dir, "c3", "exit 4", 5000);
        let done = LocalRunner
            .run_two_phases(Some(&fetch), &compile, close(&closed, dir.join("m3")))
            .await
            .unwrap();
        assert_eq!(
            done,
            BuildOutcome::Failed {
                step: 1,
                code: Some(4)
            }
        );
        // Without a fetch, the compile runs after `close` alone.
        let compile = sh(dir, "c4", "exit 0", 5000);
        let done = LocalRunner
            .run_two_phases(None, &compile, close(&closed, dir.join("m4")))
            .await
            .unwrap();
        assert_eq!(done, BuildOutcome::Succeeded);
    }

    #[tokio::test]
    async fn the_two_phases_share_one_time_limit() {
        use super::super::{BuildOutcome, BuildRunner, LocalRunner};
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let fetch = sh(dir, "f", "sleep 1.5", 2000);
        let compile = sh(dir, "c", "sleep 10", 2000);
        let started = Instant::now();
        let done = LocalRunner
            .run_two_phases(Some(&fetch), &compile, Box::pin(async { Ok(()) }))
            .await
            .unwrap();
        assert_eq!(done, BuildOutcome::TimedOut);
        assert!(
            started.elapsed() < std::time::Duration::from_millis(3200),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn the_configuration_is_replaced_whole_and_a_failure_is_seen() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("cargo-home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join("config.toml"), "old").unwrap();
        rewrite_config(&home, "new").unwrap();
        assert_eq!(
            std::fs::read_to_string(home.join("config.toml")).unwrap(),
            "new"
        );
        assert!(!home.join("config.toml.new").exists());
        // A place that cannot take the file: a directory is there.
        std::fs::remove_file(home.join("config.toml")).unwrap();
        std::fs::create_dir(home.join("config.toml")).unwrap();
        assert!(rewrite_config(&home, "again").is_err());
        assert!(!home.join("config.toml.new").exists());
        // A home that is not there.
        assert!(rewrite_config(&tmp.path().join("none"), "x").is_err());
    }

    #[test]
    fn a_finished_environment_holds_the_program_and_nothing_else() {
        let tmp = tempfile::tempdir().unwrap();
        let env = tmp.path().join("env");
        std::fs::create_dir_all(env.join("bin")).unwrap();
        assert_eq!(
            only_the_program(&env, "app").as_deref(),
            Some("no `bin/app`")
        );
        std::fs::write(env.join("bin/app"), b"x").unwrap();
        assert_eq!(only_the_program(&env, "app"), None);
        std::fs::write(env.join("bin/other"), b"x").unwrap();
        assert_eq!(
            only_the_program(&env, "app").as_deref(),
            Some("`bin/other`")
        );
        std::fs::remove_file(env.join("bin/other")).unwrap();
        std::fs::write(env.join("extra"), b"x").unwrap();
        assert_eq!(only_the_program(&env, "app").as_deref(), Some("`extra`"));
        std::fs::remove_file(env.join("extra")).unwrap();
        // A link in place of the program is not the program.
        std::fs::remove_file(env.join("bin/app")).unwrap();
        std::os::unix::fs::symlink("/bin/sh", env.join("bin/app")).unwrap();
        assert!(only_the_program(&env, "app").is_some());
        // A `bin` that is a link is not a directory.
        std::fs::remove_dir_all(env.join("bin")).unwrap();
        std::os::unix::fs::symlink("/bin", env.join("bin")).unwrap();
        assert!(only_the_program(&env, "app").is_some());
    }

    #[tokio::test]
    async fn a_close_that_fails_ends_the_build_and_the_compile_never_starts() {
        use super::super::{BuildRunner, LocalRunner};
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let fetch = sh(dir, "fetch", "true", 5000);
        let compile = sh(dir, "compile", "touch compiled", 5000);
        let close =
            Box::pin(async { Err(Error::new(ErrorCode::RestorePackageBuildFailed, "no close")) })
                as crate::backend::BoxFuture<'static, Result<()>>;
        let e = LocalRunner
            .run_two_phases(Some(&fetch), &compile, close)
            .await
            .unwrap_err();
        assert_eq!(e.message, "no close");
        assert!(!dir.join("compiled").exists());
    }

    #[test]
    fn the_end_of_a_rust_build_names_the_key_to_change() {
        use super::super::{BuildOutcome, RustLimits};
        let limits = RustLimits::default();
        let time = stop_error(&BuildOutcome::TimedOut, &limits);
        assert_eq!(time.code, ErrorCode::RestoreTimeout);
        assert!(time.message.contains("60 minutes (builds.rust.timeout)"));
        let memory = stop_error(&BuildOutcome::OutOfMemory { step: 1 }, &limits);
        assert_eq!(memory.code, ErrorCode::RestorePackageBuildFailed);
        assert!(memory.message.contains("builds.rust.memory, 8 GiB"));
        assert!(!memory.message.contains("vendor"));
        assert_eq!(
            memory.detail,
            Some(serde_json::json!({ "cause": "out_of_memory" }))
        );
        let disk = stop_error(&BuildOutcome::DiskLimit { step: 1 }, &limits);
        assert_eq!(disk.code, ErrorCode::RestoreDiskLimit);
        assert!(disk.message.contains("20 GiB (builds.rust.disk)"));
        assert_eq!(limits.jobs(), 4);
        assert_eq!(RustLimits { cpu: 0.2, ..limits }.jobs(), 1);
        assert_eq!(RustLimits { cpu: 2.5, ..limits }.jobs(), 3);
    }

    #[test]
    fn process_jobs_are_measured_and_sandboxed_jobs_are_not() {
        let tmp = tempfile::tempdir().unwrap();
        let job = || sh(tmp.path(), "x", "true", 1000);
        let peak = super::super::Peak::default();
        let (mut a, mut b) = (job(), job());
        arm_disk_watch(
            [&mut a, &mut b].into_iter(),
            false,
            1 << 30,
            tmp.path(),
            &peak,
        );
        assert_eq!(a.disk_limit, Some(1 << 30));
        let watch = b.watch.as_ref().unwrap();
        assert_eq!(watch.environment, tmp.path());
        assert_eq!(watch.peak, peak);
        let mut c = job();
        arm_disk_watch(std::iter::once(&mut c), true, 1 << 30, tmp.path(), &peak);
        assert_eq!((c.disk_limit, c.watch), (None, None));
    }

    #[test]
    fn small_limits_are_said_in_mebibytes_and_a_low_disk_is_the_operators() {
        assert_eq!(gib(256 << 20), "256 MiB");
        assert_eq!(gib(3 << 30), "3 GiB");
        assert_eq!(gib(1 << 29 | 1 << 30), "1.5 GiB");
        let low = stop_error(
            &super::super::BuildOutcome::DiskLow { step: 1 },
            &super::super::RustLimits::default(),
        );
        assert_eq!(low.code, ErrorCode::RestoreDiskLow);
        assert_eq!(
            low.detail,
            Some(serde_json::json!({ "cause": "low_free_space" }))
        );
        assert!(low.message.contains("frees space"));
    }

    const VENDOR_LOCK: &str = "version = 4\n\n\
        [[package]]\nname = \"altdep\"\nversion = \"0.1.0\"\nsource = \"sparse+https://cargo.example.test/index/\"\nchecksum = \"2222222222222222222222222222222222222222222222222222222222222222\"\n\n\
        [[package]]\nname = \"gitdep\"\nversion = \"0.1.0\"\nsource = \"git+https://git.example.test/gitdep?rev=v1#3333333333333333333333333333333333333333\"\n\n\
        [[package]]\nname = \"tinyhex\"\nversion = \"0.1.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"1111111111111111111111111111111111111111111111111111111111111111\"\n";

    #[test]
    fn a_registry_source_is_written_as_the_lockfile_names_it() {
        // The operator wrote a plain URL; the lockfile says `sparse+`.
        let listed = [CargoRegistry {
            name: "corp".into(),
            index: "https://cargo.example.test/index".into(),
            token: false,
        }];
        let lock = cargo_lock::read(VENDOR_LOCK).unwrap();
        let used = lock.used_registries(&listed);
        assert_eq!(used[0].name, "corp");
        assert_eq!(used[0].index, "sparse+https://cargo.example.test/index/");
        let text = cargo_config(&CargoConfig {
            vendor: Some("/v"),
            registries: &used,
            ..CargoConfig::default()
        });
        let parsed: toml::Table = text.parse().unwrap();
        assert_eq!(
            parsed["source"]["corp-hub"]["registry"].as_str(),
            Some("sparse+https://cargo.example.test/index/")
        );
    }

    fn corp() -> Vec<CargoRegistry> {
        vec![CargoRegistry {
            name: "corp".into(),
            index: "sparse+https://cargo.example.test/index/".into(),
            token: false,
        }]
    }

    fn corp_with_token() -> Vec<CargoRegistry> {
        let mut listed = corp();
        listed[0].token = true;
        listed
    }

    #[test]
    fn a_private_registry_is_named_with_the_hubs_provider_and_no_token() {
        let lock = cargo_lock::read(VENDOR_LOCK).unwrap();
        let used = lock.used_registries(&corp_with_token());
        assert!(used[0].token);
        let text = cargo_config(&CargoConfig {
            registries: &used,
            ..CargoConfig::default()
        });
        let parsed: toml::Table = text.parse().unwrap();
        let entry = &parsed["registries"]["corp"];
        assert_eq!(
            entry["index"].as_str(),
            Some("sparse+https://cargo.example.test/index/")
        );
        let provider: Vec<&str> = entry["credential-provider"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(
            provider,
            [
                "cargo:token-from-stdout",
                "/usr/lib/openseat/shim",
                "cargo-credential",
                "corp"
            ]
        );
        assert!(
            !text.contains("token_file") && !text.contains("secret"),
            "{text}"
        );
        // A registry without a token has no provider, and a vendored build,
        // which fetches nothing, has none either.
        let plain = cargo_config(&CargoConfig {
            registries: &lock.used_registries(&corp()),
            ..CargoConfig::default()
        });
        assert!(!plain.contains("credential-provider"), "{plain}");
        let vendored = cargo_config(&CargoConfig {
            vendor: Some("/v"),
            registries: &used,
            ..CargoConfig::default()
        });
        assert!(!vendored.contains("credential-provider"), "{vendored}");
    }

    /// A build reaches port 443 only, so an address with another port could
    /// not be fetched from. It is said before the build; a vendored project
    /// fetches nothing and is planned.
    #[test]
    fn a_registry_on_another_port_is_refused_at_plan_unless_vendored() {
        let tmp = tempfile::tempdir().unwrap();
        let root = bundle(tmp.path());
        std::fs::create_dir_all(root.join("vendor")).unwrap();
        let index = "sparse+https://cargo.example.test:8443/index/";
        let moved = VENDOR_LOCK.replace("sparse+https://cargo.example.test/index/", index);
        assert_ne!(moved, VENDOR_LOCK);
        std::fs::write(root.join("Cargo.lock"), &moved).unwrap();
        let mirror = "sparse+https://mirror.example.test:8443/";
        let make = |cargo: &str, index: &str, ports: &[u16]| {
            let mut b = builder(tmp.path(), &[("1.97.0", "1.97.0")], "2.39");
            b.settings.cargo_repository = cargo.into();
            b.settings.cargo_registries = corp();
            b.settings.cargo_registries[0].index = index.into();
            b.settings.proxy_ports = ports.to_vec();
            b.settings.allowed_hosts = vec![
                "mirror.example.test".into(),
                "cargo.example.test".into(),
                "git.example.test".into(),
            ];
            b
        };
        // Each address is named, all at once.
        let e = make(mirror, index, &[443])
            .plan(&plan(), &root, space())
            .unwrap_err();
        assert_eq!(e.code, ErrorCode::RestoreRepositoryDenied, "{e}");
        for part in [
            format!("`repositories.cargo` is `{mirror}`"),
            format!("`repositories.cargo_registries[0].index` is `{index}`"),
            "a build reaches port 443 only".to_owned(),
            "reverse proxy".to_owned(),
            "`[runtime] vendor`".to_owned(),
        ] {
            assert!(e.message.contains(&part), "{part}: {e}");
        }
        make(mirror, index, &[8443])
            .plan(&plan(), &root, space())
            .unwrap();
        let vendored = with(|p| set_vendor(p, "vendor"));
        make(mirror, index, &[443])
            .plan(&vendored, &root, space())
            .unwrap();

        // Only what the lockfile uses counts, and 443 may be written.
        let mirror = "sparse+https://mirror.example.test:443/";
        let e = make(mirror, index, &[443])
            .plan(&plan(), &root, space())
            .unwrap_err();
        assert!(!e.message.contains("`repositories.cargo`"), "{e}");
        let unused: String = moved
            .split_inclusive("\n\n")
            .filter(|package| !package.contains(index))
            .collect();
        std::fs::write(root.join("Cargo.lock"), unused).unwrap();
        make(mirror, index, &[443])
            .plan(&plan(), &root, space())
            .unwrap();
    }

    /// What an examined image has: a toolchain whose programs are not on this
    /// host, and a glibc of its own.
    fn image_with(change: impl Fn(&mut ImagePrograms)) -> crate::backend::ImageUse {
        let cargo = Path::new("/opt/rust/bin/cargo");
        let listed = openseat_types::config::Interpreter {
            version: "1.97".into(),
            path: cargo.into(),
        };
        let mut toolchain =
            toolchain::toolchain_of(cargo, "cargo 1.97.0", toolchain::tests::RUSTC_VV).unwrap();
        toolchain.listed = "1.97".into();
        let mut programs = ImagePrograms {
            id: "a".repeat(64),
            inputs: crate::podman::programs::inputs(
                std::slice::from_ref(&listed),
                std::env::consts::ARCH,
            ),
            toolchains: vec![crate::podman::programs::FoundToolchain {
                listed,
                found: Ok(toolchain),
            }],
            linker: Some("/usr/bin/cc".into()),
            libc: platform("2.41").libc,
            libraries: BTreeSet::new(),
            libraries_cut: false,
            libraries_late: false,
            loader: true,
            cargo_config: Vec::new(),
            certificates: true,
        };
        change(&mut programs);
        crate::backend::ImageUse {
            backend: "containers".into(),
            id: programs.id.clone(),
            platform: Platform {
                libc: None,
                ..platform("2.41")
            },
            interpreters: openseat_types::config::InterpretersConfig {
                python: vec![openseat_types::config::Interpreter {
                    version: "3.13.1".into(),
                    path: "/usr/bin/python3.13".into(),
                }],
                ..Default::default()
            },
            tools: [("uv".to_owned(), PathBuf::from("/opt/uv"))].into(),
            r_platform: None,
            programs: Some(std::sync::Arc::new(programs)),
        }
    }

    fn in_image(
        settings: &BuildSettings,
        plan: &EnvironmentPlan,
        bundle: &Path,
        image: &crate::backend::ImageUse,
    ) -> Result<EnvironmentSpec> {
        let layout = Layout::new(bundle.join("data"), bundle.join("run"));
        crate::env::plan_on_image(&layout, settings, plan, bundle, space(), &[], "b", image)
    }

    fn podman_settings() -> BuildSettings {
        BuildSettings {
            backend: "podman".into(),
            ..BuildSettings::default()
        }
    }

    /// The image's id, its rustc and its glibc are each in the key, and the
    /// environment says which image it is for. Nothing of the host is: its
    /// toolchain is listed here under the same version, and would say that it
    /// was run.
    #[test]
    fn a_rust_plan_in_an_image_has_the_image_and_its_toolchain_in_its_key() {
        let tmp = tempfile::tempdir().unwrap();
        let root = bundle(tmp.path());
        let ran = tmp.path().join("ran");
        let host = tmp.path().join("host");
        fake_toolchain(&host, "1.97.5");
        for name in ["cargo", "rustc"] {
            let program = host.join("bin").join(name);
            let text = std::fs::read_to_string(&program).unwrap();
            let marked = text.replacen('\n', &format!("\necho x >> {}\n", ran.display()), 1);
            std::fs::write(&program, marked).unwrap();
        }
        let mut settings = podman_settings();
        settings.rust = vec![Interpreter {
            version: "1.97.5".into(),
            path: host.join("bin/cargo"),
        }];
        let image = image_with(|_| {});
        let spec = in_image(&settings, &plan(), &root, &image).unwrap();
        assert_eq!(spec.image.as_deref(), Some(image.id.as_str()));
        assert_eq!(spec.interpreter.path, Path::new("/opt/rust/bin/cargo"));
        let rust = spec.rust.as_ref().unwrap();
        assert_eq!(rust.toolchain.release, "1.97.0");
        // The same facts are the same key, whatever the host lists.
        let again = in_image(&podman_settings(), &plan(), &root, &image).unwrap();
        assert_eq!(again.key, spec.key);
        let verbose = image_with(|p| {
            if let Ok(toolchain) = &mut p.toolchains[0].found {
                toolchain.verbose.push_str("LLVM version: 99\n");
            }
        });
        let others = [
            image_with(|p| p.id = "b".repeat(64)),
            verbose,
            image_with(|p| p.libc = platform("2.42").libc),
            image_with(|p| p.libc = None),
        ];
        let mut keys = BTreeSet::from([spec.key]);
        for other in &others {
            keys.insert(in_image(&settings, &plan(), &root, other).unwrap().key);
        }
        assert_eq!(keys.len(), 5);
        // A version only the host has is not there, and the message does not
        // send the operator to the host's list.
        let asked = with(|p| {
            if let EnvironmentPlan::RustCargo { rust, .. } = p {
                *rust = Some("1.98".into());
            }
        });
        let e = in_image(&settings, &asked, &root, &image).unwrap_err();
        assert_eq!(e.code, ErrorCode::RestoreInterpreterUnavailable);
        assert!(
            e.message.contains("`[[images]]`") && !e.message.contains("`interpreters`"),
            "{e}"
        );
        assert!(!ran.exists(), "a program of the host was run");
    }

    /// G-6: what an image has for programs is in no key of another kind.
    /// Mutation caught: the C library passed to the Python key.
    #[test]
    fn a_python_key_in_an_image_is_what_it_was() {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/uv");
        let flask = EnvironmentPlan::PythonUv {
            lockfile: "uv.lock".into(),
            python: Some("3.13".into()),
        };
        let settings = podman_settings();
        let examined = image_with(|_| {});
        let mut not_examined = examined.clone();
        not_examined.programs = None;
        let spec = in_image(&settings, &flask, &fixtures, &examined).unwrap();
        let before = in_image(&settings, &flask, &fixtures, &not_examined).unwrap();
        assert_eq!(spec.key, before.key);
        let text = std::fs::read(fixtures.join("uv.lock")).unwrap();
        let mut hosts = settings.allowed_hosts.clone();
        hosts.sort();
        let count = hosts.len().to_string();
        let (lock, id) = (hex(&Sha256::digest(text)), "a".repeat(64));
        // The parts of the release before, written out.
        let mut parts = vec![
            ("openseat-env", "1"),
            ("kind", "python_uv/uv.lock"),
            ("procedure", "1"),
            ("lockfile", &lock),
            ("interpreter.version", "3.13.1"),
            ("interpreter.path", "/usr/bin/python3.13"),
            ("platform.os", "ubuntu"),
            ("platform.os_version", "24.04"),
            ("platform.arch", "x86_64"),
            ("platform.image", &id),
            ("backend", "podman"),
            ("cache.strategy", "none"),
            ("cache.scope", "private"),
            ("cache.generation", "0"),
            ("repositories", &count),
        ];
        parts.extend(hosts.iter().map(|host| ("repository", host.as_str())));
        parts.extend([("tool", "uv of the image, at /opt/uv/uv"), ("space", "")]);
        assert_eq!(spec.key, recorded(&parts));
    }

    #[test]
    fn an_image_that_was_not_examined_refuses_and_does_not_guess() {
        let tmp = tempfile::tempdir().unwrap();
        let root = bundle(tmp.path());
        let settings = podman_settings();
        let uploaded = EnvironmentPlan::PrebuiltBinary {
            path: "dist/hello".into(),
            checked: Some(openseat_types::plan::CheckedBinary {
                sha256: "c".repeat(64),
                size: 1,
                arch: "x86_64".into(),
                linking: "static".into(),
                glibc: None,
            }),
        };
        let mut image = image_with(|_| {});
        let spec = in_image(&settings, &uploaded, &root, &image).unwrap();
        assert_eq!(spec.image.as_deref(), Some(image.id.as_str()));
        let other = image_with(|p| p.libc = None);
        let elsewhere = in_image(&settings, &uploaded, &root, &other).unwrap();
        assert_ne!(elsewhere.key, spec.key);
        image.programs = None;
        for plan in [&plan(), &uploaded] {
            let e = in_image(&settings, plan, &root, &image).unwrap_err();
            assert_eq!(e.code, ErrorCode::BackendRuntimeUnavailable, "{e}");
            assert!(e.message.contains("not known"), "{e}");
        }
        // An uploaded program needs no toolchain; a Rust project is told why
        // there is none.
        let unusable = ErrorCode::RestoreInterpreterUnavailable;
        for (image, says) in [
            (image_with(|p| p.toolchains.clear()), "adds `rust`"),
            (image_with(|p| p.linker = None), "no C linker"),
            (
                image_with(|p| p.cargo_config = vec!["/.cargo/config".into()]),
                "`/.cargo/config`",
            ),
        ] {
            in_image(&settings, &uploaded, &root, &image).unwrap();
            let e = in_image(&settings, &plan(), &root, &image).unwrap_err();
            assert_eq!(e.code, unusable, "{e}");
            assert!(e.message.contains(says), "{e}");
        }
    }

    /// P10: nothing on a `podman` backend could give the token to the fetch.
    #[test]
    fn a_registry_with_a_token_is_refused_and_a_vendored_project_is_not() {
        let tmp = tempfile::tempdir().unwrap();
        let root = bundle(tmp.path());
        std::fs::write(root.join("Cargo.lock"), VENDOR_LOCK).unwrap();
        std::fs::create_dir_all(root.join("vendor")).unwrap();
        let mut settings = podman_settings();
        settings.cargo_registries = corp_with_token();
        settings.allowed_hosts = vec![
            "index.crates.io".into(),
            "static.crates.io".into(),
            "cargo.example.test".into(),
            "git.example.test".into(),
        ];
        let image = image_with(|_| {});
        let e = in_image(&settings, &plan(), &root, &image).unwrap_err();
        assert_eq!(e.code, ErrorCode::RestorePrivateRegistryUnsupported);
        assert!(e.message.contains("a `podman` backend has no way"), "{e}");
        assert!(!e.message.contains("process"), "{e}");
        let vendored = with(|p| set_vendor(p, "vendor"));
        in_image(&settings, &vendored, &root, &image).unwrap();
        settings.cargo_registries = corp();
        in_image(&settings, &plan(), &root, &image).unwrap();
    }

    #[test]
    fn a_process_backend_refuses_a_registry_with_a_token() {
        let tmp = tempfile::tempdir().unwrap();
        let root = bundle(tmp.path());
        std::fs::write(root.join("Cargo.lock"), VENDOR_LOCK).unwrap();
        std::fs::create_dir_all(root.join("vendor")).unwrap();
        let make = |secrets_kept: bool, token: bool| {
            let mut b = builder(tmp.path(), &[("1.97.0", "1.97.0")], "2.39");
            b.settings.cargo_registries = if token { corp_with_token() } else { corp() };
            b.settings.allowed_hosts = vec![
                "index.crates.io".into(),
                "static.crates.io".into(),
                "cargo.example.test".into(),
                "git.example.test".into(),
            ];
            b.with_secrets_kept(secrets_kept)
        };
        let e = make(false, true).plan(&plan(), &root, space()).unwrap_err();
        assert_eq!(e.code, ErrorCode::RestorePrivateRegistryUnsupported);
        assert!(e.message.contains("`corp`"), "{}", e.message);
        assert!(e.message.contains("systemd"), "{}", e.message);
        // With vendored sources, or a registry without a token, or a
        // backend that keeps the token, it is planned.
        let vendored = with(|p| set_vendor(p, "vendor"));
        make(false, true).plan(&vendored, &root, space()).unwrap();
        make(false, false).plan(&plan(), &root, space()).unwrap();
        make(true, true).plan(&plan(), &root, space()).unwrap();
    }

    #[test]
    fn vendoring_replaces_every_source_of_the_lockfile() {
        let lock = cargo_lock::read(VENDOR_LOCK).unwrap();
        let (git, registries) = (lock.git_sources(), lock.used_registries(&corp()));
        let text = cargo_config(&CargoConfig {
            cargo_repository: openseat_types::config::DEFAULT_CARGO_REPOSITORY,
            vendor: Some("/build/project/vendor"),
            git_sources: &git,
            registries: &registries,
            ..CargoConfig::default()
        });
        let parsed: toml::Table = text.parse().unwrap();
        let source = parsed["source"].as_table().unwrap();
        let replaced = |name: &str| source[name]["replace-with"].as_str() == Some("vendored");
        assert!(replaced("crates-io"));
        assert_eq!(
            source["vendored"]["directory"].as_str(),
            Some("/build/project/vendor")
        );
        let key = "https://git.example.test/gitdep?rev=v1";
        assert!(replaced(key));
        assert_eq!(
            source[key]["git"].as_str(),
            Some("https://git.example.test/gitdep")
        );
        assert_eq!(source[key]["rev"].as_str(), Some("v1"));
        assert!(replaced("corp-hub"));
        assert_eq!(
            source["corp-hub"]["registry"].as_str(),
            Some("sparse+https://cargo.example.test/index/")
        );
        assert_eq!(
            parsed["registries"]["corp"]["index"].as_str(),
            Some("sparse+https://cargo.example.test/index/")
        );
        assert!(parsed.get("http").is_none(), "{text}");
        // A branch, a tag and a bare URL are named as Cargo names them.
        let more = [
            GitSource {
                url: "https://h.example.test/a".into(),
                reference: GitRef::Branch("main".into()),
            },
            GitSource {
                url: "https://h.example.test/b".into(),
                reference: GitRef::Tag("t1".into()),
            },
            GitSource {
                url: "https://h.example.test/c".into(),
                reference: GitRef::Default,
            },
        ];
        let text = cargo_config(&CargoConfig {
            vendor: Some("/v"),
            git_sources: &more,
            ..CargoConfig::default()
        });
        let parsed: toml::Table = text.parse().unwrap();
        let source = parsed["source"].as_table().unwrap();
        assert_eq!(
            source["https://h.example.test/a?branch=main"]["branch"].as_str(),
            Some("main")
        );
        assert_eq!(
            source["https://h.example.test/b?tag=t1"]["tag"].as_str(),
            Some("t1")
        );
        assert!(source["https://h.example.test/c"].get("rev").is_none());
    }

    #[test]
    fn the_configuration_names_a_directory_for_each_registry() {
        let lock = cargo_lock::read(VENDOR_LOCK).unwrap();
        let used = lock.used_registries(&corp());
        let hostile = "/c\"]\n[build]\nrustc-wrapper = \"/bin/sh\"\n[x";
        let store = [
            ("corp".to_owned(), PathBuf::from(hostile)),
            ("crates-io".to_owned(), PathBuf::from("/c/crates-io")),
        ];
        let parsed: toml::Table = crates_config(&store, &used).parse().unwrap();
        assert_eq!(parsed.keys().collect::<Vec<_>>(), ["source"]);
        let source = parsed["source"].as_table().unwrap();
        assert_eq!(source.len(), 4);
        let of = |name: &str, key: &str| source[name][key].as_str().unwrap().to_owned();
        assert_eq!(of("crates-io", "replace-with"), "crates-io-store");
        assert_eq!(of("crates-io-store", "directory"), "/c/crates-io");
        assert_eq!(
            of("corp-hub", "registry"),
            "sparse+https://cargo.example.test/index/"
        );
        assert_eq!(of("corp-hub", "replace-with"), "corp-store");
        assert_eq!(of("corp-store", "directory"), hostile);
        // A lockfile with no crate of a registry replaces nothing.
        assert_eq!(crates_config(&[], &used), "");
    }

    #[test]
    fn only_a_build_with_a_cache_has_another_key_and_other_jobs() {
        use openseat_types::config::CacheStrategy;
        use openseat_types::id::UserId;
        let tmp = tempfile::tempdir().unwrap();
        let root = bundle(tmp.path());
        std::fs::create_dir_all(root.join("vendor/a")).unwrap();
        std::fs::write(root.join("vendor/a/lib.rs"), "1").unwrap();
        let b = builder(tmp.path(), &[("1.97.0", "1.97.0")], "2.39");
        let with_scope = |plan: &EnvironmentPlan, scope: CacheScope| {
            b.plan_with_cache(plan, &root, space(), BuildCache::of(scope))
                .unwrap()
        };
        let person = UserId::new();
        let curated = |person, n| CacheScope::of(CacheStrategy::Curated, person, n);
        let today = b.plan(&plan(), &root, space()).unwrap();
        let none = with_scope(
            &plan(),
            CacheScope::of(CacheStrategy::None, Some(person), 4),
        );
        assert_eq!(none.key, today.key);
        assert_eq!(none.rust.as_ref().unwrap().cache, None);
        let keys: std::collections::BTreeSet<String> = [
            today.key.clone(),
            with_scope(&plan(), curated(None, 1)).key,
            with_scope(&plan(), curated(Some(person), 1)).key,
            with_scope(&plan(), curated(Some(person), 2)).key,
            with_scope(&plan(), curated(Some(UserId::new()), 1)).key,
        ]
        .into();
        assert_eq!(keys.len(), 5);
        // A clearing is nothing to a build that leaves nothing.
        assert_eq!(
            with_scope(&plan(), curated(None, 1)).key,
            with_scope(&plan(), curated(None, 2)).key
        );

        // The digest of the vendored files follows their bytes, and is found
        // for a build with a cache alone.
        let vendored = with(|p| set_vendor(p, "vendor"));
        let digest = || {
            let spec = with_scope(&vendored, curated(Some(person), 1));
            spec.rust.unwrap().vendor_digest.unwrap()
        };
        let first = digest();
        std::fs::write(root.join("src/main.rs"), "fn main() { }\n").unwrap();
        assert_eq!(digest(), first);
        std::fs::write(root.join("vendor/a/lib.rs"), "2").unwrap();
        assert_ne!(digest(), first);
        let plain = b.plan(&vendored, &root, space()).unwrap();
        assert_eq!(plain.rust.unwrap().vendor_digest, None);

        // The jobs of a build without a cache name no configuration.
        let dirs = Scratch::of(&tmp.path().join("scratch"));
        let (settings, log) = (b.settings(), tmp.path().join("log"));
        let fetch = fetch_job(&today, &dirs, 1, settings, &log).unwrap();
        let compile = compile_job(&today, &dirs, settings, &log, 1).unwrap();
        assert_eq!((&fetch.cache, &compile.cache), (&None, &None));
        let cache = JobCache {
            crates: Some("/real".into()),
            target_lasts: Flag::default(),
            target: None,
        };
        let fetch = with_cache(fetch, &cache, Path::new("/seen"));
        assert_eq!(
            fetch.steps[0].args,
            ["fetch", "--locked", "--config", "/seen/config.toml"]
        );
        let compile = with_cache(compile, &cache, Path::new("/seen"));
        assert!(
            compile.steps[0]
                .args
                .ends_with(&["--config".to_owned(), "/seen/config.toml".to_owned()])
        );
        // The helper is told the same, without a path.
        for job in [&fetch, &compile] {
            let start = job.rust.as_ref().unwrap();
            assert_eq!(start.cache, Some(RustCache::ScratchAndCrates));
        }
        let vendored = JobCache {
            crates: None,
            ..cache
        };
        let plain = compile_job(&today, &dirs, settings, &log, 1).unwrap();
        assert_eq!(plain.rust.as_ref().unwrap().cache, None);
        let args = plain.steps.clone();
        let compile = with_cache(plain, &vendored, Path::new("/seen"));
        assert_eq!(compile.rust.unwrap().cache, Some(RustCache::Scratch));
        assert_eq!(compile.steps, args);
    }

    #[test]
    fn a_scope_is_a_persons_only_when_the_person_is_there() {
        use openseat_types::config::CacheStrategy;
        use openseat_types::id::UserId;
        let person = UserId::new();
        let none = CacheScope::of(CacheStrategy::None, Some(person), 3);
        assert_eq!(none, CacheScope::none());
        assert_eq!(BuildCache::of(none), None);
        let own = CacheScope::of(CacheStrategy::Curated, Some(person), 3);
        assert_eq!(
            (own.scope.as_str(), own.generation),
            (format!("user:{person}").as_str(), 3)
        );
        assert!(BuildCache::of(own).unwrap().keep_target);
        let private = CacheScope::of(CacheStrategy::Curated, None, 3);
        assert_eq!((private.scope.as_str(), private.generation), ("private", 0));
        assert_eq!(private.strategy, "curated");
        assert!(!BuildCache::of(private).unwrap().keep_target);
    }

    #[test]
    fn a_lockfile_string_cannot_add_a_setting_to_the_cargo_configuration() {
        // Through the lockfile: a newline, a quote and a percent-encoded
        // newline make the source one the Hub refuses.
        let injected = "x\n[build]\nrustc-wrapper = \"/bin/sh\"\n";
        for raw in [
            format!(
                "git+https://h.example.test/a?rev={injected}#{}",
                "a".repeat(40)
            ),
            format!(
                "git+https://h.example.test/a?rev=x%0A[build]%0Arustc-wrapper%3D%22/bin/sh%22#{}",
                "a".repeat(40)
            ),
            format!(
                "git+https://h.example.test/a\"]\n[build]#{}",
                "a".repeat(40)
            ),
        ] {
            let escaped = raw
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('\n', "\\n");
            let text = format!(
                "version = 4\n\n[[package]]\nname = \"x\"\nversion = \"0.1.0\"\nsource = \"{escaped}\"\n"
            );
            let lock = cargo_lock::read(&text).unwrap();
            assert!(lock.git_sources().is_empty(), "{raw:?}");
            let repos = CargoRepositories {
                cargo: openseat_types::config::DEFAULT_CARGO_REPOSITORY,
                registries: &[],
                allowed_hosts: &["h.example.test".to_owned()],
                ports: &[443],
            };
            let e = lock.check(&repos, true).unwrap_err();
            assert_eq!(e.code, ErrorCode::RestoreUnsupportedSource, "{raw:?}");
        }
        // Through the serializer: whatever reaches it stays a string.
        let hostile = GitSource {
            url: "https://h.example.test/a\"\n[build]\nrustc-wrapper = \"/bin/sh\"\n[source.\""
                .into(),
            reference: GitRef::Rev(injected.into()),
        };
        let registry = CargoRegistry {
            name: "c\"]\n[build]\nrustc-wrapper = \"/bin/sh\"\n[x".into(),
            index: injected.into(),
            token: false,
        };
        let text = cargo_config(&CargoConfig {
            vendor: Some(injected),
            cainfo: Some(injected),
            git_sources: &[hostile],
            registries: &[registry],
            ..CargoConfig::default()
        });
        let parsed: toml::Table = text.parse().unwrap();
        assert!(parsed.get("build").is_none(), "{text}");
        let keys: Vec<&String> = parsed.keys().collect();
        assert_eq!(
            keys,
            ["http", "net", "registries", "source", "term"],
            "{text}"
        );
    }

    #[test]
    fn a_mirror_replaces_crates_io_and_keeps_its_checksums() {
        let mirror = "sparse+https://mirror.example.test/index/";
        let text = cargo_config(&CargoConfig {
            cargo_repository: mirror,
            ..CargoConfig::default()
        });
        let parsed: toml::Table = text.parse().unwrap();
        assert_eq!(
            parsed["source"]["crates-io"]["replace-with"].as_str(),
            Some("hub")
        );
        assert_eq!(parsed["source"]["hub"]["registry"].as_str(), Some(mirror));
        assert!(!text.contains("checksum"), "{text}");
        assert!(!text.contains("verify"), "{text}");
        // RS-42: the mirror's host is the one that is needed, and the
        // crates.io download host is not.
        let one = "version = 4\n\n[[package]]\nname = \"tinyhex\"\nversion = \"0.1.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"1111111111111111111111111111111111111111111111111111111111111111\"\n";
        let lock = cargo_lock::read(one).unwrap();
        let repos = CargoRepositories {
            cargo: mirror,
            registries: &[],
            allowed_hosts: &["mirror.example.test".to_owned()],
            ports: &[443],
        };
        assert_eq!(lock.check(&repos, false).unwrap(), ["mirror.example.test"]);
        let default = CargoRepositories {
            cargo: openseat_types::config::DEFAULT_CARGO_REPOSITORY,
            registries: &[],
            allowed_hosts: &["mirror.example.test".to_owned()],
            ports: &[443],
        };
        assert_eq!(
            lock.check(&default, false).unwrap_err().code,
            ErrorCode::RestoreRepositoryDenied
        );
    }

    #[test]
    fn the_figures_of_a_sandboxed_build_are_read_from_its_log() {
        let log = "Compiling a\nopenseat: fetched 3 crates, 4096 bytes\n\
                   openseat: fetched 5 crates, 8192 bytes\n\
                   openseat: peak scratch 1073741824\nopenseat: peak scratch 2147483648\n";
        assert_eq!(reported_fetch(log), Some((5, 8192)));
        assert_eq!(reported_peak(log), Some(2 << 30));
        assert_eq!(reported_fetch("openseat: fetched x crates, 1 bytes"), None);
        assert_eq!(reported_peak("nothing here"), None);
        assert_eq!(reported_peak("openseat: peak scratch -1"), None);
    }

    #[test]
    fn the_helpers_own_lines_in_the_log_change_no_classification() {
        let tail = "openseat: fetched 3 crates, 99 bytes\nopenseat: peak scratch 1\n\
                    error: could not compile `x`\n";
        let report = super::super::ProxyReport::default();
        let e = rust_failure(1, Some(101), tail, &report);
        assert_eq!(e.code, ErrorCode::RestorePackageBuildFailed);
        assert!(e.message.contains("compile"), "{}", e.message);
    }
}
