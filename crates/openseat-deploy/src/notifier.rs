//! Notifications (webhooks, W4): the sender of the outbox, and what an end
//! hands to the store so that its row is written with it.
//!
//! The rows are written by the store, in the transaction of the end they
//! report (`end_run`, `end_run_as`, `end_deployment`): this crate hands it
//! the facts that the body needs ([`NotifyFacts`]) when the space has a
//! notification. The sender works under the `scheduler` lease, by space and
//! not by row: a space is due when it has rows and its wait is over; it
//! sends the oldest row, one row of a space at a time, and at most
//! [`CALLS_AT_ONCE`] calls at once, of which at most [`FAILING_CALLS`] go to
//! spaces that are not proven (C15, C16, C29).
//!
//! A call is signed with the space's secret: `X-OpenSeat-Signature` is
//! `t=<seconds>,v1=<hex>`, the HMAC-SHA-256 of `<seconds>.<body>`. The send
//! is made, then recorded: a sender that stops between the two leaves the
//! row, which the next holder sends again, and the receiver drops the
//! second copy by `X-OpenSeat-Delivery`.

use crate::{Deployer, PrimaryAddress};
use futures_util::future::BoxFuture;
use futures_util::stream::{FuturesUnordered, StreamExt};
use hmac::{Hmac, Mac};
use openseat_secrets::{notify_secret_binding, notify_url_binding};
use openseat_store::StoreResult;
use openseat_store::model::{
    Deployment, DeploymentState, DueNotify, Millis, NotifyCaps, NotifyFacts, NotifyLane, NotifyRow,
    NotifyTold, NotifyWait, Owner, Proves, SpaceNotify,
};
use openseat_store::repo::Store;
use openseat_types::api::Timestamp;
use openseat_types::api::hooks::{NOTIFY_SECRET_PREFIX, NotifyCap, NotifyOn, NotifySettings};
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::id::{DeploymentId, SpaceId, UserId};
use openseat_types::ports::{NotifyAnswer, NotifyPost, NotifyPoster};
use serde_json::json;
use sha2::Sha256;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

/// Calls at once for the Hub (C16).
pub const CALLS_AT_ONCE: usize = 4;

/// Of them, at most this many go to spaces that are not proven (C29).
pub const FAILING_CALLS: usize = 2;

/// A row older than this is given up, whatever its space's wait (C15).
pub const GIVE_UP_AFTER: Millis = 24 * 60 * 60 * 1000;

/// What the outcome of a row given up for its age is called.
pub const EXPIRED: &str = "expired";

/// The shortest wait that a `Retry-After` can ask for: a receiver that
/// says `0` does not make the Hub call it again at the next look.
const MINUTE: Millis = 60_000;

/// The longest `Retry-After` that is honoured (C15).
const LONGEST_RETRY_AFTER: u64 = 2 * 60 * 60;

/// Rows one visit to a space sends at most, so that one space with many
/// rows does not hold a place for the whole look.
const ROWS_PER_VISIT: usize = 10;

/// A call ends after this long, so that a send is started only when it can
/// end within the lease.
const CALL_TIME: Millis = 10_000;

/// A look stops starting calls after this long, so that the lease is
/// renewed in time; what is left waits for the next look.
const LOOK_BUDGET: Millis = 10_000;

/// Spaces taken at one look.
const SPACES: u32 = 1_000;

/// What notifications need from the Hub. Without it they are off: no row
/// is written and the settings are refused with `notify.disabled`.
pub struct NotifyParts {
    pub poster: Arc<dyn NotifyPoster>,
    /// `server.hub_host`.
    pub hub_host: String,
    /// The caps of the outbox; the Hub's own are [`NotifyCaps::STANDARD`].
    pub caps: NotifyCaps,
}

/// What one look at the outbox did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NotifyReport {
    /// Calls made.
    pub sent: u32,
    /// Rows delivered.
    pub delivered: u32,
    /// Rows that stay for another try.
    pub retried: u32,
    /// Rows given up, by the answer or by their age.
    pub given_up: u32,
}

