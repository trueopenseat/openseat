//! Rebuilding spaces (stage 4, C41): `POST /admin/rebuilds`,
//! `GET /admin/rebuilds/{id}` and `POST /admin/rebuilds/{id}/cancel`.
//! Administrators only, with a token that has the `admin` scope.

use super::{ApiResult, Caller, Json, accepted, invalid, not_found, ok};
use crate::state::App;
use axum::extract::{Path, State};
use axum::response::Response;
use openseat_store::repo::{BackendRepo, SpaceRepo};
use openseat_types::api::rebuilds::RebuildRequest;
use openseat_types::id::RebuildId;
use openseat_types::{Error, ErrorCode};
use std::collections::BTreeSet;
use std::sync::Arc;

fn rebuild_id(id: &str) -> ApiResult<RebuildId> {
    id.parse().map_err(|_| not_found("rebuild with this id"))
}

/// Starts a rebuild; `202` with the rebuild, its spaces in order and those
/// skipped with their reasons.
pub async fn create(
    State(app): State<Arc<App>>,
    caller: Caller,
    Json(body): Json<RebuildRequest>,
) -> ApiResult<Response> {
    caller.require_admin()?;
    // Moving spaces needs two kinds that support it; none does yet.
    if body.to_backend.is_some() || body.allow_weaker {
        return Err(invalid(
            "Moving spaces to another backend (`to_backend`, `allow_weaker`) needs a kind that \
             supports moves, and no kind of this release does. Leave both out to rebuild the \
             spaces where they are.",
        ));
    }
    // A rebuild is deployments: nothing is built on a backend that lacks
    // a protection the operator requires. Each space is on its own
    // backend; a rebuild of all of them touches every backend.
    // Only backends with spaces count: a rebuild of all spaces builds
    // nothing on a backend without any (F10 of the review of 4.1-B).
    let backends: BTreeSet<String> = if body.all {
        app.store.space_counts().await?.into_keys().collect()
    } else {
        let mut on = BTreeSet::new();
        for name in &body.spaces {
            // A space that does not exist is refused by the rebuild.
            if let Some(space) = app.store.space_by_name(name.as_str()).await? {
                on.insert(app.backend_of(&space));
            }
        }
        on
    };
    for backend in backends {
        // A space on a backend that is no longer configured, or on a
        // stopped one, is skipped by the rebuild with its reason; it does
        // not refuse the rebuild of the others (C32, C59).
        if app.backends.get(&backend).is_none() {
            continue;
        }
        let missing = app.missing_protections_on(&backend)?;
        if missing.is_empty() {
            continue;
        }
        let names: Vec<&str> = missing.iter().map(|p| p.as_str()).collect();
        return Err(Error::new(
            ErrorCode::IsolationProtectionMissing,
            format!(
                "This Hub cannot isolate content: the required protection(s) {} are missing. \
                 The operator runs `openseat-hub check` to see what provides them.",
                names.join(", ")
            ),
        )
        .with_detail(serde_json::json!({ "missing": names, "backend": backend }))
        .into());
    }
    let rebuild = app.deployer.start_rebuild(caller.user_id(), body).await?;
    Ok(accepted(&rebuild))
}

/// A rebuild with each space's state, deployment and reason.
pub async fn get(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    caller.require_admin()?;
    let id = rebuild_id(&id)?;
    match app.deployer.rebuild(id).await? {
        Some(rebuild) => Ok(ok(&rebuild)),
        None => Err(not_found("rebuild with this id")),
    }
}

/// Stops a rebuild after the deployment under way.
pub async fn cancel(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    caller.require_admin()?;
    let id = rebuild_id(&id)?;
    let rebuild = app.deployer.cancel_rebuild(id, caller.user_id()).await?;
    Ok(ok(&rebuild))
}
