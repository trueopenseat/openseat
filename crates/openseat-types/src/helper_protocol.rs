//! The request format between the Hub and `openseat-helper`.
//!
//! It lives in this crate so that the Hub (`openseat-exec`) and the helper
//! (`openseat-helper`) use the same definitions; the helper may depend on
//! nothing else of the workspace.
//!
//! A message is a frame: a length of four bytes, big-endian, followed by
//! that many bytes of JSON. Each connection carries one request and one
//! response. Every message names the protocol version; the helper refuses
//! a version it does not know.
//!
//! The Hub supplies values, never unit properties, user names or user ids.
//! `Operation::validate` is the part of the helper's checks that needs no
//! look at the disk: the form of ids, and that every path lies where the
//! layout says it must. The helper must also check what is on the disk
//! (ownership, links, modes), which is not done here.

use crate::config::Protection;
use crate::id::{BuildId, InstanceId, RunId, SpaceId, VolumeId};
use crate::paths::{Layout, Prefix};
use crate::plan::{
    MAX_BUILD_STEPS, MAX_STEP_ARGUMENTS, MAX_STEP_TEXT, MAX_STEP_VARIABLES, PlanStep,
    step_variable_allowed,
};
use crate::settings::Network;
use crate::spec::{Limits, RunFinished, RunStatus, VolumeMount, check_volume_mounts};
use crate::units::{ByteSize, Duration};
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

/// The version of this format. Version 2 added the directory of a unit's
/// Hub socket to `start_instance` and `start_run` (stage 2b). Version 3
/// added `start_resolve`, the resolution of a Python package file (stage
/// 3b). Version 4 added the three operations of a move:
/// `space_data_empty`, `hand_over_space` and `take_space` (stage 4, C78).
/// Version 5 added `probe_shared`, the trial as root on the data
/// directory (stage 5, piece 5.2b1). Version 6 added `set_deadline`
/// (stage 5, piece 5.2d2, C91). Version 7 added the procedure `rust_cargo`
/// with its phases, and instances and runs whose environment has no
/// interpreter (Rust design, RS-10). Version 8 added the credentials of
/// private Cargo registries to the fetch step of a Rust build. Version 9
/// added the volumes of `start_instance` and `start_run`, and the five
/// operations on a volume (galaxies, GX-65). Version 10 added the
/// procedure `elixir_mix` with its phases (Elixir design, EL3). Version 11
/// added the cache of Rust builds (Rust design, RS-22): `RustStart::cache`
/// and the operations `collect_crates`, `take_target` and `keep_target`.
pub const PROTOCOL_VERSION: u32 = 11;

/// The version that added the cache of Rust builds.
pub const CARGO_CACHE_PROTOCOL_VERSION: u32 = 11;

/// The version that added the procedure `elixir_mix`.
pub const ELIXIR_PROTOCOL_VERSION: u32 = 10;

/// What the Hub says when its helper does not know the procedure
/// `elixir_mix`: one of an earlier release reads no request of
/// [`ELIXIR_PROTOCOL_VERSION`] and answers in its own version.
pub const OLDER_HELPER_FOR_ELIXIR: &str = "this server's openseat-helper is of an earlier \
     release and cannot build Elixir; the operator updates openseat-helper to the Hub's release";

/// The version that added volumes: the field of a start, and the operations
/// `volume_create`, `volume_resize`, `volume_measure`, `volume_remove` and
/// `volume_quota`.
pub const VOLUMES_PROTOCOL_VERSION: u32 = 9;

/// The version that added `RustStart::registry_credentials`.
pub const CREDENTIALS_PROTOCOL_VERSION: u32 = 8;

/// The version that added the procedure `rust_cargo`, and instances and
/// runs without an interpreter.
pub const RUST_PROTOCOL_VERSION: u32 = 7;

/// The version that added `start_resolve`.
pub const RESOLVE_PROTOCOL_VERSION: u32 = 3;

/// The version that added the three operations of a move.
pub const MOVE_PROTOCOL_VERSION: u32 = 4;

/// The version that added `probe_shared`.
pub const PROBE_SHARED_PROTOCOL_VERSION: u32 = 5;

/// The version that added `set_deadline`.
pub const DEADLINE_PROTOCOL_VERSION: u32 = 6;

/// The shortest grace `set_deadline` accepts: two minutes (C91).
pub const MIN_DEADLINE_GRACE_MS: u64 = 120_000;

/// The longest grace `set_deadline` accepts: one day.
pub const MAX_DEADLINE_GRACE_MS: u64 = 24 * 60 * 60 * 1000;

/// The version the Hub names in a request of every operation that version
/// 2 has, so that a helper of an earlier release still answers them;
/// `start_resolve` is sent as version 3 and the operations of a move as
/// version 4 ([`Operation::version`]).
pub const PREVIOUS_PROTOCOL_VERSION: u32 = 2;

/// The oldest version the helper still answers. A request of version 1
/// names no Hub socket directory; it is answered as before, in version 1,
/// so that a Hub of the earlier release keeps working while the helper of
/// the new one is installed.
pub const OLDEST_PROTOCOL_VERSION: u32 = 1;

/// Whether the helper answers requests of this version.
pub const fn is_supported_version(version: u32) -> bool {
    version >= OLDEST_PROTOCOL_VERSION && version <= PROTOCOL_VERSION
}

/// The largest frame accepted, in bytes of JSON.
pub const MAX_FRAME: usize = 1024 * 1024;

/// Where the helper of the default prefix listens. The socket of another
/// prefix is [`Prefix::helper_socket`]'s.
pub const HELPER_SOCKET: &str = "/run/openseat-helper/helper.sock";

/// The name of the environment file inside an instance's runtime directory.
pub const ENV_FILE_NAME: &str = "env";

/// A request to the helper.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub version: u32,
    /// Chosen by the Hub and repeated in the response.
    pub id: u64,
    pub operation: Operation,
}

/// The restore procedure of a build. The helper holds the commands; the
/// Hub only names the procedure.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Procedure {
    PythonUvLock,
    PythonPylock,
    RRenv,
    /// A Rust build in two phases (version 7): `RustStart` says which.
    RustCargo,
    /// An Elixir build in two phases (version 10): `ElixirStart` says which.
    ElixirMix,
}

/// The two phases of an Elixir build, each a unit of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuildPhase {
    /// `openseat-mix fetch`, with the build's proxy. No code of the project
    /// or of a package runs, and Elixir is not shown.
    Fetch,
    /// The commands of Mix and `openseat-mix finish`, with no network but a
    /// loopback of the unit's own. When a command fails, the unit's status
    /// is [`BUILD_STEP_STATUS_BASE`] and its number: 1 `mix deps.compile`,
    /// 2 `mix compile`, 3 the assets, 4 `mix release`, 5 `openseat-mix
    /// finish`. A build without assets has no command 3; the others keep
    /// their numbers.
    Compile,
}

/// The highest number of a command in [`BuildPhase::Compile`], for
/// [`failed_build_step`].
pub const ELIXIR_COMPILE_STEPS: usize = 5;

/// What an Elixir build needs besides the common parts of `start_build`
/// (version 10). The helper holds the commands and the variables. The three
/// directories are real ones, without links, and must be those of one entry
/// of the helper's own `[[interpreters.elixir]]`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ElixirStart {
    pub phase: BuildPhase,
    /// The directory of Elixir. The build's `interpreter_path` is its
    /// `bin/elixir`.
    pub elixir_dir: PathBuf,
    /// The directory of Erlang, with `bin/erl`.
    pub erlang_dir: PathBuf,
    /// The directory with Hex and Rebar.
    pub mix_home: PathBuf,
    /// The release to build, of a project with several.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<String>,
    /// The Mix task that builds the assets; without it none does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assets: Option<String>,
}

/// The two phases of a Rust build, each a unit of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RustPhase {
    /// `cargo fetch`, with the build's proxy.
    Fetch,
    /// `cargo build --frozen`, with no network.
    Compile,
}

/// What a Rust build needs besides the common parts of `start_build`
/// (version 7). The helper holds the commands and checks each text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RustStart {
    pub phase: RustPhase,
    /// The toolchain's directory: `toolchain_root` of the interpreter.
    pub toolchain_dir: PathBuf,
    /// The host's target triple, such as `x86_64-unknown-linux-gnu`.
    pub host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
    pub bin: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub features: Vec<String>,
    pub default_features: bool,
    pub profile: String,
    /// The names of the private registries whose tokens the fetch step is
    /// given (version 8). The helper finds each in its own configuration;
    /// the compile step has none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub registry_credentials: Vec<String>,
    /// Present for a build with a cache (version 11).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache: Option<RustCache>,
}

/// What a phase of a Rust build with a cache sees at a place that is the same
/// for every build. Cargo compiles everything again when a path changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RustCache {
    /// The scratch directory, at [`RUST_SCRATCH`]: for a vendored build.
    Scratch,
    /// The scratch directory, and read-only at [`RUST_CRATES`] the crates
    /// that the Hub unpacked for this build (`Layout::cargo_crates`). Cargo is
    /// given the configuration among them, and the fetch is of the whole
    /// lockfile.
    ScratchAndCrates,
}

/// The directory of the two places below. It is there in the unit of a Rust
/// build with a cache alone, and nothing else may be shown in or around it.
pub const RUST_PLACES: &str = "/openseat-build";

/// Where a Rust build with a cache sees its scratch directory.
pub const RUST_SCRATCH: &str = "/openseat-build/scratch";

/// Where it sees its unpacked crates.
pub const RUST_CRATES: &str = "/openseat-build/crates";

/// The name of Cargo's configuration among the unpacked crates.
pub const RUST_CRATES_CONFIG: &str = "config.toml";

/// Whether `slot` can name a kept `target` directory: 64 lower-case
/// hexadecimal characters.
pub fn is_target_slot(slot: &str) -> bool {
    slot.len() == 64 && slot.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The most registries whose tokens one fetch step is given.
pub const MAX_REGISTRY_CREDENTIALS: usize = 16;

/// Whether `name` can be the name of a private Cargo registry.
pub fn registry_name_refused(name: &str) -> Option<String> {
    if name == "crates-io" {
        return Some("`registry_credentials` names `crates-io`, which has no token".to_owned());
    }
    crate::plan::rust_name_refused("registry_credentials", name)
}

/// The directory a toolchain is shown as: the directory above `bin` for a
/// `cargo` in a `bin` directory, else the directory of the `cargo`: for
/// `/opt/rust/1.97.0/bin/cargo`, `/opt/rust/1.97.0`; for `/usr/bin/cargo`,
/// `/usr`.
pub fn toolchain_root(cargo: &Path) -> PathBuf {
    let dir = cargo.parent().unwrap_or(Path::new("/"));
    if dir.file_name().is_some_and(|n| n == "bin") {
        dir.parent().unwrap_or(dir).to_path_buf()
    } else {
        dir.to_path_buf()
    }
}

/// The status a `watch-disk` ends with when the build wrote more than its
/// limit. It lies below [`BUILD_STEP_STATUS_BASE`], so that it is never a
/// step's own.
pub const DISK_LIMIT_STATUS: u8 = 89;

/// The status a `watch-disk` ends with when the disk had less free space
/// than its reserve. A helper before this one ended with
/// [`DISK_LIMIT_STATUS`] for it too, which the Hub still reads as the limit.
pub const DISK_LOW_STATUS: u8 = 88;

/// The most features a Rust selection may name.
pub const MAX_RUST_FEATURES: usize = 64;

/// Why `dir` cannot be shown to a Rust build as its toolchain, or `None`.
/// A short path such as `/bin` would show the build the host's whole root
/// (the rule of the Python interpreter's root, which the helper keeps too),
/// and the Hub's own directories are never a toolchain. `avoid` lists them.
pub fn toolchain_dir_refused(dir: &Path, avoid: &[&Path]) -> Option<String> {
    if near_root(dir) {
        return Some(
            "the toolchain's directory is too near the root of the host; install it beneath \
             a directory of its own, such as `/opt/rust/1.97.0`"
                .to_owned(),
        );
    }
    meets(dir, avoid)
        .then(|| "the toolchain's directory holds or lies inside the Hub's own".to_owned())
}

fn near_root(dir: &Path) -> bool {
    dir != Path::new("/usr") && dir.components().count() < 3
}

fn meets(dir: &Path, avoid: &[&Path]) -> bool {
    avoid
        .iter()
        .any(|hub| dir.starts_with(hub) || hub.starts_with(dir))
}

/// What an installation of Elixir, one of Erlang and a filled `mix_home`
/// each have: plain directories, not links. A directory of another kind,
/// such as a home with `~/bin/elixir`, is so not shown to a build. The
/// helper requires them, and the Hub says so before it asks.
pub const ELIXIR_PARTS: [&[&str]; 3] = [&["bin", "lib"], &["bin", "lib"], &["archives", "elixir"]];

/// The refusal of a directory without one of [`ELIXIR_PARTS`].
pub fn elixir_part_missing(dir: &Path, part: &str) -> String {
    format!(
        "`{}` of the Elixir toolchain has no directory `{part}`, or it is a link",
        dir.display()
    )
}

/// The `PATH` of the phase of an Elixir build that fetches the packages, on
/// every backend. `git` is looked for there; Elixir and Erlang are not in it.
pub const ELIXIR_FETCH_PATH: &str = "/usr/bin:/bin";

/// The checks of an [`ElixirStart`] that need no look at the disk; `avoid`
/// as for [`check_rust_start`]. Whether the operator listed the toolchain
/// is not among them: the entries of the configuration may be links, so the
/// helper compares them on the disk.
pub fn check_elixir_start(
    start: &ElixirStart,
    interpreter: &Path,
    avoid: &[&Path],
) -> Result<(), String> {
    for (what, dir) in [
        ("elixir_dir", &start.elixir_dir),
        ("erlang_dir", &start.erlang_dir),
        ("mix_home", &start.mix_home),
    ] {
        if !crate::config::is_plain_path(dir) {
            return Err(format!(
                "`{what}` is not a plain absolute path: no `.` or `..` part, no `/` at the end, \
                 no `:` and no control character"
            ));
        }
        if near_root(dir) {
            return Err(format!(
                "`{what}` is too near the root of the host; install it beneath a directory of \
                 its own, such as `/opt/elixir/1.18.4`"
            ));
        }
        if meets(dir, avoid) {
            return Err(format!("`{what}` holds or lies inside the Hub's own"));
        }
    }
    if interpreter != start.elixir_dir.join("bin/elixir") {
        return Err("the interpreter is not `bin/elixir` of `elixir_dir`".to_owned());
    }
    // Both become arguments of `mix`: none begins with `-`.
    let named = |text: &Option<String>, more: &[u8]| {
        text.as_ref().is_none_or(|text| {
            text.len() <= 64
                && text.starts_with(|c: char| c.is_ascii_lowercase())
                && text.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || more.contains(&b)
                })
        })
    };
    if !named(&start.release, b"") {
        return Err(
            "`release` is not a lower-case letter and at most 63 more of a-z, 0-9 and `_`"
                .to_owned(),
        );
    }
    if !named(&start.assets, b".") {
        return Err(
            "`assets` is not a lower-case letter and at most 63 more of a-z, 0-9, `_` and `.`"
                .to_owned(),
        );
    }
    Ok(())
}

/// The checks of a [`RustStart`] that need no look at the disk. `avoid`
/// names the Hub's own directories (the data and runtime directories), which
/// the toolchain may neither hold nor lie inside; the helper's unit builder
/// has no layout and passes none, because `validate` has checked the request.
pub fn check_rust_start(
    start: &RustStart,
    interpreter: &Path,
    avoid: &[&Path],
) -> Result<(), String> {
    if start.toolchain_dir != toolchain_root(interpreter) {
        return Err("the toolchain directory is not the directory of the interpreter".to_owned());
    }
    if let Some(why) = toolchain_dir_refused(&start.toolchain_dir, avoid) {
        return Err(why);
    }
    let host = &start.host;
    if host.is_empty()
        || host.len() > 64
        || host.starts_with('-')
        || host == ".."
        || !host
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_.-".contains(&b))
    {
        return Err(
            "the host target is not 1 to 64 of a-z, 0-9, `_`, `.` and `-`, not starting with \
             `-`"
            .to_owned(),
        );
    }
    let refused = |what: &str, text: &str| match crate::plan::rust_name_refused(what, text) {
        Some(message) => Err(message),
        None => Ok(()),
    };
    if let Some(package) = &start.package {
        refused("package", package)?;
    }
    refused("bin", &start.bin)?;
    if start.features.len() > MAX_RUST_FEATURES {
        return Err(format!("more than {MAX_RUST_FEATURES} features"));
    }
    for feature in &start.features {
        refused("features", feature)?;
    }
    refused("profile", &start.profile)?;
    if !start.registry_credentials.is_empty() {
        if start.phase != RustPhase::Fetch {
            return Err("only the fetch step is given registry credentials".to_owned());
        }
        if start.registry_credentials.len() > MAX_REGISTRY_CREDENTIALS {
            return Err(format!(
                "more than {MAX_REGISTRY_CREDENTIALS} registry credentials"
            ));
        }
        for (n, name) in start.registry_credentials.iter().enumerate() {
            if let Some(why) = registry_name_refused(name) {
                return Err(why);
            }
            if start.registry_credentials[..n].contains(name) {
                return Err(format!("the registry `{name}` is named twice"));
            }
        }
    }
    Ok(())
}

