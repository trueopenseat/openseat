//! Environments: their identity, when they are shared, and how they are
//! built.
//!
//! An environment is a directory `<data-dir>/envs/<key>/`. It is built at
//! that path, because Python environments hold absolute paths, and counts
//! as finished only once its record file exists. The record is written to a
//! temporary name and renamed into place, so a build that was interrupted
//! at any point leaves a directory without a record, which the next build
//! of the same key removes and replaces.

pub mod cargo_lock;
pub mod crate_store;
pub mod elf;
pub mod elixir_mix;
pub mod elixir_toolchain;
pub mod interpreters;
pub mod lock_hosts;
pub mod mix_lock;
pub mod prebuilt;
pub mod python_uv;
pub mod r_renv;
pub mod rust_cargo;
mod target_times;
pub mod toolchain;
mod two_phase;

use crate::backend::{
    BoxFuture, EnvKind, EnvironmentRef, EnvironmentSpec, Interpreter, LogSink, io_error,
};
use crate::build_proxy::{BuildProxy, ProxyReport};
use crate::logs;
use crate::proc::KillGroupOnDrop;
use openseat_types::config::{CacheStrategy, ElixirInterpreter, ElixirTool};
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::id::{BuildId, SpaceId, UserId};
use openseat_types::paths::Layout;
use openseat_types::plan::EnvironmentPlan;
use openseat_types::plan::PlanStep;
use openseat_types::shared::files;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// The version of each kind's restore procedure. Raise it when the
/// procedure changes in a way that makes old environments unsuitable.
pub const PROCEDURE_VERSION: u32 = 1;

/// The file inside an environment that marks it as finished.
pub const RECORD_FILE: &str = ".openseat-env.json";

/// The directory inside an environment that holds the Hub's launch
/// scripts. Launch commands name them as `{env}/openseat/<file>`.
pub const SCRIPT_DIR: &str = "openseat";

/// The platform an environment is built for. Compiled packages built for
/// one do not run on another.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Platform {
    /// The distribution's id, such as `ubuntu`.
    pub os: String,
    /// The distribution's release, such as `24.04`.
    pub os_version: String,
    /// The processor architecture, such as `x86_64`.
    pub arch: String,
    /// The C library, when it is glibc and its version is known. A record
    /// written before the platform learned it has none, and is judged on
    /// the three fields above alone (RS-33).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub libc: Option<Libc>,
}

/// A C library: its name (`glibc`) and its version (`2.39`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Libc {
    pub name: String,
    pub version: String,
}

impl Platform {
    /// The platform of this host, from `/etc/os-release`.
    pub fn detect() -> Self {
        let text = std::fs::read_to_string("/etc/os-release")
            .or_else(|_| std::fs::read_to_string("/usr/lib/os-release"))
            .unwrap_or_default();
        let mut platform = Self::from_os_release(&text, std::env::consts::ARCH);
        platform.libc =
            elf::sandbox_glibc(Path::new("/"), &platform.arch).map(|(_, version)| Libc {
                name: "glibc".to_owned(),
                version: version.to_string(),
            });
        platform
    }

    /// The platform that an `os-release` file describes.
    pub fn from_os_release(text: &str, arch: &str) -> Self {
        let field = |name: &str| {
            text.lines()
                .filter_map(|line| line.split_once('='))
                .find(|(key, _)| key.trim() == name)
                .map(|(_, value)| value.trim().trim_matches(['"', '\'']).to_owned())
                .filter(|value| !value.is_empty())
        };
        Self {
            os: field("ID").unwrap_or_else(|| "unknown".to_owned()),
            os_version: field("VERSION_ID").unwrap_or_else(|| "unknown".to_owned()),
            arch: arch.to_owned(),
            libc: None,
        }
    }
}

/// Which caches a build could read. Under the strategy `none` every build has
/// a private cache and the scope is always `private`, generation 0.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheScope {
    pub strategy: String,
    pub scope: String,
    pub generation: u64,
}

impl CacheScope {
    /// The strategy `none`.
    pub fn none() -> Self {
        Self {
            strategy: "none".to_owned(),
            scope: PRIVATE.to_owned(),
            generation: 0,
        }
    }

    /// The scope of a build on a backend whose builds have caches. `person`
    /// is the one who asked for it and is signed in: what the build compiles
    /// is for the later builds of the same person. Without one it is for no
    /// other build (`private`), and a clearing, which raises `generation`, is
    /// nothing to it.
    pub fn of(strategy: CacheStrategy, person: Option<UserId>, generation: u64) -> Self {
        let (scope, generation) = match (strategy, person) {
            (CacheStrategy::None, _) => return Self::none(),
            (CacheStrategy::Curated, Some(person)) => (format!("user:{person}"), generation),
            (CacheStrategy::Curated, None) => (PRIVATE.to_owned(), 0),
        };
        Self {
            strategy: strategy.as_str().to_owned(),
            scope,
            generation,
        }
    }
}

const PRIVATE: &str = "private";

/// What a Rust build may use of earlier builds, and leave for later ones. A
/// build without one is as under the strategy `none`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuildCache {
    /// It is part of the environment's key.
    pub scope: CacheScope,
    /// Whether the `target` directory may be kept. Never for the scope
    /// `private`.
    pub keep_target: bool,
}

impl BuildCache {
    /// None for the strategy `none`.
    pub fn of(scope: CacheScope) -> Option<BuildCache> {
        (scope != CacheScope::none()).then(|| BuildCache {
            keep_target: scope.scope != PRIVATE,
            scope,
        })
    }
}

/// Everything an environment's key covers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct KeyInput<'a> {
    pub kind: EnvKind,
    pub procedure_version: u32,
    /// SHA-256 of the lockfile's content, hexadecimal.
    pub lockfile_sha256: &'a str,
    pub interpreter_version: &'a str,
    /// The path is part of the identity: the environment links to it.
    pub interpreter_path: &'a str,
    pub platform: &'a Platform,
    /// The backend kind. One lockfile on two backends is two environments.
    pub backend: &'a str,
    pub cache: &'a CacheScope,
    /// The hosts or URLs packages may come from.
    pub repositories: &'a [String],
    /// The version of uv or renv.
    pub tool_version: &'a str,
    /// Set when the environment is private to a space.
    pub private_space_id: Option<SpaceId>,
    /// The image id the environment is built in (stage 4.3, C81). Only
    /// when there is one does the key have the part `platform.image`, so
    /// that the keys of kinds without images are unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<&'a str>,
    /// What only a Rust environment's key covers. Without it every key is
    /// what it was.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rust: Option<RustKey<'a>>,
    /// What only an Elixir environment's key covers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elixir: Option<ElixirKey<'a>>,
}

/// The parts of a Rust environment's key besides the common ones.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RustKey<'a> {
    /// The platform's C library: `glibc 2.39`, or `none`.
    pub libc: &'a str,
    /// The digest of the sources a build copies.
    pub source: &'a str,
    /// [`rust_cargo::Selection::canonical`].
    pub selection: &'a str,
    /// The vendor directory, or empty.
    pub vendor: &'a str,
    pub registries: &'a [String],
}

/// The parts of an Elixir environment's key besides the common ones. The
/// version of Elixir itself is [`KeyInput::tool_version`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ElixirKey<'a> {
    /// The platform's C library: `glibc 2.39`, or `none`.
    pub libc: &'a str,
    /// The digest of the sources a build copies.
    pub source: &'a str,
    /// The version of Erlang/OTP, and the directory it is in: the release
    /// contains a copy of it.
    pub otp: &'a str,
    pub erlang_path: &'a str,
    pub hex: &'a str,
    /// The SHA-256 of Rebar.
    pub rebar: &'a str,
    /// The name, the version and the SHA-256 of each asset tool.
    pub tools: &'a [[&'a str; 3]],
    /// The release to build, or empty.
    pub release: &'a str,
    /// The task that builds the assets, or empty.
    pub assets: &'a str,
}

/// The environment key: SHA-256, as lower-case hexadecimal, over the parts
/// of the input, each with its name and length so that no two inputs give
/// the same bytes.
pub fn environment_key(input: &KeyInput<'_>) -> String {
    let mut hasher = Sha256::new();
    let mut part = |name: &str, value: &str| {
        hasher.update(name.as_bytes());
        hasher.update([0]);
        hasher.update((value.len() as u64).to_be_bytes());
        hasher.update(value.as_bytes());
    };
    part("openseat-env", "1");
    part("kind", input.kind.as_str());
    part("procedure", &input.procedure_version.to_string());
    part("lockfile", input.lockfile_sha256);
    part("interpreter.version", input.interpreter_version);
    part("interpreter.path", input.interpreter_path);
    part("platform.os", &input.platform.os);
    part("platform.os_version", &input.platform.os_version);
    part("platform.arch", &input.platform.arch);
    if let Some(rust) = &input.rust {
        part("platform.libc", rust.libc);
    }
    if let Some(elixir) = &input.elixir {
        part("platform.libc", elixir.libc);
    }
    if let Some(image) = input.image {
        part("platform.image", image);
    }
    part("backend", input.backend);
    part("cache.strategy", &input.cache.strategy);
    part("cache.scope", &input.cache.scope);
    part("cache.generation", &input.cache.generation.to_string());
    part("repositories", &input.repositories.len().to_string());
    for repository in input.repositories {
        part("repository", repository);
    }
    part("tool", input.tool_version);
    part(
        "space",
        &input
            .private_space_id
            .map(|s| s.to_string())
            .unwrap_or_default(),
    );
    if let Some(rust) = &input.rust {
        part("source", rust.source);
        part("selection", rust.selection);
        part("vendor", rust.vendor);
        part("registries", &rust.registries.len().to_string());
        for registry in rust.registries {
            part("registry", registry);
        }
    }
    if let Some(elixir) = &input.elixir {
        part("source", elixir.source);
        part("erlang.version", elixir.otp);
        part("erlang.path", elixir.erlang_path);
        part("hex", elixir.hex);
        part("rebar", elixir.rebar);
        part("tools", &elixir.tools.len().to_string());
        for [name, version, sha256] in elixir.tools {
            part("tool.name", name);
            part("tool.version", version);
            part("tool.sha256", sha256);
        }
        part("release", elixir.release);
        part("assets", elixir.assets);
    }
    hex(&hasher.finalize())
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Whether `text` names an environment's tree: its key, and the number of
/// the claim that built it (C97).
fn is_key(text: &str) -> bool {
    openseat_types::paths::parse_tree_name(text).is_some()
}

/// The keys under a bare name (no claim number) that a build in place of
/// an earlier release left a note of, a tree set aside or a removal cut
/// off. No member builds under a bare name any more (C145, C147), so the
/// keys are no other member's build and may be put right on a shared
/// directory. No directory is an empty list.
fn bare_keys_to_heal(envs: &std::path::Path) -> std::io::Result<BTreeSet<String>> {
    let mut keys = BTreeSet::new();
    let entries = match std::fs::read_dir(envs) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(keys),
        Err(e) => return Err(e),
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let key = name
            .strip_prefix(".building-")
            .or_else(|| name.strip_prefix(".replaced-"))
            .or_else(|| name.strip_prefix(".removing-"));
        if let Some(key) =
            key.filter(|key| matches!(openseat_types::paths::parse_tree_name(key), Some((_, None))))
        {
            keys.insert(key.to_owned());
        }
    }
    Ok(keys)
}

/// What is stored with a finished environment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvRecord {
    pub key: String,
    pub kind: EnvKind,
    pub platform: Platform,
    pub interpreter: Interpreter,
    pub private_space_id: Option<SpaceId>,
    /// Milliseconds since the Unix epoch, UTC.
    pub built_at: i64,
}

/// Whether the key of an environment of this kind covers the platform's C
/// library (RS-33). Only then is a change of the C library a change of
/// platform: a Python or R environment is judged on `os`, `os_version` and
/// `arch` alone. The match has no `_` arm, so a new kind must choose.
pub fn kind_uses_libc(kind: EnvKind) -> bool {
    match kind {
        EnvKind::PythonUvLock | EnvKind::PythonPylock | EnvKind::RRenv => false,
        // A release holds the host's own build of Erlang.
        EnvKind::RustCargo | EnvKind::PrebuiltBinary | EnvKind::ElixirMix => true,
    }
}

/// Whether an environment was built for another platform than `now`. Such
/// an environment is not used; its spaces show `platform_changed`. The C
/// library the record holds is information: it counts only for a kind whose
/// key covers it ([`kind_uses_libc`]), and then only when the record has
/// one.
pub fn platform_changed(record: &EnvRecord, now: &Platform) -> bool {
    let then = &record.platform;
    then.os != now.os
        || then.os_version != now.os_version
        || then.arch != now.arch
        || (kind_uses_libc(record.kind)
            && then
                .libc
                .as_ref()
                .is_some_and(|libc| now.libc.as_ref() != Some(libc)))
}

/// What one Rust build may use: the keys of `[builds.rust]` with `memory`
/// and `cpu` taken from `[builds]` where it does not set them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RustLimits {
    /// One time limit for the fetch and the compile together.
    pub timeout: Duration,
    /// The processors the build may use; Cargo is told `--jobs` of its
    /// ceiling.
    pub cpu: f64,
    /// Bytes of memory.
    pub memory: u64,
    /// Bytes of disk for the scratch directory and the environment together.
    pub disk: u64,
}

impl Eq for RustLimits {}

impl Default for RustLimits {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(60 * 60),
            cpu: 4.0,
            memory: 8 << 30,
            disk: 20 << 30,
        }
    }
}

impl RustLimits {
    /// The jobs of one Cargo: the ceiling of the processors, at least one.
    pub fn jobs(&self) -> usize {
        (self.cpu.ceil().clamp(1.0, 65_535.0)) as usize
    }
}

/// What one Elixir build may use: the keys of `[builds.elixir]`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ElixirLimits {
    /// One time limit for the fetch and the compile together.
    pub timeout: Duration,
    /// The processors the build may use.
    pub cpu: f64,
    /// Bytes of memory.
    pub memory: u64,
    /// Bytes of disk for the scratch directory and the environment together.
    pub disk: u64,
}

impl Eq for ElixirLimits {}

impl Default for ElixirLimits {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(30 * 60),
            cpu: 4.0,
            memory: 4 << 30,
            disk: 10 << 30,
        }
    }
}

/// Server settings that builds need.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuildSettings {
    /// `tools.uv`: the uv binary the Hub runs.
    pub uv: PathBuf,
    /// `tools.renv_version`.
    pub renv_version: String,
    /// `repositories.allowed_hosts`.
    pub allowed_hosts: Vec<String>,
    /// `repositories.r`: the URL R packages come from.
    pub r_repository: String,
    /// `interpreters.python`.
    pub python: Vec<Interpreter>,
    /// `interpreters.r`.
    pub r: Vec<Interpreter>,
    /// `interpreters.rust`.
    pub rust: Vec<Interpreter>,
    /// `interpreters.elixir`.
    pub elixir: Vec<ElixirInterpreter>,
    /// `elixir.tools`.
    pub elixir_tools: Vec<ElixirTool>,
    /// `repositories.hex`.
    pub hex_repository: String,
    /// `repositories.cargo`.
    pub cargo_repository: String,
    /// The alternative registries the operator lists, besides crates.io.
    pub cargo_registries: Vec<cargo_lock::CargoRegistry>,
    /// The program Cargo asks for a private registry's token. Never set
    /// from the configuration: a test of the whole flow names its own.
    pub credential_shim: String,
    /// The ports that the proxy of a Rust or an Elixir build connects to. The
    /// Hub sets 443 alone; the others are for tests, which cannot bind that
    /// one. A port below 1024 other than 443 is refused.
    pub proxy_ports: Vec<u16>,
    /// The time limit of one build.
    pub timeout: Duration,
    /// How many builds may run at once on this server.
    pub max_concurrent: usize,
    /// How many of them may be Rust builds (`builds.rust.concurrent`).
    pub max_rust_concurrent: usize,
    /// What one Rust build may use (`[builds.rust]`).
    pub rust_limits: RustLimits,
    /// How many of all builds may be Elixir builds
    /// (`builds.elixir.concurrent`).
    pub max_elixir_concurrent: usize,
    /// What one Elixir build may use (`[builds.elixir]`).
    pub elixir_limits: ElixirLimits,
    /// The program that fetches the packages of an Elixir build and names
    /// its release. Where the packages put it; only a test names another.
    pub mix_program: PathBuf,
    /// The backend kind, which is part of every key.
    pub backend: String,
    /// Variables added to every build's environment by the operator, such
    /// as `SSL_CERT_FILE` at a site whose network inspects TLS. Never
    /// anything of a space.
    pub extra_env: BTreeMap<String, String>,
    /// Launch scripts written into every Python environment as its build
    /// ends, under `<env>/openseat/`: file name and text. They are part of
    /// the build because the finished tree is read-only, and on a backend
    /// with separate users is not the Hub's to change afterwards.
    pub python_scripts: Vec<(String, String)>,
    /// The same for every R environment.
    pub r_scripts: Vec<(String, String)>,
    /// `repositories.r_platform`: the distribution name a Package Manager
    /// repository serves pre-built packages under, such as `noble`.
    pub r_platform: String,
}

impl Default for BuildSettings {
    fn default() -> Self {
        Self {
            uv: PathBuf::from("/usr/lib/openseat/uv"),
            renv_version: "1.1.4".to_owned(),
            allowed_hosts: vec!["pypi.org".to_owned(), "files.pythonhosted.org".to_owned()],
            // No default: the operator names the repository.
            r_repository: String::new(),
            python: Vec::new(),
            r: Vec::new(),
            rust: Vec::new(),
            elixir: Vec::new(),
            elixir_tools: Vec::new(),
            hex_repository: openseat_types::config::DEFAULT_HEX_REPOSITORY.to_owned(),
            cargo_repository: openseat_types::config::DEFAULT_CARGO_REPOSITORY.to_owned(),
            cargo_registries: Vec::new(),
            credential_shim: openseat_types::podman::SHIM_PATH.to_owned(),
            proxy_ports: vec![443],
            timeout: Duration::from_secs(30 * 60),
            max_concurrent: 2,
            max_rust_concurrent: 1,
            rust_limits: RustLimits::default(),
            max_elixir_concurrent: 1,
            elixir_limits: ElixirLimits::default(),
            mix_program: PathBuf::from(MIX_PROGRAM),
            backend: "process".to_owned(),
            extra_env: BTreeMap::new(),
            python_scripts: Vec::new(),
            r_scripts: Vec::new(),
            r_platform: "noble".to_owned(),
        }
    }
}

/// One command of a build.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildStep {
    pub program: PathBuf,
    pub args: Vec<String>,
}

/// A build as commands: what a backend runs in its build sandbox. The
/// `process` backend runs them as plain child processes; a backend with a
/// sandbox runs the same commands inside it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuildJob {
    pub build_id: BuildId,
    /// What is being built, for a backend whose sandbox is set up from
    /// values and not from commands.
    pub kind: EnvKind,
    pub environment_key: String,
    pub interpreter: PathBuf,
    /// The loopback port of this build's proxy.
    pub proxy_port: u16,
    pub steps: Vec<BuildStep>,
    /// The whole environment of every step. Nothing is inherited.
    pub env: BTreeMap<String, String>,
    pub workdir: PathBuf,
    /// The file every step's output is appended to.
    pub log: PathBuf,
    /// The time limit of all steps together.
    pub timeout: Duration,
    /// The extra commands of the content type's plan, with their
    /// placeholders replaced. They run after `steps`, with the same
    /// variables and each one's own beneath them.
    pub extra: Vec<PlanStep>,
    /// The unpacked bundle the extra commands may read.
    pub bundle: Option<PathBuf>,
    /// The most the build may write to its scratch directory, in bytes of
    /// disk. Set for a Rust build only; the `process` backend measures it
    /// (`builds.rust.disk`), and the helper's `watch-disk` does on `systemd`.
    pub disk_limit: Option<u64>,
    /// What the `process` backend measures besides the scratch directory,
    /// and where it leaves the largest figure it saw.
    pub watch: Option<DiskWatch>,
    /// What a Rust build with a cache needs of its runner. `None` for every
    /// other build.
    pub cache: Option<JobCache>,
    /// What a sandbox that holds the commands needs of a Rust build: the
    /// phase, the toolchain and the selection. `None` for every other kind.
    pub rust: Option<openseat_types::helper_protocol::RustStart>,
    /// What a phase of an Elixir build needs besides, for a runner whose own
    /// helper starts it. `None` for every other kind.
    pub elixir: Option<openseat_types::helper_protocol::ElixirStart>,
}

/// What a job of a Rust build with a cache needs of a runner that has one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobCache {
    /// The directory of the crates unpacked for this build, the Hub's own.
    /// Every phase sees it read-only at [`CachePlaces::crates`] and is given
    /// `--config <there>/config.toml`, and the fetch has no `--target`. The
    /// Hub writes the file again between the phases. What is in the directory
    /// counts for the build's limit of the disk. `None` for a vendored build.
    pub crates: Option<PathBuf>,
    /// Whether the `target` directory may be kept after the build. Ask it when
    /// the compile has succeeded: it is decided right before the compile.
    pub target_lasts: Flag,
    /// The kept `target` directory this build may take, and where its own is
    /// kept. `None` for a build of the scope `private`.
    pub target: Option<JobTarget>,
}

/// A kept `target` directory. The Hub derives all of it: the space is the one
/// that the build is for, and never comes from the bundle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobTarget {
    pub space: SpaceId,
    /// See [`rust_cargo::target_slot`].
    pub slot: String,
    /// The generation that is part of the slot. The directory is kept only
    /// while it is the space's.
    pub generation: u64,
    /// The directory of vendored crates in the project, whose files keep the
    /// one time they have: their digest is in the slot.
    pub fixed: Option<PathBuf>,
    /// The packages of the lockfile that the project itself holds, and where
    /// this build begins in its log: see [`JobTarget::only_its_own_failed`].
    pub own: Arc<BTreeSet<String>>,
    pub log_from: u64,
    /// Set by the runner when it gave the build a kept directory.
    pub taken: Flag,
    /// Set by the runner when it could not begin for what it took, or may have
    /// taken: the build is made without a cache.
    pub spoiled: Flag,
}

/// Asked right before a `target` directory is kept: is this generation still
/// the space's? A clearing of the cache raises it, and a build that began
/// before must leave nothing. No answer is "no".
pub type StillCurrent = Arc<dyn Fn(SpaceId, u64) -> BoxFuture<'static, bool> + Send + Sync>;

/// Something found out during a build, which starts as `false`.
#[derive(Clone, Debug, Default)]
pub struct Flag(Arc<AtomicBool>);

impl Flag {
    pub fn set(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn get(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

impl PartialEq for Flag {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for Flag {}

/// Where the commands of a Rust build with a cache see its directories. Cargo
/// compiles everything again when one of the two paths is another one than in
/// the build before, so a runner gives the same two to every build.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachePlaces {
    /// The scratch directory.
    pub scratch: PathBuf,
    /// The directory of the unpacked crates.
    pub crates: PathBuf,
}

/// The largest size a build's directories had at one of the measures.
#[derive(Clone, Debug, Default)]
pub struct Peak(pub Arc<AtomicU64>);

impl PartialEq for Peak {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for Peak {}

/// The environment directory a build's disk measure counts with the scratch
/// directory (`builds.rust.disk` is for both), and the peak it saw.
#[derive(Clone, Debug)]
pub struct DiskWatch {
    pub environment: PathBuf,
    pub peak: Peak,
    /// Whether the disk a directory is on is too full; a test puts its own.
    pub low: fn(&Path) -> bool,
}

impl PartialEq for DiskWatch {
    fn eq(&self, other: &Self) -> bool {
        self.environment == other.environment && self.peak == other.peak
    }
}

impl Eq for DiskWatch {}

impl DiskWatch {
    pub fn new(environment: PathBuf, peak: Peak) -> Self {
        Self {
            environment,
            peak,
            low: disk_is_low,
        }
    }
}

/// The free space below which a build is stopped: 1 GiB or 5 % of the
/// disk, whichever is smaller (the helper's rule).
pub fn reserve_for(total: u64) -> u64 {
    (1u64 << 30).min(total / 20)
}

/// Whether the disk `dir` is on has less free than its reserve.
#[allow(clippy::useless_conversion)] // the fields are not `u64` on every platform
pub fn disk_is_low(dir: &Path) -> bool {
    let Ok(stat) = rustix::fs::statvfs(dir) else {
        return false;
    };
    let unit = u64::from(stat.f_frsize);
    let free = stat.f_bavail.saturating_mul(unit);
    free < reserve_for(stat.f_blocks.saturating_mul(unit))
}

/// Gives a planned environment the extra build steps of a plan.
///
/// Steps read the bundle, so what they leave in the environment belongs
/// to that bundle: the key is made anew from the key without steps, the
/// space, the bundle and every step, and the environment is private to
/// the space (core specification, section 7). Without steps the spec is
/// returned as it is, with the key every release has computed.
/// A Rust or an Elixir environment is the Hub's own build, and an uploaded
/// program is not built at all: none of them takes steps.
pub fn refuse_steps_for_programs(plan: &EnvironmentPlan, steps: &[PlanStep]) -> Result<()> {
    let why = match plan {
        EnvironmentPlan::PythonUv { .. } | EnvironmentPlan::RRenv { .. } => return Ok(()),
        EnvironmentPlan::RustCargo { .. } => {
            "rust_cargo() takes no build steps; the build is the Hub's"
        }
        EnvironmentPlan::PrebuiltBinary { .. } => {
            "prebuilt_binary() takes no build steps; the program is not built here"
        }
        EnvironmentPlan::ElixirMix { .. } => {
            "elixir_mix() takes no build steps; the build is the Hub's"
        }
    };
    if steps.is_empty() {
        return Ok(());
    }
    Err(Error::new(ErrorCode::PlanScriptError, why))
}

/// What a plan with an uploaded program is answered on a backend that runs
/// none and where the file was not checked, and at every start a stored
/// version whose program no Hub checked.
pub fn uploaded_program_refused() -> Error {
    Error::new(
        ErrorCode::PlanToolUnavailable,
        "this release does not run an uploaded program here",
    )
}

/// Refuses, on a backend of a `kind` that neither builds Rust or Elixir nor
/// runs an uploaded program, a plan whose environment is one program (RS-32,
/// EL-20).
pub(crate) fn refuse_programs(plan: &EnvironmentPlan, kind: &str) -> Result<()> {
    match plan {
        EnvironmentPlan::PythonUv { .. } | EnvironmentPlan::RRenv { .. } => Ok(()),
        EnvironmentPlan::RustCargo { .. } => Err(rust_cargo::rust_refused(kind)),
        EnvironmentPlan::PrebuiltBinary { .. } => Err(uploaded_program_refused()),
        EnvironmentPlan::ElixirMix { .. } => Err(elixir_mix::elixir_refused(kind)),
    }
}

pub fn with_steps(
    mut spec: EnvironmentSpec,
    steps: &[PlanStep],
    bundle_dir: &Path,
    bundle: &str,
) -> EnvironmentSpec {
    if steps.is_empty() {
        return spec;
    }
    let mut hasher = Sha256::new();
    let mut part = |name: &str, value: &str| {
        hasher.update(name.as_bytes());
        hasher.update([0]);
        hasher.update((value.len() as u64).to_be_bytes());
        hasher.update(value.as_bytes());
    };
    part("openseat-env-steps", "1");
    part("base", &spec.key);
    part("space", &spec.space_id.to_string());
    part("bundle", bundle);
    part("steps", &steps.len().to_string());
    for step in steps {
        part("arguments", &step.command.len().to_string());
        for argument in &step.command {
            part("argument", argument);
        }
        part("variables", &step.env.len().to_string());
        for (name, value) in &step.env {
            part("name", name);
            part("value", value);
        }
    }
    spec.key = hex(&hasher.finalize());
    spec.private_space_id = Some(spec.space_id);
    spec.steps = steps.to_vec();
    spec.bundle = Some(bundle_dir.to_path_buf());
    spec
}

/// The line written to a build's log before an extra step. A publisher
/// reads the log, and a step's command is the operator's text: the line
/// names the program only.
pub(crate) fn step_mark(n: usize, total: usize, command: &[String]) -> String {
    format!(
        "{}{n} of {total} of the content type: {}",
        openseat_types::helper_protocol::BUILD_STEP_MARK,
        openseat_types::helper_protocol::step_program_name(command)
    )
}

/// How a build's commands ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BuildOutcome {
    Succeeded,
    /// A step ended with a failure. `step` counts from 0.
    Failed {
        step: usize,
        code: Option<i32>,
    },
    TimedOut,
    /// The build wrote more than its disk limit and was stopped.
    DiskLimit {
        step: usize,
    },
    /// The disk the build works on had less free than its reserve, and the
    /// build was stopped (or not begun): the operator's to put right.
    DiskLow {
        step: usize,
    },
    /// The build was ended for want of memory.
    OutOfMemory {
        step: usize,
    },
}

impl BuildOutcome {
    /// The outcome of a phase of a two-phase build, whose steps are counted
    /// on from `first`: 0 for the fetch, which has one step, and 1 for the
    /// compile.
    fn counted_from(self, first: usize) -> Self {
        match self {
            BuildOutcome::Failed { step, code } => BuildOutcome::Failed {
                step: first + step,
                code,
            },
            BuildOutcome::DiskLimit { step } => BuildOutcome::DiskLimit { step: first + step },
            BuildOutcome::DiskLow { step } => BuildOutcome::DiskLow { step: first + step },
            BuildOutcome::OutOfMemory { step } => BuildOutcome::OutOfMemory { step: first + step },
            other => other,
        }
    }

    /// A stop for disk or memory as the failure of its step with no code,
    /// for the callers that know no more about it.
    fn plain(self) -> Self {
        match self {
            BuildOutcome::DiskLimit { step }
            | BuildOutcome::DiskLow { step }
            | BuildOutcome::OutOfMemory { step } => BuildOutcome::Failed { step, code: None },
            other => other,
        }
    }
}

/// How often the `process` backend measures a build's scratch directory.
static DISK_MEASURE_MS: AtomicU64 = AtomicU64::new(15_000);

fn disk_interval() -> Duration {
    Duration::from_millis(DISK_MEASURE_MS.load(Ordering::Relaxed))
}

/// The size of every file beneath `dir`, in bytes on the disk
/// (`st_blocks * 512`), without following links and without leaving the
/// file system. The same sum, by the same walk, as the helper's
/// `watch-disk` takes: by directory handle, so that no path is too long,
/// and every error but a name that is gone makes the size `u64::MAX`.
/// A directory of the Hub's own user without the modes to read it is
/// given `u+rwx` first.
pub(crate) fn measure_tree(dir: &Path) -> u64 {
    measure_with(dir, &mut || {}, &mut || {})
}

/// [`measure_tree`], with `between` called after each directory entry is
/// looked at and before it is opened, and `listed` called after a directory's
/// names are read and before the first is looked at, where a test changes
/// the tree.
///
/// An entry that was a directory and is a link or a file when it is looked
/// at again makes the measure unsettled: something swaps it while the walk
/// runs. So does an entry whose type differs between the directory's listing
/// and its status. The inode is not held to the listing: a compiler replaces
/// files by renaming over them all the time, and a changed inode says
/// nothing of a directory hidden from the walk. The whole tree is then walked once more at once. A swap that
/// happened once passes; the measure that is unsettled twice is over the
/// limit, as a swap in a loop is the only way to hide a tree from a walk.
fn measure_with(dir: &Path, between: &mut dyn FnMut(), listed: &mut dyn FnMut()) -> u64 {
    use rustix::fs::CWD;
    let me = rustix::process::geteuid().as_raw();
    for _ in 0..2 {
        let root = match open_directory(CWD, dir.as_os_str(), me) {
            Ok(Some(fd)) => fd,
            Ok(None) => return 0,
            Err(_) => return u64::MAX,
        };
        let Ok(stat) = rustix::fs::fstat(&root) else {
            return u64::MAX;
        };
        let mut total = 0u64;
        let mut unsettled = false;
        match walk(
            root,
            stat.st_dev,
            me,
            &mut total,
            &mut unsettled,
            (&mut *between, &mut *listed),
        ) {
            Ok(()) if !unsettled => return total,
            Ok(()) => {}
            Err(()) => return u64::MAX,
        }
    }
    u64::MAX
}

/// Why a directory could not be opened.
#[derive(Debug, PartialEq, Eq)]
enum Open {
    /// It is a link or a file now: it was a directory when its name was
    /// read, and something changed it since. Looked at once more.
    Swapped,
    /// Anything else, even after its own owner's modes were widened.
    Failed,
}

/// Opens a directory by name without following a link. `Ok(None)`: it is
/// gone.
fn open_directory(
    parent: impl rustix::fd::AsFd,
    name: &std::ffi::OsStr,
    me: u32,
) -> std::result::Result<Option<rustix::fd::OwnedFd>, Open> {
    use rustix::fs::{Mode, OFlags, openat};
    use rustix::io::Errno;
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    match openat(&parent, name, flags, Mode::empty()) {
        Ok(fd) => Ok(Some(fd)),
        Err(Errno::NOENT) => Ok(None),
        Err(Errno::LOOP | Errno::NOTDIR) => Err(Open::Swapped),
        Err(Errno::ACCESS) => {
            // Its owner may widen it: look at it without reading it.
            let path_flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let held =
                openat(&parent, name, path_flags, Mode::empty()).map_err(|_| Open::Failed)?;
            let stat = rustix::fs::fstat(&held).map_err(|_| Open::Failed)?;
            if stat.st_uid != me {
                return Err(Open::Failed);
            }
            let through = format!("/proc/self/fd/{}", std::os::fd::AsRawFd::as_raw_fd(&held));
            let mode = Mode::from_raw_mode(stat.st_mode & 0o7777) | Mode::RWXU;
            rustix::fs::chmodat(
                rustix::fs::CWD,
                through.as_str(),
                mode,
                rustix::fs::AtFlags::empty(),
            )
            .map_err(|_| Open::Failed)?;
            openat(&parent, name, flags, Mode::empty())
                .map(Some)
                .map_err(|_| Open::Failed)
        }
        Err(_) => Err(Open::Failed),
    }
}

/// Adds the size of everything beneath the open directory `fd`.
fn walk(
    fd: rustix::fd::OwnedFd,
    device: u64,
    me: u32,
    total: &mut u64,
    unsettled: &mut bool,
    hooks: (&mut dyn FnMut(), &mut dyn FnMut()),
) -> std::result::Result<(), ()> {
    let (between, listed) = hooks;
    use rustix::fs::{AtFlags, Dir, FileType, Mode, fchmod, fstat, statat};
    use rustix::io::Errno;
    let stat = fstat(&fd).map_err(|_| ())?;
    if stat.st_uid == me && stat.st_mode & 0o700 != 0o700 {
        let widened = Mode::from_raw_mode(stat.st_mode & 0o7777) | Mode::RWXU;
        fchmod(&fd, widened).map_err(|_| ())?;
    }
    // The names first, so that one descriptor per level stays open.
    let mut names = Vec::new();
    {
        let mut dir = Dir::read_from(&fd).map_err(|_| ())?;
        while let Some(entry) = dir.read() {
            let entry = entry.map_err(|_| ())?;
            let name = entry.file_name().to_bytes();
            if name != b"." && name != b".." {
                // What the listing says of the entry is kept, to be held
                // against its status.
                names.push((
                    std::ffi::OsString::from(
                        <std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(name),
                    ),
                    entry.file_type(),
                ));
            }
        }
    }
    listed();
    for (name, listed_type) in names {
        // An entry that turns into a link or a file between its name being
        // read and its being opened is looked at once more, so that a build
        // that swaps directories does not stop by chance.
        for attempt in 0..2 {
            let stat = match statat(&fd, name.as_os_str(), AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) => stat,
                Err(Errno::NOENT) => break,
                Err(_) => return Err(()),
            };
            if stat.st_dev != device {
                break;
            }
            // The listing and the status disagree: the entry was replaced
            // between the two.
            let now = FileType::from_raw_mode(stat.st_mode);
            let kind_changed = listed_type != FileType::Unknown && listed_type != now;
            if kind_changed && attempt == 0 {
                *unsettled = true;
            }
            let size = u64::try_from(stat.st_blocks)
                .unwrap_or(0)
                .saturating_mul(512);
            if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
                if attempt == 1 {
                    // A directory a moment ago.
                    *unsettled = true;
                } else {
                    *total = total.saturating_add(size);
                }
                break;
            }
            between();
            match open_directory(&fd, name.as_os_str(), me) {
                Ok(Some(child)) => {
                    *total = total.saturating_add(size);
                    walk(
                        child,
                        device,
                        me,
                        total,
                        unsettled,
                        (&mut *between, &mut *listed),
                    )?;
                    break;
                }
                Ok(None) => break,
                Err(Open::Swapped) if attempt == 0 => {}
                Err(Open::Swapped) => {
                    *unsettled = true;
                    break;
                }
                Err(_) => return Err(()),
            }
        }
    }
    Ok(())
}

/// The scratch directory of a build: the parent of its `project/`
/// directory, else the working directory.
fn scratch_of(workdir: &Path) -> &Path {
    match workdir.file_name() {
        Some(name) if name == "project" => workdir.parent().unwrap_or(workdir),
        _ => workdir,
    }
}

/// Runs the commands of a build somewhere.
pub trait BuildRunner: Send + Sync {
    fn run(&self, job: &BuildJob) -> impl Future<Output = Result<BuildOutcome>> + Send;

