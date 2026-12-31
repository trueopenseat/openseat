//! The spec an instance is started from, and the hash that decides when
//! running instances are replaced.

use crate::id::{InstanceId, RunId, SpaceId, UserId, VersionId, VolumeId};
use crate::paths::lexical;
use crate::plan::Plan;
use crate::settings::{Identity, Network};
use crate::units::{ByteSize, Duration};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

/// Limits of one instance.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Limits {
    #[serde(deserialize_with = "crate::units::float::deserialize")]
    pub cpu: f64,
    pub memory: ByteSize,
    pub pids: u32,
}

/// What a backend stores with an instance, so that a restarted Hub can adopt
/// it without asking the database.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceMetadata {
    pub instance_id: InstanceId,
    pub space_id: SpaceId,
    pub version_id: VersionId,
    pub spec_hash: String,
    /// Milliseconds since the Unix epoch, UTC.
    pub started_at: i64,
    /// The user the instance was started for, where a space runs one
    /// instance per user. A restarted Hub gives the instance back to
    /// this user and to nobody else. Absent for every other instance, so
    /// that the metadata of an earlier release reads as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<UserId>,
}

/// The most volumes one space may mount (GX-24).
pub const MAX_VOLUMES: usize = 8;

/// A volume an instance or a run sees (GX-64). The Hub names the volume by
/// its id only: the backend turns the id into a directory and a group.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VolumeMount {
    pub volume_id: VolumeId,
    /// Where the unit sees it: a path [`check_mount_target`] accepts.
    pub target: PathBuf,
    pub read_only: bool,
}

/// The most components of a mount's target beneath `/mnt`.
const MAX_TARGET_PARTS: usize = 4;
/// The longest name of a directory on a Linux file system.
const MAX_TARGET_PART_BYTES: usize = 255;

/// Whether `part` is, or could be, a name of the Hub's own things in a
/// container: no component of a mount's target is one.
fn is_kept_name(part: &str) -> bool {
    part.starts_with("openseat") || part == "shim"
}

/// Checks where a volume is mounted (GX-24): `/mnt/` and one to four
/// components of `[a-z0-9._-]`, none starting with `.` and none a name of the
/// Hub's own things in a container ([`is_kept_name`]): an image may have
/// a link in place of `/mnt`. The path is checked as text, because the parts of a `Path` hide a doubled or a last slash.
pub fn check_mount_target(target: &Path) -> Result<(), String> {
    let allowed = |part: &str| {
        !part.is_empty()
            && part.len() <= MAX_TARGET_PART_BYTES
            && !part.starts_with('.')
            && !is_kept_name(part)
            && part.bytes().all(|b| {
                b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
            })
    };
    let good = target
        .to_str()
        .and_then(|text| text.strip_prefix("/mnt/"))
        .is_some_and(|rest| {
            rest.split('/').count() <= MAX_TARGET_PARTS && rest.split('/').all(allowed)
        });
    if good {
        Ok(())
    } else {
        Err(format!(
            "the mount path {target:?} is not a path under `/mnt` with 1 to {MAX_TARGET_PARTS} \
             names of a-z, 0-9, `.`, `_` and `-`, none starting with `.`, none \
             with `openseat` at its start and none `shim`, for example `/mnt/shared`"
        ))
    }
}

/// Why the volumes of one space cannot be mounted as asked, with the
/// message for the person who asked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VolumeMountsError {
    /// More than [`MAX_VOLUMES`].
    TooMany(String),
    /// A target no volume may have, or one that does not go with the others.
    Target(String),
}

impl std::fmt::Display for VolumeMountsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooMany(message) | Self::Target(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for VolumeMountsError {}

/// Checks the mounts of one space together: at most [`MAX_VOLUMES`], each
/// target as [`check_mount_target`] has it, no volume twice, and no target
/// that is another or lies inside another, where one would hide the other.
pub fn check_volume_mounts(volumes: &[VolumeMount]) -> Result<(), VolumeMountsError> {
    use VolumeMountsError::Target;
    if volumes.len() > MAX_VOLUMES {
        return Err(VolumeMountsError::TooMany(format!(
            "{} volumes are mounted; a space mounts at most {MAX_VOLUMES}",
            volumes.len()
        )));
    }
    for (n, mount) in volumes.iter().enumerate() {
        check_mount_target(&mount.target).map_err(Target)?;
        for other in &volumes[..n] {
            let (one, two) = (mount.target.display(), other.target.display());
            if mount.volume_id == other.volume_id {
                return Err(Target(format!(
                    "the volume {} is mounted twice",
                    mount.volume_id
                )));
            }
            if mount.target == other.target {
                return Err(Target(format!("two volumes are mounted at `{one}`")));
            }
            if mount.target.starts_with(&other.target) || other.target.starts_with(&mount.target) {
                return Err(Target(format!(
                    "one of the mount paths `{two}` and `{one}` lies inside the other"
                )));
            }
        }
    }
    Ok(())
}

/// Refuses a target that is one of `own`, holds one or lies inside one: a
/// volume there would hide what a unit needs, or give another space's files
/// in its place. `own` are the directories of the Hub and of its programs.
/// The paths are compared as text, as they are mounted.
pub fn check_targets_beside(
    volumes: &[VolumeMount],
    own: &[PathBuf],
) -> Result<(), VolumeMountsError> {
    for target in volumes.iter().map(|mount| &mount.target) {
        for dir in own.iter().map(|dir| lexical(dir)) {
            if target.starts_with(&dir) || dir.starts_with(target) {
                return Err(VolumeMountsError::Target(format!(
                    "the mount path `{}` meets `{}`, which the Hub or a program uses; choose \
                     another path under `/mnt`",
                    target.display(),
                    dir.display()
                )));
            }
        }
    }
    Ok(())
}

/// An environment, printed by the names of its variables: their values may be
/// secrets, and what is printed can reach a log.
pub struct NamesOnly<'a>(pub &'a BTreeMap<String, String>);

