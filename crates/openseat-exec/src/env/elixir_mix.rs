//! An Elixir environment: planning and building (EL3).
//!
//! `elixir_mix` builds the release of a Mix project from `mix.lock` with a
//! toolchain the operator lists. The plan reads the lockfile, the toolchain,
//! the asset tools and the sources, and makes the key. The build has two
//! phases (EL-3, EL-4): `openseat-mix` fetches the packages through the
//! build's proxy, and then Mix compiles with no network. Everything of the
//! project and of its packages runs in the second alone.

use super::elixir_toolchain::{self, ElixirToolchain, PlacedTool};
use super::mix_lock::MixLock;
use super::rust_cargo::{LeftOut, source_digest, walk_source};
use super::two_phase::{self, Kind, Limits, TwoPhase, last_lines, long, mib};
use super::{
    BuildJob, BuildOutcome, BuildStep, CacheScope, ElixirKey, EnvBuilder, KeyInput,
    PROCEDURE_VERSION, environment_key, hex, mix_lock,
};
use crate::backend::{BoxFuture, EnvKind, EnvironmentSpec, Interpreter, LogSink};
use openseat_types::config::ElixirToolName;
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::helper_protocol::{
    BuildPhase, ELIXIR_COMPILE_STEPS, ELIXIR_FETCH_PATH, ElixirStart, failed_build_step,
};
use openseat_types::id::{BuildId, SpaceId};
use openseat_types::plan::{EnvironmentPlan, MIX_LOCKFILE, mix_options_refused};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// What an Elixir environment needs besides the lockfile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ElixirSpec {
    pub toolchain: ElixirToolchain,
    /// The asset tools the build is given a copy of.
    pub tools: Vec<PlacedTool>,
    pub source_digest: String,
    /// The hosts the fetch phase needs, sorted.
    pub hosts: Vec<String>,
    /// The release to build. `None`: the project's only one.
    pub release: Option<String>,
    /// The Mix task that builds the assets. `None`: none is run.
    pub assets: Option<String>,
    /// The version that was asked for, by the project's settings or else by
    /// `.tool-versions`, for the log.
    pub asked: Option<String>,
}

/// What an Elixir build leaves out: what Mix downloads and compiles, which
/// the build makes itself, and the history of the project.
pub const MIX_LEFT_OUT: LeftOut = LeftOut {
    build: "an Elixir build",
    at_root: &["deps", "_build"],
    anywhere: &[".git"],
};

fn unusable(why: String) -> Error {
    Error::new(ErrorCode::RestoreInterpreterUnavailable, why)
}

impl EnvBuilder {
    /// Plans an `elixir_mix` environment: checks the options and the lockfile,
    /// chooses the toolchain, reads the sources and the tools and computes
    /// the key. The environment is private to the space. Of the toolchain,
    /// `elixir --version` runs; nothing of the bundle does.
    ///
    /// The toolchain is probed for every plan: an operator who puts a new
    /// Hex or Erlang in the same place gets a new key, also while the Hub
    /// runs.
    ///
    /// The key covers every file of the project the build copies, and what
    /// is said of the toolchain beneath. **It does not cover** these files
    /// outside the project, which a build can read as well:
    ///
    /// *   the C compiler, the headers and the libraries of the system under
    ///     `/usr`, for packages with C code. Of them the key has the C
    ///     library's version, as for Rust;
    /// *   the files of Elixir and Erlang: their versions stand for them, so
    ///     one patched in its place without a new version is not seen. Where
    ///     Erlang has no `OTP_VERSION` that is so for every version of one
    ///     major version;
    /// *   other archives beneath `mix_home` than Hex, such as `phx_new`,
    ///     which Mix loads too. The operator put them there.
    pub(super) fn plan_elixir(
        &self,
        plan: &EnvironmentPlan,
        bundle_dir: &Path,
        space_id: SpaceId,
    ) -> Result<EnvironmentSpec> {
        let EnvironmentPlan::ElixirMix {
            lockfile: lockfile_name,
            elixir,
            tool_versions,
            release,
            assets,
        } = plan
        else {
            return Err(Error::new(ErrorCode::PlanScriptError, "not an Elixir plan"));
        };
        if lockfile_name != MIX_LOCKFILE {
            return Err(Error::new(
                ErrorCode::PlanLockfileMissing,
                format!(
                    "`{lockfile_name}` is not the lockfile of an Elixir project; it is `{MIX_LOCKFILE}` at the root of the bundle"
                ),
            ));
        }
        if let Some(why) = mix_options_refused(
            elixir.as_deref(),
            tool_versions.as_deref(),
            release.as_deref(),
            assets.as_deref(),
        ) {
            return Err(Error::new(ErrorCode::PlanInvalidProjectFile, why));
        }

        let lockfile = super::lockfile_in_bundle(bundle_dir, MIX_LOCKFILE)?;
        let text = super::read_lockfile(&lockfile)?;
        let lock = mix_lock::read(&text)?;
        let hosts = lock.check(
            &self.settings.hex_repository,
            &self.settings.allowed_hosts,
            &self.settings.proxy_ports,
        )?;

        let listed = elixir_toolchain::choose(
            elixir.as_deref(),
            tool_versions.as_deref(),
            &self.settings.elixir,
        )?;
        let toolchain = elixir_toolchain::probe(listed).map_err(|why| {
            unusable(format!(
                "the Elixir toolchain `{}` cannot be used: {why}. The operator corrects `[[interpreters.elixir]]`; `openseat-hub check` says more",
                listed.version
            ))
        })?;
        let tools = elixir_toolchain::placed(&self.settings.elixir_tools).map_err(|why| {
            unusable(format!(
                "an asset tool of Elixir cannot be used: {why}. The operator corrects `[[elixir.tools]]`; `openseat-hub check` says more"
            ))
        })?;

        refuse_in_place_of_directory(bundle_dir)?;
        let source = source_digest(&walk_source(bundle_dir, &MIX_LEFT_OUT)?);
        // As for Rust, where packages come from is a part of the key when the
        // lockfile takes some from there. Git addresses are in the lockfile.
        let repositories: Vec<String> = (!lock.hex.is_empty())
            .then(|| format!("hex {}", self.settings.hex_repository))
            .into_iter()
            .collect();
        let libc = self.platform.libc.as_ref().map_or_else(
            || "none".to_owned(),
            |l| format!("{} {}", l.name, l.version),
        );
        let placed: Vec<[&str; 3]> = tools
            .iter()
            .map(|t| [t.name.as_str(), &t.version, &t.sha256])
            .collect();
        let key = environment_key(&KeyInput {
            kind: EnvKind::ElixirMix,
            procedure_version: PROCEDURE_VERSION,
            lockfile_sha256: &hex(&Sha256::digest(text.as_bytes())),
            interpreter_version: &listed.version,
            interpreter_path: &listed.path.to_string_lossy(),
            platform: &self.platform,
            backend: &self.settings.backend,
            cache: &CacheScope::none(),
            repositories: &repositories,
            tool_version: &format!("Elixir {}", toolchain.release),
            private_space_id: Some(space_id),
            image: None,
            rust: None,
            elixir: Some(ElixirKey {
                libc: &libc,
                source: &source,
                otp: &toolchain.otp,
                erlang_path: &toolchain.erlang_dir.to_string_lossy(),
                hex: &toolchain.hex,
                rebar: &toolchain.rebar,
                tools: &placed,
                release: release.as_deref().unwrap_or(""),
                assets: assets.as_deref().unwrap_or(""),
            }),
        });
        Ok(EnvironmentSpec {
            key,
            kind: EnvKind::ElixirMix,
            lockfile,
            interpreter: Interpreter {
                version: listed.version.clone(),
                path: listed.path.clone(),
            },
            build_id: BuildId::new(),
            space_id,
            private_space_id: Some(space_id),
            steps: Vec::new(),
            bundle: Some(bundle_dir.to_path_buf()),
            image: None,
            before_replacing: None,
            taking_up: None,
            rust: None,
            prebuilt: None,
            elixir: Some(ElixirSpec {
                toolchain,
                tools,
                source_digest: source,
                hosts,
                release: release.clone(),
                assets: assets.clone(),
                asked: elixir.clone().or_else(|| tool_versions.clone()),
            }),
        })
    }
}

/// Refuses a file or a link at the root of the bundle that has the name of a
/// directory the build makes itself.
fn refuse_in_place_of_directory(bundle: &Path) -> Result<()> {
    for name in MIX_LEFT_OUT.at_root {
        if std::fs::symlink_metadata(bundle.join(name)).is_ok_and(|meta| !meta.is_dir()) {
            return Err(Error::new(
                ErrorCode::PlanInvalidProjectFile,
                format!(
                    "the bundle holds `{name}`, which is not a directory. An Elixir build makes a directory of that name itself: rename the file, or leave it out with `.openseatignore`"
                ),
            ));
        }
    }
    Ok(())
}

/// The error of `openseat-mix` that could not be started because it is not
/// there: it comes with the Hub. `None` for every other program and error.
pub(super) fn not_installed(program: &Path, e: &std::io::Error) -> Option<Error> {
    (e.kind() == std::io::ErrorKind::NotFound
        && program.file_name()? == "openseat-mix"
        && !program.exists())
    .then(|| not_complete(program))
}

fn not_complete(program: &Path) -> Error {
    Error::new(
        ErrorCode::PlanToolUnavailable,
        format!(
            "the installation of the Hub is not complete: its program `{}` is not there. The operator installs the release again",
            program.display()
        ),
    )
}

/// What the messages say of an Elixir build.
pub(super) const ELIXIR: Kind = Kind {
    name: "Elixir",
    keys: "builds.elixir",
    less_memory: "Remove large dependencies",
    less_disk: "Remove large dependencies or files",
    peak_of_each: true,
};

/// The directories of an Elixir build beneath its scratch directory.
struct Scratch {
    root: PathBuf,
    project: PathBuf,
}

impl Scratch {
    fn of(build_dir: &Path) -> Scratch {
        Scratch {
            root: build_dir.to_path_buf(),
            project: build_dir.join("project"),
        }
    }

