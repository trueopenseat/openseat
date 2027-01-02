//! Clearing what the Rust builds of a space keep for later ones.

use super::{ApiResult, Caller, ok};
use crate::state::App;
use axum::extract::{Path, State};
use axum::response::Response;
use std::sync::Arc;

pub async fn clear(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    let granted = caller.space(&app, &name).await?;
    let cleared = app
        .deployer
        .clear_cache(&granted.space, caller.user_id(), Some(caller.ctx.client))
        .await?;
    Ok(ok(&cleared))
}