impl fmt::Debug for NamesOnly<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.0.keys()).finish()
    }
}

/// Printed in the place of a text that may hold what a person entered.
struct NotShown;

impl fmt::Debug for NotShown {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("(not shown)")
    }
}

/// Everything a backend needs to start one instance. Placeholders are
/// already replaced.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct InstanceSpec {
    pub instance_id: InstanceId,
    pub space_id: SpaceId,
    pub version_id: VersionId,
    pub command: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub workdir: PathBuf,
    pub bundle_path: PathBuf,
    pub env_path: PathBuf,
    pub interpreter_path: PathBuf,
    pub space_data_path: PathBuf,
    pub limits: Limits,
    pub network: Network,
    pub metadata: InstanceMetadata,
    /// The image id the instance runs in, on a backend with images (stage
    /// 4.3, C81). Left out of the serialised spec when there is none, so
    /// that a spec without one is written as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// The volumes the instance sees (GX-64), sorted by target. Left out of
    /// the serialised spec when there are none, as the image is.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<VolumeMount>,
}

impl fmt::Debug for InstanceSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Every field is named, so that a new one is thought of here.
        let Self {
            instance_id,
            space_id,
            version_id,
            command,
            env,
            workdir,
            bundle_path,
            env_path,
            interpreter_path,
            space_data_path,
            limits,
            network,
            metadata,
            image,
            volumes,
        } = self;
        f.debug_struct("InstanceSpec")
            .field("instance_id", instance_id)
            .field("space_id", space_id)
            .field("version_id", version_id)
            .field("command", command)
            .field("env", &NamesOnly(env))
            .field("workdir", workdir)
            .field("bundle_path", bundle_path)
            .field("env_path", env_path)
            .field("interpreter_path", interpreter_path)
            .field("space_data_path", space_data_path)
            .field("limits", limits)
            .field("network", network)
            .field("metadata", metadata)
            .field("image", image)
            .field("volumes", volumes)
            .finish()
    }
}

/// The most a run may write to its log by default, in bytes (the runner's
/// `runs.log_limit`): a run that writes more is stopped and its log cut.
/// The kinds that keep a run's log themselves cut it a little above it
/// (C139(3)).
pub const RUN_LOG_LIMIT: u64 = 64 * 1024 * 1024;

/// Everything a backend needs to start one run of a job. Placeholders are
/// already replaced. A run has an instance id of its own: its unit, its
/// runtime directory and its log are named by it.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct RunSpec {
    pub run_id: RunId,
    pub instance_id: InstanceId,
    pub space_id: SpaceId,
    pub version_id: VersionId,
    pub command: Vec<String>,
    pub env: BTreeMap<String, String>,
    /// The bundle, or a directory of the working copy.
    pub workdir: PathBuf,
    pub bundle_path: PathBuf,
    /// Absent for a type without an environment.
    pub env_path: Option<PathBuf>,
    pub interpreter_path: Option<PathBuf>,
    pub space_data_path: PathBuf,
    /// The writable copy of the bundle, filled by the Hub, if the type
    /// asks for one.
    pub work_path: Option<PathBuf>,
    /// The output directory, if the plan declares output.
    pub output_path: Option<PathBuf>,
    /// The directories of the tools the plan names. Each is made visible,
    /// read-only, to the run.
    pub tool_paths: Vec<PathBuf>,
    pub limits: Limits,
    pub network: Network,
    /// A loopback interface of the run's own, for a type that declares
    /// `loopback`. Nothing outside the run can reach it.
    pub loopback: bool,
    /// Given to the unit itself, so it holds while the Hub is not running.
    pub timeout: Duration,
    /// A digest of the space's state the run was made from: its version,
    /// its settings and the revision of its secrets. The Hub compares it
    /// with the state the owner approved before it hands out the owner's
    /// token (B13). Backends ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// The JSON text of the file with the values of the run's parameters
    /// (stage 3d), for a plan that delivers them by file. The Hub writes
    /// it at the top of the working copy, as `.openseat-params.json`,
    /// before the run starts. `None`: no file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params_file: Option<String>,
    /// The image id the run runs in, on a backend with images (stage 4.3,
    /// C81). Left out when there is none, as for an instance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// The volumes the run sees (GX-64), as for an instance.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<VolumeMount>,
}

