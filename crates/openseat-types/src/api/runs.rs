//! Runs of a job-kind space, and the outputs they publish.

use super::deployments::LineEvent;
use super::{Method, Route, SseFrame, Timestamp, path};
use crate::error::ErrorCode;
use crate::id::{HookId, OutputId, RunId, SpaceName};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value as Json};

/// `POST /spaces/{name}/runs`. `collaborator`, scope `run`. An optional
/// body [`CreateRun`]; no body starts a run with the defaults. Answers
/// `202` with [`Run`], `400` `params.invalid`, `403` `params.owner_only`,
/// `404` `variants.unknown`, `409` `run.already_active` or
/// `params.use_variant`, or `429` `run.queue_full`.
pub const CREATE: Route = Route::new(Method::Post, "/api/v1/spaces/{name}/runs");

/// `GET /spaces/{name}/runs`. `collaborator`, scope `read`. Query
/// [`super::PageQuery`]; answers `200` with a page of [`Run`], newest first.
pub const LIST: Route = Route::new(Method::Get, "/api/v1/spaces/{name}/runs");

/// `GET /runs/{id}`. `collaborator`, scope `read`. Answers `200` with
/// [`Run`].
pub const GET: Route = Route::new(Method::Get, "/api/v1/runs/{id}");

/// `POST /runs/{id}/cancel`. `collaborator`, scope `run`. Answers `202`
/// with [`Run`].
pub const CANCEL: Route = Route::new(Method::Post, "/api/v1/runs/{id}/cancel");

/// `GET /runs/{id}/log`. `collaborator`, scope `read`. Query
/// [`super::deployments::DeploymentLogQuery`] (`follow`); answers `200`
/// with an event stream of [`RunLogEvent`].
pub const LOG: Route = Route::new(Method::Get, "/api/v1/runs/{id}/log");

/// `GET /spaces/{name}/outputs`. `collaborator`, scope `read`. Query
/// [`OutputsQuery`]; answers `200` with a page of [`Output`], newest
/// first, or `404` `variants.unknown` for a variant not in the space's
/// settings. The outputs kept for a variant that left the settings are not
/// listed.
pub const OUTPUTS: Route = Route::new(Method::Get, "/api/v1/spaces/{name}/outputs");

pub fn runs_path(space: &SpaceName) -> String {
    path(&LIST, &[space.as_str()])
}

pub fn run_path(id: RunId) -> String {
    path(&GET, &[&id.to_string()])
}

pub fn cancel_path(id: RunId) -> String {
    path(&CANCEL, &[&id.to_string()])
}

pub fn log_path(id: RunId) -> String {
    path(&LOG, &[&id.to_string()])
}

pub fn outputs_path(space: &SpaceName) -> String {
    path(&OUTPUTS, &[space.as_str()])
}

/// The query of [`OUTPUTS`]: a page, and the outputs of one variant only
/// (stage 3d). Without `variant`, the outputs of the default and of every
/// variant in the settings; `variant=` with an empty value, the default's.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutputsQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// The `next` of the page before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
}

impl OutputsQuery {
    pub fn to_query(&self) -> String {
        super::QueryBuilder::new()
            .opt("limit", self.limit.as_ref())
            .opt("after", self.after.as_ref())
            .opt("variant", self.variant.as_ref())
            .finish()
    }
}

/// The states of a run (core §4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Queued,
    Running,
    Succeeded,
    Failed,
    TimedOut,
    Cancelled,
    Lost,
}

impl RunState {
    pub const ALL: [RunState; 7] = [
        RunState::Queued,
        RunState::Running,
        RunState::Succeeded,
        RunState::Failed,
        RunState::TimedOut,
        RunState::Cancelled,
        RunState::Lost,
    ];

    pub const fn is_terminal(self) -> bool {
        !matches!(self, RunState::Queued | RunState::Running)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            RunState::Queued => "queued",
            RunState::Running => "running",
            RunState::Succeeded => "succeeded",
            RunState::Failed => "failed",
            RunState::TimedOut => "timed_out",
            RunState::Cancelled => "cancelled",
            RunState::Lost => "lost",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|state| state.as_str() == text)
    }
}

/// What asked for a run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunTrigger {
    Api,
    Deploy,
    Rollback,
    Retry,
    /// A unit of the space asked on its Hub socket (stage 2b).
    #[serde(rename = "self")]
    SelfAccess,
    /// A firing of the space's schedule (stage 3a).
    Schedule,
    /// The render of a variant that a version's activation queues (stage
    /// 3d, C18). Never tried again (C34).
    Refresh,
    /// The command a deployment runs once before the first instance of its
    /// version starts (EL5), such as the migration of an Elixir project's
    /// database. The only trigger of a service's run. Never tried again,
    /// and nobody can ask for one.
    Migrate,
    /// A value this program does not know, from a newer Hub: a client
    /// reads it instead of failing. The Hub never stores or sends it, and
    /// [`RunTrigger::parse`] never returns it.
    #[serde(other)]
    Unknown,
}

