//! Deployments and their log.

use super::sse::{self, Sender};
use super::{
    ApiResult, Caller, Json, Query, Role, accepted, not_found, ok, space_by_id_for, space_for,
    user_name,
};
use crate::state::App;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::Response;
use openseat_deploy::deployment::DeployFrom;
use openseat_store::model;
use openseat_store::repo::{DeploymentRepo, IntegrationRepo};
use openseat_types::api::deployments::{
    CreateDeployment, Deployment, DeploymentLogQuery, DeploymentState,
};
use openseat_types::api::tokens::Needed;
use openseat_types::api::{Page, PageQuery, Timestamp, page_limit};
use openseat_types::id::{DeploymentId, SpaceName};
use openseat_types::{Error, ErrorCode};
use std::sync::Arc;

/// The most of a deployment's log one read that does not follow gives, as
/// the log file stores it. The rest follows with `Last-Event-ID`.
pub const MAX_UNFOLLOWED_BYTES: usize = 4 * 1024 * 1024;

fn state_out(state: model::DeploymentState) -> DeploymentState {
    match state {
        model::DeploymentState::Queued => DeploymentState::Queued,
        model::DeploymentState::Converting => DeploymentState::Converting,
        model::DeploymentState::Planning => DeploymentState::Planning,
        model::DeploymentState::Restoring => DeploymentState::Restoring,
        model::DeploymentState::Starting => DeploymentState::Starting,
        model::DeploymentState::Activating => DeploymentState::Activating,
        model::DeploymentState::Succeeded => DeploymentState::Succeeded,
        model::DeploymentState::Failed => DeploymentState::Failed,
        model::DeploymentState::Cancelled => DeploymentState::Cancelled,
    }
}

pub async fn deployment_out(
    app: &App,
    deployment: model::Deployment,
    space: &SpaceName,
) -> ApiResult<Deployment> {
    let state = state_out(deployment.state);
    let error = app.deployer.error_of(&deployment).await;
    let stored = match deployment.version_id {
        Some(id) => app.store.version(id).await?,
        None => None,
    };
    let version = stored.as_ref().and_then(|v| u32::try_from(v.number).ok());
    let image = match &stored {
        Some(v) => {
            crate::api::versions::image_ref(app, v.backend.as_deref(), v.image_id.as_deref())
                .await?
        }
        None => None,
    };
    let warnings = warnings_of(app, &deployment).await?;
    Ok(Deployment {
        id: deployment.id,
        space: space.clone(),
        bundle_id: deployment.bundle_id,
        foreign_bundle_id: deployment.foreign_bundle_id,
        keep_settings: deployment.keep_settings,
        run_id: deployment.run_id,
        source: app
            .store
            .deployment_source(deployment.id)
            .await?
            .map(crate::api::sources::deployed_source_out),
        state,
        // While it runs, the phase it is in; afterwards, the one that failed.
        phase: state.phase().or(error.as_ref().and_then(|e| e.phase)),
        version,
        error,
        user: user_name(app, deployment.user_id).await,
        trigger: deployment.trigger,
        created_at: Timestamp::from_millis(deployment.created_at),
        finished_at: deployment.finished_at.map(Timestamp::from_millis),
        warnings,
        image,
    })
}

/// What the deployment's backend lacks, as its log said it at the start
/// of the plan phase (C21): the backend of the version it made, else the
/// space's. A first deployment that ended before its backend was chosen
/// and recorded has none: which backend it would have gone to is not
/// known, so it shows no lines rather than another backend's. As the
/// backend is now: a probe since may have changed it.
async fn warnings_of(app: &App, deployment: &model::Deployment) -> ApiResult<Vec<String>> {
    use openseat_store::repo::BackendRepo;
    let recorded = match deployment.version_id {
        Some(version) => app.store.version_backend(version).await?,
        None => None,
    };
    let name = match recorded {
        Some(name) => Some(name),
        None => app.store.space_backend(deployment.space_id).await?,
    };
    // A space with jobs is told of its runs' column too (R9).
    let jobs = {
        use openseat_store::repo::SpaceRepo;
        app.store
            .space(deployment.space_id)
            .await?
            .is_some_and(|s| s.kind == model::SpaceKind::Job)
    };
    Ok(name
        .and_then(|name| {
            app.capabilities(&name)
                .map(|caps| openseat_deploy::deploy_log::backend_lines(&name, &caps, jobs))
        })
        .unwrap_or_default())
}