impl fmt::Debug for RunSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Every field is named, so that a new one is thought of here.
        let Self {
            run_id,
            instance_id,
            space_id,
            version_id,
            command,
            env,
            workdir,
            bundle_path,
            env_path,
            interpreter_path,
            space_data_path,
            work_path,
            output_path,
            tool_paths,
            limits,
            network,
            loopback,
            timeout,
            state,
            params_file,
            image,
            volumes,
        } = self;
        f.debug_struct("RunSpec")
            .field("run_id", run_id)
            .field("instance_id", instance_id)
            .field("space_id", space_id)
            .field("version_id", version_id)
            .field("command", command)
            .field("env", &NamesOnly(env))
            .field("workdir", workdir)
            .field("bundle_path", bundle_path)
            .field("env_path", env_path)
            .field("interpreter_path", interpreter_path)
            .field("space_data_path", space_data_path)
            .field("work_path", work_path)
            .field("output_path", output_path)
            .field("tool_paths", tool_paths)
            .field("limits", limits)
            .field("network", network)
            .field("loopback", loopback)
            .field("timeout", timeout)
            .field("state", state)
            .field("params_file", &params_file.as_ref().map(|_| NotShown))
            .field("image", image)
            .field("volumes", volumes)
            .finish()
    }
}

/// How a run's process ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunEnd {
    /// It exited with code 0.
    Success,
    /// It exited with another code, or was ended by a signal that no
    /// stop request explains.
    Failed,
    TimedOut,
    OomKilled,
    /// Its work copy or output passed its limits while it ran, and the
    /// watch of its trees ended it (C140(2); the `podman` kind only).
    TreeLimit,
    /// A stop ended it: its service manager recorded a clean end with the
    /// signal that ended it (C136(3)). The signal may come from a stop
    /// request or from inside the unit (C137(9)). It says nothing about the
    /// program; who asked for the stop decides what the run's end is.
    Stopped,
    /// Its moving deadline came while it went: the backend stopped it
    /// because the node had not been heard from for the grace (C79,
    /// C101). The Hub records the run lost with the detail `deadline`,
    /// and, as the run is certainly stopped, tries it again by the job's
    /// `retries`.
    Deadline,
}

/// What a backend knows about a run. The four answers of S2A-15.
///
/// An end whose word this release does not know is read as
/// [`RunStatus::EndedUnknown`] with the word as it came, never as an
/// answer that cannot be read (C137(9)): a Hub meeting it records the run
/// lost and names the word.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "state",
    rename_all = "snake_case",
    deny_unknown_fields,
    from = "ReadRunStatus"
)]
pub enum RunStatus {
    /// No result yet, and the run's unit is there.
    Running,
    /// The result was recorded when the unit ended.
    Ended {
        end: RunEnd,
        #[serde(default)]
        exit_code: Option<i32>,
    },
    /// The result was recorded with an end this release does not know:
    /// `end` is the word as it came. Written as `ended`.
    #[serde(rename = "ended")]
    EndedUnknown {
        end: String,
        #[serde(default)]
        exit_code: Option<i32>,
    },
    /// The unit failed before the run's program was started.
    SetupFailed { message: String },
    /// Neither a result nor a unit: the run was lost, for example to a
    /// restart of the host.
    Lost,
}

/// [`RunStatus`] as it is read: an end is any word.
#[derive(Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
enum ReadRunStatus {
    Running,
    Ended {
        end: ReadRunEnd,
        #[serde(default)]
        exit_code: Option<i32>,
    },
    SetupFailed {
        message: String,
    },
    Lost,
}

/// An end as it is read: one this release knows, or any other word.
#[derive(Deserialize)]
#[serde(untagged)]
enum ReadRunEnd {
    Known(RunEnd),
    Other(String),
}

impl From<ReadRunStatus> for RunStatus {
    fn from(read: ReadRunStatus) -> Self {
        match read {
            ReadRunStatus::Running => RunStatus::Running,
            ReadRunStatus::Ended {
                end: ReadRunEnd::Known(end),
                exit_code,
            } => RunStatus::Ended { end, exit_code },
            ReadRunStatus::Ended {
                end: ReadRunEnd::Other(end),
                exit_code,
            } => RunStatus::EndedUnknown { end, exit_code },
            ReadRunStatus::SetupFailed { message } => RunStatus::SetupFailed { message },
            ReadRunStatus::Lost => RunStatus::Lost,
        }
    }
}

/// What became of a run's output directory when the run was finished.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "output", rename_all = "snake_case", deny_unknown_fields)]
pub enum OutputTree {
    /// There was none, or it was not to be kept. It is removed.
    None,
    /// It passed the hand-over check and is now owned by the Hub's user
    /// and read-only.
    Accepted {
        path: PathBuf,
        size: u64,
        files: u64,
    },
    /// It held something an output may not hold. It is removed.
    Refused { reason: String },
    /// It was larger than `limits.output_size` or `limits.output_files`.
    /// It is removed.
    TooLarge { reason: String },
    /// The disk, or the quota of the Hub's user, was full while it was
    /// copied for the Hub. It is removed, and so is what was copied.
    NoSpace { reason: String },
}

/// The answer to `finish_run`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunFinished {
    pub status: RunStatus,
    pub output: OutputTree,
}

