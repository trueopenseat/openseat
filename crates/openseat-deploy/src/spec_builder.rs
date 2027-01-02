//! From a version to what the dispatcher runs: the plan, the effective
//! settings, the secrets and the variables the Hub provides become a
//! `WantedSpec`, whose template makes the spec of each instance.

use crate::config::{DeployConfig, PrimaryAddress, SpaceAddress};
use crate::util::{internal, io_error};
use openseat_content::{ENV_SCRIPT_DIR, RUNTIME_SCRIPTS};
use openseat_dispatch::{SpecTemplate, WantedSpec};
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::galaxies::{GalaxyName, VolumeName};
use openseat_types::id::{GalaxyId, InstanceId, RunId, SpaceId, VersionId};
use openseat_types::params::{self, ParamValues};
use openseat_types::paths::Layout;
use openseat_types::plan::{
    EnvironmentPlan, JobPlan, ParamDelivery, Placeholders, Plan, Tools, Workdir,
};
use openseat_types::settings::{EffectiveSettings, SpaceSettings, resolve};
use openseat_types::spec::{
    InstanceMetadata, InstanceSpec, Limits, NamesOnly as Names, RunSpec, SpecHashInput,
    VolumeMount, VolumeMountsError, check_targets_beside, check_volume_mounts, spec_hash,
};
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

type Env = BTreeMap<String, String>;

/// The directories every instance finds its programs in, after those of
/// its environment.
const SYSTEM_PATH: &str = "/usr/local/bin:/usr/bin:/bin";

/// The sources of an instance's environment, in the order of the core
/// specification, section 9, with the values the Hub made between the fourth
/// and the fifth: where two set one name, the earlier field wins.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct EnvSources {
    /// 1. What the Hub provides, and what the environment kind needs.
    pub provided: Env,
    /// 2. The space's secrets.
    pub secrets: Env,
    /// 3. The space's plain variables, from `[launch] env`.
    pub plain: Env,
    /// 4. The plan's variables, set by the content type.
    pub plan: Env,
    /// The values the Hub made for the space
    /// ([`crate::Deployer::generated_env`]).
    pub generated: Env,
    /// 5. The operator's defaults for every instance.
    pub server_defaults: Env,
}

impl fmt::Debug for EnvSources {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Every field is named, so that a new one is thought of here.
        let Self {
            provided,
            secrets,
            plain,
            plan,
            generated,
            server_defaults,
        } = self;
        f.debug_struct("EnvSources")
            .field("provided", &Names(provided))
            .field("secrets", &Names(secrets))
            .field("plain", &Names(plain))
            .field("plan", &Names(plan))
            .field("generated", &Names(generated))
            .field("server_defaults", &Names(server_defaults))
            .finish()
    }
}

impl EnvSources {
    /// The environment of an instance. Nothing else reaches it: nothing of
    /// the Hub's own environment is passed on.
    pub fn merge(&self) -> Env {
        let mut env = Env::new();
        for source in [
            &self.server_defaults,
            &self.generated,
            &self.plan,
            &self.plain,
            &self.secrets,
            &self.provided,
        ] {
            for (name, value) in source {
                env.insert(name.clone(), value.clone());
            }
        }
        env
    }
}

/// Everything about a space and one of its versions that a spec is made
/// from.
#[derive(Clone)]
pub struct SpecInputs {
    pub space_id: SpaceId,
    pub space_name: String,
    /// The galaxy that owns the space; `None` for a personal space.
    pub galaxy: Option<(GalaxyId, GalaxyName)>,
    /// The space's primary address.
    pub address: PrimaryAddress,
    pub content_type: String,
    /// The space's own settings, before defaults.
    pub settings: SpaceSettings,
    pub version_id: VersionId,
    pub version_number: u32,
    /// The backend the version is on. Its instances start there and
    /// nowhere else; it is no part of the spec's hash.
    pub backend: String,
    pub plan: Plan,
    pub bundle_path: PathBuf,
    pub environment_key: String,
    pub env_path: PathBuf,
    pub interpreter_path: PathBuf,
    pub space_data_path: PathBuf,
    /// The secrets, opened.
    pub secrets: Env,
    pub secrets_revision: u64,
    /// The values the Hub made for the space, opened
    /// ([`crate::Deployer::generated_env`]). They are no part of the spec's
    /// hash: one never changes, and giving way to a secret or a variable, or
    /// coming back, is a change of those, which the hash covers.
    pub generated: Env,
    /// The image id the version runs on (stage 4.3, `versions.image_id`).
    /// The spec and its hash take it from here alike (C125(4)).
    pub image: Option<String>,
    /// The volumes the space mounts now, each by its name (GX-64).
    pub volumes: Vec<(VolumeName, VolumeMount)>,
}

impl fmt::Debug for SpecInputs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Every field is named, so that a new one is thought of here.
        let Self {
            space_id,
            space_name,
            galaxy,
            address,
            content_type,
            settings,
            version_id,
            version_number,
            backend,
            plan,
            bundle_path,
            environment_key,
            env_path,
            interpreter_path,
            space_data_path,
            secrets,
            secrets_revision,
            generated,
            image,
            volumes,
        } = self;
        f.debug_struct("SpecInputs")
            .field("space_id", space_id)
            .field("space_name", space_name)
            .field("galaxy", galaxy)
            .field("address", address)
            .field("content_type", content_type)
            .field("settings", settings)
            .field("version_id", version_id)
            .field("version_number", version_number)
            .field("backend", backend)
            .field("plan", plan)
            .field("bundle_path", bundle_path)
            .field("environment_key", environment_key)
            .field("env_path", env_path)
            .field("interpreter_path", interpreter_path)
            .field("space_data_path", space_data_path)
            .field("secrets", &Names(secrets))
            .field("secrets_revision", secrets_revision)
            .field("generated", &Names(generated))
            .field("image", image)
            .field("volumes", volumes)
            .finish()
    }
}

/// The variables an environment kind needs to work. The first map is part
/// of source 1 and cannot be overridden; the second holds conveniences
/// that every other source overrides. `url` is the space's `OPENSEAT_URL`.
fn kind_env(plan: &EnvironmentPlan, env_path: &Path, interpreter: &Path, url: &str) -> (Env, Env) {
    let env = env_path.to_string_lossy();
    let mut fixed = Env::new();
    let mut soft = Env::new();
    match plan {
        EnvironmentPlan::PythonUv { .. } => {
            fixed.insert("VIRTUAL_ENV".into(), env.to_string());
            fixed.insert("PATH".into(), format!("{env}/bin:{SYSTEM_PATH}"));
            // Output reaches the log as it is written, so that the last
            // lines of an instance that fails are not lost in a buffer.
            soft.insert("PYTHONUNBUFFERED".into(), "1".into());
        }
        EnvironmentPlan::RRenv { .. } => {
            fixed.insert("R_LIBS".into(), format!("{env}/library"));
            // The host's site library and the user's are hidden: the
            // restored library is all an instance has.
            fixed.insert("R_LIBS_SITE".into(), format!("{env}/library"));
            fixed.insert("R_LIBS_USER".into(), format!("{env}/library"));
            fixed.insert(
                "PATH".into(),
                match r_bin(interpreter) {
                    Some(bin) => format!("{bin}:{SYSTEM_PATH}"),
                    None => SYSTEM_PATH.to_owned(),
                },
            );
            fixed.insert("RENV_CONFIG_AUTOLOADER_ENABLED".into(), "FALSE".into());
        }
        // The program is the only thing in the environment, built or
        // uploaded, and its instance or run is shown no toolchain: its path
        // is the program's directory and the system's.
        EnvironmentPlan::RustCargo { .. } | EnvironmentPlan::PrebuiltBinary { .. } => {
            fixed.insert(
                "PATH".into(),
                format!("{env}/bin:/usr/local/bin:/usr/bin:/bin"),
            );
        }
        // The release contains Erlang, and is shown no toolchain either.
        EnvironmentPlan::ElixirMix { .. } => {
            fixed.insert("PATH".into(), format!("{env}/bin:{SYSTEM_PATH}"));
            // An instance opens no port for other Erlang nodes, and writes
            // no crash dump: one would hold the secrets (EL-13).
            fixed.insert("RELEASE_DISTRIBUTION".into(), "none".into());
            fixed.insert("ERL_CRASH_DUMP_BYTES".into(), "0".into());
            // Without it Erlang reads names as Latin-1 (EL-27).
            soft.insert("LANG".into(), "C.UTF-8".into());
            // What the files that Phoenix generates read.
            soft.insert("PHX_SERVER".into(), "true".into());
            soft.insert("PHX_HOST".into(), host_of_url(url).to_owned());
        }
    }
    (fixed, soft)
}

/// `RELEASE_TMP` of an instance of a release: a directory that goes with
/// the instance (EL-24). A release may write its settings there before it
/// starts, secrets included. `backend` is the kind of the backend.
///
/// A unit of the service manager has a `/tmp` of its own. Every other kind
/// gets a directory in the instance's runtime directory, which only the
/// Hub's user can enter and which is removed when the instance is stopped.
/// `openseat-release` makes the directory.
pub fn release_tmp(backend: &str, layout: &Layout, instance: &InstanceId) -> PathBuf {
    if backend == "systemd" {
        PathBuf::from("/tmp/openseat-release")
    } else {
        layout.instance_run_dir(instance).join("release")
    }
}

/// `RELEASE_TMP` of a run in an environment of Elixir, a migration's or a
/// job's: a directory that goes with the run, as [`release_tmp`] is for an
/// instance. `backend` is the kind of the backend.
///
/// A run has a runtime directory of its own, which only the Hub's user can
/// enter and which is removed with the run. A unit or a container has a
/// `/tmp` of its own, and does not write to that directory.
pub fn release_tmp_of_run(backend: &str, layout: &Layout, run: &InstanceId) -> PathBuf {
    if matches!(backend, "systemd" | "podman" | "kubernetes") {
        PathBuf::from("/tmp/openseat-release")
    } else {
        layout.run_run_dir(run).join("release")
    }
}