    fn dir(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    /// What `openseat-mix` reads.
    fn fetch_plan(&self) -> PathBuf {
        self.root.join("fetch.json")
    }
}

/// The text of `fetch.json`: the `FetchPlan` of `openseat-mix`, which is a
/// program apart, so nothing of it is linked here (EL-23).
fn fetch_plan(repository: &str, lock: &MixLock) -> Result<Vec<u8>> {
    #[derive(Serialize)]
    struct Plan<'a> {
        repository: &'a str,
        hex: &'a [mix_lock::HexPackage],
        git: &'a [mix_lock::GitPackage],
    }
    serde_json::to_vec(&Plan {
        repository,
        hex: &lock.hex,
        git: &lock.git,
    })
    .map_err(|e| super::io_error("cannot write what is fetched", &std::io::Error::other(e)))
}

/// The names under which the package `esbuild` or `tailwind` looks for its
/// program in `_build/`, the newest package's name first. None on a machine
/// they have no program for. With `older`, also the name for `tailwind`
/// before 0.5, which has no version in it.
///
/// `esbuild` is at `esbuild-linux-x64` since 0.6. In 0.4 and 0.5 the name was
/// `esbuild-linux-64` (on arm64 it was as now), and before 0.4 `esbuild`.
fn tool_files(tool: &PlacedTool, arch: &str, older: bool) -> Vec<String> {
    let cpu = match arch {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        _ => return Vec::new(),
    };
    match tool.name {
        ElixirToolName::Esbuild => {
            let mut names = vec![format!("esbuild-linux-{cpu}")];
            if cpu == "x64" {
                names.push("esbuild-linux-64".to_owned());
            }
            names.push("esbuild".to_owned());
            names
        }
        ElixirToolName::Tailwind => {
            let mut names = vec![format!("tailwind-linux-{cpu}-{}", tool.version)];
            if older {
                names.push(format!("tailwind-linux-{cpu}"));
            }
            names
        }
    }
}

/// How much of `config/config.exs` is looked at.
const CONFIG_READ: u64 = 1 << 20;

/// The version of the `tailwind` that a package before 0.5 is given: the only
/// one that is listed, or else the only one whose version `config/config.exs`
/// has as a quoted text. That file is a source, so it is in the key.
fn older_tailwind<'a>(tools: &'a [PlacedTool], project: &Path) -> Option<&'a str> {
    use std::io::Read;
    let listed: Vec<&str> = tools
        .iter()
        .filter(|tool| tool.name == ElixirToolName::Tailwind)
        .map(|tool| tool.version.as_str())
        .collect();
    if let [only] = listed.as_slice() {
        return Some(only);
    }
    let mut config = Vec::new();
    std::fs::File::open(project.join("config/config.exs"))
        .ok()?
        .take(CONFIG_READ)
        .read_to_end(&mut config)
        .ok()?;
    let config = String::from_utf8_lossy(&config);
    let mut named = listed
        .into_iter()
        .filter(|version| config.contains(&format!("\"{version}\"")));
    named.next().filter(|_| named.next().is_none())
}

/// Copies the asset tools into `_build/` of the project. Each must still be
/// the file that was planned. Blocking.
fn place_tools(tools: &[PlacedTool], arch: &str, project: &Path) -> Result<()> {
    use std::io::Read;
    use std::os::unix::fs::PermissionsExt;
    let build = project.join("_build");
    let older = older_tailwind(tools, project);
    for tool in tools {
        let names = tool_files(tool, arch, older == Some(tool.version.as_str()));
        let Some((name, others)) = names.split_first() else {
            continue;
        };
        let placed = build.join(name);
        let failed = |e: std::io::Error| {
            unusable(format!(
                "the asset tool {} {} cannot be copied: {e}. The operator corrects `[[elixir.tools]]`",
                tool.name, tool.version
            ))
        };
        std::fs::create_dir_all(&build).map_err(failed)?;
        let mut from = std::fs::File::open(&tool.path).map_err(failed)?;
        let mut to = std::fs::File::create_new(&placed).map_err(failed)?;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0u8; 64 * 1024];
        loop {
            let n = from.read(&mut buffer).map_err(failed)?;
            if n == 0 {
                break;
            }
            hasher.update(&buffer[..n]);
            to.write_all(&buffer[..n]).map_err(failed)?;
        }
        if hex(&hasher.finalize()) != tool.sha256 {
            return Err(unusable(format!(
                "the asset tool {} {} changed after the build was planned; deploy again",
                tool.name, tool.version
            )));
        }
        to.set_permissions(std::fs::Permissions::from_mode(0o755))
            .map_err(failed)?;
        for other in others {
            std::fs::copy(&placed, build.join(other)).map_err(failed)?;
        }
    }
    Ok(())
}

/// Whether an operator's variable may reach an Elixir build: nothing that
/// changes what Mix, Erlang, `git` or a shell read or run, and no proxy
/// but the build's own.
fn extra_env_allowed(name: &str) -> bool {
    const BEGINNINGS: [&str; 8] = [
        "ERL_", "ELIXIR_", "MIX_", "HEX_", "REBAR_", "GIT_", "LD_", "XDG_",
    ];
    !(BEGINNINGS.iter().any(|b| name.starts_with(b))
        || matches!(name, "ENV" | "BASH_ENV" | "ESCRIPT_NAME")
        || name.to_ascii_lowercase().ends_with("_proxy"))
}

fn text_of(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// The variables of a phase; `proxy_port` is the fetch's.
fn elixir_env(
    elixir: &ElixirSpec,
    dirs: &Scratch,
    proxy_port: Option<u16>,
    settings: &super::BuildSettings,
) -> BTreeMap<String, String> {
    let mut env = super::base_env(settings, &dirs.root, proxy_port.unwrap_or(0));
    env.retain(|name, _| {
        extra_env_allowed(name) || (proxy_port.is_some() && !settings.extra_env.contains_key(name))
    });
    let mut set = |name: &str, value: String| {
        env.insert(name.to_owned(), value);
    };
    if let Some(port) = proxy_port {
        // Set again: the operator's of the same name went with the others.
        let proxy = format!("http://127.0.0.1:{port}");
        for name in [
            "HTTPS_PROXY",
            "https_proxy",
            "HTTP_PROXY",
            "http_proxy",
            "ALL_PROXY",
            "all_proxy",
        ] {
            set(name, proxy.clone());
        }
        set("NO_PROXY", String::new());
        set("no_proxy", String::new());
        // Neither Elixir nor Erlang is needed, and neither is found.
        set("PATH", ELIXIR_FETCH_PATH.to_owned());
        return env;
    }
    let toolchain = &elixir.toolchain;
    set(
        "PATH",
        format!(
            "{}:{}:/usr/bin:/bin",
            toolchain.elixir_dir.join("bin").display(),
            toolchain.erlang_dir.join("bin").display()
        ),
    );
    set("MIX_ENV", "prod".to_owned());
    set("MIX_HOME", text_of(&toolchain.mix_home));
    set("HEX_HOME", text_of(&dirs.dir("hex")));
    set("HEX_OFFLINE", "1".to_owned());
    env
}

fn job_of(
    spec: &EnvironmentSpec,
    elixir: &ElixirSpec,
    build_dir: &Path,
    proxy_port: Option<u16>,
    settings: &super::BuildSettings,
    log: &Path,
    steps: Vec<BuildStep>,
) -> BuildJob {
    let dirs = Scratch::of(build_dir);
    let toolchain = &elixir.toolchain;
    BuildJob {
        build_id: spec.build_id,
        kind: EnvKind::ElixirMix,
        environment_key: spec.key.clone(),
        interpreter: toolchain.elixir.clone(),
        proxy_port: proxy_port.unwrap_or(0),
        steps,
        env: elixir_env(elixir, &dirs, proxy_port, settings),
        workdir: dirs.project,
        log: log.to_path_buf(),
        timeout: settings.elixir_limits.timeout,
        extra: Vec::new(),
        bundle: None,
        disk_limit: None,
        watch: None,
        cache: None,
        rust: None,
        elixir: Some(ElixirStart {
            phase: if proxy_port.is_some() {
                BuildPhase::Fetch
            } else {
                BuildPhase::Compile
            },
            elixir_dir: toolchain.elixir_dir.clone(),
            erlang_dir: toolchain.erlang_dir.clone(),
            mix_home: toolchain.mix_home.clone(),
            release: elixir.release.clone(),
            assets: elixir.assets.clone(),
        }),
    }
}

/// The fetch phase: `openseat-mix fetch`, through the build's proxy. It runs
/// no code of the project or of a package, and starts neither `mix`,
/// `elixir` nor `erl` (G-2).
pub fn fetch_job(
    spec: &EnvironmentSpec,
    build_dir: &Path,
    proxy_port: u16,
    settings: &super::BuildSettings,
    log: &Path,
) -> Option<BuildJob> {
    let elixir = spec.elixir.as_ref()?;
    let dirs = Scratch::of(build_dir);
    let steps = vec![BuildStep {
        program: settings.mix_program.clone(),
        args: vec![
            "fetch".to_owned(),
            text_of(&dirs.fetch_plan()),
            text_of(&dirs.project),
        ],
    }];
    let port = Some(proxy_port);
    Some(job_of(spec, elixir, build_dir, port, settings, log, steps))
}

/// The compile phase: Mix, and `openseat-mix finish` last, with no proxy
/// variable. A build without assets has one command less.
pub fn compile_job(
    spec: &EnvironmentSpec,
    build_dir: &Path,
    env_dir: &Path,
    settings: &super::BuildSettings,
    log: &Path,
) -> Option<BuildJob> {
    let elixir = spec.elixir.as_ref()?;
    let mix = |args: &[&str]| BuildStep {
        program: elixir.toolchain.elixir.clone(),
        args: ["-S", "mix"]
            .iter()
            .chain(args)
            .map(|arg| (*arg).to_owned())
            .collect(),
    };
    let environment = text_of(env_dir);
    let mut steps = vec![mix(&["deps.compile"]), mix(&["compile", "--no-deps-check"])];
    if let Some(task) = &elixir.assets {
        steps.push(mix(&["do", "deps.loadpaths", "--no-deps-check", "+", task]));
    }
    let mut release = vec!["release"];
    release.extend(elixir.release.as_deref());
    release.extend(["--no-deps-check", "--path", &environment]);
    steps.push(mix(&release));
    steps.push(BuildStep {
        program: settings.mix_program.clone(),
        args: vec!["finish".to_owned(), environment.clone()],
    });
    Some(job_of(spec, elixir, build_dir, None, settings, log, steps))
}

/// A command of an Elixir build.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    Fetch,
    Deps,
    Compile,
    Assets,
    Release,
    Finish,
}