/// What the spec hash covers: everything whose change means running
/// instances no longer match what the space wants. Settings that affect only
/// dispatch (limits on instances, timeouts, assignment) are not in it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SpecHashInput<'a> {
    pub plan: &'a Plan,
    pub launch_command: Option<&'a [String]>,
    pub launch_env: &'a BTreeMap<String, String>,
    pub limits: &'a Limits,
    pub network: Network,
    pub identity: Identity,
    pub secrets_revision: u64,
    pub environment_key: &'a str,
    pub interpreter_path: &'a str,
    /// Variables the Hub provides that are the same for every instance of
    /// the space, such as `OPENSEAT_URL`.
    pub provided_env: &'a BTreeMap<String, String>,
    /// The image id the instance runs in (stage 4.3, C125(4)), the same as
    /// the spec's `image`. Left out of the hashed JSON when there is none,
    /// so that the hash of a spec without an image is what it was before
    /// images.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<&'a str>,
    /// The volumes the instance sees (GX-64), the same as the spec's. Left
    /// out of the hashed JSON when there are none, so that the hash of a
    /// spec without volumes is what it was before volumes. The order they
    /// are given in does not matter: [`spec_hash`] sorts them.
    #[serde(skip_serializing_if = "<[VolumeMount]>::is_empty")]
    pub volumes: &'a [VolumeMount],
}

/// The spec hash: SHA-256, as lower-case hexadecimal, over the canonical
/// JSON of the input. Canonical means object keys sorted and no white space.
///
/// The plan's `before_start` is left out: a deployment runs it, and no
/// instance was started with it (EL5).
pub fn spec_hash(input: &SpecHashInput<'_>) -> String {
    let mut volumes = input.volumes.to_vec();
    volumes.sort_by(|a, b| (&a.target, a.volume_id).cmp(&(&b.target, b.volume_id)));
    let plan = Plan {
        before_start: None,
        ..input.plan.clone()
    };
    let input = SpecHashInput {
        plan: &plan,
        volumes: &volumes,
        ..input.clone()
    };
    let value = serde_json::to_value(input).expect("a spec serialises to JSON");
    let mut canonical = Vec::new();
    write_canonical(&value, &mut canonical);
    let digest = Sha256::digest(&canonical);
    let mut hex = String::with_capacity(64);
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex
}