impl NotifyReport {
    fn add(&mut self, other: NotifyReport) {
        self.sent += other.sent;
        self.delivered += other.delivered;
        self.retried += other.retried;
        self.given_up += other.given_up;
    }
}

/// How long after its `failures`-th failure a space is tried again: the
/// mail outbox's steps, 1, 5 and 30 minutes and then 2 hours.
pub fn wait_after(failures: i64) -> Millis {
    crate::outbox::backoff(failures)
}

/// The signature header's value for `body` signed at `seconds`.
pub fn signature(secret: &[u8], seconds: i64, body: &[u8]) -> String {
    // HMAC takes a key of any length, so this cannot fail.
    let mut mac = Hmac::<Sha256>::new_from_slice(secret)
        .unwrap_or_else(|_| unreachable!("HMAC accepts every key length"));
    mac.update(seconds.to_string().as_bytes());
    mac.update(b".");
    mac.update(body);
    let tag = mac.finalize().into_bytes();
    let mut text = format!("t={seconds},v1=");
    for byte in tag {
        text.push_str(&format!("{byte:02x}"));
    }
    text
}

/// What an answer comes to for the row.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Then {
    Delivered,
    /// Stays; the space waits `wait` (a `Retry-After` when there was one).
    Retry {
        wait: Option<Millis>,
    },
    GiveUp,
}

/// The outcome word of an answer, and what follows (§4).
fn judge(answer: NotifyAnswer) -> (String, Then) {
    match answer {
        NotifyAnswer::Status {
            status,
            retry_after,
        } => match status {
            200..=299 => (status.to_string(), Then::Delivered),
            429 | 500..=599 => (
                status.to_string(),
                Then::Retry {
                    wait: retry_after
                        .filter(|seconds| *seconds <= LONGEST_RETRY_AFTER)
                        .map(|seconds| (Millis::try_from(seconds).unwrap_or(0) * 1000).max(MINUTE)),
                },
            ),
            300..=399 => ("redirect".to_owned(), Then::GiveUp),
            _ => (status.to_string(), Then::GiveUp),
        },
        NotifyAnswer::AddressRefused => ("address_refused".to_owned(), Then::GiveUp),
        NotifyAnswer::Connect => ("connect".to_owned(), Then::Retry { wait: None }),
        NotifyAnswer::Timeout => ("timeout".to_owned(), Then::Retry { wait: None }),
        NotifyAnswer::Tls => ("tls".to_owned(), Then::Retry { wait: None }),
    }
}