/// The fixed list of operations.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
    /// Start the unit of an instance.
    StartInstance {
        instance_id: InstanceId,
        space_id: SpaceId,
        bundle_path: PathBuf,
        env_path: PathBuf,
        /// Absent (version 7) for an environment with no interpreter,
        /// such as a Rust program: the unit is shown none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        interpreter_path: Option<PathBuf>,
        command: Vec<String>,
        workdir: PathBuf,
        limits: Limits,
        network: Network,
        /// The file the unit's environment is loaded from. Secrets are in
        /// it, so they are in no unit property.
        env_file: PathBuf,
        /// The directory of the unit's Hub socket
        /// (`Layout::hub_socket_dir`). The Hub made it and bound the
        /// socket in it; the helper gives it to the space's group, mode
        /// 0750, and binds it read-only into this unit. Absent in
        /// version 1.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hub_socket_dir: Option<PathBuf>,
        /// The volumes the unit sees (version 9). Left out when there are
        /// none, so that a start without volumes is written as before.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        volumes: Vec<VolumeMount>,
    },
    /// Start the unit of a build. Its limits come from the helper's own
    /// configuration, not from the request.
    StartBuild {
        build_id: BuildId,
        lockfile: PathBuf,
        interpreter_path: PathBuf,
        environment_key: String,
        procedure: Procedure,
        /// The loopback port the build's programs are pointed at. The
        /// build unit has a network namespace of its own; the helper's
        /// relay listens on this port inside it and carries every
        /// connection to the Unix socket of the build's proxy
        /// (`Layout::build_proxy_socket`), which the Hub must have bound.
        proxy_port: u16,
        /// Extra commands of the content type's plan, run after the
        /// procedure's own, in the same unit. Their texts are final: the
        /// Hub has replaced the placeholders. The helper checks each one
        /// (`check_build_steps`).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        steps: Vec<PlanStep>,
        /// The bundle the steps may read: `bundles/<space>/<bundle>` of
        /// the data directory. Present exactly when there are steps.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bundle_path: Option<PathBuf>,
        /// Present exactly when `procedure` is `rust_cargo` (version 7).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rust: Option<RustStart>,
        /// Present exactly when `procedure` is `elixir_mix` (version 10).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        elixir: Option<ElixirStart>,
    },
    /// Start the unit of a Python resolution (version 3): in the sandbox
    /// of a build, `uv pip compile` turns the package file into a
    /// `pylock.toml` without building or running anything. The helper
    /// holds the command; the Hub names the inputs. The build's directory
    /// and output directory are made by `prepare_build` with
    /// `environment_key`, the file is written to `pylock.toml` in that
    /// directory, and `finish_build` hands it to the Hub, as for a build.
    StartResolve {
        resolve_id: BuildId,
        environment_key: String,
        /// The package file: exactly `project/requirements.txt` in the
        /// build's directory. The helper reads it and refuses anything
        /// but requirement lines (`crate::requirements`).
        package_file: PathBuf,
        /// The Python version the versions are chosen for, such as
        /// `3.12.4`: digits and dots only.
        python_version: String,
        interpreter_path: PathBuf,
        /// As for `start_build`.
        proxy_port: u16,
    },
    /// Stop a unit: ask, then end it by force after the grace period.
    Stop { unit: String, grace_ms: u64 },
    /// List the Hub's units.
    List,
    /// The state of one unit.
    UnitStatus { unit: String },
    /// Create a space's data directory, owned by the space's user.
    PrepareSpace { space_id: SpaceId },
    /// Remove a space's data directory.
    RemoveSpace { space_id: SpaceId },
    /// Hand a build's directories to the build's user: the scratch
    /// directory the Hub filled, and the environment directory to build.
    PrepareBuild {
        build_id: BuildId,
        environment_key: String,
    },
    /// Remove a build's scratch directory, and its environment if it was
    /// not finished.
    RemoveBuild {
        build_id: BuildId,
        environment_key: String,
    },
    /// Hand a built environment over: owned by the Hub's user, read-only.
    /// Removes the build's scratch directory.
    FinishBuild {
        build_id: BuildId,
        environment_key: String,
    },
    /// Start the unit of a run. The helper makes the run's result
    /// directory, hands the run's working copy and output directory (the
    /// Hub made them, at the places the layout fixes) to the space's user,
    /// and starts the unit with the time limit as a property of the unit.
    StartRun {
        run_id: RunId,
        instance_id: InstanceId,
        space_id: SpaceId,
        bundle_path: PathBuf,
        #[serde(default)]
        env_path: Option<PathBuf>,
        #[serde(default)]
        interpreter_path: Option<PathBuf>,
        /// Directories of configured tools.
        tool_paths: Vec<PathBuf>,
        command: Vec<String>,
        workdir: PathBuf,
        limits: Limits,
        network: Network,
        loopback: bool,
        /// The time limit, in milliseconds.
        timeout_ms: u64,
        /// Whether the run has a writable copy of the bundle.
        copy: bool,
        /// Whether the run has an output directory.
        output: bool,
        env_file: PathBuf,
        /// As for `start_instance`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hub_socket_dir: Option<PathBuf>,
        /// As for `start_instance` (version 9).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        volumes: Vec<VolumeMount>,
    },
    /// What is known about a run: its result file, or its unit.
    RunStatus {
        run_id: RunId,
        instance_id: InstanceId,
    },
    /// End a run's time on the host: wait until its unit is gone, read
    /// the result, check and hand over the output if it is to be kept,
    /// and remove the working copy and the runtime directory.
    FinishRun {
        run_id: RunId,
        instance_id: InstanceId,
        keep_output: bool,
    },
    /// Remove what is left of a run on the host: its result, and its
    /// working copy and output directory if they are still there. The Hub
    /// asks for it once the run's end is in its database.
    RemoveRun {
        run_id: RunId,
        instance_id: InstanceId,
    },
    /// Establish which protections this host really provides: the helper
    /// starts short-lived probe units, in the sandbox of an instance and
    /// of a build, that attempt the forbidden actions. Takes no value: it
    /// is written with braces so that a message with any field is refused.
    Probe {},
    /// Whether the space's data directory has no entry (version 4). An
    /// absent directory is empty. Refused while a unit of the space runs.
    /// Answered with `Reply::Empty`.
    SpaceDataEmpty { space_id: SpaceId },
    /// Hand the space's data directory to the Hub's user (version 4): it
    /// is renamed to `moving/<space>` of the data directory
    /// (`Layout::moving`) and every entry is given to the Hub's user.
    /// Repeatable: a second call finishes or confirms the first. Answered
    /// with `Reply::Path`, the neutral form's path.
    HandOverSpace { space_id: SpaceId },
    /// Take the neutral form `moving/<space>` back as the space's data
    /// directory, every entry given to the space's user (version 4). The
    /// data directory must be absent or empty. Repeatable. Answered with
    /// `Reply::Path`, the data directory's path.
    TakeSpace { space_id: SpaceId },
    /// The trial "root is root" on the data directory (version 5; stage
    /// 5, C68): in the directory `probes/shared-<scratch>` of the data
    /// directory the helper makes a directory, gives it to a user of the
    /// id range and to an id without an account, closes it and writes
    /// inside, takes it back, and puts a tree and a file in place with
    /// the calls a move uses. `scratch` is a name of 1 to 32 lower-case
    /// letters and digits that the Hub chooses. Everything is removed
    /// again. Answered with `Reply::Done`; a step that fails is a
    /// refusal that names the step.
    ProbeShared { scratch: String },
    /// Arm the moving deadline of a unit of the Hub (version 6; C91).
    /// `deadline_ms` is a time on the clock that counts from boot and
    /// goes on in a suspension. `grace_ms` is `cluster.run_grace`: the
    /// helper refuses a deadline further ahead than that. The helper
    /// reads that clock itself and arms a timer for what is left.
    SetDeadline {
        unit: String,
        deadline_ms: u64,
        grace_ms: u64,
    },
    /// Make a volume of the `systemd` kind (version 9; GX-25): its
    /// directory, and a group of its own that the helper chooses. `hard`
    /// asks for a project quota of `quota_bytes`; without it the Hub only
    /// measures. Answered with `Reply::Volume`.
    VolumeCreate {
        volume_id: VolumeId,
        quota_bytes: u64,
        hard: bool,
    },
    /// Set another project quota on a volume (version 9). Answered with
    /// `Reply::Done`.
    VolumeResize {
        volume_id: VolumeId,
        quota_bytes: u64,
    },
    /// Count what a volume holds (version 9). Answered with
    /// `Reply::VolumeSize`.
    VolumeMeasure { volume_id: VolumeId },
    /// Remove a volume with everything in it (version 9). Repeatable.
    /// Answered with `Reply::Removed`.
    VolumeRemove { volume_id: VolumeId },
    /// Set a project quota on the directory of a volume that another kind
    /// made (version 9; DL-17): one of the `podman` entry `backend` of the
    /// helper's own configuration. Answered with `Reply::Done`.
    VolumeQuota {
        backend: String,
        volume_id: VolumeId,
        quota_bytes: u64,
    },
    /// Copy the crates that the fetch phase of a Rust build downloaded to
    /// `Layout::cargo_incoming`, the Hub's own (version 11). The helper
    /// judges none of them. Refused while the build's unit runs. Answered
    /// with `Reply::Done`, also when there was none.
    CollectCrates { build_id: BuildId },
    /// Move a kept `target` directory of the space into the build's scratch
    /// directory, before `prepare_build` (version 11). Answered with
    /// `Reply::Target`.
    TakeTarget {
        build_id: BuildId,
        space_id: SpaceId,
        /// See [`is_target_slot`].
        slot: String,
    },
    /// Give the `target` directory of a build that succeeded to the Hub and
    /// keep it for the space, before `finish_build` (version 11). Refused
    /// while the build's unit runs. Answered with `Reply::Target`: not moved
    /// when the slot has one already.
    KeepTarget {
        build_id: BuildId,
        space_id: SpaceId,
        slot: String,
    },
}

/// Whether `scratch` is a name `probe_shared` takes: 1 to 32 lower-case
/// letters and digits.
pub fn is_scratch_name(scratch: &str) -> bool {
    (1..=32).contains(&scratch.len())
        && scratch
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// What a probe was the sandbox of.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeScope {
    Instances,
    Builds,
    /// Shaped as a run where a run differs from an instance (C139(2)).
    /// The helper sends none: its runs are units made as instances are.
    Runs,
}

/// How a forbidden action ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeOutcome {
    /// The action was attempted and did not succeed: the protection held.
    Refused,
    /// The action succeeded: the protection does not hold.
    Allowed,
    /// The attempt was made, or something stood in for it, and its result
    /// could not be judged. Never counts as a protection.
    Unknown,
    /// The attempt was not made: the probe unit did not get to it, or
    /// what it needs is missing on the host. It is evidence of nothing:
    /// it never counts as a protection, and it does not show that one is
    /// absent. A later probe may still decide.
    NotAttempted,
}

/// One forbidden action a probe unit attempted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeCheck {
    /// A short fixed name, such as `connect-loopback`.
    pub name: String,
    pub protection: Protection,
    pub scope: ProbeScope,
    pub outcome: ProbeOutcome,
    /// What happened, for the operator.
    pub detail: String,
}

/// The state of a unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnitState {
    Activating,
    Active,
    /// Ended with success.
    Exited,
    /// Ended with a failure.
    Failed,
}

/// What the helper says about a unit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnitInfo {
    pub unit: String,
    pub state: UnitState,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub signal: Option<i32>,
    #[serde(default)]
    pub oom_killed: bool,
}

/// The successful result of an operation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Reply {
    Done,
    Units {
        units: Vec<UnitInfo>,
    },
    Unit {
        unit: UnitInfo,
    },
    Path {
        path: PathBuf,
    },
    /// The answer to `probe`: every forbidden action that was attempted.
    Probes {
        checks: Vec<ProbeCheck>,
    },
    /// The answer to `run_status`.
    Run {
        status: RunStatus,
    },
    /// The answer to `finish_run`.
    RunFinished {
        finished: RunFinished,
    },
    /// The answer to `space_data_empty` (version 4).
    Empty {
        empty: bool,
    },
    /// The answer to `volume_create` (version 9): the volume's group, and
    /// its project id when its quota is a project quota.
    Volume {
        gid: u32,
        project_id: Option<u32>,
    },
    /// The answer to `volume_measure` (version 9).
    VolumeSize {
        bytes: u64,
        files: u64,
        /// How many entries the volume's group can neither read nor write.
        unshared: u64,
        /// Some of them, at most 20, as paths inside the volume.
        unshared_paths: Vec<String>,
    },
    /// The answer to `volume_remove` (version 9): whether there was one.
    Removed {
        removed: bool,
    },
    /// The answer to `take_target` and `keep_target` (version 11): whether a
    /// directory was moved.
    Target {
        moved: bool,
    },
}

/// Why the helper did not do what was asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HelperErrorCode {
    /// The request names a protocol version the helper does not speak.
    UnsupportedVersion,
    /// A value does not have the required form or lies outside its place.
    Invalid,
    /// There is no such unit or directory.
    NotFound,
    /// The values were well-formed and what is on the disk forbids it.
    Refused,
    /// The helper tried and the system said no.
    Failed,
    /// The run and the instance id do not belong together: the helper's
    /// record says that this instance id was started for another run, or
    /// this run under another instance id. The only answer about a run
    /// that says it is not the run asked about; every other refusal of a
    /// question about a run means the helper could not find out.
    OtherRun,
    /// Another request works on the same space right now, or a unit of
    /// the space's user is stopping or was stopped a moment ago (answered
    /// only to requests of version 4; the Hub sends `prepare_space` and
    /// `remove_space` in it too): the same request asked again later can
    /// succeed. Every other refusal of a move is final until something
    /// changes on the host (C117, C121(5)). A hand-over or a take that has
    /// renamed the data answers `Failed`, never `Refused` (C121(6)).
    Busy,
    // The codes below are answered only to a request of version 9, so no
    // older Hub meets one it cannot read (GX-65).
    /// Every id of `isolation.volume_gids` is taken, or none is configured.
    VolumeNoGid,
    /// A project quota was asked for and the file system of
    /// `storage.volumes_dir` has none.
    VolumeQuotaUnavailable,
    /// There is a volume of this id already.
    VolumeExists,
    /// There is no volume of this id that this helper made.
    VolumeUnknown,
    /// A volume's mount path is not one a volume may have.
    VolumeTargetInvalid,
    /// More volumes than a space may mount.
    VolumeTooMany,
}

/// The result of a request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum Outcome {
    Ok {
        reply: Reply,
    },
    Error {
        code: HelperErrorCode,
        message: String,
    },
}

/// A response from the helper.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Response {
    pub version: u32,
    pub id: u64,
    pub outcome: Outcome,
}

/// What can go wrong with a frame.
#[derive(Debug)]
pub enum FrameError {
    Io(std::io::Error),
    /// The length is zero or larger than `MAX_FRAME`.
    Length(usize),
    Json(serde_json::Error),
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FrameError::Io(e) => write!(f, "{e}"),
            FrameError::Length(n) => write!(
                f,
                "a frame of {n} bytes; a frame has 1 to {MAX_FRAME} bytes"
            ),
            FrameError::Json(e) => write!(f, "the frame is not a valid message: {e}"),
        }
    }
}

impl std::error::Error for FrameError {}

/// A message as a frame: the length, then the JSON.
pub fn encode_frame<T: Serialize>(message: &T) -> Result<Vec<u8>, FrameError> {
    let body = serde_json::to_vec(message).map_err(FrameError::Json)?;
    let len = frame_len(body.len())?;
    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend_from_slice(&len.to_be_bytes());
    frame.extend_from_slice(&body);
    Ok(frame)
}

fn frame_len(len: usize) -> Result<u32, FrameError> {
    match u32::try_from(len) {
        Ok(n) if len > 0 && len <= MAX_FRAME => Ok(n),
        _ => Err(FrameError::Length(len)),
    }
}

/// The length of the body that follows a frame's first four bytes. The
/// length is checked before anything is allocated for the body.
pub fn decode_len(prefix: [u8; 4]) -> Result<usize, FrameError> {
    let len = u32::from_be_bytes(prefix) as usize;
    frame_len(len).map(|_| len)
}

/// A message from a frame's body.
pub fn decode_body<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, FrameError> {
    serde_json::from_slice(body).map_err(FrameError::Json)
}

