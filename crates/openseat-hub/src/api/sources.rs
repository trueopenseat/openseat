//! The Git source of a space, and deploying from it (stage 2b).

use super::{ApiResult, Caller, Json, Role, no_content, ok, space_for, user_name};
use crate::state::App;
use axum::extract::{Path, State};
use axum::response::Response;
use openseat_deploy::bundle::StoredBundle;
use openseat_integrations::TokenProblem;
use openseat_store::model::{self, DeploymentSource, Space};
use openseat_store::repo::IntegrationRepo;
use openseat_types::api::Timestamp;
use openseat_types::api::integrations::{IntegrationKind, Template};
use openseat_types::api::sources::{
    DeployedSource, ExpectedSource, SetSource, Source, path_problem, ref_problem,
    repository_problem,
};
use openseat_types::api::tokens::Needed;
use openseat_types::event::{Event, EventSink};
use openseat_types::{Error, ErrorCode};
use std::sync::Arc;

pub fn deployed_source_out(source: DeploymentSource) -> DeployedSource {
    DeployedSource {
        repository: source.repository,
        git_ref: source.git_ref,
        commit: source.commit,
    }
}

async fn source_out(app: &App, source: &model::Source) -> ApiResult<Source> {
    let integration = app
        .store
        .integration(source.integration_id)
        .await?
        .map(|i| i.name)
        .unwrap_or_default();
    Ok(Source {
        integration,
        repository: source.repository.clone(),
        git_ref: source.git_ref.clone(),
        path: source.path.clone(),
        set_by: user_name(app, source.set_by).await,
        set_at: Timestamp::from_millis(source.set_at),
    })
}

fn not_set(space: &Space) -> super::ApiError {
    Error::new(
        ErrorCode::SourceNotSet,
        format!(
            "Space `{}` has no Git source. Set one with `openseat source set`.",
            space.name
        ),
    )
    .into()
}

pub async fn get(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    let granted = space_for(&app, &caller.p, &name, Role::Collaborator, Needed::Read).await?;
    let source = app
        .store
        .source(granted.space.id)
        .await?
        .ok_or_else(|| not_set(&granted.space))?;
    Ok(ok(&source_out(&app, &source).await?))
}

fn invalid_source(why: String) -> super::ApiError {
    Error::new(ErrorCode::SourceInvalid, why).into()
}

pub async fn put(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    Json(body): Json<SetSource>,
) -> ApiResult<Response> {
    let granted = space_for(&app, &caller.p, &name, Role::Collaborator, Needed::Deploy).await?;
    let now = app.now();
    // A stolen automation token must not be able to point a space at
    // another repository (B14).
    caller.p.require_recent_sign_in(now)?;
    let integration = super::integrations::by_name(&app, &body.integration).await?;
    if !integration.template.offers_sources() || integration.kind != IntegrationKind::User {
        return Err(Error::new(
            ErrorCode::IntegrationKindMismatch,
            format!(
                "`{}` is not a GitHub or GitLab integration of kind `user`, so it cannot be a \
                 space's source.",
                integration.name
            ),
        )
        .into());
    }
    let groups = integration.template == Template::Gitlab;
    if let Some(why) = repository_problem(&body.repository, groups) {
        return Err(invalid_source(why));
    }
    if let Some(why) = ref_problem(&body.git_ref) {
        return Err(invalid_source(why));
    }
    if let Some(why) = path_problem(&body.path) {
        return Err(invalid_source(why));
    }
    let connected = app
        .store
        .connection(caller.user_id(), integration.id)
        .await?
        .is_some_and(|c| c.state == openseat_types::api::integrations::ConnectionState::Ok);
    if !connected {
        return Err(connection_missing(&app, &integration.name));
    }
    let source = model::Source {
        space_id: granted.space.id,
        created_at: now,
        updated_at: now,
        revision: 1,
        integration_id: integration.id,
        repository: body.repository.clone(),
        git_ref: body.git_ref.clone(),
        path: body.path.clone(),
        set_by: caller.user_id(),
        set_at: now,
    };
    let stored = app.store.put_source(&source).await?;
    app.events.record(
        Event::new("source.set", now)
            .space(granted.space.id)
            .actor(caller.user_id(), Some(caller.ctx.client))
            .detail(serde_json::json!({
                "integration": integration.name,
                "repository": stored.repository,
                "ref": stored.git_ref,
                "path": stored.path,
            })),
    );
    Ok(ok(&source_out(&app, &stored).await?))
}

pub async fn delete(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    let granted = space_for(&app, &caller.p, &name, Role::Collaborator, Needed::Deploy).await?;
    if app.store.delete_source(granted.space.id).await? {
        app.events.record(
            Event::new("source.cleared", app.now())
                .space(granted.space.id)
                .actor(caller.user_id(), Some(caller.ctx.client)),
        );
    }
    Ok(no_content())
}

fn connection_missing(app: &App, integration: &str) -> super::ApiError {
    Error::new(
        ErrorCode::SourceConnectionMissing,
        format!(
            "You have no working connection to `{integration}`. Connect on {}{} and try again.",
            app.hub_origin,
            openseat_types::api::integrations::ACCOUNT_PAGE_PATH
        ),
    )
    .into()
}

