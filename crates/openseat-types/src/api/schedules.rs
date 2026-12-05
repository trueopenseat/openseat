//! The schedule of a job-kind space (stage 3a): five cron fields in a time
//! zone, what happens to firings that were missed, and whether it is
//! paused.

use super::{Method, Route, path};
use crate::id::{RunId, SpaceName};
use crate::schedule::Missed;
use serde::{Deserialize, Serialize};

/// `GET /spaces/{name}/schedule`. `collaborator`, scope `read`. Answers
/// `200` with [`Schedule`], or `404` `schedule.not_set`.
pub const GET: Route = Route::new(Method::Get, "/api/v1/spaces/{name}/schedule");

/// `PUT /spaces/{name}/schedule`. `collaborator`, scope `deploy`. Body
/// [`SetSchedule`]; answers `200` with [`Schedule`]. Refused with `400`
/// `schedule.invalid` or `schedule.too_frequent`, `409` `schedule.not_job`.
/// The schedule lasts until the next deployment, which takes it from the
/// project file.
pub const PUT: Route = Route::new(Method::Put, "/api/v1/spaces/{name}/schedule");

/// `DELETE /spaces/{name}/schedule`. `collaborator`, scope `deploy`.
/// Answers `204`, or `404` `schedule.not_set`.
pub const DELETE: Route = Route::new(Method::Delete, "/api/v1/spaces/{name}/schedule");

/// `POST /spaces/{name}/schedule/pause`. `collaborator`, scope `deploy`.
/// Answers `200` with [`Schedule`], or `404` `schedule.not_set`.
pub const PAUSE: Route = Route::new(Method::Post, "/api/v1/spaces/{name}/schedule/pause");

/// `POST /spaces/{name}/schedule/resume`. As [`PAUSE`].
pub const RESUME: Route = Route::new(Method::Post, "/api/v1/spaces/{name}/schedule/resume");

/// The query of the schedule's routes (stage 3d): the variant whose
/// schedule is meant, `404` `variants.unknown` for a name the settings do
/// not have. A variant's schedule is in the project file only, so [`PUT`]
/// and [`DELETE`] refuse it with `400` `request.invalid`, as every route
/// refuses an empty `variant` and any other field.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduleQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
}

impl ScheduleQuery {
    /// `?variant=<name>`, or nothing for the default.
    pub fn to_query(&self) -> String {
        super::QueryBuilder::new()
            .opt("variant", self.variant.as_ref())
            .finish()
    }
}

pub fn schedule_path(space: &SpaceName) -> String {
    path(&GET, &[space.as_str()])
}

pub fn pause_path(space: &SpaceName) -> String {
    path(&PAUSE, &[space.as_str()])
}

pub fn resume_path(space: &SpaceName) -> String {
    path(&RESUME, &[space.as_str()])
}

/// The body of `PUT .../schedule`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetSchedule {
    /// Five cron fields.
    pub schedule: String,
    /// An IANA zone name. UTC when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    /// `skip` when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missed: Option<Missed>,
}

/// Whether a schedule starts runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleState {
    /// Firings start runs.
    Active,
    /// Firings do not happen and are not made up afterwards.
    Paused,
    /// The space has no active version: firings start nothing until it
    /// has one. Worked out, not stored.
    Waiting,
}

impl ScheduleState {
    pub const fn as_str(self) -> &'static str {
        match self {
            ScheduleState::Active => "active",
            ScheduleState::Paused => "paused",
            ScheduleState::Waiting => "waiting",
        }
    }
}

/// The last firing that started a run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastFiring {
    /// The firing time, in the schedule's zone with its offset.
    pub scheduled_for: String,
    pub run_id: RunId,
}

/// A space's schedule, as shown.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Schedule {
    pub schedule: String,
    /// The canonical IANA name.
    pub timezone: String,
    pub missed: Missed,
    pub state: ScheduleState,
    /// The next five firing times, in the zone with their offset from
    /// UTC, whatever the state.
    pub next: Vec<String>,
    /// `None` until a firing has started a run.
    pub last: Option<LastFiring>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::testing::*;
    use serde_json::json;

    #[test]
    fn a_schedule_has_the_shape_of_the_specification() {
        refuses_unknown::<ScheduleQuery>(json!({"variant": "apac"}));
        let run = RunId::new();
        round_trip(
            &Schedule {
                schedule: "0 7 * * 1-5".into(),
                timezone: "Europe/Warsaw".into(),
                missed: Missed::Skip,
                state: ScheduleState::Active,
                next: vec![
                    "2026-12-01T07:00:00+01:00".into(),
                    "2026-12-02T07:00:00+01:00".into(),
                ],
                last: Some(LastFiring {
                    scheduled_for: "2026-11-30T07:00:00+01:00".into(),
                    run_id: run,
                }),
            },
            json!({
                "schedule": "0 7 * * 1-5", "timezone": "Europe/Warsaw", "missed": "skip",
                "state": "active",
                "next": ["2026-12-01T07:00:00+01:00", "2026-12-02T07:00:00+01:00"],
                "last": { "scheduled_for": "2026-11-30T07:00:00+01:00", "run_id": run.to_string() },
            }),
        );
    }

    #[test]
    fn setting_a_schedule_takes_three_fields() {
        refuses_unknown::<SetSchedule>(json!({ "schedule": "0 7 * * *" }));
        round_trip(
            &SetSchedule {
                schedule: "0 7 * * *".into(),
                timezone: Some("UTC".into()),
                missed: Some(Missed::RunOnce),
            },
            json!({ "schedule": "0 7 * * *", "timezone": "UTC", "missed": "run_once" }),
        );
    }
}
