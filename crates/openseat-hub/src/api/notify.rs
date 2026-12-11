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

/// A step a test puts between a review's own check and its deletion, to
/// change the notification there: it runs once, for the named space, before
/// a clearing on a revision. Nothing in the Hub sets it.
#[doc(hidden)]
pub type Step = Box<dyn Fn() -> std::pin::Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;
#[doc(hidden)]
pub static BEFORE_CLEAR: std::sync::Mutex<Option<(String, Step)>> = std::sync::Mutex::new(None);

/// `DELETE /spaces/{name}/notify`.
pub async fn delete(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    delete_at(&app, &caller, &name, None).await
}

/// Clears the notification as the caller, who must be the owner. With
/// `expected`, only the notification of that revision: the comparison and the
/// deletion are one transaction in the store (a review's agreement).
pub async fn delete_at(
    app: &App,
    caller: &Caller,
    name: &str,
    expected: Option<(i64, i64)>,
) -> ApiResult<Response> {
    let granted = space_for(app, &caller.p, name, Role::Owner, Needed::Deploy).await?;
    if expected.is_some() {
        let hook = BEFORE_CLEAR
            .lock()
            .expect("hook lock")
            .take_if(|h| h.0 == name);
        if let Some((_, hook)) = hook {
            hook().await;
        }
    }
    app.deployer
        .clear_notify(granted.space.id, caller.user_id(), expected)
        .await?;
    Ok(no_content())
}