impl RunTrigger {
    /// Every trigger the Hub writes.
    pub const ALL: [RunTrigger; 8] = [
        RunTrigger::Api,
        RunTrigger::Deploy,
        RunTrigger::Rollback,
        RunTrigger::Retry,
        RunTrigger::SelfAccess,
        RunTrigger::Schedule,
        RunTrigger::Refresh,
        RunTrigger::Migrate,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            RunTrigger::Api => "api",
            RunTrigger::Deploy => "deploy",
            RunTrigger::Rollback => "rollback",
            RunTrigger::Retry => "retry",
            RunTrigger::SelfAccess => "self",
            RunTrigger::Schedule => "schedule",
            RunTrigger::Refresh => "refresh",
            RunTrigger::Migrate => "migrate",
            RunTrigger::Unknown => "unknown",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|trigger| trigger.as_str() == text)
    }

    /// Whether the run is a step of a deployment or of a rollback: that one
    /// waits for its end, no limit of the space holds it back, it is not
    /// tried again and nobody is told of its failure apart from the
    /// deployment's.
    pub const fn is_a_step(self) -> bool {
        match self {
            RunTrigger::Deploy | RunTrigger::Rollback | RunTrigger::Migrate => true,
            RunTrigger::Api
            | RunTrigger::Retry
            | RunTrigger::SelfAccess
            | RunTrigger::Schedule
            | RunTrigger::Refresh
            | RunTrigger::Unknown => false,
        }
    }
}

/// The body of [`CREATE`] (stage 3d).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateRun {
    /// Values for the space's parameters, by name. A value is of its
    /// parameter's JSON type or text in the type's form (`"7"` for an
    /// integer). Parameters left out take their defaults. Absent or empty:
    /// the defaults alone.
    #[serde(
        default,
        deserialize_with = "values",
        skip_serializing_if = "Option::is_none"
    )]
    pub params: Option<Map<String, Json>>,
    /// The variant to render, by name (stage 3d). Its values are those of
    /// the space's settings; with `params` as well, the request is
    /// refused with `params.invalid`. Absent: the default rendering.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
}

/// The first name that the `params` object of a [`CREATE`] body gives
/// twice. JSON readers differ on which of the two values counts, so the
/// Hub refuses such a body (`params.invalid`) instead of choosing one. A
/// body that is not JSON, or whose `params` is not an object, has none.
pub fn param_named_twice(body: &[u8]) -> Option<String> {
    use serde::de::{IgnoredAny, MapAccess, Visitor};
    use std::collections::BTreeSet;

    struct Twice;
    impl<'de> Visitor<'de> for Twice {
        type Value = Option<String>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("an object")
        }

        fn visit_map<A: MapAccess<'de>>(
            self,
            mut map: A,
        ) -> std::result::Result<Option<String>, A::Error> {
            let mut seen = BTreeSet::new();
            let mut twice = None;
            while let Some(name) = map.next_key::<String>()? {
                map.next_value::<IgnoredAny>()?;
                if twice.is_none() && !seen.insert(name.clone()) {
                    twice = Some(name);
                }
            }
            Ok(twice)
        }
    }

    struct Names(Option<String>);
    impl<'de> Deserialize<'de> for Names {
        fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
            d.deserialize_map(Twice).map(Names)
        }
    }

    #[derive(Deserialize)]
    struct Body {
        #[serde(default)]
        params: Option<Names>,
    }
    serde_json::from_slice::<Body>(body).ok()?.params?.0
}

