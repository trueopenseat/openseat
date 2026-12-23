//! The Git source of a space, and deploying from it (stage 2b).

use super::{ApiResult, Caller, Json, no_content, ok, user_name};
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
use openseat_types::event::{Event, EventSink};
use openseat_types::permissions::Perm;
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
        follow: source.follow,
        tried_commit: source.tried_commit.clone(),
        tries: u32::try_from(source.tries).unwrap_or(u32::MAX),
        tried_given_up: source.tried_given_up,
        stopped_reason: source.stopped_reason,
    })
}

pub(crate) fn follow_owner_integration(space: &impl std::fmt::Display) -> super::ApiError {
    Error::new(
        ErrorCode::SourceFollowOwnerIntegration,
        format!(
            "Space `{space}` has an integration attached as its owner's, and follows its Git \
             source: whoever pushes would run with the owner's token. Turn following off with \
             `openseat source unfollow`, or detach the integration, first."
        ),
    )
    .into()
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
    let granted = caller.space(&app, &name).await?;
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

/// What `PUT` checks of a source before it writes it (and what a review of
/// a source set checks when it is prepared): the integration is a GitHub or
/// GitLab one of kind `user`, the parts of the source are valid, the
/// caller has a working connection, and `follow` is allowed. Answers the
/// integration, which must be the one with id `noted` when a review noted it
/// (the check and the write are one step, DB-31 (5)). The sign-in in person
/// is not checked here.
pub(crate) async fn check_set(
    app: &App,
    caller: &Caller,
    space: &Space,
    body: &SetSource,
    noted: Option<&str>,
) -> ApiResult<model::Integration> {
    let integration = super::attachments::integration_noted(app, &body.integration, noted).await?;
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
        return Err(connection_missing(app, &integration.name));
    }
    if body.follow {
        if !app.config.sources.follow {
            return Err(Error::new(
                ErrorCode::SourceFollowDisabled,
                "Following is off on this Hub: the operator has set `sources.follow = false`. \
                 Deploy with `openseat deploy --from-source`.",
            )
            .into());
        }
        let owner_attached = app
            .store
            .attachments(space.id)
            .await?
            .iter()
            .any(|a| a.attached_as == openseat_types::api::hub_socket::AttachedAs::Owner);
        if owner_attached {
            return Err(follow_owner_integration(&space.name));
        }
    }
    Ok(integration)
}

pub async fn put(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    Json(body): Json<SetSource>,
) -> ApiResult<Response> {
    put_noting(app, caller, name, body, None).await
}

/// [`put`] for a review, with the id of the integration the review noted.
pub async fn put_noting(
    app: Arc<App>,
    caller: Caller,
    name: String,
    body: SetSource,
    noted: Option<&str>,
) -> ApiResult<Response> {
    let granted = caller.space(&app, &name).await?;
    let now = app.now();
    // A stolen automation token must not be able to point a space at
    // another repository (B14).
    caller.p.require_recent_sign_in(now)?;
    // The first deployment that following makes applies the project file's
    // visibility, so a credential that may not give it does not turn
    // following on for a space never deployed (AC-18).
    if body.follow
        && granted.space.active_version_id.is_none()
        && !caller
            .p
            .grant()
            .covers(Some(&granted.space.name))
            .contains(Perm::SpaceAccessManage)
    {
        return Err(Error::new(
            ErrorCode::AuthForbidden,
            format!(
                "The token you are using does not cover `space.access.manage` in `{}`, and the \
                 first deployment may set who can open it. Sign in with `openseat login`, or \
                 deploy the space once first.",
                granted.space.name
            ),
        )
        .into());
    }
    let integration = check_set(&app, &caller, &granted.space, &body, noted).await?;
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
        follow: body.follow,
        tried_commit: None,
        tries: 0,
        tried_given_up: false,
        stopped_reason: None,
        poll_requested_at: None,
        early_polled_at: None,
    };
    if body.follow
        && let Some(at) = caller.p.signed_in_at
    {
        // The sign-in in person this request was just checked for is the
        // owner's last one, also when it came before the Hub recorded such
        // sign-ins: otherwise following would stop with `owner_inactive`
        // at its first poll.
        app.store.record_sign_in(caller.user_id(), at).await?;
    }
    let stored = match app.store.put_source(&source).await {
        Ok(stored) => stored,
        // An integration was attached as the owner's meanwhile.
        Err(openseat_store::repo::StoreError::Conflict) if body.follow => {
            return Err(follow_owner_integration(&granted.space.name));
        }
        Err(e) => return Err(e.into()),
    };
    app.events.record(
        Event::new("source.set", now)
            .space(granted.space.id)
            .actor(caller.user_id(), Some(caller.ctx.client))
            .detail(serde_json::json!({
                "integration": integration.name,
                "repository": stored.repository,
                "ref": stored.git_ref,
                "path": stored.path,
                "follow": stored.follow,
            })),
    );
    Ok(ok(&source_out(&app, &stored).await?))
}

/// `openseat source unfollow`: any collaborator may turn following off.
pub async fn unfollow(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    let granted = caller.space(&app, &name).await?;
    if app.store.source(granted.space.id).await?.is_none() {
        return Err(not_set(&granted.space));
    }
    app.deployer
        .unfollow(granted.space.id, caller.user_id())
        .await?;
    let source = app
        .store
        .source(granted.space.id)
        .await?
        .ok_or_else(|| not_set(&granted.space))?;
    Ok(ok(&source_out(&app, &source).await?))
}

pub async fn delete(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    let granted = caller.space(&app, &name).await?;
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
        fetch_into_bundle(app, space, &integration, &access, &source, None, &work).await?;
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

/// Fetches the source's ref, or the commit `commit` of its repository,
/// and stores it as a bundle of the space.
pub(crate) async fn fetch_into_bundle(
    app: &App,
    space: &Space,
    integration: &model::Integration,
    access: &openseat_types::api::integrations::Sensitive,
    source: &model::Source,
    commit: Option<&str>,
    work: &openseat_integrations::WorkDir,
) -> ApiResult<(StoredBundle, String)> {
    use tokio::io::AsyncReadExt;
    let fetched = match commit {
        None => {
            app.integrations
                .fetch(
                    integration,
                    access,
                    &source.repository,
                    &source.git_ref,
                    &source.path,
                    work,
                )
                .await?
        }
        Some(commit) => {
            app.integrations
                .fetch_commit(
                    integration,
                    access,
                    &source.repository,
                    commit,
                    &source.path,
                    work,
                )
                .await?
        }
    };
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
