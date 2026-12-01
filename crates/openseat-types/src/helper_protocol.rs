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
use crate::id::{BuildId, InstanceId, SpaceId};
use crate::paths::{Layout, build_unit, instance_unit};
use crate::settings::Network;
use crate::spec::Limits;
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

/// The version of this format.
pub const PROTOCOL_VERSION: u32 = 1;

/// The largest frame accepted, in bytes of JSON.
pub const MAX_FRAME: usize = 1024 * 1024;

/// Where the helper listens.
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
        interpreter_path: PathBuf,
        command: Vec<String>,
        workdir: PathBuf,
        limits: Limits,
        network: Network,
        /// The file the unit's environment is loaded from. Secrets are in
        /// it, so they are in no unit property.
        env_file: PathBuf,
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
    /// Establish which protections this host really provides: the helper
    /// starts short-lived probe units, in the sandbox of an instance and
    /// of a build, that attempt the forbidden actions. Takes no value: it
    /// is written with braces so that a message with any field is refused.
    Probe {},
}

/// What a probe was the sandbox of.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeScope {
    Instances,
    Builds,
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
}

/// The longest argument list and argument accepted.
const MAX_ARGS: usize = 256;
const MAX_ARG_BYTES: usize = 8 * 1024;

fn is_environment_key(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Whether a path is absolute and has no `.` or `..` part, so that
/// comparing it by its parts means what it says.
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

/// Whether a unit name is one of the Hub's: an instance's or a build's.
pub fn is_hub_unit(unit: &str) -> bool {
    let instance = unit
        .strip_prefix("openseat-i-")
        .and_then(|rest| rest.strip_suffix(".service"))
        .and_then(|id| id.parse::<InstanceId>().ok())
        .is_some_and(|id| instance_unit(&id) == unit);
    let build = unit
        .strip_prefix("openseat-b-")
        .and_then(|rest| rest.strip_suffix(".service"))
        .and_then(|id| id.parse::<BuildId>().ok())
        .is_some_and(|id| build_unit(id) == unit);
    instance || build
}

impl Operation {
    /// The operation's name, as it is written in a message.
    pub fn name(&self) -> &'static str {
        match self {
            Operation::StartInstance { .. } => "start_instance",
            Operation::StartBuild { .. } => "start_build",
            Operation::Stop { .. } => "stop",
            Operation::List => "list",
            Operation::UnitStatus { .. } => "unit_status",
            Operation::PrepareSpace { .. } => "prepare_space",
            Operation::RemoveSpace { .. } => "remove_space",
            Operation::PrepareBuild { .. } => "prepare_build",
            Operation::RemoveBuild { .. } => "remove_build",
            Operation::FinishBuild { .. } => "finish_build",
            Operation::Probe {} => "probe",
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
            } => {
                let bundles = layout.data_dir().join("bundles").join(space_id.to_string());
                if !is_within(bundle_path, &bundles) || bundle_path == &bundles {
                    return Err("the bundle path is not a bundle of this space".to_owned());
                }
                let env_key = env_path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if !is_environment_key(env_key) || *env_path != layout.environment(env_key) {
                    return Err("the environment path is not an environment directory".to_owned());
                }
                interpreter(interpreter_path)?;
                if !is_within(workdir, bundle_path) {
                    return Err("the working directory is not inside the bundle".to_owned());
                }
                if *env_file != layout.instance_run_dir(instance_id).join(ENV_FILE_NAME) {
                    return Err(
                        "the environment file is not in the instance's runtime directory"
                            .to_owned(),
                    );
                }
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
                let max = &ctx.max_limits;
                let cpu_ok = limits.cpu.is_finite() && limits.cpu > 0.0 && limits.cpu <= max.cpu;
                let memory_ok = limits.memory.as_bytes() > 0
                    && limits.memory.as_bytes() <= max.memory.as_bytes();
                let pids_ok = limits.pids > 0 && limits.pids <= max.pids;
                if !(cpu_ok && memory_ok && pids_ok) {
                    return Err("the limits are not within the operator's `[limits]`".to_owned());
                }
                Ok(())
            }
            Operation::StartBuild {
                build_id,
                lockfile,
                interpreter_path,
                environment_key,
                procedure: _,
                proxy_port,
            } => {
                key(environment_key)?;
                interpreter(interpreter_path)?;
                if !is_within(lockfile, &layout.build(*build_id).join("project")) {
                    return Err("the lockfile is not in the build's project directory".to_owned());
                }
                if *proxy_port < 1024 {
                    return Err("the proxy port is not an unprivileged port".to_owned());
                }
                Ok(())
            }
            Operation::Stop { unit, grace_ms } => {
                if !is_hub_unit(unit) {
                    return Err("the unit is not one of the Hub's".to_owned());
                }
                if *grace_ms > 24 * 60 * 60 * 1000 {
                    return Err("the grace period is longer than a day".to_owned());
                }
                Ok(())
            }
            Operation::UnitStatus { unit } => {
                if is_hub_unit(unit) {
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
            // Ids are checked by their types when the message is read.
            Operation::List
            | Operation::Probe {}
            | Operation::PrepareSpace { .. }
            | Operation::RemoveSpace { .. } => Ok(()),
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
    }

    impl Start {
        fn new() -> Self {
            let instance: InstanceId = "abcdefghijkl".parse().unwrap();
            let space = SpaceId::new();
            let bundle = PathBuf::from(format!("/var/lib/openseat/bundles/{space}/b1"));
            Self {
                env_file: PathBuf::from("/run/openseat/i/abcdefghijkl/env"),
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
                interpreter_path: self.interpreter.clone(),
                command: self.command.clone(),
                workdir: self.workdir.clone(),
                limits: self.limits.clone(),
                network: Network::Deny,
                env_file: self.env_file.clone(),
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
        assert!(is_hub_unit("openseat-i-abcdefghijkl.service"));
        assert!(is_hub_unit(&build_unit(build)));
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
    fn a_build_is_checked() {
        let build_id = BuildId::new();
        let good = |change: &dyn Fn(&mut Operation)| {
            let mut op = Operation::StartBuild {
                build_id,
                lockfile: format!("/var/lib/openseat/builds/{build_id}/project/uv.lock").into(),
                interpreter_path: "/opt/python/3.13.1/bin/python3".into(),
                environment_key: "b".repeat(64),
                procedure: Procedure::PythonUvLock,
                proxy_port: 40123,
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
}
