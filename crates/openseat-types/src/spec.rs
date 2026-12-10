//! The spec an instance is started from, and the hash that decides when
//! running instances are replaced.

use crate::id::{InstanceId, RunId, SpaceId, UserId, VersionId};
use crate::plan::Plan;
use crate::settings::{Identity, Network};
use crate::units::{ByteSize, Duration};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::PathBuf;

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

/// Everything a backend needs to start one instance. Placeholders are
/// already replaced.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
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
}

/// The most a run may write to its log by default, in bytes (the runner's
/// `runs.log_limit`): a run that writes more is stopped and its log cut.
/// The kinds that keep a run's log themselves cut it a little above it
/// (C139(3)).
pub const RUN_LOG_LIMIT: u64 = 64 * 1024 * 1024;

/// Everything a backend needs to start one run of a job. Placeholders are
/// already replaced. A run has an instance id of its own: its unit, its
/// runtime directory and its log are named by it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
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
}

/// The spec hash: SHA-256, as lower-case hexadecimal, over the canonical
/// JSON of the input. Canonical means object keys sorted and no white space.
pub fn spec_hash(input: &SpecHashInput<'_>) -> String {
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
