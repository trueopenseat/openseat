//! Deployments and their log.

use super::sources::{DeployedSource, ExpectedSource};
use super::{ErrorBody, LogStream, Method, Phase, QueryBuilder, Route, SseFrame, Timestamp, path};
use crate::id::{BundleId, DeploymentId, ForeignBundleId, RunId, SpaceName};
use serde::{Deserialize, Serialize};

/// `POST /spaces/{name}/deployments`. `collaborator`, scope `deploy`. Body
/// [`CreateDeployment`]; answers `202` with [`Deployment`].
pub const CREATE: Route = Route::new(Method::Post, "/api/v1/spaces/{name}/deployments");

/// `GET /spaces/{name}/deployments`. `collaborator`, scope `read`. Query
/// [`super::PageQuery`]; answers `200` with a page of [`Deployment`], newest
/// first.
pub const LIST: Route = Route::new(Method::Get, "/api/v1/spaces/{name}/deployments");

/// `GET /deployments/{id}`. `collaborator`, scope `read`. Answers `200`
/// with [`Deployment`].
pub const GET: Route = Route::new(Method::Get, "/api/v1/deployments/{id}");

/// `POST /deployments/{id}/cancel`. `collaborator`, scope `deploy`. No
/// body; answers `202` with [`Deployment`].
pub const CANCEL: Route = Route::new(Method::Post, "/api/v1/deployments/{id}/cancel");

/// `GET /deployments/{id}/log`. `collaborator`, scope `read`. Query
/// [`DeploymentLogQuery`]; answers `200` with an event stream of
/// [`DeploymentLogEvent`]. The stream always begins at the start of the
/// log. Without `follow` it ends with what exists now; with `follow` it
/// ends after the `result` event.
pub const LOG: Route = Route::new(Method::Get, "/api/v1/deployments/{id}/log");

/// The path deployments of a space are started at and listed from.
pub fn deployments_path(space: &SpaceName) -> String {
    path(&CREATE, &[space.as_str()])
}

/// The path of one deployment.
pub fn deployment_path(id: DeploymentId) -> String {
    path(&GET, &[&id.to_string()])
}

/// The path that cancels a deployment.
pub fn cancel_path(id: DeploymentId) -> String {
    path(&CANCEL, &[&id.to_string()])
}

/// The path of a deployment's log.
pub fn log_path(id: DeploymentId) -> String {
    path(&LOG, &[&id.to_string()])
}

/// The state of a deployment.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeploymentState {
    /// Waiting for the space's deploy lock.
    Queued,
    /// A foreign bundle is being converted (stage 3b).
    Converting,
    Planning,
    Restoring,
    /// The command that prepares the space's data for the new version is
    /// running, once (EL5). The version before still serves.
    Migrating,
    Starting,
    Activating,
    Succeeded,
    Failed,
    Cancelled,
}

impl DeploymentState {
    pub const ALL: [DeploymentState; 10] = [
        DeploymentState::Queued,
        DeploymentState::Converting,
        DeploymentState::Planning,
        DeploymentState::Restoring,
        DeploymentState::Migrating,
        DeploymentState::Starting,
        DeploymentState::Activating,
        DeploymentState::Succeeded,
        DeploymentState::Failed,
        DeploymentState::Cancelled,
    ];

    /// Whether the deployment has ended.
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            DeploymentState::Succeeded | DeploymentState::Failed | DeploymentState::Cancelled
        )
    }

    /// The phase a deployment in this state is in. `None` while it waits
    /// and after it has ended.
    pub const fn phase(self) -> Option<Phase> {
        match self {
            DeploymentState::Converting => Some(Phase::Convert),
            DeploymentState::Planning => Some(Phase::Plan),
            DeploymentState::Restoring => Some(Phase::Restore),
            DeploymentState::Migrating => Some(Phase::Migrate),
            DeploymentState::Starting => Some(Phase::Start),
            DeploymentState::Activating => Some(Phase::Activate),
            _ => None,
        }
    }

    /// Whether a cancel request can still stop it: before `activating`.
    pub const fn can_cancel(self) -> bool {
        matches!(
            self,
            DeploymentState::Queued
                | DeploymentState::Converting
                | DeploymentState::Planning
                | DeploymentState::Restoring
                | DeploymentState::Migrating
                | DeploymentState::Starting
        )
    }
}