    /// Whether the build runs as a user of its own, in a scratch directory
    /// that is not the Hub's to write: the Hub then cannot write the Cargo
    /// configuration again between the two phases, and the runner's own
    /// unit installs the program, which its `finish_build` hands over.
    fn sandboxed(&self) -> bool {
        false
    }

    /// Whether the runner can keep a registry's token from the build's own
    /// code: true for a runner that gives it to the fetch step alone, as a
    /// credential of a unit. A runner that cannot is never given a build
    /// whose registry needs a token.
    fn keeps_secrets_from_builds(&self) -> bool {
        false
    }

    /// Where the build's proxy must listen for this runner: `None` for a
    /// loopback TCP port, which is all a runner without a sandbox can
    /// use; a path for a Unix socket, for a runner whose builds have no
    /// network and reach the proxy through that socket alone.
    fn proxy_socket(&self, _build: BuildId) -> Option<PathBuf> {
        None
    }

    /// Where a Rust build with a cache sees its directories, in both phases.
    /// `None`, the default: this runner's builds have no cache, and one that
    /// was asked for is left out. An error is the same, and its message goes
    /// into the build's log.
    fn cache_places(&self, _build: BuildId) -> BoxFuture<'_, Result<Option<CachePlaces>>> {
        Box::pin(async { Ok(None) })
    }

    /// Copies the archives that the fetch phase of `build` downloaded to
    /// [`Layout::cargo_incoming`], under any names. Called between the two
    /// phases, before code of the project runs. The Hub looks at what is there
    /// and removes the directory; an error is a line of the build's log.
    fn collect_crates(&self, _build: BuildId) -> BoxFuture<'_, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Discards what a build of `key` left at the key's place that is
    /// still the build's own: stops the build `build` if it still runs,
    /// then removes the tree it wrote. The Hub removes the rest itself
    /// afterwards. The future owns what it needs, as it also runs from a
    /// task after a cancelled build. Succeeds when there is nothing. A
    /// runner whose builds write as the Hub's own user has nothing to do.
    fn discard(&self, key: &str, build: BuildId) -> BoxFuture<'static, Result<()>> {
        let _ = (key, build);
        Box::pin(async { Ok(()) })
    }

    /// Runs the two phases of a Rust or an Elixir build: `fetch` (when there
    /// is one), then `close`, which ends the build's proxy, then `compile`. A
    /// failure of `fetch` is `Failed { step: 0, .. }` and `compile` is not
    /// run; a failure of a step of `compile` is `Failed { step, .. }` with
    /// its place in `compile.steps` and one more. A runner that builds
    /// neither refuses.
    fn run_two_phases(
        &self,
        fetch: Option<&BuildJob>,
        compile: &BuildJob,
        close: BoxFuture<'_, Result<()>>,
    ) -> impl Future<Output = Result<BuildOutcome>> + Send {
        let _ = (fetch, compile, close);
        async {
            Err(Error::new(
                ErrorCode::PlanToolUnavailable,
                "this backend does not build Rust or Elixir environments",
            ))
        }
    }

    /// Runs the command of a resolution (stage 3b): `job.steps` is
    /// [`python_uv::resolve_steps`], which writes `pylock.toml` into the
    /// directory of `job.environment_key`. The runner makes that
    /// directory; on success the file is there, readable by the Hub.
    /// A runner without resolutions refuses.
    fn resolve(
        &self,
        job: &BuildJob,
        python_version: &str,
    ) -> impl Future<Output = Result<BuildOutcome>> + Send {
        let _ = (job, python_version);
        async {
            Err(Error::new(
                ErrorCode::RestorePackageBuildFailed,
                "this backend cannot choose package versions",
            ))
        }
    }
}

/// A task that ends when its owner is dropped: the follower of a build's
/// log must not outlive a build whose caller gave up.
pub(crate) struct AbortOnDrop(Option<tokio::task::JoinHandle<()>>);

impl AbortOnDrop {
    pub(crate) fn spawn(work: impl Future<Output = ()> + Send + 'static) -> Self {
        Self(Some(tokio::spawn(work)))
    }

    pub(crate) async fn stop(mut self) {
        if let Some(task) = self.0.take() {
            task.abort();
            let _ = task.await;
        }
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(task) = self.0.take() {
            task.abort();
        }
    }
}

/// The key of a resolution's output directory: never the key of an
/// environment, and the same for one id at every attempt, so that what a
/// crash left can be found again.
pub fn resolve_key(id: BuildId) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"openseat-resolve\0");
    hasher.update(id.to_string().as_bytes());
    hex(&hasher.finalize())
}

/// A Python resolution (stage 3b): the package file of a bundle that came
/// without a lockfile, to be turned into a `pylock.toml` in a build
/// sandbox.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolveRequest {
    /// Names the scratch and output directories, the log and the unit.
    /// The deployment's own id, so that a restart finds what is left.
    pub id: BuildId,
    /// The package file's text: requirement lines and comments only
    /// (`openseat_types::requirements`).
    pub requirements: String,
    /// The wanted Python version, matched against `interpreters.python`
    /// by the rule of every build.
    pub python: String,
}

/// What a resolution made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resolved {
    /// The `pylock.toml`, checked as any lockfile of a build is.
    pub lockfile: String,
    /// The interpreter the versions were chosen for.
    pub interpreter: Interpreter,
}

/// Where the packages of a release put `openseat-mix`.
pub const MIX_PROGRAM: &str = "/usr/lib/openseat/openseat-mix";

/// Runs a build as plain child processes of the Hub: no sandbox, the Hub's
/// user, the Hub's network. Only the `process` backend uses it.
#[derive(Clone, Copy, Debug, Default)]
pub struct LocalRunner;

impl BuildRunner for LocalRunner {
    async fn resolve(&self, job: &BuildJob, _python_version: &str) -> Result<BuildOutcome> {
        self.resolve_local(job).await
    }

    async fn run_two_phases(
        &self,
        fetch: Option<&BuildJob>,
        compile: &BuildJob,
        close: BoxFuture<'_, Result<()>>,
    ) -> Result<BuildOutcome> {
        // One deadline for both phases: the compile has what is left.
        let deadline = Instant::now() + fetch.map_or(compile.timeout, |f| f.timeout);
        if let Some(fetch) = fetch {
            match self.run(fetch).await?.counted_from(0) {
                BuildOutcome::Succeeded => {}
                other => {
                    // The proxy is stopped by the caller, which holds it.
                    drop(close);
                    return Ok(other);
                }
            }
        }
        close.await?;
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(BuildOutcome::TimedOut);
        }
        let mut compile = compile.clone();
        compile.timeout = compile.timeout.min(left);
        Ok(self.run(&compile).await?.counted_from(1))
    }

    async fn run(&self, job: &BuildJob) -> Result<BuildOutcome> {
        let deadline = Instant::now() + job.timeout;
        // The procedure's commands, then the plan's own.
        let own = job.steps.iter().map(|step| (step.clone(), None));
        let extra = job.extra.iter().enumerate().filter_map(|(n, step)| {
            let (program, args) = step.command.split_first()?;
            let command = BuildStep {
                program: PathBuf::from(program),
                args: args.to_vec(),
            };
            Some((command, Some((n + 1, step))))
        });
        let all: Vec<(BuildStep, Option<(usize, &PlanStep)>)> = own.chain(extra).collect();
        for (n, (step, plan_step)) in all.iter().enumerate() {
            // A Rust or an Elixir build shows the program's name, not where
            // the operator keeps the toolchain; an Elixir build no place of
            // the Hub's either.
            let last_part = |text: &str| {
                Path::new(text)
                    .file_name()
                    .map_or_else(|| text.to_owned(), |n| n.to_string_lossy().into_owned())
            };
            let elixir = job.kind == EnvKind::ElixirMix;
            let program = step.program.display().to_string();
            let program = if elixir || job.kind == EnvKind::RustCargo {
                last_part(&program)
            } else {
                program
            };
            let args = step.args.iter().map(|arg| {
                if elixir && arg.starts_with('/') {
                    last_part(arg)
                } else {
                    arg.clone()
                }
            });
            let shown = std::iter::once(program)
                .chain(args)
                .collect::<Vec<_>>()
                .join(" ");
            let mut variables = BTreeMap::new();
            if let Some((number, plan_step)) = plan_step {
                logs::append_line(
                    &job.log,
                    &step_mark(*number, job.extra.len(), &plan_step.command),
                )
                .map_err(|e| io_error("cannot write the build log", &e))?;
                // A step's own variables, beneath the build's.
                variables.extend(plan_step.env.clone());
            }
            variables.extend(job.env.clone());
            // The command of a step of the content type is not written
            // out: the mark above names its program.
            if plan_step.is_none() {
                logs::append_line(&job.log, &format!("$ {shown}"))
                    .map_err(|e| io_error("cannot write the build log", &e))?;
            }
            let open_log = || {
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(&job.log)
                    .map_err(|e| io_error("cannot open the build log", &e))
            };
            let mut child = tokio::process::Command::new(&step.program)
                .args(&step.args)
                .env_clear()
                .envs(&variables)
                .current_dir(&job.workdir)
                .stdin(Stdio::null())
                .stdout(open_log()?)
                .stderr(open_log()?)
                .process_group(0)
                .spawn()
                .map_err(|e| {
                    if elixir && let Some(error) = elixir_mix::not_installed(&step.program, &e) {
                        return error;
                    }
                    Error::new(
                        ErrorCode::RestorePackageBuildFailed,
                        format!(
                            "cannot run `{}`: {e}. Check `tools` and `interpreters` in the \
                             server configuration",
                            step.program.display()
                        ),
                    )
                })?;
            // If the caller gives up, the build's processes must not stay.
            let mut guard =
                KillGroupOnDrop::new(child.id().and_then(|pid| i32::try_from(pid).ok()));
            // Erlang gives each program it starts a session of its own, which
            // the group's end does not reach. They have the build's home.
            if elixir && let Some(home) = variables.get("HOME") {
                guard = guard.with_home(home);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            let ended = {
                let waiting = tokio::time::timeout(left, child.wait());
                tokio::pin!(waiting);
                let mut ticker = tokio::time::interval(disk_interval());
                ticker.tick().await;
                loop {
                    tokio::select! {
                        ended = &mut waiting => break Ok(ended),
                        _ = ticker.tick(), if job.disk_limit.is_some() => {
                            let limit = job.disk_limit.unwrap_or(u64::MAX);
                            let scratch = scratch_of(&job.workdir).to_path_buf();
                            let watch = job.watch.clone();
                            let crates = job.cache.as_ref().and_then(|c| c.crates.clone());
                            let (size, low) = tokio::task::spawn_blocking(move || {
                                let mut size = measure_tree(&scratch);
                                if let Some(crates) = &crates {
                                    size = size.saturating_add(measure_tree(crates));
                                }
                                let mut low = disk_is_low(&scratch);
                                if let Some(watch) = &watch {
                                    size = size.saturating_add(measure_tree(&watch.environment));
                                    low = (watch.low)(&scratch);
                                    // The environment's disk too, which may be
                                    // another one: its directory may not be
                                    // made yet, so its parent is looked at.
                                    let place = watch
                                        .environment
                                        .parent()
                                        .unwrap_or(&watch.environment);
                                    low = low || (watch.low)(place);
                                }
                                (size, low)
                            })
                            .await
                            .unwrap_or((0, false));
                            if let Some(watch) = &job.watch {
                                watch.peak.0.fetch_max(size, Ordering::Relaxed);
                            }
                            if low {
                                break Err(None);
                            }
                            if size > limit {
                                break Err(Some(size));
                            }
                        }
                    }
                }
            };
            let ended = match ended {
                Ok(ended) => ended,
                Err(size) => {
                    guard.kill_now();
                    let _ = child.wait().await;
                    guard.disarm();
                    let limit = job.disk_limit.unwrap_or(0);
                    let gib = if limit.is_multiple_of(1 << 30) {
                        (limit >> 30).to_string()
                    } else {
                        format!("{:.1}", limit as f64 / (1u64 << 30) as f64)
                    };
                    let low = size.is_none();
                    let key = if elixir {
                        "builds.elixir.disk"
                    } else {
                        "builds.rust.disk"
                    };
                    let line = if size.is_none() {
                        "openseat: the disk has too little free space (less than 1 GiB or \
                         5 %); the build is stopped"
                            .to_owned()
                    } else if size == Some(u64::MAX) {
                        "openseat: a directory of the build could not be read, so its size is not \
                     known; it is stopped"
                            .to_owned()
                    } else {
                        format!(
                            "openseat: the build wrote more than {gib} GiB ({key}); it is stopped"
                        )
                    };
                    let _ = logs::append_line(&job.log, &line);
                    if low {
                        return Ok(BuildOutcome::DiskLow { step: n });
                    }
                    return Ok(BuildOutcome::DiskLimit { step: n });
                }
            };
            match ended {
                Ok(Ok(status)) => {
                    // Processes the step left behind go with it.
                    guard.kill_now();
                    guard.disarm();
                    if !status.success() {
                        return Ok(BuildOutcome::Failed {
                            step: n,
                            code: status.code(),
                        });
                    }
                }
                Ok(Err(e)) => return Err(io_error("cannot wait for the build", &e)),
                Err(_) => {
                    guard.kill_now();
                    let _ = child.wait().await;
                    guard.disarm();
                    return Ok(BuildOutcome::TimedOut);
                }
            }
        }
        Ok(BuildOutcome::Succeeded)
    }
}

impl LocalRunner {
    /// [`BuildRunner::resolve`] for the `process` backend: the output
    /// directory is made, then the command runs as a child process.
    async fn resolve_local(&self, job: &BuildJob) -> Result<BuildOutcome> {
        let dir = job
            .steps
            .first()
            .and_then(|step| step.args.last())
            .map(PathBuf::from)
            .and_then(|out| out.parent().map(Path::to_path_buf))
            .ok_or_else(|| Error::new(ErrorCode::RequestInvalid, "a resolution names no output"))?;
        std::fs::create_dir_all(&dir)
            .map_err(|e| io_error("cannot create the resolution's output directory", &e))?;
        self.run(job).await
    }
}

/// The turns of environment builds and resolutions: at most so many at
/// once. Clones share the turns, so that every backend's builder of a Hub
/// can count against one `builds.concurrent`.
#[derive(Clone, Debug)]
pub struct BuildSlots {
    all: Arc<tokio::sync::Semaphore>,
    rust: Arc<tokio::sync::Semaphore>,
    elixir: Arc<tokio::sync::Semaphore>,
}

/// Whose turn a build takes besides one of all builds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnKind {
    /// None: the build is limited by `builds.concurrent` alone.
    Common,
    /// One of `builds.rust.concurrent`.
    Rust,
    /// One of `builds.elixir.concurrent`.
    Elixir,
}

/// A turn at building, held until the build has ended.
pub(crate) struct Turn<'a> {
    _own: Option<tokio::sync::SemaphorePermit<'a>>,
    _all: tokio::sync::SemaphorePermit<'a>,
}

impl BuildSlots {
    /// `count` turns; at least one. One of them at a time may be a Rust
    /// build's, and one an Elixir build's.
    pub fn new(count: usize) -> Self {
        Self::with_rust(count, 1)
    }

    /// `count` turns of all builds, of which `rust` at most go to Rust
    /// builds; both at least one. One at a time may be an Elixir build's.
    pub fn with_rust(count: usize, rust: usize) -> Self {
        Self::with_kinds(count, rust, 1)
    }

    fn with_kinds(count: usize, rust: usize, elixir: usize) -> Self {
        Self {
            all: Arc::new(tokio::sync::Semaphore::new(count.max(1))),
            rust: Arc::new(tokio::sync::Semaphore::new(rust.max(1))),
            elixir: Arc::new(tokio::sync::Semaphore::new(elixir.max(1))),
        }
    }

    /// The turns `builds.concurrent`, `builds.rust.concurrent` and
    /// `builds.elixir.concurrent` give.
    pub fn for_settings(settings: &BuildSettings) -> Self {
        Self::with_kinds(
            settings.max_concurrent,
            settings.max_rust_concurrent,
            settings.max_elixir_concurrent,
        )
    }

    /// Whether the two share their turns.
    pub fn shared_with(&self, other: &BuildSlots) -> bool {
        Arc::ptr_eq(&self.all, &other.all)
            && Arc::ptr_eq(&self.rust, &other.rust)
            && Arc::ptr_eq(&self.elixir, &other.elixir)
    }

    /// How many turns are free now.
    pub fn available(&self) -> usize {
        self.all.available_permits()
    }

    /// How many turns of Rust builds are free now.
    pub fn available_rust(&self) -> usize {
        self.rust.available_permits()
    }

    /// How many turns of Elixir builds are free now.
    pub fn available_elixir(&self) -> usize {
        self.elixir.available_permits()
    }

    /// Waits for a turn of a build of no kind with turns of its own, held by
    /// the permit. The builds of the images, which build neither Rust nor
    /// Elixir, take theirs here.
    pub(crate) async fn take_owned(
        &self,
    ) -> std::result::Result<tokio::sync::OwnedSemaphorePermit, tokio::sync::AcquireError> {
        Arc::clone(&self.all).acquire_owned().await
    }

    /// Waits for a turn. A Rust or an Elixir build takes the turn of its kind
    /// first, so that one that waits for it does not hold a turn of the
    /// others.
    pub(crate) async fn take(&self, kind: TurnKind) -> Result<Turn<'_>> {
        let shutting_down =
            |_| Error::new(ErrorCode::DeployInterrupted, "the Hub is shutting down");
        let own = match kind {
            TurnKind::Common => None,
            TurnKind::Rust => Some(&self.rust),
            TurnKind::Elixir => Some(&self.elixir),
        };
        let own = match own {
            Some(turns) => Some(turns.acquire().await.map_err(shutting_down)?),
            None => None,
        };
        let all = self.all.acquire().await.map_err(shutting_down)?;
        Ok(Turn {
            _own: own,
            _all: all,
        })
    }
}

/// The plan of an environment inside an image (stage 4.3, C81), as a kind
/// with images makes it: the interpreter is chosen among the image's
/// (`image.interpreters`), the platform is the image's, the image's id is
/// in the key, and uv is the image's own (its tool `uv`, whose version the
/// image's id fixes). Then the plan's steps ([`with_steps`]).
///
/// A Python environment in an image without the tool `uv` is refused
/// with `backend.image_unusable`.
#[allow(clippy::too_many_arguments)]
pub fn plan_on_image(
    layout: &Layout,
    settings: &BuildSettings,
    plan: &EnvironmentPlan,
    bundle_dir: &Path,
    space: SpaceId,
    steps: &[PlanStep],
    bundle: &str,
    image: &crate::backend::ImageUse,
) -> Result<EnvironmentSpec> {
    let mut settings = settings.clone();
    let own = |list: &[openseat_types::config::Interpreter]| {
        list.iter()
            .map(|i| crate::backend::Interpreter {
                version: i.version.clone(),
                path: i.path.clone(),
            })
            .collect::<Vec<_>>()
    };
    settings.python = own(&image.interpreters.python);
    settings.r = own(&image.interpreters.r);
    if let Some(r_platform) = &image.r_platform {
        settings.r_platform = r_platform.clone();
    }
    let uv_version = match (plan, image.tools.get("uv")) {
        (EnvironmentPlan::PythonUv { .. }, None) => {
            return Err(Error::new(
                ErrorCode::BackendImageUnusable,
                "the image has no tool `uv`, which builds its Python environments; add `tools = { uv = \"<directory of uv>\" }` to its `[[images]]` entry",
            ));
        }
        (_, Some(dir)) => {
            settings.uv = dir.join("uv");
            format!("uv of the image, at {}", settings.uv.display())
        }
        (_, None) => String::new(),
    };
    let builder = EnvBuilder::with_platform(layout.clone(), settings, image.platform.clone())
        .with_uv_version(uv_version);
    refuse_steps_for_programs(plan, steps)?;
    let spec = builder.plan_in_image(plan, bundle_dir, space, &image.id)?;
    Ok(with_steps(spec, steps, bundle_dir, bundle))
}

/// Plans and builds environments for one backend.
#[derive(Debug)]
pub struct EnvBuilder {
    layout: Layout,
    settings: BuildSettings,
    platform: Platform,
    /// One build of a key at a time. Entries are kept: removing one while
    /// a caller waits on it would let a third caller build beside it.
    building: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    slots: BuildSlots,
    uv_version: OnceLock<String>,
    /// The Rust toolchains probed so far, by the path of their `cargo`.
    toolchains: Mutex<HashMap<PathBuf, toolchain::Toolchain>>,
    /// How many builds actually ran, for tests of reuse.
    builds_run: AtomicU64,
    /// Whether this backend's builds run where their code cannot read a
    /// registry token (a unit of their own, with the token given to the
    /// fetch step alone). Only then is a lockfile that uses a registry
    /// with a token planned without `vendor`.
    secrets_kept: bool,
}

impl EnvBuilder {
    pub fn new(layout: Layout, settings: BuildSettings) -> Self {
        Self::with_platform(layout, settings, Platform::detect())
    }

    pub fn with_platform(layout: Layout, settings: BuildSettings, platform: Platform) -> Self {
        let slots = BuildSlots::for_settings(&settings);
        Self::with_slots(layout, settings, platform, slots)
    }

    /// A builder whose builds take their turn from `slots`, which other
    /// builders may share: `builds.concurrent` is one limit for the Hub,
    /// whatever the number of backends.
    pub fn with_slots(
        layout: Layout,
        settings: BuildSettings,
        platform: Platform,
        slots: BuildSlots,
    ) -> Self {
        Self {
            slots,
            layout,
            settings,
            platform,
            building: Mutex::new(HashMap::new()),
            uv_version: OnceLock::new(),
            toolchains: Mutex::new(HashMap::new()),
            builds_run: AtomicU64::new(0),
            secrets_kept: false,
        }
    }

    /// The builder of a backend that keeps registry tokens from the code
    /// it builds.
    #[must_use]
    pub fn with_secrets_kept(mut self, kept: bool) -> Self {
        self.secrets_kept = kept;
        self
    }

    /// The builder with the version of uv given, not read from `tools.uv`
    /// on this host: a kind with images builds with the uv inside the
    /// image, and names it by the image (the image's id is in every key).
    #[must_use]
    pub fn with_uv_version(self, version: String) -> Self {
        let _ = self.uv_version.set(version);
        self
    }

    /// The slots its builds take their turn from.
    pub fn slots(&self) -> &BuildSlots {
        &self.slots
    }

    pub fn layout(&self) -> &Layout {
        &self.layout
    }

    pub fn settings(&self) -> &BuildSettings {
        &self.settings
    }

    pub fn platform(&self) -> &Platform {
        &self.platform
    }

    /// How many builds ran to their end or failed, not counting reuse.
    pub fn builds_run(&self) -> u64 {
        self.builds_run.load(Ordering::Relaxed)
    }

