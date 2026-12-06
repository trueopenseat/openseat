//! `GET /api/v1/admin/images` (stage 4.3, §5 of the plan, piece 4.3-I):
//! each configured image, its current id and state, and each older id
//! that stored versions still need, with how many versions and spaces.
//! Administrators only, with a token that has the `admin` scope.

use super::{ApiResult, Caller, ok};
use crate::state::App;
use axum::extract::State;
use axum::response::Response;
use std::sync::Arc;

/// The images of the backends that run content in images, in the order
/// of the configuration ([`openseat_deploy::Deployer::image_list`]).
pub async fn list(State(app): State<Arc<App>>, caller: Caller) -> ApiResult<Response> {
    caller.require_admin()?;
    Ok(ok(&app.deployer.image_list().await?))
}
