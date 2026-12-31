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
//! * no deployment of the space is in progress, and no commit of it is
//!   being fetched;
//! * the source owner may still deploy with it ([`FollowGuard`]);
//!   otherwise following stops with the guard's reason;
//! * the service did not refuse the owner's connection lately: after a
//!   refusal nothing is asked with it for the time the service asked, at
//!   most a day, or for an hour.
//!
//! A look only asks where each ref points, each answer bounded by
//! [`HEAD_DEADLINE`]. A service that cannot be reached, does not answer in
//! time, refuses, or says the ref is not there, is asked again at the next
//! poll; after an hour of that one `source.unreachable` event is recorded.
//! What the task knows of refusals and failures is kept in memory and
//! lost at a restart.
//!
//! When the ref points at a commit that is neither the active version's,
//! if that came from this source, nor the one tried last, the try is
//! recorded on the source and then the commit is fetched by its id and
//! deployed with the source owner as the deployment's user and the
//! trigger `follow`. The fetch runs in a task of its own, so that a large
//! or slow repository holds back no other space: at most one per space,
//! and at most [`MAX_FETCHES`] at once for the Hub; a space whose commit
//! finds no room is polled again at the next look. The deployment is
//! created only while the source is still followed by the same person
//! with that commit as the one tried: a person who turned following off,
//! set the source again, or rolled the space back meanwhile wins. A try
//! that made no deployment for that reason, or because a person's
//! deployment of the space started meanwhile, does not count.
//!
//! A commit tried and failed for the operator's or the Hub's fault is
//! tried again at the next poll, up to three tries; one that failed for
//! the bundle's or the caller's fault, or a third time, is given up:
//! `source.follow_failed` says so, and the source owner gets one mail
//! when mail is on. A commit found with its three tries used up but not
//! given up (the Hub stopped during its last try) is given up the same
//! way at the next poll.

use crate::Deployer;
use crate::locked;
use openseat_store::model::{Deployment, DeploymentSource, Millis, Owner, Source, Space};
use openseat_store::repo::Store;
use openseat_types::api::deployments::DeploymentTrigger;
use openseat_types::api::sources::FollowStop;
use openseat_types::error::{Error, ErrorCode, Fault, Result};
use openseat_types::id::{DeploymentId, IntegrationId, SpaceId, UserId};
use openseat_types::ports::{FollowGuard, FollowedSource, PollError, SourcePoller};
use serde_json::json;
use std::collections::{HashMap, HashSet};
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

/// How long a look waits for the service to say where one ref points.
pub const HEAD_DEADLINE: Duration = Duration::from_secs(30);

/// Fetches of followed commits under way at once, for the whole Hub.
pub const MAX_FETCHES: usize = 4;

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
    /// Spaces whose commit is being fetched and deployed.
    working: HashSet<SpaceId>,
    /// What those fetches did, since [`Deployer::follow_work_done`] last
    /// took it.
    done: FollowReport,
}

/// One fetch under way. Its space is free again when it is dropped, also
/// when its task broke off.
struct Fetching<S> {
    deployer: Deployer<S>,
    space: SpaceId,
    report: FollowReport,
}

impl<S> Drop for Fetching<S> {
    fn drop(&mut self) {
        let inner = &self.deployer.inner;
        let left = {
            let mut state = locked(&inner.follow_state);
            state.working.remove(&self.space);
            let report = std::mem::take(&mut self.report);
            state.done.deployed.extend(report.deployed);
            state.done.stopped.extend(report.stopped);
            state.done.failed += report.failed;
            state.working.len()
        };
        inner.follow_working.send_replace(left);
    }
}

/// What one look at the followed sources did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FollowReport {
    /// Sources whose ref was asked for.
    pub polled: usize,
    /// Fetches of a new commit started.
    pub fetching: usize,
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