    /// The version uv reports, read once. It is part of every Python key.
    fn uv_version(&self) -> Result<&str> {
        if let Some(version) = self.uv_version.get() {
            return Ok(version);
        }
        let failed = |why: String| {
            Error::new(
                ErrorCode::RestorePackageBuildFailed,
                format!(
                    "cannot run uv at `{}`: {why}. Set `tools.uv` in the server configuration \
                     to the uv binary",
                    self.settings.uv.display()
                ),
            )
        };
        let output = std::process::Command::new(&self.settings.uv)
            .arg("--version")
            .env_clear()
            .stdin(Stdio::null())
            .output()
            .map_err(|e| failed(e.to_string()))?;
        if !output.status.success() {
            return Err(failed(format!("`--version` ended with {}", output.status)));
        }
        let version = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        Ok(self.uv_version.get_or_init(|| version))
    }

    /// Reads the lockfile a plan names, checks it, chooses the interpreter
    /// and computes the key. Nothing is built.
    ///
    /// Fails with `plan.lockfile_missing`, `restore.interpreter_unavailable`,
    /// `restore.repository_denied` or `restore.unsupported_source`.
    pub fn plan(
        &self,
        plan: &EnvironmentPlan,
        bundle_dir: &Path,
        space_id: SpaceId,
    ) -> Result<EnvironmentSpec> {
        self.plan_for(plan, bundle_dir, space_id, None, None)
    }

    /// [`EnvBuilder::plan`] for a build that may use a cache. Only a Rust
    /// build has one, and only it has the scope in its key. Without a cache
    /// it is `plan`.
    pub fn plan_with_cache(
        &self,
        plan: &EnvironmentPlan,
        bundle_dir: &Path,
        space_id: SpaceId,
        cache: Option<BuildCache>,
    ) -> Result<EnvironmentSpec> {
        self.plan_for(plan, bundle_dir, space_id, None, cache)
    }

    /// [`EnvBuilder::plan`] for an environment built inside the image
    /// `image_id` (stage 4.3, C81): the one id is both the key's part
    /// `platform.image` and the spec's [`EnvironmentSpec::image`], so that
    /// the two cannot differ (C125(8)).
    pub fn plan_in_image(
        &self,
        plan: &EnvironmentPlan,
        bundle_dir: &Path,
        space_id: SpaceId,
        image_id: &str,
    ) -> Result<EnvironmentSpec> {
        self.plan_for(plan, bundle_dir, space_id, Some(image_id), None)
    }

    fn plan_for(
        &self,
        plan: &EnvironmentPlan,
        bundle_dir: &Path,
        space_id: SpaceId,
        image: Option<&str>,
        cache: Option<BuildCache>,
    ) -> Result<EnvironmentSpec> {
        let (lockfile_name, wanted, expect_r) = match plan {
            EnvironmentPlan::PythonUv { lockfile, python } => (lockfile, python, false),
            EnvironmentPlan::RRenv { lockfile, r } => (lockfile, r, true),
            // A Rust environment is never in an image and is private to
            // its space; it plans in its own module.
            EnvironmentPlan::RustCargo { .. } => {
                if image.is_some() {
                    return Err(Error::new(
                        ErrorCode::PlanToolUnavailable,
                        "a Rust environment is not built in an image in this release. Deploy it on a `systemd` or `process` backend",
                    ));
                }
                return self.plan_rust(plan, bundle_dir, space_id, cache);
            }
            // Nor is an uploaded program: it is copied from the bundle.
            EnvironmentPlan::PrebuiltBinary { .. } => {
                if image.is_some() {
                    return Err(uploaded_program_refused());
                }
                return self.plan_prebuilt(plan, bundle_dir, space_id);
            }
            // An Elixir one is as a Rust one is.
            EnvironmentPlan::ElixirMix { .. } => {
                if image.is_some() {
                    return Err(Error::new(
                        ErrorCode::PlanToolUnavailable,
                        "an Elixir environment is not built in an image in this release. Deploy it on a `systemd` or `process` backend",
                    ));
                }
                return self.plan_elixir(plan, bundle_dir, space_id);
            }
        };
        let kind = Path::new(lockfile_name)
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(lock_hosts::kind_of)
            .filter(|kind| (*kind == EnvKind::RRenv) == expect_r)
            .ok_or_else(|| {
                Error::new(
                    ErrorCode::PlanLockfileMissing,
                    format!(
                        "`{lockfile_name}` is not a lockfile this environment kind restores \
                         from; expected `uv.lock`, `pylock.toml` or `renv.lock`"
                    ),
                )
            })?;
        let lockfile = lockfile_in_bundle(bundle_dir, lockfile_name)?;
        let text = read_lockfile(&lockfile)?;
        let info = lock_hosts::read(kind, &text)?;
        info.check(&self.settings.allowed_hosts)?;

        let (language, installed, recorded, tool_version) = if expect_r {
            if self.settings.r_repository.is_empty() {
                return Err(Error::new(
                    ErrorCode::RestoreRepositoryDenied,
                    "this server has no R package repository: `repositories.r` is not set, \
                     and it has no default. The operator sets it to the https URL of a \
                     CRAN-like repository and adds its host to `repositories.allowed_hosts`",
                ));
            }
            let r_host = lock_hosts::r_host(&self.settings.r_repository)
                .map_err(|why| Error::new(ErrorCode::RestoreRepositoryDenied, why))?;
            if !self
                .settings
                .allowed_hosts
                .iter()
                .any(|h| h.eq_ignore_ascii_case(&r_host))
            {
                return Err(Error::new(
                    ErrorCode::RestoreRepositoryDenied,
                    format!(
                        "R packages come from `{r_host}`, which is not in \
                         `repositories.allowed_hosts`. Add the host there"
                    ),
                ));
            }
            (
                "R",
                &self.settings.r,
                info.r_version.clone(),
                format!("renv {}", self.settings.renv_version),
            )
        } else {
            (
                "Python",
                &self.settings.python,
                info.requires_python.clone(),
                self.uv_version()?.to_owned(),
            )
        };
        let wanted = wanted.clone().or(recorded).ok_or_else(|| {
            Error::new(
                ErrorCode::RestoreInterpreterUnavailable,
                format!(
                    "neither the plan nor `{lockfile_name}` says which {language} version is \
                     wanted; set it in the project file"
                ),
            )
        })?;
        let interpreter = interpreters::match_interpreter(language, &wanted, installed)?;

        // Sharing: equal keys mean one directory, unless the lockfile names
        // something outside the repositories; then the space is in the key.
        let private_space_id = info.is_private().then_some(space_id);
        let repositories: Vec<String> = if expect_r {
            vec![self.settings.r_repository.clone()]
        } else {
            let mut hosts = self.settings.allowed_hosts.clone();
            hosts.sort();
            hosts
        };
        let key = environment_key(&KeyInput {
            kind,
            procedure_version: PROCEDURE_VERSION,
            lockfile_sha256: &hex(&Sha256::digest(text.as_bytes())),
            interpreter_version: &interpreter.version,
            interpreter_path: &interpreter.path.to_string_lossy(),
            platform: &self.platform,
            backend: &self.settings.backend,
            cache: &CacheScope::none(),
            repositories: &repositories,
            tool_version: &tool_version,
            private_space_id,
            image,
            rust: None,
            elixir: None,
        });
        Ok(EnvironmentSpec {
            steps: Vec::new(),
            bundle: None,
            before_replacing: None,
            taking_up: None,
            key,
            kind,
            lockfile,
            interpreter,
            build_id: BuildId::new(),
            space_id,
            private_space_id,
            image: image.map(str::to_owned),
            rust: None,
            prebuilt: None,
            elixir: None,
        })
    }

    /// The record of a finished environment, or `None` when there is no
    /// finished environment with this key.
    ///
    /// Only what the Hub itself wrote is believed: nothing while the Hub's
    /// note of a build of the key under way is there, and only a record
    /// in a tree that the Hub's user owns and no one else may write.
    pub fn record(&self, key: &str) -> Option<EnvRecord> {
        if !is_key(key) {
            return None;
        }
        finished_record(&self.layout.environment(key), key)
    }

    /// Whether the environment was built for another platform than this
    /// host's. `None` when there is no finished environment with this key.
    /// While it is built again in its place, or when a crash cut that build
    /// off, the earlier one waits beside it: then `Some(true)`, until the
    /// new one is finished.
    pub fn platform_changed(&self, key: &str) -> Option<bool> {
        if !is_key(key) {
            return None;
        }
        self.record(key)
            .or_else(|| {
                let env_dir = self.layout.environment(key);
                read_record(&replaced_path(&env_dir, key), key)
            })
            .map(|record| platform_changed(&record, &self.platform))
    }

    /// Removes an environment, finished or not. Succeeds when there is none.
    ///
    /// All of it under the key's lock, which a build of the key holds:
    /// what a build that was cut off left is put right first, by the
    /// runner, which alone can remove what is still a build's
    /// ([`EnvBuilder::heal`]). Then the environment is renamed aside
    /// (`.removing-<key>`) before it is removed, so that a removal that
    /// stops half-way never leaves a part of a tree at the key's place to
    /// be believed finished; what such a removal left is removed by the
    /// next removal or heal of the key.
    ///
    /// `still_unused` is asked first, under the lock (C129(2)): a
    /// deployment that takes the key up does so under the same lock
    /// ([`EnvironmentSpec::taking_up`]), so either the key is taken up and
    /// its removal refused, or it is removed and the deployment builds it
    /// anew. The lock is held until the tree is gone, also when the call
    /// is dropped half-way.
    pub async fn remove(
        &self,
        key: &str,
        still_unused: Option<crate::backend::ReplaceCheck>,
        runner: &impl BuildRunner,
    ) -> Result<()> {
        if !is_key(key) {
            return Err(invalid_key(key));
        }
        // The gate of `hub.lock` (C89): no environment is changed while
        // it is shut.
        files::gate().map_err(|e| io_error("an environment is not removed", &e))?;
        let lease = Lease::take(&self.key_lock(key)).await;
        if let Some(check) = &still_unused {
            check.run().await?;
        }
        let env_dir = self.layout.environment(key);
        heal_at(
            key,
            &env_dir,
            &replaced_path(&env_dir, key),
            Some(&lease),
            |build| self.discarding(runner, key, build),
        )
        .await?;
        let doomed = removing_path(&env_dir, key);
        // A guarded call (C132(2)): the rename is on the caller's task.
        match files::rename(&env_dir, &doomed).await {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(io_error(
                    "cannot move the environment aside to remove it",
                    &e,
                ));
            }
            _ => {}
        }
        // A large tree: off the runtime's threads, still under the lock,
        // which goes only when the tree is gone (C129(4), C133(2)).
        off_runtime(Some(&lease), move || hub_remove(&doomed))
            .await
            .map_err(|e| io_error("cannot remove the environment", &e))
    }

    /// The runner's discard of a build that was cut off, and then, when
    /// nothing writes to it any more, one last look at the size of its log.
    fn discarding(
        &self,
        runner: &impl BuildRunner,
        key: &str,
        build: BuildId,
    ) -> BoxFuture<'static, Result<()>> {
        let (discard, log) = (
            runner.discard(key, build),
            logs::build_log(&self.layout, build),
        );
        Box::pin(async move {
            discard.await?;
            logs::keep_last(log).await;
            Ok(())
        })
    }

    /// The lock a build of `key` holds, and its putting right and removal.
    fn key_lock(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut building = self.building.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(building.entry(key.to_owned()).or_default())
    }

    /// Puts right, under the key's lock, what a build of `key` that was
    /// cut off left ([`heal_at`]): the runner discards what is still the
    /// build's, by the id the key's note names. Nothing to do when no
    /// build was cut off.
    pub async fn heal(&self, key: &str, runner: &impl BuildRunner) -> Result<()> {
        if !is_key(key) {
            return Err(invalid_key(key));
        }
        let lease = Lease::take(&self.key_lock(key)).await;
        let env_dir = self.layout.environment(key);
        heal_at(
            key,
            &env_dir,
            &replaced_path(&env_dir, key),
            Some(&lease),
            |build| self.discarding(runner, key, build),
        )
        .await
    }

    /// [`EnvBuilder::heal`] for each key under a bare name (no claim
    /// number) that an earlier release left a note of a build, a tree set
    /// aside or a removal cut off: once, at the Hub's start. A tree with a
    /// claim number is never touched here: it may be another member's
    /// build. Returns the keys it could not put right, each with its
    /// error.
    pub async fn heal_bare(&self, runner: &impl BuildRunner) -> Vec<(String, Error)> {
        let envs = self.layout.data_dir().join("envs");
        let keys = match files::call(move || bare_keys_to_heal(&envs)).await {
            Ok(keys) => keys,
            Err(e) => {
                return vec![(
                    "envs".to_owned(),
                    io_error("cannot list the environments to put right", &e),
                )];
            }
        };
        let mut failed = Vec::new();
        for key in keys {
            if let Err(e) = self.heal(&key, runner).await {
                failed.push((key, e));
            }
        }
        failed
    }

    /// Builds the environment, or returns the finished one with this key.
    /// A finished one whose record names another platform than this
    /// host's is not used: it is built again in its place, which is what
    /// a rebuild after an upgrade is for. Under the key's lock, right
    /// before, `spec.before_replacing` checks that nothing uses it; without
    /// that check the call is refused and nothing is moved. The hold the
    /// check carries, which keeps starts from the environment waiting, is
    /// taken over and let go only once the new environment is finished or
    /// the earlier one is back, also when a task does that after a cancel.
    ///
    /// An environment holds its own path, so it cannot be built elsewhere
    /// and moved. The earlier one is moved aside, beside it, while the new
    /// one is built; it is put back when the build fails or is cancelled,
    /// and removed when the build succeeded. A crash in between is healed
    /// by the next call for the key. Before anything is put back, the
    /// runner discards what is still the build's own ([`BuildRunner::discard`]),
    /// which under `systemd` the Hub cannot remove.
    ///
    /// Safe to repeat after a crash or a failure: an unfinished directory
    /// is removed first. Two calls for one key build once.
    pub async fn prepare(
        &self,
        spec: EnvironmentSpec,
        log: LogSink,
        runner: &impl BuildRunner,
    ) -> Result<EnvironmentRef> {
        if !is_key(&spec.key) {
            return Err(invalid_key(&spec.key));
        }
        // The gate of `hub.lock` (C89): no environment is built while it
        // is shut.
        files::gate().map_err(|e| io_error("an environment is not built", &e))?;
        let env_dir = self.layout.environment(&spec.key);
        let reused = |path: &Path| EnvironmentRef {
            key: spec.key.clone(),
            path: path.to_path_buf(),
            reused: true,
        };
        // Awaited (stage 5, C128(4)): the read of the record holds no
        // thread of the runtime.
        let usable = |key: &str| {
            let (env_dir, key) = (self.layout.environment(key), key.to_owned());
            async move {
                finished_awaited(&env_dir, &key)
                    .await
                    .is_some_and(|record| !platform_changed(&record, &self.platform))
            }
        };
        // Under the key's lock, also to reuse it: a removal of the key
        // takes the same lock, so the deployment that takes the key up
        // either comes first, and the removal is refused, or finds the key
        // removed and builds it anew (C129(2)).
        // Shared with every blocking removal of a tree of the key, so that
        // the lock goes only once the last one has ended, also when this
        // call is dropped (C133(2)).
        let key_lock = self.key_lock(&spec.key);
        let lease = Lease::take(&key_lock).await;
        if let Some(taking_up) = &spec.taking_up {
            taking_up.run().await?;
        }
        if usable(&spec.key).await {
            return Ok(reused(&env_dir));
        }
        let aside = replaced_path(&env_dir, &spec.key);
        // A copy is the Hub's own: the runner knows nothing of it.
        let discard = |build| {
            if spec.kind == EnvKind::PrebuiltBinary {
                prebuilt::nothing_to_discard()
            } else {
                runner.discard(&spec.key, build)
            }
        };
        let discard_left = |build| {
            if spec.kind == EnvKind::PrebuiltBinary {
                prebuilt::nothing_to_discard()
            } else {
                self.discarding(runner, &spec.key, build)
            }
        };
        heal_at(&spec.key, &env_dir, &aside, Some(&lease), discard_left).await?;
        // Another caller may have finished it while this one waited.
        if usable(&spec.key).await {
            return Ok(reused(&env_dir));
        }
        // An uploaded program is not built: it waits for no build's turn.
        let turn = match spec.kind {
            EnvKind::PrebuiltBinary => None,
            EnvKind::RustCargo => Some(TurnKind::Rust),
            EnvKind::ElixirMix => Some(TurnKind::Elixir),
            EnvKind::PythonUvLock | EnvKind::PythonPylock | EnvKind::RRenv => {
                Some(TurnKind::Common)
            }
        };
        let _slot = match turn {
            Some(kind) => Some(self.slots.take(kind).await?),
            None => None,
        };

        // A finished environment for another platform: moved aside until
        // the new one is finished, once the caller has checked again,
        // under the key's lock, that nothing uses it.
        // Without a check, it is not moved: nothing would keep starts
        // from it, or see what uses it.
        let in_place = finished_awaited(&env_dir, &spec.key).await.is_some();
        let mut hold = None;
        if in_place {
            let Some(check) = &spec.before_replacing else {
                return Err(Error::new(
                    ErrorCode::DeployUncheckedReplace,
                    "an environment built for another platform is built again in its place \
                     only after a check of what uses it, and the Hub gave none; nothing was \
                     moved. This is a fault in the Hub: deploy again, and report it if it \
                     happens again",
                ));
            };
            check.run().await?;
            // Starts stay held until the earlier environment is back or
            // the new one is finished.
            hold = check.take_hold();
            let (from, to) = (env_dir.clone(), aside.clone());
            files::call(move || put_back(&from, &to))
                .await
                .map_err(|e| io_error("cannot move the earlier environment aside", &e))?;
        }
        // From here on, what lies at the key's place is not believed to be
        // finished until the Hub has finished it.
        let note = building_path(&env_dir, &spec.key);
        let build_dir = self.layout.build(spec.build_id);
        let mut scratch = vec![build_dir.clone()];
        if spec.rust.as_ref().is_some_and(|rust| rust.cache.is_some()) {
            scratch.push(self.layout.cargo_crates(spec.build_id));
            scratch.push(self.layout.cargo_incoming(spec.build_id));
        }
        let mut cut_off = CutOff {
            key: spec.key.clone(),
            env_dir: env_dir.clone(),
            scratch: scratch.clone(),
            aside: aside.clone(),
            build: spec.build_id,
            log: logs::build_log(&self.layout, spec.build_id),
            discard: Some(discard(spec.build_id)),
            lock: Arc::clone(&key_lock),
            hold,
            done: false,
        };
        write_note(&note, spec.build_id)
            .map_err(|e| io_error("cannot write the note of a build", &e))?;

        let log_path = logs::build_log(&self.layout, spec.build_id);
        let result = self
            .build(&spec, &env_dir, &build_dir, &log_path, &log, runner, &lease)
            .await;
        self.builds_run.fetch_add(1, Ordering::Relaxed);
        // The scratch directory and its private cache never outlive a build;
        // removed off the runtime's threads, under the key's lock.
        let _ = off_runtime(Some(&lease), move || {
            // Each is tried, also after one that failed.
            for dir in &scratch {
                let _ = remove_tree(dir);
            }
            Ok(())
        })
        .await;
        match &result {
            Ok(()) => {
                cut_off.done = true;
                // What is left when these fail is removed by the next call.
                let gone = note.clone();
                let _ = files::call(move || remove_note(&gone)).await;
                // A large tree: off the runtime's threads (C129(4)).
                let (aside, doomed) = (aside.clone(), removing_path(&env_dir, &spec.key));
                let _ = off_runtime(Some(&lease), move || retire(&aside, &doomed)).await;
            }
            Err(_) => {
                cut_off.done = true;
                // The hold is stored before the heal is awaited and let go
                // only by its success: a drop of this call during the heal
                // leaves the key held (C133(1)).
                cut_off.heal_or_hold(&lease).await;
            }
        }
        // When this future is dropped during the build, `cut_off` does
        // the same from a task of its own as it is dropped.
        drop(cut_off);
        result.map(|()| EnvironmentRef {
            key: spec.key.clone(),
            path: env_dir,
            reused: false,
        })
    }

    /// Chooses package versions for a package file (stage 3b): `uv pip
    /// compile` in the sandbox of a build, with its proxy, limits, time
    /// limit and log, and a slot of `max_concurrent`. Returns the checked
    /// `pylock.toml`. What the resolution made is removed in every case.
    ///
    /// Fails with `restore.interpreter_unavailable` when no interpreter
    /// fits, `restore.timeout`, `restore.repository_denied`,
    /// `restore.repository_unreachable` or `restore.package_build_failed`
    /// with the end of uv's output.
    pub async fn resolve(
        &self,
        request: &ResolveRequest,
        sink: LogSink,
        runner: &impl BuildRunner,
    ) -> Result<Resolved> {
        if let Err((number, _, why)) = openseat_types::requirements::check(&request.requirements) {
            return Err(Error::new(
                ErrorCode::RequestInvalid,
                format!("line {number} of the package file {why}"),
            ));
        }
        files::gate().map_err(|e| io_error("a resolution is not begun", &e))?;
        let interpreter =
            interpreters::match_interpreter("Python", &request.python, &self.settings.python)?;
        // The version is a word of the command; the helper takes digits
        // and dots only.
        if !openseat_types::helper_protocol::is_python_version(&interpreter.version) {
            return Err(Error::new(
                ErrorCode::RestoreInterpreterUnavailable,
                format!(
                    "the interpreter at `{}` is listed with the version `{}`; versions are \
                     chosen only for a version such as `3.12.4`. The operator corrects \
                     `interpreters.python`",
                    interpreter.path.display(),
                    interpreter.version.escape_default()
                ),
            ));
        }
        let _slot = self.slots.take(TurnKind::Common).await?;
        let key = resolve_key(request.id);
        let out_dir = self.layout.environment(&key);
        let build_dir = self.layout.build(request.id);
        let log_path = logs::build_log(&self.layout, request.id);
        let result = self
            .run_resolution(
                request,
                &interpreter,
                &key,
                &build_dir,
                &log_path,
                &sink,
                runner,
            )
            .await;
        // Neither the scratch directory nor the output outlives it.
        let _ = remove_tree(&build_dir);
        let _ = remove_tree(&out_dir);
        result.map(|lockfile| Resolved {
            lockfile,
            interpreter,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_resolution(
        &self,
        request: &ResolveRequest,
        interpreter: &Interpreter,
        key: &str,
        build_dir: &Path,
        log_path: &Path,
        sink: &LogSink,
        runner: &impl BuildRunner,
    ) -> Result<String> {
        let fs_error = |what: &str, e: std::io::Error| io_error(what, &e);
        let out_dir = self.layout.environment(key);
        // What an earlier attempt of the same id left, if the Hub's.
        let _ = remove_tree(&out_dir);
        remove_tree(build_dir).map_err(|e| fs_error("cannot remove an old build directory", e))?;
        for dir in ["cache", "home", "tmp", "project"] {
            std::fs::create_dir_all(build_dir.join(dir))
                .map_err(|e| fs_error("cannot create the build directory", e))?;
        }
        if let Some(parent) = out_dir.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| fs_error("cannot create the environments directory", e))?;
        }
        std::fs::write(
            build_dir
                .join("project")
                .join(openseat_types::requirements::FILE_NAME),
            &request.requirements,
        )
        .map_err(|e| fs_error("cannot write the package file", e))?;
        logs::append_line(
            log_path,
            &format!(
                "choosing package versions with uv for Python {}, with the server's \
                 interpreter {} ({})",
                request.python,
                interpreter.path.display(),
                interpreter.version
            ),
        )
        .map_err(|e| fs_error("cannot write the build log", e))?;

        let allowed = self.settings.allowed_hosts.clone();
        let proxy = match runner.proxy_socket(request.id) {
            Some(socket) => BuildProxy::start_unix(allowed, log_path.to_path_buf(), socket).await,
            None => BuildProxy::start(allowed, log_path.to_path_buf()).await,
        }
        .map_err(|e| fs_error("cannot start the build's proxy", e))?;
        let out = out_dir.join("pylock.toml");
        let env =
            python_uv::resolve_env(base_env(&self.settings, build_dir, proxy.port()), build_dir);
        let job = BuildJob {
            build_id: request.id,
            kind: EnvKind::PythonPylock,
            environment_key: key.to_owned(),
            interpreter: interpreter.path.clone(),
            proxy_port: proxy.port(),
            steps: python_uv::resolve_steps(
                &self.settings.uv,
                &interpreter.path,
                &interpreter.version,
                &out,
            ),
            env,
            workdir: build_dir.join("project"),
            log: log_path.to_path_buf(),
            timeout: self.settings.timeout,
            extra: Vec::new(),
            bundle: None,
            disk_limit: None,
            watch: None,
            cache: None,
            rust: None,
            elixir: None,
        };

        let followed = logs::FollowedBuild::start(log_path, 0, sink);
        let outcome = runner.resolve(&job, &interpreter.version).await;
        let report = proxy.stop().await;
        followed.finish().await;

        match outcome?.plain() {
            BuildOutcome::Succeeded => {}
            BuildOutcome::TimedOut => {
                return Err(Error::new(
                    ErrorCode::RestoreTimeout,
                    format!(
                        "choosing package versions did not finish within {} seconds. List \
                         fewer or more exactly pinned packages, or ask the operator to raise \
                         the build time limit",
                        job.timeout.as_secs()
                    ),
                ));
            }
            BuildOutcome::DiskLimit { .. }
            | BuildOutcome::DiskLow { .. }
            | BuildOutcome::OutOfMemory { .. } => {
                unreachable!("`plain` turned them into a failure")
            }
            BuildOutcome::Failed { step, code } => {
                let tail = log_tail(log_path, 4096);
                let mut error = classify_failure(step, code, &tail, &report);
                if error.code == ErrorCode::RestorePackageBuildFailed {
                    let last: Vec<&str> = tail.lines().rev().take(12).collect();
                    let last: Vec<&str> = last.into_iter().rev().collect();
                    error.message = format!(
                        "uv could not choose versions for the package file. uv's \
                         message:\n{}",
                        last.join("\n")
                    );
                }
                return Err(error);
            }
        }
        let text = read_lockfile(&out)?;
        let info = lock_hosts::read(EnvKind::PythonPylock, &text)?;
        info.check(&self.settings.allowed_hosts)?;
        Ok(text)
    }

    /// Removes what a resolution of this id left, after a crash. The
    /// `process` backend's own files only; a backend with a helper asks
    /// it first.
    pub async fn discard_resolution(&self, id: BuildId) -> Result<()> {
        files::gate().map_err(|e| io_error("what a resolution left is not removed", &e))?;
        logs::keep_last(logs::build_log(&self.layout, id)).await;
        remove_tree(&self.layout.build(id))
            .and_then(|()| remove_tree(&self.layout.environment(&resolve_key(id))))
            .map_err(|e| io_error("cannot remove what a resolution left", &e))
    }

    #[allow(clippy::too_many_arguments)]
    async fn build(
        &self,
        spec: &EnvironmentSpec,
        env_dir: &Path,
        build_dir: &Path,
        log_path: &Path,
        sink: &LogSink,
        runner: &impl BuildRunner,
        lease: &Lease,
    ) -> Result<()> {
        if spec.kind == EnvKind::RustCargo {
            return rust_cargo::build(
                self, spec, env_dir, build_dir, log_path, sink, runner, lease,
            )
            .await;
        }
        if spec.kind == EnvKind::ElixirMix {
            return elixir_mix::build(
                self, spec, env_dir, build_dir, log_path, sink, runner, lease,
            )
            .await;
        }
        // It has no lockfile, and no build unit is started for it.
        if spec.kind == EnvKind::PrebuiltBinary {
            return prebuilt::copy_prebuilt(self, spec, env_dir, log_path, sink, lease).await;
        }
        // The lockfile is read again: a spec may be older than the file, and
        // the checks must hold for what is built.
        let text = read_lockfile(&spec.lockfile)?;
        let info = lock_hosts::read(spec.kind, &text)?;
        info.check(&self.settings.allowed_hosts)?;

        let fs_error = |what: &str, e: std::io::Error| io_error(what, &e);
        // Off the runtime's threads, under the key's lock to their end
        // (C133(2)).
        let (unfinished, old_build) = (env_dir.to_path_buf(), build_dir.to_path_buf());
        off_runtime(Some(lease), move || remove_tree(&unfinished))
            .await
            .map_err(|e| fs_error("cannot remove an unfinished environment", e))?;
        off_runtime(Some(lease), move || remove_tree(&old_build))
            .await
            .map_err(|e| fs_error("cannot remove an old build directory", e))?;
        for dir in ["cache", "home", "tmp", "project"] {
            std::fs::create_dir_all(build_dir.join(dir))
                .map_err(|e| fs_error("cannot create the build directory", e))?;
        }
        if let Some(parent) = env_dir.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| fs_error("cannot create the environments directory", e))?;
        }
        logs::append_line(
            log_path,
            &format!(
                "building environment {} ({}) with {} {}",
                spec.key,
                spec.kind.as_str(),
                spec.interpreter.path.display(),
                spec.interpreter.version
            ),
        )
        .map_err(|e| fs_error("cannot write the build log", e))?;

        let allowed = self.settings.allowed_hosts.clone();
        let proxy = match runner.proxy_socket(spec.build_id) {
            Some(socket) => BuildProxy::start_unix(allowed, log_path.to_path_buf(), socket).await,
            None => BuildProxy::start(allowed, log_path.to_path_buf()).await,
        }
        .map_err(|e| fs_error("cannot start the build's proxy", e))?;
        let inputs = BuildInputs {
            spec,
            info: &info,
            lockfile_text: &text,
            env_dir,
            build_dir,
            log: log_path,
            proxy_port: proxy.port(),
            settings: &self.settings,
        };
        let mut job = match spec.kind {
            EnvKind::PythonUvLock | EnvKind::PythonPylock => python_uv::job(&inputs)?,
            EnvKind::RRenv => r_renv::job(&inputs)?,
            EnvKind::RustCargo => return Err(rust_cargo::not_built_yet()),
            EnvKind::PrebuiltBinary => return Err(uploaded_program_refused()),
            EnvKind::ElixirMix => return Err(elixir_mix::built_in_two_phases()),
        };
        job.extra = extra_steps(spec, env_dir)?;
        job.bundle = spec.bundle.clone().filter(|_| !job.extra.is_empty());
        let own_steps = job.steps.len();

        // The build writes to its log file; the sink hears it from there.
        let followed = logs::FollowedBuild::start(log_path, 0, sink);
        let outcome = runner.run(&job).await;
        let report = proxy.stop().await;
        followed.finish().await;

        match outcome?.plain() {
            BuildOutcome::Succeeded => {}
            BuildOutcome::TimedOut => {
                return Err(Error::new(
                    ErrorCode::RestoreTimeout,
                    format!(
                        "the build did not finish within {} seconds. Raise the build time \
                         limit, or look at the build log for what it was doing",
                        job.timeout.as_secs()
                    ),
                ));
            }
            BuildOutcome::Failed { step, code } if step >= own_steps => {
                let number = step - own_steps + 1;
                let command = job
                    .extra
                    .get(number - 1)
                    .map(|step| step.command.as_slice())
                    .unwrap_or_default();
                // The whole command is the operator's text, which the
                // Hub's log has from the deployment's plan phase; the
                // publisher is told the program.
                let program = openseat_types::helper_protocol::step_program_name(command);
                let status = code.map_or_else(
                    || "failed".to_owned(),
                    |code| format!("ended with status {code}"),
                );
                return Err(Error::new(
                    ErrorCode::RestorePackageBuildFailed,
                    format!(
                        "build step {number} of the content type (`{program}`) {status}. The \
                         step is part of the content type's plan, not of the lockfile; the \
                         build log shows what it wrote"
                    ),
                ));
            }
            BuildOutcome::Failed { step, code } => {
                let tail = log_tail(log_path, 4096);
                return Err(classify_failure(step, code, &tail, &report));
            }
            BuildOutcome::DiskLimit { .. }
            | BuildOutcome::DiskLow { .. }
            | BuildOutcome::OutOfMemory { .. } => {
                unreachable!("`plain` turned them into a failure")
            }
        }
        let scripts = if spec.kind == EnvKind::RRenv {
            &self.settings.r_scripts
        } else {
            &self.settings.python_scripts
        };
        write_scripts(env_dir, scripts)
            .map_err(|e| fs_error("cannot write the launch scripts", e))?;
        let record = EnvRecord {
            key: spec.key.clone(),
            kind: spec.kind,
            platform: self.platform.clone(),
            interpreter: spec.interpreter.clone(),
            private_space_id: spec.private_space_id,
            built_at: now_millis(),
        };
        finish(env_dir, &record).map_err(|e| fs_error("cannot finish the environment", e))
    }
}