/// The host of an address of a space, without the scheme, the port and the
/// path. Where spaces share the Hub's own host, it is that host.
fn host_of_url(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split('/').next().unwrap_or(rest);
    match authority.rsplit_once(':') {
        // `[::1]` ends with a bracket, which is not a part of a port.
        Some((host, port)) if port.bytes().all(|b| b.is_ascii_digit()) => host,
        _ => authority,
    }
}

/// The `bin` directory of an R installation: `{r}`.
fn r_bin(interpreter: &Path) -> Option<String> {
    interpreter
        .parent()
        .map(|dir| dir.to_string_lossy().into_owned())
        .filter(|dir| !dir.is_empty())
}

/// The variables that name the galaxy of a space. A personal space gets
/// none, so that its specs and their hashes are what they were before there
/// were galaxies (GX-64).
fn galaxy_env(env: &mut Env, galaxy: Option<&(GalaxyId, GalaxyName)>) {
    if let Some((id, name)) = galaxy {
        env.insert("OPENSEAT_GALAXY".into(), name.to_string());
        env.insert("OPENSEAT_GALAXY_ID".into(), id.to_string());
    }
}

/// `OPENSEAT_VOLUME_<NAME>` for each mount: where the unit sees the volume.
/// The `process` kind puts the volume's own directory in its place (DL-23).
/// A name holds no `_`, so two volumes never give one variable.
fn volume_env(env: &mut Env, volumes: &[(VolumeName, VolumeMount)]) {
    for (name, mount) in volumes {
        let name = name.to_string().to_uppercase().replace('-', "_");
        let target = mount.target.to_string_lossy().into_owned();
        env.insert(format!("OPENSEAT_VOLUME_{name}"), target);
    }
}

/// Checks the mounts of one space together: their number, each path, and
/// that none meets a directory of the Hub's or of a program's.
///
/// Errors: `volume.too_many` and `volume.path_invalid`.
pub fn check_mounts(volumes: &[VolumeMount], config: &DeployConfig, layout: &Layout) -> Result<()> {
    let mut own = vec![
        layout.data_dir().to_path_buf(),
        layout.run_dir().to_path_buf(),
        config.volumes.dir.clone(),
    ];
    own.extend(config.volumes.host_dirs.iter().cloned());
    check_volume_mounts(volumes)
        .and_then(|()| check_targets_beside(volumes, &own))
        .map_err(|refused| match refused {
            VolumeMountsError::TooMany(message) => Error::new(ErrorCode::VolumeTooMany, message),
            VolumeMountsError::Target(message) => Error::new(ErrorCode::VolumePathInvalid, message),
        })
}

/// The mounts as a spec holds them: checked, and sorted by their target. A
/// path that is refused is in the log of the server alone: who reads why a
/// unit did not start need not read the settings of the space.
fn spec_mounts(
    volumes: &[(VolumeName, VolumeMount)],
    config: &DeployConfig,
    layout: &Layout,
) -> Result<Vec<VolumeMount>> {
    let mut mounts: Vec<_> = volumes.iter().map(|(_, mount)| mount.clone()).collect();
    check_mounts(&mounts, config, layout).map_err(|refused| {
        if refused.code != ErrorCode::VolumePathInvalid {
            return refused;
        }
        tracing::warn!("a unit does not start: {}", refused.message);
        Error::new(
            refused.code,
            "a mount of the space cannot be used where it is; who changes the settings of the \
             space mounts the volume at another path under `/mnt`",
        )
    })?;
    mounts.sort_by(|a, b| a.target.cmp(&b.target));
    Ok(mounts)
}

/// The variables the Hub provides that are the same for every instance of
/// the space.
fn provided_env(inputs: &SpecInputs, address: &SpaceAddress) -> Env {
    let data = inputs.space_data_path.to_string_lossy().into_owned();
    let mut env = Env::new();
    env.insert("OPENSEAT_SPACE".into(), inputs.space_name.clone());
    env.insert("OPENSEAT_SPACE_ID".into(), inputs.space_id.to_string());
    galaxy_env(&mut env, inputs.galaxy.as_ref());
    volume_env(&mut env, &inputs.volumes);
    env.insert("OPENSEAT_CONTENT_TYPE".into(), inputs.content_type.clone());
    env.insert("OPENSEAT_VERSION".into(), inputs.version_number.to_string());
    env.insert("OPENSEAT_URL".into(), address.url.clone());
    env.insert("OPENSEAT_BASE_PATH".into(), address.base_path.clone());
    env.insert("OPENSEAT_DATA_DIR".into(), data.clone());
    env.insert("HOME".into(), data);
    env
}

/// The settings of a space with every value decided, checked against the
/// rules and the operator's limits, and with a launch command that names
/// only known placeholders and starts the program the version brings, if it
/// brings one.
pub fn effective_settings(
    settings: &SpaceSettings,
    plan: &Plan,
    config: &DeployConfig,
) -> Result<EffectiveSettings> {
    let effective = resolve(
        settings,
        &plan.defaults,
        &config.server_defaults,
        &config.operator_limits,
    )?;
    if let Some(command) = &effective.command {
        let probe = Placeholders {
            socket: Some(String::new()),
            base_path: String::new(),
            env: String::new(),
            bundle: String::new(),
            space_data: String::new(),
            r: Some(String::new()),
            ..Placeholders::default()
        };
        for part in command {
            probe.substitute(part).map_err(|e| {
                Error::new(
                    ErrorCode::SettingsInvalid,
                    format!("`[launch] command`: {}", e.message),
                )
            })?;
        }
        crate::uploaded::command_starts_its_program(plan, command)?;
    }
    Ok(effective)
}

/// Makes the spec of each instance of one version.
struct Template {
    space_id: SpaceId,
    version_id: VersionId,
    layout: Layout,
    base_path: String,
    /// The plan's command, or the space's own.
    command: Vec<String>,
    workdir: String,
    plan_env: Env,
    /// All but the plan's variables, which are added per instance, because
    /// they may name the socket.
    sources: EnvSources,
    bundle_path: PathBuf,
    env_path: PathBuf,
    interpreter_path: PathBuf,
    space_data_path: PathBuf,
    r: Option<String>,
    limits: Limits,
    network: openseat_types::settings::Network,
    image: Option<String>,
    volumes: Vec<VolumeMount>,
    /// For a release alone: the kind of the backend the instance is on,
    /// empty if it is not known.
    release_on: Option<&'static str>,
}

impl SpecTemplate for Template {
    fn volumes(&self) -> Vec<VolumeMount> {
        self.volumes.clone()
    }

    fn instance_spec(&self, instance: &InstanceId) -> Result<InstanceSpec> {
        let text = |path: &Path| path.to_string_lossy().into_owned();
        let values = Placeholders {
            socket: Some(text(&self.layout.instance_socket(instance))),
            base_path: self.base_path.clone(),
            env: text(&self.env_path),
            bundle: text(&self.bundle_path),
            space_data: text(&self.space_data_path),
            r: self.r.clone(),
            ..Placeholders::default()
        };
        let command = self
            .command
            .iter()
            .map(|part| values.substitute(part))
            .collect::<Result<Vec<_>>>()?;
        let mut sources = self.sources.clone();
        for (name, value) in &self.plan_env {
            sources.plan.insert(name.clone(), values.substitute(value)?);
        }
        sources
            .provided
            .insert("OPENSEAT_INSTANCE".into(), instance.to_string());
        // The socket is per instance, so it is not in the spec hash.
        sources.provided.insert(
            "OPENSEAT_SOCKET".into(),
            text(&self.layout.instance_socket(instance)),
        );
        if let Some(kind) = self.release_on {
            sources.provided.insert(
                "RELEASE_TMP".into(),
                text(&release_tmp(kind, &self.layout, instance)),
            );
        }
        Ok(InstanceSpec {
            instance_id: instance.clone(),
            space_id: self.space_id,
            version_id: self.version_id,
            command,
            env: sources.merge(),
            workdir: PathBuf::from(values.substitute(&self.workdir)?),
            bundle_path: self.bundle_path.clone(),
            env_path: self.env_path.clone(),
            interpreter_path: self.interpreter_path.clone(),
            space_data_path: self.space_data_path.clone(),
            limits: self.limits.clone(),
            network: self.network,
            // The dispatcher writes the metadata itself.
            metadata: InstanceMetadata {
                instance_id: instance.clone(),
                space_id: self.space_id,
                version_id: self.version_id,
                spec_hash: String::new(),
                started_at: 0,
                user_id: None,
            },
            image: self.image.clone(),
            volumes: self.volumes.clone(),
        })
    }
}

/// A Python or R environment always has an interpreter: an empty path is
/// the Rust kind's way of saying that its program needs none, and for another
/// kind it would start the instance with none. The Hub's own fault.
fn refuse_no_interpreter(plan: &EnvironmentPlan, interpreter: &Path) -> Result<()> {
    let needs = matches!(
        plan,
        EnvironmentPlan::PythonUv { .. } | EnvironmentPlan::RRenv { .. }
    );
    if needs && interpreter.as_os_str().is_empty() {
        return Err(internal(
            "the environment of a Python or R bundle has no interpreter recorded. Deploy the version again, so that its \
             environment is built again",
        ));
    }
    Ok(())
}

