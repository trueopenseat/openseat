//! The plan: what a content type returns for a bundle, stored with each
//! version. Starting an instance reads the stored plan and never evaluates a
//! script again.

use crate::error::{Error, ErrorCode, Result};
use crate::settings::SpaceSettings;
use crate::units::Duration;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The plan version this release writes. A Hub starts instances from plans
/// written by any earlier release.
pub const PLAN_VERSION: u32 = 1;

/// What occupies a slot of an instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlotUnit {
    /// A browser session, from its first request until it closes.
    Session,
    /// A request in flight, or an open WebSocket.
    Request,
}

/// The environment a version runs in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum EnvironmentPlan {
    /// A Python environment restored by uv from `uv.lock` or `pylock.toml`.
    PythonUv {
        lockfile: String,
        /// A version constraint. `None`: the lockfile's `requires-python`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        python: Option<String>,
    },
    /// An R library restored by renv from `renv.lock`.
    RRenv {
        lockfile: String,
        /// A version. `None`: the version recorded in the lockfile.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        r: Option<String>,
    },
}

/// Where an instance listens.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Listen {
    UnixSocket,
}

/// How an instance is started. Texts may contain placeholders.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaunchPlan {
    pub command: Vec<String>,
    pub listen: Listen,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default = "default_workdir")]
    pub workdir: String,
}

fn default_workdir() -> String {
    "{bundle}".to_owned()
}

/// How the Hub learns that an instance is ready.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Readiness {
    HttpGet {
        path: String,
        expect_status: Vec<u16>,
        interval: Duration,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout: Option<Duration>,
    },
}

/// What the proxy must support for the type.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Routing {
    pub websocket: bool,
    /// Whether the proxy removes the path prefix of the space's address
    /// before it asks the application, where spaces are served under a
    /// prefix. A plan of an earlier release has no such field and means
    /// true; the field is left out when true, so that such a plan keeps
    /// its spec hash.
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub strip_prefix: bool,
    /// Whether the type works under a path prefix at all. A type that
    /// does not cannot be deployed where spaces are served under one; the
    /// deployment fails with `plan.mode_unsupported`.
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub path_prefix: bool,
}

impl Routing {
    /// The routing of a type that works under a prefix, with the prefix
    /// removed.
    pub const fn new(websocket: bool) -> Self {
        Self {
            websocket,
            strip_prefix: true,
            path_prefix: true,
        }
    }
}

const fn yes() -> bool {
    true
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_true(value: &bool) -> bool {
    *value
}

/// The plan of a service.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub plan_version: u32,
    pub slot_unit: SlotUnit,
    pub environment: EnvironmentPlan,
    pub launch: LaunchPlan,
    pub readiness: Readiness,
    pub routing: Routing,
    /// The content type's defaults for space settings.
    #[serde(default)]
    pub defaults: SpaceSettings,
}

impl Plan {
    /// Checks what a script could get wrong. A malformed plan fails the
    /// deployment in its plan phase, not a later start.
    pub fn validate(&self) -> Result<()> {
        let bad = |message: String| Error::new(ErrorCode::PlanScriptError, message);
        if self.plan_version != PLAN_VERSION {
            return Err(bad(format!(
                "plan_version is {}, expected {PLAN_VERSION}",
                self.plan_version
            )));
        }
        if self.launch.command.is_empty() || self.launch.command[0].is_empty() {
            return Err(bad("the launch command is empty".to_owned()));
        }
        let Readiness::HttpGet {
            path,
            expect_status,
            interval,
            timeout,
        } = &self.readiness;
        if !path.starts_with('/') {
            return Err(bad(format!(
                "the readiness path `{path}` does not start with `/`"
            )));
        }
        if expect_status.is_empty() || expect_status.iter().any(|s| !(100..600).contains(s)) {
            return Err(bad(
                "the readiness check needs at least one status between 100 and 599".to_owned(),
            ));
        }
        if interval.as_millis() == 0 || timeout.is_some_and(|t| t.as_millis() == 0) {
            return Err(bad(
                "the readiness interval and timeout must be greater than zero".to_owned(),
            ));
        }
        // Every placeholder must be known, whatever its value will be.
        let probe = Placeholders::probe();
        for text in self.texts() {
            probe.substitute(text)?;
        }
        Ok(())
    }

