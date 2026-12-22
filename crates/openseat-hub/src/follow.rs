//! What following a branch needs from the Hub (stage 3a): asking the Git
//! service where a ref points, and fetching a commit, with the source
//! owner's connection and through the same outbound rules as a deployment
//! from a source (stage 2b). Nothing here opens a new way out of the Hub.

use crate::state::App;
use openseat_deploy::FollowParts;
use openseat_integrations::TokenProblem;
use openseat_store::repo::{IntegrationRepo, SpaceRepo};
use openseat_types::event::{Event, EventSink};
use openseat_types::ports::{FetchedBundle, FollowedSource, PollError, PortFuture, SourcePoller};
use openseat_types::{Error, ErrorCode, Result};
use std::sync::{Arc, Weak};

/// [`SourcePoller`] over the Hub's integrations.
pub struct HubPoller {
    app: Weak<App>,
}

/// Turns following on when `sources.follow` is true.
pub fn set_up(app: &Arc<App>) {
    let sources = &app.config.sources;
    if !sources.follow {
        return;
    }
    let max_idle = i64::try_from(sources.follow_max_idle.as_millis()).unwrap_or(i64::MAX);
    app.deployer.set_follow(FollowParts {
        poller: Arc::new(HubPoller {
            app: Arc::downgrade(app),
        }),
        guard: Arc::new(
            openseat_auth::follow::StoreFollowGuard::new(Arc::new(app.store.clone()), max_idle)
                .with_roles(app.auth.role_watch()),
        ),
        interval: sources.poll_interval.as_std(),
    });
}

fn gone() -> Error {
    Error::new(ErrorCode::SourceUnavailable, "the Hub is stopping")
}

impl HubPoller {
    fn app(&self) -> Result<Arc<App>> {
        self.app.upgrade().ok_or_else(gone)
    }

    async fn head_now(&self, source: &FollowedSource) -> std::result::Result<String, PollError> {
        let app = self.app().map_err(|e| PollError::Unreachable(e.message))?;
        let integration = match app.store.integration(source.integration).await {
            Ok(Some(integration)) => integration,
            Ok(None) => return Err(PollError::ConnectionMissing),
            Err(e) => return Err(PollError::Unreachable(e.to_string())),
        };
        let access = match app
            .integrations
            .access_token(source.owner, &integration, app.now())
            .await
        {
            Ok(Ok(access)) => access,
            Ok(Err(TokenProblem::Reconnect(_))) => return Err(PollError::ConnectionMissing),
            Ok(Err(TokenProblem::Unavailable(why))) => return Err(PollError::Unreachable(why)),
            Err(e) => return Err(PollError::Unreachable(e.message)),
        };
        app.integrations
            .head(&integration, &access, &source.repository, &source.git_ref)
            .await
    }

    async fn fetch_now(&self, wanted: &FollowedSource, commit: &str) -> Result<FetchedBundle> {
        let app = self.app()?;
        let changed = || {
            Error::new(
                ErrorCode::SourceChanged,
                "the source changed while its commit was being fetched",
            )
        };
        let source = app.store.source(wanted.space).await?.ok_or_else(changed)?;
        if source.set_by != wanted.owner
            || source.integration_id != wanted.integration
            || source.repository != wanted.repository
            || source.git_ref != wanted.git_ref
            || source.path != wanted.path
        {
            return Err(changed());
        }
        let space = app.store.space(wanted.space).await?.ok_or_else(changed)?;
        let integration = app
            .store
            .integration(source.integration_id)
            .await?
            .ok_or_else(changed)?;
        let access = match app
            .integrations
            .access_token(source.set_by, &integration, app.now())
            .await?
        {
            Ok(access) => access,
            Err(TokenProblem::Reconnect(_)) => {
                return Err(Error::new(
                    ErrorCode::SourceConnectionMissing,
                    "the source owner has no working connection",
                ));
            }
            Err(TokenProblem::Unavailable(why)) => {
                return Err(Error::new(
                    ErrorCode::SourceUnavailable,
                    format!("{} could not be reached: {why}", integration.display_name),
                ));
            }
        };
        let tmp = app.layout.data_dir().join("tmp");
        let work =
            tokio::task::spawn_blocking(move || openseat_integrations::WorkDir::create(&tmp))
                .await
                .map_err(|e| Error::new(ErrorCode::StorageNoSpace, e.to_string()))?
                .map_err(|e| {
                    Error::new(
                        ErrorCode::StorageNoSpace,
                        format!("cannot make a work directory: {e}"),
                    )
                })?;
        let (stored, fetched) = crate::api::sources::fetch_into_bundle(
            &app,
            &space,
            &integration,
            &access,
            &source,
            Some(commit),
            &work,
        )
        .await
        .map_err(|e| {
            let body = *e.0;
            let mut error = Error::new(body.code, body.message);
            error.fault = body.fault;
            error
        })?;
        drop(work);
        app.events.record(
            Event::new("source.fetched", app.now())
                .space(space.id)
                .actor(source.set_by, None)
                .detail(serde_json::json!({
                    "repository": source.repository,
                    "ref": source.git_ref,
                    "commit": fetched,
                    "trigger": "follow",
                })),
        );
        Ok(FetchedBundle {
            bundle: stored.bundle.id,
            existing: stored.existing,
        })
    }
}

impl SourcePoller for HubPoller {
    fn head<'a>(
        &'a self,
        source: &'a FollowedSource,
    ) -> PortFuture<'a, std::result::Result<String, PollError>> {
        Box::pin(self.head_now(source))
    }

    fn fetch<'a>(
        &'a self,
        source: &'a FollowedSource,
        commit: &'a str,
    ) -> PortFuture<'a, Result<FetchedBundle>> {
        Box::pin(self.fetch_now(source, commit))
    }
}