/// What started a deployment (stage 3a): a request of a person, or
/// following the space's source.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeploymentTrigger {
    #[default]
    Request,
    Follow,
    /// An administrator's rebuild (stage 4).
    Rebuild,
    /// A value this program does not know, from a newer Hub: a client
    /// reads it instead of failing. The Hub never stores or sends it.
    #[serde(other)]
    Unknown,
}

impl DeploymentTrigger {
    /// Every trigger the Hub writes.
    pub const ALL: [DeploymentTrigger; 3] = [
        DeploymentTrigger::Request,
        DeploymentTrigger::Follow,
        DeploymentTrigger::Rebuild,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            DeploymentTrigger::Request => "request",
            DeploymentTrigger::Follow => "follow",
            DeploymentTrigger::Rebuild => "rebuild",
            DeploymentTrigger::Unknown => "unknown",
        }
    }

    pub fn parse(text: &str) -> Option<DeploymentTrigger> {
        DeploymentTrigger::ALL
            .into_iter()
            .find(|t| t.as_str() == text)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Deployment {
    pub id: DeploymentId,
    pub space: SpaceName,
    /// Absent while a foreign bundle is converted, and after a conversion
    /// that failed.
    pub bundle_id: Option<BundleId>,
    /// The held archive a deployment converts (stage 3b).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreign_bundle_id: Option<ForeignBundleId>,
    /// Whether the space keeps its current settings (stage 3b).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub keep_settings: bool,
    pub state: DeploymentState,
    /// The phase it is in; for a failed deployment, the phase that failed.
    pub phase: Option<Phase>,
    /// The number of the version it made, once there is one.
    pub version: Option<u32>,
    /// The run its start phase made, for a type that renders on deploy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<RunId>,
    /// The repository, ref and commit of a deployment from a source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<DeployedSource>,
    /// `request`, or `follow` for a deployment that following started.
    #[serde(default)]
    pub trigger: DeploymentTrigger,
    pub error: Option<ErrorBody>,
    /// The name of the user who started it: for `follow`, the source owner.
    pub user: String,
    pub created_at: Timestamp,
    pub finished_at: Option<Timestamp>,
    /// What its backend lacks, said in its log as well (stage 4).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// The image it built on, on a backend with images (stage 4.3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<super::images::ImageRef>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateDeployment {
    /// The bundle to deploy. Absent when `from_source` or
    /// `foreign_bundle_id` is given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_id: Option<BundleId>,
    /// A held foreign bundle to convert and deploy, in place of a bundle
    /// (stage 3b). Only its uploader may deploy it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreign_bundle_id: Option<ForeignBundleId>,
    /// Keep the space's current settings; the project file's space-setting
    /// tables are ignored. On a space with no active version there is
    /// nothing to keep, and the project file's are taken (stage 3b).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub keep_settings: bool,
    /// Deploy from the space's Git source, which must be exactly this
    /// (B7); otherwise the answer is `409` `source.changed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_source: Option<ExpectedSource>,
    /// Queue behind a deployment in progress, where the request would
    /// otherwise be refused with `deploy.in_progress`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub wait: bool,
    /// Build without what earlier builds compiled. Nothing but a Rust build on
    /// a server with a cache has any. Left out when false: a server of an
    /// earlier release does not know it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub clean_build: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeploymentLogQuery {
    /// Keep the stream open until the deployment ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follow: Option<bool>,
}

impl DeploymentLogQuery {
    pub fn to_query(&self) -> String {
        QueryBuilder::new()
            .opt("follow", self.follow.as_ref())
            .finish()
    }
}

/// What happened to a phase.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PhaseStatus {
    Started,
    Succeeded,
    Failed,
}

/// The data of a `phase` event.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhaseEvent {
    pub name: Phase,
    pub status: PhaseStatus,
    /// How long the phase took, when it has ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

/// The data of a `line` event.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineEvent {
    pub stream: LogStream,
    pub text: String,
}