    fn texts(&self) -> impl Iterator<Item = &String> {
        self.launch
            .command
            .iter()
            .chain(self.launch.env.values())
            .chain(std::iter::once(&self.launch.workdir))
    }
}

/// Where a run's working directory is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Workdir {
    /// The bundle, which is read-only.
    #[default]
    Bundle,
    /// A writable copy of the bundle, made for the run and removed after
    /// it.
    Copy,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// How a run is started. Texts may contain placeholders.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunPlan {
    pub command: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub workdir: Workdir,
    /// Whether the run has a loopback interface of its own. It reaches
    /// nothing outside the run. Unstable part of the interface.
    #[serde(default, skip_serializing_if = "is_false")]
    pub loopback: bool,
}

/// That a run's output directory is published.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutputsPlan {
    /// The file a directory path serves. `None`: `index.html` if present,
    /// otherwise the single HTML file at the top of the output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<String>,
}

/// Marks a stored plan as a job's. A service's plan has no `kind`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobMark {
    #[default]
    Job,
}

/// The plan of a job.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobPlan {
    pub kind: JobMark,
    pub plan_version: u32,
    /// `None`: the job has no restored environment.
    pub environment: Option<EnvironmentPlan>,
    pub run: RunPlan,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outputs: Option<OutputsPlan>,
    /// Whether a deployment runs the job before the version becomes
    /// active.
    #[serde(default)]
    pub run_on_deploy: bool,
    /// The content type's defaults for space settings.
    #[serde(default)]
    pub defaults: SpaceSettings,
}

/// Whether `path` is a relative path of plain parts: no `..`, no `.`, no
/// empty part, no backslash and no control character.
pub fn is_plain_relative(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 1024
        && !path.chars().any(|c| c == '\\' || c.is_control())
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

impl JobPlan {
    /// Checks what a script could get wrong.
    pub fn validate(&self) -> Result<()> {
        let bad = |message: String| Error::new(ErrorCode::PlanScriptError, message);
        if self.plan_version != PLAN_VERSION {
            return Err(bad(format!(
                "plan_version is {}, expected {PLAN_VERSION}",
                self.plan_version
            )));
        }
        if self.run.command.is_empty() || self.run.command[0].is_empty() {
            return Err(bad("the run command is empty".to_owned()));
        }
        // One name, not a path: the index is looked for in the directory
        // that was asked for, as `index.html` is.
        if let Some(index) = self.outputs.as_ref().and_then(|o| o.index.as_ref())
            && (!is_plain_relative(index) || index.contains('/'))
        {
            return Err(bad(format!(
                "the index `{}` is not the name of a file; it names a file at the top of the \
                 output, without `/`",
                index.escape_default()
            )));
        }
        if self.run_on_deploy && self.outputs.is_none() {
            return Err(bad(
                "`run_on_deploy` is set, but the plan declares no outputs".to_owned(),
            ));
        }
        let mut probe = Placeholders::probe_job();
        // `{r}` has a value only where the environment is R.
        if !matches!(self.environment, Some(EnvironmentPlan::RRenv { .. })) {
            probe.r = None;
        }
        for text in self.run.command.iter().chain(self.run.env.values()) {
            if self.environment.is_none() && text.replace("{{", "").contains("{env}") {
                return Err(bad(format!(
                    "`{text}` uses `{{env}}`, but the plan has no environment"
                )));
            }
            probe.substitute(text)?;
        }
        Ok(())
    }

    /// The names of the tools the plan's texts use.
    pub fn tools(&self) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        for text in self.run.command.iter().chain(self.run.env.values()) {
            let mut rest = text.replace("{{", "");
            while let Some(at) = rest.find("{tool:") {
                let tail = rest[at + "{tool:".len()..].to_owned();
                let Some(end) = tail.find('}') else { break };
                let name = &tail[..end];
                if !names.iter().any(|n| n == name) {
                    names.push(name.to_owned());
                }
                rest = tail[end + 1..].to_owned();
            }
        }
        names
    }
}

/// The plan stored with a version: a service's or a job's.
///
/// A service's plan is stored as stage 1 stored it, without a `kind`, so
/// that every plan an earlier release wrote is still read.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum VersionPlan {
    Job(JobPlan),
    Service(Plan),
}

impl From<Plan> for VersionPlan {
    fn from(plan: Plan) -> Self {
        VersionPlan::Service(plan)
    }
}

impl From<JobPlan> for VersionPlan {
    fn from(plan: JobPlan) -> Self {
        VersionPlan::Job(plan)
    }
}