/// What a space should run for one version.
///
/// Errors: those of [`effective_settings`] and [`check_mounts`].
pub fn build(inputs: SpecInputs, config: &DeployConfig, layout: &Layout) -> Result<WantedSpec> {
    let volumes = spec_mounts(&inputs.volumes, config, layout)?;
    refuse_no_interpreter(&inputs.plan.environment, &inputs.interpreter_path)?;
    let effective = effective_settings(&inputs.settings, &inputs.plan, config)?;
    let address = config.space_address(&inputs.address);
    let (kind_fixed, kind_soft) = kind_env(
        &inputs.plan.environment,
        &inputs.env_path,
        &inputs.interpreter_path,
        &address.url,
    );
    let mut provided = provided_env(&inputs, &address);
    provided.extend(kind_fixed);
    let mut server_defaults = kind_soft;
    server_defaults.extend(config.default_env.clone());

    let limits = Limits {
        cpu: effective.cpu,
        memory: effective.memory,
        pids: effective.pids,
    };
    let interpreter_text = inputs.interpreter_path.to_string_lossy().into_owned();
    // The hash covers the operator's defaults too, so that instances are
    // replaced after the operator changes one.
    let mut hashed_env = server_defaults.clone();
    hashed_env.extend(provided.clone());
    let hash = spec_hash(&SpecHashInput {
        plan: &inputs.plan,
        launch_command: effective.command.as_deref(),
        launch_env: &effective.env,
        limits: &limits,
        network: effective.network,
        identity: effective.identity,
        secrets_revision: inputs.secrets_revision,
        environment_key: &inputs.environment_key,
        interpreter_path: &interpreter_text,
        provided_env: &hashed_env,
        image: inputs.image.as_deref(),
        volumes: &volumes,
    });

    let r = match inputs.plan.environment {
        EnvironmentPlan::RRenv { .. } => r_bin(&inputs.interpreter_path),
        EnvironmentPlan::PythonUv { .. }
        | EnvironmentPlan::RustCargo { .. }
        | EnvironmentPlan::PrebuiltBinary { .. }
        | EnvironmentPlan::ElixirMix { .. } => None,
    };
    let release_on = matches!(inputs.plan.environment, EnvironmentPlan::ElixirMix { .. })
        .then(|| config.kinds.get(&inputs.backend).map_or("", |k| k.as_str()));
    let template = Template {
        space_id: inputs.space_id,
        version_id: inputs.version_id,
        layout: layout.clone(),
        base_path: address.base_path,
        command: effective
            .command
            .clone()
            .unwrap_or_else(|| inputs.plan.launch.command.clone()),
        workdir: inputs.plan.launch.workdir.clone(),
        plan_env: inputs.plan.launch.env.clone(),
        sources: EnvSources {
            provided,
            secrets: inputs.secrets,
            plain: effective.env.clone(),
            plan: Env::new(),
            generated: inputs.generated,
            server_defaults,
        },
        bundle_path: inputs.bundle_path,
        env_path: inputs.env_path,
        // A program needs no interpreter: the spec names none. The hash
        // above still covers the toolchain a built one was built with.
        interpreter_path: if inputs.plan.environment.is_program() {
            PathBuf::new()
        } else {
            inputs.interpreter_path
        },
        space_data_path: inputs.space_data_path,
        r,
        limits,
        network: effective.network,
        image: inputs.image,
        volumes,
        release_on,
    };
    Ok(WantedSpec {
        space_name: inputs.space_name,
        content_type: inputs.content_type,
        spec_hash: hash,
        version_id: inputs.version_id,
        version: inputs.version_number,
        backend: inputs.backend,
        // No place is asked for until the Hub of a cluster sets where
        // (stage 5, piece 5.2c1b); the number is the space's then.
        wanted: 0,
        environment_tree: Some(inputs.environment_key.clone()),
        slot_unit: inputs.plan.slot_unit,
        readiness: inputs.plan.readiness.clone(),
        health: inputs.plan.health.clone(),
        warmup: inputs.plan.warmup.clone(),
        settings: effective,
        template: Arc::new(template),
    })
}

/// The home directory of every run: a directory of the run's own
/// temporary file system, gone with the run. A run is not given the
/// space's data directory as its home, because tools such as Quarto fill
/// their home with caches.
pub const RUN_HOME: &str = "/tmp/home";

/// Everything one run is made from.
#[derive(Clone)]
pub struct RunInputs {
    pub run_id: RunId,
    pub instance_id: InstanceId,
    pub space_id: SpaceId,
    pub space_name: String,
    /// The galaxy that owns the space; `None` for a personal space.
    pub galaxy: Option<(GalaxyId, GalaxyName)>,
    /// The space's primary address.
    pub address: PrimaryAddress,
    pub content_type: String,
    pub version_id: VersionId,
    pub version_number: u32,
    pub job: JobPlan,
    /// The settings, decided.
    pub settings: EffectiveSettings,
    pub bundle_path: PathBuf,
    pub env_path: Option<PathBuf>,
    pub interpreter_path: Option<PathBuf>,
    /// The secrets, opened.
    pub secrets: Env,
    /// As [`SpecInputs::generated`].
    pub generated: Env,
    /// The values of the version's parameters, complete (stage 3d). Empty
    /// for a version that declares none.
    pub params: ParamValues,
    /// The variant the run renders; empty for the default rendering.
    pub variant: String,
    /// The image the version runs in, on a backend with images (C138(4)).
    pub image: Option<String>,
    /// The tools the image's record lists, each tool's directory by name:
    /// on an image, the run's tools come from its record, never from the
    /// host's `[tools]` (C138(4)). `None` without an image.
    pub image_tools: Option<BTreeMap<String, PathBuf>>,
    /// The volumes the space mounts now, each by its name (GX-64).
    pub volumes: Vec<(VolumeName, VolumeMount)>,
    /// For the run of a service (EL5), which is made as an instance is.
    /// `None` for a job.
    pub service: Option<OfService>,
    /// `RELEASE_TMP`, for a run in an environment of Elixir
    /// ([`release_tmp_of_run`]).
    pub release_tmp: Option<PathBuf>,
}

/// What a run of a service has as an instance does, and a job's has not.
/// Its `HOME` is the space's data directory.
#[derive(Clone, Debug)]
pub struct OfService {
    /// The plan's working directory, with its placeholders.
    pub workdir: String,
}

impl fmt::Debug for RunInputs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Every field is named, so that a new one is thought of here.
        let Self {
            run_id,
            instance_id,
            space_id,
            space_name,
            galaxy,
            address,
            content_type,
            version_id,
            version_number,
            job,
            settings,
            bundle_path,
            env_path,
            interpreter_path,
            secrets,
            generated,
            params,
            variant,
            image,
            image_tools,
            volumes,
            service,
            release_tmp,
        } = self;
        f.debug_struct("RunInputs")
            .field("run_id", run_id)
            .field("instance_id", instance_id)
            .field("space_id", space_id)
            .field("space_name", space_name)
            .field("galaxy", galaxy)
            .field("address", address)
            .field("content_type", content_type)
            .field("version_id", version_id)
            .field("version_number", version_number)
            .field("job", job)
            .field("settings", settings)
            .field("bundle_path", bundle_path)
            .field("env_path", env_path)
            .field("interpreter_path", interpreter_path)
            .field("secrets", &Names(secrets))
            .field("generated", &Names(generated))
            .field("params", params)
            .field("variant", variant)
            .field("image", image)
            .field("image_tools", image_tools)
            .field("volumes", volumes)
            .field("service", service)
            .field("release_tmp", release_tmp)
            .finish()
    }
}

