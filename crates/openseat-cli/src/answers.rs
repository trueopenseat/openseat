//! Answers of the Hub as this program reads them, where a newer Hub may use
//! words that this release does not know: the state and phase of a deployment,
//! the state and reason of a run, and the code of an error. Such a word is
//! kept and shown by its name, and ends nothing. Fields that are not read here
//! are kept as well, for `--json`. A trigger is not among them: one of a later
//! release is `unknown`, in `--json` too.

use crate::output::{Failure, UnknownError, clean, word};
use openseat_types::api::deployments::{
    DeploymentLogEvent, DeploymentState, DeploymentTrigger, PhaseStatus,
};
use openseat_types::api::roles::Answered;
use openseat_types::api::runs::{RunLogEvent, RunState, RunTrigger};
use openseat_types::api::sources::DeployedSource;
use openseat_types::api::{ErrorBody, Phase, SseFrame, Timestamp};
use openseat_types::id::{DeploymentId, RunId, SpaceName};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as Json};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Deployment {
    pub id: DeploymentId,
    pub space: SpaceName,
    pub state: Answered<DeploymentState>,
    pub phase: Option<String>,
    pub version: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<DeployedSource>,
    #[serde(default)]
    pub trigger: DeploymentTrigger,
    pub error: Option<Json>,
    pub finished_at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(flatten)]
    rest: Map<String, Json>,
}

impl Deployment {
    /// Whether it has ended, also in a state this program does not know.
    pub fn is_over(&self) -> bool {
        self.finished_at.is_some() || self.state.known().is_some_and(DeploymentState::is_terminal)
    }
}

/// How a deployment ended.
#[derive(Clone, Debug, Deserialize)]
pub struct DeploymentEnd {
    pub state: Answered<DeploymentState>,
    pub error: Option<Json>,
}

/// An event of a deployment's log.
pub enum DeploymentEvent {
    Phase(PhaseEvent),
    Line(String),
    Result(DeploymentEnd),
}

#[derive(Deserialize)]
pub struct PhaseEvent {
    pub name: String,
    pub status: Answered<PhaseStatus>,
    #[serde(default)]
    pub duration_ms: Option<u64>,
}

/// A line of output. Which stream it came from is not shown.
#[derive(Deserialize)]
struct Line {
    text: String,
}

impl DeploymentEvent {
    /// Reads a frame. `None` for an event of a later release, or one that
    /// cannot be read: it is skipped, as the API asks.
    pub fn from_frame(frame: &SseFrame) -> Option<DeploymentEvent> {
        match frame.event.as_str() {
            DeploymentLogEvent::PHASE => frame.parse().ok().map(DeploymentEvent::Phase),
            DeploymentLogEvent::LINE => {
                let line: Line = frame.parse().ok()?;
                Some(DeploymentEvent::Line(line.text))
            }
            DeploymentLogEvent::RESULT => frame.parse().ok().map(DeploymentEvent::Result),
            _ => None,
        }
    }
}

/// The error of a deployment as a failure of the command. One with a code or
/// another word of a later release is shown with what it says.
pub fn failure_of(error: Json) -> Failure {
    match serde_json::from_value::<ErrorBody>(error.clone()) {
        Ok(body) => body.into(),
        Err(_) => Failure::Unknown(Box::new(UnknownError::of(error))),
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Run {
    pub id: RunId,
    pub space: SpaceName,
    pub version: Option<u32>,
    pub trigger: RunTrigger,
    pub retry_of: Option<RunId>,
    pub attempt: u32,
    pub requested_by: Option<String>,
    pub state: Answered<RunState>,
    pub exit_code: Option<i32>,
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub output_id: Option<String>,
    pub created_at: Timestamp,
    pub started_at: Option<Timestamp>,
    pub finished_at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduled_for: Option<Timestamp>,
    #[serde(default)]
    pub params: Option<Map<String, Json>>,
    #[serde(default)]
    pub variant: Option<String>,
    #[serde(flatten)]
    rest: Map<String, Json>,
}

impl Run {
    /// Whether it has ended, also in a state this program does not know.
    pub fn is_over(&self) -> bool {
        self.finished_at.is_some() || self.state.known().is_some_and(RunState::is_terminal)
    }

    pub fn is_migration(&self) -> bool {
        self.trigger == RunTrigger::Migrate
    }
}

/// How a run ended.
#[derive(Clone, Debug, Deserialize)]
pub struct RunEnd {
    pub state: Answered<RunState>,
    pub reason: Option<String>,
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub message: Option<String>,
}

/// An event of a run's log. A line is as the Hub sent it, for `--json`.
pub enum RunEvent {
    Line { text: String, sent: Json },
    Result(RunEnd),
}

impl RunEvent {
    /// As [`DeploymentEvent::from_frame`].
    pub fn from_frame(frame: &SseFrame) -> Option<RunEvent> {
        match frame.event.as_str() {
            RunLogEvent::LINE => {
                let sent: Json = frame.parse().ok()?;
                let text = sent.get("text")?.as_str()?.to_owned();
                Some(RunEvent::Line { text, sent })
            }
            RunLogEvent::RESULT => frame.parse().ok().map(RunEvent::Result),
            _ => None,
        }
    }
}

/// What started a run, in words: the API's own, but for a migration.
pub fn trigger_text(trigger: RunTrigger) -> &'static str {
    match trigger {
        RunTrigger::Migrate => "database migration",
        other => other.as_str(),
    }
}

/// What a phase does, where its name alone says too little.
pub fn phase_note(phase: &str) -> Option<&'static str> {
    is_migrate(phase).then_some("migrating the database")
}

/// Whether this phase of a deployment changes the database.
pub fn is_migrate(phase: &str) -> bool {
    phase == Phase::Migrate.as_str()
}

/// A state as the API writes it.
pub fn state_word<K: Serialize>(state: &Answered<K>) -> String {
    clean(&word(state))
}