impl VersionPlan {
    pub fn validate(&self) -> Result<()> {
        match self {
            VersionPlan::Service(plan) => plan.validate(),
            VersionPlan::Job(plan) => plan.validate(),
        }
    }

    pub fn environment(&self) -> Option<&EnvironmentPlan> {
        match self {
            VersionPlan::Service(plan) => Some(&plan.environment),
            VersionPlan::Job(plan) => plan.environment.as_ref(),
        }
    }

    pub fn defaults(&self) -> &SpaceSettings {
        match self {
            VersionPlan::Service(plan) => &plan.defaults,
            VersionPlan::Job(plan) => &plan.defaults,
        }
    }

    pub fn service(&self) -> Option<&Plan> {
        match self {
            VersionPlan::Service(plan) => Some(plan),
            VersionPlan::Job(_) => None,
        }
    }

    pub fn job(&self) -> Option<&JobPlan> {
        match self {
            VersionPlan::Job(plan) => Some(plan),
            VersionPlan::Service(_) => None,
        }
    }

    pub fn is_job(&self) -> bool {
        self.job().is_some()
    }

    /// The service plan. Panics for a job: for tests and for code that has
    /// already looked at the kind.
    pub fn into_service(self) -> Plan {
        match self {
            VersionPlan::Service(plan) => plan,
            VersionPlan::Job(_) => panic!("the plan is a job's, not a service's"),
        }
    }

    /// The job plan. Panics for a service.
    pub fn into_job(self) -> JobPlan {
        match self {
            VersionPlan::Job(plan) => plan,
            VersionPlan::Service(_) => panic!("the plan is a service's, not a job's"),
        }
    }
}

/// The values that replace placeholders in a launch command, in the values
/// of its variables and in its working directory.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Placeholders {
    /// `{socket}`: the instance's Unix socket, as the instance sees it.
    /// `None` for a run, which listens nowhere.
    pub socket: Option<String>,
    /// `{base_path}`: empty where a space is served at the root of a host.
    pub base_path: String,
    /// `{env}`: the environment's directory.
    pub env: String,
    /// `{bundle}`: the directory of the unpacked bundle.
    pub bundle: String,
    /// `{space_data}`: the space's data directory.
    pub space_data: String,
    /// `{r}`: the `bin` directory of the matched R installation, for types
    /// that run R.
    pub r: Option<String>,
    /// `{output}`: the run's output directory. `None` for an instance.
    pub output: Option<String>,
    /// `{tool:<name>}`: the directory of each tool the operator lists.
    pub tools: Tools,
}

/// The tools a text may name with `{tool:<name>}`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Tools {
    /// Every well-formed name is accepted and replaced by nothing. For
    /// checking the form of a plan, whatever a host has installed.
    Any,
    /// The installed tools: name to directory.
    Listed(BTreeMap<String, String>),
}

impl Default for Tools {
    fn default() -> Self {
        Tools::Listed(BTreeMap::new())
    }
}