/// Reads `params` as an object. The message of a refusal never repeats
/// what was sent, which may be a value.
fn values<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<Map<String, Json>>, D::Error> {
    match Option::<Json>::deserialize(deserializer)? {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Object(map)) => Ok(Some(map)),
        Some(_) => Err(serde::de::Error::custom(
            "`params` must be an object from names of parameters to values",
        )),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    pub id: RunId,
    pub space: SpaceName,
    /// The number of the version it runs. Absent only for the render of a
    /// deployment that has not made its version yet.
    pub version: Option<u32>,
    pub trigger: RunTrigger,
    /// The run this one repeats.
    pub retry_of: Option<RunId>,
    /// Counted from 1.
    pub attempt: u32,
    /// The name of the user who asked for it.
    pub requested_by: Option<String>,
    pub state: RunState,
    pub exit_code: Option<i32>,
    /// Why it did not succeed: a `run.*` code, or the code of what kept
    /// it from starting. On a run that is `queued`, why it waits: only
    /// `backend.runtime_refused`, while its backend refuses its runtime.
    pub reason: Option<ErrorCode>,
    /// One sentence for a person, when there is a reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// The output it published.
    pub output_id: Option<OutputId>,
    pub created_at: Timestamp,
    pub started_at: Option<Timestamp>,
    pub finished_at: Option<Timestamp>,
    /// The firing a run of the schedule was started for. Information
    /// only: what keeps a firing from starting twice is the schedule's
    /// mark.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduled_for: Option<Timestamp>,
    /// The complete values of the space's parameters the run uses, given
    /// and defaulted (stage 3d). `None` for a version that declares none,
    /// and for runs made before parameters existed.
    #[serde(default)]
    pub params: Option<Map<String, Json>>,
    /// The variant the run renders; `None` for the default rendering.
    #[serde(default)]
    pub variant: Option<String>,
    /// The hook the run came through (webhooks, C3); absent for a run that
    /// did not. A column only in this release: no run has one yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hook_id: Option<HookId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Output {
    pub id: OutputId,
    pub run_id: RunId,
    pub version: u32,
    /// Bytes.
    pub size: u64,
    pub file_count: u64,
    pub index_file: String,
    /// Whether it is what the space serves: for an output of a variant,
    /// what the variant serves.
    pub current: bool,
    pub created_at: Timestamp,
    /// The variant it was rendered for (stage 3d); `None` for the default
    /// rendering.
    #[serde(default)]
    pub variant: Option<String>,
}

/// The data of a `result` event, the last of a run's log stream.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunResultEvent {
    pub state: RunState,
    pub reason: Option<ErrorCode>,
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// One event of a run's log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunLogEvent {
    Line(LineEvent),
    Result(RunResultEvent),
}

impl RunLogEvent {
    pub const LINE: &'static str = "line";
    pub const RESULT: &'static str = "result";

    pub fn to_frame(&self) -> SseFrame {
        match self {
            RunLogEvent::Line(e) => SseFrame::json(Self::LINE, e),
            RunLogEvent::Result(e) => SseFrame::json(Self::RESULT, e),
        }
    }

    /// Reads a frame. `Ok(None)` for an event type this release does not
    /// know, which a client skips.
    pub fn from_frame(frame: &SseFrame) -> Result<Option<Self>, serde_json::Error> {
        Ok(Some(match frame.event.as_str() {
            Self::LINE => RunLogEvent::Line(frame.parse()?),
            Self::RESULT => RunLogEvent::Result(frame.parse()?),
            _ => return Ok(None),
        }))
    }
}