impl Step {
    /// The step with this number: 0 is the fetch, and the others are
    /// numbered as `BuildPhase::Compile` numbers them, where the assets keep
    /// their number when there are none.
    fn numbered(number: usize) -> Option<Step> {
        [
            Step::Fetch,
            Step::Deps,
            Step::Compile,
            Step::Assets,
            Step::Release,
            Step::Finish,
        ]
        .get(number)
        .copied()
    }

    /// The step at this place of the commands that ran, the fetch first.
    fn at(place: usize, assets: bool) -> Option<Step> {
        Step::numbered(if assets || place < 3 {
            place
        } else {
            place + 1
        })
    }

    /// The place of this step among the commands that ran: what [`Step::at`]
    /// takes. `None` for the assets of a build without any.
    fn place(self, assets: bool) -> Option<usize> {
        (0..=ELIXIR_COMPILE_STEPS).find(|place| Step::at(*place, assets) == Some(self))
    }
}

/// The end of a build unit, `outcome`, with the place of the command that
/// failed. The compile unit's status names the command (`BuildPhase::Compile`).
/// Any other status is of none of them: the unit could not be made, or was
/// ended from outside or by the project's code. Its place is one after the
/// last command.
pub(crate) fn command_of_unit(outcome: BuildOutcome, job: &BuildJob) -> BuildOutcome {
    match (outcome, &job.elixir) {
        (BuildOutcome::Failed { code, .. }, Some(start)) if start.phase == BuildPhase::Compile => {
            let place = failed_build_step(code, ELIXIR_COMPILE_STEPS)
                .and_then(Step::numbered)
                .and_then(|step| step.place(start.assets.is_some()))
                .unwrap_or(job.steps.len() + 1);
            BuildOutcome::Failed { step: place, code }
        }
        (outcome, _) => outcome,
    }
}

/// The codes `openseat-mix` ends with. Nothing else that it, or a line that
/// looks like one of its own, may say becomes an error code.
const CODES: [ErrorCode; 6] = [
    ErrorCode::RestorePackageBuildFailed,
    ErrorCode::RestoreUnsupportedSource,
    ErrorCode::RestoreRepositoryDenied,
    ErrorCode::RestoreRepositoryUnreachable,
    ErrorCode::RestoreDiskLimit,
    ErrorCode::RestoreDiskLow,
];

/// How much of a message of `openseat-mix` is shown, in bytes.
const MESSAGE_SHOWN: usize = 2048;

/// How much of the log's end is looked through for what went wrong.
const TAIL: u64 = 16 * 1024;

/// What the last command wrote: the log's end after the line that shows it.
/// Without such a line, the whole end.
fn last_command(tail: &str) -> &str {
    ["\n$ elixir -S mix ", "\n$ openseat-mix "]
        .iter()
        .filter_map(|shown| tail.rfind(shown))
        .max()
        .and_then(|at| tail[at + 1..].split_once('\n'))
        .map_or(tail, |(_, rest)| rest)
}

/// [`last_command`] for the log of a unit, in which the helper's watch ends
/// the output of each command with a line of its own.
fn last_command_of_unit(tail: &str) -> &str {
    let of_watch = |line: &str| line.starts_with(two_phase::PEAK_LINE);
    let text = tail.trim_end();
    let (before, last) = text.rsplit_once('\n').unwrap_or(("", text));
    // Without its line at the end, the watch of this command was killed.
    let text = if of_watch(last) { before } else { text };
    let mut begins = 0;
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        at += line.len();
        if of_watch(line) {
            begins = at;
        }
    }
    &text[begins..]
}

/// The error of a compile unit whose end names none of its commands.
fn unit_failure(code: Option<i32>, tail: &str) -> Error {
    let how = code.map_or_else(
        || "by a signal".to_owned(),
        |code| format!("with the status {code}"),
    );
    Error::new(
        ErrorCode::RestorePackageBuildFailed,
        format!(
            "the compile of the Elixir build ended before its commands were done, {how}. If the log shows no error of the project, the operator looks at the log of `openseat-helper`. The end of the build log:\n{}",
            last_lines(tail)
        ),
    )
}

/// The error in the last line of `openseat-mix` in the log.
fn mix_program_error(tail: &str) -> Option<Error> {
    tail.lines().rev().find_map(|line| {
        let (code, message) = line.strip_prefix("openseat-mix: ")?.split_once(": ")?;
        let code = CODES.into_iter().find(|known| known.as_str() == code)?;
        let shown = &message[..message.floor_char_boundary(MESSAGE_SHOWN)];
        let cut = if shown.len() < message.len() {
            "..."
        } else {
            ""
        };
        Some(Error::new(code, format!("{shown}{cut}")))
    })
}

/// What follows `before` in the text, up to a character that no name or
/// version has.
fn word_after<'a>(text: &'a str, before: &str) -> Option<&'a str> {
    let rest = &text[text.rfind(before)? + before.len()..];
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-' | '+')))
        .unwrap_or(rest.len());
    let word = rest[..end].trim_end_matches('.');
    (!word.is_empty() && word.len() <= 200).then_some(word)
}

/// The program that a line of a shell, of `make` or of the package
/// `elixir_make` says is not there. A compiler that does not find a file of
/// the project is there itself, and is not named.
fn missing_program(tail: &str) -> Option<&str> {
    let is_shell = |word: &str| {
        let name = word.rsplit('/').next().unwrap_or("");
        matches!(name, "sh" | "bash" | "dash" | "ash" | "zsh")
    };
    let is_make = |word: &str| {
        let name = word.split('[').next().unwrap_or("");
        matches!(name, "make" | "gmake") && !word.contains(' ')
    };
    let is_program = |word: &str| {
        !word.is_empty()
            && word.len() <= 64
            && !word.eq_ignore_ascii_case("makefile")
            && word
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'_'))
    };
    tail.lines().find_map(|line| {
        let line = line.trim();
        let named = if let Some(rest) = line.strip_suffix(": command not found") {
            match rest.rsplit_once(": ") {
                Some((before, name)) => is_shell(before.split(':').next()?).then_some(name),
                None => Some(rest),
            }
        } else if let Some(rest) = line.strip_suffix(": not found") {
            let (before, name) = rest.rsplit_once(": ")?;
            is_shell(before.split(':').next()?).then_some(name)
        } else if let Some(rest) = line.strip_suffix(": No such file or directory") {
            let (before, name) = rest.split_once(": ")?;
            is_make(before).then_some(name)
        } else {
            let (before, _) = line.split_once("\" not found in the path")?;
            before.rsplit_once('"').map(|(_, name)| name)
        };
        named.filter(|name| is_program(name))
    })
}

/// What a publisher or an operator can change, where Mix's own words do not
/// say it: a sentence or two before them.
fn advice(step: Step, elixir: &ElixirSpec, tail: &str) -> Option<String> {
    let lists = |name: ElixirToolName| -> Vec<&str> {
        let of_name = elixir.tools.iter().filter(|tool| tool.name == name);
        of_name.map(|tool| tool.version.as_str()).collect()
    };
    let package = word_after(tail, "could not compile dependency :");
    let of_package = package.map_or_else(String::new, |name| format!(" of the package `{name}`"));

    // Not the name alone, which Mix writes whenever the package is compiled;
    // and `elixir_make`, which compiles from source instead, says that it is
    // downloading as well.
    if tail.contains("Error while downloading precompiled NIF")
        || tail.contains(":rustler_precompiled, :force_build")
    {
        let which = package.map_or_else(|| "a package".to_owned(), |name| format!("`{name}`"));
        return Some(format!(
            "{which} uses `rustler_precompiled`, which downloads compiled code during the compile. Such packages are not supported: use a package without it"
        ));
    }
    let tailwind = "github.com/tailwindlabs/tailwindcss/releases/download/v";
    if let Some(version) = word_after(tail, tailwind) {
        return Some(if lists(ElixirToolName::Tailwind).contains(&version) {
            format!(
                "`tailwind` {version} is on the server beside others, and the package `tailwind` of this project, which is older than 0.5, does not say which one it wants. Write the version in `config/config.exs` as `version: \"{version}\"`, or update the package to 0.5 or newer"
            )
        } else {
            format!(
                "the project wants `tailwind` {version}, which the server does not have, and a build downloads no program. The operator installs it and lists it in `[[elixir.tools]]`"
            )
        });
    }
    if let Some(version) = word_after(tail, "registry.npmjs.org/@esbuild/")
        .and_then(|platform| word_after(tail, &format!("@esbuild/{platform}/")))
        .or_else(|| word_after(tail, "registry.npmjs.org/esbuild/"))
    {
        return Some(format!(
            "the project wants `esbuild` {version}, and the server has none; a build downloads no program. The operator installs it and lists it in `[[elixir.tools]]`"
        ));
    }
    if let Some(program) = missing_program(tail) {
        let compiles = ["cc", "gcc", "g++", "c++", "clang", "clang++", "make"].contains(&program);
        return Some(if compiles {
            format!(
                "C code{of_package} could not be compiled: the server has no `{program}`. The operator installs a C compiler and `make`"
            )
        } else {
            format!(
                "the server has no program `{program}`, which the build{of_package} started. The operator installs it"
            )
        });
    }
    if tail.contains("there are multiple releases") {
        return Some(
            "the project has several releases. Name the one to build with `[runtime] release` in `openseat.toml`".to_owned(),
        );
    }
    if tail.contains("Unknown release :") {
        return Some(format!(
            "the project has no release `{}`. Correct `[runtime] release` in `openseat.toml`",
            elixir.release.as_deref().unwrap_or("")
        ));
    }
    if tail.contains("Umbrella projects require releases") {
        return Some(
            "an umbrella project names its release itself: list one with its applications under `releases:` in the `mix.exs` at the root".to_owned(),
        );
    }
    if let (Step::Assets, Some(task)) = (step, &elixir.assets)
        && tail.contains(&format!("The task \"{task}\" could not be found"))
    {
        return Some(format!(
            "the project has no Mix task `{task}`. Correct `[runtime] assets` in `openseat.toml`"
        ));
    }
    if let (Step::Release, Some(app)) = (step, word_after(tail, "Could not find application :")) {
        return Some(format!(
            "the application `{app}` is not there. If it is a dependency, `mix.lock` does not have it: run `mix deps.get`, commit the new `mix.lock` and deploy again"
        ));
    }
    None
}

