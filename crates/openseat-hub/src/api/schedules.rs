//! The schedule of a job space (stage 3a). It lives in the space's
//! settings: what is set here lasts until the next deployment, which takes
//! the schedule from the project file. `?variant=<name>` names a
//! variant's schedule (stage 3d): shown, paused and resumed here, set only
//! in the project file.

use super::{ApiResult, Caller, Json, Query, Role, invalid, no_content, ok, space_for};
use crate::state::App;
use axum::extract::{Path, State};
use axum::response::Response;
use openseat_types::api::schedules::{ScheduleQuery, SetSchedule};
use openseat_types::api::tokens::Needed;
use std::sync::Arc;

/// The variant a request names; `""`, the default, without one. An empty
/// `?variant=` is refused: a misspelt request must not act on the
/// default's schedule.
fn variant(query: &ScheduleQuery) -> ApiResult<&str> {
    match query.variant.as_deref() {
        None => Ok(""),
        Some("") => Err(empty_variant()),
        Some(name) => Ok(name),
    }
}

/// The refusal of `?variant=` with an empty value, on the schedule's and
/// the mail's routes.
pub fn empty_variant() -> super::ApiError {
    invalid(
        "`variant` is empty. Leave it out for the space's own; name a variant to mean one of \
         its variants.",
    )
}

pub async fn get(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    Query(query): Query<ScheduleQuery>,
) -> ApiResult<Response> {
    let granted = space_for(&app, &caller.p, &name, Role::Collaborator, Needed::Read).await?;
    Ok(ok(&app
        .deployer
        .variant_schedule_of(granted.space.id, variant(&query)?)
        .await?))
}

/// A variant's schedule is in the project file: it is set and cleared by
/// a deployment, never through the API (stage 3d).
fn refuse_variant(query: &ScheduleQuery) -> ApiResult<()> {
    if query.variant.is_some() {
        return Err(invalid(
            "A variant's schedule is set in `[variants.<name>]` of the project file and \
             changes with a deployment; it cannot be set or cleared through the API.",
        ));
    }
    Ok(())
}

pub async fn put(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    Query(query): Query<ScheduleQuery>,
    Json(body): Json<SetSchedule>,
) -> ApiResult<Response> {
    let granted = space_for(&app, &caller.p, &name, Role::Collaborator, Needed::Deploy).await?;
    refuse_variant(&query)?;
    super::spaces::refuse_without_type(&granted.space)?;
    let shown = app
        .deployer
        .set_schedule(
            granted.space.id,
            caller.user_id(),
            &body,
            Some(granted.space.revision),
        )
        .await?;
    Ok(ok(&shown))
}

pub async fn delete(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    Query(query): Query<ScheduleQuery>,
) -> ApiResult<Response> {
    let granted = space_for(&app, &caller.p, &name, Role::Collaborator, Needed::Deploy).await?;
    refuse_variant(&query)?;
    app.deployer
        .clear_schedule(
            granted.space.id,
            caller.user_id(),
            Some(granted.space.revision),
        )
        .await?;
    Ok(no_content())
}

pub async fn pause(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    Query(query): Query<ScheduleQuery>,
) -> ApiResult<Response> {
    let granted = space_for(&app, &caller.p, &name, Role::Collaborator, Needed::Deploy).await?;
    Ok(ok(&app
        .deployer
        .pause_variant_schedule(granted.space.id, variant(&query)?, caller.user_id(), true)
        .await?))
}

pub async fn resume(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    Query(query): Query<ScheduleQuery>,
) -> ApiResult<Response> {
    let granted = space_for(&app, &caller.p, &name, Role::Collaborator, Needed::Deploy).await?;
    Ok(ok(&app
        .deployer
        .pause_variant_schedule(granted.space.id, variant(&query)?, caller.user_id(), false)
        .await?))
}
