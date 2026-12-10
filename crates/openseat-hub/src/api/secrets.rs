//! Secrets of a space. Values go in and never come out.

use super::changes::change_out;
use super::{ApiResult, Caller, Json, Query, Role, accepted, ok, page, space_for};
use crate::safeguards::Asked;
use crate::state::App;
use axum::extract::{Path, State};
use axum::response::Response;
use openseat_store::repo::AccessRepo;
use openseat_types::api::secrets::{DeleteSecretQuery, PutSecret, SecretBatch, SecretSummary};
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
    let mut items: Vec<SecretSummary> = app
        .store
        .list_secrets(granted.space.id)
        .await?
        .into_iter()
        .map(|s| SecretSummary {
            name: s.name,
            updated_at: Timestamp::from_millis(s.updated_at),
        })
        .collect();
    items.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(ok(&page(
        items,
        |s| s.name.clone(),
        query.after.as_deref(),
        query.limit,
    )?))
}

pub async fn put(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path((name, secret)): Path<(String, String)>,
    Json(body): Json<PutSecret>,
) -> ApiResult<Response> {
    put_expecting(&app, &caller, &name, &secret, &body, None).await
}

/// [`put`] that stores the value only if the secret is there (`Some(true)`)
/// or is not (`Some(false)`) in the transaction of the write: what a review
/// noted of the secret (DB-28 (2)).
pub async fn put_expecting(
    app: &Arc<App>,
    caller: &Caller,
    name: &str,
    secret: &str,
    body: &PutSecret,
    expect: Option<bool>,
) -> ApiResult<Response> {
    let granted = space_for(app, &caller.p, name, Role::Collaborator, Needed::Deploy).await?;
    // C67: refused before anything is sealed, stored or given to an
    // instance.
    app.refuse_unprotected(Some(&granted.space), Asked::Secret)?;
    let change = app
        .deployer
        .set_secret_expecting(
            granted.space.id,
            caller.user_id(),
            secret,
            &body.value,
            body.force,
            expect,
        )
        .await?;
    Ok(accepted(&change_out(app, change, &granted.space.name)))
}

pub async fn delete(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path((name, secret)): Path<(String, String)>,
    Query(query): Query<DeleteSecretQuery>,
) -> ApiResult<Response> {
    delete_expecting(
        &app,
        &caller,
        &name,
        &secret,
        query.force.unwrap_or(false),
        None,
    )
    .await
}

/// [`delete`] with the check of [`put_expecting`].
pub async fn delete_expecting(
    app: &Arc<App>,
    caller: &Caller,
    name: &str,
    secret: &str,
    force: bool,
    expect: Option<bool>,
) -> ApiResult<Response> {
    let granted = space_for(app, &caller.p, name, Role::Collaborator, Needed::Deploy).await?;
    let change = app
        .deployer
        .delete_secret_expecting(granted.space.id, caller.user_id(), secret, force, expect)
        .await?;
    Ok(accepted(&change_out(app, change, &granted.space.name)))
}

/// `PUT /spaces/{name}/secrets`: several secrets as one change (stage 3b).
pub async fn batch(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    Json(body): Json<SecretBatch>,
) -> ApiResult<Response> {
    let granted = space_for(&app, &caller.p, &name, Role::Collaborator, Needed::Deploy).await?;
    // C67: a batch that sets a secret is refused as a whole; one that
    // only removes secrets is allowed.
    if !body.set.is_empty() {
        app.refuse_unprotected(Some(&granted.space), Asked::Secret)?;
    }
    let change = app
        .deployer
        .change_secrets(
            granted.space.id,
            caller.user_id(),
            &body.set,
            &body.unset,
            body.force,
        )
        .await?;
    Ok(accepted(&change_out(&app, change, &granted.space.name)))
}