/// Writes JSON with object keys sorted and no white space. The keys are
/// sorted here, not left to the JSON library, whose order depends on a build
/// feature that any dependency can switch on.
fn write_canonical(value: &serde_json::Value, out: &mut Vec<u8>) {
    use serde_json::Value;
    match value {
        Value::Array(items) => {
            out.push(b'[');
            for (n, item) in items.iter().enumerate() {
                if n > 0 {
                    out.push(b',');
                }
                write_canonical(item, out);
            }
            out.push(b']');
        }
        Value::Object(map) => {
            let mut entries: Vec<_> = map.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            out.push(b'{');
            for (n, (key, item)) in entries.into_iter().enumerate() {
                if n > 0 {
                    out.push(b',');
                }
                out.extend(serde_json::to_vec(key).expect("a string serialises"));
                out.push(b':');
                write_canonical(item, out);
            }
            out.push(b'}');
        }
        scalar => out.extend(serde_json::to_vec(scalar).expect("a scalar serialises")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An end this release does not know is read with its word, and
    /// written back the same; a known end is read as itself (C137(9)).
    #[test]
    fn an_end_of_a_later_release_is_read_with_its_word() {
        let read: RunStatus =
            serde_json::from_str(r#"{"state":"ended","end":"frozen","exit_code":4}"#)
                .expect("an unknown end is read");
        assert_eq!(
            read,
            RunStatus::EndedUnknown {
                end: "frozen".to_owned(),
                exit_code: Some(4)
            }
        );
        let written = serde_json::to_string(&read).expect("written");
        assert_eq!(written, r#"{"state":"ended","end":"frozen","exit_code":4}"#);
        let known: RunStatus =
            serde_json::from_str(r#"{"state":"ended","end":"stopped"}"#).expect("read");
        assert_eq!(
            known,
            RunStatus::Ended {
                end: RunEnd::Stopped,
                exit_code: None
            }
        );
        let finished: RunFinished = serde_json::from_str(
            r#"{"status":{"state":"ended","end":"frozen"},"output":{"output":"none"}}"#,
        )
        .expect("a finish with an unknown end is read");
        assert!(matches!(finished.status, RunStatus::EndedUnknown { .. }));
        // What is not an end at all is still refused.
        assert!(serde_json::from_str::<RunStatus>(r#"{"state":"ended","end":3}"#).is_err());
        assert!(
            serde_json::from_str::<RunStatus>(r#"{"state":"ended","end":"x","more":1}"#).is_err()
        );
    }
    use crate::plan::*;
    use crate::settings::SpaceSettings;
    use crate::units::Duration;

    fn plan() -> Plan {
        Plan {
            health: None,
            warmup: None,
            build: Vec::new(),
            before_start: None,
            plan_version: PLAN_VERSION,
            slot_unit: SlotUnit::Session,
            environment: EnvironmentPlan::PythonUv {
                lockfile: "uv.lock".into(),
                python: Some(">=3.12".into()),
            },
            launch: LaunchPlan {
                command: vec!["{env}/bin/shiny".into(), "run".into()],
                listen: Listen::UnixSocket,
                env: BTreeMap::new(),
                workdir: "{bundle}".into(),
            },
            readiness: Readiness::HttpGet {
                path: "/".into(),
                expect_status: vec![200],
                interval: Duration::from_secs(1),
                timeout: None,
            },
            routing: Routing::new(true),
            defaults: SpaceSettings::default(),
        }
    }

    struct Parts {
        plan: Plan,
        command: Option<Vec<String>>,
        env: BTreeMap<String, String>,
        limits: Limits,
        provided: BTreeMap<String, String>,
        secrets_revision: u64,
        environment_key: String,
        image: Option<String>,
        volumes: Vec<VolumeMount>,
    }

    type Change = Box<dyn Fn(&mut Parts)>;

    impl Parts {
        fn new() -> Self {
            Self {
                plan: plan(),
                command: None,
                env: BTreeMap::new(),
                limits: Limits {
                    cpu: 1.0,
                    memory: ByteSize::from_gib(2),
                    pids: 256,
                },
                provided: BTreeMap::new(),
                secrets_revision: 0,
                environment_key: "k1".into(),
                image: None,
                volumes: Vec::new(),
            }
        }

        fn hash(&self) -> String {
            spec_hash(&SpecHashInput {
                plan: &self.plan,
                launch_command: self.command.as_deref(),
                launch_env: &self.env,
                limits: &self.limits,
                network: Network::Allow,
                identity: Identity::Header,
                secrets_revision: self.secrets_revision,
                environment_key: &self.environment_key,
                interpreter_path: "/usr/bin/python3.13",
                provided_env: &self.provided,
                image: self.image.as_deref(),
                volumes: &self.volumes,
            })
        }
    }

    #[test]
    fn the_hash_is_stable() {
        let hash = Parts::new().hash();
        assert_eq!(hash.len(), 64);
        assert_eq!(hash, Parts::new().hash());
        // A change to this value means every running instance of every
        // space would be replaced on upgrade. Change it only on purpose.
        assert_eq!(
            hash,
            "6fccdf7322f2a580c9ce947045ea21533657dbfc8e82a512578311c0176e6d1d"
        );
    }

    /// Hashes of specs without an image, computed before the image became
    /// part of the hash (C125(4)): an upgrade replaces no instance of a
    /// kind without images.
    #[test]
    fn a_spec_without_an_image_hashes_as_before() {
        let mut other = Parts::new();
        other.command = Some(vec!["python".into(), "app.py".into()]);
        other.env.insert("A".into(), "1".into());
        other
            .provided
            .insert("OPENSEAT_URL".into(), "https://a.example".into());
        other.secrets_revision = 7;
        other.environment_key = "e".repeat(64);
        for (parts, pinned) in [
            (
                Parts::new(),
                "6fccdf7322f2a580c9ce947045ea21533657dbfc8e82a512578311c0176e6d1d",
            ),
            (
                other,
                "fd041c888ed0ccdd08b8a81816bcf9194daba38bd84f8be7e43b1fa674747f5a",
            ),
        ] {
            assert_eq!(parts.hash(), pinned);
        }
    }

    /// The image is part of the hash (C125(4)): an instance whose version
    /// moves to another image is replaced, also when the environment key
    /// did not change. Two images give two hashes, and an image differs
    /// from none, also an empty id.
    #[test]
    fn the_image_is_part_of_the_hash() {
        let none = Parts::new().hash();
        let on = |image: &str| {
            let mut parts = Parts::new();
            parts.image = Some(image.to_owned());
            parts.hash()
        };
        let a = on(&"aa".repeat(32));
        assert_ne!(a, none);
        assert_ne!(a, on(&"bb".repeat(32)));
        assert_ne!(on(""), none);
        assert_eq!(a, on(&"aa".repeat(32)));
    }

    #[test]
    fn each_covered_part_changes_the_hash() {
        let base = Parts::new().hash();
        let changes: Vec<Change> = vec![
            Box::new(|p| p.plan.launch.command.push("--reload".into())),
            Box::new(|p| p.command = Some(vec!["python".into()])),
            Box::new(|p| {
                p.env.insert("A".into(), "1".into());
            }),
            Box::new(|p| p.limits.memory = ByteSize::from_gib(4)),
            Box::new(|p| p.secrets_revision = 1),
            Box::new(|p| p.environment_key = "k2".into()),
            Box::new(|p| p.image = Some("aa".repeat(32))),
            Box::new(|p| {
                p.provided
                    .insert("OPENSEAT_URL".into(), "https://a.example".into());
            }),
        ];
        for (n, change) in changes.iter().enumerate() {
            let mut parts = Parts::new();
            change(&mut parts);
            assert_ne!(parts.hash(), base, "case {n}");
        }
    }

    /// A deployment runs `before_start` and no instance is started with it
    /// (EL5).
    #[test]
    fn a_change_of_before_start_alone_does_not_change_the_hash() {
        let base = Parts::new().hash();
        let mut parts = Parts::new();
        for command in ["Hello.Release.migrate", "Hello.Release.other"] {
            parts.plan.before_start = Some(vec!["eval".into(), command.into()]);
            assert_eq!(parts.hash(), base, "{command}");
        }
    }

    fn recorded_instance() -> InstanceSpec {
        let instance: InstanceId = "abcdefgh2345".parse().unwrap();
        let space: SpaceId = "0193a5b0-0000-7000-8000-0000000000a1".parse().unwrap();
        let version: VersionId = "0193a5b0-0000-7000-8000-0000000000b2".parse().unwrap();
        InstanceSpec {
            instance_id: instance.clone(),
            space_id: space,
            version_id: version,
            command: vec!["/data/envs/k/bin/python".into(), "app.py".into()],
            env: BTreeMap::from([("PORT_SOCKET".into(), "/run/s".into())]),
            workdir: "/data/bundles/s/b".into(),
            bundle_path: "/data/bundles/s/b".into(),
            env_path: "/data/envs/k".into(),
            interpreter_path: "/usr/bin/python3.12".into(),
            space_data_path: "/data/spaces/s/data".into(),
            limits: Limits {
                cpu: 1.0,
                memory: ByteSize::from_gib(2),
                pids: 256,
            },
            network: Network::Deny,
            metadata: InstanceMetadata {
                instance_id: instance,
                space_id: space,
                version_id: version,
                spec_hash: "ab".repeat(32),
                started_at: 1_800_000_000_000,
                user_id: None,
            },
            image: None,
            volumes: Vec::new(),
        }
    }

    fn recorded_run() -> RunSpec {
        let instance = recorded_instance();
        RunSpec {
            run_id: "0193a5b0-0000-7000-8000-0000000000c3".parse().unwrap(),
            instance_id: instance.instance_id,
            space_id: instance.space_id,
            version_id: instance.version_id,
            command: vec!["quarto".into(), "render".into()],
            env: BTreeMap::new(),
            workdir: "/data/runs/r/work".into(),
            bundle_path: "/data/bundles/s/b".into(),
            env_path: None,
            interpreter_path: None,
            space_data_path: "/data/spaces/s/data".into(),
            work_path: Some("/data/runs/r/work".into()),
            output_path: Some("/data/runs/r/output".into()),
            tool_paths: vec!["/opt/quarto/bin".into()],
            limits: instance.limits,
            network: Network::Allow,
            loopback: true,
            timeout: Duration::from_secs(600),
            state: Some("cd".repeat(32)),
            params_file: Some("{\"n\":1}".into()),
            image: None,
            volumes: Vec::new(),
        }
    }

    /// What is started can be printed: the names of its variables are shown,
    /// and no value is, nor what a person entered for a run.
    #[test]
    fn a_spec_prints_the_names_of_its_variables_and_no_value() {
        let env = BTreeMap::from([("DB_URL".to_owned(), "opened-secret".to_owned())]);
        let instance = InstanceSpec {
            env: env.clone(),
            ..recorded_instance()
        };
        let run = RunSpec {
            env,
            params_file: Some(r#"{"n":"opened-param"}"#.into()),
            ..recorded_run()
        };
        for text in [
            format!("{instance:?} {instance:#?}"),
            format!("{run:?} {run:#?}"),
        ] {
            assert!(text.contains("DB_URL"), "{text}");
            assert!(!text.contains("opened-"), "{text}");
        }
    }

    /// The specs of an instance and of a run as stage 3d wrote them
    /// (piece 4.3-D): a spec without an image is written as before, byte
    /// for byte, so that what a backend stored with an instance reads the
    /// same.
    #[test]
    fn a_spec_without_an_image_serialises_as_before() {
        assert_eq!(
            serde_json::to_string(&recorded_instance()).unwrap(),
            r#"{"instance_id":"abcdefgh2345","space_id":"0193a5b0-0000-7000-8000-0000000000a1","version_id":"0193a5b0-0000-7000-8000-0000000000b2","command":["/data/envs/k/bin/python","app.py"],"env":{"PORT_SOCKET":"/run/s"},"workdir":"/data/bundles/s/b","bundle_path":"/data/bundles/s/b","env_path":"/data/envs/k","interpreter_path":"/usr/bin/python3.12","space_data_path":"/data/spaces/s/data","limits":{"cpu":1.0,"memory":"2GiB","pids":256},"network":"deny","metadata":{"instance_id":"abcdefgh2345","space_id":"0193a5b0-0000-7000-8000-0000000000a1","version_id":"0193a5b0-0000-7000-8000-0000000000b2","spec_hash":"abababababababababababababababababababababababababababababababab","started_at":1800000000000}}"#
        );
        assert_eq!(
            serde_json::to_string(&recorded_run()).unwrap(),
            r#"{"run_id":"0193a5b0-0000-7000-8000-0000000000c3","instance_id":"abcdefgh2345","space_id":"0193a5b0-0000-7000-8000-0000000000a1","version_id":"0193a5b0-0000-7000-8000-0000000000b2","command":["quarto","render"],"env":{},"workdir":"/data/runs/r/work","bundle_path":"/data/bundles/s/b","env_path":null,"interpreter_path":null,"space_data_path":"/data/spaces/s/data","work_path":"/data/runs/r/work","output_path":"/data/runs/r/output","tool_paths":["/opt/quarto/bin"],"limits":{"cpu":1.0,"memory":"2GiB","pids":256},"network":"allow","loopback":true,"timeout":"10m","state":"cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd","params_file":"{\"n\":1}"}"#
        );
    }

    #[test]
    fn a_spec_with_an_image_names_it_and_reads_back() {
        let spec = InstanceSpec {
            image: Some("sha256:0123".into()),
            ..recorded_instance()
        };
        let text = serde_json::to_string(&spec).unwrap();
        assert!(text.ends_with(",\"image\":\"sha256:0123\"}"), "{text}");
        assert_eq!(serde_json::from_str::<InstanceSpec>(&text).unwrap(), spec);
        let run = RunSpec {
            image: Some("sha256:0123".into()),
            ..recorded_run()
        };
        let text = serde_json::to_string(&run).unwrap();
        assert_eq!(serde_json::from_str::<RunSpec>(&text).unwrap(), run);
        // What stage 3d wrote reads back without one.
        let old = serde_json::to_string(&recorded_instance()).unwrap();
        assert_eq!(
            serde_json::from_str::<InstanceSpec>(&old).unwrap().image,
            None
        );
    }

    /// A Python, an R, a Rust and an image spec.
    fn parts_of_every_kind() -> [(&'static str, Parts); 4] {
        let mut r = Parts::new();
        r.plan.environment = EnvironmentPlan::RRenv {
            lockfile: "renv.lock".into(),
            r: Some("4.4".into()),
        };
        let mut rust = Parts::new();
        rust.plan.environment = EnvironmentPlan::RustCargo {
            lockfile: RUST_LOCKFILE.into(),
            package: None,
            bin: "app".into(),
            features: Vec::new(),
            default_features: true,
            profile: "release".into(),
            rust: None,
            vendor: None,
        };
        let mut image = Parts::new();
        image.image = Some("aa".repeat(32));
        [
            ("python", Parts::new()),
            ("r", r),
            ("rust", rust),
            ("image", image),
        ]
    }

    /// The hash of a run's spec as it is written.
    fn written_hash(run: &RunSpec) -> String {
        Sha256::digest(serde_json::to_vec(run).unwrap())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    /// Hashes written down before volumes became part of a spec (G-1,
    /// GX-64): an upgrade replaces no instance of a space without one.
    #[test]
    fn the_hashes_of_specs_without_volumes_are_the_ones_of_before() {
        let pinned = [
            "6fccdf7322f2a580c9ce947045ea21533657dbfc8e82a512578311c0176e6d1d",
            "a7d8c6d579d0b6e5f7ee520d11417f6297f819b8a846c4cc32b77e6a1734b01e",
            "0277261637cb358d033db88609537e41b94a8a2941b2d198a17e4fd4d61430ef",
            "ef2aa1e025bb2188ba6f785ad4bc9627e41dc389ca33208a4d882729848d4565",
        ];
        for ((kind, parts), pinned) in parts_of_every_kind().iter().zip(pinned) {
            assert_eq!(parts.hash(), pinned, "{kind}");
        }
        assert_eq!(
            written_hash(&recorded_run()),
            "fc790dedd18fb8d5b6256e7389e5b54488a9b3c8b97df5731ff97f05cc23d62e"
        );
        for json in [
            serde_json::to_string(&recorded_instance()).unwrap(),
            serde_json::to_string(&recorded_run()).unwrap(),
        ] {
            assert!(!json.contains("\"volumes\""), "{json}");
        }
        assert!(
            serde_json::from_str::<InstanceSpec>(
                &serde_json::to_string(&recorded_instance()).unwrap()
            )
            .unwrap()
            .volumes
            .is_empty()
        );
    }

    fn mount(id: u8, target: &str, read_only: bool) -> VolumeMount {
        VolumeMount {
            volume_id: format!("0193a5b0-0000-7000-8000-0000000000{id:02x}")
                .parse()
                .unwrap(),
            target: target.into(),
            read_only,
        }
    }

    /// Every part of a mount is part of the hash (GX-64); the order the
    /// mounts are given in is not.
    #[test]
    fn the_mounts_are_part_of_the_hash_in_no_order() {
        let of = |volumes: Vec<VolumeMount>| {
            let mut parts = Parts::new();
            parts.volumes = volumes;
            parts.hash()
        };
        let one = mount(1, "/mnt/shared", false);
        let two = mount(2, "/mnt/other", true);
        let hashes = [
            of(Vec::new()),
            of(vec![one.clone()]),
            of(vec![mount(2, "/mnt/shared", false)]),
            of(vec![mount(1, "/mnt/moved", false)]),
            of(vec![mount(1, "/mnt/shared", true)]),
            of(vec![one.clone(), two.clone()]),
        ];
        let distinct: std::collections::BTreeSet<&String> = hashes.iter().collect();
        assert_eq!(distinct.len(), hashes.len(), "{hashes:?}");
        assert_eq!(of(vec![one.clone(), two.clone()]), of(vec![two, one]));
    }

    #[test]
    fn a_spec_with_volumes_names_them_and_reads_back() {
        let spec = InstanceSpec {
            volumes: vec![mount(1, "/mnt/shared", true)],
            ..recorded_instance()
        };
        let text = serde_json::to_string(&spec).unwrap();
        assert!(
            text.ends_with(
                r#","volumes":[{"volume_id":"0193a5b0-0000-7000-8000-000000000001","target":"/mnt/shared","read_only":true}]}"#
            ),
            "{text}"
        );
        assert_eq!(serde_json::from_str::<InstanceSpec>(&text).unwrap(), spec);
        let run = RunSpec {
            volumes: spec.volumes,
            ..recorded_run()
        };
        let text = serde_json::to_string(&run).unwrap();
        assert_eq!(serde_json::from_str::<RunSpec>(&text).unwrap(), run);
        // A mount takes nothing else, such as a source.
        assert!(
            serde_json::from_str::<VolumeMount>(
                r#"{"volume_id":"0193a5b0-0000-7000-8000-000000000001","target":"/mnt/a","read_only":true,"source":"/etc"}"#
            )
            .is_err()
        );
    }

    #[test]
    fn a_mount_target_is_under_mnt() {
        for good in ["/mnt/a", "/mnt/a/b/c/d", "/mnt/x.y_z-1"] {
            assert_eq!(check_mount_target(Path::new(good)), Ok(()), "{good}");
        }
        let long = format!("/mnt/{}", "a".repeat(256));
        for bad in [
            "",
            "/",
            "/mnt",
            "/mnt/",
            "/mnt/.",
            "/mnt/.a",
            "/mnt/a/.b",
            "/mnt/../x",
            "/mnt/a/..",
            "/mnt/a/b/c/d/e",
            "/mnt/A",
            "/etc",
            "/mntx/a",
            "mnt/a",
            "/mnt/a\n",
            "/mnt/a\0",
            "/mnt/a b",
            "/mnt/a:b",
            "/mnt/ä",
            "/mnt//a",
            "//mnt/a",
            "/mnt/a/",
            // Where the Hub's own things are, should `/mnt` be a link.
            "/mnt/openseat",
            // Of `/run/openseat-ctr` and of `/var/lib/openseat-podman`.
            "/mnt/openseat-ctr",
            "/mnt/openseat-podman",
            "/mnt/shim",
            "/mnt/a/openseat/b",
            &long,
        ] {
            assert!(check_mount_target(Path::new(bad)).is_err(), "{bad:?}");
        }
        use std::os::unix::ffi::OsStrExt;
        let not_text = Path::new(std::ffi::OsStr::from_bytes(b"/mnt/\xff"));
        assert!(check_mount_target(not_text).is_err());

        // The mounts of one space together.
        let mounts = |targets: &[&str]| -> Vec<VolumeMount> {
            (1..)
                .zip(targets)
                .map(|(n, t)| mount(n, t, false))
                .collect()
        };
        let eight = [
            "/mnt/a", "/mnt/b", "/mnt/c", "/mnt/d", "/mnt/e", "/mnt/f", "/mnt/g", "/mnt/h",
        ];
        assert_eq!(check_volume_mounts(&[]), Ok(()));
        assert_eq!(check_volume_mounts(&mounts(&eight)), Ok(()));
        assert_eq!(check_volume_mounts(&mounts(&["/mnt/a", "/mnt/ab"])), Ok(()));
        let mut nine = eight.to_vec();
        nine.push("/mnt/i");
        for (refused, part) in [
            (mounts(&["/mnt/a", "/mnt/a"]), "two volumes"),
            (mounts(&["/mnt/a", "/mnt/a/b"]), "inside"),
            (mounts(&["/mnt/a/b", "/mnt/a"]), "inside"),
            (mounts(&["/etc"]), "under `/mnt`"),
            (
                vec![mount(1, "/mnt/a", false), mount(1, "/mnt/b", true)],
                "mounted twice",
            ),
        ] {
            match check_volume_mounts(&refused).unwrap_err() {
                VolumeMountsError::Target(message) => {
                    assert!(message.contains(part), "`{part}` in: {message}");
                }
                other => panic!("{other:?}"),
            }
        }
        assert!(matches!(
            check_volume_mounts(&mounts(&nine)),
            Err(VolumeMountsError::TooMany(message)) if message.contains("at most 8")
        ));

        // Beside the directories of the Hub and of its programs.
        let beside = |target: &str, own: &str| {
            check_targets_beside(
                &mounts(&["/mnt/z", target]),
                &["/var/lib/other".into(), own.into()],
            )
        };
        for (target, own) in [
            ("/mnt/data", "/mnt/data"),
            ("/mnt/data", "/mnt/data/openseat"),
            ("/mnt/data/openseat/x", "/mnt/data/openseat"),
            ("/mnt/data", "/mnt/other/../data/./x"),
        ] {
            let message = beside(target, own).unwrap_err().to_string();
            assert!(message.contains(&format!("`{target}` meets")), "{message}");
        }
        assert_eq!(beside("/mnt/data", "/mnt/data2"), Ok(()));
        assert_eq!(beside("/mnt/data", "/var/lib/openseat"), Ok(()));
    }

    #[test]
    fn the_order_of_variables_does_not_matter() {
        let mut a = Parts::new();
        a.env.insert("A".into(), "1".into());
        a.env.insert("B".into(), "2".into());
        let mut b = Parts::new();
        b.env.insert("B".into(), "2".into());
        b.env.insert("A".into(), "1".into());
        assert_eq!(a.hash(), b.hash());
    }
}