impl<S: Store + 'static> Deployer<S> {
    /// Turns notifications on. The Hub calls it once at start when
    /// `notifications.enabled` is set; later calls change nothing.
    pub fn set_notifications(&self, parts: NotifyParts) {
        let _ = self.inner.notify.set(Arc::new(parts));
    }

    /// Whether notifications are on.
    pub fn notifications_on(&self) -> bool {
        self.inner.notify.get().is_some()
    }

    pub(crate) fn notifications(&self) -> Option<Arc<NotifyParts>> {
        self.inner.notify.get().cloned()
    }

    /// What an end hands to the store when the space has a notification
    /// that is not suspended and `wanted` (the end is of a kind that is
    /// reported): `None` otherwise, and the end writes no row.
    pub(crate) async fn notify_facts(&self, space: SpaceId, wanted: bool) -> Option<NotifyFacts> {
        let parts = self.notifications()?;
        if !wanted {
            return None;
        }
        match self.inner.store.notify(space).await {
            Ok(Some(row)) if row.suspended.is_none() => {}
            Ok(_) => return None,
            Err(e) => {
                tracing::warn!(%space, "the notification of a space could not be read: {e}");
                return None;
            }
        }
        let space = match self.inner.store.space(space).await {
            Ok(Some(space)) => space,
            _ => return None,
        };
        let space_url = self
            .inner
            .config
            .space_address(&PrimaryAddress::generated(space.name.as_str()))
            .url;
        Some(NotifyFacts {
            hub: parts.hub_host.clone(),
            space_name: space.name.to_string(),
            space_url,
            caps: parts.caps,
        })
    }

    /// Writes the end of a deployment, with the row of its notification
    /// when it succeeded or failed and the space has one, and the proof of
    /// its tree when `proves` is given.
    pub(crate) async fn store_deployment_end(
        &self,
        last: &Deployment,
        expected: DeploymentState,
        proves: Option<&Proves<'_>>,
    ) -> StoreResult<()> {
        let store = &self.inner.store;
        let reported = matches!(
            last.state,
            DeploymentState::Succeeded | DeploymentState::Failed
        );
        let facts = if reported {
            self.notify_facts(last.space_id, true).await
        } else {
            None
        };
        let Some(facts) = facts else {
            match proves {
                Some(proves) => {
                    store
                        .update_deployment_proving(last, expected, proves)
                        .await?
                }
                None => store.update_deployment(last, expected).await?,
            };
            return Ok(());
        };
        let ended = match proves {
            Some(proves) => {
                store
                    .end_deployment_proving(last, expected, proves, &facts)
                    .await?
            }
            None => store.end_deployment(last, expected, &facts).await?,
        };
        self.notify_dropped(last.space_id, &ended.notify_dropped)
            .await;
        Ok(())
    }

    /// Writes the notification of the end of deployment `id`, which a sweep
    /// of the database wrote (a member declared gone, a succession at a
    /// join) and which so wrote no row (C14): the unattended case that
    /// reporting deployments is for. Called by the writer of the owed end,
    /// once per deployment; a row that waits for it already is not
    /// written again.
    pub(crate) async fn notify_swept_end(&self, id: DeploymentId) {
        let row = match self.inner.store.deployment(id).await {
            Ok(Some(row)) => row,
            _ => return,
        };
        let Some(facts) = self
            .notify_facts(
                row.space_id,
                matches!(
                    row.state,
                    DeploymentState::Succeeded | DeploymentState::Failed
                ),
            )
            .await
        else {
            return;
        };
        match self.inner.store.enqueue_deployment_notify(id, &facts).await {
            Ok(dropped) => self.notify_dropped(row.space_id, &dropped).await,
            Err(e) => tracing::warn!(deployment = %id, "a notification could not be written: {e}"),
        }
    }

    /// Records `notify.dropped`, once per space and clock hour, for rows
    /// that were dropped to make room (C29).
    pub(crate) async fn notify_dropped(&self, written: SpaceId, dropped: &[(SpaceId, NotifyCap)]) {
        if dropped.is_empty() {
            return;
        }
        let mut counts: BTreeMap<(SpaceId, &'static str), i64> = BTreeMap::new();
        for (space, cap) in dropped {
            *counts.entry((*space, cap.as_str())).or_default() += 1;
        }
        for ((space, cap), count) in counts {
            match self
                .inner
                .store
                .tell_notify(space, NotifyTold::Dropped, self.now())
                .await
            {
                Ok(true) => self.event(
                    "notify.dropped",
                    space,
                    None,
                    None,
                    json!({"cap": cap, "dropped": count, "written_to": written.to_string()}),
                ),
                Ok(false) => {}
                Err(e) => tracing::warn!(%space, "notify.dropped could not be counted: {e}"),
            }
        }
    }

    /// Records `notify.failed`, once per space and clock hour.
    async fn notify_failed(&self, space: SpaceId, count: i64, cause: &str) {
        match self
            .inner
            .store
            .tell_notify(space, NotifyTold::Failed, self.now())
            .await
        {
            Ok(true) => self.event(
                "notify.failed",
                space,
                None,
                None,
                json!({"given_up": count, "cause": cause}),
            ),
            Ok(false) => {}
            Err(e) => tracing::warn!(%space, "notify.failed could not be counted: {e}"),
        }
    }

    /// Starts the task that sends notifications, under the `scheduler`
    /// lease. Does nothing when notifications are off or the task runs
    /// already.
    pub fn start_notifier(&self) {
        if !self.notifications_on() || self.inner.notifier_started.swap(true, Ordering::SeqCst) {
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
                if let Some((lease, held)) = &held_since {
                    // No call is started once the lease may lapse before
                    // it ends, and every row is recorded under the lease
                    // (C5).
                    let until =
                        (now + LOOK_BUDGET).min(held + crate::scheduler::LEASE_TTL - CALL_TIME);
                    let looked =
                        openseat_store::under_lease(lease, deployer.tick_notifier_until(until))
                            .await;
                    if let Err(e) = looked {
                        tracing::warn!("the notification outbox could not be looked at: {e}");
                    }
                }
                deployer
                    .inner
                    .clock
                    .sleep(crate::scheduler::LOOK_EVERY)
                    .await;
            }
        });
    }

    /// One look at the outbox, for at most [`LOOK_BUDGET`].
    pub async fn tick_notifier(&self) -> Result<NotifyReport> {
        self.tick_notifier_until(self.now() + LOOK_BUDGET).await
    }

    /// One look that starts no call after `until`: what is left waits for
    /// the next look, as it is.
    async fn tick_notifier_until(&self, until: Millis) -> Result<NotifyReport> {
        let mut report = NotifyReport::default();
        let Some(parts) = self.notifications() else {
            return Ok(report);
        };
        // While the Hub may not work, its writes are refused: a call made
        // now could not be recorded, and would be made again (C58(2)).
        if !self.may_start() {
            return Ok(report);
        }
        let _look = self.inner.notifier_look.lock().await;
        let store = &self.inner.store;
        // A row 24 hours old is given up, whatever its space's wait.
        let now = self.now();
        for (space, count) in store
            .give_up_old_notify_rows(now - GIVE_UP_AFTER, EXPIRED, now)
            .await?
        {
            report.given_up += u32::try_from(count).unwrap_or(u32::MAX);
            self.notify_failed(space, count, EXPIRED).await;
        }
        // Two queries, one for each lane, so that a crowd of failing spaces
        // cannot fill the page and hide the proven ones, nor the other way
        // round; each lane is in the order of its oldest waiting row.
        let now = self.now();
        let mut proven = store
            .due_notify_spaces(now, Some(NotifyLane::Proven), SPACES)
            .await?
            .into_iter();
        let mut failing = store
            .due_notify_spaces(now, Some(NotifyLane::Failing), SPACES)
            .await?
            .into_iter();
        // The calls under way: at most four, of which at most two go to
        // failing spaces. A free place goes to a failing space first while
        // the lane has room, so that a never-delivered space is not left
        // behind a steady load of proven ones, and then to a proven one.
        let mut going: FuturesUnordered<BoxFuture<'_, (bool, NotifyReport)>> =
            FuturesUnordered::new();
        let mut failing_going = 0;
        let mut more_proven = true;
        loop {
            while going.len() < CALLS_AT_ONCE && self.now() < until && self.may_start() {
                let next = if failing_going < FAILING_CALLS
                    && let Some(due) = failing.next()
                {
                    Some((due, true))
                } else if more_proven {
                    let due = proven.next();
                    more_proven = due.is_some();
                    due.map(|due| (due, false))
                } else {
                    None
                };
                let Some((due, in_failing_lane)) = next else {
                    break;
                };
                failing_going += usize::from(in_failing_lane);
                let parts = &parts;
                going.push(Box::pin(async move {
                    let report = match self.send_space(parts, &due, until).await {
                        Ok(report) => report,
                        Err(e) => {
                            tracing::warn!(
                                space = %due.space_id,
                                "a notification could not be sent: {e}"
                            );
                            NotifyReport::default()
                        }
                    };
                    (in_failing_lane, report)
                }));
            }
            let Some((in_failing_lane, one)) = going.next().await else {
                break;
            };
            failing_going -= usize::from(in_failing_lane);
            report.add(one);
        }
        Ok(report)
    }

    /// Sends the rows of one space, oldest first and one at a time, while
    /// they are delivered and the look has time.
    async fn send_space(
        &self,
        parts: &NotifyParts,
        due: &DueNotify,
        until: Millis,
    ) -> Result<NotifyReport> {
        let store = &self.inner.store;
        let space = due.space_id;
        let mut report = NotifyReport::default();
        // The rows of a space this release does not run wait for a newer
        // node, which knows whose notification it is.
        if self.left_to_newer(space).await? {
            return Ok(report);
        }
        let mut failures = due.failures;
        for _ in 0..ROWS_PER_VISIT {
            // The notification is read before each row: a changed address
            // receives what waits, and a suspended one nothing.
            let Some(notify) = store.notify(space).await? else {
                return Ok(report);
            };
            if notify.suspended.is_some() {
                return Ok(report);
            }
            let rows = store.notify_rows(space).await?;
            let Some(row) = rows.into_iter().next() else {
                return Ok(report);
            };
            let Some(post) = self.post_of(space, &notify, &row) else {
                // The key that sealed the address is gone: only the
                // operator can bring it back. The row waits, as for a
                // receiver that cannot be reached.
                let wait = wait_after(failures + 1);
                let now = self.now();
                store
                    .notify_retry(space, notify.revision, row.id, now + wait, "key", now)
                    .await?;
                report.retried += 1;
                return Ok(report);
            };
            let answer = parts.poster.post(&post).await;
            report.sent += 1;
            let (outcome, then) = judge(answer);
            let now = self.now();
            match then {
                Then::Delivered => {
                    store
                        .notify_delivered(space, notify.revision, row.id, &outcome, now)
                        .await?;
                    report.delivered += 1;
                    failures = 0;
                    if self.now() >= until || !self.may_start() {
                        return Ok(report);
                    }
                }
                Then::Retry { wait } => {
                    let wait = wait.unwrap_or_else(|| wait_after(failures + 1));
                    store
                        .notify_retry(space, notify.revision, row.id, now + wait, &outcome, now)
                        .await?;
                    report.retried += 1;
                    return Ok(report);
                }
                Then::GiveUp => {
                    let wait = wait_after(failures + 1);
                    store
                        .notify_give_up(space, notify.revision, row.id, now + wait, &outcome, now)
                        .await?;
                    report.given_up += 1;
                    self.notify_failed(space, 1, &outcome).await;
                    return Ok(report);
                }
            }
        }
        Ok(report)
    }

    /// The space's notification as the API shows it: the host only.
    pub async fn notify_settings(&self, space: SpaceId) -> Result<NotifySettings> {
        let stored = self.inner.store.notify(space).await?.ok_or_else(not_set)?;
        self.notify_view(stored, None).await
    }

    async fn notify_view(
        &self,
        stored: SpaceNotify,
        secret: Option<String>,
    ) -> Result<NotifySettings> {
        let set_by = match stored.set_by {
            Some(id) => self.inner.store.user(id).await?.map(|u| u.name),
            None => None,
        };
        Ok(NotifySettings {
            host: stored.host,
            on: stored.on,
            set_by,
            revision: stored.revision,
            suspended: stored.suspended,
            last_outcome: stored.last_outcome,
            last_outcome_at: stored.last_outcome_at.map(Timestamp::from_millis),
            given_up: stored.given_up,
            dropped: stored.dropped,
            secret,
        })
    }

    fn refuse_when_off(&self) -> Result<()> {
        if self.notifications_on() {
            return Ok(());
        }
        Err(Error::new(
            ErrorCode::NotifyDisabled,
            "notifications are off on this Hub: the operator sets `notifications.enabled` to \
             `true` in `hub.toml`",
        ))
    }

    /// The signing secret of a notification: `oshn_` and 32 random bytes.
    fn new_notify_secret() -> Result<String> {
        let random = openseat_secrets::random_token().map_err(|e| {
            Error::new(
                ErrorCode::StorageDatabaseUnavailable,
                format!("a secret could not be made: {e}"),
            )
        })?;
        Ok(format!("{NOTIFY_SECRET_PREFIX}{random}"))
    }

    /// Sets the notification of `space`: `address` is checked by the caller
    /// (`https`, a host name, the rules of the Hub's lists). `revision` is
    /// the one the caller read, 0 for none. The address being the stored
    /// one, only `on` changes and the secret stays, except for a suspended
    /// notification, where every set makes a new secret (C30); another
    /// address makes a new secret and starts the space's wait over. The
    /// answer holds the secret when a new one was made.
    pub async fn set_notify(
        &self,
        space: &openseat_store::model::Space,
        actor: UserId,
        revision: i64,
        address: &NotifyAddress,
        on: NotifyOn,
    ) -> Result<NotifySettings> {
        self.refuse_when_off()?;
        let store = &self.inner.store;
        let existing = store.notify(space.id).await?;
        let current = existing.as_ref().map_or(0, |n| n.revision);
        if current != revision {
            return Err(Error::new(
                ErrorCode::ConflictRevision,
                "the notification was changed since it was read. Read it again and send the \
                 revision you read.",
            ));
        }
        let id = space.id.to_string();
        let same_address = match &existing {
            Some(row) if row.suspended.is_none() => self
                .inner
                .sealer
                .open(
                    &row.url_key_id,
                    &row.url_ciphertext,
                    &notify_url_binding(&id),
                )
                .is_ok_and(|open| open.as_slice() == address.url.as_bytes()),
            _ => false,
        };
        let now = self.now();
        let sealer = &self.inner.sealer;
        let seal = |plain: &[u8], binding: Vec<u8>| {
            sealer.seal(plain, &binding).map_err(|e| {
                Error::new(
                    ErrorCode::StorageDatabaseUnavailable,
                    format!("a notification could not be sealed: {e}"),
                )
            })
        };
        let (row, secret, wait) = match existing {
            Some(row) if same_address => {
                let mut row = row;
                row.on = on;
                row.set_by = Some(actor);
                row.updated_at = now;
                (row, None, NotifyWait::Keep)
            }
            existing => {
                let secret = Self::new_notify_secret()?;
                let (url_key_id, url_ciphertext) =
                    seal(address.url.as_bytes(), notify_url_binding(&id))?;
                let (secret_key_id, secret_ciphertext) =
                    seal(secret.as_bytes(), notify_secret_binding(&id))?;
                let replaced = existing.is_some();
                let mut row = existing.unwrap_or_else(|| fresh_notify(space.id, space.owner, now));
                row.host.clone_from(&address.host);
                row.url_key_id = url_key_id;
                row.url_ciphertext = url_ciphertext;
                row.secret_key_id = secret_key_id;
                row.secret_ciphertext = secret_ciphertext;
                row.on = on;
                row.set_by = Some(actor);
                // The owner is the one the space has now. A later change of
                // owner suspends the row in the change's own transaction; the
                // code that makes such a change must then call
                // `notify_owner_changed` (nothing calls it yet: spaces have
                // no ownership transfer).
                row.owner = space.owner;
                row.suspended = None;
                row.updated_at = now;
                if replaced {
                    self.event(
                        "notify.secret_rotated",
                        space.id,
                        Some(actor),
                        None,
                        json!({}),
                    );
                }
                (row, Some(secret), NotifyWait::Reset)
            }
        };
        let stored = store.put_notify(&row, revision, wait).await?;
        self.event(
            "notify.set",
            space.id,
            Some(actor),
            None,
            json!({"host": stored.host, "on": stored.on.as_str()}),
        );
        self.notify_view(stored, secret).await
    }

    /// A new signing secret for the space's notification, shown once.
    pub async fn rotate_notify(&self, space: SpaceId, actor: UserId) -> Result<NotifySettings> {
        self.refuse_when_off()?;
        let store = &self.inner.store;
        let mut row = store.notify(space).await?.ok_or_else(not_set)?;
        if row.suspended.is_some() {
            return Err(suspended_error());
        }
        let secret = Self::new_notify_secret()?;
        let (key_id, ciphertext) = self
            .inner
            .sealer
            .seal(
                secret.as_bytes(),
                &notify_secret_binding(&space.to_string()),
            )
            .map_err(|e| {
                Error::new(
                    ErrorCode::StorageDatabaseUnavailable,
                    format!("a notification could not be sealed: {e}"),
                )
            })?;
        row.secret_key_id = key_id;
        row.secret_ciphertext = ciphertext;
        row.set_by = Some(actor);
        row.updated_at = self.now();
        let revision = row.revision;
        let stored = store.put_notify(&row, revision, NotifyWait::Keep).await?;
        self.event("notify.secret_rotated", space, Some(actor), None, json!({}));
        self.notify_view(stored, Some(secret)).await
    }

    /// Writes one delivery of the event `test` for the space.
    pub async fn test_notify(&self, space: SpaceId) -> Result<()> {
        self.refuse_when_off()?;
        let row = self.inner.store.notify(space).await?.ok_or_else(not_set)?;
        if row.suspended.is_some() {
            return Err(suspended_error());
        }
        let Some(facts) = self.notify_facts(space, true).await else {
            return Err(not_set());
        };
        let enqueued = self
            .inner
            .store
            .enqueue_notify_test(space, &facts, self.now())
            .await?;
        self.notify_dropped(space, &enqueued.dropped).await;
        Ok(())
    }

    /// Removes the notification and the space's waiting rows. With
    /// `expected` (revision and creation time), only when the notification is
    /// that one, compared and
    /// deleted in one transaction: another revision is `conflict.revision`.
    pub async fn clear_notify(
        &self,
        space: SpaceId,
        actor: UserId,
        expected: Option<(i64, Millis)>,
    ) -> Result<()> {
        if !self.inner.store.clear_notify(space, expected).await? {
            return Err(not_set());
        }
        self.event("notify.cleared", space, Some(actor), None, json!({}));
        Ok(())
    }

    /// Records `notify.suspended` for a space whose owner changed from
    /// `from` to `to`, when it has a notification. The store suspended it in
    /// the change's own transaction (C30); the caller of the change says so
    /// here once the change is written.
    pub async fn notify_owner_changed(&self, space: SpaceId, from: UserId, to: UserId) {
        match self.inner.store.notify(space).await {
            Ok(Some(row)) if row.suspended.is_some() => self.event(
                "notify.suspended",
                space,
                None,
                None,
                json!({"reason": "owner_changed", "from": from.to_string(), "to": to.to_string()}),
            ),
            Ok(_) => {}
            Err(e) => tracing::warn!(%space, "a notification could not be read: {e}"),
        }
    }

    /// The call for `row`, as it is sent now: the address and the secret
    /// opened, and a signature made at this moment. `None` when either
    /// cannot be opened.
    fn post_of(&self, space: SpaceId, notify: &SpaceNotify, row: &NotifyRow) -> Option<NotifyPost> {
        let sealer = &self.inner.sealer;
        let id = space.to_string();
        let url = sealer
            .open(
                &notify.url_key_id,
                &notify.url_ciphertext,
                &notify_url_binding(&id),
            )
            .map_err(|e| tracing::warn!(%space, "a notification's address cannot be opened: {e}"))
            .ok()?;
        let secret = sealer
            .open(
                &notify.secret_key_id,
                &notify.secret_ciphertext,
                &notify_secret_binding(&id),
            )
            .map_err(|e| tracing::warn!(%space, "a notification's secret cannot be opened: {e}"))
            .ok()?;
        let url = String::from_utf8(url.to_vec()).ok()?;
        let body = row.payload.clone().into_bytes();
        let seconds = self.now() / 1000;
        Some(NotifyPost {
            url,
            headers: vec![
                ("X-OpenSeat-Event", row.event.clone()),
                ("X-OpenSeat-Delivery", row.id.to_string()),
                ("X-OpenSeat-Signature", signature(&secret, seconds, &body)),
            ],
            body,
        })
    }
}