pub async fn create(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    Json(body): Json<CreateDeployment>,
) -> ApiResult<Response> {
    let granted = space_for(&app, &caller.p, &name, Role::Collaborator, Needed::Deploy).await?;
    // Nothing is built or started on a backend that lacks a protection
    // the operator requires. Checked here for the backend the space is
    // known to deploy to: the one it is on, or the only one. A space on
    // none yet, of a Hub with several, chooses at its plan phase from its
    // project file, and the set of backends checks the chosen one before
    // anything is built; a space on a backend that is no longer configured
    // fails there with `backend.unknown` (C32).
    let known = match &granted.space.backend {
        Some(name) => app.backends.get(name).is_some(),
        None => app.backends.names().len() == 1,
    };
    let (backend, missing) = if known {
        app.missing_protections(&granted.space, &crate::state::DEPLOYMENT_WORK)?
    } else {
        (String::new(), Vec::new())
    };
    if !missing.is_empty() {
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
    // A held foreign bundle is converted by the deployment (stage 3b).
    if let Some(held) = body.foreign_bundle_id {
        if body.bundle_id.is_some() || body.from_source.is_some() {
            return Err(super::invalid(
                "Give one of `bundle_id`, `foreign_bundle_id` and `from_source`.",
            ));
        }
        let deployment = app
            .deployer
            .create_deployment_of(
                granted.space.id,
                DeployFrom::Foreign(held),
                caller.user_id(),
                body.wait,
                body.keep_settings,
            )
            .await?;
        return Ok(accepted(
            &deployment_out(&app, deployment, &granted.space.name).await?,
        ));
    }
    if body.keep_settings && body.from_source.is_some() {
        // A deployment from a source takes the project file's settings,
        // as following does.
        return Err(super::invalid(
            "`keep_settings` applies to an uploaded or a held bundle, not to a deployment from \
             the space's Git source.",
        ));
    }
    let (bundle_id, fetched) = match (body.bundle_id, body.from_source) {
        (Some(bundle_id), None) => {
            // A bundle of another space is not one this caller may deploy
            // here.
            match app.store.bundle(bundle_id).await? {
                Some(bundle) if bundle.space_id == granted.space.id => {}
                _ => {
                    return Err(not_found(
                        "bundle with this id in the space; upload it first",
                    ));
                }
            }
            (bundle_id, None)
        }
        (None, Some(expected)) => {
            // Refused before anything is fetched, when it would be refused
            // after.
            if !body.wait {
                refuse_while_in_progress(&app, &granted.space).await?;
            }
            let (stored, source) =
                super::sources::fetch_for_deployment(&app, &caller, &granted.space, &expected)
                    .await?;
            (stored.bundle.id, Some((source, stored.existing)))
        }
        _ => {
            return Err(super::invalid(
                "Give either `bundle_id`, to deploy an uploaded bundle, or `from_source`, to \
                 deploy from the space's Git source.",
            ));
        }
    };
    let created = if body.keep_settings && fetched.is_none() {
        app.deployer
            .create_deployment_of(
                granted.space.id,
                DeployFrom::Bundle(bundle_id),
                caller.user_id(),
                body.wait,
                true,
            )
            .await
    } else {
        app.deployer
            .create_deployment_from(
                granted.space.id,
                bundle_id,
                caller.user_id(),
                body.wait,
                fetched.as_ref().map(|(source, _)| source.clone()),
            )
            .await
    };
    let deployment = match created {
        Ok(deployment) => deployment,
        Err(e) => {
            // A bundle fetched for this deployment alone is not left behind.
            if let Some((_, false)) = fetched {
                let _ = app
                    .deployer
                    .bundles()
                    .discard(granted.space.id, bundle_id)
                    .await;
            }
            return Err(e.into());
        }
    };
    Ok(accepted(
        &deployment_out(&app, deployment, &granted.space.name).await?,
    ))
}

/// `deploy.in_progress` if the space has a deployment that is not over.
async fn refuse_while_in_progress(app: &App, space: &model::Space) -> ApiResult<()> {
    let latest = app.store.list_deployments(space.id, None, 1).await?;
    if latest.iter().any(|d| !d.state.is_terminal()) {
        return Err(Error::new(
            ErrorCode::DeployInProgress,
            format!(
                "Space `{}` has a deployment in progress; wait for it to end, or deploy with \
                 `wait`.",
                space.name
            ),
        )
        .into());
    }
    Ok(())
}

pub async fn list(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    Query(query): Query<PageQuery>,
) -> ApiResult<Response> {
    let granted = space_for(&app, &caller.p, &name, Role::Collaborator, Needed::Read).await?;
    let limit = page_limit(query.limit);
    let before =
        match &query.after {
            Some(after) => Some(after.parse::<DeploymentId>().map_err(|_| {
                super::invalid("`after` is not the `next` of a page of this list.")
            })?),
            None => None,
        };
    // One more than the page, to know whether another page follows.
    let mut rows = app
        .store
        .list_deployments(granted.space.id, before, limit + 1)
        .await?;
    let more = rows.len() > limit as usize;
    rows.truncate(limit as usize);
    let next = if more {
        rows.last().map(|d| d.id.to_string())
    } else {
        None
    };
    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        items.push(deployment_out(&app, row, &granted.space.name).await?);
    }
    Ok(ok(&Page { items, next }))
}