/// The plan's extra steps with `{env}` and `{bundle}` replaced. Every
/// program must then be a plain path beneath the environment, the bundle
/// or `/usr`: the plan was checked when it was made, and what is run is
/// checked again here, as the helper checks it for a build unit.
fn extra_steps(spec: &EnvironmentSpec, env_dir: &Path) -> Result<Vec<PlanStep>> {
    if spec.steps.is_empty() {
        return Ok(Vec::new());
    }
    let script = |message: String| Error::new(ErrorCode::PlanScriptError, message);
    openseat_types::plan::validate_steps(&spec.steps)?;
    let bundle = spec.bundle.as_deref().ok_or_else(|| {
        script("the environment has build steps but no bundle for them to read".to_owned())
    })?;
    let env_text = env_dir.to_string_lossy();
    let bundle_text = bundle.to_string_lossy();
    // The plan's texts were measured with places of this length at most.
    for (what, place) in [("environment", &env_text), ("bundle", &bundle_text)] {
        if place.len() > openseat_types::plan::MAX_STEP_PLACE {
            return Err(Error::new(
                ErrorCode::PlanLimitExceeded,
                format!(
                    "the directory of the {what} has a path of {} bytes; a build step of a \
                     content type can be given at most {}. The operator moves the Hub's data \
                     directory to a shorter path",
                    place.len(),
                    openseat_types::plan::MAX_STEP_PLACE
                ),
            ));
        }
    }
    let places = openseat_types::plan::StepPlaces {
        env: &env_text,
        bundle: &bundle_text,
    };
    let steps = spec
        .steps
        .iter()
        .map(|step| {
            Ok(PlanStep {
                command: step
                    .command
                    .iter()
                    .map(|text| places.substitute(text))
                    .collect::<Result<_>>()?,
                env: step
                    .env
                    .iter()
                    .map(|(name, value)| Ok((name.clone(), places.substitute(value)?)))
                    .collect::<Result<_>>()?,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    openseat_types::helper_protocol::check_build_steps(&steps, env_dir, Some(bundle))
        .map_err(script)?;
    Ok(steps)
}

/// What a kind's procedure needs to make its commands.
pub struct BuildInputs<'a> {
    pub spec: &'a EnvironmentSpec,
    pub info: &'a lock_hosts::LockInfo,
    pub lockfile_text: &'a str,
    /// The final path of the environment, which is also where it is built.
    pub env_dir: &'a Path,
    /// The scratch directory, with `cache`, `home`, `tmp` and `project`.
    pub build_dir: &'a Path,
    pub log: &'a Path,
    /// The loopback port of this build's proxy.
    pub proxy_port: u16,
    pub settings: &'a BuildSettings,
}

impl BuildInputs<'_> {
    /// The variables every build has: a home and a temporary directory of
    /// its own, a plain path, the proxy, and what the operator adds.
    pub fn base_env(&self) -> BTreeMap<String, String> {
        base_env(self.settings, self.build_dir, self.proxy_port)
    }
}

/// [`BuildInputs::base_env`], from its parts.
fn base_env(
    settings: &BuildSettings,
    build_dir: &Path,
    proxy_port: u16,
) -> BTreeMap<String, String> {
    let dir = |name: &str| build_dir.join(name).to_string_lossy().into_owned();
    let proxy = format!("http://127.0.0.1:{proxy_port}");
    let mut env = BTreeMap::new();
    // The operator's variables first, so that they cannot replace the
    // ones below.
    env.extend(settings.extra_env.clone());
    env.insert("HOME".to_owned(), dir("home"));
    env.insert("TMPDIR".to_owned(), dir("tmp"));
    env.insert(
        "PATH".to_owned(),
        "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_owned(),
    );
    env.insert("LANG".to_owned(), "C.UTF-8".to_owned());
    for name in [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
    ] {
        env.insert(name.to_owned(), proxy.clone());
    }
    // Nothing bypasses the proxy.
    env.insert("NO_PROXY".to_owned(), String::new());
    env.insert("no_proxy".to_owned(), String::new());
    env
}

fn invalid_key(key: &str) -> Error {
    Error::new(
        ErrorCode::RequestInvalid,
        format!(
            "`{}` is not an environment key; a key is 64 hexadecimal characters",
            key.escape_debug()
        ),
    )
}

/// The path of the plan's lockfile inside the bundle. The name must stay
/// inside the bundle, and the file must be a regular file, not a link out
/// of it.
fn lockfile_in_bundle(bundle_dir: &Path, name: &str) -> Result<PathBuf> {
    let missing = |why: &str| {
        Error::new(
            ErrorCode::PlanLockfileMissing,
            format!("the lockfile `{name}` {why}"),
        )
    };
    let relative = Path::new(name);
    if name.is_empty()
        || !relative
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
    {
        return Err(missing("is not a path inside the bundle"));
    }
    let path = bundle_dir.join(relative);
    // No part of the path below the bundle may be a link.
    let mut walked = bundle_dir.to_path_buf();
    for component in relative.components() {
        walked.push(component);
        match std::fs::symlink_metadata(&walked) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(missing("is or lies behind a link, which is not followed"));
            }
            Ok(_) => {}
            Err(_) => return Err(missing("is not in the bundle")),
        }
    }
    if !path.is_file() {
        return Err(missing("is not a file"));
    }
    Ok(path)
}

pub(crate) fn read_lockfile(path: &Path) -> Result<String> {
    let missing = |why: String| {
        Error::new(
            ErrorCode::PlanLockfileMissing,
            format!("the lockfile `{}` {why}", path.display()),
        )
    };
    let meta =
        std::fs::symlink_metadata(path).map_err(|e| missing(format!("cannot be read: {e}")))?;
    if !meta.is_file() {
        return Err(missing("is not a regular file".to_owned()));
    }
    if meta.len() > lock_hosts::MAX_LOCKFILE_BYTES {
        return Err(missing(format!(
            "is larger than {} bytes",
            lock_hosts::MAX_LOCKFILE_BYTES
        )));
    }
    std::fs::read_to_string(path).map_err(|e| missing(format!("cannot be read as text: {e}")))
}

/// Whether a host the proxy refused was asked for on another port than 443:
/// the proxy's report then names the port. Such a name cannot stand in
/// `repositories.allowed_hosts`.
fn names_a_port(denied: &str) -> bool {
    denied.contains(':')
}

/// What to say of such a host.
const ONLY_PORT_443: &str = "a build reaches port 443 only. Serve it on port 443, for example \
     behind a reverse proxy, with its host in `repositories.allowed_hosts`";

/// Why a build's command failed, from what the proxy saw and what the tool
/// printed.
pub(crate) fn classify_failure(
    step: usize,
    code: Option<i32>,
    tail: &str,
    proxy: &ProxyReport,
) -> Error {
    let last_lines: Vec<&str> = tail.lines().rev().take(12).collect();
    let last_lines: String = last_lines.into_iter().rev().collect::<Vec<_>>().join("\n");
    let detail = serde_json::json!({
        "step": step,
        "exit_code": code,
        "denied_hosts": proxy.denied,
        "unreachable_hosts": proxy.unreachable,
        "log_tail": last_lines,
    });
    if let Some(host) = proxy.denied.first() {
        let message = if names_a_port(host) {
            format!("the build tried to reach `{host}`, but {ONLY_PORT_443}")
        } else {
            format!(
                "the build tried to reach `{host}`, which is not in \
                 `repositories.allowed_hosts`. Add the host there if packages may come from it"
            )
        };
        return Error::new(ErrorCode::RestoreRepositoryDenied, message).with_detail(detail);
    }
    let lower = tail.to_ascii_lowercase();
    let network_words = [
        "failed to fetch",
        "error sending request",
        "connection refused",
        "connection reset",
        "dns error",
        "failed to lookup address",
        "timed out",
        "tunnel error",
        "unsuccessful tunnel",
        "certificate",
        "cannot open url",
        "could not resolve host",
    ];
    if !proxy.unreachable.is_empty() || network_words.iter().any(|w| lower.contains(w)) {
        let host = proxy
            .unreachable
            .first()
            .map(|h| format!(" `{h}`"))
            .unwrap_or_default();
        return Error::new(
            ErrorCode::RestoreRepositoryUnreachable,
            format!(
                "the build could not download from the package repository{host}. Check the \
                 server's network and the repository, then deploy again. The build log has \
                 the tool's own message"
            ),
        )
        .with_detail(detail);
    }
    Error::new(
        ErrorCode::RestorePackageBuildFailed,
        format!(
            "restoring the environment failed in step {} (exit code {}). The end of the \
             build log:\n{last_lines}",
            step + 1,
            code.map_or_else(|| "none, ended by a signal".to_owned(), |c| c.to_string())
        ),
    )
    .with_detail(detail)
}

pub(crate) fn log_tail(path: &Path, bytes: u64) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut file) = std::fs::File::open(path) else {
        return String::new();
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let _ = file.seek(SeekFrom::Start(len.saturating_sub(bytes)));
    let mut data = Vec::new();
    // The build may still be writing.
    let _ = file.take(bytes).read_to_end(&mut data);
    String::from_utf8_lossy(&data).into_owned()
}

pub(crate) fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

/// Writes the file `name` into an environment, or into the directory
/// `subdir` of it, without following a link.
///
/// The tree was filled by a build, which runs code of the bundle and may
/// have left a link where the Hub writes next: a link in place of the
/// directory would send the file elsewhere, and one in place of the file
/// would have the Hub overwrite what the link names. So the directories
/// are opened without following links, the text goes into a new file,
/// and that file is renamed into place, which replaces a link and never
/// goes through it.
pub(crate) fn write_in_env(
    env_dir: &Path,
    subdir: Option<&str>,
    name: &str,
    bytes: &[u8],
) -> std::io::Result<()> {
    use rustix::fs::{AtFlags, CWD, Mode, OFlags, fchmod, mkdirat, openat, renameat, unlinkat};
    use rustix::io::Errno;
    use std::io::Write;

    let directory = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut dir = openat(CWD, env_dir, directory, Mode::empty())?;
    if let Some(subdir) = subdir {
        let made = match mkdirat(&dir, subdir, Mode::from_raw_mode(0o755)) {
            Ok(()) => true,
            Err(Errno::EXIST) => false,
            Err(e) => return Err(e.into()),
        };
        dir = openat(&dir, subdir, directory, Mode::empty()).map_err(|e| {
            std::io::Error::new(
                std::io::Error::from(e).kind(),
                format!(
                    "`{subdir}` in the environment is not a directory: the build left a link \
                     or a file under the name ({e})"
                ),
            )
        })?;
        // The mode is set, not left to the umask: an instance runs as
        // another user and must read what is here, and the packaged Hub
        // runs with `UMask=0077`.
        if made {
            fchmod(&dir, Mode::from_raw_mode(0o755))?;
        }
    }
    let tmp = format!(".{name}.tmp");
    // Whatever has this name is not the Hub's. Removing does not follow a
    // link either.
    match unlinkat(&dir, &tmp, AtFlags::empty()) {
        Ok(()) | Err(Errno::NOENT) => {}
        Err(e) => return Err(e.into()),
    }
    let create = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW;
    let fd = openat(
        &dir,
        &tmp,
        create | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o644),
    )?;
    fchmod(&fd, Mode::from_raw_mode(0o644))?;
    let mut file = std::fs::File::from(fd);
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    renameat(&dir, &tmp, &dir, name)?;
    Ok(())
}

/// Writes the Hub's launch scripts into an environment that is about to
/// be finished. A name that is not a plain file name is refused, and no
/// link a build left is followed: nothing is written outside
/// `<env>/openseat/`.
fn write_scripts(env_dir: &Path, scripts: &[(String, String)]) -> std::io::Result<()> {
    if scripts.is_empty() {
        return Ok(());
    }
    for (name, text) in scripts {
        let plain =
            !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\', '\0']);
        if !plain {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("`{name}` is not a file name"),
            ));
        }
        write_in_env(env_dir, Some(SCRIPT_DIR), name, text.as_bytes())?;
    }
    Ok(())
}

/// The record of the finished environment in `env_dir`, if it is one: a
/// tree and a record that the Hub's user owns and that no one else may
/// write, as the Hub leaves them. A record in a tree a build still owns,
/// which the build could have written, is not believed.
///
/// The directory that holds the environment is opened first, and the
/// tree and its record are opened from there by name (C69): on a file
/// system that several nodes share, an environment that another node
/// has just finished is found, where a look at the path alone could be
/// answered from what this node remembered of the directory. No link is
/// followed, and what is judged is the file that was opened.
///
/// One guarded call (C74): on a data directory that does not answer
/// there is no record, within the limit of one call.
fn read_record(env_dir: &Path, key: &str) -> Option<EnvRecord> {
    if !is_key(key) {
        return None;
    }
    let (env_dir, key) = (env_dir.to_owned(), key.to_owned());
    files::call_blocking(move || Ok(read_record_now(&env_dir, &key)))
        .ok()
        .flatten()
}

/// The most bytes of a record that are read.
const RECORD_MAX_BYTES: u64 = 1024 * 1024;

/// The work of [`read_record`].
fn read_record_now(env_dir: &Path, key: &str) -> Option<EnvRecord> {
    use rustix::fs::{Mode, OFlags, openat};
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;
    let hub = rustix::process::geteuid().as_raw();
    let the_hubs = |meta: &std::fs::Metadata| meta.uid() == hub && meta.mode() & 0o002 == 0;
    let (parent, name) = (env_dir.parent()?, env_dir.file_name()?);
    let dirs = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let parent = rustix::fs::open(
        parent,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    let dir = std::fs::File::from(openat(&parent, name, dirs, Mode::empty()).ok()?);
    let meta = dir.metadata().ok()?;
    if !meta.is_dir() || !the_hubs(&meta) {
        return None;
    }
    let file = openat(
        &dir,
        RECORD_FILE,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .ok()?;
    let file = std::fs::File::from(file);
    let meta = file.metadata().ok()?;
    if !meta.is_file() || !the_hubs(&meta) {
        return None;
    }
    let mut text = Vec::new();
    file.take(RECORD_MAX_BYTES).read_to_end(&mut text).ok()?;
    let record: EnvRecord = serde_json::from_slice(&text).ok()?;
    (record.key == key).then_some(record)
}

/// Where an environment built for another platform waits while it is
/// built again: beside it, under a name that is never a key.
fn replaced_path(env_dir: &Path, key: &str) -> PathBuf {
    env_dir.with_file_name(format!(".replaced-{key}"))
}

/// Where the Hub notes the build of a key under way: the build's id,
/// written before the build begins and removed once the Hub has finished
/// the environment, or has removed what the build left. While the note is
/// there, nothing at the key's place is believed finished, whatever
/// record it holds.
fn building_path(env_dir: &Path, key: &str) -> PathBuf {
    env_dir.with_file_name(format!(".building-{key}"))
}

/// Where an environment, or an earlier one set aside, goes to be removed:
/// beside it, under a name that is never a key and never put back.
fn removing_path(env_dir: &Path, key: &str) -> PathBuf {
    env_dir.with_file_name(format!(".removing-{key}"))
}

/// Removes a tree after renaming it to `doomed`, so that a removal that
/// stops half-way leaves nothing of it where it was. What an earlier
/// removal left at `doomed` goes first. Succeeds when there is nothing.
fn retire(path: &Path, doomed: &Path) -> std::io::Result<()> {
    remove_tree(doomed)?;
    match std::fs::rename(path, doomed) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        other => other?,
    }
    hub_remove(doomed)
}

/// The note under a temporary name, while it is written.
fn new_note_path(note: &Path) -> PathBuf {
    let mut name = note.as_os_str().to_owned();
    name.push(".new");
    PathBuf::from(name)
}

/// Writes the note whole, or not at all: under a temporary name, synced,
/// then renamed into place.
fn write_note(note: &Path, build: BuildId) -> std::io::Result<()> {
    use std::io::Write;
    // The environments' directory, as a build makes it.
    if let Some(parent) = note.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let new = new_note_path(note);
    remove_note(&new)?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&new)?;
    file.write_all(build.to_string().as_bytes())?;
    file.sync_all()?;
    std::fs::rename(&new, note)
}

/// What the key's note says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Note {
    /// No note: no build of the key is under way or was cut off.
    Absent,
    /// The build of this id.
    Build(BuildId),
    /// A note that cannot be read, is empty or is not understood: a crash
    /// of an earlier Hub, or a note of a newer one. Not taken for any
    /// build's own.
    Unknown,
}

fn read_note(note: &Path) -> Note {
    match std::fs::read_to_string(note) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Note::Absent,
        Err(_) => Note::Unknown,
        Ok(text) => text.trim().parse().map_or(Note::Unknown, Note::Build),
    }
}

/// The builds that a note names, each with the name of the tree it makes, for
/// whoever removes what builds left. `None` for a note that is not understood.
pub fn noted_builds(layout: &Layout) -> std::io::Result<Vec<(String, Option<BuildId>)>> {
    let dir = layout.environment("x").with_file_name("");
    let entries = match std::fs::read_dir(&dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        other => other?,
    };
    let mut builds = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(tree) = name.to_str().and_then(|n| n.strip_prefix(".building-")) else {
            continue;
        };
        let tree = tree.strip_suffix(".new").unwrap_or(tree);
        match read_note(&entry.path()) {
            Note::Absent => {}
            Note::Build(id) => builds.push((tree.to_owned(), Some(id))),
            Note::Unknown => builds.push((tree.to_owned(), None)),
        }
    }
    Ok(builds)
}

/// The error for a note that is not understood ([`Note::Unknown`]): what
/// lies at the key's place is left as it is, for the operator.
fn unknown_note(note: &Path) -> Error {
    let mut error = Error::new(
        ErrorCode::RestoreBuildNoteUnknown,
        format!(
            "the note of a build of this environment, `{}`, is empty or not understood, so \
             the Hub does not know which build it names, and leaves the environment as it is. \
             An operator clears it once no build of it runs: see `restore.build_note_unknown` \
             in the troubleshooting guide",
            note.display()
        ),
    );
    error.detail = Some(serde_json::json!({ "note": note.display().to_string() }));
    error
}

/// Removes a note. Succeeds when there is none.
fn remove_note(note: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(note) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// The record of a finished environment at `env_dir`, believed only as
/// the Hub wrote it: no note of a build under way, and a tree the Hub
/// owns ([`read_record`]). One guarded call, the look for the note
/// with it (stage 5, C128(4)); for code that is not a task.
fn finished_record(env_dir: &Path, key: &str) -> Option<EnvRecord> {
    let (env_dir, key) = (env_dir.to_owned(), key.to_owned());
    files::call_blocking(move || Ok(finished_now(&env_dir, &key)))
        .ok()
        .flatten()
}

/// [`finished_record`] for a task: the guarded call is awaited.
async fn finished_awaited(env_dir: &Path, key: &str) -> Option<EnvRecord> {
    let (env_dir, key) = (env_dir.to_owned(), key.to_owned());
    files::call(move || Ok(finished_now(&env_dir, &key)))
        .await
        .ok()
        .flatten()
}

/// The work of [`finished_record`]. Blocking: in a guarded call.
fn finished_now(env_dir: &Path, key: &str) -> Option<EnvRecord> {
    if !is_key(key) {
        return None;
    }
    let note = building_path(env_dir, key);
    if std::fs::symlink_metadata(note).is_ok() {
        return None;
    }
    read_record_now(env_dir, key)
}

/// Removes what lies at an environment's place, as the Hub's user. Under
/// `systemd` a tree that is still a build's cannot be removed this way:
/// the runner discards it first. Tests mark such a tree with a file named
/// `owned-by-the-build`.
fn hub_remove(path: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    if path.join("owned-by-the-build").exists() {
        return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
    }
    remove_tree(path)
}

/// What a build that was cut off, by a failure, a cancel or a crash, left
/// at the key's place, put right under the key's lock: the runner
/// discards what is still the build's (stopping the build first), the
/// Hub removes the rest and the note, and an earlier environment moved
/// aside is put back. When the new one was finished, the earlier one is
/// removed instead, renamed first so that no part of it is ever put back.
/// What a removal cut off left (`.removing-<key>`) goes too. `discard` is
/// given the id the note names; a note that is not understood leaves
/// everything as it is and is the error.
///
/// The trees are removed off the runtime's threads, each under `lease`,
/// the key's lock, which goes only once the removal has ended, also when
/// this future is dropped (C133(2)). Without a lease (a drop that must end
/// in one poll, under the lock its build still holds), at once.
async fn heal_at(
    key: &str,
    env_dir: &Path,
    aside: &Path,
    lease: Option<&Lease>,
    discard: impl FnOnce(BuildId) -> BoxFuture<'static, Result<()>>,
) -> Result<()> {
    // Every look at the directory is a guarded call that is awaited
    // (stage 5, C128(4)): this function holds no thread of the runtime
    // on a directory that does not answer. See [`small`].
    let unanswered = |e: std::io::Error| io_error("cannot look at an environment", &e);
    let note = building_path(env_dir, key);
    let doomed = removing_path(env_dir, key);
    let (dir, own_key) = (env_dir.to_path_buf(), key.to_owned());
    let unfinished = small(lease, move || Ok(is_unfinished(&dir, &own_key)))
        .await
        .map_err(unanswered)?;
    if unfinished {
        let read = note.clone();
        let build = match small(lease, move || Ok(read_note(&read)))
            .await
            .map_err(unanswered)?
        {
            Note::Build(build) => build,
            // Without a note, a fresh id: the runner then discards by key.
            Note::Absent => BuildId::new(),
            Note::Unknown => return Err(unknown_note(&note)),
        };
        discard(build).await?;
        let unfinished = env_dir.to_path_buf();
        off_runtime(lease, move || hub_remove(&unfinished))
            .await
            .map_err(|e| io_error("cannot remove an unfinished environment", &e))?;
    }
    let (first, second) = (note.clone(), new_note_path(&note));
    small(lease, move || {
        remove_note(&first).and_then(|()| remove_note(&second))
    })
    .await
    .map_err(|e| io_error("cannot remove the note of a build", &e))?;
    let left = doomed.clone();
    if small(lease, move || Ok(is_there(&left)))
        .await
        .map_err(unanswered)?
    {
        let left = doomed.clone();
        off_runtime(lease, move || remove_tree(&left))
            .await
            .map_err(|e| io_error("cannot remove an environment", &e))?;
    }
    let (earlier, dir, own_key) = (aside.to_path_buf(), env_dir.to_path_buf(), key.to_owned());
    // Whether an earlier environment was moved aside, and if so whether
    // the new one is finished.
    let finished = small(lease, move || {
        Ok(is_there(&earlier).then(|| finished_now(&dir, &own_key).is_some()))
    })
    .await
    .map_err(unanswered)?;
    match finished {
        None => Ok(()),
        Some(true) => {
            let (aside, doomed) = (aside.to_path_buf(), doomed.clone());
            off_runtime(lease, move || retire(&aside, &doomed))
                .await
                .map_err(|e| io_error("cannot remove an earlier environment", &e))
        }
        Some(false) => {
            let (aside, dir) = (aside.to_path_buf(), env_dir.to_path_buf());
            small(lease, move || put_back(&aside, &dir))
                .await
                .map_err(|e| io_error("cannot put the earlier environment back", &e))
        }
    }
}

/// Whether something lies at `path`. No link is followed. Blocking.
fn is_there(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// Whether something lies at an environment's place that is not a
/// finished environment. Blocking.
fn is_unfinished(env_dir: &Path, key: &str) -> bool {
    is_there(env_dir) && finished_now(env_dir, key).is_none()
}

/// Moves the tree of an environment from one place to another: an
/// earlier one back to its place, or aside. Blocking.
fn put_back(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::rename(from, to)
}

/// One small call on the data directory from [`heal_at`]: a guarded call
/// that is awaited. Without a lease (a drop that must end in one poll)
/// the guarded call is waited for in the caller's thread, at most the
/// limit of one call.
async fn small<T: Send + 'static>(
    lease: Option<&Lease>,
    work: impl FnOnce() -> std::io::Result<T> + Send + 'static,
) -> std::io::Result<T> {
    if lease.is_none() {
        return files::call_blocking(work);
    }
    files::call(work).await
}

/// A build under way. When it fails, or its future is dropped (a cancel),
/// what it left is put right ([`heal_at`]): at once after a failure, and
/// from a task of its own, under the key's lock, after a cancel. With no
/// runtime left to run that task, the next call for the key does it.
///
/// It acts only for its own build: once the key's note names another
/// build, which can be a newer one cut off in turn, it leaves the key to
/// that build's clean-up and does nothing. The hold of a build in place
/// goes with it, so that nothing starts from the key before the earlier
/// environment is back. When putting it right fails, the failure is
/// logged for the operator and the hold is kept, with no time limit
/// ([`crate::backend::EnvironmentHold::keep_failed`]): the Hub tries
/// again at each use of the key and in its housekeeping, until the key is
/// put right or removed (C129(1)).
///
/// The build's scratch directory goes too, whatever became of the rest: it
/// is the build's own and may be large.
struct CutOff {
    key: String,
    env_dir: PathBuf,
    /// The scratch directory, and what a Rust build with a cache has beside
    /// it.
    scratch: Vec<PathBuf>,
    aside: PathBuf,
    build: BuildId,
    /// Its log, which is looked at once more when a cancel has stopped it.
    log: PathBuf,
    /// The runner's discard of this build: it stops the build first.
    discard: Option<BoxFuture<'static, Result<()>>>,
    lock: Arc<tokio::sync::Mutex<()>>,
    /// The hold of a build in place, let go after the heal.
    hold: Option<crate::backend::EnvironmentHold>,
    /// Nothing is left to put right from the drop.
    done: bool,
}

impl CutOff {
    /// Whether what lies at the key's place is still this build's to put
    /// right: the note names it. Without a note, no newer build is there
    /// either, as a build writes its note before it writes anything else.
    /// A note that is not understood is no build's own: the error.
    fn own(&self) -> Result<bool> {
        let note = building_path(&self.env_dir, &self.key);
        match read_note(&note) {
            Note::Absent => Ok(true),
            Note::Build(named) => Ok(named == self.build),
            Note::Unknown => Err(unknown_note(&note)),
        }
    }

    /// What a note of another build at the key's place means here: this
    /// build cannot say that the earlier environment is back, so the key
    /// stays held until a heal of the key does (C133(1)).
    fn not_own(&self) -> Error {
        Error::new(
            ErrorCode::DeployInterrupted,
            "the note at the key's place names another build; the earlier environment is put \
             back by the next heal of the key",
        )
    }

    /// Stores the hold in the key's `HeldKey` before the heal is awaited,
    /// so that a drop of the heal leaves the key held (C133(1)). Returns
    /// where it is kept, for the heal's success to let it go. A hold with
    /// no such place stays here and goes with the heal.
    fn keep_while_healing(&mut self) -> Option<Arc<crate::backend::HeldKey>> {
        let hold = self.hold.take()?;
        let healing = Error::new(
            ErrorCode::DeployInterrupted,
            "the earlier environment is being put back after a build in its place ended",
        );
        match hold.keep_until_healed(&healing) {
            Ok(held) => Some(held),
            Err(hold) => {
                self.hold = Some(hold);
                None
            }
        }
    }

    /// Called under the key's lock, `lease`.
    async fn heal_now(&mut self, lease: &Lease) -> Result<()> {
        let discard = self.discard.take();
        if !self.own()? {
            return Err(self.not_own());
        }
        heal_at(&self.key, &self.env_dir, &self.aside, Some(lease), |_| {
            discard.unwrap_or_else(|| Box::pin(async { Ok(()) }))
        })
        .await
    }

    /// Puts it right, under the key's lock; the hold is stored first and
    /// let go only when the heal succeeded. A failure is logged and keeps
    /// the hold; a drop during the heal is logged and keeps it too.
    async fn heal_or_hold(&mut self, lease: &Lease) {
        let kept = self.keep_while_healing();
        let mut cut = CutShort {
            key: self.key.clone(),
            kept: kept.clone(),
        };
        let healed = self.heal_now(lease).await;
        cut.kept = None;
        match healed {
            Ok(()) => {
                if let Some(kept) = kept {
                    kept.release();
                }
                drop(self.hold.take());
            }
            Err(e) => {
                self.failed(&e);
                if let Some(kept) = kept {
                    kept.update(e);
                }
            }
        }
    }

    /// Logs the failure where the operator reads it and keeps the hold
    /// (C129(1)).
    fn failed(&mut self, e: &Error) {
        tracing::error!(
            environment = %self.key,
            build = %self.build,
            "what a build in place left could not be put right, and the earlier environment is \
             not back: {}. Nothing starts from it; the Hub tries again at each use of it and \
             in its housekeeping",
            e.message
        );
        if let Some(hold) = self.hold.take() {
            hold.keep_failed(e);
        }
    }
}

/// Logs, when dropped while armed, that a heal after a build in place was
/// cut off: the key stays held (C133(1)).
struct CutShort {
    key: String,
    /// Where the hold is kept while the heal runs; `None` once it ended.
    kept: Option<Arc<crate::backend::HeldKey>>,
}

impl Drop for CutShort {
    fn drop(&mut self) {
        if let Some(kept) = self.kept.take() {
            // A try, and the reason says it was cut off (C137(10)).
            kept.cut();
            tracing::error!(
                environment = %self.key,
                "putting back the earlier environment after a build in its place was cut off; \
                 the key stays held, and the Hub tries again at each use of it and in its \
                 housekeeping"
            );
        }
    }
}

impl Drop for CutOff {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        // Without a runtime, the next call for the key puts it right; the
        // key stays held until then (C133(1)).
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            let cut = self.not_own();
            self.failed(&Error::new(
                cut.code,
                "the Hub stopped before the earlier environment was put back",
            ));
            return;
        };
        // The build that is dropped still holds the key's lock: what can
        // be done at once is done here, under it. A process build's
        // discard has nothing to wait for, so the earlier environment is
        // back when the drop returns.
        let mut waker = std::task::Context::from_waker(std::task::Waker::noop());
        if let Some(discard) = self.discard.as_mut()
            && let std::task::Poll::Ready(result) = discard.as_mut().poll(&mut waker)
        {
            self.discard = None;
            let healed = match self.own() {
                Ok(false) => Err(self.not_own()),
                Ok(true) => {
                    let mut heal = std::pin::pin!(heal_at(
                        &self.key,
                        &self.env_dir,
                        &self.aside,
                        None,
                        |_| { Box::pin(std::future::ready(result)) }
                    ));
                    // Nothing else in it waits: it ends in this one poll.
                    match heal.as_mut().poll(&mut waker) {
                        std::task::Poll::Ready(healed) => healed,
                        std::task::Poll::Pending => Err(Error::new(
                            ErrorCode::InstanceLost,
                            "putting it right did not end at once",
                        )),
                    }
                }
                Err(e) => Err(e),
            };
            if let Err(e) = healed {
                self.failed(&e);
            }
            // Under the key's lock, which this build and what it still has
            // in other threads hold until they have ended.
            let (lock, scratch) = (Arc::clone(&self.lock), std::mem::take(&mut self.scratch));
            let log = std::mem::take(&mut self.log);
            runtime.spawn(async move {
                let lease = Lease::take(&lock).await;
                logs::keep_last(log).await;
                remove_scratch(&scratch, &lease).await;
            });
            return;
        }
        let mut cut_off = CutOff {
            key: std::mem::take(&mut self.key),
            env_dir: std::mem::take(&mut self.env_dir),
            scratch: std::mem::take(&mut self.scratch),
            aside: std::mem::take(&mut self.aside),
            build: self.build,
            log: std::mem::take(&mut self.log),
            discard: self.discard.take(),
            lock: Arc::clone(&self.lock),
            hold: self.hold.take(),
            done: true,
        };
        // Held before the task waits for the lock: a task that never runs
        // (the runtime ends) leaves the key held (C133(1)).
        let kept = cut_off.keep_while_healing();
        // Made before the task: a task dropped before it ran, or while it
        // waits for the lock, is a heal cut off.
        let cut = CutShort {
            key: cut_off.key.clone(),
            kept: kept.clone(),
        };
        runtime.spawn(async move {
            let mut cut = cut;
            let lease = Lease::take(&cut_off.lock).await;
            let healed = cut_off.heal_now(&lease).await;
            cut.kept = None;
            match healed {
                Ok(()) => {
                    if let Some(kept) = kept {
                        kept.release();
                    }
                }
                Err(e) => {
                    cut_off.failed(&e);
                    if let Some(kept) = kept {
                        kept.update(e);
                    }
                }
            }
            // Last: the runner's discard has stopped the build.
            logs::keep_last(std::mem::take(&mut cut_off.log)).await;
            remove_scratch(&cut_off.scratch, &lease).await;
        });
    }
}