fn not_set() -> Error {
    Error::new(
        ErrorCode::NotifyNotSet,
        "this space has no notification. Set one with `openseat notify --url <address>`",
    )
}

fn suspended_error() -> Error {
    Error::new(
        ErrorCode::NotifySuspended,
        "this space's notification is suspended because its owner changed. The new owner sets \
         an address again with `openseat notify --url <address>`, which makes a new secret, or \
         clears it",
    )
}

/// An empty row for a notification that is set for the first time.
fn fresh_notify(space: SpaceId, owner: Owner, now: Millis) -> SpaceNotify {
    SpaceNotify {
        space_id: space,
        created_at: now,
        updated_at: now,
        revision: 0,
        host: String::new(),
        url_key_id: String::new(),
        url_ciphertext: Vec::new(),
        secret_key_id: String::new(),
        secret_ciphertext: Vec::new(),
        on: NotifyOn::Failure,
        set_by: None,
        owner,
        suspended: None,
        failures: 0,
        next_attempt_at: 0,
        dead: false,
        delivered_once: false,
        last_outcome: None,
        last_outcome_at: None,
        given_up: 0,
        dropped: 0,
        told_hour: 0,
    }
}

/// An address a notification may be set to, as the Hub checked it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotifyAddress {
    pub url: String,
    pub host: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_signature_is_the_hmac_of_the_time_a_dot_and_the_body() {
        let a = signature(b"Jefe", 1, b"x");
        assert!(a.starts_with("t=1,v1="));
        assert_eq!(a.len(), "t=1,v1=".len() + 64);
        assert_ne!(a, signature(b"Jefe", 2, b"x"));
        assert_ne!(a, signature(b"Jefe", 1, b"y"));
        assert_ne!(a, signature(b"Jeff", 1, b"x"));
    }

    #[test]
    fn the_answers_are_judged_as_the_design_says() {
        let status = |status, retry_after| NotifyAnswer::Status {
            status,
            retry_after,
        };
        assert_eq!(judge(status(204, None)).1, Then::Delivered);
        assert_eq!(
            judge(status(503, None)),
            ("503".into(), Then::Retry { wait: None })
        );
        assert_eq!(
            judge(status(429, Some(120))).1,
            Then::Retry {
                wait: Some(120_000)
            }
        );
        // A `Retry-After` longer than two hours is not honoured.
        assert_eq!(
            judge(status(429, Some(2 * 60 * 60 + 1))).1,
            Then::Retry { wait: None }
        );
        assert_eq!(judge(status(302, None)), ("redirect".into(), Then::GiveUp));
        assert_eq!(judge(status(404, None)).1, Then::GiveUp);
        assert_eq!(judge(status(400, None)).1, Then::GiveUp);
        assert_eq!(judge(NotifyAnswer::Connect).1, Then::Retry { wait: None });
        assert_eq!(judge(NotifyAnswer::Timeout).1, Then::Retry { wait: None });
        assert_eq!(judge(NotifyAnswer::Tls).1, Then::Retry { wait: None });
        assert_eq!(
            judge(NotifyAnswer::AddressRefused),
            ("address_refused".into(), Then::GiveUp)
        );
    }
}