/// The deployment with this id, if the caller may see its space.
async fn find(
    app: &App,
    caller: &Caller,
    id: &str,
    scope: Needed,
) -> ApiResult<(model::Deployment, SpaceName)> {
    let what = "deployment with this id";
    let id: DeploymentId = id.parse().map_err(|_| not_found(what))?;
    let Some(deployment) = app.store.deployment(id).await? else {
        return Err(not_found(what));
    };
    let granted = space_by_id_for(
        app,
        &caller.p,
        deployment.space_id,
        Role::Collaborator,
        scope,
        what,
    )
    .await?;
    Ok((deployment, granted.space.name))
}

pub async fn get(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let (deployment, space) = find(&app, &caller, &id, Needed::Read).await?;
    Ok(ok(&deployment_out(&app, deployment, &space).await?))
}

pub async fn cancel(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let (deployment, space) = find(&app, &caller, &id, Needed::Deploy).await?;
    let deployment = app.deployer.cancel_deployment(deployment.id).await?;
    Ok(accepted(&deployment_out(&app, deployment, &space).await?))
}

pub async fn log(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(id): Path<String>,
    Query(query): Query<DeploymentLogQuery>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let (deployment, _) = find(&app, &caller, &id, Needed::Read).await?;
    // A client that reconnects says what it has; the stream goes on after it.
    let after = sse::last_event_id(&headers)
        .and_then(|id| id.parse::<u64>().ok())
        .unwrap_or(0);
    let id = deployment.id;
    if !query.follow.unwrap_or(false) {
        // Bounded: a reader that wants more asks again after the last id.
        // On a thread for blocking work; the start is found without
        // reading what is before it.
        let frames = app
            .deployer
            .logs()
            .read_page(id, after, MAX_UNFOLLOWED_BYTES)
            .await?
            .iter()
            .map(|record| record.to_frame())
            .collect();
        return Ok(sse::finished(frames));
    }
    let mut follower = app.deployer.logs().follow(id, after);
    let space = deployment.space_id;
    super::follow::stream(
        &app,
        &caller,
        space,
        Role::Collaborator,
        move |sender: Sender| async move {
            // A read of the log that failed ends the stream (the follower has
            // logged it); the client resumes after the last id it got.
            while let Some(Ok(record)) = sender.until_closed(follower.next()).await.flatten() {
                if !sender.send(&record.to_frame()).await {
                    break;
                }
            }
        },
    )
}