/// Whether `name` can be the name of a tool: lower-case letters, digits
/// and `-`, starting with a letter, at most 32 characters.
pub fn is_tool_name(name: &str) -> bool {
    let mut chars = name.chars();
    name.len() <= 32
        && chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

impl Placeholders {
    /// Values that make every placeholder of a service known.
    fn probe() -> Self {
        Self {
            socket: Some(String::new()),
            base_path: String::new(),
            env: String::new(),
            bundle: String::new(),
            space_data: String::new(),
            r: Some(String::new()),
            output: None,
            tools: Tools::Any,
        }
    }

    /// Values that make every placeholder of a job known.
    fn probe_job() -> Self {
        Self {
            socket: None,
            output: Some(String::new()),
            ..Self::probe()
        }
    }

    /// Replaces each `{name}` in `text`. `{{` and `}}` stand for the braces
    /// themselves. An unknown placeholder, or a brace without its partner,
    /// is an error. Replaced values are not read again.
    pub fn substitute(&self, text: &str) -> Result<String> {
        let bad = |message: String| Error::new(ErrorCode::PlanScriptError, message);
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(at) = rest.find(['{', '}']) {
            out.push_str(&rest[..at]);
            let tail = &rest[at..];
            if let Some(after) = tail.strip_prefix("{{") {
                out.push('{');
                rest = after;
            } else if let Some(after) = tail.strip_prefix("}}") {
                out.push('}');
                rest = after;
            } else if tail.starts_with('}') {
                return Err(bad(format!("`{text}` has a `}}` without a `{{`")));
            } else {
                let end = tail
                    .find('}')
                    .ok_or_else(|| bad(format!("`{text}` has a `{{` without a `}}`")))?;
                let name = &tail[1..end];
                let empty = String::new();
                let value = match name {
                    "socket" => self.socket.as_ref().ok_or_else(|| {
                        bad(format!(
                            "`{text}` uses `{{socket}}`, which only a service has"
                        ))
                    })?,
                    "output" => self.output.as_ref().ok_or_else(|| {
                        bad(format!(
                            "`{text}` uses `{{output}}`, which only a run of a job has"
                        ))
                    })?,
                    tool if tool.starts_with("tool:") => {
                        let tool = &tool["tool:".len()..];
                        if !is_tool_name(tool) {
                            return Err(bad(format!(
                                "`{text}` names the tool `{}`, which is not a tool name",
                                tool.escape_default()
                            )));
                        }
                        match &self.tools {
                            Tools::Any => &empty,
                            Tools::Listed(tools) => tools.get(tool).ok_or_else(|| {
                                Error::new(
                                    ErrorCode::PlanToolUnavailable,
                                    format!(
                                        "the content type needs the tool `{tool}`, which this \
                                         server does not list. The operator installs it and adds \
                                         it to `[[tools.installed]]` in the server configuration"
                                    ),
                                )
                            })?,
                        }
                    }
                    "base_path" => &self.base_path,
                    "env" => &self.env,
                    "bundle" => &self.bundle,
                    "space_data" => &self.space_data,
                    "r" => self.r.as_ref().ok_or_else(|| {
                        bad(format!("`{text}` uses `{{r}}` but the version has no R"))
                    })?,
                    _ => {
                        return Err(bad(format!(
                            "`{text}` uses the unknown placeholder `{{{name}}}`"
                        )));
                    }
                };
                out.push_str(value);
                rest = &tail[end + 1..];
            }
        }
        out.push_str(rest);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Change<T> = Box<dyn Fn(&mut T)>;

    pub(crate) fn fastapi_plan() -> Plan {
        Plan {
            plan_version: PLAN_VERSION,
            slot_unit: SlotUnit::Request,
            environment: EnvironmentPlan::PythonUv {
                lockfile: "uv.lock".into(),
                python: None,
            },
            launch: LaunchPlan {
                command: vec![
                    "{env}/bin/python".into(),
                    "-m".into(),
                    "uvicorn".into(),
                    "main:app".into(),
                    "--uds".into(),
                    "{socket}".into(),
                ],
                listen: Listen::UnixSocket,
                env: BTreeMap::new(),
                workdir: default_workdir(),
            },
            readiness: Readiness::HttpGet {
                path: "/".into(),
                expect_status: vec![200, 404],
                interval: Duration::from_millis(500),
                timeout: None,
            },
            routing: Routing::new(true),
            defaults: SpaceSettings::default(),
        }
    }

    fn values() -> Placeholders {
        Placeholders {
            socket: Some("/run/openseat/i/abcdefghijkl/s".into()),
            base_path: String::new(),
            env: "/var/lib/openseat/envs/k".into(),
            bundle: "/var/lib/openseat/bundles/s/b".into(),
            space_data: "/var/lib/openseat/spaces/s/data".into(),
            r: None,
            output: None,
            tools: Tools::default(),
        }
    }

    #[test]
    fn a_plan_round_trips_through_json() {
        let plan = fastapi_plan();
        let json = serde_json::to_string(&plan).unwrap();
        assert_eq!(serde_json::from_str::<Plan>(&json).unwrap(), plan);
        assert!(json.contains(r#""environment":{"kind":"python_uv","lockfile":"uv.lock"}"#));
        assert!(json.contains(r#""listen":{"kind":"unix_socket"}"#));
        plan.validate().unwrap();
    }

    #[test]
    fn placeholders_are_replaced() {
        let v = values();
        assert_eq!(
            v.substitute("{env}/bin/python").unwrap(),
            "/var/lib/openseat/envs/k/bin/python"
        );
        assert_eq!(
            v.substitute("--root-path={base_path}").unwrap(),
            "--root-path="
        );
        assert_eq!(v.substitute("no placeholders").unwrap(), "no placeholders");
        assert_eq!(v.substitute("{{literal}}").unwrap(), "{literal}");
        assert_eq!(
            v.substitute("{bundle}:{space_data}").unwrap(),
            "/var/lib/openseat/bundles/s/b:/var/lib/openseat/spaces/s/data"
        );
    }

    #[test]
    fn a_replaced_value_is_not_read_again() {
        let mut v = values();
        v.bundle = "{socket}".into();
        assert_eq!(v.substitute("{bundle}").unwrap(), "{socket}");
    }

    #[test]
    fn malformed_placeholders_are_refused() {
        let v = values();
        for text in [
            "{port}",
            "{}",
            "{socket",
            "socket}",
            "{ socket }",
            "{r}",
            "{output}",
            "{tool:}",
            "{tool:Quarto}",
            "{tool:../x}",
        ] {
            let e = v.substitute(text).unwrap_err();
            assert_eq!(e.code, ErrorCode::PlanScriptError, "{text}");
        }
    }

    #[test]
    fn malformed_plans_are_refused() {
        let cases: Vec<Change<Plan>> = vec![
            Box::new(|p| p.plan_version = 2),
            Box::new(|p| p.launch.command.clear()),
            Box::new(|p| p.launch.command[0] = String::new()),
            Box::new(|p| p.launch.command.push("{port}".into())),
            Box::new(|p| p.launch.workdir = "{nowhere}".into()),
            Box::new(|p| {
                p.launch.env.insert("X".into(), "{unknown}".into());
            }),
            Box::new(|p| {
                p.readiness = Readiness::HttpGet {
                    path: "health".into(),
                    expect_status: vec![200],
                    interval: Duration::from_secs(1),
                    timeout: None,
                }
            }),
            Box::new(|p| {
                p.readiness = Readiness::HttpGet {
                    path: "/".into(),
                    expect_status: vec![],
                    interval: Duration::from_secs(1),
                    timeout: None,
                }
            }),
            Box::new(|p| {
                p.readiness = Readiness::HttpGet {
                    path: "/".into(),
                    expect_status: vec![200],
                    interval: Duration::from_millis(0),
                    timeout: None,
                }
            }),
        ];
        for (n, change) in cases.iter().enumerate() {
            let mut plan = fastapi_plan();
            change(&mut plan);
            assert!(plan.validate().is_err(), "case {n}");
        }
    }

    pub(crate) fn quarto_plan() -> JobPlan {
        JobPlan {
            kind: JobMark::Job,
            plan_version: PLAN_VERSION,
            environment: Some(EnvironmentPlan::RRenv {
                lockfile: "renv.lock".into(),
                r: None,
            }),
            run: RunPlan {
                command: vec![
                    "{tool:quarto}/quarto".into(),
                    "render".into(),
                    "report.qmd".into(),
                    "--output-dir".into(),
                    "{output}".into(),
                ],
                env: BTreeMap::new(),
                workdir: Workdir::Copy,
                loopback: false,
            },
            outputs: Some(OutputsPlan { index: None }),
            run_on_deploy: true,
            defaults: SpaceSettings::default(),
        }
    }

    #[test]
    fn a_job_plan_round_trips_and_is_told_from_a_service_plan() {
        let job = VersionPlan::from(quarto_plan());
        let json = serde_json::to_string(&job).unwrap();
        assert!(json.starts_with(r#"{"kind":"job","#), "{json}");
        assert_eq!(serde_json::from_str::<VersionPlan>(&json).unwrap(), job);
        job.validate().unwrap();
        assert_eq!(job.job().unwrap().tools(), vec!["quarto".to_owned()]);

        // A service's plan is stored exactly as stage 1 stored it.
        let service = VersionPlan::from(fastapi_plan());
        let stored = serde_json::to_string(&fastapi_plan()).unwrap();
        assert_eq!(serde_json::to_string(&service).unwrap(), stored);
        assert_eq!(
            serde_json::from_str::<VersionPlan>(&stored).unwrap(),
            service
        );
        assert!(!service.is_job());
        // Neither is read as the other, and an unknown field is refused.
        let mut odd = serde_json::to_value(&job).unwrap();
        odd["surprise"] = true.into();
        assert!(serde_json::from_value::<VersionPlan>(odd).is_err());
    }

    #[test]
    fn a_plan_of_stage_1_is_still_read() {
        // As a stage 1 Hub wrote it to `versions.plan`.
        let stored = r#"{"plan_version":1,"slot_unit":"request","environment":{"kind":"python_uv","lockfile":"uv.lock"},"launch":{"command":["{env}/bin/uvicorn","main:app","--uds","{socket}"],"listen":{"kind":"unix_socket"},"workdir":"{bundle}"},"readiness":{"kind":"http_get","path":"/","expect_status":[200,404],"interval":"500ms"},"routing":{"websocket":true},"defaults":{"capacity":{"slots_per_instance":20},"session":{},"launch":{},"resources":{},"retention":{}}}"#;
        let plan: VersionPlan = serde_json::from_str(stored).unwrap();
        let service = plan.service().expect("a service plan");
        assert_eq!(service.defaults.capacity.slots_per_instance, Some(20));
        plan.validate().unwrap();
    }

    #[test]
    fn job_placeholders_are_replaced_and_missing_tools_are_named() {
        let mut v = values();
        v.socket = None;
        v.output = Some("/var/lib/openseat/runs/r/output".into());
        v.tools = Tools::Listed(BTreeMap::from([(
            "quarto".to_owned(),
            "/opt/quarto/bin".to_owned(),
        )]));
        assert_eq!(
            v.substitute("{tool:quarto}/quarto").unwrap(),
            "/opt/quarto/bin/quarto"
        );
        assert_eq!(
            v.substitute("--output-dir={output}").unwrap(),
            "--output-dir=/var/lib/openseat/runs/r/output"
        );
        let e = v.substitute("{tool:pandoc}/pandoc").unwrap_err();
        assert_eq!(e.code, ErrorCode::PlanToolUnavailable);
        assert!(e.message.contains("pandoc"));
        // A run listens nowhere.
        assert_eq!(
            v.substitute("{socket}").unwrap_err().code,
            ErrorCode::PlanScriptError
        );
    }

    #[test]
    fn malformed_job_plans_are_refused() {
        let cases: Vec<Change<JobPlan>> = vec![
            Box::new(|p| p.plan_version = 2),
            Box::new(|p| p.run.command.clear()),
            Box::new(|p| p.run.command[0] = String::new()),
            Box::new(|p| p.run.command.push("{socket}".into())),
            Box::new(|p| p.run.command.push("{port}".into())),
            Box::new(|p| {
                p.run.env.insert("X".into(), "{tool:No Such}".into());
            }),
            Box::new(|p| {
                p.outputs = Some(OutputsPlan {
                    index: Some("../x.html".into()),
                })
            }),
            Box::new(|p| {
                p.outputs = Some(OutputsPlan {
                    index: Some("/etc/passwd".into()),
                })
            }),
            Box::new(|p| {
                p.outputs = Some(OutputsPlan {
                    index: Some("a//b".into()),
                })
            }),
            // A name, not a path: an index below the top is not served
            // as one.
            Box::new(|p| {
                p.outputs = Some(OutputsPlan {
                    index: Some("sub/report.html".into()),
                })
            }),
            Box::new(|p| p.outputs = None),
            Box::new(|p| {
                p.environment = None;
                p.run.command.push("{env}/bin/python".into());
            }),
            Box::new(|p| {
                p.environment = None;
                p.run.command.push("{r}/Rscript".into());
            }),
        ];
        for (n, change) in cases.iter().enumerate() {
            let mut plan = quarto_plan();
            change(&mut plan);
            assert!(plan.validate().is_err(), "case {n}");
        }
        // Without an environment a plan is fine as long as it names none.
        let mut bash = quarto_plan();
        bash.environment = None;
        bash.run.command = vec!["/bin/bash".into(), "main.sh".into()];
        bash.outputs = None;
        bash.run_on_deploy = false;
        bash.validate().unwrap();
    }

    #[test]
    fn plain_relative_paths() {
        for good in ["index.html", "a/b.html", "ünï.html", "a b.html"] {
            assert!(is_plain_relative(good), "{good}");
        }
        for bad in [
            "", "/a", "a/", "a//b", "..", "a/../b", "./a", "a\\b", "a\nb",
        ] {
            assert!(!is_plain_relative(bad), "{bad:?}");
        }
    }

    #[test]
    fn a_plan_with_an_unknown_field_is_refused() {
        let mut v = serde_json::to_value(fastapi_plan()).unwrap();
        v["surprise"] = true.into();
        assert!(serde_json::from_value::<Plan>(v).is_err());
    }
}
