//! Mail about runs (stage 3a): a space's mail settings, and the outbox.
//!
//! When a run ends in a way that causes mail, the update that records its
//! end also writes one outbox row per entry of the space's list
//! ([`mail_kind`]). A task under the `scheduler` lease takes the rows that
//! are due and works out who each one names at that moment (C10): an
//! entry names a role or an address, not a person. A person gets one mail
//! per run, whichever entries name them.
//!
//! Each mail counts against the space's clock hour and the Hub's. The
//! recipients of a run are served owner first, then collaborators, listed
//! addresses and viewers; when a limit is reached the rest are dropped,
//! and one `mail.rate_limited` event per space and hour says how many. A
//! mail to the owner about a failure is exempt from the space's limit and
//! does not count against it.
//!
//! A mail the server refuses for good is given up at once. One it refuses
//! for now, or a server that cannot be reached, is tried again after 1, 5
//! and 30 minutes and then every 2 hours; a row older than 24 hours is
//! given up. When mails of a run were given up, one `mail.send_failed`
//! event names the space, the run and how many, and no address.
//!
//! A mail to a source owner about a commit that following gave up on
//! (`follow_failed`, stage 3a) is one row with no run. It goes only to a
//! person who is still the owner or a collaborator of the space and has
//! not switched mail off. It is exempt from the space's limit, counts
//! against the Hub's, and is tried again as a mail about a run is.
//!
//! The Hub hands the deployer the sender, the recipients and the text of a
//! mail ([`MailParts`]); this crate depends on none of their crates.

use crate::{Deployer, PrimaryAddress};
use openseat_store::model::{MailKind, Millis, OutboxRow, SpaceKind, SpaceMail};
use openseat_store::repo::Store;
use openseat_types::api::mail::{MailSettings, SetMailSettings};
use openseat_types::api::runs::{RunState, RunTrigger};
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::id::{RunId, SpaceId, UserId};
use openseat_types::mail::{
    Address, Entry, FollowMailFacts, MailFacts, MailMessage, MailReason, MailResult, MailRole,
    check_list,
};
use openseat_types::ports::{MailSender, Recipients};
use serde_json::json;
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;

/// Writes the text of one mail. The Hub passes `openseat_mail::compose`.
pub type Compose = Arc<dyn Fn(&MailFacts) -> MailMessage + Send + Sync>;

/// Writes the text of a mail about a commit that following gave up on.
/// The Hub passes `openseat_mail::compose_follow_failed`.
pub type ComposeFollow = Arc<dyn Fn(&FollowMailFacts) -> MailMessage + Send + Sync>;

/// What mail needs from the Hub. Without it, mail is off: nothing goes to
/// the outbox and settings are refused with `mail.not_configured`.
pub struct MailParts {
    pub sender: Arc<dyn MailSender>,
    pub recipients: Arc<dyn Recipients>,
    pub compose: Compose,
    pub compose_follow: ComposeFollow,
    /// `server.hub_host`, for the subject.
    pub hub_host: String,
    /// `email.allowed_domains`.
    pub allowed_domains: Vec<String>,
    /// `limits.mail_per_space_per_hour`.
    pub per_space_per_hour: u32,
    /// `limits.mail_per_hour`.
    pub per_hour: u32,
}

const MINUTE: Millis = 60_000;
const HOUR: Millis = 60 * MINUTE;

/// A row older than this is given up.
pub const GIVE_UP_AFTER: Millis = 24 * HOUR;

/// Rows taken at one look.
const BATCH: u32 = 100;

/// A look stops taking new runs after this long, so that the lease is
/// renewed in time; what is left waits for the next look.
const LOOK_BUDGET: Millis = 10_000;

/// How long after its `attempts`-th failed attempt a row is tried again.
pub fn backoff(attempts: i64) -> Millis {
    match attempts {
        ..=1 => MINUTE,
        2 => 5 * MINUTE,
        3 => 30 * MINUTE,
        _ => 2 * HOUR,
    }
}

/// Which list a run's end uses, if any: none while the run will be tried
/// again, for a cancelled run, and for a run of a deployment or a
/// rollback (the person doing it is watching). A retry only follows a run
/// started by a schedule, the API or the space itself, so its own trigger
/// says enough.
pub fn mail_kind(trigger: RunTrigger, state: RunState, retried: bool) -> Option<MailKind> {
    if retried
        || !matches!(
            trigger,
            RunTrigger::Api | RunTrigger::Retry | RunTrigger::SelfAccess | RunTrigger::Schedule
        )
    {
        return None;
    }
    match state {
        RunState::Succeeded => Some(MailKind::Success),
        RunState::Failed | RunState::TimedOut | RunState::Lost => Some(MailKind::Failure),
        RunState::Queued | RunState::Running | RunState::Cancelled => None,
    }
}