/// The data of a `result` event, the last of a stream.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResultEvent {
    /// `succeeded`, `failed` or `cancelled`.
    pub state: DeploymentState,
    pub error: Option<ErrorBody>,
}

/// One event of a deployment log.
#[derive(Clone, Debug, PartialEq)]
pub enum DeploymentLogEvent {
    Phase(PhaseEvent),
    Line(LineEvent),
    Result(ResultEvent),
}

impl DeploymentLogEvent {
    pub const PHASE: &'static str = "phase";
    pub const LINE: &'static str = "line";
    pub const RESULT: &'static str = "result";

    /// The event type on the wire.
    pub const fn name(&self) -> &'static str {
        match self {
            DeploymentLogEvent::Phase(_) => Self::PHASE,
            DeploymentLogEvent::Line(_) => Self::LINE,
            DeploymentLogEvent::Result(_) => Self::RESULT,
        }
    }

    pub fn to_frame(&self) -> SseFrame {
        match self {
            DeploymentLogEvent::Phase(e) => SseFrame::json(Self::PHASE, e),
            DeploymentLogEvent::Line(e) => SseFrame::json(Self::LINE, e),
            DeploymentLogEvent::Result(e) => SseFrame::json(Self::RESULT, e),
        }
    }

    /// Reads a frame. `Ok(None)` for an event type this release does not
    /// know, which a client skips.
    pub fn from_frame(frame: &SseFrame) -> Result<Option<Self>, serde_json::Error> {
        Ok(Some(match frame.event.as_str() {
            Self::PHASE => DeploymentLogEvent::Phase(frame.parse()?),
            Self::LINE => DeploymentLogEvent::Line(frame.parse()?),
            Self::RESULT => DeploymentLogEvent::Result(frame.parse()?),
            _ => return Ok(None),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::super::SseDecoder;
    use super::super::testing::*;
    use super::*;
    use crate::error::{Error, ErrorCode};
    use serde_json::json;

    #[test]
    fn a_trigger_of_a_newer_hub_is_read_and_never_parsed() {
        let trigger: DeploymentTrigger = serde_json::from_value(json!("migration")).unwrap();
        assert_eq!(trigger, DeploymentTrigger::Unknown);
        assert_eq!(DeploymentTrigger::parse("unknown"), None);
        assert!(!DeploymentTrigger::ALL.contains(&DeploymentTrigger::Unknown));
    }

    const ID: &str = "0193a5b0-0000-7000-8000-000000000040";
    const BUNDLE: &str = "0193a5b0-0000-7000-8000-000000000030";

    #[test]
    fn a_running_deployment_has_the_shape_of_the_specification() {
        round_trip(
            &Deployment {
                id: ID.parse().unwrap(),
                space: "sales-dashboard".parse().unwrap(),
                bundle_id: Some(BUNDLE.parse().unwrap()),
                foreign_bundle_id: None,
                keep_settings: false,
                state: DeploymentState::Restoring,
                phase: Some(Phase::Restore),
                version: None,
                run_id: None,
                source: None,
                trigger: DeploymentTrigger::Request,
                error: None,
                user: "alice".into(),
                created_at: ts("2026-11-29T12:00:00Z"),
                finished_at: None,
                warnings: Vec::new(),
                image: None,
            },
            json!({
                "id": ID, "space": "sales-dashboard", "bundle_id": BUNDLE,
                "state": "restoring", "phase": "restore", "version": null,
                "trigger": "request", "error": null, "user": "alice",
                "created_at": "2026-11-29T12:00:00.000Z", "finished_at": null
            }),
        );
    }

    #[test]
    fn a_failed_deployment_carries_its_error() {
        let error = ErrorBody::from(Error::new(
            ErrorCode::RestorePackageBuildFailed,
            "Building package 'xyz' failed.",
        ))
        .phase(Phase::Restore)
        .log_tail(vec!["error: gcc not found".into()]);
        round_trip(
            &Deployment {
                id: ID.parse().unwrap(),
                space: "sales-dashboard".parse().unwrap(),
                bundle_id: Some(BUNDLE.parse().unwrap()),
                foreign_bundle_id: None,
                keep_settings: false,
                state: DeploymentState::Failed,
                phase: Some(Phase::Restore),
                version: None,
                run_id: None,
                source: None,
                trigger: DeploymentTrigger::Follow,
                error: Some(error),
                user: "alice".into(),
                created_at: ts("2026-11-29T12:00:00Z"),
                finished_at: Some(ts("2026-11-29T12:03:00Z")),
                warnings: Vec::new(),
                image: None,
            },
            json!({
                "id": ID, "space": "sales-dashboard", "bundle_id": BUNDLE,
                "state": "failed", "phase": "restore", "version": null,
                "trigger": "follow",
                "error": {
                    "code": "restore.package_build_failed",
                    "message": "Building package 'xyz' failed.", "fault": "bundle",
                    "phase": "restore", "log_tail": ["error: gcc not found"]
                },
                "user": "alice", "created_at": "2026-11-29T12:00:00.000Z",
                "finished_at": "2026-11-29T12:03:00.000Z"
            }),
        );
    }

    #[test]
    fn a_rebuild_carries_its_trigger_and_warnings() {
        let mut deployment: Deployment = serde_json::from_value(json!({
            "id": ID, "space": "sales-dashboard", "bundle_id": BUNDLE,
            "state": "queued", "phase": null, "version": null, "error": null,
            "user": "admin", "created_at": "2026-11-29T12:00:00.000Z", "finished_at": null
        }))
        .unwrap();
        assert_eq!(deployment.trigger, DeploymentTrigger::Request);
        assert!(deployment.warnings.is_empty());
        deployment.trigger = DeploymentTrigger::Rebuild;
        deployment.warnings = vec!["TESTING ONLY: content is not isolated".into()];
        let value = serde_json::to_value(&deployment).unwrap();
        assert_eq!(value["trigger"], "rebuild");
        assert_eq!(
            value["warnings"][0],
            "TESTING ONLY: content is not isolated"
        );
        assert_eq!(
            serde_json::from_value::<Deployment>(value).unwrap(),
            deployment
        );
        for trigger in DeploymentTrigger::ALL {
            assert_eq!(DeploymentTrigger::parse(trigger.as_str()), Some(trigger));
            assert_eq!(serde_json::to_value(trigger).unwrap(), trigger.as_str());
        }
    }

    #[test]
    fn states_map_to_phases_as_the_life_cycle_says() {
        use DeploymentState::*;
        let texts: Vec<_> = DeploymentState::ALL
            .iter()
            .map(|s| serde_json::to_value(s).unwrap())
            .collect();
        assert_eq!(
            texts,
            [
                "queued",
                "converting",
                "planning",
                "restoring",
                "migrating",
                "starting",
                "activating",
                "succeeded",
                "failed",
                "cancelled"
            ]
        );
        assert_eq!(Queued.phase(), None);
        assert_eq!(Converting.phase(), Some(Phase::Convert));
        assert_eq!(Planning.phase(), Some(Phase::Plan));
        assert_eq!(Restoring.phase(), Some(Phase::Restore));
        assert_eq!(Migrating.phase(), Some(Phase::Migrate));
        assert_eq!(Starting.phase(), Some(Phase::Start));
        assert_eq!(Activating.phase(), Some(Phase::Activate));
        for state in DeploymentState::ALL {
            assert_eq!(
                state.is_terminal(),
                matches!(state, Succeeded | Failed | Cancelled)
            );
            // Nothing that has ended, and nothing activating, can be cancelled.
            assert_eq!(
                state.can_cancel(),
                !state.is_terminal() && state != Activating
            );
        }
    }

    #[test]
    fn starting_a_deployment_round_trips_and_refuses_unknown_fields() {
        let body = json!({"bundle_id": BUNDLE});
        round_trip(
            &CreateDeployment {
                bundle_id: Some(BUNDLE.parse().unwrap()),
                from_source: None,
                wait: false,
                foreign_bundle_id: None,
                keep_settings: false,
                clean_build: false,
            },
            body.clone(),
        );
        refuses_unknown::<CreateDeployment>(body);
        round_trip(
            &CreateDeployment {
                bundle_id: Some(BUNDLE.parse().unwrap()),
                from_source: None,
                wait: true,
                foreign_bundle_id: None,
                keep_settings: false,
                clean_build: false,
            },
            json!({"bundle_id": BUNDLE, "wait": true}),
        );
        // Left out when false: a server of the release before refuses a field
        // that it does not know.
        round_trip(
            &CreateDeployment {
                bundle_id: Some(BUNDLE.parse().unwrap()),
                from_source: None,
                wait: false,
                foreign_bundle_id: None,
                keep_settings: false,
                clean_build: true,
            },
            json!({"bundle_id": BUNDLE, "clean_build": true}),
        );
        assert!(serde_json::from_value::<CreateDeployment>(json!({"bundle_id": "nope"})).is_err());
    }

    #[test]
    fn log_events_travel_as_frames_with_exact_data() {
        let events = [
            DeploymentLogEvent::Phase(PhaseEvent {
                name: Phase::Restore,
                status: PhaseStatus::Started,
                duration_ms: None,
            }),
            DeploymentLogEvent::Line(LineEvent {
                stream: LogStream::Stderr,
                text: "Resolved 42 packages".into(),
            }),
            DeploymentLogEvent::Phase(PhaseEvent {
                name: Phase::Restore,
                status: PhaseStatus::Succeeded,
                duration_ms: Some(8123),
            }),
            DeploymentLogEvent::Result(ResultEvent {
                state: DeploymentState::Succeeded,
                error: None,
            }),
        ];
        let wire: String = events.iter().map(|e| e.to_frame().encode()).collect();
        assert_eq!(
            wire,
            concat!(
                "event: phase\ndata: {\"name\":\"restore\",\"status\":\"started\"}\n\n",
                "event: line\ndata: {\"stream\":\"stderr\",\"text\":\"Resolved 42 packages\"}\n\n",
                "event: phase\ndata: {\"name\":\"restore\",\"status\":\"succeeded\",\"duration_ms\":8123}\n\n",
                "event: result\ndata: {\"state\":\"succeeded\",\"error\":null}\n\n",
            )
        );
        let frames = SseDecoder::new().push(wire.as_bytes()).unwrap();
        let read: Vec<_> = frames
            .iter()
            .map(|f| DeploymentLogEvent::from_frame(f).unwrap().unwrap())
            .collect();
        assert_eq!(read, events);
        assert_eq!(read[3].name(), "result");
    }

    #[test]
    fn a_log_line_with_line_breaks_or_markup_stays_one_event() {
        let event = DeploymentLogEvent::Line(LineEvent {
            stream: LogStream::Stdout,
            text: "a\n\nevent: result\ndata: {\"state\":\"succeeded\",\"error\":null}".into(),
        });
        let frames = SseDecoder::new()
            .push(event.to_frame().encode().as_bytes())
            .unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(
            DeploymentLogEvent::from_frame(&frames[0]).unwrap().unwrap(),
            event
        );
    }

    #[test]
    fn an_unknown_event_type_is_skipped_and_bad_data_is_an_error() {
        let unknown = SseFrame {
            event: "progress".into(),
            data: "{}".into(),
            id: None,
        };
        assert_eq!(DeploymentLogEvent::from_frame(&unknown).unwrap(), None);
        let bad = SseFrame {
            event: "phase".into(),
            data: "{\"name\":\"compile\",\"status\":\"started\"}".into(),
            id: None,
        };
        assert!(DeploymentLogEvent::from_frame(&bad).is_err());
    }

    #[test]
    fn deployment_paths_and_queries() {
        let id: DeploymentId = ID.parse().unwrap();
        assert_eq!(
            deployments_path(&"sales".parse().unwrap()),
            "/api/v1/spaces/sales/deployments"
        );
        assert_eq!(deployment_path(id), format!("/api/v1/deployments/{ID}"));
        assert_eq!(cancel_path(id), format!("/api/v1/deployments/{ID}/cancel"));
        assert_eq!(log_path(id), format!("/api/v1/deployments/{ID}/log"));
        assert_eq!(DeploymentLogQuery::default().to_query(), "");
        assert_eq!(
            DeploymentLogQuery { follow: Some(true) }.to_query(),
            "?follow=true"
        );
        refuses_unknown::<DeploymentLogQuery>(json!({"follow": true}));
    }
}