/// The exit code of `openseat run --wait` and `--follow`: the run's exit
/// code, or 1 if it did not end by exiting.
pub fn cli_exit_code(state: RunState, exit_code: Option<i32>) -> i32 {
    match (state, exit_code) {
        (RunState::Succeeded, _) => 0,
        (_, Some(code)) if code != 0 => code,
        _ => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_body_that_names_a_parameter_twice_is_found() {
        // L4 of the review of 3d.1-B.
        let twice = br#"{"params": {"day": "one", "year": 1, "day": "two"}}"#;
        assert_eq!(param_named_twice(twice), Some("day".to_owned()));
        for once in [
            &br#"{"params": {"day": "one", "year": 1}}"#[..],
            br#"{"params": null}"#,
            br#"{"params": [1, 1]}"#,
            br#"{"variant": "apac"}"#,
            b"",
            b"not json",
        ] {
            assert_eq!(param_named_twice(once), None);
        }
        // Other keys of the body are not what this looks at.
        let nested = br#"{"params": {"a": {"b": 1, "b": 2}}}"#;
        assert_eq!(param_named_twice(nested), None);
    }

    #[test]
    fn a_trigger_of_a_newer_hub_is_read_and_never_parsed() {
        let trigger: RunTrigger = serde_json::from_value(json!("webhook")).unwrap();
        assert_eq!(trigger, RunTrigger::Unknown);
        assert_eq!(trigger.as_str(), "unknown");
        assert_eq!(serde_json::to_value(trigger).unwrap(), json!("unknown"));
        // What the store reads back from a row is refused, not mapped.
        assert_eq!(RunTrigger::parse("webhook"), None);
        assert_eq!(RunTrigger::parse("unknown"), None);
        assert!(!RunTrigger::ALL.contains(&RunTrigger::Unknown));
        for known in RunTrigger::ALL {
            assert_eq!(RunTrigger::parse(known.as_str()), Some(known));
        }
        // A whole run of a newer Hub is read.
        let id = RunId::new();
        let run: Run = serde_json::from_value(json!({
            "id": id.to_string(), "space": "intake", "version": 1,
            "trigger": "webhook", "retry_of": null, "attempt": 1,
            "requested_by": null, "state": "queued", "exit_code": null,
            "reason": null, "output_id": null,
            "created_at": "1970-01-01T00:00:00.000Z",
            "started_at": null, "finished_at": null
        }))
        .unwrap();
        assert_eq!(run.trigger, RunTrigger::Unknown);
    }

    #[test]
    fn a_run_has_the_shape_of_the_specification() {
        crate::api::testing::refuses_unknown::<OutputsQuery>(
            json!({"variant": "apac", "limit": 5}),
        );
        let id = RunId::new();
        let run = Run {
            id,
            space: "weekly-report".parse().unwrap(),
            version: Some(7),
            trigger: RunTrigger::Api,
            retry_of: None,
            attempt: 1,
            requested_by: Some("alice".into()),
            state: RunState::Running,
            exit_code: None,
            reason: None,
            message: None,
            output_id: None,
            created_at: Timestamp::from_millis(0),
            started_at: Some(Timestamp::from_millis(0)),
            finished_at: None,
            scheduled_for: None,
            params: Some(
                json!({ "region": "north", "year": 2026 })
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
            variant: None,
            hook_id: None,
        };
        let value = serde_json::to_value(&run).unwrap();
        assert_eq!(
            value,
            json!({
                "id": id.to_string(), "space": "weekly-report", "version": 7,
                "trigger": "api", "retry_of": null, "attempt": 1,
                "requested_by": "alice", "state": "running",
                "exit_code": null, "reason": null, "output_id": null,
                "created_at": "1970-01-01T00:00:00.000Z",
                "started_at": "1970-01-01T00:00:00.000Z", "finished_at": null,
                "params": { "region": "north", "year": 2026 }, "variant": null
            })
        );
        assert_eq!(serde_json::from_value::<Run>(value).unwrap(), run);
        for state in RunState::ALL {
            assert_eq!(serde_json::to_value(state).unwrap(), state.as_str());
        }
    }

    #[test]
    fn a_request_for_a_run_takes_values_or_nothing() {
        use crate::api::testing::refuses_unknown;
        let empty: CreateRun = serde_json::from_value(json!({})).unwrap();
        assert_eq!(empty, CreateRun::default());
        let null: CreateRun = serde_json::from_value(json!({ "params": null })).unwrap();
        assert_eq!(null.params, None);
        let given: CreateRun =
            serde_json::from_value(json!({ "params": { "day": "2026-11-28", "year": 7 } }))
                .unwrap();
        assert_eq!(given.variant, None);
        let params = given.params.unwrap();
        assert_eq!(params["day"], "2026-11-28");
        let variant: CreateRun = serde_json::from_value(json!({ "variant": "apac" })).unwrap();
        assert_eq!(variant.variant.as_deref(), Some("apac"));
        assert_eq!(params["year"], 7);
        refuses_unknown::<CreateRun>(json!({ "params": {} }));
        // What is not an object is refused without being repeated.
        let error = serde_json::from_value::<CreateRun>(json!({ "params": "hidden-value" }))
            .unwrap_err()
            .to_string();
        assert!(!error.contains("hidden-value"), "{error}");
        // An earlier record, without the fields of stage 3d, still reads.
        let old: Run = serde_json::from_value(json!({
            "id": RunId::new().to_string(), "space": "weekly-report", "version": 7,
            "trigger": "api", "retry_of": null, "attempt": 1,
            "requested_by": null, "state": "queued",
            "exit_code": null, "reason": null, "output_id": null,
            "created_at": "1970-01-01T00:00:00.000Z",
            "started_at": null, "finished_at": null
        }))
        .unwrap();
        assert_eq!((old.params, old.variant), (None, None));
    }

    #[test]
    fn a_failed_run_names_its_reason() {
        let event = RunResultEvent {
            state: RunState::Failed,
            reason: Some(ErrorCode::RunOutputRefused),
            exit_code: Some(0),
            message: None,
        };
        let frame = RunLogEvent::Result(event.clone()).to_frame();
        assert_eq!(frame.event, "result");
        assert_eq!(
            RunLogEvent::from_frame(&frame).unwrap(),
            Some(RunLogEvent::Result(event))
        );
        assert!(frame.data.contains("run.output_refused"));
    }

    #[test]
    fn the_cli_exits_with_the_runs_code_or_one() {
        assert_eq!(cli_exit_code(RunState::Succeeded, Some(0)), 0);
        assert_eq!(cli_exit_code(RunState::Failed, Some(3)), 3);
        // Exited 0 and the output was refused: not a success.
        assert_eq!(cli_exit_code(RunState::Failed, Some(0)), 1);
        assert_eq!(cli_exit_code(RunState::TimedOut, None), 1);
        assert_eq!(cli_exit_code(RunState::Cancelled, None), 1);
        assert_eq!(cli_exit_code(RunState::Lost, None), 1);
    }
}
