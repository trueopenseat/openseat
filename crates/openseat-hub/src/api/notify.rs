//! A space's notification (webhooks, W4): the settings routes of §5. The
//! address is checked here, where the Hub's client and its lists are; the
//! rest is the deployer's.

use super::{ApiResult, Caller, Json, Role, accepted, invalid, no_content, ok, space_for};
use crate::state::App;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::Response;
use openseat_types::api::hooks::SetNotify;
use openseat_types::api::tokens::Needed;
use openseat_types::api::{IF_MATCH, parse_if_match};
use openseat_types::{Error, ErrorCode};
use std::sync::Arc;

fn off() -> Error {
    Error::new(
        ErrorCode::NotifyDisabled,
        "notifications are off on this Hub: the operator sets `notifications.enabled` to `true` \
         in `hub.toml`",
    )
}

/// `GET /spaces/{name}/notify`: the host only, never the address or the
/// secret.
pub async fn get(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    let granted = space_for(&app, &caller.p, &name, Role::Collaborator, Needed::Read).await?;
    Ok(ok(&app.deployer.notify_settings(granted.space.id).await?))
}

/// `PUT /spaces/{name}/notify`.
pub async fn put(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    headers: HeaderMap,
    Json(body): Json<SetNotify>,
) -> ApiResult<Response> {
    let granted = space_for(&app, &caller.p, &name, Role::Owner, Needed::Deploy).await?;
    let Some(notifications) = app.notifications.as_ref() else {
        return Err(off().into());
    };
    let revision = headers
        .get(IF_MATCH)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| {
            invalid(
                "This update needs an `If-Match` header with the `revision` you read, `0` when \
                 none is set, so that it cannot undo someone else's change.",
            )
        })
        .and_then(|value| {
            parse_if_match(value).ok_or_else(|| {
                invalid("`If-Match` must be the `revision` of the resource, a number.")
            })
        })?;
    let address = notifications.check(&body.url).await?;
    let shown = app
        .deployer
        .set_notify(
            &granted.space,
            caller.user_id(),
            revision,
            &address,
            body.on,
        )
        .await?;
    Ok(ok(&shown))
}

/// `POST /spaces/{name}/notify/rotate`.
pub async fn rotate(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    let granted = space_for(&app, &caller.p, &name, Role::Owner, Needed::Deploy).await?;
    let shown = app
        .deployer
        .rotate_notify(granted.space.id, caller.user_id())
        .await?;
    Ok(ok(&shown))
}

/// `POST /spaces/{name}/notify/test`.
pub async fn test(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    let granted = space_for(&app, &caller.p, &name, Role::Owner, Needed::Deploy).await?;
    app.deployer.test_notify(granted.space.id).await?;
    Ok(accepted(&serde_json::json!({"queued": true})))
}

/// `DELETE /spaces/{name}/notify`.
pub async fn delete(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    let granted = space_for(&app, &caller.p, &name, Role::Owner, Needed::Deploy).await?;
    app.deployer
        .clear_notify(granted.space.id, caller.user_id())
        .await?;
    Ok(no_content())
}