/// The error of a command that failed.
pub(crate) fn elixir_failure(
    step: Step,
    code: Option<i32>,
    elixir: &ElixirSpec,
    tail: &str,
    proxy: &super::ProxyReport,
) -> Error {
    let (what, says) = match step {
        Step::Fetch => {
            let mut error = two_phase::denied(proxy)
                .or_else(|| mix_program_error(tail))
                .unwrap_or_else(|| super::classify_failure(0, code, tail, proxy));
            if error.code == ErrorCode::RestorePackageBuildFailed {
                error.message = format!("the fetch of the Elixir build failed. {}", error.message);
            }
            return error;
        }
        Step::Finish => {
            return mix_program_error(tail).unwrap_or_else(|| {
                Error::new(
                    ErrorCode::RestorePackageBuildFailed,
                    format!(
                        "the end of the Elixir build failed. The end of the build log:\n{}",
                        last_lines(tail)
                    ),
                )
            });
        }
        Step::Deps => ("mix deps.compile", "Mix's message"),
        Step::Compile => ("mix compile", "Mix's message"),
        Step::Assets => (elixir.assets.as_deref().unwrap_or(""), "Its message"),
        Step::Release => ("mix release", "Mix's message"),
    };
    let advice = advice(step, elixir, tail).unwrap_or_else(|| {
        "After the fetch a build must download nothing, and a `systemd` backend closes the network to it"
            .to_owned()
    });
    Error::new(
        ErrorCode::RestorePackageBuildFailed,
        format!(
            "`{what}` of the Elixir build failed: {advice}. {says}:\n{}",
            last_lines(tail)
        ),
    )
}

/// The major version of Erlang that a project asks for: of the version of
/// Elixir (`1.18.2-otp-27`), or else of the line `erlang` of its
/// `.tool-versions`. Returned with the text it is from.
fn erlang_asked(asked: Option<&str>, project: &Path) -> Option<String> {
    if let Some((_, otp)) = asked.and_then(|asked| asked.split_once("-otp-")) {
        return Some(otp.to_owned());
    }
    let file = project.join(".tool-versions");
    let meta = std::fs::symlink_metadata(&file).ok()?;
    if !meta.is_file() || meta.len() > 64 * 1024 {
        return None;
    }
    let text = std::fs::read_to_string(file).ok()?;
    text.lines().find_map(|line| {
        let mut words = line.split_whitespace();
        (words.next() == Some("erlang"))
            .then(|| words.next().map(str::to_owned))
            .flatten()
    })
}

/// Builds an Elixir environment on a runner: the copy, the asset tools, the
/// fetch with the build's proxy, and Mix with no network, whose release is
/// the environment.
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
    let missing = |what: &str| {
        Error::new(
            ErrorCode::PlanScriptError,
            format!("an Elixir environment was planned without its {what}"),
        )
    };
    let elixir = spec.elixir.as_ref().ok_or_else(|| missing("Elixir part"))?;
    let bundle = spec.bundle.as_deref().ok_or_else(|| missing("bundle"))?;
    let settings = &builder.settings;
    // A unit without it is not started, and systemd says no more than that.
    // The helper takes the one beside itself, from the same package.
    if runner.sandboxed() && !settings.mix_program.exists() {
        return Err(not_complete(&settings.mix_program));
    }

    // The lockfile is read and checked again for what is built.
    let lock = mix_lock::read(&super::read_lockfile(&spec.lockfile)?)?;
    let hosts = lock.check(
        &settings.hex_repository,
        &settings.allowed_hosts,
        &settings.proxy_ports,
    )?;
    let packages = lock.hex.len() + lock.git.len();

    let dirs = Scratch::of(build_dir);
    let phases = TwoPhase {
        kind: &ELIXIR,
        settings,
        spec,
        env_dir,
        build_dir,
        log_path,
        log_from: 0,
        sink,
        lease,
    };
    let made = ["home", "tmp", "hex"].map(|name| dirs.dir(name));
    phases
        .prepare(&[&dirs.project, &made[0], &made[1], &made[2]])
        .await?;
    let toolchain = &elixir.toolchain;
    phases.log(&format!(
        "restore  elixir_mix: Elixir {}, Erlang {} (asked: {})",
        toolchain.release,
        toolchain.otp,
        elixir.asked.as_deref().unwrap_or("newest")
    ))?;
    phases
        .copy(bundle, MIX_LEFT_OUT, &dirs.project, &elixir.source_digest)
        .await?;

    let (tools, arch) = (elixir.tools.clone(), builder.platform.arch.clone());
    let (project, asked) = (dirs.project.clone(), elixir.asked.clone());
    let plan = fetch_plan(&settings.hex_repository, &lock)?;
    let plan_file = dirs.fetch_plan();
    let erlang = long(lease, move || {
        std::fs::write(plan_file, plan)
            .map_err(|e| super::io_error("cannot write what is fetched", &e))?;
        place_tools(&tools, &arch, &project)?;
        Ok::<_, Error>(erlang_asked(asked.as_deref(), &project))
    })
    .await??;
    // Its Erlang part chooses nothing (EL-21).
    let major = |version: &str| version.split('.').next().unwrap_or("").to_owned();
    if let Some(asked) = erlang.filter(|asked| major(asked) != major(&toolchain.otp)) {
        let shown: String = asked
            .chars()
            .take(40)
            .flat_map(char::escape_debug)
            .collect();
        phases.log(&format!(
            "restore  warning: `.tool-versions` names Erlang {shown}, and the project is built with {}",
            toolchain.otp
        ))?;
    }

    phases.check_proxy_ports()?;
    // The proxy is for the fetch alone; with nothing to fetch there is none.
    let proxy = if packages > 0 {
        Some(phases.start_proxy(runner).await?)
    } else {
        None
    };
    let fetch = proxy
        .as_ref()
        .and_then(|proxy| fetch_job(spec, build_dir, proxy.port(), settings, log_path));
    let compile = compile_job(spec, build_dir, env_dir, settings, log_path)
        .ok_or_else(built_in_two_phases)?;
    let fetched = |started: Instant| {
        let line = if packages == 0 {
            format!("fetch    none: `{MIX_LOCKFILE}` names no package")
        } else {
            format!(
                "fetch    {packages} package{} from {}, {} s",
                if packages == 1 { "" } else { "s" },
                hosts.join(", "),
                started.elapsed().as_secs()
            )
        };
        Box::pin(async move { Ok(line) }) as BoxFuture<'_, Result<String>>
    };
    let limits = &settings.elixir_limits;
    let ended = phases
        .run(runner, proxy, fetch, compile, limits.disk, fetched)
        .await?;
    match &ended.outcome {
        BuildOutcome::Succeeded => {}
        stopped @ (BuildOutcome::TimedOut
        | BuildOutcome::OutOfMemory { .. }
        | BuildOutcome::DiskLimit { .. }
        | BuildOutcome::DiskLow { .. }) => {
            return Err(ELIXIR.stopped(
                stopped,
                Limits {
                    timeout: limits.timeout,
                    memory: limits.memory,
                    disk: limits.disk,
                },
            ));
        }
        BuildOutcome::Failed { step, code } => {
            let tail = ended.tail(log_path, TAIL);
            let tail = if runner.sandboxed() {
                last_command_of_unit(&tail)
            } else {
                last_command(&tail)
            };
            return Err(match Step::at(*step, elixir.assets.is_some()) {
                Some(step) => elixir_failure(step, *code, elixir, tail, &ended.report),
                None => unit_failure(*code, tail),
            });
        }
    }

    let compiled = phases.compiled(runner, &ended, None).await?;
    phases.say(&format!("compile  done in {}", compiled.took))?;
    let release = env_dir.to_path_buf();
    let size = long(lease, move || super::measure_tree(&release)).await?;
    phases.say(&format!("release  {} MiB, with Erlang", mib(size)))?;
    phases.finish(&builder.platform)
}

/// What the ways of building that are not [`build`]'s say of an Elixir
/// environment. None is asked for one: a backend that does not build it
/// refuses it at plan.
pub(crate) fn built_in_two_phases() -> Error {
    Error::new(
        ErrorCode::PlanToolUnavailable,
        "an Elixir environment is built in two phases, on a `systemd` or `process` backend alone",
    )
}