/// The spec of one run: the plan's command with its placeholders
/// replaced, and the environment from the same sources as an
/// instance's.
///
/// Errors: `plan.tool_unavailable` for a tool the plan names and the
/// operator no longer lists; `plan.script_error` for a placeholder that
/// has no value; those of [`check_mounts`].
pub fn run_spec(inputs: RunInputs, config: &DeployConfig, layout: &Layout) -> Result<RunSpec> {
    let volumes = spec_mounts(&inputs.volumes, config, layout)?;
    let text = |path: &Path| path.to_string_lossy().into_owned();
    let job = &inputs.job;
    let address = config.space_address(&inputs.address);
    let space_data_path = layout.space_data(inputs.space_id);
    let work_path = (job.run.workdir == Workdir::Copy).then(|| layout.run_work(inputs.run_id));
    let output_path = job
        .outputs
        .as_ref()
        .map(|_| layout.run_output(inputs.run_id));
    // Where the run finds its project: the copy, if it has one.
    let project = work_path
        .clone()
        .unwrap_or_else(|| inputs.bundle_path.clone());

    let mut tools = BTreeMap::new();
    let mut tool_paths = Vec::new();
    let listed = inputs.image_tools.as_ref().unwrap_or(&config.tools);
    for name in job.tools() {
        let Some(path) = listed.get(&name) else {
            if inputs.image_tools.is_some() {
                return Err(Error::new(
                    ErrorCode::PlanToolUnavailable,
                    format!(
                        "the content type `{}` needs the tool `{name}`, which the record of \
                         the version's image does not list",
                        inputs.content_type
                    ),
                ));
            }
            return Err(Error::new(
                ErrorCode::PlanToolUnavailable,
                format!(
                    "the content type `{}` needs the tool `{name}`, which this server does not list any more. The operator adds it under `[[tools.installed]]`",
                    inputs.content_type
                ),
            ));
        };
        tools.insert(name, text(path));
        tool_paths.push(path.clone());
    }

    if let Some(plan) = &job.environment {
        refuse_no_interpreter(
            plan,
            inputs.interpreter_path.as_deref().unwrap_or(Path::new("")),
        )?;
    }
    let (kind_fixed, kind_soft) = match (&job.environment, &inputs.env_path) {
        (Some(plan), Some(env_path)) => kind_env(
            plan,
            env_path,
            inputs.interpreter_path.as_deref().unwrap_or(Path::new("")),
            &address.url,
        ),
        _ => {
            let mut fixed = Env::new();
            fixed.insert("PATH".into(), SYSTEM_PATH.to_owned());
            (fixed, Env::new())
        }
    };
    let r = match (&job.environment, &inputs.interpreter_path) {
        (Some(EnvironmentPlan::RRenv { .. }), Some(interpreter)) => r_bin(interpreter),
        _ => None,
    };
    // The values reach the run as the plan states (stage 3d): as
    // variables, or as a file at the top of the working copy, whose path
    // replaces `{params}`. The plan's checks make sure a file has a copy.
    let params_file = match (job.params, &work_path) {
        (Some(ParamDelivery::File), Some(work)) => Some((
            text(&work.join(params::FILE_NAME)),
            String::from_utf8(inputs.params.to_json()).expect("JSON is UTF-8"),
        )),
        (Some(ParamDelivery::File), None) => {
            return Err(internal(
                "a plan that delivers a file of parameters has no copy",
            ));
        }
        _ => None,
    };
    let values = Placeholders {
        socket: None,
        base_path: address.base_path.clone(),
        env: inputs.env_path.as_deref().map(text).unwrap_or_default(),
        bundle: text(&project),
        space_data: text(&space_data_path),
        r,
        output: output_path.as_deref().map(text),
        tools: Tools::Listed(tools),
        params: params_file.as_ref().map(|(path, _)| path.clone()),
    };
    let command = job
        .run
        .command
        .iter()
        .map(|part| values.substitute(part))
        .collect::<Result<Vec<_>>>()?;

    let data = text(&space_data_path);
    let mut provided = Env::new();
    provided.insert("OPENSEAT_SPACE".into(), inputs.space_name.clone());
    provided.insert("OPENSEAT_SPACE_ID".into(), inputs.space_id.to_string());
    galaxy_env(&mut provided, inputs.galaxy.as_ref());
    volume_env(&mut provided, &inputs.volumes);
    provided.insert("OPENSEAT_CONTENT_TYPE".into(), inputs.content_type.clone());
    provided.insert("OPENSEAT_VERSION".into(), inputs.version_number.to_string());
    provided.insert("OPENSEAT_URL".into(), address.url);
    provided.insert("OPENSEAT_BASE_PATH".into(), address.base_path);
    provided.insert("OPENSEAT_DATA_DIR".into(), data);
    provided.insert("OPENSEAT_RUN".into(), inputs.run_id.to_string());
    // The variant the run renders; empty for the default rendering (C25).
    provided.insert("OPENSEAT_VARIANT".into(), inputs.variant.clone());
    if let Some(output) = &output_path {
        provided.insert("OPENSEAT_OUTPUT_DIR".into(), text(output));
    }
    provided.insert("HOME".into(), RUN_HOME.to_owned());
    if inputs.service.is_some() {
        provided.insert("HOME".into(), text(&space_data_path));
    }
    if let Some(release_tmp) = &inputs.release_tmp {
        provided.insert("RELEASE_TMP".into(), text(release_tmp));
    }
    if job.params == Some(ParamDelivery::Env) {
        provided.extend(inputs.params.to_env());
    }
    provided.extend(kind_fixed);
    let mut server_defaults = kind_soft;
    server_defaults.extend(config.default_env.clone());
    let mut plan_env = Env::new();
    for (name, value) in &job.run.env {
        plan_env.insert(name.clone(), values.substitute(value)?);
    }
    let sources = EnvSources {
        provided,
        secrets: inputs.secrets,
        plain: inputs.settings.env.clone(),
        plan: plan_env,
        generated: inputs.generated,
        server_defaults,
    };
    Ok(RunSpec {
        run_id: inputs.run_id,
        instance_id: inputs.instance_id,
        space_id: inputs.space_id,
        version_id: inputs.version_id,
        command,
        env: sources.merge(),
        workdir: match &inputs.service {
            Some(service) => PathBuf::from(values.substitute(&service.workdir)?),
            None => project,
        },
        bundle_path: inputs.bundle_path,
        env_path: inputs.env_path,
        interpreter_path: if job
            .environment
            .as_ref()
            .is_some_and(EnvironmentPlan::is_program)
        {
            None
        } else {
            inputs.interpreter_path
        },
        space_data_path,
        work_path,
        output_path,
        tool_paths,
        limits: Limits {
            cpu: inputs.settings.cpu,
            memory: inputs.settings.memory,
            pids: inputs.settings.pids,
        },
        network: inputs.settings.network,
        loopback: job.run.loopback,
        timeout: inputs.settings.run_timeout,
        state: None,
        params_file: params_file.map(|(_, json)| json),
        image: inputs.image,
        volumes,
    })
}

/// Writes the launch scripts a content type's plans name into an
/// environment, under `<env>/openseat/`. Safe to repeat. The environment
/// is read-only after its build; its directory is opened for the write and
/// closed again.
pub fn install_runtime_scripts(content_type: &str, env_dir: &Path) -> Result<()> {
    let scripts: Vec<_> = RUNTIME_SCRIPTS
        .iter()
        .filter(|script| script.content_type == content_type)
        .collect();
    if scripts.is_empty() {
        return Ok(());
    }
    let failed =
        |e: std::io::Error| io_error("cannot write a launch script into the environment", &e);
    let dir = env_dir.join(ENV_SCRIPT_DIR);
    let up_to_date = |script: &&openseat_content::RuntimeScript| {
        fs::read(dir.join(script.file_name)).is_ok_and(|have| have == script.text.as_bytes())
    };
    if scripts.iter().all(up_to_date) {
        return Ok(());
    }
    // The gate of `hub.lock` (C89): nothing is written into an
    // environment while it is shut.
    openseat_types::shared::files::gate().map_err(failed)?;
    fs::create_dir_all(env_dir).map_err(failed)?;
    let env_mode = mode_of(env_dir).map_err(failed)?;
    fs::set_permissions(env_dir, fs::Permissions::from_mode(env_mode | 0o200)).map_err(failed)?;
    let written = (|| {
        fs::create_dir_all(&dir)?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755))?;
        for script in &scripts {
            // Written beside and renamed, so that an instance never reads
            // half a script.
            let tmp = dir.join(format!(".{}.tmp", script.file_name));
            fs::write(&tmp, script.text)?;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o444))?;
            fs::rename(&tmp, dir.join(script.file_name))?;
        }
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555))
    })();
    let restored = fs::set_permissions(env_dir, fs::Permissions::from_mode(env_mode));
    written.map_err(failed)?;
    restored.map_err(failed)?;
    if scripts.iter().all(up_to_date) {
        Ok(())
    } else {
        Err(internal(
            "a launch script was not written into the environment",
        ))
    }
}