/// Removes the scratch directories of a build that was dropped. Its processes
/// were killed and nobody waited for them, so one may still end a write: it
/// is tried again for a short time. What stays is removed when the Hub
/// starts.
async fn remove_scratch(scratch: &[PathBuf], lease: &Lease) {
    for dir in scratch {
        let mut last = None;
        for wait in [0, 50, 250, 1000, 3000] {
            tokio::time::sleep(Duration::from_millis(wait)).await;
            let doomed = dir.clone();
            match off_runtime(Some(lease), move || remove_tree(&doomed)).await {
                Ok(()) => {
                    last = None;
                    break;
                }
                Err(e) => last = Some(e),
            }
        }
        if let Some(e) = last {
            tracing::warn!(
                "the scratch directory {} of a build that was cut off could not be removed: {e}",
                dir.display()
            );
        }
    }
}

/// Marks an environment as finished: writes its record under a temporary
/// name, renames it into place without following a link, and makes the
/// tree read-only.
fn finish(env_dir: &Path, record: &EnvRecord) -> std::io::Result<()> {
    let text = serde_json::to_vec_pretty(record).map_err(std::io::Error::other)?;
    write_in_env(env_dir, None, RECORD_FILE, &text)?;
    make_read_only(env_dir)
}

/// Takes the write permission from every file and directory of a tree.
/// Links are left as they are and never followed.
fn make_read_only(path: &Path) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Ok(());
    }
    if meta.is_dir() {
        for entry in std::fs::read_dir(path)? {
            make_read_only(&entry?.path())?;
        }
    }
    let mode = meta.permissions().mode();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode & !0o222))
}

