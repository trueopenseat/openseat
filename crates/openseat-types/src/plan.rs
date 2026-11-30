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

/// The values that replace placeholders in a launch command, in the values
/// of its variables and in its working directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placeholders {
    /// `{socket}`: the instance's Unix socket, as the instance sees it.
    pub socket: String,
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
}

impl Placeholders {
    fn probe() -> Self {
        Self {
            socket: String::new(),
            base_path: String::new(),
            env: String::new(),
            bundle: String::new(),
            space_data: String::new(),
            r: Some(String::new()),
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
                let value = match name {
                    "socket" => &self.socket,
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
            routing: Routing { websocket: true },
            defaults: SpaceSettings::default(),
        }
    }

    fn values() -> Placeholders {
        Placeholders {
            socket: "/run/openseat/i/abcdefghijkl/s".into(),
            base_path: String::new(),
            env: "/var/lib/openseat/envs/k".into(),
            bundle: "/var/lib/openseat/bundles/s/b".into(),
            space_data: "/var/lib/openseat/spaces/s/data".into(),
            r: None,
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
        for text in ["{port}", "{}", "{socket", "socket}", "{ socket }", "{r}"] {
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

    #[test]
    fn a_plan_with_an_unknown_field_is_refused() {
        let mut v = serde_json::to_value(fastapi_plan()).unwrap();
        v["surprise"] = true.into();
        assert!(serde_json::from_value::<Plan>(v).is_err());
    }
}
