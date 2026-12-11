//! Operator content types: checking a definition before it is installed,
//! and reloading the operator's directory without a restart.

use super::{ApiError, ApiResult, Caller, Json, invalid, ok};
use crate::content_dir;
use crate::eval_child::CheckSetting;
use crate::state::App;
use axum::extract::{FromRequestParts, Query, State};
use axum::http::request::Parts;
use axum::response::Response;
use openseat_content::{Limits, Origin};
use openseat_types::api::content_types::{
    CheckRequest, MAX_DEFINITION_BYTES, ReloadFile, ReloadOutcome, ReloadResponse,
};
use openseat_types::api::tokens::Needed;
use openseat_types::event::{Event, EventSink};
use std::sync::Arc;

/// A caller who is an administrator. As an argument of a handler before
/// the body, it refuses anyone else before the body is read.
pub struct AdminCaller(pub Caller);

impl FromRequestParts<Arc<App>> for AdminCaller {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, app: &Arc<App>) -> ApiResult<Self> {
        let caller = Caller::from_request_parts(parts, app).await?;
        caller.require_admin()?;
        Ok(AdminCaller(caller))
    }
}

/// A caller who may read. As an argument of a handler before the body,
/// it refuses anyone else before the body is read.
pub struct ReadingCaller(pub Caller);

impl FromRequestParts<Arc<App>> for ReadingCaller {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, app: &Arc<App>) -> ApiResult<Self> {
        let caller = Caller::from_request_parts(parts, app).await?;
        caller.p.require(Needed::Read, None)?;
        Ok(ReadingCaller(caller))
    }
}

/// `POST /content-types/check`. The definition is evaluated in a process
/// of its own; nothing is installed.
pub async fn check(
    State(app): State<Arc<App>>,
    AdminCaller(_caller): AdminCaller,
    Json(request): Json<CheckRequest>,
) -> ApiResult<Response> {
    if !request.within_limits() {
        return Err(invalid(format!(
            "A definition has at most {} KiB, and a project sent with it is within the limits \
             of a detect request.",
            MAX_DEFINITION_BYTES / 1024
        )));
    }
    // The name is shown in messages and nothing else; it is a file name
    // as the directory of content types takes them.
    if let Some(file) = &request.file
        && !file.is_empty()
        && !content_dir::plain_name(file)
    {
        return Err(invalid(
            "`file` is the name of the definition's file, for messages: letters, digits, `.`, \
             `_` and `-`, starting with a letter or a digit, at most 100 characters.",
        ));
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
    let allow_unlimited = app.config.content_types.check_without_limits;
    Ok(ok(&app
        .checker
        .check(request, setting, allow_unlimited)
        .await))
}

/// The query of `POST /content-types/reload`.
#[derive(Debug, Default, serde::Deserialize)]
pub struct ReloadQuery {
    /// The reload of the first node of a rolling change of the definitions
    /// in a cluster (C159).
    #[serde(default)]
    pub first: bool,
}

/// `POST /content-types/reload`. Running spaces are not touched: their
/// versions hold their plans. A new definition applies to the next
/// deployment.
pub async fn reload(
    State(app): State<Arc<App>>,
    caller: Caller,
    Query(query): Query<ReloadQuery>,
) -> ApiResult<Response> {
    caller.require_admin()?;
    // In a cluster the definitions are alike on every node (C158(1)); a
    // reload goes through where another active node has the same, or the
    // operator says `first` (C159).
    let mut first_used = false;
    if let Some(member) = app.holding.member() {
        first_used = member
            .content_types_alike(&app.config, query.first)
            .await
            .map_err(|refusal| openseat_types::Error::new(refusal.code, refusal.message))?;
    }
    // Whether this node's fingerprint was recorded, and the error when the
    // definitions were loaded but recording failed.
    let mut recorded = false;
    let mut unrecorded = None;
    let response = match content_dir::load(&app).await {
        Ok(response) => {
            // What this node now has is what it records, once it is loaded
            // (a file that was skipped is not in use).
            if let Some(member) = app.holding.member()
                && !response
                    .items
                    .iter()
                    .any(|item| item.result == ReloadOutcome::Skipped)
            {
                match member.record_content_types(&app.config).await {
                    Ok(()) => recorded = true,
                    // The definitions are in use all the same: the reload
                    // is written as an event below, and the error says
                    // that they are not recorded.
                    Err(refusal) => {
                        unrecorded =
                            Some(openseat_types::Error::new(refusal.code, refusal.message));
                    }
                }
            }
            response
        }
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
    // `--first` is written only where the fingerprint was recorded: a
    // reload that loaded nothing, skipped a file or could not record has
    // not made this node the first of the change.
    if first_used && recorded {
        app.events.record(
            Event::new("content_types.reload_first", app.now())
                .actor(caller.user_id(), Some(caller.ctx.client)),
        );
    }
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
    if let Some(error) = unrecorded {
        return Err(error.into());
    }
    Ok(ok(&response))
}