/// Removes a tree that may hold read-only directories. Links are removed,
/// never followed. Succeeds when nothing is there.
/// What another removal of the same tree took first is not an error
/// (C129(4)).
pub(crate) fn remove_tree(path: &Path) -> std::io::Result<()> {
    let gone = |result: std::io::Result<()>| match result {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        other => other,
    };
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if !meta.is_dir() {
        return gone(std::fs::remove_file(path));
    }
    // A directory must be writable for its entries to be removed.
    let mode = meta.permissions().mode();
    gone(std::fs::set_permissions(
        path,
        std::fs::Permissions::from_mode(mode | 0o700),
    ))?;
    let entries = match std::fs::read_dir(path) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in entries {
        match entry {
            Ok(entry) => remove_tree(&entry.path())?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    gone(std::fs::remove_dir(path))
}

/// The key's lock, shared by the call that took it and each blocking
/// removal it starts: the lock goes when the last of them ends, so a
/// removal whose caller was dropped still keeps it (C133(2)).
#[derive(Clone)]
struct Lease {
    _guard: Arc<tokio::sync::OwnedMutexGuard<()>>,
}

impl Lease {
    async fn take(lock: &Arc<tokio::sync::Mutex<()>>) -> Self {
        Self {
            _guard: Arc::new(Arc::clone(lock).lock_owned().await),
        }
    }
}

/// Runs a removal off the runtime's threads (C129(4)), keeping `lease`
/// until it has ended; without a lease, at once (a drop that must end in
/// one poll, under the lock its build holds).
async fn off_runtime(
    lease: Option<&Lease>,
    work: impl FnOnce() -> std::io::Result<()> + Send + 'static,
) -> std::io::Result<()> {
    let Some(lease) = lease else {
        return work();
    };
    let lease = lease.clone();
    tokio::task::spawn_blocking(move || {
        let done = work();
        drop(lease);
        done
    })
    .await
    .map_err(std::io::Error::other)?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::ReplaceCheck;

    fn platform() -> Platform {
        Platform {
            os: "ubuntu".into(),
            os_version: "24.04".into(),
            arch: "x86_64".into(),
            libc: None,
        }
    }

    type Change = Box<dyn Fn(&mut Parts)>;

    struct Parts {
        kind: EnvKind,
        procedure: u32,
        lockfile: String,
        version: String,
        path: String,
        platform: Platform,
        backend: String,
        cache: CacheScope,
        repositories: Vec<String>,
        tool: String,
        space: Option<SpaceId>,
        image: Option<String>,
    }

    impl Parts {
        fn new() -> Self {
            Self {
                kind: EnvKind::PythonUvLock,
                procedure: 1,
                lockfile: "aa".repeat(32),
                version: "3.13.1".into(),
                path: "/usr/bin/python3.13".into(),
                platform: platform(),
                backend: "systemd".into(),
                cache: CacheScope::none(),
                repositories: vec!["files.pythonhosted.org".into(), "pypi.org".into()],
                tool: "uv 0.11.0".into(),
                space: None,
                image: None,
            }
        }

        fn key(&self) -> String {
            environment_key(&KeyInput {
                kind: self.kind,
                procedure_version: self.procedure,
                lockfile_sha256: &self.lockfile,
                interpreter_version: &self.version,
                interpreter_path: &self.path,
                platform: &self.platform,
                backend: &self.backend,
                cache: &self.cache,
                repositories: &self.repositories,
                tool_version: &self.tool,
                private_space_id: self.space,
                image: self.image.as_deref(),
                rust: None,
                elixir: None,
            })
        }
    }

    fn step(command: &[&str], env: &[(&str, &str)]) -> PlanStep {
        PlanStep {
            command: command.iter().map(|c| (*c).to_owned()).collect(),
            env: env
                .iter()
                .map(|(n, v)| ((*n).to_owned(), (*v).to_owned()))
                .collect(),
        }
    }

    fn shared_spec(space: SpaceId) -> EnvironmentSpec {
        EnvironmentSpec {
            key: "a".repeat(64),
            kind: EnvKind::PythonUvLock,
            lockfile: "/data/bundles/s/b/uv.lock".into(),
            interpreter: Interpreter {
                version: "3.13.1".into(),
                path: "/opt/python/3.13.1/bin/python3".into(),
            },
            build_id: BuildId::new(),
            space_id: space,
            private_space_id: None,
            steps: Vec::new(),
            bundle: None,
            image: None,
            before_replacing: None,
            taking_up: None,
            rust: None,
            prebuilt: None,
            elixir: None,
        }
    }

    #[test]
    fn build_steps_make_the_environment_private_to_the_space_and_the_bundle() {
        let space = SpaceId::new();
        let dir = Path::new("/data/bundles/s/b");
        // Without steps nothing changes: the key every release computed.
        let plain = with_steps(shared_spec(space), &[], dir, "b1");
        assert_eq!(plain, shared_spec_like(&plain, space));
        assert_eq!(plain.key, "a".repeat(64));
        assert_eq!(plain.private_space_id, None);
        assert_eq!(plain.bundle, None);

        let steps = [step(
            &["{env}/bin/python", "{bundle}/build.py"],
            &[("A", "1")],
        )];
        let built = |space: SpaceId, steps: &[PlanStep], bundle: &str| {
            with_steps(shared_spec(space), steps, dir, bundle)
        };
        let first = built(space, &steps, "b1");
        assert!(is_key(&first.key));
        assert_ne!(first.key, plain.key);
        assert_eq!(first.private_space_id, Some(space));
        assert_eq!(first.bundle.as_deref(), Some(dir));
        assert_eq!(first.steps, steps);
        // The same again is the same environment.
        assert_eq!(built(space, &steps, "b1").key, first.key);
        // Another space, another bundle, another step, another variable,
        // another order: another environment.
        let mut keys = vec![
            first.key.clone(),
            built(SpaceId::new(), &steps, "b1").key,
            built(space, &steps, "b2").key,
            built(
                space,
                &[step(
                    &["{env}/bin/python", "{bundle}/other.py"],
                    &[("A", "1")],
                )],
                "b1",
            )
            .key,
            built(
                space,
                &[step(
                    &["{env}/bin/python", "{bundle}/build.py"],
                    &[("A", "2")],
                )],
                "b1",
            )
            .key,
            built(
                space,
                &[step(&["{env}/bin/python", "{bundle}/build.py"], &[])],
                "b1",
            )
            .key,
            built(space, &[steps[0].clone(), steps[0].clone()], "b1").key,
            // Parts cannot be shifted into each other.
            built(
                space,
                &[step(&["{env}/bin/python {bundle}/build.py"], &[("A", "1")])],
                "b1",
            )
            .key,
            built(
                space,
                &[step(
                    &["{env}/bin/python", "{bundle}/build.py", "A", "1"],
                    &[],
                )],
                "b1",
            )
            .key,
        ];
        let all = keys.len();
        keys.sort();
        keys.dedup();
        assert_eq!(keys.len(), all);
    }

    fn shared_spec_like(spec: &EnvironmentSpec, space: SpaceId) -> EnvironmentSpec {
        EnvironmentSpec {
            build_id: spec.build_id,
            ..shared_spec(space)
        }
    }

    #[test]
    fn the_steps_of_a_plan_are_placed_and_checked_before_anything_runs() {
        let space = SpaceId::new();
        let env_dir = Path::new("/data/envs/k");
        let bundle = Path::new("/data/bundles/s/b");
        let placed = |steps: &[PlanStep]| {
            extra_steps(&with_steps(shared_spec(space), steps, bundle, "b"), env_dir)
        };
        let steps = placed(&[step(
            &[
                "{env}/bin/python",
                "{bundle}/build.py",
                "--out={env}/x",
                "{{literal}}",
            ],
            &[("WHERE", "{bundle}/data")],
        )])
        .unwrap();
        assert_eq!(
            steps[0].command,
            [
                "/data/envs/k/bin/python",
                "/data/bundles/s/b/build.py",
                "--out=/data/envs/k/x",
                "{literal}"
            ]
        );
        assert_eq!(steps[0].env["WHERE"], "/data/bundles/s/b/data");
        assert!(placed(&[]).unwrap().is_empty());
        // A spec that was not made by a plan's check is checked here.
        for program in ["make", "/bin/sh", "{env}/../x", "{socket}"] {
            let error = placed(&[step(&[program], &[])]).unwrap_err();
            assert_eq!(error.code, ErrorCode::PlanScriptError, "{program}");
        }
        let error = placed(&[step(&["/usr/bin/true"], &[("PATH", "/x")])]).unwrap_err();
        assert_eq!(error.code, ErrorCode::PlanScriptError);
        // Steps without a bundle to read.
        let mut spec = with_steps(
            shared_spec(space),
            &[step(&["/usr/bin/true"], &[])],
            bundle,
            "b",
        );
        spec.bundle = None;
        assert!(extra_steps(&spec, env_dir).is_err());
    }

    /// A tree with the directory `d` (holding 1 MB) and the file `f`.
    fn swappable() -> (tempfile::TempDir, impl Fn() + Send + 'static) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("d")).unwrap();
        std::fs::write(dir.path().join("d/big"), vec![1u8; 1_000_000]).unwrap();
        std::fs::write(dir.path().join("f"), b"").unwrap();
        let (a, b) = (dir.path().join("d"), dir.path().join("f"));
        let swap = move || {
            rustix::fs::renameat_with(
                rustix::fs::CWD,
                &a,
                rustix::fs::CWD,
                &b,
                rustix::fs::RenameFlags::EXCHANGE,
            )
            .unwrap();
        };
        (dir, swap)
    }

    #[test]
    fn a_swap_that_happens_once_passes_and_one_in_a_loop_stops_the_build() {
        // Once: the walk is unsettled, walks again, and counts the tree.
        let (dir, swap) = swappable();
        let mut calls = 0;
        let size = measure_with(
            dir.path(),
            &mut || {
                calls += 1;
                if calls == 1 {
                    swap();
                }
            },
            &mut || {},
        );
        assert!((1_000_000..u64::MAX).contains(&size), "{size}");
        // At every look at an entry: over any limit.
        let (dir, swap) = swappable();
        assert_eq!(
            measure_with(dir.path(), &mut || swap(), &mut || {}),
            u64::MAX
        );
        // No swap: the plain figure.
        let (dir, _) = swappable();
        let size = measure_tree(dir.path());
        assert!((1_000_000..u64::MAX).contains(&size), "{size}");
    }

    #[test]
    fn an_entry_replaced_between_the_listing_and_its_status_is_not_missed() {
        // Once: the walk is unsettled, walks again, and counts the tree.
        let (dir, swap) = swappable();
        let mut calls = 0;
        let size = measure_with(dir.path(), &mut || {}, &mut || {
            calls += 1;
            if calls == 1 {
                swap();
            }
        });
        assert!((1_000_000..u64::MAX).contains(&size), "{size}");
        // After every listing: over any limit, and not a small figure that
        // hides the directory.
        let (dir, swap) = swappable();
        assert_eq!(
            measure_with(dir.path(), &mut || {}, &mut || swap()),
            u64::MAX
        );
        // A file replaced by another file is not a swap of a directory.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a"), vec![1u8; 100_000]).unwrap();
        std::fs::write(dir.path().join("spare"), vec![1u8; 100_000]).unwrap();
        let (a, spare) = (dir.path().join("a"), dir.path().join("spare"));
        let mut calls = 0;
        let size = measure_with(dir.path(), &mut || {}, &mut || {
            calls += 1;
            if calls == 1 {
                std::fs::rename(&spare, &a).unwrap();
            }
        });
        assert!(size < u64::MAX, "{size}");
    }

    #[test]
    fn a_tree_swapped_by_another_thread_in_a_loop_is_measured_without_hanging() {
        let (dir, swap) = swappable();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let swapper = std::thread::spawn(move || {
            while !flag.load(Ordering::Relaxed) {
                swap();
            }
        });
        let started = Instant::now();
        for _ in 0..200 {
            measure_tree(dir.path());
        }
        stop.store(true, Ordering::Relaxed);
        swapper.join().unwrap();
        assert!(started.elapsed() < Duration::from_secs(30));
    }

    #[test]
    fn a_tree_deeper_than_the_longest_path_is_measured() {
        use rustix::fs::{CWD, Mode, OFlags, mkdirat, openat};
        let dir = tempfile::tempdir().unwrap();
        let open = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let mut fd = openat(CWD, dir.path(), open, Mode::empty()).unwrap();
        let name = "d".repeat(200);
        for _ in 0..25 {
            mkdirat(&fd, name.as_str(), Mode::from_raw_mode(0o755)).unwrap();
            fd = openat(&fd, name.as_str(), open, Mode::empty()).unwrap();
        }
        let file = openat(
            &fd,
            "big",
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o644),
        )
        .unwrap();
        std::io::Write::write_all(&mut std::fs::File::from(file), &vec![1u8; 4_000_000]).unwrap();
        let size = measure_tree(dir.path());
        assert!((4_000_000..5_000_000).contains(&size), "{size}");
        // A directory with no modes of the Hub's own user is widened.
        use std::os::unix::fs::PermissionsExt;
        let odd = dir.path().join("odd");
        std::fs::create_dir(&odd).unwrap();
        std::fs::write(odd.join("a"), vec![1u8; 100_000]).unwrap();
        std::fs::set_permissions(&odd, std::fs::Permissions::from_mode(0o0)).unwrap();
        assert!(measure_tree(&odd) < u64::MAX);
        assert_eq!(measure_tree(&dir.path().join("none")), 0);
    }

    #[tokio::test]
    async fn a_local_build_past_its_disk_limit_ends_with_disk_limit() {
        DISK_MEASURE_MS.store(50, Ordering::Relaxed);
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let log = dir.path().join("build.log");
        std::fs::write(&log, "").unwrap();
        let job = |limit: Option<u64>, script: &str| BuildJob {
            build_id: BuildId::new(),
            kind: EnvKind::PythonUvLock,
            environment_key: "a".repeat(64),
            interpreter: "/usr/bin/python3".into(),
            proxy_port: 1,
            steps: vec![BuildStep {
                program: "/bin/sh".into(),
                args: vec!["-c".into(), script.into()],
            }],
            env: BTreeMap::from([("PATH".to_owned(), "/usr/bin:/bin".to_owned())]),
            workdir: project.clone(),
            log: log.clone(),
            timeout: Duration::from_secs(30),
            extra: Vec::new(),
            bundle: None,
            disk_limit: limit,
            watch: None,
            cache: None,
            rust: None,
            elixir: None,
        };
        let script = "head -c 4000000 /dev/zero > big; sleep 5";
        let started = Instant::now();
        let outcome = LocalRunner.run(&job(Some(1 << 20), script)).await.unwrap();
        assert_eq!(outcome, BuildOutcome::DiskLimit { step: 0 });
        assert!(started.elapsed() < Duration::from_secs(3));
        // Without a limit the same step runs to its end.
        std::fs::remove_file(project.join("big")).unwrap();
        let quick = "head -c 4000000 /dev/zero > big; sleep 0.3";
        let outcome = LocalRunner.run(&job(None, quick)).await.unwrap();
        assert_eq!(outcome, BuildOutcome::Succeeded);
        assert!(measure_tree(dir.path()) >= 4_000_000);
    }

    #[tokio::test]
    async fn the_environment_counts_with_the_scratch_and_the_peak_is_kept() {
        DISK_MEASURE_MS.store(50, Ordering::Relaxed);
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("scratch/project");
        let environment = dir.path().join("env");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir(&environment).unwrap();
        let log = dir.path().join("build.log");
        std::fs::write(&log, "").unwrap();
        let peak = Peak::default();
        let job = BuildJob {
            cache: None,
            build_id: BuildId::new(),
            kind: EnvKind::RustCargo,
            environment_key: "a".repeat(64),
            interpreter: "/usr/bin/cargo".into(),
            proxy_port: 0,
            steps: vec![BuildStep {
                program: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    format!(
                        "head -c 800000 /dev/zero > big; head -c 800000 /dev/zero > {}/big; sleep 5",
                        environment.display()
                    ),
                ],
            }],
            env: BTreeMap::from([("PATH".to_owned(), "/usr/bin:/bin".to_owned())]),
            workdir: project.clone(),
            log,
            timeout: Duration::from_secs(30),
            extra: Vec::new(),
            bundle: None,
            // Each alone is under the limit; together they are over it.
            disk_limit: Some(1_200_000),
            watch: Some(DiskWatch::new(environment, peak.clone())),
            rust: None,
            elixir: None,
        };
        let outcome = LocalRunner.run(&job).await.unwrap();
        assert_eq!(outcome, BuildOutcome::DiskLimit { step: 0 });
        assert!(peak.0.load(Ordering::Relaxed) >= 1_600_000);
    }

    #[tokio::test]
    async fn the_local_runner_runs_the_steps_of_the_plan_after_its_own_and_says_which_failed() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("build.log");
        std::fs::write(&log, "").unwrap();
        let job = |extra: Vec<PlanStep>| BuildJob {
            build_id: BuildId::new(),
            kind: EnvKind::PythonUvLock,
            environment_key: "a".repeat(64),
            interpreter: "/usr/bin/python3".into(),
            proxy_port: 1,
            steps: vec![BuildStep {
                program: "/usr/bin/sh".into(),
                args: vec!["-c".into(), "echo restore; echo first > order".into()],
            }],
            env: BTreeMap::from([
                ("PATH".to_owned(), "/usr/bin:/bin".to_owned()),
                ("OWNED".to_owned(), "by the build".to_owned()),
            ]),
            workdir: dir.path().to_path_buf(),
            log: log.clone(),
            timeout: Duration::from_secs(30),
            extra,
            bundle: Some(dir.path().to_path_buf()),
            disk_limit: None,
            watch: None,
            cache: None,
            rust: None,
            elixir: None,
        };
        let good = job(vec![
            step(
                &["/usr/bin/sh", "-c", "echo \"$MODE $OWNED\" >> order"],
                // The build's own variable is not replaced by a step's.
                &[("MODE", "release"), ("OWNED", "by the step")],
            ),
            step(
                &["/usr/bin/sh", "-c", "echo \"last ${MODE:-unset}\" >> order"],
                &[],
            ),
        ]);
        assert_eq!(
            LocalRunner.run(&good).await.unwrap(),
            BuildOutcome::Succeeded
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("order")).unwrap(),
            "first\nrelease by the build\nlast unset\n"
        );
        let text = std::fs::read_to_string(&log).unwrap();
        // The log names each step's program, and not its command, which
        // is the operator's text.
        assert!(text.contains("openseat: build step 1 of 2 of the content type: sh\n"));
        assert!(text.contains("openseat: build step 2 of 2 of the content type: sh\n"));
        assert!(!text.contains("OWNED") && !text.contains("last"), "{text}");
        // The build's own commands are written out as before.
        assert!(text.contains("$ "), "{text}");

        std::fs::write(&log, "").unwrap();
        let bad = job(vec![
            step(&["/usr/bin/true"], &[]),
            step(&["/usr/bin/sh", "-c", "exit 7"], &[]),
            step(&["/usr/bin/sh", "-c", "echo never >> order"], &[]),
        ]);
        // Step 2 of the plan is the third command of the build.
        assert_eq!(
            LocalRunner.run(&bad).await.unwrap(),
            BuildOutcome::Failed {
                step: 2,
                code: Some(7)
            }
        );
        assert!(
            !std::fs::read_to_string(dir.path().join("order"))
                .unwrap()
                .contains("never")
        );
    }

    #[test]
    fn the_key_is_stable() {
        let key = Parts::new().key();
        assert!(is_key(&key));
        assert_eq!(key, Parts::new().key());
        // A change to this value means every environment of every server is
        // built again on upgrade. Change it only on purpose.
        assert_eq!(
            key,
            "d0bcf799d6098272c891f65b0a0a4519d0e1bab87c6401f03f193aaa27b374a9"
        );
    }

    /// Environments as stage 3d recorded them, one of each shape, with
    /// their keys as stage 3d computed them (piece 4.3-D): the part
    /// `platform.image` exists only with an image, so none of these keys
    /// changes, byte for byte.
    #[test]
    fn the_keys_of_stage_3d_environments_are_the_same() {
        let space: SpaceId = "0193a5b0-0000-7000-8000-0000000000a1".parse().unwrap();
        let cases: Vec<(&str, Change, &str)> = vec![
            (
                "python uv.lock, shared",
                Box::new(|_| {}),
                "d0bcf799d6098272c891f65b0a0a4519d0e1bab87c6401f03f193aaa27b374a9",
            ),
            (
                "python pylock.toml, on process",
                Box::new(|p| {
                    p.kind = EnvKind::PythonPylock;
                    p.backend = "process".into();
                }),
                "4a9f62b412f70b14d359b83b56c11fce47d9b5bd4fb1fd82e774c35594d107d8",
            ),
            (
                "r renv.lock, with its repository",
                Box::new(|p| {
                    p.kind = EnvKind::RRenv;
                    p.version = "4.4.1".into();
                    p.path = "/opt/R/4.4.1/bin/Rscript".into();
                    p.repositories = vec!["https://packagemanager.example/cran".into()];
                    p.tool = "renv 1.1.5".into();
                }),
                "b8f8b0bac685dd26040d009684baa5e3cfdf19f9358444eace4759adfd49f1ff",
            ),
            (
                "python, private to its space",
                Box::new(move |p| p.space = Some(space)),
                "9065f440b37195b68fac07f652e23b76878e09d881a4540ca9e6c8b4e3b9767a",
            ),
            (
                "python on aarch64 Debian, no repositories",
                Box::new(|p| {
                    p.platform = Platform {
                        os: "debian".into(),
                        os_version: "13".into(),
                        arch: "aarch64".into(),
                        libc: None,
                    };
                    p.repositories.clear();
                }),
                "56b406e1d374328af2f0027863658601e3e21e28cf9165965f465a736da9e48a",
            ),
        ];
        for (name, change, recorded) in cases {
            let mut parts = Parts::new();
            change(&mut parts);
            assert_eq!(parts.key(), recorded, "{name}");
        }
    }

    #[test]
    fn a_python_or_r_environment_keeps_its_key_and_its_record_after_the_platform_learns_its_c_library()
     {
        let glibc = |version: &str| Libc {
            name: "glibc".into(),
            version: version.into(),
        };
        // The keys of two environments as the release before this one wrote
        // them: the platform's C library is not a part of the key.
        let mut python = Parts::new();
        python.platform.libc = Some(glibc("2.39"));
        assert_eq!(
            python.key(),
            "d0bcf799d6098272c891f65b0a0a4519d0e1bab87c6401f03f193aaa27b374a9"
        );
        let mut r = Parts::new();
        r.kind = EnvKind::RRenv;
        r.version = "4.4.1".into();
        r.path = "/opt/R/4.4.1/bin/Rscript".into();
        r.repositories = vec!["https://packagemanager.example/cran".into()];
        r.tool = "renv 1.1.5".into();
        r.platform.libc = Some(glibc("2.40"));
        assert_eq!(
            r.key(),
            "b8f8b0bac685dd26040d009684baa5e3cfdf19f9358444eace4759adfd49f1ff"
        );

        // A record the release before wrote has no `libc`.
        let before = serde_json::json!({
            "key": "a".repeat(64),
            "kind": "python_uv_lock",
            "platform": {"os": "ubuntu", "os_version": "24.04", "arch": "x86_64"},
            "interpreter": {"version": "3.13.1", "path": "/usr/bin/python3.13"},
            "private_space_id": null,
            "built_at": 1,
        });
        let record: EnvRecord = serde_json::from_value(before).unwrap();
        assert_eq!(record.platform.libc, None);
        let now = |libc: Option<Libc>| Platform { libc, ..platform() };
        assert!(!platform_changed(&record, &now(Some(glibc("2.39")))));
        assert!(!platform_changed(&record, &now(None)));
        assert!(platform_changed(
            &record,
            &Platform {
                arch: "aarch64".into(),
                ..now(Some(glibc("2.39")))
            }
        ));
        // A record this release wrote holds the C library, and it is
        // information only: the key of a Python or R environment does not
        // cover it, so a newer glibc, or none found, changes nothing.
        let mut with = record.clone();
        with.platform.libc = Some(glibc("2.39"));
        assert!(!platform_changed(&with, &now(Some(glibc("2.39")))));
        assert!(!platform_changed(&with, &now(Some(glibc("2.40")))));
        assert!(!platform_changed(&with, &now(None)));
        for kind in [EnvKind::PythonPylock, EnvKind::RRenv] {
            let mut other = with.clone();
            other.kind = kind;
            assert!(!platform_changed(&other, &now(Some(glibc("2.40")))));
            assert!(!kind_uses_libc(kind));
        }
        // The environment of one program is: the program runs with it.
        for kind in [
            EnvKind::RustCargo,
            EnvKind::PrebuiltBinary,
            EnvKind::ElixirMix,
        ] {
            let mut program = with.clone();
            program.kind = kind;
            assert!(kind_uses_libc(kind));
            assert!(platform_changed(&program, &now(Some(glibc("2.40")))));
            assert!(!platform_changed(&program, &now(Some(glibc("2.39")))));
        }
        // The operating system still counts.
        assert!(platform_changed(
            &with,
            &Platform {
                os_version: "26.04".into(),
                ..now(Some(glibc("2.39")))
            }
        ));
    }

    /// G-6: the keys as the release before `elixir_mix` made them. A change
    /// to one means that every environment of the kind is built again.
    #[test]
    fn the_keys_of_the_other_kinds_are_what_they_were() {
        let python = Parts::new();
        assert_eq!(
            python.key(),
            "d0bcf799d6098272c891f65b0a0a4519d0e1bab87c6401f03f193aaa27b374a9"
        );
        let mut r = Parts::new();
        r.kind = EnvKind::RRenv;
        r.version = "4.4.1".into();
        r.path = "/opt/R/4.4.1/bin/Rscript".into();
        r.repositories = vec!["https://packagemanager.example/cran".into()];
        r.tool = "renv 1.1.5".into();
        assert_eq!(
            r.key(),
            "b8f8b0bac685dd26040d009684baa5e3cfdf19f9358444eace4759adfd49f1ff"
        );
        let registries = ["crates-io https://index.crates.io".to_owned()];
        let program = |kind, version, path, tool, rust| {
            environment_key(&KeyInput {
                kind,
                procedure_version: 1,
                lockfile_sha256: &"aa".repeat(32),
                interpreter_version: version,
                interpreter_path: path,
                platform: &platform(),
                backend: "systemd",
                cache: &CacheScope::none(),
                repositories: &registries,
                tool_version: tool,
                private_space_id: Some("0193a5b0-0000-7000-8000-000000000001".parse().unwrap()),
                image: None,
                rust: Some(rust),
                elixir: None,
            })
        };
        let source = "bb".repeat(32);
        let rust = RustKey {
            libc: "glibc 2.39",
            source: &source,
            selection: "package=\nbin=app\nfeatures=\ndefault_features=true\nprofile=release\n",
            vendor: "",
            registries: &registries,
        };
        assert_eq!(
            program(
                EnvKind::RustCargo,
                "1.97.0",
                "/opt/rust/1.97.0/bin/cargo",
                "rustc 1.97.0",
                rust
            ),
            "0260409ceccfea663118a8398e211bcc96a3166ebafaaa2766d683df5598282e"
        );
        let uploaded = RustKey {
            libc: "glibc 2.39",
            source: "",
            selection: "hello",
            vendor: "",
            registries: &[],
        };
        assert_eq!(
            program(EnvKind::PrebuiltBinary, "", "", "copy", uploaded),
            "cfddb027521dbc8b013bf249828e4af7d928f5860f22c373e5bf232ed56c6b91"
        );
    }

    #[test]
    fn a_platform_with_a_c_library_writes_it_and_one_without_writes_nothing() {
        let without = serde_json::to_value(platform()).unwrap();
        assert!(without.get("libc").is_none(), "{without}");
        let with = serde_json::to_value(Platform {
            libc: Some(Libc {
                name: "glibc".into(),
                version: "2.39".into(),
            }),
            ..platform()
        })
        .unwrap();
        assert_eq!(
            with["libc"],
            serde_json::json!({"name": "glibc", "version": "2.39"})
        );
        // The platform of this host knows its C library when it has one.
        let here = Platform::detect();
        if let Some(libc) = &here.libc {
            assert_eq!(libc.name, "glibc");
            assert!(libc.version.contains('.'));
        }
        assert_eq!(
            Platform::from_os_release("ID=ubuntu\n", "x86_64").libc,
            None
        );
    }

    #[test]
    fn every_part_changes_the_key() {
        let base = Parts::new().key();
        let changes: Vec<Change> = vec![
            Box::new(|p| p.kind = EnvKind::PythonPylock),
            Box::new(|p| p.procedure = 2),
            Box::new(|p| p.lockfile = "bb".repeat(32)),
            Box::new(|p| p.version = "3.13.2".into()),
            Box::new(|p| p.path = "/opt/python/bin/python3.13".into()),
            Box::new(|p| p.platform.os = "debian".into()),
            Box::new(|p| p.platform.os_version = "26.04".into()),
            Box::new(|p| p.platform.arch = "aarch64".into()),
            Box::new(|p| p.backend = "podman".into()),
            Box::new(|p| p.cache.strategy = "shared".into()),
            Box::new(|p| p.cache.scope = "user:1".into()),
            Box::new(|p| p.cache.generation = 1),
            Box::new(|p| p.repositories.push("mirror.example".into())),
            Box::new(|p| p.tool = "uv 0.12.0".into()),
            Box::new(|p| p.space = Some(SpaceId::new())),
            Box::new(|p| p.image = Some(format!("sha256:{}", "cc".repeat(32)))),
        ];
        let mut seen = std::collections::HashSet::from([base]);
        for (n, change) in changes.iter().enumerate() {
            let mut parts = Parts::new();
            change(&mut parts);
            assert!(seen.insert(parts.key()), "case {n} did not change the key");
        }
    }

    #[test]
    fn an_image_is_a_part_only_when_there_is_one() {
        // Without an image the key is that of stage 3d (the test above);
        // two images give two keys, and an image differs from none.
        let none = Parts::new().key();
        let mut one = Parts::new();
        one.image = Some("aa".repeat(32));
        let mut two = Parts::new();
        two.image = Some("bb".repeat(32));
        assert_ne!(one.key(), none);
        assert_ne!(one.key(), two.key());
        // The image is its own part: it cannot be moved into the
        // architecture next to it.
        let mut shifted = Parts::new();
        shifted.platform.arch = format!("x86_64{}", "aa".repeat(32));
        assert_ne!(one.key(), shifted.key());
        // An empty id is still an image, and still another key.
        let mut empty = Parts::new();
        empty.image = Some(String::new());
        assert_ne!(empty.key(), none);
    }

    #[test]
    fn parts_cannot_be_shifted_into_each_other() {
        let mut a = Parts::new();
        a.version = "3.13".into();
        a.path = ".1/usr/bin/python".into();
        let mut b = Parts::new();
        b.version = "3.13.1".into();
        b.path = "/usr/bin/python".into();
        assert_ne!(a.key(), b.key());
        let mut c = Parts::new();
        c.repositories = vec!["a".into(), "b".into()];
        let mut d = Parts::new();
        d.repositories = vec!["ab".into()];
        assert_ne!(c.key(), d.key());
    }

    #[test]
    fn two_private_spaces_never_share() {
        let mut a = Parts::new();
        a.space = Some(SpaceId::new());
        let mut b = Parts::new();
        b.space = Some(SpaceId::new());
        assert_ne!(a.key(), b.key());
    }

    #[test]
    fn the_platform_is_read_from_os_release() {
        let text = "PRETTY_NAME=\"Ubuntu 24.04.5 LTS\"\nNAME=\"Ubuntu\"\nVERSION_ID=\"24.04\"\nID=ubuntu\nID_LIKE=debian\n";
        assert_eq!(Platform::from_os_release(text, "x86_64"), platform());
        let unknown = Platform::from_os_release("garbage\n=\nID=\n", "riscv64");
        assert_eq!(unknown.os, "unknown");
        assert_eq!(unknown.os_version, "unknown");
        let here = Platform::detect();
        assert!(!here.arch.is_empty());
    }

    #[test]
    fn an_environment_built_for_another_release_has_changed_platform() {
        let record = EnvRecord {
            key: "a".repeat(64),
            kind: EnvKind::PythonUvLock,
            platform: platform(),
            interpreter: Interpreter {
                version: "3.13.1".into(),
                path: "/usr/bin/python3".into(),
            },
            private_space_id: None,
            built_at: 0,
        };
        assert!(!platform_changed(&record, &platform()));
        let mut upgraded = platform();
        upgraded.os_version = "26.04".into();
        assert!(platform_changed(&record, &upgraded));
        let mut other_arch = platform();
        other_arch.arch = "aarch64".into();
        assert!(platform_changed(&record, &other_arch));
    }

    #[test]
    fn a_lockfile_name_cannot_leave_the_bundle() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = dir.path().join("bundle");
        std::fs::create_dir_all(bundle.join("sub")).unwrap();
        std::fs::write(bundle.join("uv.lock"), "version = 1").unwrap();
        std::fs::write(bundle.join("sub/uv.lock"), "version = 1").unwrap();
        std::fs::write(dir.path().join("outside.lock"), "secret").unwrap();
        std::os::unix::fs::symlink(dir.path().join("outside.lock"), bundle.join("link.lock"))
            .unwrap();
        std::os::unix::fs::symlink(dir.path(), bundle.join("up")).unwrap();

        assert!(lockfile_in_bundle(&bundle, "uv.lock").is_ok());
        assert!(lockfile_in_bundle(&bundle, "sub/uv.lock").is_ok());
        for name in [
            "../outside.lock",
            "/etc/passwd",
            "sub/../../outside.lock",
            "link.lock",
            "up/outside.lock",
            "missing.lock",
            "sub",
            "",
        ] {
            let err = lockfile_in_bundle(&bundle, name).unwrap_err();
            assert_eq!(err.code, ErrorCode::PlanLockfileMissing, "{name}");
        }
    }

    #[test]
    fn a_finished_tree_is_read_only_and_can_still_be_removed() {
        let dir = tempfile::tempdir().unwrap();
        let env = dir.path().join("env");
        std::fs::create_dir_all(env.join("lib/pkg")).unwrap();
        std::fs::write(env.join("lib/pkg/mod.py"), "x = 1").unwrap();
        std::fs::write(dir.path().join("target"), "outside").unwrap();
        std::os::unix::fs::symlink(dir.path().join("target"), env.join("link")).unwrap();
        make_read_only(&env).unwrap();
        let mode = |p: &Path| std::fs::symlink_metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&env) & 0o222, 0);
        assert_eq!(mode(&env.join("lib/pkg/mod.py")) & 0o222, 0);
        // What a link points to is not touched.
        assert_ne!(mode(&dir.path().join("target")) & 0o200, 0);
        remove_tree(&env).unwrap();
        assert!(!env.exists());
        assert!(dir.path().join("target").exists());
        remove_tree(&env).unwrap();
    }

    /// A name with a port cannot stand in `repositories.allowed_hosts`, so
    /// no message asks for that.
    #[test]
    fn a_refused_port_is_not_said_to_belong_in_allowed_hosts() {
        let report = |denied: &[&str]| ProxyReport {
            denied: denied.iter().map(|d| (*d).to_owned()).collect(),
            unreachable: vec![],
        };
        let port = report(&["files.example:8443"]);
        for e in [
            classify_failure(0, Some(1), "", &port),
            two_phase::denied(&port).unwrap(),
        ] {
            assert_eq!(e.code, ErrorCode::RestoreRepositoryDenied);
            for part in [
                "`files.example:8443`",
                "a build reaches port 443 only",
                "reverse proxy",
            ] {
                assert!(e.message.contains(part), "{part}: {e}");
            }
            assert!(!e.message.contains("add it"), "{e}");
            assert!(!e.message.contains("Add the host"), "{e}");
            assert_eq!(e.detail.unwrap()["denied_hosts"][0], "files.example:8443");
        }
        // Each kind gets its own advice.
        let both = two_phase::denied(&report(&["files.example:8443", "evil.example"])).unwrap();
        assert!(
            both.message.contains(
                "a connection to `evil.example` during the fetch; add it to `repositories.allowed_hosts`"
            ),
            "{both}"
        );
        assert!(both.message.contains("`files.example:8443`"), "{both}");
        assert!(both.message.contains("port 443 only"), "{both}");
    }

    #[test]
    fn failures_are_classified_by_what_the_proxy_saw_first() {
        let quiet = ProxyReport::default();
        let denied = ProxyReport {
            denied: vec!["evil.example".into()],
            unreachable: vec!["pypi.org".into()],
        };
        let err = classify_failure(1, Some(1), "error: Failed to fetch", &denied);
        assert_eq!(err.code, ErrorCode::RestoreRepositoryDenied);
        assert!(err.message.contains("evil.example"));

        let unreachable = ProxyReport {
            denied: vec![],
            unreachable: vec!["pypi.org".into()],
        };
        let err = classify_failure(1, Some(2), "", &unreachable);
        assert_eq!(err.code, ErrorCode::RestoreRepositoryUnreachable);
        assert!(err.message.contains("pypi.org"));

        let err = classify_failure(
            1,
            Some(2),
            "error: Failed to fetch `https://x`\n  dns error",
            &quiet,
        );
        assert_eq!(err.code, ErrorCode::RestoreRepositoryUnreachable);

        let err = classify_failure(
            1,
            Some(1),
            "x Failed to build `pkg==1.0`\nerror: command 'gcc' failed",
            &quiet,
        );
        assert_eq!(err.code, ErrorCode::RestorePackageBuildFailed);
        assert!(err.message.contains("gcc"));
        assert!(err.message.contains("step 2"));
        assert_eq!(err.detail.unwrap()["exit_code"], 1);
    }

    #[tokio::test]
    async fn a_key_that_is_not_a_hash_is_refused_everywhere() {
        let dir = tempfile::tempdir().unwrap();
        let builder = EnvBuilder::with_platform(
            Layout::new(dir.path().join("d"), dir.path().join("r")),
            BuildSettings::default(),
            platform(),
        );
        for key in [
            "",
            "../../etc",
            &"A".repeat(64),
            &"g".repeat(64),
            &"a".repeat(63),
        ] {
            assert!(builder.record(key).is_none());
            assert_eq!(builder.platform_changed(key), None);
            assert_eq!(
                builder
                    .remove(key, None, &LocalRunner)
                    .await
                    .unwrap_err()
                    .code,
                ErrorCode::RequestInvalid
            );
        }
        assert!(
            builder
                .remove(&"a".repeat(64), None, &LocalRunner)
                .await
                .is_ok()
        );
    }
    #[test]
    fn launch_scripts_are_written_into_the_environment_and_nowhere_else() {
        let dir = tempfile::tempdir().unwrap();
        let env = dir.path().join("env");
        std::fs::create_dir(&env).unwrap();
        write_scripts(&env, &[]).unwrap();
        assert!(
            !env.join(SCRIPT_DIR).exists(),
            "nothing to write, nothing made"
        );
        let scripts = vec![("run-x.py".to_owned(), "print('x')\n".to_owned())];
        write_scripts(&env, &scripts).unwrap();
        assert_eq!(
            std::fs::read_to_string(env.join("openseat/run-x.py")).unwrap(),
            "print('x')\n"
        );
        for hostile in ["../escape.py", "a/b.py", "", "..", "x\0y"] {
            let scripts = vec![(hostile.to_owned(), "x".to_owned())];
            assert!(write_scripts(&env, &scripts).is_err(), "{hostile:?}");
        }
        assert!(!dir.path().join("escape.py").exists());
    }

    /// The packaged Hub runs with `UMask=0077`, and an instance is another
    /// user. The umask belongs to the whole process, so the check runs
    /// this test program once more, with that umask and this test alone.
    #[test]
    fn launch_scripts_can_be_read_by_other_users_whatever_the_umask_of_the_hub() {
        const INNER: &str = "OPENSEAT_TEST_UNDER_UMASK_077";
        if std::env::var_os(INNER).is_none() {
            let ran = std::process::Command::new("sh")
                .args(["-c", "umask 077 && exec \"$0\" \"$@\""])
                .arg(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "env::tests::launch_scripts_can_be_read_by_other_users_whatever_the_umask_of_the_hub",
                    "--test-threads=1",
                ])
                .env(INNER, "1")
                .output()
                .unwrap();
            let output = String::from_utf8_lossy(&ran.stdout);
            assert!(ran.status.success(), "{output}");
            assert!(output.contains("1 passed"), "the inner test ran: {output}");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let env = dir.path().join("env");
        std::fs::create_dir(&env).unwrap();
        std::fs::write(env.join("probe"), "x").unwrap();
        assert_eq!(
            std::fs::metadata(env.join("probe"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600,
            "this process has the umask 077"
        );
        let scripts = vec![("run-x.py".to_owned(), "print('x')\n".to_owned())];
        write_scripts(&env, &scripts).unwrap();
        // Written again over itself, as when an environment is finished twice.
        write_scripts(&env, &scripts).unwrap();
        make_read_only(&env).unwrap();
        let mode = |path: &str| {
            std::fs::metadata(env.join(path))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777
        };
        assert_eq!(mode("openseat"), 0o555);
        assert_eq!(mode("openseat/run-x.py"), 0o444);
    }

    /// A directory outside the environment with a file a build wants
    /// overwritten.
    fn victim(dir: &Path) -> (PathBuf, PathBuf) {
        let outside = dir.join("outside");
        std::fs::create_dir(&outside).unwrap();
        let file = outside.join("victim");
        std::fs::write(&file, "untouched").unwrap();
        (outside, file)
    }

    #[test]
    fn a_launch_script_replaces_a_link_a_build_left_under_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let env = dir.path().join("env");
        std::fs::create_dir_all(env.join(SCRIPT_DIR)).unwrap();
        let (_, file) = victim(dir.path());
        let planted = env.join(SCRIPT_DIR).join("run-x.py");
        std::os::unix::fs::symlink(&file, &planted).unwrap();
        // The name the Hub writes under first is taken as well.
        std::os::unix::fs::symlink(&file, env.join(SCRIPT_DIR).join(".run-x.py.tmp")).unwrap();

        let scripts = vec![("run-x.py".to_owned(), "print('x')\n".to_owned())];
        write_scripts(&env, &scripts).unwrap();

        assert_eq!(std::fs::read_to_string(&file).unwrap(), "untouched");
        assert!(
            std::fs::symlink_metadata(&planted).unwrap().is_file(),
            "the script is a file of its own, not a link"
        );
        assert_eq!(std::fs::read_to_string(&planted).unwrap(), "print('x')\n");
        let left: Vec<_> = std::fs::read_dir(env.join(SCRIPT_DIR))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, ["run-x.py"], "nothing else is left behind");
    }

    #[test]
    fn launch_scripts_are_not_written_through_a_linked_script_directory() {
        let dir = tempfile::tempdir().unwrap();
        let (outside, _) = victim(dir.path());
        for kind in [EnvKind::PythonUvLock, EnvKind::RRenv] {
            let env = dir.path().join(format!("env-{kind:?}"));
            std::fs::create_dir(&env).unwrap();
            std::os::unix::fs::symlink(&outside, env.join(SCRIPT_DIR)).unwrap();
            let name = if kind == EnvKind::RRenv {
                "run-x.R"
            } else {
                "run-x.py"
            };
            let scripts = vec![(name.to_owned(), "x\n".to_owned())];
            let written = write_scripts(&env, &scripts);
            let err = written.unwrap_err();
            assert!(err.to_string().contains("link"), "{err}");
        }
        let left: Vec<_> = std::fs::read_dir(&outside)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, ["victim"], "nothing was written outside");
    }

    #[test]
    fn the_r_launch_script_and_the_record_replace_links_too() {
        let dir = tempfile::tempdir().unwrap();
        let env = dir.path().join("env");
        std::fs::create_dir_all(env.join(SCRIPT_DIR)).unwrap();
        let (_, file) = victim(dir.path());
        for planted in [
            env.join(SCRIPT_DIR).join("run-shiny.R"),
            env.join(RECORD_FILE),
            env.join(format!("{RECORD_FILE}.tmp")),
            env.join(format!(".{RECORD_FILE}.tmp")),
        ] {
            std::os::unix::fs::symlink(&file, planted).unwrap();
        }
        let scripts = vec![("run-shiny.R".to_owned(), "shiny::runApp()\n".to_owned())];
        write_scripts(&env, &scripts).unwrap();
        write_in_env(&env, None, RECORD_FILE, b"{}").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "untouched");
        assert!(
            std::fs::read_to_string(env.join("openseat/run-shiny.R"))
                .unwrap()
                .contains("shiny::runApp")
        );
        assert_eq!(
            std::fs::read_to_string(env.join(RECORD_FILE)).unwrap(),
            "{}"
        );
    }

    /// A stand-in for uv: `pip compile` writes the recorded `pylock.toml`
    /// to the file after `-o`, or does what `MODE` in the script says.
    fn fake_uv(dir: &Path, mode: &str) -> PathBuf {
        let lock = dir.join("recorded.pylock.toml");
        std::fs::write(
            &lock,
            include_str!("../../tests/fixtures/pylock/pylock.toml"),
        )
        .unwrap();
        let script = dir.join(format!("uv-{mode}"));
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nset -e\nmode={mode}\necho \"uv $*\"\n\
                 [ \"$1 $2\" = \"pip compile\" ] || exit 9\n\
                 [ -f requirements.txt ] || exit 8\n\
                 [ \"$UV_NO_CONFIG\" = 1 ] || exit 7\n\
                 case $mode in\n\
                 fail) echo 'No solution found when resolving dependencies: nosuchpkg' >&2; exit 1;;\n\
                 slow) sleep 30;;\n\
                 loud) yes 'much output' | head -c 60000000; echo 'No solution found at the end' >&2; exit 1;;\n\
                 esac\n\
                 for a in \"$@\"; do if [ \"$prev\" = -o ]; then cp {} \"$a\"; fi; prev=$a; done\n",
                lock.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    #[test]
    fn an_environment_in_an_image_has_the_image_in_its_key_and_its_spec() {
        let dir = tempfile::tempdir().unwrap();
        let uv = dir.path().join("uv");
        std::fs::write(&uv, "#!/bin/sh\necho 'uv 0.11.0'\n").unwrap();
        std::fs::set_permissions(&uv, std::fs::Permissions::from_mode(0o755)).unwrap();
        let bundle = dir.path().join("bundle");
        std::fs::create_dir(&bundle).unwrap();
        std::fs::write(
            bundle.join("uv.lock"),
            include_str!("../../tests/fixtures/uv/uv.lock"),
        )
        .unwrap();
        let settings = BuildSettings {
            uv,
            python: vec![Interpreter {
                version: "3.13.1".into(),
                path: "/usr/bin/python3".into(),
            }],
            ..BuildSettings::default()
        };
        let builder = EnvBuilder::with_platform(
            Layout::new(dir.path().join("d"), dir.path().join("r")),
            settings,
            platform(),
        );
        let plan = EnvironmentPlan::PythonUv {
            lockfile: "uv.lock".into(),
            python: None,
        };
        let space = SpaceId::new();
        let plain = builder.plan(&plan, &bundle, space).unwrap();
        assert_eq!(plain.image, None);
        let id = "ab".repeat(32);
        let inside = builder.plan_in_image(&plan, &bundle, space, &id).unwrap();
        assert_eq!(inside.image.as_deref(), Some(id.as_str()));
        assert_ne!(inside.key, plain.key, "the image is part of the key");
        let other = builder
            .plan_in_image(&plan, &bundle, space, &"cd".repeat(32))
            .unwrap();
        assert_ne!(other.key, inside.key, "another image, another key");
        // The key is the one computed with that image's id.
        let lockfile = hex(&Sha256::digest(
            include_str!("../../tests/fixtures/uv/uv.lock").as_bytes(),
        ));
        let (host, cache) = (platform(), CacheScope::none());
        let repositories = ["files.pythonhosted.org".to_owned(), "pypi.org".to_owned()];
        let input = |image| KeyInput {
            kind: EnvKind::PythonUvLock,
            procedure_version: PROCEDURE_VERSION,
            lockfile_sha256: &lockfile,
            interpreter_version: "3.13.1",
            interpreter_path: "/usr/bin/python3",
            platform: &host,
            backend: "process",
            cache: &cache,
            repositories: &repositories,
            tool_version: "uv 0.11.0",
            private_space_id: plain.private_space_id,
            image,
            rust: None,
            elixir: None,
        };
        assert_eq!(plain.key, environment_key(&input(None)));
        assert_eq!(inside.key, environment_key(&input(Some(&id))));
    }

    fn resolver(dir: &Path, mode: &str) -> (EnvBuilder, Layout) {
        let layout = Layout::new(dir.join("data"), dir.join("run"));
        std::fs::create_dir_all(layout.data_dir()).unwrap();
        let settings = BuildSettings {
            uv: fake_uv(dir, mode),
            python: vec![Interpreter {
                version: "3.13".into(),
                path: "/usr/bin/python3".into(),
            }],
            timeout: Duration::from_millis(1500),
            ..BuildSettings::default()
        };
        (
            EnvBuilder::with_platform(layout.clone(), settings, platform()),
            layout,
        )
    }

    fn resolve_request() -> ResolveRequest {
        ResolveRequest {
            id: BuildId::new(),
            requirements: "idna==3.10\n".into(),
            python: "3.13.1".into(),
        }
    }

    #[tokio::test]
    async fn a_resolution_writes_a_checked_pylock_and_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let (builder, layout) = resolver(dir.path(), "ok");
        let request = resolve_request();
        let (sink, lines) = LogSink::collect();
        let resolved = builder.resolve(&request, sink, &LocalRunner).await.unwrap();
        assert!(resolved.lockfile.contains("name = \"idna\""));
        assert_eq!(resolved.interpreter.version, "3.13");
        let lines = lines.lock().unwrap().join("\n");
        assert!(lines.contains("choosing package versions"), "{lines}");
        assert!(
            lines.contains("pip compile requirements.txt --format pylock.toml --python /usr/bin/python3 --python-version 3.13 --no-header --quiet -o"),
            "{lines}"
        );
        assert!(
            lines.contains(
                "for Python 3.13.1, with the server's interpreter /usr/bin/python3 (3.13)"
            ),
            "{lines}"
        );
        assert!(!layout.build(request.id).exists());
        assert!(!layout.environment(&resolve_key(request.id)).exists());
        // A key of a resolution is never one of an environment.
        assert_ne!(resolve_key(request.id), resolve_key(BuildId::new()));
    }

    #[tokio::test]
    async fn a_failed_or_slow_resolution_says_why_and_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let (builder, layout) = resolver(dir.path(), "fail");
        let request = resolve_request();
        let err = builder
            .resolve(&request, LogSink::discard(), &LocalRunner)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::RestorePackageBuildFailed, "{err:?}");
        assert!(err.message.contains("No solution found"), "{}", err.message);
        assert!(!layout.build(request.id).exists());

        let slow = tempfile::tempdir().unwrap();
        let (builder, layout) = resolver(slow.path(), "slow");
        let request = resolve_request();
        let began = Instant::now();
        let err = builder
            .resolve(&request, LogSink::discard(), &LocalRunner)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::RestoreTimeout, "{err:?}");
        assert!(began.elapsed() < Duration::from_secs(20));
        assert!(!layout.environment(&resolve_key(request.id)).exists());
    }

    /// The output of hostile code does not fill the disk: its beginning and
    /// its end are kept, and the error at the end is still told.
    #[tokio::test]
    async fn the_log_of_a_build_that_writes_without_end_stays_small() {
        let dir = tempfile::tempdir().unwrap();
        let (mut builder, layout) = resolver(dir.path(), "loud");
        builder.settings.timeout = Duration::from_secs(120);
        let request = resolve_request();
        let (sink, lines) = LogSink::collect();
        let err = builder
            .resolve(&request, sink, &LocalRunner)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::RestorePackageBuildFailed, "{err:?}");
        assert!(
            err.message.contains("No solution found at the end"),
            "{err:?}"
        );
        let log = std::fs::read_to_string(logs::build_log(&layout, request.id)).unwrap();
        assert!(log.len() as u64 <= logs::BUILD_ENDS.whole, "{}", log.len());
        assert!(log.starts_with("choosing package versions"));
        assert!(log.contains(logs::LEFT_OUT));
        assert!(log.ends_with("No solution found at the end\n"));
        let lines = lines.lock().unwrap();
        assert!(lines[0].starts_with("choosing package versions"));
        assert!(lines.iter().any(|l| l == logs::LEFT_OUT));
        assert_eq!(lines.last().unwrap(), "No solution found at the end");
    }

    /// A caller that gives up drops the resolution: its command is
    /// killed, and `discard_resolution` removes what it left.
    #[tokio::test]
    async fn a_resolution_given_up_is_discarded() {
        let dir = tempfile::tempdir().unwrap();
        let (builder, layout) = resolver(dir.path(), "slow");
        let request = resolve_request();
        let given_up = tokio::time::timeout(
            Duration::from_millis(300),
            builder.resolve(&request, LogSink::discard(), &LocalRunner),
        )
        .await;
        assert!(given_up.is_err(), "the stand-in waits");
        assert!(
            layout.build(request.id).exists(),
            "left by the dropped call"
        );
        builder.discard_resolution(request.id).await.unwrap();
        assert!(!layout.build(request.id).exists());
        assert!(!layout.environment(&resolve_key(request.id)).exists());
        // Again, with nothing left: it is idempotent.
        builder.discard_resolution(request.id).await.unwrap();
    }

    #[tokio::test]
    async fn a_resolution_refuses_options_and_unknown_interpreters_before_it_runs() {
        let dir = tempfile::tempdir().unwrap();
        let (builder, layout) = resolver(dir.path(), "ok");
        let mut hostile = resolve_request();
        hostile.requirements = "idna\n--index-url https://evil.example/simple\n".into();
        let err = builder
            .resolve(&hostile, LogSink::discard(), &LocalRunner)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::RequestInvalid);
        assert!(err.message.contains("line 2"), "{}", err.message);
        let mut old = resolve_request();
        old.python = "2.7".into();
        let err = builder
            .resolve(&old, LogSink::discard(), &LocalRunner)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::RestoreInterpreterUnavailable);
        assert!(
            !logs::build_log(&layout, hostile.id).exists(),
            "nothing ran"
        );
    }

    /// How the stand-in of a helper's build ends.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Ends {
        Never,
        Failing,
        Finished,
    }

    /// A runner whose build writes as a user of its own, as a `systemd`
    /// build unit does: the Hub cannot remove its tree (`hub_remove`
    /// refuses a tree marked `owned-by-the-build`), only `discard` can.
    /// The build may also plant a record of its own with this host's
    /// platform.
    struct Unit {
        layout: Layout,
        ends: Ends,
        plants: bool,
        /// Each discard as it is done.
        discarded: Arc<Mutex<Vec<(String, BuildId)>>>,
        /// The discard of this build waits for the gate, as the helper's
        /// does: the clean-up of a cancel then runs from a task.
        waits: Option<(BuildId, Arc<tokio::sync::Notify>)>,
        /// Told, as the discard of the build in `waits` begins to wait, so
        /// that a test cuts the call off at that point and not after a
        /// time that a loaded machine may not keep.
        reached: Option<Arc<tokio::sync::Notify>>,
        /// While set, each discard fails and removes nothing.
        failing: Option<Arc<std::sync::atomic::AtomicBool>>,
    }

    impl BuildRunner for Unit {
        async fn run(&self, job: &BuildJob) -> Result<BuildOutcome> {
            let env = self.layout.environment(&job.environment_key);
            std::fs::create_dir_all(env.join("lib")).unwrap();
            std::fs::write(env.join("owned-by-the-build"), "").unwrap();
            if self.plants {
                let record = EnvRecord {
                    key: job.environment_key.clone(),
                    kind: job.kind,
                    platform: platform(),
                    interpreter: Interpreter {
                        version: "3.13".into(),
                        path: "/usr/bin/python3".into(),
                    },
                    private_space_id: None,
                    built_at: 0,
                };
                std::fs::write(env.join(RECORD_FILE), serde_json::to_vec(&record).unwrap())
                    .unwrap();
            }
            match self.ends {
                Ends::Never => std::future::pending().await,
                Ends::Failing => Ok(BuildOutcome::Failed {
                    step: 0,
                    code: Some(1),
                }),
                Ends::Finished => {
                    // Handed over to the Hub.
                    std::fs::remove_file(env.join("owned-by-the-build")).unwrap();
                    Ok(BuildOutcome::Succeeded)
                }
            }
        }

        fn discard(&self, key: &str, build: BuildId) -> BoxFuture<'static, Result<()>> {
            let env = self.layout.environment(key);
            let (discarded, key) = (Arc::clone(&self.discarded), key.to_owned());
            let gate = self
                .waits
                .as_ref()
                .filter(|(id, _)| *id == build)
                .map(|(_, gate)| Arc::clone(gate));
            let failing = self.failing.clone();
            let reached = self.reached.clone();
            Box::pin(async move {
                if let Some(gate) = gate {
                    let wait = gate.notified();
                    tokio::pin!(wait);
                    // Registered with the gate before the test is told, so
                    // that its release is not missed either way.
                    wait.as_mut().enable();
                    if let Some(reached) = reached {
                        reached.notify_one();
                    }
                    wait.await;
                }
                if failing.is_some_and(|failing| failing.load(Ordering::SeqCst)) {
                    return Err(Error::new(
                        ErrorCode::InstanceLost,
                        "the helper did not answer",
                    ));
                }
                discarded.lock().unwrap().push((key, build));
                // The helper removes by key whatever a build left there.
                remove_tree(&env).unwrap();
                Ok(())
            })
        }
    }

    /// Does `change` in the directory `dir` of a finished environment,
    /// which is read-only: its mode is opened first and given back after,
    /// so that the test works for a user who is not root.
    fn in_sealed(dir: &Path, change: impl FnOnce() -> std::io::Result<()>) {
        let mode = std::fs::metadata(dir).unwrap().permissions().mode();
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode | 0o700)).unwrap();
        let changed = change();
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap();
        changed.unwrap();
    }

    /// A finished environment of this key, as a Hub of the host before an
    /// upgrade left it.
    fn built_for_another_platform(layout: &Layout, key: &str) -> PathBuf {
        let env = layout.environment(key);
        std::fs::create_dir_all(env.join("lib")).unwrap();
        std::fs::write(env.join("lib/earlier"), "earlier").unwrap();
        let mut before = platform();
        before.os_version = "22.04".into();
        let record = EnvRecord {
            key: key.to_owned(),
            kind: EnvKind::PythonUvLock,
            platform: before,
            interpreter: Interpreter {
                version: "3.13".into(),
                path: "/usr/bin/python3".into(),
            },
            private_space_id: None,
            built_at: 0,
        };
        finish(&env, &record).unwrap();
        env
    }

    fn in_place_spec(dir: &Path) -> EnvironmentSpec {
        let lockfile = dir.join("uv.lock");
        std::fs::write(&lockfile, include_str!("../../tests/fixtures/uv/uv.lock")).unwrap();
        EnvironmentSpec {
            lockfile,
            build_id: BuildId::new(),
            before_replacing: Some(ReplaceCheck::new(|| Box::pin(async { Ok(()) }))),
            taking_up: None,
            ..shared_spec(SpaceId::new())
        }
    }

    /// Waits up to two seconds for `done`.
    async fn until(done: impl Fn() -> bool) {
        for _ in 0..200 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// A build in place is moved aside only after its check, under the
    /// key's lock: a check that fails, or none at all, leaves the earlier
    /// environment where it was, and nothing is built.
    #[tokio::test]
    async fn a_build_in_place_moves_nothing_without_a_check_that_passes() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
        let builder =
            EnvBuilder::with_platform(layout.clone(), BuildSettings::default(), platform());
        let key = "c".repeat(64);
        let env = built_for_another_platform(&layout, &key);
        let discarded = Arc::new(Mutex::new(Vec::new()));
        let unit = Unit {
            layout: layout.clone(),
            ends: Ends::Finished,
            plants: false,
            discarded: Arc::clone(&discarded),
            waits: None,
            reached: None,
            failing: None,
        };
        let untouched = |builder: &EnvBuilder| {
            assert_eq!(builder.platform_changed(&key), Some(true));
            assert!(builder.record(&key).is_some(), "still at its place");
            assert!(!replaced_path(&env, &key).exists());
            assert!(!building_path(&env, &key).exists());
            assert_eq!(builder.builds_run(), 0);
        };

        let checked = Arc::new(AtomicU64::new(0));
        let mut spec = in_place_spec(dir.path());
        spec.key = key.clone();
        let count = Arc::clone(&checked);
        spec.before_replacing = Some(ReplaceCheck::new(move || {
            count.fetch_add(1, Ordering::Relaxed);
            Box::pin(async {
                Err(Error::new(
                    ErrorCode::DeployCancelled,
                    "still in use by a sharer",
                ))
            })
        }));
        let refused = builder
            .prepare(spec, LogSink::discard(), &unit)
            .await
            .unwrap_err();
        assert_eq!(refused.code, ErrorCode::DeployCancelled);
        assert_eq!(checked.load(Ordering::Relaxed), 1);
        untouched(&builder);

        let mut spec = in_place_spec(dir.path());
        spec.key = key.clone();
        spec.before_replacing = None;
        let refused = builder
            .prepare(spec, LogSink::discard(), &unit)
            .await
            .unwrap_err();
        assert_eq!(refused.code, ErrorCode::DeployUncheckedReplace, "{refused}");
        assert!(refused.message.contains("the Hub gave none"), "{refused}");
        untouched(&builder);
    }

    /// What a build writes after its caller went away, until it is stopped,
    /// is kept within the limit too: after a discard that waits, after one
    /// that does not, by a heal after a crash, and for a resolution.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_log_of_a_build_that_was_cut_off_is_kept_small() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
        let builder =
            EnvBuilder::with_platform(layout.clone(), BuildSettings::default(), platform());
        let long = || "still written\n".repeat((40 << 20) / 14);
        let size = |log: &Path| std::fs::metadata(log).map_or(0, |m| m.len());
        let kept = |log: &Path| {
            let text = std::fs::read_to_string(log).unwrap();
            assert!(
                text.len() as u64 <= logs::BUILD_ENDS.whole,
                "{}",
                text.len()
            );
            assert_eq!(text.matches(logs::LEFT_OUT).count(), 1);
            assert!(text.ends_with("the end\n"));
        };

        for waits in [true, false] {
            let gate = Arc::new(tokio::sync::Notify::new());
            let reached = Arc::new(tokio::sync::Notify::new());
            let mut spec = in_place_spec(dir.path());
            spec.key = if waits { "a" } else { "b" }.repeat(64);
            let log = logs::build_log(&layout, spec.build_id);
            let unit = Unit {
                layout: layout.clone(),
                ends: Ends::Never,
                plants: false,
                discarded: Arc::new(Mutex::new(Vec::new())),
                waits: waits.then(|| (spec.build_id, Arc::clone(&gate))),
                reached: waits.then(|| Arc::clone(&reached)),
                failing: None,
            };
            let env = layout.environment(&spec.key);
            {
                let mut build = std::pin::pin!(builder.prepare(spec, LogSink::discard(), &unit));
                let begun = async {
                    while !env.join("owned-by-the-build").exists() {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                };
                tokio::select! {
                    _ = &mut build => unreachable!("the build never ends"),
                    () = begun => {}
                }
                if !waits {
                    // Right before the cut: no look at the size comes between.
                    logs::append_line(&log, &format!("{}the end", long())).unwrap();
                }
            }
            if waits {
                reached.notified().await;
                // Behind the look that follows a drop: only the one after
                // the discard is left.
                tokio::time::sleep(Duration::from_secs(1)).await;
                logs::append_line(&log, &format!("{}the end", long())).unwrap();
                tokio::time::sleep(Duration::from_millis(600)).await;
                assert!(size(&log) > 39 << 20, "nobody looks at it meanwhile");
                gate.notify_one();
            }
            let since = std::time::Instant::now();
            while size(&log) > logs::BUILD_ENDS.whole {
                assert!(since.elapsed() < Duration::from_secs(20), "{waits}");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            kept(&log);
        }

        // The Hub stopped during a build: the next heal of the key.
        let key = "c".repeat(64);
        let (env, crashed) = (layout.environment(&key), BuildId::new());
        std::fs::create_dir_all(&env).unwrap();
        write_note(&building_path(&env, &key), crashed).unwrap();
        let log = logs::build_log(&layout, crashed);
        logs::append_line(&log, &format!("{}the end", long())).unwrap();
        builder.heal(&key, &LocalRunner).await.unwrap();
        kept(&log);

        let resolution = BuildId::new();
        let log = logs::build_log(&layout, resolution);
        logs::append_line(&log, &format!("{}the end", long())).unwrap();
        builder.discard_resolution(resolution).await.unwrap();
        kept(&log);
    }

    /// A cancelled build in place whose discard has to wait, as under
    /// `systemd`, is put right from a task: the starts stay held until the
    /// earlier environment is back, not only until the cancel.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_hold_of_a_cancelled_build_in_place_lasts_until_the_earlier_one_is_back() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
        let builder =
            EnvBuilder::with_platform(layout.clone(), BuildSettings::default(), platform());
        let key = "d".repeat(64);
        let env = built_for_another_platform(&layout, &key);
        let aside = replaced_path(&env, &key);
        let starts = Arc::new(tokio::sync::RwLock::new(()));
        let gate = Arc::new(tokio::sync::Notify::new());
        let discarded = Arc::new(Mutex::new(Vec::new()));

        let mut spec = in_place_spec(dir.path());
        spec.key = key.clone();
        let build = spec.build_id;
        spec.before_replacing = spec.before_replacing.map(|check| {
            check.holding(crate::backend::EnvironmentHold::new(
                Arc::clone(&starts).try_write_owned().unwrap(),
            ))
        });
        let unit = Unit {
            layout: layout.clone(),
            ends: Ends::Never,
            plants: true,
            discarded: Arc::clone(&discarded),
            waits: Some((build, Arc::clone(&gate))),
            reached: None,
            failing: None,
        };
        let cut = tokio::time::timeout(
            Duration::from_millis(200),
            builder.prepare(spec, LogSink::discard(), &unit),
        )
        .await;
        assert!(cut.is_err(), "the build was still running");

        // The discard waits: the earlier environment is not back yet, and
        // nothing may start.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(aside.exists());
        assert!(starts.try_read().is_err(), "starts are still held");

        gate.notify_one();
        until(|| !aside.exists() && starts.try_read().is_ok()).await;
        assert_eq!(*discarded.lock().unwrap(), vec![(key.clone(), build)]);
        assert_eq!(builder.platform_changed(&key), Some(true));
        assert_eq!(
            std::fs::read_to_string(env.join("lib/earlier")).unwrap(),
            "earlier"
        );
        assert!(!building_path(&env, &key).exists());
        assert!(starts.try_read().is_ok(), "the hold went with the heal");
    }

    /// A cancelled build whose discard has to wait, as under `systemd`: its
    /// scratch directory stays while the runner may still stop the build,
    /// which writes there, and goes once it has.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_scratch_of_a_cancelled_build_goes_after_a_discard_that_waits() {
        for failing in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
            let builder =
                EnvBuilder::with_platform(layout.clone(), BuildSettings::default(), platform());
            let gate = Arc::new(tokio::sync::Notify::new());
            let reached = Arc::new(tokio::sync::Notify::new());
            let mut spec = in_place_spec(dir.path());
            spec.key = "f".repeat(64);
            let build = spec.build_id;
            let scratch = layout.build(build);
            let env = layout.environment(&spec.key);
            let unit = Unit {
                layout: layout.clone(),
                ends: Ends::Never,
                plants: false,
                discarded: Arc::new(Mutex::new(Vec::new())),
                waits: Some((build, Arc::clone(&gate))),
                reached: Some(Arc::clone(&reached)),
                failing: failing.then(|| Arc::new(true.into())),
            };
            {
                let mut prepare = std::pin::pin!(builder.prepare(spec, LogSink::discard(), &unit));
                // Dropped once the build runs.
                loop {
                    let waited =
                        tokio::time::timeout(Duration::from_millis(5), prepare.as_mut()).await;
                    assert!(waited.is_err(), "the build does not end by itself");
                    if env.join("owned-by-the-build").exists() {
                        break;
                    }
                }
            }
            tokio::time::timeout(Duration::from_secs(20), reached.notified())
                .await
                .expect("the discard was not begun");
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(scratch.exists(), "removed while the build may still write");
            gate.notify_one();
            until(|| !scratch.exists()).await;
            assert!(!scratch.exists(), "left behind, failing: {failing}");
        }
    }

    /// The end of a log is as long as asked, also while its build writes on.
    #[test]
    fn the_end_of_a_log_that_still_grows_keeps_its_bound() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log");
        let mut log = std::fs::File::create(&path).unwrap();
        log.write_all(&[b'a'; 10_000]).unwrap();
        assert_eq!(log_tail(&path, 100), "a".repeat(100));
        assert_eq!(log_tail(&path, 20_000).len(), 10_000);
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let writer = std::thread::spawn(move || {
            let mut written = 0;
            while !stopped.load(Ordering::Relaxed) && written < 256 << 20 {
                log.write_all(&[b'b'; 64 * 1024]).unwrap();
                written += 64 * 1024;
            }
        });
        let since = std::time::Instant::now();
        while since.elapsed() < Duration::from_millis(300) {
            assert_eq!(log_tail(&path, 100).len(), 100);
        }
        stop.store(true, Ordering::Relaxed);
        writer.join().unwrap();
    }

    /// C133(1), (5): a build in place fails and its first heal is cut off
    /// (the call is dropped, as by a cancel, a time limit, a deletion or a
    /// stop of the backend, while the runner's discard waits). The hold
    /// was stored before the heal was awaited: the key stays held, with
    /// why, and starts stay refused, until a later heal puts the earlier
    /// environment back.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_first_heal_cut_off_after_a_failed_build_in_place_leaves_the_key_held() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
        let builder =
            EnvBuilder::with_platform(layout.clone(), BuildSettings::default(), platform());
        let key = "a".repeat(63) + "1";
        let env = built_for_another_platform(&layout, &key);
        let aside = replaced_path(&env, &key);
        let starts = Arc::new(tokio::sync::RwLock::new(()));
        let held = Arc::new(crate::backend::HeldKey::default());
        let gate = Arc::new(tokio::sync::Notify::new());
        let reached = Arc::new(tokio::sync::Notify::new());
        let mut spec = in_place_spec(dir.path());
        spec.key = key.clone();
        let build = spec.build_id;
        spec.before_replacing = spec.before_replacing.map(|check| {
            check.holding(crate::backend::EnvironmentHold::kept_by(
                Arc::clone(&starts).try_write_owned().unwrap(),
                Arc::clone(&held),
                Some("local".into()),
            ))
        });
        let unit = Unit {
            layout: layout.clone(),
            ends: Ends::Failing,
            plants: false,
            discarded: Arc::new(Mutex::new(Vec::new())),
            waits: Some((build, Arc::clone(&gate))),
            reached: Some(Arc::clone(&reached)),
            failing: None,
        };
        // Cut off as the discard begins to wait for the gate: after the
        // build has failed and the heal has begun, however long that took.
        let prepare = builder.prepare(spec, LogSink::discard(), &unit);
        let cut = tokio::select! {
            ended = prepare => Some(ended),
            () = reached.notified() => None,
        };
        assert!(cut.is_none(), "the heal waited for the discard");
        assert!(aside.exists(), "the earlier one is not back");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(starts.try_read().is_err(), "starts are still held");
        let failure = held.failure().expect("the key is held, with why");
        assert_eq!(failure.backend.as_deref(), Some("local"));
        assert!(failure.error.message.contains("cut off"), "{failure:?}");

        // A later heal of the key puts it back; the set of backends then
        // lets the hold go.
        gate.notify_one();
        builder.heal(&key, &unit).await.unwrap();
        assert!(!aside.exists());
        assert_eq!(
            std::fs::read_to_string(env.join("lib/earlier")).unwrap(),
            "earlier"
        );
        assert!(held.failure().is_some(), "let go only by the set");
        held.release();
        assert!(starts.try_read().is_ok());
    }

    /// C133(1), C137(10): a build in place dropped where no runtime is left
    /// to put it right (the Hub stops) keeps the key held, with why,
    /// instead of letting the hold go.
    #[test]
    fn a_build_in_place_dropped_without_a_runtime_leaves_the_key_held() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
        let key = "a".repeat(63) + "5";
        let env = built_for_another_platform(&layout, &key);
        let starts = Arc::new(tokio::sync::RwLock::new(()));
        let held = Arc::new(crate::backend::HeldKey::default());
        let cut_off = CutOff {
            key: key.clone(),
            env_dir: env.clone(),
            scratch: vec![dir.path().join("scratch")],
            aside: replaced_path(&env, &key),
            build: BuildId::new(),
            log: PathBuf::new(),
            discard: Some(Box::pin(std::future::pending())),
            lock: Arc::default(),
            hold: Some(crate::backend::EnvironmentHold::kept_by(
                Arc::clone(&starts).try_write_owned().unwrap(),
                Arc::clone(&held),
                Some("local".into()),
            )),
            done: false,
        };
        std::thread::spawn(move || drop(cut_off)).join().unwrap();
        let failure = held.failure().expect("the key is held, with why");
        assert!(failure.error.message.contains("stopped"), "{failure:?}");
        assert!(!failure.healing);
        assert!(starts.try_read().is_err(), "starts are still held");
    }

    /// C133(1): a build in place cancelled during its build keeps the key
    /// held in its `HeldKey` from the moment it is dropped, before the task
    /// that puts it right runs, and the hold goes once that task has put
    /// the earlier environment back.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancelled_build_in_place_is_held_before_its_heal_runs() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
        let builder =
            EnvBuilder::with_platform(layout.clone(), BuildSettings::default(), platform());
        let key = "a".repeat(63) + "2";
        let env = built_for_another_platform(&layout, &key);
        let aside = replaced_path(&env, &key);
        let starts = Arc::new(tokio::sync::RwLock::new(()));
        let held = Arc::new(crate::backend::HeldKey::default());
        let gate = Arc::new(tokio::sync::Notify::new());
        let mut spec = in_place_spec(dir.path());
        spec.key = key.clone();
        let build = spec.build_id;
        spec.before_replacing = spec.before_replacing.map(|check| {
            check.holding(crate::backend::EnvironmentHold::kept_by(
                Arc::clone(&starts).try_write_owned().unwrap(),
                Arc::clone(&held),
                Some("local".into()),
            ))
        });
        let unit = Unit {
            layout: layout.clone(),
            ends: Ends::Never,
            plants: false,
            discarded: Arc::new(Mutex::new(Vec::new())),
            waits: Some((build, Arc::clone(&gate))),
            reached: None,
            failing: None,
        };
        let cut = tokio::time::timeout(
            Duration::from_millis(200),
            builder.prepare(spec, LogSink::discard(), &unit),
        )
        .await;
        assert!(cut.is_err());
        assert!(held.failure().is_some(), "held as soon as it is dropped");
        assert!(starts.try_read().is_err());

        gate.notify_one();
        until(|| !aside.exists() && held.failure().is_none()).await;
        assert!(held.failure().is_none(), "the heal succeeded");
        assert!(starts.try_read().is_ok());
        assert_eq!(builder.platform_changed(&key), Some(true));
    }

    /// A tree of `files` files under `dir/big`, large enough that its
    /// removal takes a while.
    fn large_tree(dir: &Path, files: usize) {
        for n in 0..files {
            let sub = dir.join("big").join(format!("{}", n / 1000));
            if n % 1000 == 0 {
                std::fs::create_dir_all(&sub).unwrap();
            }
            std::fs::write(sub.join(format!("{n}")), "").unwrap();
        }
    }

    /// C133(2), (5): every blocking removal of a key's tree keeps the key's
    /// lock until it has ended, also when its caller is dropped: a build of
    /// the same key waits for it. The removal of a key, and the removal of
    /// an unfinished tree inside a heal.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_removal_whose_caller_is_dropped_keeps_the_lock_to_its_end() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
        let builder = Arc::new(EnvBuilder::with_platform(
            layout.clone(),
            BuildSettings::default(),
            platform(),
        ));

        // The removal of a key: dropped once the tree was moved aside.
        let key = "a".repeat(63) + "3";
        let env = built_here(&layout, &key);
        in_sealed(&env, || {
            large_tree(&env, 40_000);
            Ok(())
        });
        let doomed = removing_path(&env, &key);
        let removal = {
            let (builder, key) = (Arc::clone(&builder), key.clone());
            tokio::spawn(async move { builder.remove(&key, None, &LocalRunner).await })
        };
        until(|| doomed.exists()).await;
        removal.abort();
        let _ = removal.await;
        assert!(doomed.exists(), "the removal still runs");
        assert!(
            builder.key_lock(&key).try_lock().is_err(),
            "the lock is kept while it runs"
        );
        let waited = builder.key_lock(&key);
        let _build = waited.lock().await;
        assert!(!doomed.exists(), "the build came after the removal");
        drop(_build);

        // The removal of an unfinished tree in a heal.
        let key = "a".repeat(63) + "4";
        let env = layout.environment(&key);
        large_tree(&env, 40_000);
        write_note(&building_path(&env, &key), BuildId::new()).unwrap();
        let heal = {
            let (builder, key) = (Arc::clone(&builder), key.clone());
            tokio::spawn(async move { builder.heal(&key, &LocalRunner).await })
        };
        let big = env.join("big");
        until(|| std::fs::read_dir(&big).map_or(true, |dirs| dirs.count() < 40)).await;
        heal.abort();
        let _ = heal.await;
        assert!(env.exists(), "the removal still runs");
        assert!(
            builder.key_lock(&key).try_lock().is_err(),
            "the lock is kept while it runs"
        );
        let waited = builder.key_lock(&key);
        let _build = waited.lock().await;
        assert!(!env.exists(), "the build came after the removal");
    }

    /// What a build in place left when the Hub stopped, under a key that
    /// is not built again: the removal alone cannot take a tree that is
    /// still the build's, and loses nothing when it fails; a heal of the
    /// key makes the runner discard it by the note's id and the earlier
    /// environment is back, after which the key can be removed. No start
    /// heals every key (C145): only a heal of one key does it.
    #[tokio::test]
    async fn what_a_stop_left_under_a_key_not_built_again_is_put_right_by_a_heal_of_the_key() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
        let builder =
            EnvBuilder::with_platform(layout.clone(), BuildSettings::default(), platform());
        let discarded = Arc::new(Mutex::new(Vec::new()));
        let unit = Unit {
            layout: layout.clone(),
            ends: Ends::Finished,
            plants: false,
            discarded: Arc::clone(&discarded),
            waits: None,
            reached: None,
            failing: None,
        };
        let stopped = |key: &str| {
            let env = built_for_another_platform(&layout, key);
            let crashed = BuildId::new();
            std::fs::rename(&env, replaced_path(&env, key)).unwrap();
            write_note(&building_path(&env, key), crashed).unwrap();
            std::fs::create_dir_all(&env).unwrap();
            std::fs::write(env.join("owned-by-the-build"), "").unwrap();
            (env, crashed)
        };
        let (first, second) = ("f".repeat(64), "9".repeat(64));
        let (env, crashed) = stopped(&first);
        let (other_env, other_crashed) = stopped(&second);

        assert!(
            builder.remove(&first, None, &LocalRunner).await.is_err(),
            "a tree only the build's runner can remove"
        );
        assert!(
            replaced_path(&env, &first).exists(),
            "the earlier one is kept"
        );

        for key in [&first, &second] {
            builder.heal(key, &unit).await.unwrap();
        }
        for (key, env, crashed) in [
            (&first, &env, crashed),
            (&second, &other_env, other_crashed),
        ] {
            assert!(discarded.lock().unwrap().contains(&(key.clone(), crashed)));
            assert_eq!(builder.platform_changed(key), Some(true));
            assert!(!replaced_path(env, key).exists());
            assert!(!building_path(env, key).exists());
        }
        builder.remove(&first, None, &unit).await.unwrap();
        assert!(!env.exists());
        assert_eq!(builder.platform_changed(&first), None);
    }

    /// C124(2): a removal waits for the key's lock, which a build of the
    /// key holds, and does all its work under it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_removal_waits_for_the_lock_of_a_build_of_its_key() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
        let builder = Arc::new(EnvBuilder::with_platform(
            layout.clone(),
            BuildSettings::default(),
            platform(),
        ));
        let key = "1".repeat(64);
        let env = built_for_another_platform(&layout, &key);
        let lock = builder.key_lock(&key);
        let building = lock.lock().await;
        let removal = {
            let (builder, key) = (Arc::clone(&builder), key.clone());
            tokio::spawn(async move { builder.remove(&key, None, &LocalRunner).await })
        };
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!removal.is_finished(), "the removal waits for the build");
        assert!(env.exists());
        drop(building);
        removal.await.unwrap().unwrap();
        assert!(!env.exists());
        assert_eq!(builder.platform_changed(&key), None);
    }

    /// C124(2): an environment is renamed aside before it is removed, and
    /// so is the earlier one set aside: a removal that stops half-way
    /// (here: one the stand-in of a build's files refuses) leaves nothing
    /// at the key's place to be believed, and nothing that is put back.
    /// What it left goes with the next heal.
    #[tokio::test]
    async fn a_removal_cut_off_half_way_is_never_believed_or_put_back() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
        let builder =
            EnvBuilder::with_platform(layout.clone(), BuildSettings::default(), platform());

        // The environment itself.
        let key = "2".repeat(64);
        let env = built_for_another_platform(&layout, &key);
        in_sealed(&env, || std::fs::write(env.join("owned-by-the-build"), ""));
        assert!(builder.remove(&key, None, &LocalRunner).await.is_err());
        assert_eq!(builder.platform_changed(&key), None, "not believed");
        assert!(builder.record(&key).is_none());
        assert!(!env.exists());
        let doomed = removing_path(&env, &key);
        in_sealed(&doomed, || {
            std::fs::remove_file(doomed.join("owned-by-the-build"))
        });
        builder.heal(&key, &LocalRunner).await.unwrap();
        assert!(!doomed.exists(), "what the removal left goes with a heal");

        // An earlier one set aside, once the new one was finished.
        let key = "3".repeat(64);
        let env = built_for_another_platform(&layout, &key);
        let aside = replaced_path(&env, &key);
        std::fs::rename(&env, &aside).unwrap();
        in_sealed(&aside, || {
            std::fs::write(aside.join("owned-by-the-build"), "")
        });
        let mut record = read_record(&aside, &key).unwrap();
        record.platform = platform();
        std::fs::create_dir_all(&env).unwrap();
        finish(&env, &record).unwrap();
        assert!(builder.heal(&key, &LocalRunner).await.is_err());
        assert!(!aside.exists(), "renamed before it is removed");
        assert_eq!(builder.platform_changed(&key), Some(false));
        // The new one goes too; the earlier one, partly removed, is not
        // put back in its place.
        remove_tree(&env).unwrap();
        builder.heal(&key, &LocalRunner).await.unwrap();
        assert!(!env.exists());
        assert!(!removing_path(&env, &key).exists());
        assert_eq!(builder.platform_changed(&key), None);
    }

    /// C129(1): when what a failed build in place left cannot be put
    /// right (the helper does not answer the discard), the hold is kept in
    /// the key's `HeldKey`, with no time limit and with the error, until a
    /// later try puts the earlier environment back.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_heal_keeps_the_hold_until_the_earlier_one_is_back() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
        let builder =
            EnvBuilder::with_platform(layout.clone(), BuildSettings::default(), platform());
        let key = "4".repeat(64);
        let env = built_for_another_platform(&layout, &key);
        let aside = replaced_path(&env, &key);
        let starts = Arc::new(tokio::sync::RwLock::new(()));
        let held = Arc::new(crate::backend::HeldKey::default());
        let failing = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let mut spec = in_place_spec(dir.path());
        spec.key = key.clone();
        spec.before_replacing = spec.before_replacing.map(|check| {
            check.holding(crate::backend::EnvironmentHold::kept_by(
                Arc::clone(&starts).try_write_owned().unwrap(),
                Arc::clone(&held),
                Some("local".into()),
            ))
        });
        let unit = Unit {
            layout: layout.clone(),
            ends: Ends::Failing,
            plants: false,
            discarded: Arc::new(Mutex::new(Vec::new())),
            waits: None,
            reached: None,
            failing: Some(Arc::clone(&failing)),
        };
        let failed = builder
            .prepare(spec, LogSink::discard(), &unit)
            .await
            .unwrap_err();
        assert_eq!(
            failed.code,
            ErrorCode::RestorePackageBuildFailed,
            "{failed}"
        );
        assert!(starts.try_read().is_err(), "starts are still held");
        assert!(aside.exists(), "the earlier one is not back");
        let failure = held.failure().expect("the key is held, with why");
        assert_eq!(failure.backend.as_deref(), Some("local"));
        assert!(failure.since > 0);
        // Longer than any earlier bound (about seven seconds): nothing
        // lets it go by itself.
        tokio::time::sleep(Duration::from_secs(8)).await;
        assert!(starts.try_read().is_err(), "the hold has no time limit");
        assert!(held.failure().is_some());
        // A try that fails again keeps it.
        assert!(builder.heal(&key, &unit).await.is_err());
        assert!(starts.try_read().is_err());

        failing.store(false, Ordering::SeqCst);
        builder.heal(&key, &unit).await.unwrap();
        assert!(!aside.exists(), "the earlier one is back");
        // The Hub lets the hold go once the heal succeeded.
        held.release();
        assert!(starts.try_read().is_ok(), "the hold went once it was back");
        assert_eq!(builder.platform_changed(&key), Some(true));
        assert_eq!(
            std::fs::read_to_string(env.join("lib/earlier")).unwrap(),
            "earlier"
        );
        assert!(!building_path(&env, &key).exists());
    }

    /// The row of an environment, as the store keeps it, for the tests of
    /// C129(2): the clean-up marks it, and removes the key only while it
    /// is still so marked; a deployment takes it up.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Row {
        Deleting,
        Building,
        Gone,
    }

    /// The clean-up's check, read under the key's lock: the row is still
    /// marked. Otherwise a deployment took the key up.
    fn still_unused(row: &Arc<Mutex<Row>>) -> ReplaceCheck {
        let row = Arc::clone(row);
        ReplaceCheck::new(move || {
            let marked = *row.lock().unwrap() == Row::Deleting;
            Box::pin(async move {
                if marked {
                    Ok(())
                } else {
                    Err(Error::new(ErrorCode::ConflictRevision, "taken up"))
                }
            })
        })
    }

    /// A deployment's check, read under the key's lock: a row marked for
    /// removal, or deleted, is `building` again.
    fn taking_up(row: &Arc<Mutex<Row>>) -> ReplaceCheck {
        let row = Arc::clone(row);
        ReplaceCheck::new(move || {
            let mut row = row.lock().unwrap();
            if matches!(*row, Row::Deleting | Row::Gone) {
                *row = Row::Building;
            }
            Box::pin(async { Ok(()) })
        })
    }

    /// A finished environment of this key built on this host.
    fn built_here(layout: &Layout, key: &str) -> PathBuf {
        let env = built_for_another_platform(layout, key);
        let mut record = read_record(&env, key).unwrap();
        record.platform = platform();
        in_sealed(&env, || finish(&env, &record));
        env
    }

    /// C129(2), (5): a removal of a key and a deployment that takes it up
    /// end with either the key whole and used, or removed and built anew;
    /// never a row `ready` over no files. Both orders, and one where the
    /// deployment comes while the removal reads whether the key is still
    /// unused.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_key_is_taken_up_or_removed_and_never_both() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
        let builder = Arc::new(EnvBuilder::with_platform(
            layout.clone(),
            BuildSettings::default(),
            platform(),
        ));
        let unit = || Unit {
            layout: layout.clone(),
            ends: Ends::Finished,
            plants: false,
            discarded: Arc::new(Mutex::new(Vec::new())),
            waits: None,
            reached: None,
            failing: None,
        };
        let spec = |key: &str, row: &Arc<Mutex<Row>>| EnvironmentSpec {
            key: key.to_owned(),
            before_replacing: None,
            taking_up: Some(taking_up(row)),
            ..in_place_spec(dir.path())
        };

        // Taken up first: the removal finds it used, and leaves it whole.
        let key = "6".repeat(64);
        let env = built_here(&layout, &key);
        let row = Arc::new(Mutex::new(Row::Deleting));
        let taken = builder
            .prepare(spec(&key, &row), LogSink::discard(), &unit())
            .await
            .unwrap();
        assert!(taken.reused, "whole, and used as it is");
        assert_eq!(*row.lock().unwrap(), Row::Building);
        assert!(
            builder
                .remove(&key, Some(still_unused(&row)), &LocalRunner)
                .await
                .is_err()
        );
        assert!(env.join("lib/earlier").exists(), "the key is whole");
        assert_eq!(builder.platform_changed(&key), Some(false));

        // Removed first: the deployment finds no files and builds anew.
        let key = "7".repeat(64);
        let env = built_here(&layout, &key);
        let row = Arc::new(Mutex::new(Row::Deleting));
        builder
            .remove(&key, Some(still_unused(&row)), &LocalRunner)
            .await
            .unwrap();
        *row.lock().unwrap() = Row::Gone;
        assert!(!env.exists());
        let built = builder
            .prepare(spec(&key, &row), LogSink::discard(), &unit())
            .await
            .unwrap();
        assert!(!built.reused, "built anew");
        assert_eq!(*row.lock().unwrap(), Row::Building);
        assert!(env.exists());

        // Both at once: the deployment waits for the lock the removal
        // reads under, then builds anew.
        let key = "8".repeat(64);
        let env = built_here(&layout, &key);
        let row = Arc::new(Mutex::new(Row::Deleting));
        let reading = Arc::new(tokio::sync::Notify::new());
        let go_on = Arc::new(tokio::sync::Notify::new());
        let check = {
            let (row, reading, go_on) =
                (Arc::clone(&row), Arc::clone(&reading), Arc::clone(&go_on));
            ReplaceCheck::new(move || {
                let (row, reading, go_on) =
                    (Arc::clone(&row), Arc::clone(&reading), Arc::clone(&go_on));
                Box::pin(async move {
                    reading.notify_one();
                    go_on.notified().await;
                    if *row.lock().unwrap() == Row::Deleting {
                        Ok(())
                    } else {
                        Err(Error::new(ErrorCode::ConflictRevision, "taken up"))
                    }
                })
            })
        };
        let removal = {
            let (builder, key) = (Arc::clone(&builder), key.clone());
            tokio::spawn(async move { builder.remove(&key, Some(check), &LocalRunner).await })
        };
        reading.notified().await;
        let deployment = {
            let (builder, spec) = (Arc::clone(&builder), spec(&key, &row));
            let unit = unit();
            tokio::spawn(async move { builder.prepare(spec, LogSink::discard(), &unit).await })
        };
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!deployment.is_finished(), "it waits for the removal");
        assert_eq!(*row.lock().unwrap(), Row::Deleting, "not taken up yet");
        go_on.notify_one();
        removal.await.unwrap().unwrap();
        let built = deployment.await.unwrap().unwrap();
        assert!(!built.reused, "built anew");
        assert_eq!(*row.lock().unwrap(), Row::Building);
        assert!(env.exists());
    }

    /// C124(5): the note is written whole, by rename; one that is empty or
    /// not understood is no build's own: the tree it stands for is left
    /// as it is, nothing is discarded under an id of the Hub's choosing,
    /// and the heal says so. A note cut off before its rename is no note.
    #[tokio::test]
    async fn a_note_that_is_not_understood_leaves_the_tree_and_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
        let builder =
            EnvBuilder::with_platform(layout.clone(), BuildSettings::default(), platform());
        let discarded = Arc::new(Mutex::new(Vec::new()));
        let unit = Unit {
            layout: layout.clone(),
            ends: Ends::Finished,
            plants: false,
            discarded: Arc::clone(&discarded),
            waits: None,
            reached: None,
            failing: None,
        };
        let key = "5".repeat(64);
        let env = built_for_another_platform(&layout, &key);
        let aside = replaced_path(&env, &key);
        std::fs::rename(&env, &aside).unwrap();
        std::fs::create_dir_all(env.join("lib")).unwrap();
        std::fs::write(env.join("owned-by-the-build"), "").unwrap();
        let note = building_path(&env, &key);
        for text in ["", "not an id of this Hub"] {
            std::fs::write(&note, text).unwrap();
            let refused = builder.heal(&key, &unit).await.unwrap_err();
            assert!(refused.message.contains("not understood"), "{refused}");
            // Its own code, not the one of a lost instance (C129(3)).
            assert_eq!(refused.code, ErrorCode::RestoreBuildNoteUnknown);
            assert!(discarded.lock().unwrap().is_empty(), "nothing discarded");
            assert!(env.join("owned-by-the-build").exists(), "the tree is left");
            assert!(aside.exists() && note.exists());
            assert!(builder.record(&key).is_none());
        }

        // Written by rename: a note cut off before it is no note, and
        // goes with the next heal.
        let build = BuildId::new();
        write_note(&note, build).unwrap();
        assert_eq!(read_note(&note), Note::Build(build));
        assert!(!new_note_path(&note).exists());
        std::fs::write(new_note_path(&note), "").unwrap();
        assert_eq!(read_note(&note), Note::Build(build));
        builder.heal(&key, &unit).await.unwrap();
        assert_eq!(*discarded.lock().unwrap(), vec![(key.clone(), build)]);
        assert!(!new_note_path(&note).exists() && !note.exists());
        assert_eq!(builder.platform_changed(&key), Some(true));
    }

    /// Two cancelled builds in place of one key, whose clean-ups queue
    /// behind each other with the older one last: it leaves the newer
    /// build's tree to that build's own clean-up, which discards it by
    /// its own id.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_late_clean_up_of_an_older_build_leaves_a_newer_one_alone() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
        let builder = Arc::new(EnvBuilder::with_platform(
            layout.clone(),
            BuildSettings::default(),
            platform(),
        ));
        let key = "e".repeat(64);
        let env = built_for_another_platform(&layout, &key);
        let aside = replaced_path(&env, &key);
        let note = building_path(&env, &key);
        let discarded = Arc::new(Mutex::new(Vec::new()));
        let start = |gate: &Arc<tokio::sync::Notify>| {
            let mut spec = in_place_spec(dir.path());
            spec.key = key.clone();
            let build = spec.build_id;
            let unit = Unit {
                layout: layout.clone(),
                ends: Ends::Never,
                plants: true,
                discarded: Arc::clone(&discarded),
                waits: Some((build, Arc::clone(gate))),
                reached: None,
                failing: None,
            };
            let builder = Arc::clone(&builder);
            let task = tokio::spawn(async move {
                let _ = builder.prepare(spec, LogSink::discard(), &unit).await;
            });
            (build, task)
        };
        let (first_gate, second_gate) = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );

        // The note is written before the build makes its tree. A build cut
        // off in between leaves nothing to discard, so each is waited for
        // until its tree is there.
        let builds = |build| {
            read_note(&note) == Note::Build(build) && env.join("owned-by-the-build").exists()
        };

        let (first, first_task) = start(&first_gate);
        until(|| builds(first)).await;
        assert!(builds(first));
        // The second waits for the key's lock before the first is
        // cancelled, so it goes before the first one's clean-up.
        let (second, second_task) = start(&second_gate);
        tokio::time::sleep(Duration::from_millis(100)).await;
        first_task.abort();
        // The second puts right what the first left, by the note, and
        // builds in turn; then it is cancelled too.
        until(|| builds(second)).await;
        assert!(builds(second));
        assert_eq!(*discarded.lock().unwrap(), vec![(key.clone(), first)]);
        second_task.abort();
        tokio::time::sleep(Duration::from_millis(100)).await;

        // The first one's clean-up runs first, then the second one's.
        first_gate.notify_one();
        second_gate.notify_one();
        until(|| !aside.exists() && !note.exists()).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            *discarded.lock().unwrap(),
            vec![(key.clone(), first), (key.clone(), second)],
            "each build is discarded once, by its own id"
        );
        assert_eq!(builder.platform_changed(&key), Some(true));
        assert_eq!(
            std::fs::read_to_string(env.join("lib/earlier")).unwrap(),
            "earlier"
        );
    }

    /// A build in place whose tree only its runner can remove, as under
    /// `systemd`: after a failure, a cancel or a crash, the runner is
    /// asked to discard that tree (with the build's id) before the
    /// earlier environment is put back, and the key can be built again.
    /// A record the build planted is never believed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_build_in_place_cut_off_is_discarded_by_its_runner_before_the_earlier_one_is_back() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
        let builder =
            EnvBuilder::with_platform(layout.clone(), BuildSettings::default(), platform());
        let key = "a".repeat(64);
        let env = built_for_another_platform(&layout, &key);
        let aside = replaced_path(&env, &key);
        let discarded = Arc::new(Mutex::new(Vec::new()));
        let unit = |ends: Ends| Unit {
            layout: layout.clone(),
            ends,
            plants: true,
            discarded: Arc::clone(&discarded),
            waits: None,
            reached: None,
            failing: None,
        };
        let earlier_is_back = |builder: &EnvBuilder| {
            assert_eq!(builder.platform_changed(&key), Some(true));
            assert_eq!(
                std::fs::read_to_string(env.join("lib/earlier")).unwrap(),
                "earlier"
            );
            assert!(!aside.exists());
            assert!(!building_path(&env, &key).exists());
        };

        // A build that fails.
        let spec = in_place_spec(dir.path());
        let failed = builder
            .prepare(spec.clone(), LogSink::discard(), &unit(Ends::Failing))
            .await;
        assert!(failed.is_err());
        assert_eq!(
            discarded.lock().unwrap().last(),
            Some(&(key.clone(), spec.build_id))
        );
        earlier_is_back(&builder);

        // A build that is cancelled: the task the cancel leaves discards
        // the tree and puts the earlier one back.
        let spec = in_place_spec(dir.path());
        let cut = tokio::time::timeout(
            Duration::from_millis(200),
            builder.prepare(spec.clone(), LogSink::discard(), &unit(Ends::Never)),
        )
        .await;
        assert!(cut.is_err(), "the build was still running");
        // The planted record is not believed meanwhile.
        assert_eq!(builder.platform_changed(&key), Some(true));
        for _ in 0..200 {
            if !aside.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            discarded.lock().unwrap().last(),
            Some(&(key.clone(), spec.build_id))
        );
        earlier_is_back(&builder);

        // A crash during the build: the next call discards the tree of the
        // build its note names, and puts the earlier one back before it
        // builds.
        let crashed = BuildId::new();
        std::fs::rename(&env, &aside).unwrap();
        write_note(&building_path(&env, &key), crashed).unwrap();
        std::fs::create_dir_all(&env).unwrap();
        std::fs::write(env.join("owned-by-the-build"), "").unwrap();
        let mut planted = builder.record(&key);
        assert_eq!(planted, None, "nothing at the key's place is believed");
        assert_eq!(builder.platform_changed(&key), Some(true));
        let failed = builder
            .prepare(
                in_place_spec(dir.path()),
                LogSink::discard(),
                &unit(Ends::Failing),
            )
            .await;
        assert!(failed.is_err());
        assert!(discarded.lock().unwrap().contains(&(key.clone(), crashed)));
        earlier_is_back(&builder);

        // And one that succeeds replaces it.
        let built = builder
            .prepare(
                in_place_spec(dir.path()),
                LogSink::discard(),
                &unit(Ends::Finished),
            )
            .await
            .unwrap();
        assert!(!built.reused);
        assert_eq!(builder.platform_changed(&key), Some(false));
        assert!(!aside.exists());
        assert!(!building_path(&env, &key).exists());
        planted = builder.record(&key);
        assert_eq!(planted.unwrap().platform, platform());
    }

    /// A record is believed only in a tree the Hub's user owns and that no
    /// one else may write, and not while the Hub's note of a build of the
    /// key is there.
    /// The source, read (C69): the record of an environment is found
    /// from the directory that holds the environment, opened first, and
    /// never by a look at a path.
    #[test]
    fn the_record_of_an_environment_is_opened_from_the_directory_that_holds_it() {
        let source = include_str!("mod.rs");
        let from = source.find("fn read_record_now(").unwrap();
        let body = &source[from..];
        let body = &body[..body.find("\n}\n").unwrap()];
        let parent = body
            .find("rustix::fs::open(")
            .expect("the parent is opened");
        let tree = body
            .find("openat(&parent, name")
            .expect("the tree, by name");
        let record = body
            .find("&dir,\n        RECORD_FILE")
            .expect("the record, by name");
        assert!(parent < tree && tree < record, "{parent} {tree} {record}");
        for path_look in [
            "symlink_metadata(",
            "std::fs::read(",
            ".join(",
            "std::fs::metadata(",
        ] {
            assert!(!body.contains(path_look), "a look at a path: {path_look}");
        }
        // And it is one guarded call.
        let from = source.find("fn read_record(").unwrap();
        let caller = &source[from..from + 400];
        assert!(caller.contains("files::call_blocking("), "{caller}");
    }

    /// [C128(4)] What puts an environment right, and the read of its
    /// record when it is prepared, make no call on the data directory
    /// from a thread of the runtime: each look is a guarded call that is
    /// awaited.
    #[test]
    fn the_heal_and_the_record_of_a_prepare_touch_the_directory_in_awaited_calls_only() {
        let source = include_str!("mod.rs");
        let body = |name: &str| {
            let from = source.find(name).unwrap_or_else(|| panic!("{name}"));
            let body = &source[from..];
            &body[..body.find("\n}\n").unwrap()]
        };
        let heal = body("\nasync fn heal_at(");
        for direct in [
            "std::fs::",
            "finished_record(",
            "read_record(",
            ".exists()",
            ".is_dir()",
            "symlink_metadata(",
        ] {
            assert!(
                !heal.contains(direct),
                "a call in the task's thread: {direct}"
            );
        }
        // What works on the directory is named in a guarded call.
        for (work, times) in [
            ("is_unfinished(", 1),
            ("read_note(", 1),
            ("remove_note(", 2),
            ("is_there(", 2),
            ("finished_now(", 1),
            ("put_back(", 1),
        ] {
            assert_eq!(heal.matches(work).count(), times, "{work}");
            for (at, _) in heal.match_indices(work) {
                let before = &heal[..at];
                let call = before.rfind("small(lease, move ||").expect(work);
                assert!(
                    !before[call..].contains(".await"),
                    "{work} is not in the guarded call before it"
                );
            }
        }
        let small = body("\nasync fn small<");
        assert!(small.contains("files::call(work).await"), "{small}");
        // The rename that sets an environment aside is shown by calls
        // that stand still, not by this reading of the source:
        // `tests/env_stuck.rs` (C135(6)).
        let prepare = body("\n    pub async fn prepare(");
        assert!(
            prepare.contains("finished_awaited("),
            "the record is awaited"
        );
        assert!(
            !prepare.contains("self.record("),
            "a read that is waited for"
        );
        assert!(!prepare.contains("let _ = remove_note("));
        let awaited = body("\nasync fn finished_awaited(");
        assert!(awaited.contains("files::call(move ||"), "{awaited}");
        // The form for code that is not a task is one guarded call too,
        // the look for the note with it.
        let blocking = body("\nfn finished_record(");
        assert!(blocking.contains("files::call_blocking("), "{blocking}");
        assert!(!blocking.contains("std::fs::"), "{blocking}");
    }

    #[test]
    fn a_record_is_read_through_its_directory_and_no_link_is_followed() {
        let dir = tempfile::tempdir().unwrap();
        let key = "a".repeat(64);
        let env = dir.path().join(&key);
        std::fs::create_dir(&env).unwrap();
        let record = serde_json::json!({ "key": key });
        // Whatever a record must hold, a record that names another key
        // or cannot be read as one is none; here only the way to the
        // file is looked at.
        std::fs::write(env.join(RECORD_FILE), record.to_string()).unwrap();
        let direct = read_record(&env, &key).is_some();
        // The tree reached through a link is not the tree.
        let link = dir.path().join("b".repeat(64));
        std::os::unix::fs::symlink(&env, &link).unwrap();
        assert!(read_record(&link, &"b".repeat(64)).is_none());
        // A record that is a link is not the record.
        let other = dir.path().join("c".repeat(64));
        std::fs::create_dir(&other).unwrap();
        std::os::unix::fs::symlink(env.join(RECORD_FILE), other.join(RECORD_FILE)).unwrap();
        assert!(read_record(&other, &"c".repeat(64)).is_none());
        // No tree, no record.
        assert!(read_record(&dir.path().join("d".repeat(64)), &"d".repeat(64)).is_none());
        let _ = direct;
    }

    #[test]
    fn a_record_the_hub_did_not_leave_is_not_believed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
        let builder =
            EnvBuilder::with_platform(layout.clone(), BuildSettings::default(), platform());
        let key = "b".repeat(64);
        let env = built_for_another_platform(&layout, &key);
        assert!(builder.record(&key).is_some());

        let note = building_path(&env, &key);
        write_note(&note, BuildId::new()).unwrap();
        assert!(
            builder.record(&key).is_none(),
            "a build of the key is under way"
        );
        remove_note(&note).unwrap();

        let mode = std::fs::metadata(&env).unwrap().permissions().mode();
        std::fs::set_permissions(&env, std::fs::Permissions::from_mode(mode | 0o002)).unwrap();
        assert!(builder.record(&key).is_none(), "anyone may write the tree");
        std::fs::set_permissions(&env, std::fs::Permissions::from_mode(mode)).unwrap();
        assert!(builder.record(&key).is_some());

        // A tree another user owns, as a build unit's: only root can make
        // one here.
        if rustix::process::geteuid().is_root() {
            let other = rustix::process::Uid::from_raw(65534);
            rustix::fs::chown(&env, Some(other), None).unwrap();
            assert!(builder.record(&key).is_none(), "a build's tree");
            assert_eq!(builder.platform_changed(&key), None);
        }
    }

    /// An uploaded program that was not checked, or would be in an image, is
    /// refused in each way to plan one. A spec of the kind that says nothing
    /// of a program is refused too, waits for no build's turn and starts no
    /// build.
    #[tokio::test]
    async fn an_unchecked_uploaded_program_is_refused_and_starts_no_build() {
        struct NoBuild;
        impl BuildRunner for NoBuild {
            async fn run(&self, _job: &BuildJob) -> Result<BuildOutcome> {
                panic!("a build was started for an uploaded program");
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let slots = BuildSlots::with_rust(1, 1);
        let builder = EnvBuilder::with_slots(
            Layout::new(dir.path(), dir.path().join("run")),
            BuildSettings::default(),
            platform(),
            slots.clone(),
        );
        let plan = EnvironmentPlan::PrebuiltBinary {
            path: "dist/hello".into(),
            checked: None,
        };
        let refused = |e: Error| {
            assert_eq!(e.code, ErrorCode::PlanToolUnavailable, "{e}");
            assert_eq!(
                e.message,
                "this release does not run an uploaded program here"
            );
        };
        let space = SpaceId::new();
        refused(builder.plan(&plan, dir.path(), space).unwrap_err());
        refused(
            builder
                .plan_in_image(&plan, dir.path(), space, "sha256:ab")
                .unwrap_err(),
        );
        let mut spec = shared_spec(space);
        spec.kind = EnvKind::PrebuiltBinary;
        // Every turn is taken: a build would wait for ever.
        let _held = slots.take(TurnKind::Rust).await.unwrap();
        refused(
            tokio::time::timeout(
                Duration::from_secs(20),
                builder.prepare(spec, LogSink::discard(), &NoBuild),
            )
            .await
            .expect("it waited for a build's turn")
            .unwrap_err(),
        );
        // A checked one is copied while every turn is taken.
        let mut program = b"\x7fELF\x02\x01\x01".to_vec();
        program.resize(64 + 56, 0);
        for (at, value) in [(16, 2u16), (18, 62), (24, 1), (32, 64), (54, 56), (56, 1)] {
            program[at..at + 2].copy_from_slice(&value.to_le_bytes());
        }
        // One segment, of the whole file: its kind and its two sizes.
        for (at, value) in [(64, 1), (96, 120), (104, 120)] {
            program[at] = value;
        }
        std::fs::create_dir(dir.path().join("dist")).unwrap();
        std::fs::write(dir.path().join("dist/hello"), &program).unwrap();
        let checked = builder.check_binary(dir.path(), "dist/hello", 4096);
        let plan = EnvironmentPlan::PrebuiltBinary {
            path: "dist/hello".into(),
            checked: Some(checked.unwrap()),
        };
        let spec = builder.plan(&plan, dir.path(), space).unwrap();
        tokio::time::timeout(
            Duration::from_secs(20),
            builder.prepare(spec, LogSink::discard(), &NoBuild),
        )
        .await
        .expect("it waited for a build's turn")
        .unwrap();
        // In an image it is refused, checked or not.
        refused(
            builder
                .plan_in_image(&plan, dir.path(), space, "sha256:ab")
                .unwrap_err(),
        );
    }

    #[tokio::test]
    async fn one_rust_build_runs_at_a_time_beside_other_builds() {
        let slots = BuildSlots::with_rust(2, 1);
        assert_eq!(slots.available(), 2);
        assert_eq!(slots.available_rust(), 1);
        let first = slots.take(TurnKind::Rust).await.unwrap();
        // A second Rust build waits for the first, and holds no turn of the
        // others while it waits.
        let waiting = {
            let slots = slots.clone();
            tokio::spawn(async move {
                let _turn = slots.take(TurnKind::Rust).await.unwrap();
            })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!waiting.is_finished());
        assert_eq!(slots.available(), 1, "the waiting build holds no turn");
        // A build that is not Rust still runs.
        let other = slots.take(TurnKind::Common).await.unwrap();
        assert_eq!(slots.available(), 0);
        drop(other);
        drop(first);
        tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(slots.available_rust(), 1);
        // Turns are shared by the clones.
        assert!(slots.shared_with(&slots.clone()));
        assert!(!slots.shared_with(&BuildSlots::with_rust(2, 1)));
    }

    /// An Elixir build and a Rust build have turns of their own, and each
    /// takes one of all builds.
    #[tokio::test]
    async fn elixir_builds_have_their_own_turns_beside_rust() {
        let settings = BuildSettings {
            max_concurrent: 4,
            max_elixir_concurrent: 2,
            ..BuildSettings::default()
        };
        let slots = BuildSlots::for_settings(&settings);
        assert_eq!((slots.available_rust(), slots.available_elixir()), (1, 2));
        let first = slots.take(TurnKind::Elixir).await.unwrap();
        let _second = slots.take(TurnKind::Elixir).await.unwrap();
        assert_eq!((slots.available(), slots.available_elixir()), (2, 0));
        // A third waits, and holds no turn of the others.
        let waiting = {
            let slots = slots.clone();
            tokio::spawn(async move {
                let _turn = slots.take(TurnKind::Elixir).await.unwrap();
            })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!waiting.is_finished());
        assert_eq!(slots.available(), 2);
        let _rust = slots.take(TurnKind::Rust).await.unwrap();
        let _other = slots.take(TurnKind::Common).await.unwrap();
        assert_eq!((slots.available(), slots.available_rust()), (0, 0));
        drop(first);
        tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(slots.available_elixir(), 1);
        // One at a time unless the settings say more.
        assert_eq!(BuildSlots::new(3).available_elixir(), 1);
    }

    #[tokio::test]
    async fn a_build_on_a_nearly_full_disk_is_stopped_as_disk_low() {
        DISK_MEASURE_MS.store(50, Ordering::Relaxed);
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("scratch/project");
        std::fs::create_dir_all(&project).unwrap();
        let log = dir.path().join("build.log");
        std::fs::write(&log, "").unwrap();
        let mut watch = DiskWatch::new(dir.path().join("env"), Peak::default());
        // Only the environment's disk is full.
        watch.low = |place| place.ends_with("tmp-env-disk") || place == Path::new("/nonesuch");
        let envs = dir.path().join("tmp-env-disk");
        watch.environment = envs.join("env");
        let job = BuildJob {
            cache: None,
            build_id: BuildId::new(),
            kind: EnvKind::RustCargo,
            environment_key: "a".repeat(64),
            interpreter: "/usr/bin/cargo".into(),
            proxy_port: 0,
            steps: vec![BuildStep {
                program: "/bin/sh".into(),
                args: vec!["-c".into(), "sleep 5".into()],
            }],
            env: BTreeMap::from([("PATH".to_owned(), "/usr/bin:/bin".to_owned())]),
            workdir: project,
            log: log.clone(),
            timeout: Duration::from_secs(30),
            extra: Vec::new(),
            bundle: None,
            disk_limit: Some(1 << 30),
            watch: Some(watch),
            rust: None,
            elixir: None,
        };
        let started = Instant::now();
        let outcome = LocalRunner.run(&job).await.unwrap();
        assert_eq!(outcome, BuildOutcome::DiskLow { step: 0 });
        assert!(started.elapsed() < Duration::from_secs(3));
        let said = std::fs::read_to_string(&log).unwrap();
        assert!(said.contains("too little free space"), "{said}");
    }

    #[test]
    fn the_reserve_is_a_gibibyte_or_a_twentieth_of_the_disk() {
        assert_eq!(reserve_for(100 << 30), 1 << 30);
        assert_eq!(reserve_for(10 << 30), (10 << 30) / 20);
        assert_eq!(reserve_for(0), 0);
        assert!(!disk_is_low(Path::new("/nonexistent-place")));
    }
}
