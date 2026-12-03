//! Instances of a space, and restarting them.

use super::changes::change_out;
use super::{ApiResult, Caller, Query, Role, accepted, ok, page, space_for};
use crate::state::App;
use axum::extract::{Path, State};
use axum::response::Response;
use openseat_types::api::instances::Instance;
use openseat_types::api::tokens::Needed;
use openseat_types::api::{PageQuery, Timestamp};
use std::sync::Arc;

pub async fn list(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    Query(query): Query<PageQuery>,
) -> ApiResult<Response> {
    let granted = space_for(&app, &caller.p, &name, Role::Collaborator, Needed::Read).await?;
    let items = instances_of(&app, granted.space.id);
    Ok(ok(&page(
        items,
        |i| i.id.to_string(),
        query.after.as_deref(),
        query.limit,
    )?))
}

pub async fn restart(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    let granted = space_for(&app, &caller.p, &name, Role::Collaborator, Needed::Deploy).await?;
    let change = app
        .deployer
        .restart(granted.space.id, caller.user_id())
        .await?;
    Ok(accepted(&change_out(&app, change, &granted.space.name)))
}

/// The instances of a space, as the API lists them.
pub fn instances_of(app: &App, space: openseat_types::id::SpaceId) -> Vec<Instance> {
    let instances = app
        .dispatcher
        .status(space)
        .map(|status| status.instances)
        .unwrap_or_default();
    instances
        .into_iter()
        .map(|i| Instance {
            id: i.id,
            // Unknown for an adopted instance of a version that is gone.
            version: i.version.unwrap_or(0),
            state: i.state,
            slots_in_use: i.slots_in_use,
            slots: i.slots,
            started_at: Timestamp::from_millis(i.started_at),
            spec_current: i.spec_current,
        })
        .collect()
}
