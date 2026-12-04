//! Following a branch (stage 3a, C13–C15): the task that polls the
//! sources that are followed and deploys the commits they point at.
//!
//! The task runs under the `scheduler` lease, only when the Hub was
//! started with `sources.follow = true`. It polls each followed source
//! once every `sources.poll_interval`, at a moment of the interval worked
//! out from the space's id, so that the polls of many spaces are spread
//! over it. A source seen for the first time is polled at its next
//! moment, at most one interval later.
//!
//! Before each poll, nothing is asked of the Git service unless:
//!
//! * no deployment of the space is in progress;
//! * the source owner may still deploy with it ([`FollowGuard`]);
//!   otherwise following stops with the guard's reason;
//! * the service did not refuse the owner's connection lately: after a
//!   refusal nothing is asked with it for the time the service asked, at
//!   most a day, or for an hour.
//!
//! A service that cannot be reached, or says the ref is not there, is
//! asked again at the next poll; after an hour of that one
//! `source.unreachable` event is recorded. What the task knows of
//! refusals and failures is kept in memory and lost at a restart.
//!
//! When the ref points at a commit that is neither the active version's,
//! if that came from this source, nor the one tried last, the try is
//! recorded on the source and then the commit is fetched by its id and
//! deployed with the source owner as the deployment's user and the
//! trigger `follow`. The deployment is created only while the source is
//! still followed by the same person with that commit as the one tried:
//! a person who turned following off, set the source again, or rolled the
//! space back meanwhile wins. A commit tried and failed for the operator's
//! or the Hub's fault is tried again at the next poll, up to three tries;
//! one that failed for the bundle's or the caller's fault, or a third
//! time, is given up: `source.follow_failed` says so, and the source owner
//! gets one mail when mail is on.

use crate::Deployer;
use crate::locked;
use openseat_store::model::{Deployment, DeploymentSource, Millis, Source};
use openseat_store::repo::Store;
use openseat_types::api::deployments::DeploymentTrigger;
use openseat_types::api::sources::FollowStop;
use openseat_types::error::{Error, ErrorCode, Fault, Result};
use openseat_types::id::{DeploymentId, IntegrationId, SpaceId, UserId};
use openseat_types::ports::{FollowGuard, FollowedSource, PollError, SourcePoller};
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

/// Tries of one commit by following, in all.
pub const MAX_TRIES: i64 = 3;

const HOUR: Millis = 3_600_000;

/// How long nothing is asked with a connection the service refused,
/// when it did not say.
pub const REFUSED_WAIT: Millis = HOUR;

/// How long a source may fail to answer before `source.unreachable` is
/// recorded.
pub const UNREACHABLE_AFTER: Millis = HOUR;

/// What following needs from the Hub. Without it nothing is followed.
pub struct FollowParts {
    pub poller: Arc<dyn SourcePoller>,
    pub guard: Arc<dyn FollowGuard>,
    /// `sources.poll_interval`.
    pub interval: Duration,
}

/// What the task remembers between polls. Lost at a restart.
#[derive(Default)]
pub(crate) struct FollowState {
    /// The last moment each source was dealt with, as a count of
    /// intervals.
    slots: HashMap<SpaceId, i64>,
    /// Connections the service refused, by user and integration, and until
    /// when nothing is asked with them.
    refused: HashMap<(UserId, IntegrationId), Millis>,
    /// Sources that failed to answer: since when, and whether the event
    /// was recorded.
    failing: HashMap<SpaceId, (Millis, bool)>,
}

/// What one look at the followed sources did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FollowReport {
    /// Sources whose ref was asked for.
    pub polled: usize,
    /// Deployments created.
    pub deployed: Vec<DeploymentId>,
    /// Sources whose following stopped.
    pub stopped: Vec<(SpaceId, FollowStop)>,
    /// Commits fetched or deployed that failed before a deployment was
    /// made.
    pub failed: usize,
}

/// A number from 0 to `modulus - 1` that stays the same for a space
/// across restarts (FNV-1a of its id).
fn offset(space: SpaceId, modulus: Millis) -> Millis {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in space.to_string().bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    let modulus = u64::try_from(modulus.max(1)).unwrap_or(1);
    Millis::try_from(hash % modulus).unwrap_or(0)
}