/// Writes one frame.
pub fn write_frame<W: Write, T: Serialize>(writer: &mut W, message: &T) -> Result<(), FrameError> {
    writer
        .write_all(&encode_frame(message)?)
        .map_err(FrameError::Io)
}

/// Reads one frame.
pub fn read_frame<R: Read, T: serde::de::DeserializeOwned>(
    reader: &mut R,
) -> Result<T, FrameError> {
    let mut prefix = [0u8; 4];
    reader.read_exact(&mut prefix).map_err(FrameError::Io)?;
    let mut body = vec![0u8; decode_len(prefix)?];
    reader.read_exact(&mut body).map_err(FrameError::Io)?;
    decode_body(&body)
}

/// What the helper knows from its own configuration and checks values
/// against.
#[derive(Clone, Debug)]
pub struct ValidationContext {
    pub layout: Layout,
    /// The configured interpreters.
    pub interpreters: Vec<PathBuf>,
    /// The operator's upper limits for an instance.
    pub max_limits: Limits,
    /// The directories of the configured tools (`[[tools.installed]]`).
    pub tools: Vec<PathBuf>,
    /// `limits.run_timeout`: the longest a run may be given.
    pub max_run_timeout: Duration,
    /// `limits.output_size` and `limits.output_files`.
    pub output_size: ByteSize,
    pub output_files: u64,
}

/// The longest argument list and argument accepted.
const MAX_ARGS: usize = 256;
const MAX_ARG_BYTES: usize = 8 * 1024;
/// The most tool paths one run may name.
const MAX_TOOLS: usize = 32;

fn is_environment_key(text: &str) -> bool {
    // The name of an environment's tree: its key, and the number of the
    // claim that built it (C97).
    crate::paths::parse_tree_name(text).is_some()
}

/// Whether a path is absolute and has no `.` or `..` part, so that
/// comparing it by its parts means what it says.
/// A Python version as a resolution is given it: one to three numbers
/// joined by dots, such as `3`, `3.12` or `3.12.4`.
pub fn is_python_version(text: &str) -> bool {
    let parts: Vec<&str> = text.split('.').collect();
    text.len() <= 16
        && (1..=3).contains(&parts.len())
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.len() <= 4 && p.bytes().all(|b| b.is_ascii_digit()))
}

fn is_plain(path: &Path) -> bool {
    path.is_absolute()
        && path
            .components()
            .all(|c| matches!(c, Component::RootDir | Component::Normal(_)))
        && !path.as_os_str().as_encoded_bytes().contains(&0)
}

/// Whether `path` is `dir` or lies beneath it, part by part.
fn is_within(path: &Path, dir: &Path) -> bool {
    is_plain(path) && path.starts_with(dir)
}

/// The stop time (`TimeoutStopUSec`) of a run's unit. The step that
/// writes a run's result runs within it, and with the two seconds of an
/// instance a slow host could end that step before it wrote the result.
pub const RUN_STOP_TIME: std::time::Duration = std::time::Duration::from_secs(10);

/// The stop time of every other unit of the Hub: an instance's, a
/// build's, a probe's.
pub const UNIT_STOP_TIME: std::time::Duration = std::time::Duration::from_secs(2);

/// What the helper waits for a unit beyond the longest time systemd can
/// take to stop it: for its own looks at the unit.
pub const STOP_WAIT_MARGIN: std::time::Duration = std::time::Duration::from_secs(5);

/// The stop time of a unit of the Hub, by its name.
pub fn stop_time(prefix: &Prefix, unit: &str) -> std::time::Duration {
    if prefix.is_run_unit(unit) {
        RUN_STOP_TIME
    } else {
        UNIT_STOP_TIME
    }
}

/// How long the helper waits for a unit to be gone after it told systemd
/// to stop it: the longest systemd can take, and a margin.
///
/// systemd uses the stop time once for each stage of a stop. With no
/// `ExecStop` (no unit of the Hub has one) these are:
///
/// 1. SIGTERM to the unit's processes, and a wait for them to end;
/// 2. SIGKILL to what is left, and a wait again, as a process in an
///    uninterruptible sleep can outlive it;
/// 3. the `ExecStopPost` step, which writes a run's result; a unit without
///    one passes this stage at once;
/// 4. SIGTERM to what is still left, the step itself included when it ran
///    out of time, and a wait;
/// 5. SIGKILL to that, and a wait.
///
/// Each stage ends as soon as nothing is left to wait for, so a stop
/// normally takes far less. At most it is five stop times for a run (50
/// seconds) and four for any other unit (8 seconds). A run's time limit
/// leads into the same stages.
pub fn stop_wait(prefix: &Prefix, unit: &str) -> std::time::Duration {
    let stages = if prefix.is_run_unit(unit) { 5 } else { 4 };
    stop_time(prefix, unit) * stages + STOP_WAIT_MARGIN
}

/// A unit's Hub socket directory is exactly the one the layout names for
/// its instance id.
fn check_hub_socket_dir(
    layout: &Layout,
    instance: &InstanceId,
    dir: Option<&Path>,
) -> Result<(), String> {
    match dir {
        Some(dir) if dir != layout.hub_socket_dir(instance) => {
            Err("the Hub socket directory is not the unit's own".to_owned())
        }
        _ => Ok(()),
    }
}

fn check_command(command: &[String]) -> Result<(), String> {
    if command.is_empty() || command.len() > MAX_ARGS {
        return Err(format!(
            "the command has {} parts; 1 to {MAX_ARGS} are allowed",
            command.len()
        ));
    }
    if command
        .iter()
        .any(|a| a.len() > MAX_ARG_BYTES || a.contains('\0'))
    {
        return Err("a part of the command is too long or holds a NUL".to_owned());
    }
    Ok(())
}

/// What every line begins with that the helper writes to a build's log
/// before one of the plan's extra steps: the number of the step follows.
pub const BUILD_STEP_MARK: &str = "openseat: build step ";

/// The status with which the helper's relay ends when step `n` of the
/// content type failed is this plus `n`. The relay ends with no status
/// of this range for any other command, whatever that command's own
/// status was: the status of the build unit says which step failed, and
/// nothing that runs inside the build can say it instead.
///
/// The range is 91 to 98, chosen because nothing else that can end a
/// build unit uses it. systemd itself ends a unit it could not set up
/// with 200 to 245 (`200/CHDIR`, `203/EXEC`, `226/NAMESPACE` and so on,
/// in systemd.exec(5)): the range began at 200 once, and a unit that
/// failed at set-up was then reported as a failed step. The others that
/// systemd.exec(5) lists are 0 to 2 for the C library and shells, 3 to 7
/// for init scripts, 64 to 78 for the BSD `sysexits.h`, 126 and 127 for a
/// program a shell cannot run, 128 and up for a signal, and 255. Beside
/// those: 100 is the failure of `apt-get`, 101 that of a Rust program
/// that panics, which the relay is, and 124 and 125 those of `timeout`
/// and of container tools.
pub const BUILD_STEP_STATUS_BASE: u8 = 90;

/// The step of the content type that a build's status names, counting
/// from 1, for a build with `steps` such steps. `None` for any other
/// status, and always for a build without steps.
pub fn failed_build_step(status: Option<i32>, steps: usize) -> Option<usize> {
    let number = usize::try_from(status?.checked_sub(i32::from(BUILD_STEP_STATUS_BASE))?).ok()?;
    (1..=steps.min(MAX_BUILD_STEPS))
        .contains(&number)
        .then_some(number)
}

/// The name of a step's program for a message to the publisher: the last
/// part of its path, shortened. The rest of the command is the
/// operator's text and stays in the Hub's log.
pub fn step_program_name(command: &[String]) -> String {
    let program = command.first().map_or("", String::as_str);
    let name = program.rsplit('/').next().unwrap_or(program);
    name.chars()
        .take(64)
        .flat_map(char::escape_default)
        .collect()
}

/// Checks the extra steps of a build, as the helper receives them: their
/// number and size, their variables, and that every program is a plain
/// absolute path beneath the environment being built, the bundle, or
/// `/usr`. Those are places the build unit sees anyway; a step is given
/// nothing the restore procedure does not have.
pub fn check_build_steps(
    steps: &[PlanStep],
    environment: &Path,
    bundle: Option<&Path>,
) -> Result<(), String> {
    if steps.is_empty() {
        return match bundle {
            None => Ok(()),
            Some(_) => Err("a bundle is named but the build has no steps".to_owned()),
        };
    }
    let Some(bundle) = bundle else {
        return Err("the build has steps but names no bundle".to_owned());
    };
    if steps.len() > MAX_BUILD_STEPS {
        return Err(format!(
            "the build has {} steps; at most {MAX_BUILD_STEPS} are allowed",
            steps.len()
        ));
    }
    for (n, step) in steps.iter().enumerate() {
        let n = n + 1;
        if step.command.is_empty() || step.command.len() > MAX_STEP_ARGUMENTS {
            return Err(format!(
                "build step {n} has {} parts; 1 to {MAX_STEP_ARGUMENTS} are allowed",
                step.command.len()
            ));
        }
        if step.env.len() > MAX_STEP_VARIABLES {
            return Err(format!("build step {n} sets too many variables"));
        }
        if step
            .command
            .iter()
            .chain(step.env.values())
            .any(|text| text.len() > MAX_STEP_TEXT || text.contains('\0'))
        {
            return Err(format!(
                "a text of build step {n} is too long or holds a NUL"
            ));
        }
        if let Some(name) = step.env.keys().find(|name| !step_variable_allowed(name)) {
            return Err(format!(
                "build step {n} sets `{}`, which a step may not set",
                name.escape_default()
            ));
        }
        let program = Path::new(&step.command[0]);
        let allowed = [environment, bundle, Path::new("/usr")];
        let inside = is_plain(program)
            && allowed
                .iter()
                .any(|dir| program.starts_with(dir) && program != *dir);
        if !inside {
            return Err(format!(
                "the program of build step {n} is not a plain path beneath the environment, \
                 the bundle or `/usr`"
            ));
        }
    }
    Ok(())
}

fn check_limits(limits: &Limits, max: &Limits) -> Result<(), String> {
    let cpu_ok = limits.cpu.is_finite() && limits.cpu > 0.0 && limits.cpu <= max.cpu;
    let memory_ok =
        limits.memory.as_bytes() > 0 && limits.memory.as_bytes() <= max.memory.as_bytes();
    let pids_ok = limits.pids > 0 && limits.pids <= max.pids;
    if cpu_ok && memory_ok && pids_ok {
        Ok(())
    } else {
        Err("the limits are not within the operator's `[limits]`".to_owned())
    }
}

/// The largest quota of a volume, 1 EiB. The kernel counts in bytes and in
/// blocks and shifts between them: far above this, a limit can wrap to a
/// small one, or to 0, which is none.
pub const MAX_VOLUME_QUOTA: u64 = 1 << 60;

/// A volume's quota: at least one byte, because 0 means "no limit" to the
/// kernel's quotas, and at most [`MAX_VOLUME_QUOTA`].
fn check_quota(bytes: u64) -> Result<(), String> {
    if bytes == 0 {
        return Err("the quota of a volume is at least one byte".to_owned());
    }
    if bytes > MAX_VOLUME_QUOTA {
        return Err(format!(
            "the quota of a volume is at most {MAX_VOLUME_QUOTA} bytes (1 EiB); choose a \
             smaller one"
        ));
    }
    Ok(())
}

