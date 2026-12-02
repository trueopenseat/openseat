//! Operator content types: checking a definition before it is installed,
//! and reloading the operator's directory without a restart.

use super::{ApiResult, Caller, Json, invalid, ok};
use crate::content_dir;
use crate::eval_child::CheckSetting;
use crate::state::App;
use axum::extract::State;
use axum::response::Response;
use openseat_content::{Limits, Origin};
use openseat_types::api::content_types::{
    CheckRequest, MAX_DEFINITION_BYTES, ReloadFile, ReloadOutcome, ReloadResponse,
};
use openseat_types::event::{Event, EventSink};
use std::sync::Arc;

/// `POST /content-types/check`. The definition is evaluated in a process
/// of its own; nothing is installed.
pub async fn check(
    State(app): State<Arc<App>>,
    caller: Caller,
    Json(request): Json<CheckRequest>,
) -> ApiResult<Response> {
    caller.require_admin()?;
    if !request.within_limits() {
        return Err(invalid(format!(
            "A definition has at most {} KiB, and a project sent with it is within the limits \
             of a detect request.",
            MAX_DEFINITION_BYTES / 1024
        )));
    }
    let space_kinds = content_dir::space_kinds(&app).await.map_err(|why| {
        openseat_types::Error::new(openseat_types::ErrorCode::StorageDatabaseUnavailable, why)
    })?;
    let limits: &Limits = app.registry.limits();
    let setting = CheckSetting {
        builtin: app
            .registry
            .list()
            .into_iter()
            .filter(|t| t.origin == Origin::Builtin)
            .map(|t| t.name)
            .collect(),
        space_kinds,
        platform: app.deployer.config().platform.clone(),
        limits: limits.clone(),
    };
    Ok(ok(&app.checker.check(request, setting).await))
}

/// `POST /content-types/reload`. Running spaces are not touched: their
/// versions hold their plans. A new definition applies to the next
/// deployment.
pub async fn reload(State(app): State<Arc<App>>, caller: Caller) -> ApiResult<Response> {
    caller.require_admin()?;
    let response = match content_dir::load(&app).await {
        Ok(response) => response,
        // The directory as a whole cannot be used: the definitions in
        // use stay, and the answer says why.
        Err(why) => {
            tracing::warn!("the content types were not reloaded: {why}");
            ReloadResponse {
                items: vec![ReloadFile {
                    file: app.config.content_types.dir.display().to_string(),
                    result: ReloadOutcome::Skipped,
                    error: Some(format!(
                        "{why}. Nothing was changed: the definitions loaded before stay in use"
                    )),
                    line: None,
                    content_type: None,
                    notices: Vec::new(),
                }],
            }
        }
    };
    let count = |outcome: ReloadOutcome| {
        response
            .items
            .iter()
            .filter(|item| item.result == outcome)
            .count()
    };
    app.events.record(
        Event::new("content_types.reloaded", app.now())
            .actor(caller.user_id(), Some(caller.ctx.client))
            .detail(serde_json::json!({
                "loaded": count(ReloadOutcome::Loaded),
                "unchanged": count(ReloadOutcome::Unchanged),
                "skipped": count(ReloadOutcome::Skipped),
                "removed": count(ReloadOutcome::Removed),
            })),
    );
    Ok(ok(&response))
}