pub(crate) fn followed(source: &Source) -> FollowedSource {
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
            let mut held_since: Option<(openseat_store::model::LeaseHeld, Millis)> = None;
            loop {
                if deployer.inner.jobs.released() {
                    return;
                }
                let now = deployer.now();
                let fresh = held_since.as_ref().is_some_and(|(_, at)| {
                    (0..crate::scheduler::LEASE_RENEW_AFTER).contains(&(now - at))
                });
                if !fresh {
                    held_since = deployer
                        .hold_scheduler_lease()
                        .await
                        .map(|lease| (lease, now));
                }
                // Every write of a look is made under the lease (C5).
                if let Some((lease, _)) = &held_since
                    && let Err(e) = openseat_store::under_lease(lease, deployer.tick_follow()).await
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
    /// polled, and the fetch of each new commit is started. Looks happen
    /// one at a time.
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
                    Some(before) if before < slot => due.push((source, before)),
                    _ => {}
                }
            }
        }
        for (source, before) in due {
            let space = source.space_id;
            if let Err(e) = self.poll_one(&parts, source, before, &mut report).await {
                tracing::warn!(%space, "a followed source could not be polled: {e}");
            }
        }
        Ok(report)
    }

    /// Waits until no fetch of a followed commit is under way, and
    /// returns what the fetches did since this was last asked. For tests.
    pub async fn follow_work_done(&self) -> FollowReport {
        let mut working = self.inner.follow_working.subscribe();
        let _ = working.wait_for(|n| *n == 0).await;
        std::mem::take(&mut locked(&self.inner.follow_state).done)
    }

    async fn poll_one(
        &self,
        parts: &Arc<FollowParts>,
        source: Source,
        slot_before: i64,
        report: &mut FollowReport,
    ) -> Result<()> {
        let store = &self.inner.store;
        let space = source.space_id;
        // A space this release does not run goes on following: its source
        // is left as it is, and the guard, whose answer could stop it, is
        // not asked.
        if self.left_to_newer(space).await? {
            return Ok(());
        }
        {
            let mut state = locked(&self.inner.follow_state);
            if state.working.contains(&space) {
                return Ok(());
            }
            if state.working.len() >= MAX_FETCHES {
                // No room for a fetch: the Git service is not asked
                // either, and the space waits for the next look.
                state.slots.insert(space, slot_before);
                return Ok(());
            }
        }
        if self.deployment_in_progress(space).await? {
            return Ok(());
        }
        // Read before the guard is asked: what it allows is allowed under
        // this owner. A deleted space is not followed.
        let Some(Space { owner, .. }) = store.space(space).await? else {
            return Ok(());
        };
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
        let answer = tokio::select! {
            answer = parts.poller.head(&wanted) => answer,
            () = self.inner.clock.sleep(HEAD_DEADLINE) => Err(PollError::Unreachable(format!(
                "no answer within {} seconds",
                HEAD_DEADLINE.as_secs()
            ))),
        };
        let commit = match answer {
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
                // Refused again and again is failing too.
                self.poll_failed(&source, &message);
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
            Some(row) if self.runs_here(&row).is_err() => return Ok(()),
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
        if source.tried_commit.as_deref() == Some(commit.as_str()) {
            if source.tried_given_up {
                return Ok(());
            }
            if source.tries >= MAX_TRIES {
                // Its tries were used up without an end that gave it up:
                // the Hub stopped during the last one.
                let error = Error::new(
                    ErrorCode::DeployInterrupted,
                    format!(
                        "commit {commit} was tried {} times without a result; the Hub \
                         stopped while it was tried",
                        source.tries
                    ),
                );
                self.followed_try_failed(space, source.set_by, &commit, &error, None, true)
                    .await?;
                return Ok(());
            }
        }
        // Room for one more fetch, or the space waits for the next look.
        {
            let mut state = locked(&self.inner.follow_state);
            if state.working.len() >= MAX_FETCHES {
                state.slots.insert(space, slot_before);
                return Ok(());
            }
            state.working.insert(space);
            let n = state.working.len();
            drop(state);
            self.inner.follow_working.send_replace(n);
        }
        let mut fetching = Fetching {
            deployer: self.clone(),
            space,
            report: FollowReport::default(),
        };
        // The try is recorded before the fetch, which can take minutes: a
        // Hub that stops during it counts it.
        let Some(tried) = store
            .try_followed_commit(space, source.revision, &commit, self.now())
            .await?
        else {
            return Ok(());
        };
        report.fetching += 1;
        let parts = Arc::clone(parts);
        tokio::spawn(async move {
            let deployer = fetching.deployer.clone();
            match deployer
                .deploy_followed(&parts, &source, &tried, &commit, owner)
                .await
            {
                Ok(Some(id)) => fetching.report.deployed.push(id),
                Ok(None) => {}
                Err(error) => {
                    fetching.report.failed += 1;
                    if let Err(e) = deployer
                        .followed_try_failed(space, tried.set_by, &commit, &error, None, true)
                        .await
                    {
                        tracing::warn!(%space, "a failed try of a commit could not be recorded: {e}");
                    }
                }
            }
            drop(fetching);
        });
        Ok(())
    }

    /// Fetches the commit and creates its deployment. `None` when no
    /// deployment was made because following changed meanwhile, or a
    /// deployment of the space started, or because the space moved or the
    /// account lost the right to deploy; the try is then taken back, and the
    /// next look asks the guard.
    /// `before` is the source as it was before the try, `tried` as the
    /// try left it.
    async fn deploy_followed(
        &self,
        parts: &FollowParts,
        before: &Source,
        tried: &Source,
        commit: &str,
        owner: Owner,
    ) -> Result<Option<DeploymentId>> {
        let not_made = |e: &Error| {
            matches!(
                e.code,
                ErrorCode::DeployInProgress
                    | ErrorCode::SourceChanged
                    | ErrorCode::NodeSpaceElsewhere
            )
        };
        let wanted = followed(tried);
        let fetched = match parts.poller.fetch(&wanted, commit).await {
            Ok(fetched) => fetched,
            Err(e) if not_made(&e) => {
                self.undo_try(before, tried).await;
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        let made = self
            .create_deployment_with(
                tried.space_id,
                fetched.bundle,
                tried.set_by,
                Some(DeploymentSource {
                    repository: tried.repository.clone(),
                    git_ref: tried.git_ref.clone(),
                    commit: commit.to_owned(),
                }),
                DeploymentTrigger::Follow,
                owner,
            )
            .await;
        let outcome = match made {
            Ok(row) => return Ok(Some(row.id)),
            Err(e)
                if not_made(&e)
                    || matches!(
                        e.code,
                        ErrorCode::ConflictRevision | ErrorCode::AuthForbidden
                    ) =>
            {
                self.undo_try(before, tried).await;
                Ok(None)
            }
            Err(e) => Err(e),
        };
        if !fetched.existing {
            let _ = self
                .inner
                .bundles
                .discard(tried.space_id, fetched.bundle)
                .await;
        }
        outcome
    }

    /// Takes back a try that made no deployment, if nothing changed the
    /// source since.
    async fn undo_try(&self, before: &Source, tried: &Source) {
        if let Err(e) = self
            .inner
            .store
            .undo_followed_try(tried.space_id, tried, before, self.now())
            .await
        {
            tracing::warn!(space = %tried.space_id, "a try of a commit could not be taken back: {e}");
        }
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
    /// `deploy.in_progress` is the caller's fault and passes: it is tried
    /// again.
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
        if self.left_to_newer(space).await? {
            return Ok(());
        }
        let Some(source) = store.source(space).await? else {
            return Ok(());
        };
        if source.tried_commit.as_deref() != Some(commit) {
            return Ok(());
        }
        // It only waited for too long, for another change of the space or a
        // place for its migration, and what it waited for passes.
        let waited = error.code == ErrorCode::DeployInProgress;
        let give_up = (matches!(error.fault, Fault::Bundle | Fault::Caller) && !waited)
            || crate::migration::was_lost(error)
            || source.tries >= MAX_TRIES;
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
    /// A rebuild names the source of the version it rebuilds; its failure
    /// says nothing of the commit, which is already active.
    pub(crate) async fn source_deployment_failed(&self, row: &Deployment, error: &Error) {
        let Some(fetched) = &row.source else {
            return;
        };
        if row.trigger == DeploymentTrigger::Rebuild {
            return;
        }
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

    /// Why a followed deployment may no longer change what the space
    /// runs, if it may not: the source is no longer followed by its user
    /// with its commit as the one tried, or that user may no longer
    /// deploy to the space ([`FollowGuard`]; following then stops with
    /// the guard's reason). Asked once it holds the space's gate, so that
    /// a person disabled or removed during the fetch and the build does
    /// not change what the space runs.
    pub(crate) async fn followed_may_not_go_on(&self, row: &Deployment) -> Result<Option<Error>> {
        // Before the guard, whose answer could stop following.
        if let Err(elsewhere) = self.space_to_run(row.space_id).await {
            return Ok(Some(elsewhere));
        }
        let cancelled = |why: String| Some(Error::new(ErrorCode::DeployCancelled, why));
        let Some(fetched) = &row.source else {
            return Ok(cancelled("the deployment has no source".to_owned()));
        };
        let source = self
            .inner
            .store
            .source(row.space_id)
            .await?
            .filter(|source| {
                source.follow
                    && source.set_by == row.user_id
                    && source.tried_commit.as_deref() == Some(fetched.commit.as_str())
                    && source.repository == fetched.repository
                    && source.git_ref == fetched.git_ref
            });
        let Some(source) = source else {
            return Ok(cancelled(
                "the space no longer follows its source with this commit; nothing was changed"
                    .to_owned(),
            ));
        };
        let Some(parts) = self.inner.follow.get().cloned() else {
            return Ok(None);
        };
        let Some(reason) = parts
            .guard
            .owner_can_deploy(&followed(&source), self.now())
            .await?
        else {
            return Ok(None);
        };
        self.stop_following(row.space_id, Some(source.revision), reason, None)
            .await?;
        Ok(cancelled(format!(
            "the person who set up following may no longer deploy to the space ({}); following \
             stopped and nothing was changed",
            reason.as_str()
        )))
    }

    /// Turns following off with `reason`, if it is on, and records
    /// `source.follow_stopped`. With `revision`, only while the source is
    /// at it. Returns whether it was turned off now. This release never
    /// turns it off for a space it does not run.
    pub(crate) async fn stop_following(
        &self,
        space: SpaceId,
        revision: Option<i64>,
        reason: FollowStop,
        actor: Option<UserId>,
    ) -> Result<bool> {
        if self.left_to_newer(space).await? {
            return Ok(false);
        }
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
    /// source is set again with `--follow`. Returns whether it was on. A
    /// space this release does not run is refused: it goes on following.
    pub async fn unfollow(&self, space: SpaceId, actor: UserId) -> Result<bool> {
        self.space_to_run(space).await?;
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