/// Fetches the space's source with the caller's connection and stores it
/// as a bundle of the space.
pub async fn fetch_for_deployment(
    app: &App,
    caller: &Caller,
    space: &Space,
    expected: &ExpectedSource,
) -> ApiResult<(StoredBundle, DeploymentSource)> {
    // A CLI older than the Hub does not name the integration; it cannot
    // be told apart from a caller that does not care which one fetches.
    let Some(expected_integration) = &expected.integration else {
        return Err(Error::new(
            ErrorCode::RequestInvalid,
            "This deployment does not say which integration the source is expected to use. \
             Install the CLI release that matches the Hub, or name it in `from_source` as \
             `integration`.",
        )
        .into());
    };
    let source = app
        .store
        .source(space.id)
        .await?
        .ok_or_else(|| not_set(space))?;
    let Some(integration) = app.store.integration(source.integration_id).await? else {
        return Err(not_set(space));
    };
    if &integration.name != expected_integration
        || source.repository != expected.repository
        || source.git_ref != expected.git_ref
        || source.path != expected.path
    {
        let current = source_out(app, &source).await?;
        return Err(Error::new(
            ErrorCode::SourceChanged,
            format!(
                "The source of space `{}` is now {} `{}` at `{}`, path `{}`, set by {}: not what \
                 this deployment expected. Check it with `openseat source show` and deploy \
                 again.",
                space.name,
                current.integration,
                current.repository,
                current.git_ref,
                current.path,
                current.set_by
            ),
        )
        .with_detail(&current)
        .into());
    }
    let now = app.now();
    let access = match app
        .integrations
        .access_token(caller.user_id(), &integration, now)
        .await?
    {
        Ok(access) => access,
        Err(TokenProblem::Reconnect(_)) => {
            return Err(connection_missing(app, &integration.name));
        }
        Err(TokenProblem::Unavailable(why)) => {
            return Err(Error::new(
                ErrorCode::SourceUnavailable,
                format!("{} could not be reached: {why}", integration.display_name),
            )
            .into());
        }
    };
    // Removed when this request ends, also when its client goes away and
    // the request is cancelled; and at the next start, if the Hub stops.
    let tmp = app.layout.data_dir().join("tmp");
    let work = tokio::task::spawn_blocking(move || openseat_integrations::WorkDir::create(&tmp))
        .await
        .map_err(|e| Error::new(ErrorCode::StorageNoSpace, e.to_string()))?
        .map_err(|e| {
            Error::new(
                ErrorCode::StorageNoSpace,
                format!("cannot make a work directory: {e}"),
            )
        })?;
    let (bundle, commit) =
        fetch_into_bundle(app, space, &integration, &access, &source, &work).await?;
    drop(work);
    app.events.record(
        Event::new("source.fetched", now)
            .space(space.id)
            .actor(caller.user_id(), Some(caller.ctx.client))
            .detail(serde_json::json!({
                "repository": source.repository,
                "ref": source.git_ref,
                "commit": commit,
            })),
    );
    Ok((
        bundle,
        DeploymentSource {
            repository: source.repository,
            git_ref: source.git_ref,
            commit,
        },
    ))
}

async fn fetch_into_bundle(
    app: &App,
    space: &Space,
    integration: &model::Integration,
    access: &openseat_types::api::integrations::Sensitive,
    source: &model::Source,
    work: &openseat_integrations::WorkDir,
) -> ApiResult<(StoredBundle, String)> {
    use tokio::io::AsyncReadExt;
    let fetched = app
        .integrations
        .fetch(
            integration,
            access,
            &source.repository,
            &source.git_ref,
            &source.path,
            work,
        )
        .await?;
    let rejected = |e: Error| -> super::ApiError {
        if e.code == ErrorCode::DeployBundleRejected {
            Error::new(
                ErrorCode::SourceRejected,
                format!(
                    "The repository at {} is not a usable bundle: {}",
                    fetched.commit, e.message
                ),
            )
            .into()
        } else {
            e.into()
        }
    };
    let limit = app.deployer.bundles().limits().archive_bytes;
    let mut file = tokio::fs::File::open(&fetched.archive).await.map_err(|e| {
        Error::new(
            ErrorCode::SourceRejected,
            format!("the archive cannot be read: {e}"),
        )
    })?;
    let mut upload = app.deployer.bundles().begin(space.id);
    let mut buffer = vec![0u8; 64 * 1024];
    let mut sent = 0u64;
    loop {
        let n = file.read(&mut buffer).await.map_err(|e| {
            Error::new(
                ErrorCode::SourceRejected,
                format!("the archive cannot be read: {e}"),
            )
        })?;
        if n == 0 {
            break;
        }
        sent += n as u64;
        if sent > limit {
            return Err(Error::new(
                ErrorCode::SourceTooLarge,
                format!("The bundle made from the repository is larger than this Hub accepts ({limit} bytes packed)."),
            )
            .into());
        }
        upload.write(&buffer[..n]).await.map_err(rejected)?;
    }
    let stored = upload.finish(app.now()).await.map_err(rejected)?;
    Ok((stored, fetched.commit))
}
