//! The schedule of a job space (stage 3a). It lives in the space's
//! settings: what is set here lasts until the next deployment, which takes
//! the schedule from the project file.

use super::{ApiResult, Caller, Json, Role, no_content, ok, space_for};
use crate::state::App;
use axum::extract::{Path, State};
use axum::response::Response;
use openseat_types::api::schedules::SetSchedule;
use openseat_types::api::tokens::Needed;
use std::sync::Arc;

pub async fn get(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    let granted = space_for(&app, &caller.p, &name, Role::Collaborator, Needed::Read).await?;
    Ok(ok(&app.deployer.schedule_of(granted.space.id).await?))
}

pub async fn put(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    Json(body): Json<SetSchedule>,
) -> ApiResult<Response> {
    let granted = space_for(&app, &caller.p, &name, Role::Collaborator, Needed::Deploy).await?;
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
) -> ApiResult<Response> {
    let granted = space_for(&app, &caller.p, &name, Role::Collaborator, Needed::Deploy).await?;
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
) -> ApiResult<Response> {
    let granted = space_for(&app, &caller.p, &name, Role::Collaborator, Needed::Deploy).await?;
    Ok(ok(&app
        .deployer
        .pause_schedule(granted.space.id, caller.user_id(), true)
        .await?))
}

pub async fn resume(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    let granted = space_for(&app, &caller.p, &name, Role::Collaborator, Needed::Deploy).await?;
    Ok(ok(&app
        .deployer
        .pause_schedule(granted.space.id, caller.user_id(), false)
        .await?))
}