fn followed(source: &Source) -> FollowedSource {
    FollowedSource {
        space: source.space_id,
        owner: source.set_by,
        integration: source.integration_id,
        repository: source.repository.clone(),
        git_ref: source.git_ref.clone(),
        path: source.path.clone(),
    }
}

impl<S: Store + 'static> Deployer<S> {
    /// Turns following on. The Hub calls it once at start when
    /// `sources.follow` is true; later calls change nothing.
    pub fn set_follow(&self, parts: FollowParts) {
        let _ = self.inner.follow.set(Arc::new(parts));
    }

    /// Whether following is on.
    pub fn follow_on(&self) -> bool {
        self.inner.follow.get().is_some()
    }

    /// Starts the task that polls the followed sources, under the
    /// `scheduler` lease. Does nothing when following is off or the task
    /// runs already.
    pub fn start_follower(&self) {
        if !self.follow_on() || self.inner.follow_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let deployer = self.clone();
        tokio::spawn(async move {
            let mut held_since: Option<Millis> = None;
            loop {
                if deployer.inner.jobs.released() {
                    return;
                }
                let now = deployer.now();
                let fresh = held_since.is_some_and(|at| {
                    (0..crate::scheduler::LEASE_RENEW_AFTER).contains(&(now - at))
                });
                if !fresh {
                    held_since = deployer.hold_scheduler_lease().await.then_some(now);
                }
                if held_since.is_some()
                    && let Err(e) = deployer.tick_follow().await
                {
                    tracing::warn!("the followed sources could not be looked at: {e}");
                }
                deployer
                    .inner
                    .clock
                    .sleep(crate::scheduler::LOOK_EVERY)
                    .await;
            }
        });
    }

    /// One look at the followed sources: those whose moment came are
    /// polled. Looks happen one at a time.
    pub async fn tick_follow(&self) -> Result<FollowReport> {
        let mut report = FollowReport::default();
        let Some(parts) = self.inner.follow.get().cloned() else {
            return Ok(report);
        };
        let _look = self.inner.follow_look.lock().await;
        let interval = Millis::try_from(parts.interval.as_millis())
            .unwrap_or(Millis::MAX)
            .max(1);
        let sources = self.inner.store.followed_sources().await?;
        let now = self.now();
        let mut due = Vec::new();
        {
            let mut state = locked(&self.inner.follow_state);
            state
                .slots
                .retain(|space, _| sources.iter().any(|s| s.space_id == *space));
            state
                .failing
                .retain(|space, _| sources.iter().any(|s| s.space_id == *space));
            state.refused.retain(|_, until| *until > now);
            for source in sources {
                let slot = (now - offset(source.space_id, interval)).div_euclid(interval);
                match state.slots.insert(source.space_id, slot) {
                    Some(before) if before < slot => due.push(source),
                    _ => {}
                }
            }
        }
        for source in due {
            let space = source.space_id;
            if let Err(e) = self.poll_one(&parts, source, &mut report).await {
                tracing::warn!(%space, "a followed source could not be polled: {e}");
            }
        }
        Ok(report)
    }

    async fn poll_one(
        &self,
        parts: &FollowParts,
        source: Source,
        report: &mut FollowReport,
    ) -> Result<()> {
        let store = &self.inner.store;
        let space = source.space_id;
        if self.deployment_in_progress(space).await? {
            return Ok(());
        }
        let wanted = followed(&source);
        let now = self.now();
        if let Some(reason) = parts.guard.owner_can_deploy(&wanted, now).await? {
            if self
                .stop_following(space, Some(source.revision), reason, None)
                .await?
            {
                report.stopped.push((space, reason));
            }
            return Ok(());
        }
        let key = (source.set_by, source.integration_id);
        if locked(&self.inner.follow_state)
            .refused
            .get(&key)
            .is_some_and(|until| *until > now)
        {
            return Ok(());
        }
        report.polled += 1;
        let commit = match parts.poller.head(&wanted).await {
            Ok(commit) => {
                locked(&self.inner.follow_state).failing.remove(&space);
                commit
            }
            Err(PollError::Refused { wait_ms, message }) => {
                let wait = wait_ms.unwrap_or(REFUSED_WAIT).max(0);
                tracing::info!(%space, "the Git service refused a poll for {wait} ms: {message}");
                locked(&self.inner.follow_state)
                    .refused
                    .insert(key, self.now().saturating_add(wait));
                return Ok(());
            }
            Err(PollError::ConnectionMissing) => {
                if self
                    .stop_following(
                        space,
                        Some(source.revision),
                        FollowStop::ConnectionMissing,
                        None,
                    )
                    .await?
                {
                    report.stopped.push((space, FollowStop::ConnectionMissing));
                }
                return Ok(());
            }
            Err(PollError::Unreachable(why) | PollError::NotFound(why)) => {
                self.poll_failed(&source, &why);
                return Ok(());
            }
        };

        // The commit of the active version, if it came from this source.
        let active = match store.space(space).await? {
            Some(row) => match row.active_version_id {
                Some(version) => store.version_source(version).await?.filter(|fetched| {
                    fetched.repository == source.repository && fetched.git_ref == source.git_ref
                }),
                None => None,
            },
            None => return Ok(()),
        };
        if active.is_some_and(|fetched| fetched.commit == commit) {
            return Ok(());
        }
        if source.tried_commit.as_deref() == Some(commit.as_str())
            && (source.tried_given_up || source.tries >= MAX_TRIES)
        {
            return Ok(());
        }
        // The try is recorded before the fetch, which can take minutes.
        let Some(tried) = store
            .try_followed_commit(space, source.revision, &commit, self.now())
            .await?
        else {
            return Ok(());
        };
        match self.deploy_followed(parts, &tried, &commit).await {
            Ok(Some(id)) => report.deployed.push(id),
            Ok(None) => {}
            Err(error) => {
                report.failed += 1;
                self.followed_try_failed(space, tried.set_by, &commit, &error, None, true)
                    .await?;
            }
        }
        Ok(())
    }

    /// Fetches the commit and creates its deployment. `None` when no
    /// deployment was made because following changed meanwhile, or a
    /// deployment of the space started.
    async fn deploy_followed(
        &self,
        parts: &FollowParts,
        source: &Source,
        commit: &str,
    ) -> Result<Option<DeploymentId>> {
        let wanted = followed(source);
        let fetched = parts.poller.fetch(&wanted, commit).await?;
        let made = self
            .create_deployment_with(
                source.space_id,
                fetched.bundle,
                source.set_by,
                false,
                Some(DeploymentSource {
                    repository: source.repository.clone(),
                    git_ref: source.git_ref.clone(),
                    commit: commit.to_owned(),
                }),
                DeploymentTrigger::Follow,
            )
            .await;
        let outcome = match made {
            Ok(row) => return Ok(Some(row.id)),
            Err(e) if matches!(e.code, ErrorCode::DeployInProgress) => Ok(None),
            Err(e) if e.code == ErrorCode::SourceChanged => Ok(None),
            Err(e) => Err(e),
        };
        if !fetched.existing {
            let _ = self
                .inner
                .bundles
                .discard(source.space_id, fetched.bundle)
                .await;
        }
        outcome
    }

    fn poll_failed(&self, source: &Source, why: &str) {
        let now = self.now();
        let report = {
            let mut state = locked(&self.inner.follow_state);
            let entry = state.failing.entry(source.space_id).or_insert((now, false));
            let report = !entry.1 && now - entry.0 >= UNREACHABLE_AFTER;
            entry.1 |= report;
            report
        };
        tracing::info!(space = %source.space_id, "a followed source did not answer: {why}");
        if report {
            self.event(
                "source.unreachable",
                source.space_id,
                None,
                None,
                json!({
                    "repository": source.repository,
                    "ref": source.git_ref,
                    "message": why,
                }),
            );
        }
    }

    async fn deployment_in_progress(&self, space: SpaceId) -> Result<bool> {
        let newest = self.inner.store.list_deployments(space, None, 1).await?;
        Ok(newest.first().is_some_and(|d| !d.state.is_terminal()))
    }

    /// After a try of `commit` failed, by following (`by_follow`) or by a
    /// person's deployment from the source: the commit is given up if the
    /// fault was the bundle's or the caller's, or this was its third try.
    /// Only following records `source.follow_failed` and mails the source
    /// owner, `user`, about a commit given up. A cancelled followed
    /// deployment is given up without a mail.
    pub(crate) async fn followed_try_failed(
        &self,
        space: SpaceId,
        user: UserId,
        commit: &str,
        error: &Error,
        deployment: Option<DeploymentId>,
        by_follow: bool,
    ) -> Result<()> {
        let store = &self.inner.store;
        let Some(source) = store.source(space).await? else {
            return Ok(());
        };
        if source.tried_commit.as_deref() != Some(commit) {
            return Ok(());
        }
        let give_up =
            matches!(error.fault, Fault::Bundle | Fault::Caller) || source.tries >= MAX_TRIES;
        if by_follow {
            self.event(
                "source.follow_failed",
                space,
                Some(user),
                Some(error.code),
                json!({
                    "repository": source.repository,
                    "ref": source.git_ref,
                    "commit": commit,
                    "deployment": deployment.map(|d| d.to_string()),
                    "tries": source.tries,
                    "tried_again": !give_up,
                    "message": error.message,
                }),
            );
        }
        if give_up
            && store
                .give_up_tried_commit(space, commit, self.now())
                .await?
            && by_follow
            && error.code != ErrorCode::DeployCancelled
            && self.mail_on()
        {
            store
                .enqueue_follow_mail(space, user, commit, error.code, deployment, self.now())
                .await?;
        }
        Ok(())
    }

    /// After a deployment from a source ended without success.
    pub(crate) async fn source_deployment_failed(&self, row: &Deployment, error: &Error) {
        let Some(fetched) = &row.source else {
            return;
        };
        let by_follow = row.trigger == DeploymentTrigger::Follow;
        if let Err(e) = self
            .followed_try_failed(
                row.space_id,
                row.user_id,
                &fetched.commit,
                error,
                Some(row.id),
                by_follow,
            )
            .await
        {
            tracing::warn!(space = %row.space_id, "a failed try of a commit could not be recorded: {e}");
        }
    }

    /// Whether a followed deployment may still change what the space
    /// runs: the source is followed by its user, with its commit as the
    /// one tried. Asked once it holds the space's gate.
    pub(crate) async fn still_followed(&self, row: &Deployment) -> Result<bool> {
        let Some(fetched) = &row.source else {
            return Ok(false);
        };
        Ok(self
            .inner
            .store
            .source(row.space_id)
            .await?
            .is_some_and(|source| {
                source.follow
                    && source.set_by == row.user_id
                    && source.tried_commit.as_deref() == Some(fetched.commit.as_str())
                    && source.repository == fetched.repository
                    && source.git_ref == fetched.git_ref
            }))
    }

    /// Turns following off with `reason`, if it is on, and records
    /// `source.follow_stopped`. With `revision`, only while the source is
    /// at it. Returns whether it was turned off now.
    pub(crate) async fn stop_following(
        &self,
        space: SpaceId,
        revision: Option<i64>,
        reason: FollowStop,
        actor: Option<UserId>,
    ) -> Result<bool> {
        let Some(stopped) = self
            .inner
            .store
            .stop_following(space, revision, reason, self.now())
            .await?
        else {
            return Ok(false);
        };
        self.event(
            "source.follow_stopped",
            space,
            actor,
            None,
            json!({
                "repository": stopped.repository,
                "ref": stopped.git_ref,
                "reason": reason.as_str(),
                "set_by": stopped.set_by.to_string(),
            }),
        );
        Ok(true)
    }

    /// `openseat source unfollow`: turns following off for good, until the
    /// source is set again with `--follow`. Returns whether it was on.
    pub async fn unfollow(&self, space: SpaceId, actor: UserId) -> Result<bool> {
        self.stop_following(space, None, FollowStop::Unfollowed, Some(actor))
            .await
    }

    /// A person rolled the space back or deployed an upload to it: the
    /// next push would undo that, so following stops (`superseded`).
    /// Returns whether following was on.
    pub(crate) async fn follow_superseded(&self, space: SpaceId, actor: UserId) -> Result<bool> {
        self.stop_following(space, None, FollowStop::Superseded, Some(actor))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_moment_of_a_space_stays_and_falls_in_the_interval() {
        let space = SpaceId::new();
        let a = offset(space, 300_000);
        assert_eq!(a, offset(space, 300_000));
        assert!((0..300_000).contains(&a));
        assert_eq!(offset(space, 1), 0);
    }
}