/// The start of the clock hour of `at`.
fn hour_of(at: Millis) -> Millis {
    at - at.rem_euclid(HOUR)
}

/// What one look at the outbox did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OutboxReport {
    pub sent: usize,
    /// Dropped by a limit.
    pub dropped: usize,
    /// Given up: refused for good, or too old.
    pub given_up: usize,
    /// Left to be tried again.
    pub postponed: usize,
}

/// One person a row names.
struct Target {
    address: Address,
    why: MailReason,
    /// A failure mail to the owner: exempt from the space's limit.
    exempt: bool,
}

impl<S: Store + 'static> Deployer<S> {
    /// Turns mail on. The Hub calls it once at start when `email.host` is
    /// set; later calls change nothing.
    pub fn set_mail(&self, parts: MailParts) {
        let _ = self.inner.mail.set(Arc::new(parts));
    }

    /// Whether mail is on.
    pub fn mail_on(&self) -> bool {
        self.inner.mail.get().is_some()
    }

    pub(crate) fn mail(&self) -> Option<Arc<MailParts>> {
        self.inner.mail.get().cloned()
    }

    /// The space's mail settings, with empty lists when none are set.
    pub async fn mail_settings(&self, space: SpaceId) -> Result<MailSettings> {
        let stored = self.inner.store.mail_settings(space).await?;
        self.settings_view(stored).await
    }

    /// Sets the space's mail settings. The caller has checked that `actor`
    /// owns the space.
    ///
    /// Errors: `mail.not_configured`, `mail.not_job`, `mail.invalid`,
    /// `mail.recipient_not_allowed`.
    pub async fn set_mail_settings(
        &self,
        space: SpaceId,
        actor: UserId,
        wanted: &SetMailSettings,
    ) -> Result<MailSettings> {
        let Some(mail) = self.mail() else {
            return Err(Error::new(
                ErrorCode::MailNotConfigured,
                "this Hub sends no mail: the operator has set no `email.host`",
            ));
        };
        let space = self.space(space).await?;
        if space.kind == SpaceKind::Service {
            return Err(Error::new(
                ErrorCode::MailNotJob,
                format!(
                    "space `{}` is a service; only the runs of scripts and documents are mailed",
                    space.name
                ),
            ));
        }
        let text = |entries: Vec<Entry>| entries.iter().map(Entry::to_string).collect();
        let on_success = text(check_list(
            "on_success",
            &wanted.on_success,
            &mail.allowed_domains,
        )?);
        let on_failure = text(check_list(
            "on_failure",
            &wanted.on_failure,
            &mail.allowed_domains,
        )?);
        let now = self.now();
        let stored = self
            .inner
            .store
            .put_mail_settings(&SpaceMail {
                space_id: space.id,
                created_at: now,
                updated_at: now,
                revision: 1,
                on_success,
                on_failure,
                set_by: Some(actor),
            })
            .await?;
        let view = self.settings_view(stored).await?;
        self.event(
            "space.mail_changed",
            space.id,
            Some(actor),
            None,
            json!({ "on_success": view.on_success, "on_failure": view.on_failure }),
        );
        Ok(view)
    }

    async fn settings_view(&self, stored: Option<SpaceMail>) -> Result<MailSettings> {
        let Some(stored) = stored else {
            return Ok(MailSettings::default());
        };
        let set_by = match stored.set_by {
            Some(id) => self.inner.store.user(id).await?.map(|u| u.name),
            None => None,
        };
        Ok(MailSettings {
            on_success: stored.on_success,
            on_failure: stored.on_failure,
            set_by,
        })
    }

    /// Starts the task that sends the outbox's mail, under the `scheduler`
    /// lease. Does nothing when mail is off or the task runs already.
    pub fn start_outbox(&self) {
        if !self.mail_on() || self.inner.outbox_started.swap(true, Ordering::SeqCst) {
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
                    && let Err(e) = deployer.tick_outbox().await
                {
                    tracing::warn!("the outbox could not be looked at: {e}");
                }
                deployer
                    .inner
                    .clock
                    .sleep(crate::scheduler::LOOK_EVERY)
                    .await;
            }
        });
    }

    /// One look at the outbox: the rows that are due, run by run.
    pub async fn tick_outbox(&self) -> Result<OutboxReport> {
        let mut report = OutboxReport::default();
        let Some(mail) = self.mail() else {
            return Ok(report);
        };
        let started = self.now();
        let rows = self.inner.store.due_mail(started, BATCH).await?;
        // The rows of each run, in the order the runs came.
        let mut runs: Vec<(RunId, Vec<OutboxRow>)> = Vec::new();
        // The rows about commits that following gave up on.
        let mut follows: Vec<OutboxRow> = Vec::new();
        for row in rows {
            let Some(run) = row.run_id else {
                follows.push(row);
                continue;
            };
            match runs.iter_mut().find(|(id, _)| *id == run) {
                Some((_, list)) => list.push(row),
                None => runs.push((run, vec![row])),
            }
        }
        // Set once the server could not be reached: the rest wait.
        let mut server_down = false;
        let mut dropped: BTreeMap<SpaceId, (Option<RunId>, i64)> = BTreeMap::new();
        for (run, rows) in runs {
            if self.now() - started > LOOK_BUDGET {
                break;
            }
            if let Err(e) = self
                .mail_run(
                    &mail,
                    run,
                    rows,
                    &mut server_down,
                    &mut dropped,
                    &mut report,
                )
                .await
            {
                tracing::warn!(%run, "the mail of a run could not be dealt with: {e}");
            }
        }
        for row in follows {
            if self.now() - started > LOOK_BUDGET {
                break;
            }
            let space = row.space_id;
            if let Err(e) = self
                .mail_follow(&mail, row, &mut server_down, &mut dropped, &mut report)
                .await
            {
                tracing::warn!(%space, "a mail about a followed commit could not be dealt with: {e}");
            }
        }
        // One event per space and hour, from the look that first dropped.
        let hour = hour_of(started);
        for (space, (run, count)) in dropped {
            let before = self
                .inner
                .store
                .add_mail_count(Some(space), hour, 0, count)
                .await?;
            if before.dropped == 0 {
                self.event(
                    "mail.rate_limited",
                    space,
                    None,
                    None,
                    json!({
                        "run": run.map(|r| r.to_string()),
                        "dropped": count,
                        "hour": hour,
                    }),
                );
            }
        }
        Ok(report)
    }

    /// Deals with the due rows of one run.
    async fn mail_run(
        &self,
        mail: &MailParts,
        run: RunId,
        mut rows: Vec<OutboxRow>,
        server_down: &mut bool,
        dropped: &mut BTreeMap<SpaceId, (Option<RunId>, i64)>,
        report: &mut OutboxReport,
    ) -> Result<()> {
        let store = &self.inner.store;
        let Some(first) = rows.first().cloned() else {
            return Ok(());
        };
        let Some(space) = store.space(first.space_id).await? else {
            let ids: Vec<_> = rows.iter().map(|r| r.id).collect();
            return Ok(store.delete_mail(&ids).await?);
        };
        // Who has been dealt with already, by an earlier look.
        let mut done: HashSet<String> = rows.iter().flat_map(|r| r.done.clone()).collect();
        let mut given_up = rows.iter().map(|r| r.given_up).max().unwrap_or(0);
        let rank = |row: &OutboxRow| Entry::parse(&row.entry).map_or(u8::MAX, |e| e.rank());
        rows.sort_by_key(rank);
        let url = self
            .inner
            .config
            .space_address(&PrimaryAddress::generated(space.name.as_str()))
            .url;
        for row in &rows {
            let now = self.now();
            let expired = now - row.created_at >= GIVE_UP_AFTER;
            let targets = self.targets(mail, &space, row).await?;
            let mut pending = false;
            for target in targets {
                let key = target.address.key();
                if done.contains(&key) {
                    continue;
                }
                if expired {
                    done.insert(key);
                    given_up += 1;
                    report.given_up += 1;
                    continue;
                }
                if *server_down {
                    pending = true;
                    continue;
                }
                let hour = hour_of(now);
                let hub = store.mail_count(None, hour).await?;
                let here = store.mail_count(Some(space.id), hour).await?;
                // A drop in this look means a limit was reached; it stays
                // reached for the hour.
                let over_hub = hub.sent >= i64::from(mail.per_hour);
                let over_space = !target.exempt
                    && (here.sent >= i64::from(mail.per_space_per_hour)
                        || dropped.contains_key(&space.id));
                if over_hub || over_space {
                    done.insert(key);
                    dropped.entry(space.id).or_insert((Some(run), 0)).1 += 1;
                    report.dropped += 1;
                    continue;
                }
                let facts = MailFacts {
                    hub_host: mail.hub_host.clone(),
                    space: space.name.to_string(),
                    title: space.title.clone(),
                    version: row.version_number,
                    run,
                    started_at: row.started_at,
                    finished_at: row.finished_at,
                    result: match row.result {
                        RunState::Succeeded => MailResult::Succeeded,
                        RunState::TimedOut => MailResult::TimedOut,
                        RunState::Lost => MailResult::Lost,
                        _ => MailResult::Failed,
                    },
                    reason: row.reason.map(|c| c.as_str().to_owned()),
                    url: url.clone(),
                    to: target.address.clone(),
                    why: target.why.clone(),
                };
                let message = (mail.compose)(&facts);
                match mail.sender.send(&message).await {
                    Ok(_) => {
                        done.insert(key);
                        report.sent += 1;
                        store.add_mail_count(None, hour, 1, 0).await?;
                        if !target.exempt {
                            store.add_mail_count(Some(space.id), hour, 1, 0).await?;
                        }
                    }
                    Err(error) if error.for_good => {
                        tracing::warn!(
                            space = %space.name, %run,
                            "the mail server refused a mail of a run for good: {}", error.message
                        );
                        done.insert(key);
                        given_up += 1;
                        report.given_up += 1;
                    }
                    Err(error) => {
                        tracing::warn!(
                            space = %space.name, %run,
                            "a mail of a run could not be sent now: {}", error.message
                        );
                        *server_down |= error.server;
                        pending = true;
                    }
                }
            }
            if pending {
                let attempts = row.attempts + 1;
                let mut list: Vec<String> = done.iter().cloned().collect();
                list.sort();
                store
                    .postpone_mail(
                        &[row.id],
                        attempts,
                        self.now() + backoff(attempts),
                        &list,
                        given_up,
                    )
                    .await?;
                report.postponed += 1;
            } else {
                store.delete_mail(&[row.id]).await?;
            }
        }
        // What the rows of the run that are left must know.
        let left = store.mail_of_run(run).await?;
        let mut list: Vec<String> = done.iter().cloned().collect();
        list.sort();
        for row in &left {
            if row.done != list || row.given_up != given_up {
                store
                    .postpone_mail(
                        &[row.id],
                        row.attempts,
                        row.next_attempt_at,
                        &list,
                        given_up,
                    )
                    .await?;
            }
        }
        if left.is_empty() && given_up > 0 {
            self.event(
                "mail.send_failed",
                space.id,
                None,
                None,
                json!({ "run": run.to_string(), "given_up": given_up }),
            );
        }
        Ok(())
    }

    /// Deals with one row about a commit that following gave up on.
    async fn mail_follow(
        &self,
        mail: &MailParts,
        row: OutboxRow,
        server_down: &mut bool,
        dropped: &mut BTreeMap<SpaceId, (Option<RunId>, i64)>,
        report: &mut OutboxReport,
    ) -> Result<()> {
        let store = &self.inner.store;
        let Some(space) = store.space(row.space_id).await? else {
            return Ok(store.delete_mail(&[row.id]).await?);
        };
        // The source owner, if they are still the space's owner or one of
        // its collaborators, and want mail.
        let owner: Option<UserId> = row.entry.parse().ok();
        let mut to = None;
        for role in [MailRole::Owner, MailRole::Collaborators] {
            let found = mail.recipients.resolve(space.id, role).await?;
            if let Some(found) = found.into_iter().find(|r| Some(r.user) == owner) {
                to = Some(found.address);
                break;
            }
        }
        let Some(to) = to else {
            return Ok(store.delete_mail(&[row.id]).await?);
        };
        let commit = row.commit.clone().unwrap_or_default();
        let now = self.now();
        let given_up = |report: &mut OutboxReport| {
            report.given_up += 1;
            self.event(
                "mail.send_failed",
                space.id,
                None,
                None,
                json!({ "run": null, "commit": commit, "given_up": 1 }),
            );
        };
        if now - row.created_at >= GIVE_UP_AFTER {
            given_up(report);
            return Ok(store.delete_mail(&[row.id]).await?);
        }
        if *server_down {
            report.postponed += 1;
            return Ok(());
        }
        let hour = hour_of(now);
        if store.mail_count(None, hour).await?.sent >= i64::from(mail.per_hour) {
            dropped.entry(space.id).or_insert((None, 0)).1 += 1;
            report.dropped += 1;
            return Ok(store.delete_mail(&[row.id]).await?);
        }
        // What the deployment fetched, or else the source as it is.
        let fetched = match row.deployment_id {
            Some(id) => store.deployment_source(id).await?,
            None => None,
        };
        let (repository, git_ref) = match fetched {
            Some(fetched) => (fetched.repository, fetched.git_ref),
            None => match store.source(space.id).await? {
                Some(source) => (source.repository, source.git_ref),
                None => (String::new(), String::new()),
            },
        };
        let facts = FollowMailFacts {
            hub_host: mail.hub_host.clone(),
            space: space.name.to_string(),
            title: space.title.clone(),
            repository,
            git_ref,
            commit: commit.clone(),
            reason: row
                .reason
                .map_or("deploy.failed", |c| c.as_str())
                .to_owned(),
            deployment: row.deployment_id,
            to,
        };
        let message = (mail.compose_follow)(&facts);
        match mail.sender.send(&message).await {
            Ok(_) => {
                report.sent += 1;
                store.add_mail_count(None, hour, 1, 0).await?;
                store.delete_mail(&[row.id]).await?;
            }
            Err(error) if error.for_good => {
                tracing::warn!(
                    space = %space.name,
                    "the mail server refused a mail about a followed commit for good: {}",
                    error.message
                );
                given_up(report);
                store.delete_mail(&[row.id]).await?;
            }
            Err(error) => {
                tracing::warn!(
                    space = %space.name,
                    "a mail about a followed commit could not be sent now: {}", error.message
                );
                *server_down |= error.server;
                let attempts = row.attempts + 1;
                store
                    .postpone_mail(&[row.id], attempts, now + backoff(attempts), &[], 0)
                    .await?;
                report.postponed += 1;
            }
        }
        Ok(())
    }

    /// The people one row names now, in order.
    async fn targets(
        &self,
        mail: &MailParts,
        space: &openseat_store::model::Space,
        row: &OutboxRow,
    ) -> Result<Vec<Target>> {
        let Ok(entry) = Entry::parse(&row.entry) else {
            return Ok(Vec::new());
        };
        Ok(match entry {
            Entry::Role(role) => mail
                .recipients
                .resolve(space.id, role)
                .await?
                .into_iter()
                .map(|r| Target {
                    address: r.address,
                    why: MailReason::Role(role),
                    exempt: role == MailRole::Owner && row.kind == MailKind::Failure,
                })
                .collect(),
            Entry::Address(address) => {
                // Checked again: the operator may have removed the domain.
                if !address.in_domains(&mail.allowed_domains)
                    || !mail.recipients.wants_mail(&address).await?
                {
                    Vec::new()
                } else {
                    vec![Target {
                        address,
                        why: MailReason::Listed,
                        exempt: false,
                    }]
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn which_ends_cause_mail() {
        use RunState::*;
        for trigger in [
            RunTrigger::Api,
            RunTrigger::Schedule,
            RunTrigger::SelfAccess,
            RunTrigger::Retry,
        ] {
            assert_eq!(
                mail_kind(trigger, Succeeded, false),
                Some(MailKind::Success)
            );
            for state in [Failed, TimedOut, Lost] {
                assert_eq!(mail_kind(trigger, state, false), Some(MailKind::Failure));
                assert_eq!(mail_kind(trigger, state, true), None);
            }
            assert_eq!(mail_kind(trigger, Cancelled, false), None);
        }
        // The render of a deployment, or of a rollback: the person doing
        // it is watching.
        for trigger in [RunTrigger::Deploy, RunTrigger::Rollback] {
            for state in RunState::ALL {
                assert_eq!(mail_kind(trigger, state, false), None);
            }
        }
    }

    #[test]
    fn tries_follow_one_five_thirty_minutes_then_two_hours() {
        assert_eq!(
            [1, 2, 3, 4, 9].map(backoff),
            [MINUTE, 5 * MINUTE, 30 * MINUTE, 2 * HOUR, 2 * HOUR]
        );
        assert_eq!(hour_of(HOUR * 5 + 17), HOUR * 5);
    }
}