/// Elixir is not built on a backend that builds in an image (EL-20). Said at
/// plan, so nothing is made first.
pub fn elixir_refused(kind: &str) -> Error {
    Error::new(
        ErrorCode::PlanToolUnavailable,
        format!(
            "Elixir content is not built on a `{kind}` backend in this release. Deploy it on a \
             `systemd` or `process` backend"
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::elixir_toolchain::tests::fake_toolchain;
    use crate::env::{BuildRunner, BuildSettings, Libc, Platform};
    use openseat_types::config::ElixirTool;
    use openseat_types::paths::Layout;

    const SPACE: &str = "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a70";
    const SUM: &str = "2222222222222222222222222222222222222222222222222222222222222222";

    fn space() -> SpaceId {
        SPACE.parse().unwrap()
    }

    fn lock(git: bool) -> String {
        let mut text = format!(
            "%{{\n  \"jason\": {{:hex, :jason, \"1.4.4\", \"{SUM}\", [:mix], [], \"hexpm\", \"{SUM}\"}},\n"
        );
        if git {
            text.push_str(&format!(
                "  \"icons\": {{:git, \"https://git.example/icons.git\", \"{}\", []}},\n",
                "a".repeat(40)
            ));
        }
        text + "}\n"
    }

    fn put(root: &Path, path: &str, text: &str) {
        let file = root.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    }

    fn bundle(dir: &Path) -> PathBuf {
        let root = dir.join("bundle");
        put(&root, "mix.exs", "defmodule A.MixProject do\nend\n");
        put(&root, "mix.lock", &lock(false));
        put(&root, "lib/a.ex", "defmodule A do\nend\n");
        root
    }

    fn plan() -> EnvironmentPlan {
        EnvironmentPlan::ElixirMix {
            lockfile: "mix.lock".into(),
            elixir: None,
            tool_versions: None,
            release: None,
            assets: None,
        }
    }

    /// The plan with one of its options set.
    fn with(option: &str, value: &str) -> EnvironmentPlan {
        let mut plan = plan();
        let EnvironmentPlan::ElixirMix {
            lockfile,
            elixir,
            tool_versions,
            release,
            assets,
        } = &mut plan
        else {
            unreachable!()
        };
        match option {
            "lockfile" => *lockfile = value.into(),
            "elixir" => *elixir = Some(value.into()),
            "tool_versions" => *tool_versions = Some(value.into()),
            "release" => *release = Some(value.into()),
            "assets" => *assets = Some(value.into()),
            other => panic!("{other}"),
        }
        plan
    }

    /// The settings of a server with Elixir 1.17.3 and 1.18.4, beneath
    /// `dir`, and one tailwind.
    fn settings(dir: &Path) -> BuildSettings {
        let listed = |release: &str| fake_toolchain(&dir.join(release), release, "27");
        put(dir, "tools/tailwind", "tailwind");
        BuildSettings {
            elixir: vec![listed("1.17.3"), listed("1.18.4")],
            elixir_tools: vec![ElixirTool {
                name: ElixirToolName::Tailwind,
                version: "4.3.3".into(),
                path: dir.join("tools/tailwind"),
            }],
            allowed_hosts: vec!["repo.hex.pm".into()],
            ..BuildSettings::default()
        }
    }

    fn builder_on(dir: &Path, settings: BuildSettings, arch: &str, libc: &str) -> EnvBuilder {
        EnvBuilder::with_platform(
            Layout::new(dir.join("data"), dir.join("run")),
            settings,
            Platform {
                os: "ubuntu".into(),
                os_version: "24.04".into(),
                arch: arch.into(),
                libc: Some(Libc {
                    name: "glibc".into(),
                    version: libc.into(),
                }),
            },
        )
    }

    fn builder(dir: &Path, settings: BuildSettings) -> EnvBuilder {
        builder_on(dir, settings, "x86_64", "2.39")
    }

    #[test]
    fn an_elixir_environment_is_planned_from_the_bundle() {
        let tmp = tempfile::tempdir().unwrap();
        let root = bundle(tmp.path());
        put(&root, "mix.lock", &lock(true));
        let mut settings = settings(tmp.path());
        settings.allowed_hosts.push("git.example".into());
        let b = builder(tmp.path(), settings);
        let mut full = with("tool_versions", "1.18.2-otp-27");
        if let EnvironmentPlan::ElixirMix {
            release, assets, ..
        } = &mut full
        {
            *release = Some("a".into());
            *assets = Some("assets.deploy".into());
        }
        let spec = b.plan(&full, &root, space()).unwrap();
        assert_eq!(spec.kind, EnvKind::ElixirMix);
        assert_eq!(spec.private_space_id, Some(space()));
        assert_eq!(spec.bundle.as_deref(), Some(root.as_path()));
        assert_eq!(spec.lockfile, root.join("mix.lock"));
        assert_eq!(spec.interpreter.version, "1.18.4");
        assert_eq!(
            spec.interpreter.path,
            tmp.path().join("1.18.4/elixir/bin/elixir")
        );
        assert!(spec.rust.is_none() && spec.prebuilt.is_none() && spec.steps.is_empty());
        let elixir = spec.elixir.unwrap();
        assert_eq!(elixir.toolchain.release, "1.18.4");
        assert_eq!(elixir.toolchain.otp, "27.3.4.21");
        assert_eq!(elixir.tools.len(), 1);
        assert_eq!(elixir.hosts, ["git.example", "repo.hex.pm"]);
        assert_eq!(elixir.release.as_deref(), Some("a"));
        assert_eq!(elixir.assets.as_deref(), Some("assets.deploy"));
        assert_eq!(elixir.asked.as_deref(), Some("1.18.2-otp-27"));
        // The project's own setting wins over the file.
        let mut both = full;
        if let EnvironmentPlan::ElixirMix { elixir, .. } = &mut both {
            *elixir = Some("1.17".into());
        }
        let elixir = b.plan(&both, &root, space()).unwrap().elixir.unwrap();
        assert_eq!(elixir.toolchain.release, "1.17.3");
        assert_eq!(elixir.asked.as_deref(), Some("1.17"));
        // Neither: the newest.
        let elixir = b.plan(&plan(), &root, space()).unwrap().elixir.unwrap();
        assert_eq!(elixir.toolchain.release, "1.18.4");
        assert_eq!(elixir.asked, None);
    }

    #[test]
    fn the_key_covers_sources_tools_and_versions() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let root = bundle(dir);
        let base = settings(dir);
        let key_of = |settings: &BuildSettings, plan: &EnvironmentPlan| {
            builder(dir, settings.clone())
                .plan(plan, &root, space())
                .unwrap()
                .key
        };
        let key = || key_of(&base, &plan());
        let first = key();
        assert_eq!(key(), first);

        // What a build does not copy.
        for path in [
            "openseat.toml",
            "deps/x/mix.exs",
            "_build/x",
            ".git/config",
            "apps/a/.git/config",
        ] {
            put(&root, path, "x");
            assert_eq!(key(), first, "{path}");
        }
        // Which version was asked for is not the version that builds.
        assert_eq!(key_of(&base, &with("elixir", "1.18.4")), first);
        assert_eq!(key_of(&base, &with("tool_versions", "1.18.2")), first);

        let mut seen = std::collections::HashSet::from([first]);
        let mut new = |what: &str, key: String| assert!(seen.insert(key), "{what}");
        for (path, text) in [
            ("lib/a.ex", "defmodule A do\nenD\n"),
            ("mix.lock", "%{\n}\n"),
            // Below the root the names are the project's own.
            ("apps/a/deps/x", "x"),
            ("apps/a/_build/x", "x"),
        ] {
            put(&root, path, text);
            new(path, key());
        }

        // The toolchain, each part changed where it is installed.
        let installed = dir.join("1.18.4");
        put(&installed, "erlang/releases/27/OTP_VERSION", "27.3.5\n");
        new("Erlang", key());
        std::fs::rename(
            installed.join("mix/archives/hex-2.8.0/hex-2.8.0"),
            installed.join("mix/archives/hex-2.8.0/hex-2.8.1"),
        )
        .unwrap();
        std::fs::rename(
            installed.join("mix/archives/hex-2.8.0"),
            installed.join("mix/archives/hex-2.8.1"),
        )
        .unwrap();
        new("Hex", key());
        put(&installed, "mix/elixir/1-18-otp-27/rebar3", "another");
        new("Rebar", key());
        new("Elixir", key_of(&base, &with("elixir", "1.17.3")));

        // The asset tools.
        put(dir, "tools/tailwind", "tailwinD");
        new("a tool's file", key());
        let tool = |change: fn(&mut ElixirTool)| {
            let mut settings = base.clone();
            change(&mut settings.elixir_tools[0]);
            key_of(&settings, &plan())
        };
        new("a tool's version", tool(|t| t.version = "4.3.4".into()));
        new("a tool's name", tool(|t| t.name = ElixirToolName::Esbuild));
        let mut none = base.clone();
        none.elixir_tools.clear();
        new("no tool", key_of(&none, &plan()));

        // The settings, which cannot stand for each other.
        new("release", key_of(&base, &with("release", "a")));
        new("assets", key_of(&base, &with("assets", "a")));

        // The space, the platform and the backend.
        let b = builder(dir, base.clone());
        let other = b.plan(&plan(), &root, SpaceId::new()).unwrap();
        new("the space", other.key);
        for (arch, libc) in [("aarch64", "2.39"), ("x86_64", "2.40")] {
            let b = builder_on(dir, base.clone(), arch, libc);
            new(arch, b.plan(&plan(), &root, space()).unwrap().key);
        }
        let mut systemd = base.clone();
        systemd.backend = "systemd".into();
        new("the backend", key_of(&systemd, &plan()));
    }

    #[test]
    fn a_name_that_reads_as_an_option_is_refused_at_plan() {
        let tmp = tempfile::tempdir().unwrap();
        let root = bundle(tmp.path());
        let b = builder(tmp.path(), settings(tmp.path()));
        for what in ["release", "assets"] {
            for bad in ["--eval", "a b", "A", "a\nb", "a\n", ""] {
                let e = b.plan(&with(what, bad), &root, space()).unwrap_err();
                assert_eq!(e.code, ErrorCode::PlanInvalidProjectFile, "{what} {bad:?}");
                assert!(e.message.contains(&format!("`{what}`")), "{e}");
            }
            b.plan(&with(what, "a_1"), &root, space()).unwrap();
        }
    }

    /// Also of a plan that no definition of this process made.
    #[test]
    fn a_version_that_is_none_is_refused_at_plan() {
        let tmp = tempfile::tempdir().unwrap();
        let root = bundle(tmp.path());
        let b = builder(tmp.path(), settings(tmp.path()));
        let long = "1".repeat(65);
        for (option, named) in [
            ("elixir", "`elixir`"),
            ("tool_versions", "`.tool-versions`"),
        ] {
            for bad in ["", "1.18`", "1.18\n", &long] {
                let e = b.plan(&with(option, bad), &root, space()).unwrap_err();
                assert_eq!(e.code, ErrorCode::PlanInvalidProjectFile, "{bad:?}: {e}");
                assert!(e.message.contains(named), "{e}");
            }
        }
    }

    /// A build reaches port 443 only, so an address with another port could
    /// not be fetched from. It is said before the build.
    #[test]
    fn a_hex_repository_on_another_port_is_refused_at_plan() {
        let tmp = tempfile::tempdir().unwrap();
        let root = bundle(tmp.path());
        let mut settings = settings(tmp.path());
        settings.allowed_hosts = vec!["hex.example.test".into(), "git.example".into()];
        let planned = |settings: &BuildSettings| {
            builder(tmp.path(), settings.clone()).plan(&plan(), &root, space())
        };
        settings.hex_repository = "https://hex.example.test:8443/hex".into();
        let e = planned(&settings).unwrap_err();
        assert_eq!(e.code, ErrorCode::RestoreRepositoryDenied, "{e}");
        for part in [
            "`repositories.hex` is `https://hex.example.test:8443/hex`",
            "a build reaches port 443 only",
            "reverse proxy",
        ] {
            assert!(e.message.contains(part), "{part}: {e}");
        }
        assert!(!e.message.contains("vendor"), "{e}");
        // Where the build's proxy serves the port, as in the tests of builds.
        let mut served = settings.clone();
        served.proxy_ports = vec![8443];
        planned(&served).unwrap();
        settings.hex_repository = "https://hex.example.test:443/hex".into();
        planned(&settings).unwrap();
        // Nothing comes from Hex: its address does not matter.
        settings.hex_repository = "https://hex.example.test:8443/hex".into();
        let text = lock(true);
        let only_git: Vec<&str> = text.lines().filter(|l| !l.contains(":hex")).collect();
        put(&root, "mix.lock", &only_git.join("\n"));
        planned(&settings).unwrap();
    }

    #[test]
    fn what_a_build_could_not_use_is_refused_at_plan() {
        let tmp = tempfile::tempdir().unwrap();
        let root = bundle(tmp.path());
        let good = settings(tmp.path());
        let refused = |settings: &BuildSettings, plan: &EnvironmentPlan| {
            builder(tmp.path(), settings.clone())
                .plan(plan, &root, space())
                .unwrap_err()
        };
        let e = refused(&good, &with("lockfile", "apps/a/mix.lock"));
        assert_eq!(e.code, ErrorCode::PlanLockfileMissing, "{e}");
        let e = refused(&good, &with("elixir", "1.16"));
        assert_eq!(e.code, ErrorCode::RestoreInterpreterUnavailable, "{e}");

        let mut denied = good.clone();
        denied.allowed_hosts.clear();
        let e = refused(&denied, &plan());
        assert_eq!(e.code, ErrorCode::RestoreRepositoryDenied, "{e}");
        assert!(e.message.contains("`repo.hex.pm`"), "{e}");

        // A listed tool that is gone, and a toolchain that is broken: both
        // are the operator's, and say where to look.
        let mut gone = good.clone();
        gone.elixir_tools[0].path = tmp.path().join("nothing");
        let e = refused(&gone, &plan());
        assert_eq!(e.code, ErrorCode::RestoreInterpreterUnavailable, "{e}");
        assert!(e.message.contains("[[elixir.tools]]"), "{e}");
        std::fs::remove_file(tmp.path().join("1.18.4/erlang/bin/erl")).unwrap();
        let e = refused(&good, &plan());
        assert_eq!(e.code, ErrorCode::RestoreInterpreterUnavailable, "{e}");
        assert!(e.message.contains("[[interpreters.elixir]]"), "{e}");

        std::os::unix::fs::symlink("/etc/passwd", root.join("lib/l")).unwrap();
        let e = refused(&good, &with("elixir", "1.17"));
        assert_eq!(e.code, ErrorCode::PlanInvalidProjectFile, "{e}");
        assert!(e.message.contains("`lib/l`"), "{e}");
        assert!(e.message.contains("an Elixir build"), "{e}");
        assert!(
            e.message.contains(
                "replace it with the file itself, or leave it out with `.openseatignore`"
            ),
            "{e}"
        );
        put(&root, "mix.lock", "%{\"a\" => System.halt()}\n");
        let e = refused(&good, &plan());
        assert_eq!(e.code, ErrorCode::RestoreUnsupportedSource, "{e}");

        let step = openseat_types::plan::PlanStep {
            command: vec!["make".into()],
            env: Default::default(),
        };
        let e = crate::env::refuse_steps_for_programs(&plan(), &[step]).unwrap_err();
        assert_eq!(e.code, ErrorCode::PlanScriptError, "{e}");
    }

    #[test]
    fn podman_and_kubernetes_refuse_elixir_at_plan() {
        let refused = [
            crate::podman::kind::build::plan_refused(&plan(), &[]).unwrap_err(),
            crate::env::refuse_programs(&plan(), "kubernetes").unwrap_err(),
        ];
        for (e, kind) in refused.iter().zip(["podman", "kubernetes"]) {
            assert_eq!(e.code, ErrorCode::PlanToolUnavailable, "{e}");
            assert!(e.message.contains(&format!("`{kind}`")), "{e}");
            assert!(e.message.contains("Elixir content"), "{e}");
        }
        // Nor is one planned in an image by another way.
        let tmp = tempfile::tempdir().unwrap();
        let root = bundle(tmp.path());
        let e = builder(tmp.path(), settings(tmp.path()))
            .plan_in_image(&plan(), &root, space(), "sha256:ab")
            .unwrap_err();
        assert_eq!(e.code, ErrorCode::PlanToolUnavailable, "{e}");
    }

    /// `openseat-mix` is a program apart. What the Hub writes for it is read
    /// here as it reads it, unknown fields refused.
    #[test]
    fn what_the_hub_writes_is_what_openseat_mix_reads() {
        let rev = "a".repeat(40);
        let text = format!(
            "%{{\n  \"http\": {{:hex, :http_ex, \"1.4.4\", \"{SUM}\", [:mix], [], \"hexpm\", \"{SUM}\"}},\n  \"icons\": {{:git, \"https://git.example/icons.git\", \"{rev}\", [sparse: \"optimized\"]}},\n  \"plain\": {{:git, \"https://git.example/plain.git\", \"{rev}\", []}},\n}}\n"
        );
        let written = fetch_plan("https://repo.hex.pm", &mix_lock::read(&text).unwrap()).unwrap();
        let git = |app: &str, sparse: Option<&str>| openseat_mix::GitPackage {
            app: app.into(),
            url: format!("https://git.example/{app}.git"),
            rev: rev.clone(),
            sparse: sparse.map(str::to_owned),
        };
        assert_eq!(
            serde_json::from_slice::<openseat_mix::FetchPlan>(&written).unwrap(),
            openseat_mix::FetchPlan {
                repository: "https://repo.hex.pm".into(),
                hex: vec![openseat_mix::HexPackage {
                    app: "http".into(),
                    name: "http_ex".into(),
                    version: "1.4.4".into(),
                    sha256: SUM.into(),
                }],
                git: vec![git("icons", Some("optimized")), git("plain", None)],
            }
        );
        let dirs = Scratch::of(Path::new("/builds/x"));
        assert_eq!(
            dirs.fetch_plan(),
            Path::new("/builds/x").join(openseat_mix::FETCH_PLAN)
        );
    }

    #[test]
    fn a_code_of_openseat_mix_is_taken_from_the_fixed_list() {
        let theirs = openseat_mix::Code::ALL.map(openseat_mix::Code::as_str);
        assert_eq!(CODES.map(|code| code.as_str()), theirs);
        let e = mix_program_error(
            "openseat-mix: restore.disk_low: no\nopenseat-mix: restore.unsupported_source: `a` is a link\n",
        )
        .unwrap();
        assert_eq!(e.code, ErrorCode::RestoreUnsupportedSource);
        assert_eq!(e.message, "`a` is a link");
        let long = format!("openseat-mix: restore.disk_low: {}", "\u{e9}".repeat(9000));
        let e = mix_program_error(&long).unwrap();
        assert!(e.message.len() <= MESSAGE_SHOWN + 3 && e.message.ends_with("..."));
        // Another code of the Hub's, and no code.
        for text in [
            "openseat-mix: auth.forbidden: x",
            "openseat-mix: restore.disk_low",
            "x openseat-mix: restore.disk_low: x",
        ] {
            assert!(mix_program_error(text).is_none(), "{text}");
        }
    }

    /// The jobs of both phases, planned from [`bundle`].
    fn jobs(assets: bool, settings: BuildSettings, dir: &Path) -> (BuildJob, BuildJob) {
        let root = bundle(dir);
        let plan = if assets {
            with("assets", "assets.deploy")
        } else {
            plan()
        };
        let b = builder(dir, settings);
        let spec = b.plan(&plan, &root, space()).unwrap();
        let (scratch, log) = (Path::new("/b"), Path::new("/log"));
        (
            fetch_job(&spec, scratch, 4000, &b.settings, log).unwrap(),
            compile_job(&spec, scratch, Path::new("/env/k"), &b.settings, log).unwrap(),
        )
    }

    #[test]
    fn the_commands_are_those_of_the_design() {
        let shown = |job: &BuildJob| -> Vec<String> {
            job.steps
                .iter()
                .map(|step| {
                    let name = step.program.file_name().unwrap().to_string_lossy();
                    format!("{name} {}", step.args.join(" "))
                })
                .collect()
        };
        let tmp = tempfile::tempdir().unwrap();
        let (fetch, compile) = jobs(true, settings(tmp.path()), tmp.path());
        assert_eq!(
            shown(&fetch),
            ["openseat-mix fetch /b/fetch.json /b/project"]
        );
        assert_eq!(
            shown(&compile),
            [
                "elixir -S mix deps.compile",
                "elixir -S mix compile --no-deps-check",
                "elixir -S mix do deps.loadpaths --no-deps-check + assets.deploy",
                "elixir -S mix release --no-deps-check --path /env/k",
                "openseat-mix finish /env/k",
            ]
        );
        assert_eq!(fetch.elixir.unwrap().phase, BuildPhase::Fetch);
        let start = compile.elixir.unwrap();
        assert_eq!(start.phase, BuildPhase::Compile);
        assert_eq!(start.assets.as_deref(), Some("assets.deploy"));
        let tmp = tempfile::tempdir().unwrap();
        let (_, compile) = jobs(false, settings(tmp.path()), tmp.path());
        assert_eq!(compile.steps.len(), 4);
        // The place of a command, and the command.
        let at = |place| Step::at(place, false).unwrap();
        assert_eq!(
            [0, 1, 2, 3, 4].map(at),
            [
                Step::Fetch,
                Step::Deps,
                Step::Compile,
                Step::Release,
                Step::Finish
            ]
        );
        assert_eq!(Step::at(3, true), Some(Step::Assets));
        assert_eq!(Step::at(5, true), Some(Step::Finish));
    }

    #[test]
    fn an_operators_variable_changes_no_command() {
        let tmp = tempfile::tempdir().unwrap();
        let mut settings = settings(tmp.path());
        let wrong = [
            "ERL_AFLAGS",
            "ELIXIR_ERL_OPTIONS",
            "MIX_EXS",
            "MIX_ENV",
            "HEX_MIRROR",
            "REBAR_CONFIG",
            "GIT_SSH_COMMAND",
            "LD_PRELOAD",
            "XDG_CONFIG_HOME",
            "BASH_ENV",
            "ENV",
            "FTP_PROXY",
            "https_proxy",
            "NO_PROXY",
            "PATH",
            "HOME",
        ];
        for name in wrong.iter().chain(&["SSL_CERT_FILE"]) {
            settings.extra_env.insert((*name).into(), "wrong".into());
        }
        let (fetch, compile) = jobs(false, settings, tmp.path());
        for env in [&fetch.env, &compile.env] {
            assert_eq!(env["SSL_CERT_FILE"], "wrong");
            for name in wrong {
                assert_ne!(env.get(name).map(String::as_str), Some("wrong"), "{name}");
            }
            assert_eq!(env["LANG"], "C.UTF-8");
            assert_eq!(env["HOME"], "/b/home");
        }
        assert_eq!(fetch.env["https_proxy"], "http://127.0.0.1:4000");
        assert_eq!(fetch.env["NO_PROXY"], "");
        // Neither Elixir nor Erlang is found while the network is open (G-2).
        assert_eq!(fetch.env["PATH"], "/usr/bin:/bin");
        assert!(!fetch.env.contains_key("MIX_HOME"));
        assert_eq!(compile.env["MIX_ENV"], "prod");
        assert_eq!(compile.env["HEX_OFFLINE"], "1");
        assert_eq!(compile.env["HEX_HOME"], "/b/hex");
        assert!(
            compile
                .env
                .keys()
                .all(|n| !n.to_lowercase().contains("proxy"))
        );
    }

    #[test]
    fn a_tool_is_placed_where_its_package_looks() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let mut settings = settings(tmp.path());
        put(tmp.path(), "tools/esbuild", "esbuild");
        settings.elixir_tools.push(ElixirTool {
            name: ElixirToolName::Esbuild,
            version: "0.25.4".into(),
            path: tmp.path().join("tools/esbuild"),
        });
        let tools = elixir_toolchain::placed(&settings.elixir_tools).unwrap();
        let project = tmp.path().join("project");
        std::fs::create_dir(&project).unwrap();
        place_tools(&tools, "x86_64", &project).unwrap();
        for (name, text) in [
            ("esbuild-linux-x64", "esbuild"),
            ("tailwind-linux-x64-4.3.3", "tailwind"),
        ] {
            let file = project.join("_build").join(name);
            assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
            let mode = std::fs::metadata(&file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o755);
        }
        let of = |arch: &str| tool_files(&tools[1], arch, false);
        assert_eq!(of("aarch64"), ["tailwind-linux-arm64-4.3.3"]);
        assert!(of("riscv64").is_empty());
        // One that is another file than when it was planned.
        put(tmp.path(), "tools/tailwind", "another");
        let e = place_tools(&tools, "aarch64", &project).unwrap_err();
        assert!(e.message.contains("tailwind 4.3.3 changed"), "{e}");
    }

    #[test]
    fn only_the_last_commands_words_count() {
        let log = "$ elixir -S mix deps.compile\ncc: not found\n$ elixir -S mix compile --no-deps-check\n    $ mix deps.get\nwrong\n";
        assert_eq!(last_command(log), "    $ mix deps.get\nwrong\n");
        assert_eq!(last_command("a\n$ openseat-mix finish x\nb"), "b");
        assert_eq!(last_command("a\nb"), "a\nb");
    }

    /// The words are those that Mix and the packages wrote.
    #[test]
    fn a_failure_says_what_to_change() {
        let tmp = tempfile::tempdir().unwrap();
        let root = bundle(tmp.path());
        let b = builder(tmp.path(), settings(tmp.path()));
        let spec = b.plan(&with("release", "web"), &root, space()).unwrap();
        let elixir = spec.elixir.unwrap();
        let none = crate::env::ProxyReport::default();
        let says = |step, tail: &str| elixir_failure(step, Some(1), &elixir, tail, &none).message;
        for (step, tail, expected) in [
            (
                Step::Assets,
                "** (RuntimeError) Couldn't fetch https://github.com/tailwindlabs/tailwindcss/releases/download/v4.1.12/tailwindcss-linux-x64: {:failed_connect, []}",
                "the project wants `tailwind` 4.1.12, which the server does not have",
            ),
            (
                Step::Assets,
                "Couldn't fetch https://github.com/tailwindlabs/tailwindcss/releases/download/v4.3.3/tailwindcss-linux-x64: x",
                "update the package to 0.5 or newer",
            ),
            (
                Step::Assets,
                "** (RuntimeError) couldn't fetch https://registry.npmjs.org/@esbuild/linux-x64/0.25.4: {:failed_connect, []}",
                "the project wants `esbuild` 0.25.4, and the server has none",
            ),
            (
                Step::Deps,
                "Downloading precompiled NIF to /x\nmake: cc: No such file or directory\ncould not compile dependency :bcrypt_elixir, \"mix compile\" failed.",
                "C code of the package `bcrypt_elixir` could not be compiled: the server has no `cc`",
            ),
            (
                Step::Deps,
                "make: pkg-config: No such file or directory",
                "the server has no program `pkg-config`",
            ),
            (
                Step::Deps,
                "sh: 1: gcc: not found",
                "the server has no `gcc`",
            ),
            (
                Step::Release,
                "** (Mix) \"mix release\" was invoked without a name but there are multiple releases. Please call",
                "`[runtime] release`",
            ),
            (
                Step::Release,
                "** (Mix) Unknown release :web. The available releases are: [:one, :two]",
                "the project has no release `web`",
            ),
            (
                Step::Release,
                "** (Mix) Umbrella projects require releases to be explicitly defined with",
                "`releases:` in the `mix.exs` at the root",
            ),
            (
                Step::Release,
                "** (Mix) Could not find application :absent",
                "the application `absent` is not there",
            ),
            (
                Step::Deps,
                "** (RuntimeError) Error while downloading precompiled NIF: x\ncould not compile dependency :explorer, \"mix compile\" failed.",
                "`explorer` uses `rustler_precompiled`",
            ),
            (
                Step::Deps,
                "Generated rustler_precompiled app\ncould not compile dependency :other, \"mix compile\" failed.",
                "After the fetch a build must download nothing",
            ),
            (
                Step::Compile,
                "lib/a.ex: include/a.h: No such file or directory",
                "`mix compile` of the Elixir build failed: After the fetch a build must download nothing",
            ),
        ] {
            let message = says(step, tail);
            assert!(message.contains(expected), "no `{expected}` in\n{message}");
            assert!(message.contains(tail), "Mix's words are kept: {message}");
        }
        // The program's own error is taken in its two steps, and in no step
        // where the project's code writes to the log.
        let forged = "openseat-mix: restore.disk_low: x";
        for (step, code) in [
            (Step::Fetch, ErrorCode::RestoreDiskLow),
            (Step::Compile, ErrorCode::RestorePackageBuildFailed),
            (Step::Finish, ErrorCode::RestoreDiskLow),
        ] {
            let e = elixir_failure(step, Some(1), &elixir, forged, &none);
            assert_eq!(e.code, code, "{step:?}");
        }
        // A refused host is named from what the proxy saw.
        let refused = crate::env::ProxyReport {
            denied: vec!["files.example".into()],
            ..Default::default()
        };
        let e = elixir_failure(Step::Fetch, Some(1), &elixir, forged, &refused);
        assert_eq!(e.code, ErrorCode::RestoreRepositoryDenied);
        assert!(e.message.contains("`files.example`"), "{e}");
    }

    /// A cancel, the deployment's time limit and a panic all drop the build.
    /// Its scratch directory, which may hold 10 GiB, goes with it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_build_that_is_cut_off_leaves_no_scratch_directory() {
        use super::two_phase::tests::{Cut, leaves_no_scratch};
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
                    put(&root, &format!("lib/{n}/a.ex"), "x");
                }
            }
            let b = builder(tmp.path(), settings(tmp.path()));
            let spec = b.plan(&plan(), &root, space()).unwrap();
            leaves_no_scratch(b, spec, at).await;
        }
    }

    /// Stands for a `systemd` backend: the unit's output is in the log, with
    /// the watch's line at the end of each command, and the runner says what
    /// the unit's status meant.
    struct Units {
        log: PathBuf,
        output: String,
        ends: BuildOutcome,
    }

    impl BuildRunner for Units {
        fn sandboxed(&self) -> bool {
            true
        }

        async fn run(&self, _: &BuildJob) -> Result<BuildOutcome> {
            unreachable!()
        }

        async fn run_two_phases(
            &self,
            _: Option<&BuildJob>,
            compile: &BuildJob,
            close: BoxFuture<'_, Result<()>>,
        ) -> Result<BuildOutcome> {
            close.await?;
            let mut log = std::fs::OpenOptions::new()
                .append(true)
                .open(&self.log)
                .unwrap();
            log.write_all(self.output.as_bytes()).unwrap();
            // The hand-over of the helper.
            let finish = compile.steps.last().unwrap();
            put(Path::new(&finish.args[1]), "bin/openseat-release", "x");
            Ok(self.ends.clone())
        }
    }

    /// Builds the bundle on [`Units`]: the end, and the log.
    async fn on_units(
        plan: &EnvironmentPlan,
        output: &str,
        ends: BuildOutcome,
    ) -> (Result<()>, String) {
        let tmp = tempfile::tempdir().unwrap();
        let root = bundle(tmp.path());
        put(&root, "mix.lock", "%{\n}\n");
        let mut settings = settings(tmp.path());
        put(tmp.path(), "openseat-mix", "");
        settings.mix_program = tmp.path().join("openseat-mix");
        let b = builder(tmp.path(), settings);
        let spec = b.plan(plan, &root, space()).unwrap();
        let log = crate::logs::build_log(&b.layout, spec.build_id);
        let runner = Units {
            log: log.clone(),
            output: output.to_owned(),
            ends,
        };
        let built = b.prepare(spec, LogSink::discard(), &runner).await;
        // Read-only when it is finished; the directory of the test goes.
        let _ = std::process::Command::new("chmod")
            .args(["-R", "u+w"])
            .arg(tmp.path())
            .status();
        (
            built.map(|_| ()),
            std::fs::read_to_string(log).unwrap_or_default(),
        )
    }

    #[tokio::test]
    async fn the_peak_of_a_sandboxed_build_is_the_largest_of_its_commands() {
        let output = "openseat: peak scratch 1073741824\nopenseat: peak scratch 3221225472\n\
                      openseat: peak scratch 2147483648\n";
        let (built, log) = on_units(&plan(), output, BuildOutcome::Succeeded).await;
        built.unwrap();
        assert!(log.contains("; peak scratch 3 GiB"), "{log}");
        assert!(log.contains("compile  network closed\n"), "{log}");
    }

    /// The same words as on `process`, from the output of the command that
    /// failed and of no other.
    #[tokio::test]
    async fn a_failed_command_of_a_unit_is_named_with_its_advice() {
        let failed = |step, code| BuildOutcome::Failed { step, code };
        // Of the first command nothing but its own words.
        let output = format!("** (RuntimeError) broken\n{}", "openseat: peak scratch 2\n");
        let failed_first = failed(1, Some(91));
        let (built, _) = on_units(&plan(), &output, failed_first).await;
        let e = built.unwrap_err();
        assert!(e.message.contains("`mix deps.compile` of the"), "{e}");
        assert!(e.message.contains("(RuntimeError) broken"), "{e}");
        assert!(!e.message.contains("network closed"), "{e}");
        let before = "make: gcc: No such file or directory\nopenseat-mix: restore.disk_low: x\n\
                      openseat: peak scratch 1\n";
        let peak = "openseat: peak scratch 2\n";
        for (plan, place, output, code, words) in [
            (
                plan(),
                2,
                "** (CompileError) lib/a.ex",
                ErrorCode::RestorePackageBuildFailed,
                "`mix compile` of the Elixir build failed: After the fetch a build must download nothing",
            ),
            (
                with("assets", "assets.deploy"),
                3,
                "The task \"assets.deploy\" could not be found",
                ErrorCode::RestorePackageBuildFailed,
                "the project has no Mix task `assets.deploy`",
            ),
            (
                plan(),
                3,
                "but there are multiple releases",
                ErrorCode::RestorePackageBuildFailed,
                "`mix release` of the Elixir build failed: the project has several releases",
            ),
            (
                plan(),
                4,
                "openseat-mix: restore.package_build_failed: there are two releases",
                ErrorCode::RestorePackageBuildFailed,
                "there are two releases",
            ),
            (
                plan(),
                5,
                "openseat-helper: the directory is another one",
                ErrorCode::RestorePackageBuildFailed,
                "ended before its commands were done",
            ),
        ] {
            let status = Some(90);
            let output = format!("{before}{output}\n{peak}");
            let (built, _) = on_units(&plan, &output, failed(place, status)).await;
            let e = built.unwrap_err();
            assert_eq!(e.code, code, "{e}");
            assert!(e.message.contains(words), "no `{words}` in\n{e}");
            assert!(!e.message.contains("gcc"), "of another command: {e}");
            assert!(!e.message.contains("peak scratch"), "{e}");
        }
        // The project's code killed the watch: no line of it at the end.
        let output = format!("{before}the last words\n");
        let (built, _) = on_units(&plan(), &output, failed(5, None)).await;
        let e = built.unwrap_err();
        assert!(e.message.contains("by a signal"), "{e}");
        assert!(e.message.contains("the log of `openseat-helper`"), "{e}");
        assert!(e.message.contains("the last words"), "{e}");
        assert!(!e.message.contains("gcc"), "{e}");
    }

    #[tokio::test]
    async fn a_sandboxed_build_without_openseat_mix_says_so_first() {
        let tmp = tempfile::tempdir().unwrap();
        let root = bundle(tmp.path());
        let mut settings = settings(tmp.path());
        settings.mix_program = tmp.path().join("openseat-mix");
        let b = builder(tmp.path(), settings);
        let spec = b.plan(&plan(), &root, space()).unwrap();
        let runner = Units {
            log: PathBuf::new(),
            output: String::new(),
            ends: BuildOutcome::Succeeded,
        };
        let e = b
            .prepare(spec, LogSink::discard(), &runner)
            .await
            .unwrap_err();
        assert_eq!(e.code, ErrorCode::PlanToolUnavailable);
        assert!(e.message.contains("installation of the Hub"), "{e}");
    }

    #[test]
    fn a_file_in_the_place_of_a_directory_that_is_left_out_is_refused() {
        for name in ["_build", "deps"] {
            for link in [false, true] {
                let tmp = tempfile::tempdir().unwrap();
                let root = bundle(tmp.path());
                if link {
                    std::os::unix::fs::symlink("lib", root.join(name)).unwrap();
                } else {
                    put(&root, name, "x");
                }
                let b = builder(tmp.path(), settings(tmp.path()));
                let e = b.plan(&plan(), &root, space()).unwrap_err();
                assert_eq!(e.code, ErrorCode::PlanInvalidProjectFile, "{e}");
                assert!(e.message.contains(&format!("`{name}`")), "{e}");
                assert!(!e.message.contains("elixir.tools"), "{e}");
            }
        }
    }

    /// The packages `tailwind` before 0.5 and `esbuild` before 0.6 look for
    /// their program under other names.
    #[test]
    fn an_older_package_finds_its_tool_too() {
        let tmp = tempfile::tempdir().unwrap();
        let tool = |name, version: &str| {
            let file = format!("tools/{name}-{version}");
            put(tmp.path(), &file, &format!("{name} {version}"));
            ElixirTool {
                name,
                version: version.into(),
                path: tmp.path().join(file),
            }
        };
        let (three, four) = (
            tool(ElixirToolName::Tailwind, "3.4.17"),
            tool(ElixirToolName::Tailwind, "4.3.3"),
        );
        let esbuild = tool(ElixirToolName::Esbuild, "0.25.4");
        // The tools and `config/config.exs`, and what the old name holds.
        let both = [three.clone(), four.clone()];
        for (n, (listed, config, found)) in [
            (&both[1..], None, Some("tailwind 4.3.3")),
            (
                &both[1..],
                Some("version: \"9.9.9\""),
                Some("tailwind 4.3.3"),
            ),
            (
                &both[..],
                Some("version: \"3.4.17\""),
                Some("tailwind 3.4.17"),
            ),
            (&both[..], Some("\"3.4.17\" \"4.3.3\""), None),
            (&both[..], Some("# 4.3.3 without quotes"), None),
            (&both[..], None, None),
        ]
        .into_iter()
        .enumerate()
        {
            let mut listed = listed.to_vec();
            listed.push(esbuild.clone());
            let project = tmp.path().join(format!("project-{n}"));
            put(&project, "mix.exs", "");
            if let Some(config) = config {
                put(&project, "config/config.exs", config);
            }
            let tools = elixir_toolchain::placed(&listed).unwrap();
            place_tools(&tools, "x86_64", &project).unwrap();
            let read = |name: &str| std::fs::read_to_string(project.join("_build").join(name)).ok();
            assert_eq!(read("tailwind-linux-x64").as_deref(), found, "case {n}");
            assert!(read("tailwind-linux-x64-4.3.3").is_some());
            for name in ["esbuild-linux-x64", "esbuild-linux-64", "esbuild"] {
                assert_eq!(read(name).as_deref(), Some("esbuild 0.25.4"), "{name}");
            }
        }
    }

    #[test]
    fn only_a_program_that_is_not_there_is_named() {
        for (line, program) in [
            ("make: cc: No such file or directory", Some("cc")),
            ("make[1]: g++: No such file or directory", Some("g++")),
            (
                "make: pkg-config: No such file or directory",
                Some("pkg-config"),
            ),
            ("sh: 1: gcc: not found", Some("gcc")),
            (
                "/bin/sh: 1: x86_64-linux-gnu-gcc: not found",
                Some("x86_64-linux-gnu-gcc"),
            ),
            ("sh: line 1: cc: command not found", Some("cc")),
            ("cc: command not found", Some("cc")),
            (
                "** (Mix) \"make\" not found in the path. If you have set",
                Some("make"),
            ),
            ("gcc: error: c_src/x.c: No such file or directory", None),
            (
                "c_src/x.c:1:10: fatal error: erl_nif.h: No such file or directory",
                None,
            ),
            ("make: *** No rule to make target `cc'.  Stop.", None),
            ("make: Makefile: No such file or directory", None),
            ("make: *** c_src: No such file or directory.  Stop.", None),
            ("cat: cc: No such file or directory", None),
            ("module cc: not found", None),
            ("the function cc: not found", None),
        ] {
            assert_eq!(missing_program(line), program, "{line}");
        }
    }

    #[test]
    fn a_probe_is_not_kept_from_one_plan_to_the_next() {
        let tmp = tempfile::tempdir().unwrap();
        let root = bundle(tmp.path());
        let b = builder(tmp.path(), settings(tmp.path()));
        let first = b.plan(&plan(), &root, space()).unwrap().key;
        put(
            &tmp.path().join("1.18.4"),
            "erlang/releases/27/OTP_VERSION",
            "27.3.5\n",
        );
        assert_ne!(b.plan(&plan(), &root, space()).unwrap().key, first);
    }
}