fn mode_of(path: &Path) -> std::io::Result<u32> {
    Ok(fs::symlink_metadata(path)?.permissions().mode() & 0o7777)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AddressRule, RetentionPeriods, StepTimeouts};
    use openseat_content::{MemoryBundle, Platform, Registry, SpaceInfo};
    use openseat_types::settings::{OperatorLimits, ServerDefaults};
    use std::time::Duration;

    pub(crate) fn config() -> DeployConfig {
        DeployConfig {
            cache: Default::default(),
            node_id: "node-1".into(),
            one_member: true,
            node_timeout: std::time::Duration::from_secs(30),
            bundle_limits: crate::bundle::BundleLimits {
                archive_bytes: 1 << 20,
                expanded_bytes: 1 << 22,
                files: 1000,
            },
            operator_limits: OperatorLimits::default(),
            server_defaults: ServerDefaults::default(),
            default_env: Env::new(),
            address: AddressRule::Subdomain {
                scheme: "https".into(),
                domain: "apps.example.com".into(),
            },
            platform: Platform::default(),
            timeouts: StepTimeouts::default(),
            retention: RetentionPeriods {
                env_unused: Duration::from_secs(30 * 86_400),
                logs: Duration::from_secs(14 * 86_400),
                events: Duration::from_secs(90 * 86_400),
                unused_bundle: Duration::from_secs(86_400),
            },
            tools: [("quarto", "/opt/quarto/bin"), ("pandoc", "/opt/pandoc/bin")]
                .into_iter()
                .map(|(name, path)| (name.to_owned(), PathBuf::from(path)))
                .collect(),
            runs: crate::config::RunLimits::default(),
            aliases_per_space: 5,
            domains_per_space: 3,
            domains_upstream: false,
            publishers: Default::default(),
            rust: Default::default(),
            kinds: BTreeMap::new(),
            volumes: crate::config::VolumeRules::in_dir("/data/volumes"),
        }
    }

    /// The same, with the backend `default` of this kind.
    fn config_on(kind: openseat_types::config::BackendKind) -> DeployConfig {
        DeployConfig {
            kinds: [("default".to_owned(), kind)].into(),
            ..config()
        }
    }

    fn env(pairs: &[(&str, &str)]) -> Env {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    fn plan_of(content_type: &str, files: &[(&str, &str)]) -> Plan {
        let mut bundle = MemoryBundle::new();
        for (name, text) in files {
            bundle = bundle.with_file(*name, *text);
        }
        Registry::builtin()
            .unwrap()
            .plan(
                content_type,
                &bundle,
                &Default::default(),
                &SpaceInfo {
                    name: "api".into(),
                    base_path: String::new(),
                    ..Default::default()
                },
                &Platform::default(),
            )
            .unwrap()
            .into_service()
    }

    fn fastapi_plan() -> Plan {
        plan_of(
            "fastapi",
            &[
                ("main.py", "app = None\n"),
                (
                    "uv.lock",
                    "version = 1\n[[package]]\nname = \"fastapi\"\n[[package]]\nname = \"uvicorn\"\n",
                ),
            ],
        )
    }

    fn inputs(plan: Plan) -> SpecInputs {
        SpecInputs {
            space_id: SpaceId::new(),
            space_name: "api".into(),
            galaxy: None,
            address: PrimaryAddress::generated("api"),
            content_type: "fastapi".into(),
            settings: SpaceSettings::default(),
            version_id: VersionId::new(),
            version_number: 3,
            backend: "default".into(),
            plan,
            bundle_path: "/data/bundles/s/b".into(),
            environment_key: "ab".repeat(32),
            env_path: "/data/envs/abab".into(),
            interpreter_path: "/usr/bin/python3.13".into(),
            space_data_path: "/data/spaces/s/data".into(),
            secrets: Env::new(),
            secrets_revision: 0,
            generated: Env::new(),
            image: None,
            volumes: Vec::new(),
        }
    }

    fn layout() -> Layout {
        Layout::new("/data", "/run/openseat")
    }

    #[test]
    fn each_source_overrides_the_ones_below_it() {
        // One name per row of the table: the highest source that sets it
        // wins, whatever the others say.
        let sources = EnvSources {
            provided: env(&[("A", "provided")]),
            secrets: env(&[("A", "secret"), ("B", "secret")]),
            plain: env(&[("A", "plain"), ("B", "plain"), ("C", "plain")]),
            plan: env(&[("A", "plan"), ("B", "plan"), ("C", "plan"), ("D", "plan")]),
            generated: env(&[
                ("A", "made"),
                ("B", "made"),
                ("C", "made"),
                ("D", "made"),
                ("E", "made"),
            ]),
            server_defaults: env(&[
                ("A", "server"),
                ("B", "server"),
                ("C", "server"),
                ("D", "server"),
                ("E", "server"),
                ("F", "server"),
            ]),
        };
        assert_eq!(
            sources.merge(),
            env(&[
                ("A", "provided"),
                ("B", "secret"),
                ("C", "plain"),
                ("D", "plan"),
                ("E", "made"),
                ("F", "server"),
            ])
        );
    }

    #[test]
    fn an_instance_gets_the_five_sources_in_their_order_and_nothing_else() {
        let mut plan = fastapi_plan();
        plan.launch.env = env(&[
            ("FROM_PLAN", "plan"),
            ("SHARED_PLAIN", "plan"),
            ("SOCKET_COPY", "{socket}"),
            ("LEVEL", "plan"),
        ]);
        let mut inputs = inputs(plan);
        inputs.settings.launch.env = env(&[
            ("SHARED_PLAIN", "plain"),
            ("DB_URL", "plain"),
            ("LEVEL", "plain"),
        ]);
        inputs.secrets = env(&[("DB_URL", "secret"), ("PATH", "/evil"), ("LEVEL", "secret")]);
        let mut config = config();
        config.default_env = env(&[
            ("HTTPS_PROXY", "http://proxy:3128"),
            ("FROM_PLAN", "server"),
            ("LEVEL", "server"),
            ("OPENSEAT_SPACE", "forged"),
        ]);
        let space_id = inputs.space_id;
        let spec = build(inputs, &config, &layout()).unwrap();
        let instance = InstanceId::new();
        let made = spec.template.instance_spec(&instance).unwrap();
        let e = &made.env;

        // 5 < 4 < 3 < 2 < 1.
        assert_eq!(e["HTTPS_PROXY"], "http://proxy:3128");
        assert_eq!(e["FROM_PLAN"], "plan");
        assert_eq!(e["SHARED_PLAIN"], "plain");
        assert_eq!(e["DB_URL"], "secret");
        assert_eq!(e["LEVEL"], "secret");
        assert_eq!(e["PATH"], format!("/data/envs/abab/bin:{SYSTEM_PATH}"));
        assert_eq!(e["OPENSEAT_SPACE"], "api");

        // What the Hub provides.
        assert_eq!(e["OPENSEAT_SPACE_ID"], space_id.to_string());
        assert_eq!(e["OPENSEAT_CONTENT_TYPE"], "fastapi");
        assert_eq!(e["OPENSEAT_VERSION"], "3");
        assert_eq!(e["OPENSEAT_INSTANCE"], instance.to_string());
        assert_eq!(
            e["OPENSEAT_SOCKET"],
            format!("/run/openseat/i/{instance}/s")
        );
        assert_eq!(e["OPENSEAT_URL"], "https://api.apps.example.com/");
        assert_eq!(e["OPENSEAT_BASE_PATH"], "");
        assert_eq!(e["OPENSEAT_DATA_DIR"], "/data/spaces/s/data");
        assert_eq!(e["VIRTUAL_ENV"], "/data/envs/abab");
        assert_eq!(e["SOCKET_COPY"], format!("/run/openseat/i/{instance}/s"));

        // Nothing of the Hub's own environment.
        let expected: std::collections::BTreeSet<&str> = [
            "HTTPS_PROXY",
            "FROM_PLAN",
            "SHARED_PLAIN",
            "DB_URL",
            "LEVEL",
            "PATH",
            "HOME",
            "PYTHONUNBUFFERED",
            "SOCKET_COPY",
            "VIRTUAL_ENV",
            "OPENSEAT_SPACE",
            "OPENSEAT_SPACE_ID",
            "OPENSEAT_CONTENT_TYPE",
            "OPENSEAT_VERSION",
            "OPENSEAT_INSTANCE",
            "OPENSEAT_SOCKET",
            "OPENSEAT_URL",
            "OPENSEAT_BASE_PATH",
            "OPENSEAT_DATA_DIR",
        ]
        .into_iter()
        .collect();
        assert_eq!(
            e.keys()
                .map(String::as_str)
                .collect::<std::collections::BTreeSet<_>>(),
            expected
        );
    }

    #[test]
    fn the_socket_variable_is_set_per_instance_and_moves_no_spec_hash() {
        // The hash below was computed on main before this task (G-6).
        let mut fixed = inputs(fastapi_plan());
        fixed.space_id = serde_json::from_str(r#""00000000-0000-7000-8000-000000000001""#).unwrap();
        fixed.version_id =
            serde_json::from_str(r#""00000000-0000-7000-8000-000000000002""#).unwrap();
        let spec = build(fixed, &config(), &layout()).unwrap();
        assert_eq!(
            spec.spec_hash,
            "ac2cf747de8be70738f9181d46138776b1a75e614abf1f80d622103e9372e748"
        );
        let one = InstanceId::new();
        let two = InstanceId::new();
        let first = spec.template.instance_spec(&one).unwrap();
        let second = spec.template.instance_spec(&two).unwrap();
        assert_eq!(
            first.env["OPENSEAT_SOCKET"],
            format!("/run/openseat/i/{one}/s")
        );
        assert_eq!(
            second.env["OPENSEAT_SOCKET"],
            format!("/run/openseat/i/{two}/s")
        );
        // A launch variable of that name is reserved, by the prefix.
        let mut reserved = inputs(fastapi_plan());
        reserved
            .settings
            .launch
            .env
            .insert("OPENSEAT_SOCKET".into(), "x".into());
        assert_eq!(
            build(reserved, &config(), &layout()).unwrap_err().code,
            ErrorCode::SettingsReservedName
        );
        // The plan's own variable cannot replace it.
        let mut plan = fastapi_plan();
        plan.launch.env = env(&[("OPENSEAT_SOCKET", "/evil")]);
        let spec = build(inputs(plan), &config(), &layout()).unwrap();
        let made = spec.template.instance_spec(&one).unwrap();
        assert_eq!(
            made.env["OPENSEAT_SOCKET"],
            format!("/run/openseat/i/{one}/s")
        );
    }

    #[test]
    fn placeholders_are_replaced_for_each_instance() {
        let spec = build(inputs(fastapi_plan()), &config(), &layout()).unwrap();
        let one = InstanceId::new();
        let two = InstanceId::new();
        let first = spec.template.instance_spec(&one).unwrap();
        let second = spec.template.instance_spec(&two).unwrap();
        assert_eq!(first.command[0], "/data/envs/abab/bin/uvicorn");
        assert!(first.command.contains(&format!("/run/openseat/i/{one}/s")));
        assert!(second.command.contains(&format!("/run/openseat/i/{two}/s")));
        assert_eq!(first.workdir, PathBuf::from("/data/bundles/s/b"));
        assert_eq!(first.limits.pids, 256);
        assert_eq!(spec.version, 3);
        assert_eq!(spec.settings.slots_per_instance, 50);
    }

    #[test]
    fn the_hash_changes_with_what_is_launched_and_not_with_dispatch_settings() {
        let base = inputs(fastapi_plan());
        let hash = |change: &dyn Fn(&mut SpecInputs, &mut DeployConfig)| {
            let mut inputs = base.clone();
            let mut config = config();
            change(&mut inputs, &mut config);
            build(inputs, &config, &layout()).unwrap().spec_hash
        };
        let unchanged = hash(&|_, _| {});
        assert_eq!(unchanged, hash(&|_, _| {}));
        // Dispatch only.
        assert_eq!(
            unchanged,
            hash(&|i, _| {
                i.settings.capacity.max_instances = Some(7);
                i.settings.capacity.idle_timeout =
                    Some(openseat_types::units::Duration::from_secs(9));
                i.settings.retention.versions_kept = Some(2);
            })
        );
        // The backend is not part of the hash: a version's hash is the
        // same on every backend, and as before stage 4 (C48).
        assert_eq!(unchanged, hash(&|i, _| i.backend = "b".into()));
        // Everything that reaches the launch.
        let changed: Vec<String> = vec![
            hash(&|i, _| i.secrets_revision = 1),
            hash(&|i, _| {
                i.settings.launch.env.insert("X".into(), "1".into());
            }),
            hash(&|i, _| i.settings.launch.command = Some(vec!["python".into()])),
            hash(&|i, _| i.settings.resources.cpu = Some(2.0)),
            hash(&|i, _| i.environment_key = "cd".repeat(32)),
            hash(&|i, _| i.interpreter_path = "/opt/python".into()),
            hash(&|i, _| i.version_number = 4),
            hash(&|i, _| i.space_name = "other".into()),
            hash(&|_, c| {
                c.default_env.insert("PROXY".into(), "p".into());
            }),
        ];
        for other in &changed {
            assert_ne!(&unchanged, other);
        }
    }

    /// The version's image is the spec's and is in its hash, from the one
    /// input (C125(4)); without one the spec has none.
    #[test]
    fn the_version_s_image_is_the_spec_s_and_in_its_hash() {
        let without = build(inputs(fastapi_plan()), &config(), &layout()).unwrap();
        let made = without.template.instance_spec(&InstanceId::new()).unwrap();
        assert_eq!(made.image, None);
        let mut on = inputs(fastapi_plan());
        on.image = Some("aa".repeat(32));
        let with = build(on, &config(), &layout()).unwrap();
        assert_ne!(with.spec_hash, without.spec_hash);
        let made = with.template.instance_spec(&InstanceId::new()).unwrap();
        assert_eq!(made.image, Some("aa".repeat(32)));
    }

    #[test]
    fn a_launch_override_replaces_the_command_and_must_name_known_placeholders() {
        let mut with = inputs(fastapi_plan());
        with.settings.launch.command = Some(vec![
            "{env}/bin/python".into(),
            "serve.py".into(),
            "{socket}".into(),
        ]);
        let spec = build(with, &config(), &layout()).unwrap();
        let made = spec.template.instance_spec(&InstanceId::new()).unwrap();
        assert_eq!(made.command[0], "/data/envs/abab/bin/python");
        assert_eq!(made.command[1], "serve.py");

        let mut bad = inputs(fastapi_plan());
        bad.settings.launch.command = Some(vec!["run".into(), "{port}".into()]);
        let error = build(bad, &config(), &layout()).unwrap_err();
        assert_eq!(error.code, ErrorCode::SettingsInvalid);
        assert!(error.message.contains("{port}"), "{}", error.message);
    }

    #[test]
    fn settings_over_an_operator_limit_and_reserved_names_are_refused() {
        let mut over = inputs(fastapi_plan());
        over.settings.capacity.max_instances = Some(500);
        assert_eq!(
            build(over, &config(), &layout()).unwrap_err().code,
            ErrorCode::PlanLimitExceeded
        );
        let mut reserved = inputs(fastapi_plan());
        reserved
            .settings
            .launch
            .env
            .insert("OPENSEAT_URL".into(), "x".into());
        assert_eq!(
            build(reserved, &config(), &layout()).unwrap_err().code,
            ErrorCode::SettingsReservedName
        );
    }

    #[test]
    fn the_streamlit_launch_script_is_where_its_plan_looks_for_it() {
        let plan = plan_of(
            "streamlit",
            &[
                ("app.py", "import streamlit\n"),
                (
                    "uv.lock",
                    "version = 1\n[[package]]\nname = \"streamlit\"\n",
                ),
            ],
        );
        let dir = tempfile::tempdir().unwrap();
        let env_dir = dir.path().join("envs").join("k");
        fs::create_dir_all(env_dir.join("bin")).unwrap();
        // As a finished environment is: nothing writable.
        fs::set_permissions(&env_dir, fs::Permissions::from_mode(0o555)).unwrap();

        install_runtime_scripts("streamlit", &env_dir).unwrap();
        install_runtime_scripts("streamlit", &env_dir).unwrap();
        install_runtime_scripts("fastapi", &env_dir).unwrap();

        let mut inputs = inputs(plan);
        inputs.content_type = "streamlit".into();
        inputs.env_path = env_dir.clone();
        let spec = build(inputs, &config(), &layout()).unwrap();
        let made = spec.template.instance_spec(&InstanceId::new()).unwrap();
        // The second word of the command is the script.
        let script = Path::new(&made.command[1]);
        assert!(script.starts_with(&env_dir), "{script:?}");
        let text = fs::read_to_string(script).unwrap();
        assert_eq!(text, openseat_content::RUN_STREAMLIT.text);
        assert_eq!(mode_of(script).unwrap(), 0o444);
        assert_eq!(mode_of(&env_dir).unwrap(), 0o555);
        fs::set_permissions(&env_dir, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(env_dir.join("openseat"), fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn a_python_environment_with_no_interpreter_is_refused_and_a_rust_one_is_not() {
        let mut python = inputs(fastapi_plan());
        python.interpreter_path = PathBuf::new();
        let e = build(python, &config(), &Layout::new("/d", "/r")).unwrap_err();
        assert_eq!(e.code, ErrorCode::DeployInterrupted);
        assert!(e.message.contains("no interpreter"), "{}", e.message);
        // The check is on the plan's kind: a Rust program needs none.
        assert!(
            refuse_no_interpreter(
                &EnvironmentPlan::RustCargo {
                    lockfile: "Cargo.lock".into(),
                    package: None,
                    bin: "app".into(),
                    features: Vec::new(),
                    default_features: true,
                    profile: "release".into(),
                    rust: None,
                    vendor: None,
                },
                Path::new("")
            )
            .is_ok()
        );
    }

    fn rust_plan() -> EnvironmentPlan {
        EnvironmentPlan::RustCargo {
            lockfile: "Cargo.lock".into(),
            package: None,
            bin: "app".into(),
            features: Vec::new(),
            default_features: true,
            profile: "release".into(),
            rust: None,
            vendor: None,
        }
    }

    fn prebuilt_plan() -> EnvironmentPlan {
        EnvironmentPlan::PrebuiltBinary {
            path: "dist/hello".into(),
            checked: None,
        }
    }

    /// What the run of a job is made from, with this environment, started with `interpreter`.
    fn job_inputs(environment: EnvironmentPlan, interpreter: &str) -> RunInputs {
        let mut job = Registry::builtin()
            .unwrap()
            .plan(
                "script-bash",
                &MemoryBundle::new().with_file("main.sh", "echo hello\n"),
                &Default::default(),
                &SpaceInfo {
                    name: "report".into(),
                    ..Default::default()
                },
                &Platform::default(),
            )
            .unwrap()
            .into_job();
        job.environment = Some(environment);
        RunInputs {
            volumes: Vec::new(),
            run_id: RunId::new(),
            instance_id: InstanceId::new(),
            space_id: SpaceId::new(),
            space_name: "report".into(),
            galaxy: None,
            address: PrimaryAddress::generated("report"),
            content_type: "script-bash".into(),
            version_id: VersionId::new(),
            version_number: 1,
            job,
            settings: resolve(
                &SpaceSettings::default(),
                &fastapi_plan().defaults,
                &config().server_defaults,
                &config().operator_limits,
            )
            .unwrap(),
            bundle_path: "/data/bundles/s/b".into(),
            env_path: Some("/data/envs/abab".into()),
            interpreter_path: Some(interpreter.into()),
            secrets: Env::new(),
            generated: Env::new(),
            params: Default::default(),
            variant: String::new(),
            image: None,
            image_tools: None,
            service: None,
            release_tmp: None,
        }
    }

    /// The run of a job with this environment, started with `interpreter`.
    fn job_run(environment: EnvironmentPlan, interpreter: &str) -> RunSpec {
        run_spec(job_inputs(environment, interpreter), &config(), &layout()).unwrap()
    }

    /// The kind of the program is no difference to what starts it: the
    /// built one and the uploaded one get the same variables.
    #[test]
    fn an_uploaded_program_gets_the_variables_of_a_built_one_and_no_interpreter() {
        // A service. One instance id and one space, so that the variables
        // can be compared whole.
        let instance = InstanceId::new();
        let mut plan = fastapi_plan();
        plan.environment = rust_plan();
        let base = inputs(plan);
        let service = |environment: EnvironmentPlan, interpreter: &str| {
            let mut made = base.clone();
            made.plan.environment = environment;
            made.interpreter_path = interpreter.into();
            build(made, &config(), &layout())
                .unwrap()
                .template
                .instance_spec(&instance)
                .unwrap()
        };
        let built = service(rust_plan(), "/usr/lib/rust-toolchains/1.97.0/bin/cargo");
        // An uploaded program has no interpreter at all, and needs none.
        let uploaded = service(prebuilt_plan(), "");
        assert_eq!(uploaded.env, built.env);
        assert_eq!(
            uploaded.env["PATH"],
            "/data/envs/abab/bin:/usr/local/bin:/usr/bin:/bin"
        );
        assert_eq!(
            uploaded.env["OPENSEAT_SOCKET"],
            format!("/run/openseat/i/{instance}/s")
        );
        assert_eq!(uploaded.interpreter_path, PathBuf::new());

        // A job.
        let built = job_run(rust_plan(), "/usr/lib/rust-toolchains/1.97.0/bin/cargo");
        let uploaded = job_run(prebuilt_plan(), "");
        assert_eq!(uploaded.interpreter_path, None);
        assert_eq!(uploaded.env_path, built.env_path);
        assert_eq!(uploaded.env["PATH"], built.env["PATH"]);
        assert_eq!(
            uploaded.env["PATH"],
            "/data/envs/abab/bin:/usr/local/bin:/usr/bin:/bin"
        );
        assert_eq!(
            uploaded.env.keys().collect::<Vec<_>>(),
            built.env.keys().collect::<Vec<_>>()
        );
    }

    /// G-6: a change to one of these values means that every running
    /// instance of the kind would be replaced on upgrade. They were made
    /// before `prebuilt_binary` was a kind, and its own before `elixir_mix`
    /// was one.
    #[test]
    fn the_spec_hash_of_each_older_kind_is_pinned() {
        let r = EnvironmentPlan::RRenv {
            lockfile: "renv.lock".into(),
            r: Some("4.4.1".into()),
        };
        for (environment, interpreter, pinned) in [
            (
                fastapi_plan().environment,
                "/usr/bin/python3.13",
                "d1882c7b9374f3e3a5b1a6f1f34cbb99ee7b81841adc3b8187106fe210cc4dff",
            ),
            (
                r,
                "/usr/lib/R/bin/R",
                "39aeb16d591e141240d0ac9e2e7927e84314ab1a24100f399db02e45f730bef5",
            ),
            (
                rust_plan(),
                "/usr/lib/rust-toolchains/1.97.0/bin/cargo",
                "b323581945edbba0a8a8aacaa344f102ea3e34ee73a56cd54538bea6b771567c",
            ),
            (
                prebuilt_plan(),
                "",
                "79e456485d84545d1938aecfd8a3ebd8efa960fa375a1db661f1cf7610200841",
            ),
        ] {
            let mut plan = fastapi_plan();
            plan.environment = environment.clone();
            let mut made = inputs(plan);
            made.space_id = "0193a5b0-0000-7000-8000-000000000001".parse().unwrap();
            made.interpreter_path = interpreter.into();
            let spec = build(made, &config(), &layout()).unwrap();
            assert_eq!(spec.spec_hash, pinned, "{environment:?}");
        }
    }

    fn phoenix() -> SpecInputs {
        let mut made = inputs(plan_of(
            "elixir",
            &[
                ("mix.exs", "defmodule Hello.MixProject do\nend\n"),
                (
                    "mix.lock",
                    "%{\n  \"phoenix\": {:hex, :phoenix, \"1.8.1\"},\n}\n",
                ),
            ],
        ));
        made.content_type = "elixir".into();
        made.interpreter_path = "/opt/elixir/1.18.4/bin/elixir".into();
        made
    }

    #[test]
    fn the_hub_gives_phoenix_its_host_and_lets_the_space_override_it() {
        let env_of = |own: &[(&str, &str)]| {
            let mut made = phoenix();
            made.settings.launch.env = env(own);
            let spec = build(made, &config(), &layout()).unwrap();
            let one = spec.template.instance_spec(&InstanceId::new()).unwrap();
            assert_eq!(
                one.command,
                ["/data/envs/abab/bin/openseat-release", "start"]
            );
            one.env
        };
        let given = env_of(&[]);
        assert_eq!(given["PHX_HOST"], "api.apps.example.com");
        assert_eq!(given["PHX_SERVER"], "true");
        assert_eq!(given["RELEASE_DISTRIBUTION"], "none");
        let own = env_of(&[("PHX_HOST", "other"), ("RELEASE_DISTRIBUTION", "name")]);
        assert_eq!(own["PHX_HOST"], "other");
        assert_eq!(own["RELEASE_DISTRIBUTION"], "none");
    }

    /// The same for a run, whose directory is not an instance's.
    #[test]
    fn a_run_of_a_release_never_has_the_shared_tmp_or_the_directory_of_an_instance() {
        let (layout, run) = (layout(), InstanceId::new());
        let own = layout.run_run_dir(&run).join("release");
        for kind in ["", "process"] {
            assert_eq!(release_tmp_of_run(kind, &layout, &run), own);
        }
        // Their `/tmp` is the unit's or the container's.
        for kind in ["systemd", "podman", "kubernetes"] {
            assert_eq!(
                release_tmp_of_run(kind, &layout, &run),
                Path::new("/tmp/openseat-release")
            );
        }
        assert_ne!(own, release_tmp("process", &layout, &run));
    }

    /// What a spec is made from can be printed: the names of the secrets
    /// and of the values the Hub made are shown, no value is.
    #[test]
    fn the_sources_of_a_spec_print_no_opened_value() {
        let secrets = env(&[("DB_URL", "opened-secret")]);
        let generated = env(&[("SECRET_KEY_BASE", "opened-made")]);
        let sources = EnvSources {
            secrets: secrets.clone(),
            generated: generated.clone(),
            provided: env(&[("OPENSEAT_URL", "opened-provided")]),
            plain: env(&[("LEVEL", "opened-plain")]),
            plan: env(&[("PLANNED", "opened-planned")]),
            server_defaults: env(&[("SITE", "opened-default")]),
        };
        let mut service = phoenix();
        service.secrets = secrets.clone();
        service.generated = generated.clone();
        let mut run = job_inputs(rust_plan(), "/opt/rust/bin/cargo");
        run.secrets = secrets;
        run.generated = generated;
        for text in [
            format!("{sources:?} {sources:#?}"),
            format!("{service:?} {service:#?}"),
            format!("{run:?} {run:#?}"),
        ] {
            for name in ["DB_URL", "SECRET_KEY_BASE"] {
                assert!(text.contains(name), "{name}: {text}");
            }
            assert!(!text.contains("opened-"), "{text}");
        }
    }

    /// EL-14: an instance is given the value, and the hash says nothing of
    /// it, so that it can be made and sealed again without a restart.
    #[test]
    fn a_value_the_hub_made_reaches_the_instance_and_not_the_hash() {
        let space = SpaceId::new();
        let build_with = |generated: Env| {
            let mut made = phoenix();
            made.space_id = space;
            made.generated = generated;
            let spec = build(made, &config(), &layout()).unwrap();
            let one = spec.template.instance_spec(&InstanceId::new()).unwrap();
            (spec.spec_hash, one.env.get("SECRET_KEY_BASE").cloned())
        };
        let (without, none) = build_with(Env::new());
        let (with, given) = build_with(env(&[("SECRET_KEY_BASE", "made")]));
        assert_eq!((none, given.as_deref()), (None, Some("made")));
        assert_eq!(with, without);
    }

    /// EL-24: a release may write its settings there, secrets included.
    #[test]
    fn a_release_has_a_private_directory_that_goes_with_its_instance() {
        use openseat_types::config::BackendKind;
        let instance = InstanceId::new();
        let (config_systemd, config_process) = (
            config_on(BackendKind::Systemd),
            config_on(BackendKind::Process),
        );
        let in_run_dir = format!("/run/openseat/i/{instance}/release");
        let mut hashes = Vec::new();
        // A backend whose kind is not known gives the private one: only a
        // unit of the service manager has a `/tmp` of its own.
        for (config, expected) in [
            (&config_systemd, "/tmp/openseat-release"),
            (&config_process, in_run_dir.as_str()),
            (&config(), in_run_dir.as_str()),
        ] {
            let mut made = phoenix();
            made.space_id = "0193a5b0-0000-7000-8000-000000000001".parse().unwrap();
            // Neither the space, its secrets nor the operator set it.
            made.settings.launch.env = env(&[("RELEASE_TMP", "/tmp/plain")]);
            made.secrets = env(&[("RELEASE_TMP", "/tmp/secret")]);
            let spec = build(made, config, &layout()).unwrap();
            let one = spec.template.instance_spec(&instance).unwrap();
            assert_eq!(one.env["RELEASE_TMP"], expected);
            hashes.push(spec.spec_hash);
        }
        // It is per instance, so it is not in the spec hash.
        assert_eq!(hashes[0], hashes[1]);
        assert_eq!(hashes[0], hashes[2]);
    }

    /// What a built-in type plans gives the hash it gave before the type
    /// `elixir` was there: an upgrade replaces no running instance.
    #[test]
    fn no_spec_hash_of_another_type_moves() {
        let python = |package: &str| {
            format!(
                "version = 1\n[[package]]\nname = \"{package}\"\n[[package]]\nname = \"uvicorn\"\n"
            )
        };
        let renv = "{\"R\": {\"Version\": \"4.4.1\"}, \"Packages\": {\"shiny\": {\"Package\": \"shiny\"}, \"plumber\": {\"Package\": \"plumber\"}}}";
        let cargo = "[package]\nname = \"web\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\naxum = \"0.8\"\n";
        let lock = "version = 4\n[[package]]\nname = \"web\"\nversion = \"0.1.0\"\n";
        let (fastapi, shiny, streamlit) = (python("fastapi"), python("shiny"), python("streamlit"));
        type Case<'a> = (&'a str, &'a [(&'a str, &'a str)], &'a str);
        let types: [Case<'_>; 6] = [
            (
                "fastapi",
                &[("main.py", "app = None\n"), ("uv.lock", &fastapi)],
                "d1882c7b9374f3e3a5b1a6f1f34cbb99ee7b81841adc3b8187106fe210cc4dff",
            ),
            (
                "shiny-python",
                &[("app.py", "app = None\n"), ("uv.lock", &shiny)],
                "b81776504d2ad8561e5c0163fdab42d53aad674994cb9c3d6367c715cd79cbe2",
            ),
            (
                "streamlit",
                &[("app.py", "import streamlit\n"), ("uv.lock", &streamlit)],
                "69aca05e1f6bebd97b650d68410518d4f75de2185554fb22503ee8193633e310",
            ),
            (
                "shiny-r",
                &[("app.R", "library(shiny)\n"), ("renv.lock", renv)],
                "0f4971316fa34968c3b01a78308b5031172bf34d35d7b83480299c7e318bf96f",
            ),
            (
                "plumber",
                &[("plumber.R", "library(plumber)\n"), ("renv.lock", renv)],
                "11ee8fd6d2b97a33667e89fffc0c30028c776b9cdea4c2bfd894384dd3528668",
            ),
            (
                "rust",
                &[
                    ("Cargo.toml", cargo),
                    ("Cargo.lock", lock),
                    ("src/main.rs", "fn main() {}\n"),
                ],
                "b8fef78896685b5e5f9297194857d627118f5a40e80bf739613f850eb468970e",
            ),
        ];
        let mut made_now = Vec::new();
        let mut pins = Vec::new();
        for (content_type, files, pinned) in types {
            let mut made = inputs(plan_of(content_type, files));
            made.space_id = "0193a5b0-0000-7000-8000-000000000001".parse().unwrap();
            made.content_type = content_type.into();
            let spec = build(made, &config(), &layout()).unwrap();
            let env = spec.template.instance_spec(&InstanceId::new()).unwrap().env;
            assert!(!env.contains_key("RELEASE_TMP"), "{content_type}");
            made_now.push((content_type, spec.spec_hash.to_string()));
            pins.push((content_type, pinned.to_owned()));
        }
        assert_eq!(made_now, pins);
    }

    /// A move into another galaxy or out of one is a new hash, so that the
    /// running units are replaced.
    #[test]
    fn the_galaxy_of_a_space_is_part_of_its_spec() {
        let personal = inputs(fastapi_plan());
        let (one, other) = (GalaxyId::new(), GalaxyId::new());
        let of = |galaxy: Option<(GalaxyId, &str)>| {
            let mut inputs = personal.clone();
            inputs.galaxy = galaxy.map(|(id, name)| (id, name.parse().unwrap()));
            let spec = build(inputs, &config(), &layout()).unwrap();
            let env = spec.template.instance_spec(&InstanceId::new()).unwrap().env;
            let given = ["OPENSEAT_GALAXY", "OPENSEAT_GALAXY_ID"].map(|v| env.get(v).cloned());
            (spec.spec_hash, given)
        };
        let made = [
            of(None),
            of(Some((one, "analytics"))),
            of(Some((other, "finance"))),
        ];
        assert_eq!(made[0].1, [None, None]);
        assert_eq!(made[1].1, [Some("analytics".into()), Some(one.to_string())]);
        assert_eq!(made[2].1, [Some("finance".into()), Some(other.to_string())]);
        assert_ne!(made[0].0, made[1].0);
        assert_ne!(made[1].0, made[2].0);
        assert_ne!(made[0].0, made[2].0);
    }

    /// The mounts are part of the hash, in one order whatever the order of
    /// the store, and checked before they are hashed.
    #[test]
    fn the_volumes_of_a_space_are_part_of_its_spec() {
        let mount = |name: &str, target: &str, read_only| {
            let mount = VolumeMount {
                volume_id: openseat_types::id::VolumeId::new(),
                target: target.into(),
                read_only,
            };
            (name.parse().unwrap(), mount)
        };
        let of = |volumes: Vec<(VolumeName, VolumeMount)>| {
            let mut inputs = inputs(fastapi_plan());
            inputs.space_id = "0193a5b0-0000-7000-8000-000000000001".parse().unwrap();
            inputs.volumes = volumes;
            let mut config = config();
            config.volumes.host_dirs = vec!["/mnt/tools/quarto".into()];
            build(inputs, &config, &layout())
        };
        let (a, b) = (mount("raw-1", "/mnt/a", false), mount("b", "/mnt/b", true));
        let spec = of(vec![b.clone(), a.clone()]).unwrap();
        let given = spec.template.instance_spec(&InstanceId::new()).unwrap();
        assert_eq!(given.volumes, [a.1.clone(), b.1.clone()]);
        assert_eq!(spec.template.volumes(), given.volumes);
        assert_eq!(given.env["OPENSEAT_VOLUME_RAW_1"], "/mnt/a");
        assert_eq!(given.env["OPENSEAT_VOLUME_B"], "/mnt/b");
        let hash = |volumes| of(volumes).unwrap().spec_hash;
        assert_eq!(hash(vec![a.clone(), b.clone()]), spec.spec_hash);
        assert_ne!(hash(vec![a.clone()]), spec.spec_hash);
        let mut writable = b.clone();
        writable.1.read_only = false;
        assert_ne!(hash(vec![a.clone(), writable]), spec.spec_hash);

        let refused = |volumes| of(volumes).map(|_| ()).unwrap_err().code;
        let nine = (0..9).map(|n| mount(&format!("v{n}"), &format!("/mnt/{n}"), false));
        assert_eq!(refused(nine.collect()), ErrorCode::VolumeTooMany);
        for target in ["/var/a", "/mnt/a/in", "/mnt/tools", "/mnt/tools/quarto/x"] {
            assert_eq!(
                refused(vec![a.clone(), mount("c", target, false)]),
                ErrorCode::VolumePathInvalid,
                "{target}"
            );
        }
    }

    #[test]
    fn a_rust_instance_and_run_get_the_program_on_the_path_and_no_toolchain() {
        let toolchain = "/usr/lib/rust-toolchains/1.97.0/bin/cargo";
        let mut plan = fastapi_plan();
        plan.environment = rust_plan();
        let mut made = inputs(plan);
        made.interpreter_path = toolchain.into();
        let spec = build(made.clone(), &config(), &layout()).unwrap();
        let instance = InstanceId::new();
        let one = spec.template.instance_spec(&instance).unwrap();
        assert_eq!(
            one.env["PATH"],
            "/data/envs/abab/bin:/usr/local/bin:/usr/bin:/bin"
        );
        for name in ["VIRTUAL_ENV", "R_LIBS", "PYTHONUNBUFFERED"] {
            assert!(!one.env.contains_key(name), "{name}");
        }
        assert_eq!(one.interpreter_path, PathBuf::new());
        assert_eq!(
            one.env["OPENSEAT_SOCKET"],
            format!("/run/openseat/i/{instance}/s")
        );
        // A new toolchain is a new hash.
        made.interpreter_path = "/usr/lib/rust-toolchains/1.97.1/bin/cargo".into();
        let newer = build(made, &config(), &layout()).unwrap();
        assert_ne!(spec.spec_hash, newer.spec_hash);

        // A run of the same plan.
        let mut job = Registry::builtin()
            .unwrap()
            .plan(
                "quarto",
                &MemoryBundle::new().with_file("report.qmd", "# x\n"),
                &Default::default(),
                &SpaceInfo {
                    name: "report".into(),
                    ..Default::default()
                },
                &Platform {
                    tools: vec!["quarto".into()],
                    ..Default::default()
                },
            )
            .unwrap()
            .into_job();
        job.environment = Some(rust_plan());
        let mut with_quarto = config();
        with_quarto
            .tools
            .insert("quarto".into(), "/opt/quarto/bin".into());
        let run = run_spec(
            RunInputs {
                volumes: Vec::new(),
                run_id: RunId::new(),
                instance_id: instance,
                space_id: SpaceId::new(),
                space_name: "report".into(),
                galaxy: None,
                address: PrimaryAddress::generated("report"),
                content_type: "quarto".into(),
                version_id: VersionId::new(),
                version_number: 1,
                job: job.clone(),
                settings: resolve(
                    &SpaceSettings::default(),
                    &fastapi_plan().defaults,
                    &config().server_defaults,
                    &config().operator_limits,
                )
                .unwrap(),
                bundle_path: "/data/bundles/s/b".into(),
                env_path: Some("/data/envs/abab".into()),
                interpreter_path: Some(toolchain.into()),
                secrets: Env::new(),
                generated: Env::new(),
                params: Default::default(),
                variant: String::new(),
                image: None,
                image_tools: None,
                service: None,
                release_tmp: None,
            },
            &with_quarto,
            &layout(),
        )
        .unwrap();
        assert_eq!(run.interpreter_path, None);
        assert_eq!(run.env_path, Some(PathBuf::from("/data/envs/abab")));
        assert_eq!(
            run.env["PATH"],
            "/data/envs/abab/bin:/usr/local/bin:/usr/bin:/bin"
        );
    }

    fn elixir_plan() -> EnvironmentPlan {
        EnvironmentPlan::ElixirMix {
            lockfile: "mix.lock".into(),
            elixir: None,
            tool_versions: None,
            release: None,
            assets: None,
        }
    }

    /// EL-13 and EL-27: what a release is given, and what the space may
    /// change of it.
    #[test]
    fn an_elixir_instance_and_run_get_what_a_release_needs() {
        let elixir = "/opt/elixir/1.18.4/bin/elixir";
        let mut plan = fastapi_plan();
        plan.environment = elixir_plan();
        let mut made = inputs(plan);
        made.interpreter_path = elixir.into();
        let instance = InstanceId::new();
        let env_of = |inputs: SpecInputs| {
            let spec = build(inputs, &config(), &layout()).unwrap();
            spec.template.instance_spec(&instance).unwrap()
        };
        let one = env_of(made.clone());
        assert_eq!(one.interpreter_path, PathBuf::new());
        for (name, value) in [
            ("PATH", "/data/envs/abab/bin:/usr/local/bin:/usr/bin:/bin"),
            ("RELEASE_DISTRIBUTION", "none"),
            ("ERL_CRASH_DUMP_BYTES", "0"),
            ("LANG", "C.UTF-8"),
            ("PHX_SERVER", "true"),
        ] {
            assert_eq!(one.env.get(name).map(String::as_str), Some(value), "{name}");
        }
        let url = one.env["OPENSEAT_URL"].clone();
        let host = &one.env["PHX_HOST"];
        assert!(!host.contains(['/', ':']), "{host}");
        assert!(url.contains(&format!("://{host}")), "{host} of {url}");

        let set: [(&str, &str); 5] = [
            ("PHX_HOST", "other.example"),
            ("PHX_SERVER", "false"),
            ("LANG", "de_DE.UTF-8"),
            ("RELEASE_DISTRIBUTION", "name"),
            ("ERL_CRASH_DUMP_BYTES", "9"),
        ];
        for (name, value) in set {
            made.settings.launch.env.insert(name.into(), value.into());
        }
        let own = env_of(made).env;
        for (name, value) in set {
            let fixed = matches!(name, "RELEASE_DISTRIBUTION" | "ERL_CRASH_DUMP_BYTES");
            assert_eq!(own[name] == value, !fixed, "{name}: {}", own[name]);
        }

        let run = job_run(elixir_plan(), elixir);
        assert_eq!(run.interpreter_path, None);
        for name in [
            "PATH",
            "RELEASE_DISTRIBUTION",
            "ERL_CRASH_DUMP_BYTES",
            "LANG",
            "PHX_SERVER",
        ] {
            assert_eq!(run.env[name], one.env[name], "{name}");
        }
        assert!(run.env["OPENSEAT_URL"].contains(&run.env["PHX_HOST"]));
        // No other kind is given any of it.
        let rust = job_run(rust_plan(), "").env;
        for name in ["PHX_HOST", "PHX_SERVER", "LANG", "RELEASE_DISTRIBUTION"] {
            assert!(!rust.contains_key(name), "{name}");
        }
    }

    #[test]
    fn the_host_of_phoenix_is_that_of_the_address_without_its_port() {
        let named = |rule: AddressRule, address: PrimaryAddress| {
            host_of_url(&rule.address(&address).url).to_owned()
        };
        let generated = || PrimaryAddress::generated("hello");
        let domain = |value: &str| PrimaryAddress {
            value: value.into(),
            kind: openseat_types::api::addresses::AddressKind::Domain,
        };
        let subdomain = |domain: &str| AddressRule::Subdomain {
            scheme: "https".into(),
            domain: domain.into(),
        };
        let shared = |origin: &str| AddressRule::SameOrigin {
            origin: origin.into(),
        };
        for (rule, address, host) in [
            (subdomain("apps.example"), generated(), "hello.apps.example"),
            (
                subdomain("apps.example:8443"),
                generated(),
                "hello.apps.example",
            ),
            (
                subdomain("apps.example:8443"),
                domain("shop.example"),
                "shop.example",
            ),
            // One host for every space: the prefix is not part of it.
            (shared("https://hub.example"), generated(), "hub.example"),
            (shared("http://localhost:3000"), generated(), "localhost"),
            (shared("http://192.0.2.7:3000"), generated(), "192.0.2.7"),
            (shared("http://[::1]:3000"), generated(), "[::1]"),
            (shared("http://[::1]"), generated(), "[::1]"),
        ] {
            assert_eq!(named(rule, address), host);
        }
    }
}