impl Operation {
    /// The operation's name, as it is written in a message.
    pub fn name(&self) -> &'static str {
        match self {
            Operation::StartInstance { .. } => "start_instance",
            Operation::StartBuild { .. } => "start_build",
            Operation::StartResolve { .. } => "start_resolve",
            Operation::Stop { .. } => "stop",
            Operation::List => "list",
            Operation::UnitStatus { .. } => "unit_status",
            Operation::PrepareSpace { .. } => "prepare_space",
            Operation::RemoveSpace { .. } => "remove_space",
            Operation::PrepareBuild { .. } => "prepare_build",
            Operation::RemoveBuild { .. } => "remove_build",
            Operation::FinishBuild { .. } => "finish_build",
            Operation::Probe {} => "probe",
            Operation::StartRun { .. } => "start_run",
            Operation::RunStatus { .. } => "run_status",
            Operation::FinishRun { .. } => "finish_run",
            Operation::RemoveRun { .. } => "remove_run",
            Operation::SpaceDataEmpty { .. } => "space_data_empty",
            Operation::HandOverSpace { .. } => "hand_over_space",
            Operation::TakeSpace { .. } => "take_space",
            Operation::ProbeShared { .. } => "probe_shared",
            Operation::SetDeadline { .. } => "set_deadline",
            Operation::VolumeCreate { .. } => "volume_create",
            Operation::VolumeResize { .. } => "volume_resize",
            Operation::VolumeMeasure { .. } => "volume_measure",
            Operation::VolumeRemove { .. } => "volume_remove",
            Operation::VolumeQuota { .. } => "volume_quota",
            Operation::CollectCrates { .. } => "collect_crates",
            Operation::TakeTarget { .. } => "take_target",
            Operation::KeepTarget { .. } => "keep_target",
        }
    }

    /// Whether this is one of the three operations of a move (version 4).
    pub fn is_move(&self) -> bool {
        matches!(
            self,
            Operation::SpaceDataEmpty { .. }
                | Operation::HandOverSpace { .. }
                | Operation::TakeSpace { .. }
        )
    }

    fn has_registry_credentials(&self) -> bool {
        matches!(
            self,
            Operation::StartBuild { rust: Some(rust), .. } if !rust.registry_credentials.is_empty()
        )
    }

    /// Whether the request holds what version 11 added.
    fn needs_cargo_cache_version(&self) -> bool {
        match self {
            Operation::CollectCrates { .. }
            | Operation::TakeTarget { .. }
            | Operation::KeepTarget { .. } => true,
            Operation::StartBuild {
                rust: Some(rust), ..
            } => rust.cache.is_some(),
            _ => false,
        }
    }

    /// Whether the request holds what version 10 added.
    fn needs_elixir_version(&self) -> bool {
        matches!(self, Operation::StartBuild { elixir, procedure, .. }
            if elixir.is_some() || *procedure == Procedure::ElixirMix)
    }

    /// Whether the request holds what version 7 added: a Rust build, or an
    /// instance or a run whose environment has no interpreter.
    fn needs_rust_version(&self) -> bool {
        match self {
            Operation::StartBuild {
                rust, procedure, ..
            } => rust.is_some() || *procedure == Procedure::RustCargo,
            Operation::StartInstance {
                interpreter_path, ..
            } => interpreter_path.is_none(),
            Operation::StartRun {
                env_path,
                interpreter_path,
                ..
            } => env_path.is_some() && interpreter_path.is_none(),
            _ => false,
        }
    }

    /// Whether the request holds what version 9 added: an operation on a
    /// volume, or a start with volumes. A start without them stays in the
    /// version it always had.
    pub fn needs_volumes_version(&self) -> bool {
        match self {
            Operation::VolumeCreate { .. }
            | Operation::VolumeResize { .. }
            | Operation::VolumeMeasure { .. }
            | Operation::VolumeRemove { .. }
            | Operation::VolumeQuota { .. } => true,
            Operation::StartInstance { volumes, .. } | Operation::StartRun { volumes, .. } => {
                !volumes.is_empty()
            }
            _ => false,
        }
    }

    /// The protocol version a request of this operation names: the
    /// oldest that has it, from version 2 on. An operation added later
    /// keeps its own (C99): a helper of an earlier release still answers
    /// every operation it has.
    pub fn version(&self) -> u32 {
        match self {
            Operation::StartResolve { .. } => RESOLVE_PROTOCOL_VERSION,
            Operation::ProbeShared { .. } => PROBE_SHARED_PROTOCOL_VERSION,
            Operation::SetDeadline { .. } => DEADLINE_PROTOCOL_VERSION,
            op if op.needs_cargo_cache_version() => CARGO_CACHE_PROTOCOL_VERSION,
            op if op.needs_elixir_version() => ELIXIR_PROTOCOL_VERSION,
            op if op.needs_volumes_version() => VOLUMES_PROTOCOL_VERSION,
            op if op.has_registry_credentials() => CREDENTIALS_PROTOCOL_VERSION,
            op if op.needs_rust_version() => RUST_PROTOCOL_VERSION,
            op if op.is_move() => MOVE_PROTOCOL_VERSION,
            _ => PREVIOUS_PROTOCOL_VERSION,
        }
    }

    /// The oldest protocol version that has this operation. The helper
    /// refuses a request that names an older version (C99).
    pub fn introduced_in(&self) -> u32 {
        match self {
            Operation::StartResolve { .. } => RESOLVE_PROTOCOL_VERSION,
            Operation::ProbeShared { .. } => PROBE_SHARED_PROTOCOL_VERSION,
            Operation::SetDeadline { .. } => DEADLINE_PROTOCOL_VERSION,
            op if op.needs_cargo_cache_version() => CARGO_CACHE_PROTOCOL_VERSION,
            op if op.needs_elixir_version() => ELIXIR_PROTOCOL_VERSION,
            op if op.needs_volumes_version() => VOLUMES_PROTOCOL_VERSION,
            op if op.has_registry_credentials() => CREDENTIALS_PROTOCOL_VERSION,
            op if op.needs_rust_version() => RUST_PROTOCOL_VERSION,
            op if op.is_move() => MOVE_PROTOCOL_VERSION,
            _ => OLDEST_PROTOCOL_VERSION,
        }
    }

    /// Checks the form of every value. Returns what is wrong, for the
    /// helper's `invalid` answer.
    pub fn validate(&self, ctx: &ValidationContext) -> Result<(), String> {
        let layout = &ctx.layout;
        let key = |key: &str| {
            if is_environment_key(key) {
                Ok(())
            } else {
                Err("the environment key is not 64 hexadecimal characters".to_owned())
            }
        };
        let interpreter = |path: &Path| {
            if is_plain(path) && ctx.interpreters.iter().any(|i| i == path) {
                Ok(())
            } else {
                Err(format!(
                    "`{}` is not a configured interpreter",
                    path.display()
                ))
            }
        };
        match self {
            Operation::StartInstance {
                instance_id,
                space_id,
                bundle_path,
                env_path,
                interpreter_path,
                command,
                workdir,
                limits,
                network: _,
                env_file,
                hub_socket_dir,
                volumes,
            } => {
                check_hub_socket_dir(layout, instance_id, hub_socket_dir.as_deref())?;
                check_volume_mounts(volumes).map_err(|e| e.to_string())?;
                let bundles = layout.data_dir().join("bundles").join(space_id.to_string());
                if !is_within(bundle_path, &bundles) || bundle_path == &bundles {
                    return Err("the bundle path is not a bundle of this space".to_owned());
                }
                let env_key = env_path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if !is_environment_key(env_key) || *env_path != layout.environment(env_key) {
                    return Err("the environment path is not an environment directory".to_owned());
                }
                if let Some(path) = interpreter_path {
                    interpreter(path)?;
                }
                if !is_within(workdir, bundle_path) {
                    return Err("the working directory is not inside the bundle".to_owned());
                }
                if *env_file != layout.instance_run_dir(instance_id).join(ENV_FILE_NAME) {
                    return Err(
                        "the environment file is not in the instance's runtime directory"
                            .to_owned(),
                    );
                }
                check_command(command)?;
                check_limits(limits, &ctx.max_limits)
            }
            Operation::StartBuild {
                build_id,
                lockfile,
                interpreter_path,
                environment_key,
                procedure,
                proxy_port,
                steps,
                bundle_path,
                rust,
                elixir,
            } => {
                key(environment_key)?;
                if *procedure != Procedure::ElixirMix {
                    interpreter(interpreter_path)?;
                }
                match (*procedure == Procedure::ElixirMix, elixir) {
                    (true, Some(start)) => {
                        // Not the list of interpreters: the request names
                        // where the entry of the configuration really is,
                        // which the helper looks up on the disk.
                        check_elixir_start(
                            start,
                            interpreter_path,
                            &[layout.data_dir(), layout.run_dir(), &layout.volumes_dir()],
                        )?;
                        if *lockfile != layout.build(*build_id).join("project").join("mix.lock") {
                            return Err(
                                "the lockfile is not `project/mix.lock` in the build's directory"
                                    .to_owned(),
                            );
                        }
                        if !steps.is_empty() || bundle_path.is_some() {
                            return Err("an Elixir build takes no steps and no bundle".to_owned());
                        }
                    }
                    (true, None) => {
                        return Err("an Elixir build names its toolchain in `elixir`".to_owned());
                    }
                    (false, Some(_)) => {
                        return Err("`elixir` belongs to the Elixir procedure only".to_owned());
                    }
                    (false, None) => {}
                }
                match (procedure, rust) {
                    (Procedure::RustCargo, Some(start)) => {
                        check_rust_start(
                            start,
                            interpreter_path,
                            &[layout.data_dir(), layout.run_dir()],
                        )?;
                        if *lockfile != layout.build(*build_id).join("project").join("Cargo.lock") {
                            return Err(
                                "the lockfile is not `project/Cargo.lock` in the build's directory"
                                    .to_owned(),
                            );
                        }
                        if !steps.is_empty() || bundle_path.is_some() {
                            return Err("a Rust build takes no steps and no bundle".to_owned());
                        }
                    }
                    (Procedure::RustCargo, None) => {
                        return Err("a Rust build names its selection in `rust`".to_owned());
                    }
                    (_, Some(_)) => {
                        return Err("`rust` belongs to the Rust procedure only".to_owned());
                    }
                    _ => {}
                }
                if let Some(bundle) = bundle_path {
                    // Exactly `bundles/<space>/<bundle>`.
                    let bundles = layout.data_dir().join("bundles");
                    let two_below = bundle
                        .strip_prefix(&bundles)
                        .is_ok_and(|rest| rest.components().count() == 2);
                    if !is_plain(bundle) || !two_below {
                        return Err("the bundle path is not a bundle of a space".to_owned());
                    }
                }
                check_build_steps(
                    steps,
                    &layout.environment(environment_key),
                    bundle_path.as_deref(),
                )?;
                if !is_within(lockfile, &layout.build(*build_id).join("project")) {
                    return Err("the lockfile is not in the build's project directory".to_owned());
                }
                // The compile of a Rust or Elixir build has no proxy: it names
                // no port, and none is looked at.
                let no_proxy = rust
                    .as_ref()
                    .is_some_and(|start| start.phase == RustPhase::Compile)
                    || elixir
                        .as_ref()
                        .is_some_and(|start| start.phase == BuildPhase::Compile);
                if !no_proxy && *proxy_port < 1024 {
                    return Err("the proxy port is not an unprivileged port".to_owned());
                }
                Ok(())
            }
            Operation::StartResolve {
                resolve_id,
                environment_key,
                package_file,
                python_version,
                interpreter_path,
                proxy_port,
            } => {
                key(environment_key)?;
                interpreter(interpreter_path)?;
                let expected = layout
                    .build(*resolve_id)
                    .join("project")
                    .join(crate::requirements::FILE_NAME);
                if *package_file != expected {
                    return Err(format!(
                        "the package file is not `project/{}` in the build's directory",
                        crate::requirements::FILE_NAME
                    ));
                }
                if !is_python_version(python_version) {
                    return Err("the Python version is not a version such as `3.12.4`".to_owned());
                }
                if *proxy_port < 1024 {
                    return Err("the proxy port is not an unprivileged port".to_owned());
                }
                Ok(())
            }
            Operation::Stop { unit, grace_ms } => {
                if !ctx.layout.prefix().is_hub_unit(unit) {
                    return Err("the unit is not one of the Hub's".to_owned());
                }
                if *grace_ms > 24 * 60 * 60 * 1000 {
                    return Err("the grace period is longer than a day".to_owned());
                }
                Ok(())
            }
            Operation::UnitStatus { unit } => {
                if ctx.layout.prefix().is_hub_unit(unit) {
                    Ok(())
                } else {
                    Err("the unit is not one of the Hub's".to_owned())
                }
            }
            Operation::PrepareBuild {
                environment_key, ..
            }
            | Operation::RemoveBuild {
                environment_key, ..
            }
            | Operation::FinishBuild {
                environment_key, ..
            } => key(environment_key),
            Operation::StartRun {
                run_id,
                instance_id,
                space_id,
                bundle_path,
                env_path,
                interpreter_path,
                tool_paths,
                command,
                workdir,
                limits,
                network: _,
                loopback: _,
                timeout_ms,
                copy,
                output: _,
                env_file,
                hub_socket_dir,
                volumes,
            } => {
                check_hub_socket_dir(layout, instance_id, hub_socket_dir.as_deref())?;
                check_volume_mounts(volumes).map_err(|e| e.to_string())?;
                let bundles = layout.data_dir().join("bundles").join(space_id.to_string());
                if !is_within(bundle_path, &bundles) || bundle_path == &bundles {
                    return Err("the bundle path is not a bundle of this space".to_owned());
                }
                if let Some(env_path) = env_path {
                    let env_key = env_path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    if !is_environment_key(env_key) || *env_path != layout.environment(env_key) {
                        return Err(
                            "the environment path is not an environment directory".to_owned()
                        );
                    }
                }
                if let Some(path) = interpreter_path {
                    interpreter(path)?;
                }
                if interpreter_path.is_some() && env_path.is_none() {
                    return Err("an interpreter and an environment path go together".to_owned());
                }
                if tool_paths.len() > MAX_TOOLS {
                    return Err(format!("more than {MAX_TOOLS} tool paths"));
                }
                for tool in tool_paths {
                    if !is_plain(tool) || !ctx.tools.iter().any(|t| t == tool) {
                        return Err(format!("`{}` is not a configured tool", tool.display()));
                    }
                }
                let work = layout.run_work(*run_id);
                let inside = if *copy { &work } else { bundle_path };
                if !is_within(workdir, inside) {
                    return Err(if *copy {
                        "the working directory is not inside the run's working copy".to_owned()
                    } else {
                        "the working directory is not inside the bundle".to_owned()
                    });
                }
                if *env_file != layout.run_run_dir(instance_id).join(ENV_FILE_NAME) {
                    return Err(
                        "the environment file is not in the run's runtime directory".to_owned()
                    );
                }
                if *timeout_ms == 0 || *timeout_ms > ctx.max_run_timeout.as_millis() {
                    return Err(
                        "the time limit is not within the operator's `limits.run_timeout`"
                            .to_owned(),
                    );
                }
                check_command(command)?;
                check_limits(limits, &ctx.max_limits)
            }
            // Ids are checked by their types when the message is read.
            Operation::RunStatus { .. }
            | Operation::FinishRun { .. }
            | Operation::RemoveRun { .. } => Ok(()),
            Operation::List
            | Operation::Probe {}
            | Operation::PrepareSpace { .. }
            | Operation::RemoveSpace { .. }
            | Operation::SpaceDataEmpty { .. }
            | Operation::HandOverSpace { .. }
            | Operation::TakeSpace { .. } => Ok(()),
            Operation::ProbeShared { scratch } => {
                if is_scratch_name(scratch) {
                    Ok(())
                } else {
                    Err("the scratch name is not 1 to 32 lower-case letters and digits".to_owned())
                }
            }
            Operation::SetDeadline {
                unit,
                deadline_ms: _,
                grace_ms,
            } => {
                if !ctx.layout.prefix().is_hub_unit(unit) {
                    return Err(
                        "the unit is not a run, a build or an instance of the Hub".to_owned()
                    );
                }
                if !(MIN_DEADLINE_GRACE_MS..=MAX_DEADLINE_GRACE_MS).contains(grace_ms) {
                    return Err("the grace is not between two minutes and one day".to_owned());
                }
                Ok(())
            }
            Operation::VolumeCreate { quota_bytes, .. }
            | Operation::VolumeResize { quota_bytes, .. } => check_quota(*quota_bytes),
            Operation::VolumeMeasure { .. } | Operation::VolumeRemove { .. } => Ok(()),
            Operation::CollectCrates { .. } => Ok(()),
            Operation::TakeTarget { slot, .. } | Operation::KeepTarget { slot, .. } => {
                if is_target_slot(slot) {
                    Ok(())
                } else {
                    Err("the slot is not 64 lower-case hexadecimal characters".to_owned())
                }
            }
            Operation::VolumeQuota {
                backend,
                volume_id: _,
                quota_bytes,
            } => {
                if !crate::config::is_backend_name(backend) {
                    return Err("the backend's name is not a name a backend can have".to_owned());
                }
                check_quota(*quota_bytes)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::units::ByteSize;

    fn ctx() -> ValidationContext {
        ValidationContext {
            layout: Layout::default(),
            interpreters: vec!["/opt/python/3.13.1/bin/python3".into()],
            max_limits: Limits {
                cpu: 4.0,
                memory: ByteSize::from_gib(8),
                pids: 512,
            },
            tools: vec!["/opt/quarto/1.11.9/bin".into()],
            max_run_timeout: Duration::from_mins(360),
            output_size: ByteSize::from_gib(1),
            output_files: 50_000,
        }
    }

    type Change = Box<dyn Fn(&mut Start)>;

    struct Start {
        instance: InstanceId,
        space: SpaceId,
        bundle: PathBuf,
        env: PathBuf,
        interpreter: PathBuf,
        command: Vec<String>,
        workdir: PathBuf,
        limits: Limits,
        env_file: PathBuf,
        hub_socket_dir: Option<PathBuf>,
    }

    impl Start {
        fn new() -> Self {
            let instance: InstanceId = "abcdefghijkl".parse().unwrap();
            let space = SpaceId::new();
            let bundle = PathBuf::from(format!("/var/lib/openseat/bundles/{space}/b1"));
            Self {
                env_file: PathBuf::from("/run/openseat/i/abcdefghijkl/env"),
                hub_socket_dir: Some(PathBuf::from("/run/openseat/h/abcdefghijkl")),
                instance,
                space,
                workdir: bundle.clone(),
                bundle,
                env: PathBuf::from(format!("/var/lib/openseat/envs/{}", "a".repeat(64))),
                interpreter: "/opt/python/3.13.1/bin/python3".into(),
                command: vec!["python".into(), "app.py".into()],
                limits: Limits {
                    cpu: 1.0,
                    memory: ByteSize::from_gib(1),
                    pids: 64,
                },
            }
        }

        fn operation(&self) -> Operation {
            Operation::StartInstance {
                instance_id: self.instance.clone(),
                space_id: self.space,
                bundle_path: self.bundle.clone(),
                env_path: self.env.clone(),
                interpreter_path: Some(self.interpreter.clone()),
                command: self.command.clone(),
                workdir: self.workdir.clone(),
                limits: self.limits.clone(),
                network: Network::Deny,
                env_file: self.env_file.clone(),
                hub_socket_dir: self.hub_socket_dir.clone(),
                volumes: Vec::new(),
            }
        }
    }

    #[test]
    fn a_request_round_trips_through_a_frame() {
        let request = Request {
            version: PROTOCOL_VERSION,
            id: 7,
            operation: Start::new().operation(),
        };
        let frame = encode_frame(&request).unwrap();
        let len = decode_len(frame[..4].try_into().unwrap()).unwrap();
        assert_eq!(len, frame.len() - 4);
        assert_eq!(decode_body::<Request>(&frame[4..]).unwrap(), request);
        let mut wire = Vec::new();
        write_frame(&mut wire, &request).unwrap();
        assert_eq!(wire, frame);
        assert_eq!(
            read_frame::<_, Request>(&mut wire.as_slice()).unwrap(),
            request
        );
    }

    #[test]
    fn the_wire_form_is_fixed() {
        let request = Request {
            version: 1,
            id: 2,
            operation: Operation::Stop {
                unit: "openseat-i-abcdefghijkl.service".into(),
                grace_ms: 5000,
            },
        };
        assert_eq!(
            serde_json::to_string(&request).unwrap(),
            r#"{"version":1,"id":2,"operation":{"op":"stop","unit":"openseat-i-abcdefghijkl.service","grace_ms":5000}}"#
        );
        let list = serde_json::to_string(&Operation::List).unwrap();
        assert_eq!(list, r#"{"op":"list"}"#);
        let response = Response {
            version: 1,
            id: 2,
            outcome: Outcome::Error {
                code: HelperErrorCode::Refused,
                message: "no".into(),
            },
        };
        assert_eq!(
            serde_json::to_string(&response).unwrap(),
            r#"{"version":1,"id":2,"outcome":{"status":"error","code":"refused","message":"no"}}"#
        );
        // Every operation's name is its tag.
        for operation in [
            Operation::List,
            Operation::Probe {},
            Start::new().operation(),
        ] {
            let value = serde_json::to_value(&operation).unwrap();
            assert_eq!(value["op"], operation.name());
        }
    }

    #[test]
    fn a_probe_takes_no_value_and_answers_with_named_checks() {
        assert_eq!(
            serde_json::to_string(&Operation::Probe {}).unwrap(),
            r#"{"op":"probe"}"#
        );
        // Nothing can be smuggled into a probe: it has no fields.
        assert!(serde_json::from_str::<Operation>(r#"{"op":"probe","user":"root"}"#).is_err());
        assert!(serde_json::from_str::<Operation>(r#"{"op":"probe","command":["id"]}"#).is_err());
        let reply = Reply::Probes {
            checks: vec![ProbeCheck {
                name: "connect-loopback".into(),
                protection: Protection::NetworkPolicy,
                scope: ProbeScope::Instances,
                outcome: ProbeOutcome::Refused,
                detail: "timed out".into(),
            }],
        };
        let text = serde_json::to_string(&reply).unwrap();
        assert_eq!(
            text,
            r#"{"kind":"probes","checks":[{"name":"connect-loopback","protection":"network_policy","scope":"instances","outcome":"refused","detail":"timed out"}]}"#
        );
        assert_eq!(serde_json::from_str::<Reply>(&text).unwrap(), reply);
        // An outcome the Hub does not know is not read as a protection.
        assert!(serde_json::from_str::<Reply>(&text.replace("refused", "fine")).is_err());
        // An attempt that was not made has a word of its own, so that it
        // is taken neither for a refusal nor for a success.
        let Reply::Probes { checks } =
            serde_json::from_str::<Reply>(&text.replace("refused", "not_attempted")).unwrap()
        else {
            panic!("a probe's answer");
        };
        assert_eq!(checks[0].outcome, ProbeOutcome::NotAttempted);
    }

    #[test]
    fn what_is_not_in_the_format_is_refused_when_read() {
        for text in [
            // An unknown operation.
            r#"{"version":1,"id":1,"operation":{"op":"run_as_root","command":["id"]}}"#,
            // A unit property smuggled into a known operation.
            r#"{"version":1,"id":1,"operation":{"op":"stop","unit":"openseat-i-abcdefghijkl.service","grace_ms":1,"User":"root"}}"#,
            // An extra field on the request.
            r#"{"version":1,"id":1,"operation":{"op":"list"},"uid":0}"#,
            // An id that is not an id.
            r#"{"version":1,"id":1,"operation":{"op":"prepare_space","space_id":"../../etc"}}"#,
            r#"{"version":1,"id":-1,"operation":{"op":"list"}}"#,
            r#"[]"#,
            "",
        ] {
            assert!(decode_body::<Request>(text.as_bytes()).is_err(), "{text}");
        }
    }

    #[test]
    fn a_frame_length_is_checked_before_the_body_is_read() {
        assert!(matches!(
            decode_len([0, 0, 0, 0]),
            Err(FrameError::Length(0))
        ));
        assert!(matches!(
            decode_len([0xff, 0xff, 0xff, 0xff]),
            Err(FrameError::Length(_))
        ));
        assert_eq!(decode_len([0, 0, 0, 2]).unwrap(), 2);
        let too_long = (MAX_FRAME as u32 + 1).to_be_bytes();
        assert!(decode_len(too_long).is_err());
        // A reader is not made to allocate what the prefix claims.
        let mut wire: &[u8] = &[0x7f, 0xff, 0xff, 0xff, b'{'];
        assert!(matches!(
            read_frame::<_, Request>(&mut wire),
            Err(FrameError::Length(_))
        ));
        // A frame that ends early is an error, not a short message.
        let mut cut: &[u8] = &[0, 0, 0, 9, b'{'];
        assert!(matches!(
            read_frame::<_, Request>(&mut cut),
            Err(FrameError::Io(_))
        ));
        let big = Operation::Stop {
            unit: "x".repeat(MAX_FRAME),
            grace_ms: 0,
        };
        assert!(matches!(encode_frame(&big), Err(FrameError::Length(_))));
    }

    #[test]
    fn a_well_formed_start_is_valid() {
        Start::new().operation().validate(&ctx()).unwrap();
    }

    #[test]
    fn a_start_of_version_one_names_no_hub_socket_and_is_still_read() {
        assert!(is_supported_version(1));
        assert!(is_supported_version(PROTOCOL_VERSION));
        assert!(!is_supported_version(0));
        assert!(!is_supported_version(PROTOCOL_VERSION + 1));
        let mut start = Start::new();
        start.hub_socket_dir = None;
        let operation = start.operation();
        let text = serde_json::to_string(&operation).unwrap();
        assert!(!text.contains("hub_socket_dir"), "{text}");
        let read: Operation = serde_json::from_str(&text).unwrap();
        assert_eq!(read, operation);
        read.validate(&ctx()).unwrap();
    }

    #[test]
    fn a_start_with_a_value_outside_its_place_is_invalid() {
        let other_space = SpaceId::new();
        let cases: Vec<(&str, Change)> = vec![
            ("bundle", Box::new(|s| s.bundle = "/etc".into())),
            (
                "bundle",
                Box::new(move |s| {
                    s.bundle = format!("/var/lib/openseat/bundles/{other_space}/b1").into();
                }),
            ),
            (
                "bundle",
                Box::new(|s| {
                    s.bundle =
                        format!("/var/lib/openseat/bundles/{}/../../../../etc", s.space).into();
                }),
            ),
            (
                "bundle",
                Box::new(|s| {
                    s.bundle = format!("/var/lib/openseat/bundles/{}", s.space).into();
                }),
            ),
            (
                "environment path",
                Box::new(|s| s.env = "/var/lib/openseat/envs/short".into()),
            ),
            (
                "environment path",
                Box::new(|s| {
                    s.env = format!("/tmp/envs/{}", "a".repeat(64)).into();
                }),
            ),
            (
                "interpreter",
                Box::new(|s| s.interpreter = "/bin/sh".into()),
            ),
            (
                "interpreter",
                Box::new(|s| {
                    s.interpreter = "/opt/python/3.13.1/bin/../bin/python3".into();
                }),
            ),
            ("working directory", Box::new(|s| s.workdir = "/".into())),
            (
                "working directory",
                Box::new(|s| s.workdir = s.bundle.join("../other")),
            ),
            (
                "environment file",
                Box::new(|s| s.env_file = "/run/openseat/i/zzzzzzzzzzzz/env".into()),
            ),
            (
                "environment file",
                Box::new(|s| s.env_file = "/etc/shadow".into()),
            ),
            (
                "Hub socket directory",
                Box::new(|s| s.hub_socket_dir = Some("/run/openseat/h/zzzzzzzzzzzz".into())),
            ),
            (
                "Hub socket directory",
                Box::new(|s| s.hub_socket_dir = Some("/run/openseat/i/abcdefghijkl".into())),
            ),
            (
                "Hub socket directory",
                Box::new(|s| {
                    s.hub_socket_dir = Some("/run/openseat/h/abcdefghijkl/../../etc".into());
                }),
            ),
            ("command", Box::new(|s| s.command.clear())),
            ("command", Box::new(|s| s.command = vec!["a\0b".into()])),
            ("command", Box::new(|s| s.command = vec!["x".into(); 1000])),
            ("limits", Box::new(|s| s.limits.cpu = 64.0)),
            ("limits", Box::new(|s| s.limits.cpu = f64::NAN)),
            ("limits", Box::new(|s| s.limits.cpu = -1.0)),
            (
                "limits",
                Box::new(|s| s.limits.memory = ByteSize::from_gib(1024)),
            ),
            ("limits", Box::new(|s| s.limits.pids = 0)),
        ];
        for (n, (word, change)) in cases.iter().enumerate() {
            let mut start = Start::new();
            change(&mut start);
            let err = start.operation().validate(&ctx()).unwrap_err();
            assert!(err.contains(word), "case {n}: {err}");
        }
    }

    #[test]
    fn only_the_hubs_units_can_be_named() {
        let build = BuildId::new();
        let prefix = Prefix::default();
        let is_hub_unit = |unit: &str| prefix.is_hub_unit(unit);
        assert!(is_hub_unit("openseat-i-abcdefghijkl.service"));
        assert!(is_hub_unit(&prefix.build_unit(build)));
        for unit in [
            "sshd.service",
            "openseat-hub.service",
            "openseat-helper.service",
            "openseat-i-abcdefghijkl.service.d",
            "openseat-i-ABCDEFGHIJKL.service",
            "openseat-i-abc.service",
            "openseat-i-abcdefghijkl.socket",
            "openseat-i-../../x.service",
            "openseat-b-not-a-uuid.service",
            // Another installation's units are not this one's (C156(3)).
            "openseat-ns-t-i-abcdefghijkl.service",
            "openseat-ns-t-r-abcdefghijkl.service",
            "",
        ] {
            assert!(!is_hub_unit(unit), "{unit}");
            let stop = Operation::Stop {
                unit: unit.to_owned(),
                grace_ms: 0,
            };
            assert!(stop.validate(&ctx()).is_err(), "{unit}");
            let status = Operation::UnitStatus {
                unit: unit.to_owned(),
            };
            assert!(status.validate(&ctx()).is_err(), "{unit}");
        }
        let long = Operation::Stop {
            unit: "openseat-i-abcdefghijkl.service".into(),
            grace_ms: u64::MAX,
        };
        assert!(long.validate(&ctx()).is_err());
    }

    #[test]
    fn the_steps_of_a_build_are_checked() {
        let build_id = BuildId::new();
        let key = "b".repeat(64);
        let env = format!("/var/lib/openseat/envs/{key}");
        let space = SpaceId::new();
        let bundle = format!("/var/lib/openseat/bundles/{space}/{}", BuildId::new());
        let step = |command: &[&str], env: &[(&str, &str)]| PlanStep {
            command: command.iter().map(|c| (*c).to_owned()).collect(),
            env: env
                .iter()
                .map(|(n, v)| ((*n).to_owned(), (*v).to_owned()))
                .collect(),
        };
        let build = |steps: Vec<PlanStep>, bundle_path: Option<&str>| {
            Operation::StartBuild {
                steps,
                bundle_path: bundle_path.map(PathBuf::from),
                build_id,
                lockfile: format!("/var/lib/openseat/builds/{build_id}/project/uv.lock").into(),
                interpreter_path: "/opt/python/3.13.1/bin/python3".into(),
                environment_key: key.clone(),
                procedure: Procedure::PythonUvLock,
                proxy_port: 40123,
                rust: None,
                elixir: None,
            }
            .validate(&ctx())
        };
        let python = format!("{env}/bin/python");
        let script = format!("{bundle}/build.py");
        build(
            vec![
                step(&[&python, &script], &[("MODE", "release")]),
                step(&["/usr/bin/make"], &[]),
                step(&[&script], &[]),
            ],
            Some(&bundle),
        )
        .unwrap();
        // The bundle: of a space, in the data directory, and only with
        // steps.
        for other in [
            "/var/lib/openseat/bundles",
            &format!("/var/lib/openseat/bundles/{space}"),
            &format!("{bundle}/sub"),
            &format!("/var/lib/openseat/bundles/{space}/../x/y"),
            "/var/lib/openseat/db/a/b",
            "/etc/a/b",
            "bundles/a/b",
        ] {
            assert!(
                build(vec![step(&["/usr/bin/make"], &[])], Some(other)).is_err(),
                "{other}"
            );
        }
        assert!(build(vec![step(&["/usr/bin/make"], &[])], None).is_err());
        assert!(build(Vec::new(), Some(&bundle)).is_err());
        // The program.
        for program in [
            "make",
            "/bin/sh",
            "/usr",
            &env,
            &bundle,
            &format!("{env}/../x"),
            &format!("/var/lib/openseat/envs/{}/bin/python", "c".repeat(64)),
            "/var/lib/openseat/db/hub.sqlite",
        ] {
            assert!(
                build(vec![step(&[program], &[])], Some(&bundle)).is_err(),
                "{program}"
            );
        }
        // The bounds.
        assert!(build(vec![step(&[], &[])], Some(&bundle)).is_err());
        assert!(build(vec![step(&["/usr/bin/make"], &[]); 9], Some(&bundle)).is_err());
        build(vec![step(&["/usr/bin/make"], &[]); 8], Some(&bundle)).unwrap();
        let long = "a".repeat(4097);
        assert!(build(vec![step(&["/usr/bin/make", &long], &[])], Some(&bundle)).is_err());
        assert!(build(vec![step(&["/usr/bin/make", "a\0b"], &[])], Some(&bundle)).is_err());
        let arguments: Vec<&str> = std::iter::once("/usr/bin/make")
            .chain(std::iter::repeat_n("a", 64))
            .collect();
        assert!(build(vec![step(&arguments, &[])], Some(&bundle)).is_err());
        for name in [
            "PATH",
            "HOME",
            "https_proxy",
            "LD_LIBRARY_PATH",
            "UV_CACHE_DIR",
            "a b",
        ] {
            assert!(
                build(
                    vec![step(&["/usr/bin/make"], &[(name, "x")])],
                    Some(&bundle)
                )
                .is_err(),
                "{name}"
            );
        }
        assert!(
            build(
                vec![step(&["/usr/bin/make"], &[("A", &long)])],
                Some(&bundle)
            )
            .is_err()
        );
        // A request of an earlier Hub, without the fields, is read as a
        // build without steps.
        let old = serde_json::json!({"start_build": {"build_id": build_id,
            "lockfile": format!("/var/lib/openseat/builds/{build_id}/project/uv.lock"),
            "interpreter_path": "/opt/python/3.13.1/bin/python3",
            "environment_key": key, "procedure": "python_uv_lock", "proxy_port": 40123}});
        if let Ok(Operation::StartBuild {
            steps, bundle_path, ..
        }) = serde_json::from_value::<Operation>(old)
        {
            assert!(steps.is_empty() && bundle_path.is_none());
        }
    }

    #[test]
    fn a_build_is_checked() {
        let build_id = BuildId::new();
        let good = |change: &dyn Fn(&mut Operation)| {
            let mut op = Operation::StartBuild {
                steps: Vec::new(),
                bundle_path: None,
                build_id,
                lockfile: format!("/var/lib/openseat/builds/{build_id}/project/uv.lock").into(),
                interpreter_path: "/opt/python/3.13.1/bin/python3".into(),
                environment_key: "b".repeat(64),
                procedure: Procedure::PythonUvLock,
                proxy_port: 40123,
                rust: None,
                elixir: None,
            };
            change(&mut op);
            op.validate(&ctx())
        };
        good(&|_| {}).unwrap();
        assert!(
            good(&|op| {
                if let Operation::StartBuild { lockfile, .. } = op {
                    *lockfile = "/var/lib/openseat/hub.db".into();
                }
            })
            .is_err()
        );
        assert!(
            good(&|op| {
                if let Operation::StartBuild {
                    environment_key, ..
                } = op
                {
                    *environment_key = "../x".into();
                }
            })
            .is_err()
        );
        assert!(
            good(&|op| {
                if let Operation::StartBuild { proxy_port, .. } = op {
                    *proxy_port = 22;
                }
            })
            .is_err()
        );
        assert!(
            good(&|op| {
                if let Operation::StartBuild {
                    interpreter_path, ..
                } = op
                {
                    *interpreter_path = "/usr/bin/env".into();
                }
            })
            .is_err()
        );
        let finish = Operation::FinishBuild {
            build_id,
            environment_key: "Z".repeat(64),
        };
        assert!(finish.validate(&ctx()).is_err());
    }

    #[test]
    fn a_resolution_is_checked_and_sent_as_version_three() {
        let resolve_id = BuildId::new();
        let make = |change: &dyn Fn(&mut Operation)| {
            let mut op = Operation::StartResolve {
                resolve_id,
                environment_key: "c".repeat(64),
                package_file: format!(
                    "/var/lib/openseat/builds/{resolve_id}/project/requirements.txt"
                )
                .into(),
                python_version: "3.12.4".into(),
                interpreter_path: "/opt/python/3.13.1/bin/python3".into(),
                proxy_port: 40123,
            };
            change(&mut op);
            op
        };
        let good = make(&|_| {});
        good.validate(&ctx()).unwrap();
        assert_eq!(good.version(), 3);
        assert_eq!(good.introduced_in(), 3);
        assert_eq!(good.name(), "start_resolve");
        let text = serde_json::to_string(&good).unwrap();
        assert_eq!(serde_json::from_str::<Operation>(&text).unwrap(), good);
        // Every other operation is sent as version 2, which a helper of
        // the earlier release answers.
        assert_eq!(Operation::List.version(), 2);
        let set = |f: fn(&mut Operation)| make(&f).validate(&ctx());
        assert!(
            set(
                |op| if let Operation::StartResolve { package_file, .. } = op {
                    *package_file = "/var/lib/openseat/hub.db".into();
                }
            )
            .is_err()
        );
        assert!(
            set(
                |op| if let Operation::StartResolve { package_file, .. } = op {
                    let other = BuildId::new();
                    *package_file =
                        format!("/var/lib/openseat/builds/{other}/project/requirements.txt").into();
                }
            )
            .is_err()
        );
        for version in [
            "",
            "3.12; rm -rf /",
            "--index-url",
            "3.x",
            "3.12.4.1",
            "3..12",
        ] {
            let op = make(&|op| {
                if let Operation::StartResolve { python_version, .. } = op {
                    *python_version = version.to_owned();
                }
            });
            assert!(op.validate(&ctx()).is_err(), "{version}");
        }
        assert!(
            set(|op| {
                if let Operation::StartResolve {
                    interpreter_path, ..
                } = op
                {
                    *interpreter_path = "/usr/bin/env".into();
                }
            })
            .is_err()
        );
        assert!(
            set(|op| {
                if let Operation::StartResolve {
                    environment_key, ..
                } = op
                {
                    *environment_key = "../envs".into();
                }
            })
            .is_err()
        );
        assert!(
            set(
                |op| if let Operation::StartResolve { proxy_port, .. } = op {
                    *proxy_port = 80;
                }
            )
            .is_err()
        );
    }

    type RunChange = Box<dyn Fn(&mut Operation)>;

    fn start_run(copy: bool) -> Operation {
        let run_id = RunId::new();
        let space = SpaceId::new();
        let bundle = PathBuf::from(format!("/var/lib/openseat/bundles/{space}/b1"));
        Operation::StartRun {
            run_id,
            instance_id: "abcdefghijkl".parse().unwrap(),
            space_id: space,
            workdir: if copy {
                format!("/var/lib/openseat/runs/{run_id}/work").into()
            } else {
                bundle.clone()
            },
            bundle_path: bundle,
            env_path: Some(format!("/var/lib/openseat/envs/{}", "a".repeat(64)).into()),
            interpreter_path: Some("/opt/python/3.13.1/bin/python3".into()),
            tool_paths: vec!["/opt/quarto/1.11.9/bin".into()],
            command: vec!["quarto".into(), "render".into()],
            limits: Limits {
                cpu: 1.0,
                memory: ByteSize::from_gib(1),
                pids: 64,
            },
            network: Network::Deny,
            loopback: true,
            timeout_ms: 3_600_000,
            copy,
            output: true,
            env_file: "/run/openseat/r/abcdefghijkl/env".into(),
            hub_socket_dir: Some("/run/openseat/h/abcdefghijkl".into()),
            volumes: Vec::new(),
        }
    }

    const CARGO: &str = "/usr/lib/rust-toolchains/1.97.0/bin/cargo";

    fn rust_ctx() -> ValidationContext {
        let mut ctx = ctx();
        ctx.interpreters.push(CARGO.into());
        ctx
    }

    fn rust_build(phase: RustPhase) -> Operation {
        let build_id = BuildId::new();
        Operation::StartBuild {
            build_id,
            lockfile: format!("/var/lib/openseat/builds/{build_id}/project/Cargo.lock").into(),
            interpreter_path: CARGO.into(),
            environment_key: "b".repeat(64),
            procedure: Procedure::RustCargo,
            proxy_port: 40123,
            steps: Vec::new(),
            bundle_path: None,
            elixir: None,
            rust: Some(RustStart {
                phase,
                toolchain_dir: "/usr/lib/rust-toolchains/1.97.0".into(),
                host: "x86_64-unknown-linux-gnu".into(),
                package: None,
                bin: "hello".into(),
                features: vec!["serde/derive".into()],
                default_features: true,
                profile: "release".into(),
                registry_credentials: Vec::new(),
                cache: None,
            }),
        }
    }

    #[test]
    fn the_new_operations_round_trip_and_an_older_version_is_not_sent_them() {
        let (build_id, space_id) = (BuildId::new(), SpaceId::new());
        let slot = "0a".repeat(32);
        let operations = [
            (
                Operation::CollectCrates { build_id },
                serde_json::json!({"op": "collect_crates", "build_id": build_id}),
            ),
            (
                Operation::TakeTarget {
                    build_id,
                    space_id,
                    slot: slot.clone(),
                },
                serde_json::json!({
                    "op": "take_target", "build_id": build_id, "space_id": space_id, "slot": slot
                }),
            ),
            (
                Operation::KeepTarget {
                    build_id,
                    space_id,
                    slot: slot.clone(),
                },
                serde_json::json!({
                    "op": "keep_target", "build_id": build_id, "space_id": space_id, "slot": slot
                }),
            ),
        ];
        for (operation, wire) in operations {
            assert_eq!(serde_json::to_value(&operation).unwrap(), wire);
            assert_eq!(
                serde_json::from_value::<Operation>(wire.clone()).unwrap(),
                operation
            );
            assert_eq!(wire["op"], operation.name());
            assert_eq!((operation.version(), operation.introduced_in()), (11, 11));
            operation.validate(&ctx()).unwrap();
            // No path, and nothing beside what is listed.
            let mut more = wire;
            more["path"] = "/etc".into();
            assert!(serde_json::from_value::<Operation>(more).is_err());
        }
        assert_eq!(
            serde_json::to_value(Reply::Target { moved: true }).unwrap(),
            serde_json::json!({"kind": "target", "moved": true})
        );
        // A build with a cache is of version 11; without one it is what it
        // was, and its request does not hold the word.
        for (cache, word) in [
            (RustCache::Scratch, "scratch"),
            (RustCache::ScratchAndCrates, "scratch_and_crates"),
        ] {
            let mut build = rust_build(RustPhase::Compile);
            assert_eq!(build.version(), RUST_PROTOCOL_VERSION);
            assert!(
                serde_json::to_value(&build).unwrap()["rust"]
                    .get("cache")
                    .is_none()
            );
            if let Operation::StartBuild { rust: Some(r), .. } = &mut build {
                r.cache = Some(cache);
            }
            assert_eq!((build.version(), build.introduced_in()), (11, 11));
            assert_eq!(serde_json::to_value(&build).unwrap()["rust"]["cache"], word);
            build.validate(&rust_ctx()).unwrap();
        }
    }

    #[test]
    fn a_slot_is_only_a_slot() {
        let good = "0123456789abcdef".repeat(4);
        assert!(is_target_slot(&good));
        for bad in [
            String::new(),
            good[1..].to_owned(),
            format!("{good}0"),
            good.to_uppercase(),
            format!("{}g", &good[1..]),
            format!("../{}", &good[3..]),
            format!("/{}", &good[1..]),
            format!("{}\0", &good[1..]),
            format!("{}\n", &good[1..]),
            "٠".repeat(32),
        ] {
            assert!(!is_target_slot(&bad), "{bad:?}");
            let (build_id, space_id) = (BuildId::new(), SpaceId::new());
            let slot = bad;
            for operation in [
                Operation::TakeTarget {
                    build_id,
                    space_id,
                    slot: slot.clone(),
                },
                Operation::KeepTarget {
                    build_id,
                    space_id,
                    slot,
                },
            ] {
                assert!(operation.validate(&ctx()).is_err());
            }
        }
    }

    #[test]
    fn registry_credentials_go_with_the_fetch_phase_only() {
        let with = |phase: RustPhase, names: &[&str]| {
            let mut operation = rust_build(phase);
            if let Operation::StartBuild {
                rust: Some(rust), ..
            } = &mut operation
            {
                rust.registry_credentials = names.iter().map(|n| (*n).to_owned()).collect();
            }
            operation
        };
        let ok = with(RustPhase::Fetch, &["corp"]);
        assert_eq!(ok.version(), CREDENTIALS_PROTOCOL_VERSION);
        assert_eq!(ok.introduced_in(), 8);
        ok.validate(&rust_ctx()).unwrap();
        // The field is left out when empty, so that version 7 is as it was.
        let plain = with(RustPhase::Fetch, &[]);
        assert_eq!(plain.version(), RUST_PROTOCOL_VERSION);
        assert!(
            !serde_json::to_string(&plain)
                .unwrap()
                .contains("registry_credentials")
        );
        plain.validate(&rust_ctx()).unwrap();
        for (phase, names) in [
            (RustPhase::Compile, &["corp"][..]),
            (RustPhase::Fetch, &["--x"]),
            (RustPhase::Fetch, &["crates-io"]),
            (RustPhase::Fetch, &["a b"]),
            (RustPhase::Fetch, &["corp", "corp"]),
        ] {
            assert!(
                with(phase, names).validate(&rust_ctx()).is_err(),
                "{names:?}"
            );
        }
        let many: Vec<String> = (0..17).map(|n| format!("r{n}")).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        assert!(with(RustPhase::Fetch, &many).validate(&rust_ctx()).is_err());
    }

    #[test]
    fn every_request_of_version_six_is_written_as_before() {
        // Instance with an interpreter: `interpreter_path` is written, as before.
        let instance = Start::new().operation();
        let json = serde_json::to_value(&instance).unwrap();
        assert_eq!(json["interpreter_path"], "/opt/python/3.13.1/bin/python3");
        assert_eq!(instance.version(), 2);
        assert_eq!(instance.introduced_in(), 1);
        // A build of uv.lock carries no `rust`.
        let build_id = BuildId::new();
        let build = Operation::StartBuild {
            build_id,
            lockfile: format!("/var/lib/openseat/builds/{build_id}/project/uv.lock").into(),
            interpreter_path: "/opt/python/3.13.1/bin/python3".into(),
            environment_key: "b".repeat(64),
            procedure: Procedure::PythonUvLock,
            proxy_port: 40123,
            steps: Vec::new(),
            bundle_path: None,
            rust: None,
            elixir: None,
        };
        assert_eq!(
            serde_json::to_string(&build).unwrap(),
            format!(
                r#"{{"op":"start_build","build_id":"{build_id}","lockfile":"/var/lib/openseat/builds/{build_id}/project/uv.lock","interpreter_path":"/opt/python/3.13.1/bin/python3","environment_key":"{}","procedure":"python_uv_lock","proxy_port":40123}}"#,
                "b".repeat(64)
            )
        );
        assert_eq!((build.version(), build.introduced_in()), (2, 1));
        // A run with an environment and an interpreter, and one with neither.
        for copy in [false, true] {
            let run = start_run(copy);
            assert_eq!(run.version(), 2);
            let json = serde_json::to_value(&run).unwrap();
            assert!(json.get("interpreter_path").is_some());
        }
        let mut bare = start_run(false);
        if let Operation::StartRun {
            env_path,
            interpreter_path,
            ..
        } = &mut bare
        {
            *env_path = None;
            *interpreter_path = None;
        }
        assert_eq!(bare.version(), 2);
    }

    #[test]
    fn a_rust_build_is_a_request_of_version_seven_and_checked() {
        let good = rust_build(RustPhase::Fetch);
        assert_eq!((good.version(), good.introduced_in()), (7, 7));
        assert_eq!(good.version(), RUST_PROTOCOL_VERSION);
        good.validate(&rust_ctx()).unwrap();
        assert_eq!(
            serde_json::to_value(&good).unwrap()["rust"]["phase"],
            "fetch"
        );
        let changed = |change: &dyn Fn(&mut Operation)| {
            let mut op = rust_build(RustPhase::Compile);
            change(&mut op);
            op.validate(&rust_ctx())
        };
        let on_rust = |op: &mut Operation, change: &dyn Fn(&mut RustStart)| {
            if let Operation::StartBuild { rust: Some(r), .. } = op {
                change(r);
            }
        };
        changed(&|_| {}).unwrap();
        type Change = Box<dyn Fn(&mut Operation)>;
        let bad: Vec<(&str, Change)> = vec![
            (
                "toolchain",
                Box::new(move |op| {
                    on_rust(op, &|r| r.toolchain_dir = "/usr/lib/rust-toolchains".into())
                }),
            ),
            (
                "host",
                Box::new(move |op| on_rust(op, &|r| r.host = "X86".into())),
            ),
            (
                "bin",
                Box::new(move |op| on_rust(op, &|r| r.bin = "--x".into())),
            ),
            (
                "feature",
                Box::new(move |op| on_rust(op, &|r| r.features = vec!["a b".into()])),
            ),
            (
                "profile",
                Box::new(move |op| on_rust(op, &|r| r.profile = "bench".into())),
            ),
            (
                "lockfile",
                Box::new(|op| {
                    if let Operation::StartBuild {
                        build_id, lockfile, ..
                    } = op
                    {
                        *lockfile =
                            format!("/var/lib/openseat/builds/{build_id}/project/uv.lock").into();
                    }
                }),
            ),
            (
                "steps",
                Box::new(|op| {
                    if let Operation::StartBuild { steps, .. } = op {
                        steps.push(PlanStep {
                            command: vec!["true".into()],
                            env: Default::default(),
                        });
                    }
                }),
            ),
            (
                "rust with another procedure",
                Box::new(|op| {
                    if let Operation::StartBuild { procedure, .. } = op {
                        *procedure = Procedure::PythonUvLock;
                    }
                }),
            ),
            (
                "rust procedure without rust",
                Box::new(|op| {
                    if let Operation::StartBuild { rust, .. } = op {
                        *rust = None;
                    }
                }),
            ),
        ];
        for (name, change) in &bad {
            assert!(changed(change.as_ref()).is_err(), "{name}");
        }
        assert_eq!(
            toolchain_root(Path::new(CARGO)),
            PathBuf::from("/usr/lib/rust-toolchains/1.97.0")
        );
        // A toolchain near the root, or in the Hub's own directories, is
        // refused by the form of the request.
        let layout = Layout::default();
        let avoid = [layout.data_dir(), layout.run_dir()];
        let start = |dir: &str| RustStart {
            toolchain_dir: dir.into(),
            ..match rust_build(RustPhase::Fetch) {
                Operation::StartBuild { rust: Some(r), .. } => r,
                _ => unreachable!(),
            }
        };
        for (cargo, root) in [
            ("/bin/cargo", "/"),
            ("/opt/cargo", "/opt"),
            ("/var/lib/bin/cargo", "/var/lib"),
            ("/var/lib/openseat/tc/bin/cargo", "/var/lib/openseat/tc"),
            ("/run/openseat/x/bin/cargo", "/run/openseat/x"),
            ("/run/bin/cargo", "/run"),
        ] {
            let refused = check_rust_start(&start(root), Path::new(cargo), &avoid);
            assert!(refused.is_err(), "{cargo}");
        }
        assert!(check_rust_start(&start("/usr"), Path::new("/usr/bin/cargo"), &avoid).is_ok());
        assert!(
            check_rust_start(
                &start("/opt/rust/1.97.0"),
                Path::new("/opt/rust/1.97.0/bin/cargo"),
                &avoid
            )
            .is_ok()
        );
        // Through `validate`, with the toolchain listed.
        let mut ctx = rust_ctx();
        ctx.interpreters.push("/bin/cargo".into());
        let mut near = rust_build(RustPhase::Fetch);
        if let Operation::StartBuild {
            interpreter_path,
            rust: Some(r),
            ..
        } = &mut near
        {
            *interpreter_path = "/bin/cargo".into();
            r.toolchain_dir = "/".into();
        }
        assert!(near.validate(&ctx).is_err());
        // A host that reads as an option, `..`, and too many features.
        for host in ["-x", "..", "a b"] {
            let mut bad = start("/usr/lib/rust-toolchains/1.97.0");
            bad.host = host.into();
            assert!(
                check_rust_start(&bad, Path::new(CARGO), &avoid).is_err(),
                "{host}"
            );
        }
        let mut many = start("/usr/lib/rust-toolchains/1.97.0");
        many.features = (0..65).map(|n| format!("f{n}")).collect();
        assert!(check_rust_start(&many, Path::new(CARGO), &avoid).is_err());

        assert_eq!(
            toolchain_root(Path::new("/opt/rust/1.97.0/bin/cargo")),
            PathBuf::from("/opt/rust/1.97.0")
        );
        assert_eq!(
            toolchain_root(Path::new("/usr/bin/cargo")),
            PathBuf::from("/usr")
        );
        assert_eq!(
            toolchain_root(Path::new("/opt/x/cargo")),
            PathBuf::from("/opt/x")
        );
    }

    #[test]
    fn an_instance_or_a_run_without_an_interpreter_is_version_seven() {
        let mut start = Start::new().operation();
        if let Operation::StartInstance {
            interpreter_path, ..
        } = &mut start
        {
            *interpreter_path = None;
        }
        assert_eq!((start.version(), start.introduced_in()), (7, 7));
        start.validate(&ctx()).unwrap();
        assert!(
            serde_json::to_value(&start)
                .unwrap()
                .get("interpreter_path")
                .is_none()
        );
        // A run with an environment and no interpreter.
        let mut run = start_run(false);
        if let Operation::StartRun {
            interpreter_path, ..
        } = &mut run
        {
            *interpreter_path = None;
        }
        assert_eq!(run.version(), 7);
        run.validate(&ctx()).unwrap();
        // An interpreter without an environment is refused, as before.
        let mut alone = start_run(false);
        if let Operation::StartRun { env_path, .. } = &mut alone {
            *env_path = None;
        }
        assert!(alone.validate(&ctx()).is_err());
    }

    #[test]
    fn a_well_formed_run_is_valid() {
        for copy in [false, true] {
            let op = start_run(copy);
            op.validate(&ctx()).unwrap();
            assert_eq!(serde_json::to_value(&op).unwrap()["op"], "start_run");
        }
        // A run without an environment names neither path.
        let mut op = start_run(false);
        if let Operation::StartRun {
            env_path,
            interpreter_path,
            ..
        } = &mut op
        {
            *env_path = None;
            *interpreter_path = None;
        }
        op.validate(&ctx()).unwrap();
        let finish = Operation::FinishRun {
            run_id: RunId::new(),
            instance_id: "abcdefghijkl".parse().unwrap(),
            keep_output: true,
        };
        finish.validate(&ctx()).unwrap();
        assert_eq!(serde_json::to_value(&finish).unwrap()["op"], "finish_run");
    }

    #[test]
    fn a_run_with_a_value_outside_its_place_is_invalid() {
        macro_rules! set {
            ($field:ident, $value:expr) => {
                Box::new(|op: &mut Operation| {
                    if let Operation::StartRun { $field, .. } = op {
                        *$field = $value;
                    }
                }) as RunChange
            };
        }
        let cases: Vec<(&str, bool, RunChange)> = vec![
            ("tool", false, set!(tool_paths, vec!["/usr/bin".into()])),
            ("tool", false, set!(tool_paths, vec!["/".into()])),
            (
                "tool",
                false,
                set!(tool_paths, vec!["/opt/quarto/1.11.9/bin/../../..".into()]),
            ),
            (
                "tool",
                false,
                set!(tool_paths, vec!["/opt/quarto/1.11.9/bin".into(); 100]),
            ),
            ("time limit", false, set!(timeout_ms, 0)),
            ("time limit", false, set!(timeout_ms, 6 * 3_600_000 + 1)),
            ("time limit", false, set!(timeout_ms, u64::MAX)),
            ("bundle", false, set!(bundle_path, "/etc".into())),
            ("working directory", false, set!(workdir, "/".into())),
            // With a copy, the bundle is no longer the place to work in.
            (
                "working copy",
                true,
                set!(workdir, "/var/lib/openseat/bundles".into()),
            ),
            (
                "working copy",
                true,
                set!(
                    workdir,
                    format!("/var/lib/openseat/runs/{}/work", RunId::new()).into()
                ),
            ),
            (
                "environment path",
                false,
                set!(env_path, Some("/tmp/e".into())),
            ),
            ("go together", false, set!(env_path, None)),
            (
                "interpreter",
                false,
                set!(interpreter_path, Some("/bin/sh".into())),
            ),
            (
                "environment file",
                false,
                set!(env_file, "/run/openseat/i/abcdefghijkl/env".into()),
            ),
            (
                "environment file",
                false,
                set!(env_file, "/etc/shadow".into()),
            ),
            ("command", false, set!(command, Vec::new())),
            (
                "limits",
                false,
                set!(
                    limits,
                    Limits {
                        cpu: 64.0,
                        memory: ByteSize::from_gib(1),
                        pids: 64
                    }
                ),
            ),
        ];
        for (n, (word, copy, change)) in cases.iter().enumerate() {
            let mut op = start_run(*copy);
            change(&mut op);
            let err = op.validate(&ctx()).unwrap_err();
            assert!(err.contains(word), "case {n}: {err}");
        }
        // Nothing but the listed values can be sent.
        let mut value = serde_json::to_value(start_run(false)).unwrap();
        value["User"] = "root".into();
        assert!(serde_json::from_value::<Operation>(value).is_err());
        assert!(
            serde_json::from_str::<Operation>(
                r#"{"op":"finish_run","run_id":"../x","instance_id":"abcdefghijkl","keep_output":true}"#
            )
            .is_err()
        );
    }

    #[test]
    fn a_run_unit_is_one_of_the_hubs() {
        let prefix = Prefix::default();
        assert!(prefix.is_hub_unit("openseat-r-abcdefghijkl.service"));
        assert!(prefix.is_run_unit("openseat-r-abcdefghijkl.service"));
        assert!(!prefix.is_run_unit("openseat-i-abcdefghijkl.service"));
        assert!(!prefix.is_hub_unit("openseat-r-ABC.service"));
        assert!(!prefix.is_hub_unit("openseat-r-../etc/x.service"));
    }

    #[test]
    fn only_a_status_of_the_relay_s_range_names_a_step_and_only_one_the_build_has() {
        // A build without steps has no failing step, whatever its status.
        for status in [None, Some(1), Some(91), Some(98)] {
            assert_eq!(failed_build_step(status, 0), None);
        }
        assert_eq!(failed_build_step(Some(91), 2), Some(1));
        assert_eq!(failed_build_step(Some(92), 2), Some(2));
        // Not a step of this build.
        assert_eq!(failed_build_step(Some(93), 2), None);
        assert_eq!(failed_build_step(Some(90), 2), None);
        assert_eq!(failed_build_step(Some(1), 2), None);
        assert_eq!(failed_build_step(Some(-1), 2), None);
        assert_eq!(failed_build_step(None, 2), None);
        assert_eq!(failed_build_step(Some(99), 100), None);
    }

    #[test]
    fn no_status_that_names_a_step_is_one_that_something_else_ends_a_unit_with() {
        // What systemd.exec(5) lists, and what the comment at the
        // constant adds. systemd's own statuses for a unit it could not
        // set up are the ones that were taken for steps once.
        let taken = (0..=7)
            .chain(64..=78)
            .chain([100, 101, 124, 125, 126, 127])
            .chain(128..=255);
        for status in taken {
            assert_eq!(
                failed_build_step(Some(status), MAX_BUILD_STEPS),
                None,
                "{status}"
            );
        }
        let base = i32::from(BUILD_STEP_STATUS_BASE);
        for step in 1..=MAX_BUILD_STEPS {
            let status = base + i32::try_from(step).unwrap();
            assert_eq!(failed_build_step(Some(status), MAX_BUILD_STEPS), Some(step));
        }
    }

    #[test]
    fn a_publisher_is_told_the_name_of_a_step_s_program_and_no_more() {
        let command = |parts: &[&str]| parts.iter().map(|p| (*p).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            step_program_name(&command(&[
                "/usr/bin/sh",
                "-c",
                "curl -H 'X-Key: secret' ..."
            ])),
            "sh"
        );
        assert_eq!(step_program_name(&command(&["/e/bin/python"])), "python");
        assert_eq!(step_program_name(&[]), "");
        let long = format!("/usr/bin/{}", "x".repeat(300));
        assert_eq!(step_program_name(&[long]).len(), 64);
        assert_eq!(step_program_name(&command(&["/usr/bin/a\nb"])), "a\\nb");
    }

    /// One operation of every kind that existed before version 4, with
    /// the version and the oldest version each names.
    fn existing_operations() -> Vec<(Operation, u32, u32)> {
        let build_id = BuildId::new();
        let run_id = RunId::new();
        let instance_id: InstanceId = "abcdefghijkl".parse().unwrap();
        let key = "a".repeat(64);
        let mut instance = Start::new();
        // Version 1 names no Hub socket directory.
        instance.hub_socket_dir = None;
        let mut run = start_run(false);
        if let Operation::StartRun { hub_socket_dir, .. } = &mut run {
            *hub_socket_dir = None;
        }
        vec![
            (instance.operation(), 2, 1),
            (
                Operation::StartBuild {
                    build_id,
                    lockfile: format!("/var/lib/openseat/builds/{build_id}/project/uv.lock").into(),
                    interpreter_path: "/opt/python/3.13.1/bin/python3".into(),
                    environment_key: key.clone(),
                    procedure: Procedure::PythonUvLock,
                    proxy_port: 40000,
                    steps: Vec::new(),
                    bundle_path: None,
                    rust: None,
                    elixir: None,
                },
                2,
                1,
            ),
            (
                Operation::StartResolve {
                    resolve_id: build_id,
                    environment_key: key.clone(),
                    package_file: format!(
                        "/var/lib/openseat/builds/{build_id}/project/requirements.txt"
                    )
                    .into(),
                    python_version: "3.12".into(),
                    interpreter_path: "/opt/python/3.13.1/bin/python3".into(),
                    proxy_port: 40000,
                },
                3,
                3,
            ),
            (
                Operation::Stop {
                    unit: "openseat-i-abcdefghijkl.service".into(),
                    grace_ms: 1,
                },
                2,
                1,
            ),
            (Operation::List, 2, 1),
            (
                Operation::UnitStatus {
                    unit: "openseat-i-abcdefghijkl.service".into(),
                },
                2,
                1,
            ),
            (
                Operation::PrepareSpace {
                    space_id: SpaceId::new(),
                },
                2,
                1,
            ),
            (
                Operation::RemoveSpace {
                    space_id: SpaceId::new(),
                },
                2,
                1,
            ),
            (
                Operation::PrepareBuild {
                    build_id,
                    environment_key: key.clone(),
                },
                2,
                1,
            ),
            (
                Operation::RemoveBuild {
                    build_id,
                    environment_key: key.clone(),
                },
                2,
                1,
            ),
            (
                Operation::FinishBuild {
                    build_id,
                    environment_key: key,
                },
                2,
                1,
            ),
            (run, 2, 1),
            (
                Operation::RunStatus {
                    run_id,
                    instance_id: instance_id.clone(),
                },
                2,
                1,
            ),
            (
                Operation::FinishRun {
                    run_id,
                    instance_id: instance_id.clone(),
                    keep_output: true,
                },
                2,
                1,
            ),
            (
                Operation::RemoveRun {
                    run_id,
                    instance_id,
                },
                2,
                1,
            ),
            (Operation::Probe {}, 2, 1),
        ]
    }

    #[test]
    fn every_existing_operation_keeps_its_versions_and_is_read_in_version_one() {
        // C99: version 4 changes neither function for an operation that
        // existed before it, so a helper of an earlier release still reads
        // each, and a Hub of protocol 1 is still served.
        let operations = existing_operations();
        let names: std::collections::BTreeSet<&str> =
            operations.iter().map(|(op, _, _)| op.name()).collect();
        assert_eq!(names.len(), 16, "one of every operation before version 4");
        assert_eq!(OLDEST_PROTOCOL_VERSION, 1);
        assert_eq!(PREVIOUS_PROTOCOL_VERSION, 2);
        assert_eq!(PROTOCOL_VERSION, 11);
        for (op, version, introduced) in operations {
            let name = op.name();
            assert_eq!(op.version(), version, "{name}");
            assert_eq!(op.introduced_in(), introduced, "{name}");
            assert!(!op.is_move(), "{name}");
            // A request of version 1 of each that has it is read, and its
            // version is one the helper answers and not older than the
            // operation: the two checks the helper makes before the work.
            let request = Request {
                version: OLDEST_PROTOCOL_VERSION,
                id: 7,
                operation: op.clone(),
            };
            let read: Request = decode_body(&encode_frame(&request).unwrap()[4..]).unwrap();
            assert_eq!(read, request, "{name}");
            assert!(is_supported_version(read.version));
            assert_eq!(
                read.version >= read.operation.introduced_in(),
                name != "start_resolve",
                "{name}"
            );
            op.validate(&ctx())
                .unwrap_or_else(|e| panic!("{name}: {e}"));
        }
    }

    #[test]
    fn the_three_operations_of_a_move_are_of_version_four_and_round_trip() {
        let space_id = SpaceId::new();
        let moves = [
            (Operation::SpaceDataEmpty { space_id }, "space_data_empty"),
            (Operation::HandOverSpace { space_id }, "hand_over_space"),
            (Operation::TakeSpace { space_id }, "take_space"),
        ];
        for (op, name) in moves {
            assert_eq!(op.name(), name);
            assert!(op.is_move());
            assert_eq!(op.version(), 4, "{name}");
            assert_eq!(op.introduced_in(), 4, "{name}");
            op.validate(&ctx()).unwrap();
            let request = Request {
                version: op.version(),
                id: 3,
                operation: op.clone(),
            };
            let text = serde_json::to_string(&request).unwrap();
            assert_eq!(
                text,
                format!(
                    r#"{{"version":4,"id":3,"operation":{{"op":"{name}","space_id":"{space_id}"}}}}"#
                )
            );
            assert_eq!(serde_json::from_str::<Request>(&text).unwrap(), request);
            // Nothing else may ride along, and the space id is checked.
            for bad in [
                format!(
                    r#"{{"version":4,"id":3,"operation":{{"op":"{name}","space_id":"{space_id}","uid":0}}}}"#
                ),
                format!(
                    r#"{{"version":4,"id":3,"operation":{{"op":"{name}","space_id":"../../etc"}}}}"#
                ),
                format!(r#"{{"version":4,"id":3,"operation":{{"op":"{name}"}}}}"#),
            ] {
                assert!(decode_body::<Request>(bad.as_bytes()).is_err(), "{bad}");
            }
        }
        for reply in [
            Reply::Empty { empty: true },
            Reply::Empty { empty: false },
            Reply::Path {
                path: Layout::default().moving(space_id),
            },
        ] {
            let text = serde_json::to_string(&reply).unwrap();
            assert_eq!(serde_json::from_str::<Reply>(&text).unwrap(), reply);
        }
        assert_eq!(
            serde_json::to_string(&Reply::Empty { empty: true }).unwrap(),
            r#"{"kind":"empty","empty":true}"#
        );
    }

    /// Version 5 adds the trial as root on the data directory, and changes
    /// no operation that was there before (stage 5, piece 5.2b1).
    #[test]
    fn the_trial_on_the_data_directory_is_of_version_five_and_round_trips() {
        let op = Operation::ProbeShared {
            scratch: "a1b2c3".into(),
        };
        assert_eq!(op.name(), "probe_shared");
        assert!(!op.is_move());
        assert_eq!((op.version(), op.introduced_in()), (5, 5));
        assert_eq!(PROBE_SHARED_PROTOCOL_VERSION, 5);
        op.validate(&ctx()).unwrap();
        let request = Request {
            version: op.version(),
            id: 9,
            operation: op,
        };
        let text = serde_json::to_string(&request).unwrap();
        assert_eq!(
            text,
            r#"{"version":5,"id":9,"operation":{"op":"probe_shared","scratch":"a1b2c3"}}"#
        );
        assert_eq!(serde_json::from_str::<Request>(&text).unwrap(), request);
        // The scratch name is one plain name, and nothing rides along.
        for bad in ["", "..", "a/b", "A", "a b", "a.b", &"a".repeat(33)] {
            let op = Operation::ProbeShared {
                scratch: bad.to_owned(),
            };
            assert!(op.validate(&ctx()).is_err(), "{bad:?}");
        }
        for bad in [
            r#"{"version":5,"id":9,"operation":{"op":"probe_shared"}}"#,
            r#"{"version":5,"id":9,"operation":{"op":"probe_shared","scratch":"a","uid":0}}"#,
        ] {
            assert!(decode_body::<Request>(bad.as_bytes()).is_err(), "{bad}");
        }
    }

    /// Busy is its own answer, apart from a refusal by a rule (C117(4)).
    #[test]
    fn busy_is_an_answer_of_its_own() {
        let busy = Outcome::Error {
            code: HelperErrorCode::Busy,
            message: "x".into(),
        };
        let text = serde_json::to_string(&busy).unwrap();
        assert_eq!(text, r#"{"status":"error","code":"busy","message":"x"}"#);
        assert_eq!(serde_json::from_str::<Outcome>(&text).unwrap(), busy);
        assert_ne!(HelperErrorCode::Busy, HelperErrorCode::Refused);
    }

    /// Version 6 adds the moving deadline. It changes no earlier operation.
    #[test]
    fn set_deadline_is_of_version_six_and_names_a_unit_of_the_hub() {
        let unit = Prefix::default().instance_unit(&InstanceId::new());
        let op = Operation::SetDeadline {
            unit: unit.clone(),
            deadline_ms: 1_000_000,
            grace_ms: MIN_DEADLINE_GRACE_MS,
        };
        assert_eq!(op.name(), "set_deadline");
        assert_eq!((op.version(), op.introduced_in()), (6, 6));
        assert_eq!(DEADLINE_PROTOCOL_VERSION, 6);
        op.validate(&ctx()).unwrap();
        let request = Request {
            version: op.version(),
            id: 4,
            operation: op.clone(),
        };
        let text = serde_json::to_string(&request).unwrap();
        assert_eq!(serde_json::from_str::<Request>(&text).unwrap(), request);
        assert!(
            Operation::SetDeadline {
                unit: "not-a-unit.service".into(),
                deadline_ms: 1,
                grace_ms: MIN_DEADLINE_GRACE_MS,
            }
            .validate(&ctx())
            .is_err()
        );
        assert!(
            Operation::SetDeadline {
                unit,
                deadline_ms: 1,
                grace_ms: MIN_DEADLINE_GRACE_MS - 1,
            }
            .validate(&ctx())
            .is_err()
        );
    }

    fn with_volumes(mut operation: Operation, mounts: Vec<VolumeMount>) -> Operation {
        match &mut operation {
            Operation::StartInstance { volumes, .. } | Operation::StartRun { volumes, .. } => {
                *volumes = mounts;
            }
            other => panic!("`{}` has no volumes", other.name()),
        }
        operation
    }

    fn mount(target: &str) -> VolumeMount {
        VolumeMount {
            volume_id: VolumeId::new(),
            target: target.into(),
            read_only: false,
        }
    }

    /// GX-65: a start with volumes names version 9, so that an older
    /// helper refuses it whole; one without is written as before.
    #[test]
    fn a_start_with_volumes_needs_version_9_and_one_without_does_not() {
        assert_eq!(VOLUMES_PROTOCOL_VERSION, 9);
        for plain in [Start::new().operation(), start_run(false)] {
            assert_eq!((plain.version(), plain.introduced_in()), (2, 1));
            let json = serde_json::to_string(&plain).unwrap();
            assert!(!json.contains("volumes"), "{json}");
            assert_eq!(serde_json::from_str::<Operation>(&json).unwrap(), plain);
            plain.validate(&ctx()).unwrap();

            let start = with_volumes(plain.clone(), vec![mount("/mnt/shared")]);
            assert_eq!((start.version(), start.introduced_in()), (9, 9));
            let json = serde_json::to_string(&start).unwrap();
            assert_eq!(serde_json::from_str::<Operation>(&json).unwrap(), start);
            start.validate(&ctx()).unwrap();

            // The helper checks the mounts again.
            for mounts in [
                vec![mount("/etc")],
                vec![mount("/mnt/../x")],
                vec![mount("/mnt/a"), mount("/mnt/a")],
                (0..9).map(|n| mount(&format!("/mnt/v{n}"))).collect(),
            ] {
                let start = with_volumes(plain.clone(), mounts);
                assert!(start.validate(&ctx()).is_err(), "{start:?}");
            }
        }
        // The version of volumes is above that of a program without an
        // interpreter, which the same start can be.
        let mut start = with_volumes(Start::new().operation(), vec![mount("/mnt/shared")]);
        if let Operation::StartInstance {
            interpreter_path, ..
        } = &mut start
        {
            *interpreter_path = None;
        }
        assert_eq!((start.version(), start.introduced_in()), (9, 9));
    }

    #[test]
    fn the_operations_of_a_volume_are_of_version_nine_and_name_no_path() {
        let id: VolumeId = "0193a5b0-0000-7000-8000-0000000000a1".parse().unwrap();
        let written = r#""volume_id":"0193a5b0-0000-7000-8000-0000000000a1""#;
        for (op, name, fields) in [
            (
                Operation::VolumeCreate {
                    volume_id: id,
                    quota_bytes: 7,
                    hard: true,
                },
                "volume_create",
                format!(r#"{written},"quota_bytes":7,"hard":true"#),
            ),
            (
                Operation::VolumeResize {
                    volume_id: id,
                    quota_bytes: 7,
                },
                "volume_resize",
                format!(r#"{written},"quota_bytes":7"#),
            ),
            (
                Operation::VolumeMeasure { volume_id: id },
                "volume_measure",
                written.to_owned(),
            ),
            (
                Operation::VolumeRemove { volume_id: id },
                "volume_remove",
                written.to_owned(),
            ),
            (
                Operation::VolumeQuota {
                    backend: "containers".into(),
                    volume_id: id,
                    quota_bytes: 7,
                },
                "volume_quota",
                format!(r#""backend":"containers",{written},"quota_bytes":7"#),
            ),
        ] {
            assert_eq!(op.name(), name);
            assert_eq!((op.version(), op.introduced_in()), (9, 9), "{name}");
            assert!(!op.is_move());
            let text = serde_json::to_string(&op).unwrap();
            assert_eq!(text, format!(r#"{{"op":"{name}",{fields}}}"#));
            assert_eq!(serde_json::from_str::<Operation>(&text).unwrap(), op);
            op.validate(&ctx()).unwrap();
        }
        // To the kernel a limit of 0 is no limit.
        for op in [
            Operation::VolumeCreate {
                volume_id: id,
                quota_bytes: 0,
                hard: false,
            },
            Operation::VolumeResize {
                volume_id: id,
                quota_bytes: 0,
            },
            Operation::VolumeQuota {
                backend: "containers".into(),
                volume_id: id,
                quota_bytes: 0,
            },
            Operation::VolumeQuota {
                backend: "../systemd".into(),
                volume_id: id,
                quota_bytes: 7,
            },
        ] {
            assert!(op.validate(&ctx()).is_err(), "{op:?}");
        }
        // Nor is one so large that the kernel's own count wraps.
        for (quota_bytes, valid) in [
            (1 << 60, true),
            ((1 << 60) + 1, false),
            (1 << 63, false),
            (u64::MAX, false),
        ] {
            for op in [
                Operation::VolumeCreate {
                    volume_id: id,
                    quota_bytes,
                    hard: true,
                },
                Operation::VolumeResize {
                    volume_id: id,
                    quota_bytes,
                },
                Operation::VolumeQuota {
                    backend: "containers".into(),
                    volume_id: id,
                    quota_bytes,
                },
            ] {
                assert_eq!(op.validate(&ctx()).is_ok(), valid, "{op:?}");
            }
        }
    }

    #[test]
    fn the_answers_about_a_volume_have_a_fixed_form() {
        for (reply, text) in [
            (
                Reply::Volume {
                    gid: 300_000,
                    project_id: None,
                },
                r#"{"kind":"volume","gid":300000,"project_id":null}"#,
            ),
            (
                Reply::VolumeSize {
                    bytes: 5,
                    files: 2,
                    unshared: 1,
                    unshared_paths: vec!["a/b".into()],
                },
                r#"{"kind":"volume_size","bytes":5,"files":2,"unshared":1,"unshared_paths":["a/b"]}"#,
            ),
            (
                Reply::Removed { removed: true },
                r#"{"kind":"removed","removed":true}"#,
            ),
        ] {
            assert_eq!(serde_json::to_string(&reply).unwrap(), text);
            assert_eq!(serde_json::from_str::<Reply>(text).unwrap(), reply);
        }
        for (code, text) in [
            (HelperErrorCode::VolumeNoGid, "volume_no_gid"),
            (
                HelperErrorCode::VolumeQuotaUnavailable,
                "volume_quota_unavailable",
            ),
            (HelperErrorCode::VolumeExists, "volume_exists"),
            (HelperErrorCode::VolumeUnknown, "volume_unknown"),
            (
                HelperErrorCode::VolumeTargetInvalid,
                "volume_target_invalid",
            ),
            (HelperErrorCode::VolumeTooMany, "volume_too_many"),
        ] {
            assert_eq!(serde_json::to_value(code).unwrap(), text);
        }
    }

    const ELIXIR: &str = "/opt/elixir/1.18.4/bin/elixir";

    fn elixir_build(phase: BuildPhase) -> Operation {
        let build_id: BuildId = "018f2b7e-0000-7000-8000-000000000001".parse().unwrap();
        Operation::StartBuild {
            build_id,
            lockfile: format!("/var/lib/openseat/builds/{build_id}/project/mix.lock").into(),
            interpreter_path: ELIXIR.into(),
            environment_key: "b".repeat(64),
            procedure: Procedure::ElixirMix,
            proxy_port: match phase {
                BuildPhase::Fetch => 3128,
                BuildPhase::Compile => 0,
            },
            steps: Vec::new(),
            bundle_path: None,
            rust: None,
            elixir: Some(ElixirStart {
                phase,
                elixir_dir: "/opt/elixir/1.18.4".into(),
                erlang_dir: "/opt/erlang/27.3.4".into(),
                mix_home: "/opt/elixir/mix-1.18".into(),
                release: None,
                assets: None,
            }),
        }
    }

    fn elixir_start() -> ElixirStart {
        match elixir_build(BuildPhase::Compile) {
            Operation::StartBuild {
                elixir: Some(start),
                ..
            } => start,
            _ => unreachable!(),
        }
    }

    #[test]
    fn an_elixir_build_is_a_request_of_version_ten() {
        for (phase, word, port) in [
            (BuildPhase::Fetch, "fetch", 3128),
            (BuildPhase::Compile, "compile", 0),
        ] {
            let build = elixir_build(phase);
            assert_eq!((build.version(), build.introduced_in()), (10, 10));
            assert_eq!(build.version(), ELIXIR_PROTOCOL_VERSION);
            // The toolchain is on no list here: the helper compares it with
            // its own configuration, on the disk.
            build.validate(&ctx()).unwrap();
            assert_eq!(
                serde_json::to_string(&build).unwrap(),
                format!(
                    r#"{{"op":"start_build","build_id":"018f2b7e-0000-7000-8000-000000000001","lockfile":"/var/lib/openseat/builds/018f2b7e-0000-7000-8000-000000000001/project/mix.lock","interpreter_path":"/opt/elixir/1.18.4/bin/elixir","environment_key":"{}","procedure":"elixir_mix","proxy_port":{port},"elixir":{{"phase":"{word}","elixir_dir":"/opt/elixir/1.18.4","erlang_dir":"/opt/erlang/27.3.4","mix_home":"/opt/elixir/mix-1.18"}}}}"#,
                    "b".repeat(64)
                )
            );
            let request = Request {
                version: build.version(),
                id: 1,
                operation: build,
            };
            let read: Request = decode_body(&encode_frame(&request).unwrap()[4..]).unwrap();
            assert_eq!(read, request);
        }
        // A request can set no variable: there is no field for one.
        let mut json = serde_json::to_value(elixir_build(BuildPhase::Compile)).unwrap();
        json["elixir"]["env"] = serde_json::json!({ "ERL_FLAGS": "-eval x" });
        assert!(serde_json::from_value::<Operation>(json).is_err());
    }

    /// Byte for byte, and in the version it always had: a helper of an
    /// earlier release reads every build but an Elixir one.
    #[test]
    fn requests_of_the_other_procedures_are_written_as_before() {
        let id = "018f2b7e-0000-7000-8000-000000000001";
        let key = "b".repeat(64);
        for (procedure, name, lockfile) in [
            (Procedure::PythonUvLock, "python_uv_lock", "uv.lock"),
            (Procedure::PythonPylock, "python_pylock", "pylock.toml"),
            (Procedure::RRenv, "r_renv", "renv.lock"),
        ] {
            let build = Operation::StartBuild {
                build_id: id.parse().unwrap(),
                lockfile: format!("/var/lib/openseat/builds/{id}/project/{lockfile}").into(),
                interpreter_path: "/opt/python/3.13.1/bin/python3".into(),
                environment_key: key.clone(),
                procedure,
                proxy_port: 3128,
                steps: Vec::new(),
                bundle_path: None,
                rust: None,
                elixir: None,
            };
            assert_eq!(
                serde_json::to_string(&build).unwrap(),
                format!(
                    r#"{{"op":"start_build","build_id":"{id}","lockfile":"/var/lib/openseat/builds/{id}/project/{lockfile}","interpreter_path":"/opt/python/3.13.1/bin/python3","environment_key":"{key}","procedure":"{name}","proxy_port":3128}}"#
                )
            );
            assert_eq!((build.version(), build.introduced_in()), (2, 1));
        }
        for (phase, word) in [(RustPhase::Fetch, "fetch"), (RustPhase::Compile, "compile")] {
            let mut build = rust_build(phase);
            if let Operation::StartBuild {
                build_id, lockfile, ..
            } = &mut build
            {
                *build_id = id.parse().unwrap();
                *lockfile = format!("/var/lib/openseat/builds/{id}/project/Cargo.lock").into();
            }
            assert_eq!(
                serde_json::to_string(&build).unwrap(),
                format!(
                    r#"{{"op":"start_build","build_id":"{id}","lockfile":"/var/lib/openseat/builds/{id}/project/Cargo.lock","interpreter_path":"/usr/lib/rust-toolchains/1.97.0/bin/cargo","environment_key":"{key}","procedure":"rust_cargo","proxy_port":40123,"rust":{{"phase":"{word}","toolchain_dir":"/usr/lib/rust-toolchains/1.97.0","host":"x86_64-unknown-linux-gnu","bin":"hello","features":["serde/derive"],"default_features":true,"profile":"release"}}}}"#
                )
            );
            assert_eq!((build.version(), build.introduced_in()), (7, 7));
        }
    }

    #[test]
    fn an_elixir_build_with_a_value_outside_its_place_is_invalid() {
        type Change = Box<dyn Fn(&mut Operation)>;
        fn field(change: impl Fn(&mut ElixirStart) + 'static) -> Change {
            Box::new(move |op| {
                if let Operation::StartBuild {
                    elixir: Some(start),
                    ..
                } = op
                {
                    change(start);
                }
            })
        }
        let bad: Vec<(&str, Change)> = vec![
            (
                "another program",
                field(|e| e.elixir_dir = "/opt/elixir/1.17.3".into()),
            ),
            ("no toolchain", {
                Box::new(|op| {
                    if let Operation::StartBuild { elixir, .. } = op {
                        *elixir = None;
                    }
                })
            }),
            (
                "another procedure",
                Box::new(|op| {
                    if let Operation::StartBuild {
                        procedure,
                        interpreter_path,
                        ..
                    } = op
                    {
                        *procedure = Procedure::PythonUvLock;
                        *interpreter_path = "/opt/python/3.13.1/bin/python3".into();
                    }
                }),
            ),
            (
                "lockfile",
                Box::new(|op| {
                    if let Operation::StartBuild { lockfile, .. } = op {
                        lockfile.set_file_name("uv.lock");
                    }
                }),
            ),
            (
                "steps",
                Box::new(|op| {
                    if let Operation::StartBuild {
                        steps, bundle_path, ..
                    } = op
                    {
                        *bundle_path =
                            Some(format!("/var/lib/openseat/bundles/{}/b", SpaceId::new()).into());
                        steps.push(PlanStep {
                            command: vec!["/usr/bin/true".into()],
                            env: Default::default(),
                        });
                    }
                }),
            ),
        ];
        for (name, change) in &bad {
            for phase in [BuildPhase::Fetch, BuildPhase::Compile] {
                let mut op = elixir_build(phase);
                change(&mut op);
                assert!(op.validate(&ctx()).is_err(), "{name}");
            }
        }
        // Only the fetch has a proxy.
        let mut fetch = elixir_build(BuildPhase::Fetch);
        if let Operation::StartBuild { proxy_port, .. } = &mut fetch {
            *proxy_port = 80;
        }
        assert!(fetch.validate(&ctx()).is_err());
    }

    #[test]
    fn the_directories_of_an_elixir_toolchain_are_plain_and_not_the_hubs() {
        let layout = Layout::default();
        let avoid = [layout.data_dir(), layout.run_dir()];
        let check = |start: &ElixirStart| {
            check_elixir_start(start, &start.elixir_dir.join("bin/elixir"), &avoid)
        };
        check(&elixir_start()).unwrap();
        // A distribution's.
        let debian = ElixirStart {
            elixir_dir: "/usr/lib/elixir".into(),
            erlang_dir: "/usr/lib/erlang".into(),
            ..elixir_start()
        };
        check(&debian).unwrap();
        for bad in [
            "opt/x/y",
            "",
            "/opt/x/../y",
            "/opt/x/./y",
            "/opt/x/y/",
            "/opt//x/y",
            "/opt/x\ny",
            "/opt/x\0y",
            "/opt/x/a:b",
            "/",
            "/opt",
            "/var/lib",
            "/var/lib/openseat",
            "/var/lib/openseat/builds",
            "/run/openseat/x",
        ] {
            for which in 0..3 {
                let mut start = elixir_start();
                *[
                    &mut start.elixir_dir,
                    &mut start.erlang_dir,
                    &mut start.mix_home,
                ][which] = bad.into();
                assert!(check(&start).is_err(), "{bad:?} as directory {which}");
            }
        }
    }

    #[test]
    fn a_release_and_a_task_are_mix_names() {
        let start = |release: Option<&str>, assets: Option<&str>| ElixirStart {
            release: release.map(str::to_owned),
            assets: assets.map(str::to_owned),
            ..elixir_start()
        };
        let ok = |start: &ElixirStart| check_elixir_start(start, Path::new(ELIXIR), &[]).is_ok();
        let long = "a".repeat(64);
        for name in ["a", "hello_2", long.as_str()] {
            assert!(ok(&start(Some(name), Some(name))), "{name}");
        }
        assert!(ok(&start(None, Some("assets.deploy"))));
        assert!(!ok(&start(Some("assets.deploy"), None)));
        let longer = "a".repeat(65);
        for name in [
            "",
            "--eval",
            "-e",
            "a b",
            "A",
            "aB",
            "a\n",
            "\na",
            "a\0",
            "1a",
            "_a",
            ".a",
            "a/b",
            "a-b",
            "a+b",
            "a,b",
            "\u{e9}",
            longer.as_str(),
        ] {
            assert!(!ok(&start(Some(name), None)), "release {name:?}");
            assert!(!ok(&start(None, Some(name))), "assets {name:?}");
        }
    }

    #[test]
    fn an_older_helper_is_named_when_an_elixir_build_is_refused() {
        // The helper before this version reads no request of version 10, and
        // answers in its own: the Hub then says this.
        for phase in [BuildPhase::Fetch, BuildPhase::Compile] {
            assert!(elixir_build(phase).version() > VOLUMES_PROTOCOL_VERSION);
        }
        for word in ["openseat-helper", "earlier release", "Elixir", "updates"] {
            assert!(OLDER_HELPER_FOR_ELIXIR.contains(word), "{word}");
        }
    }

    #[test]
    fn a_failed_command_of_an_elixir_compile_is_named_by_the_units_status() {
        for (status, step) in [(91, Some(1)), (95, Some(5)), (96, None), (1, None)] {
            assert_eq!(
                failed_build_step(Some(status), ELIXIR_COMPILE_STEPS),
                step,
                "{status}"
            );
        }
    }
}
