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
//! counted apart, at most [`OWNER_FAILURES_PER_HOUR`] per space and hour;
//! the Hub's limit never drops it but holds it to the next hour.
//!
//! Each mail sent is written to the run's rows at once, and a look stops
//! between two mails when its time is up, so that a stop mails nobody
//! twice but the one being sent, and one large run holds the others back
//! for one look at most.
//!
//! A mail the server refuses for good is given up at once. One it refuses
//! for now, or a server that cannot be reached, is tried again after 1, 5
//! and 30 minutes and then every 2 hours; a row older than 24 hours is
//! given up, also when its recipients cannot be worked out. When mails of
//! a run were given up, one `mail.send_failed` event names the space, the
//! run and how many, and no address.
//!
//! A mail to a source owner about a commit that following gave up on
//! (`follow_failed`, stage 3a) is one row with no run. It goes only to a
//! person who is still the owner or a collaborator of the space and has
//! not switched mail off. Like the owner's failure mail it is exempt from
//! the space's limit, counted with those mails against
//! [`OWNER_FAILURES_PER_HOUR`], and held to the next hour by the Hub's
//! limit; it is tried again and given up as a mail about a run is.
//!
//! The Hub hands the deployer the sender, the recipients and the text of a
//! mail ([`MailParts`]); this crate depends on none of their crates.

use crate::{Deployer, PrimaryAddress};
use openseat_store::model::{
    MailCount, MailKind, Millis, OUTBOX_PER_SPACE, OutboxRow, Run, SpaceKind, SpaceMail,
};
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

/// Which list a run's end uses, if any: none for a cancelled run, and
/// none for a run of a deployment or a rollback (the person doing it is
/// watching). A retry only follows a run started by a schedule, the API
/// or the space itself, so its own trigger says enough. A run that will
/// be tried again writes no rows either: the store writes its retry
/// instead.
pub fn mail_kind(trigger: RunTrigger, state: RunState) -> Option<MailKind> {
    if !matches!(
        trigger,
        RunTrigger::Api | RunTrigger::Retry | RunTrigger::SelfAccess | RunTrigger::Schedule
    ) {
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

/// The owner's failure mails one space may cause in a clock hour. They
/// are exempt from the space's limit and counted on their own; beyond
/// this many the owner has heard enough for the hour, and the rest are
/// dropped.
pub const OWNER_FAILURES_PER_HOUR: i64 = 12;

/// What one look at the outbox carries from run to run.
struct Look {
    /// No mail is sent after this.
    until: Millis,
    /// Set once the server could not be reached: the rest wait.
    server_down: bool,
    /// Set once `until` passed while a run was dealt with.
    out_of_time: bool,
    /// Mails dropped, per space and hour, with the first run concerned
    /// (none for a mail about following).
    dropped: BTreeMap<(SpaceId, Millis), (Option<RunId>, i64)>,
    /// The spaces and hours whose limit was reached in this look.
    limited: HashSet<(SpaceId, Millis)>,
}

fn sorted(done: &HashSet<String>) -> Vec<String> {
    let mut list: Vec<String> = done.iter().cloned().collect();
    list.sort();
    list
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

    /// Sets the space's mail settings, if their revision is still
    /// `revision` (0 when none are set). The caller has checked that
    /// `actor` owns the space.
    ///
    /// Errors: `mail.not_configured`, `mail.not_job`, `mail.invalid`,
    /// `mail.recipient_not_allowed`, `conflict.revision`.
    pub async fn set_mail_settings(
        &self,
        space: SpaceId,
        actor: UserId,
        revision: i64,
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
            .put_mail_settings(
                &SpaceMail {
                    space_id: space.id,
                    created_at: now,
                    updated_at: now,
                    revision: 1,
                    on_success,
                    on_failure,
                    set_by: Some(actor),
                },
                revision,
            )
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
            revision: stored.revision,
        })
    }

    /// Says that the end of `run` wrote no outbox rows, `unwritten` of
    /// them, because its space had [`OUTBOX_PER_SPACE`] waiting: counted
    /// as dropped, with one `mail.rate_limited` per space and hour.
    pub(crate) async fn outbox_full(&self, run: &Run, unwritten: usize) {
        let hour = hour_of(self.now());
        let count = i64::try_from(unwritten).unwrap_or(i64::MAX);
        match self
            .inner
            .store
            .add_mail_count(
                Some(run.space_id),
                hour,
                MailCount {
                    dropped: count,
                    ..MailCount::default()
                },
            )
            .await
        {
            Ok(before) if before.dropped == 0 => self.event(
                "mail.rate_limited",
                run.space_id,
                None,
                None,
                json!({
                    "run": run.id.to_string(),
                    "dropped": count,
                    "hour": hour,
                    "outbox_full": OUTBOX_PER_SPACE,
                }),
            ),
            Ok(_) => {}
            Err(e) => tracing::warn!(run = %run.id, "a full outbox could not be counted: {e}"),
        }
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
                if let Some(held) = held_since {
                    // No mail is sent once the lease may have lapsed.
                    let until = (now + LOOK_BUDGET).min(held + crate::scheduler::LEASE_TTL);
                    if let Err(e) = deployer.tick_outbox_until(until).await {
                        tracing::warn!("the outbox could not be looked at: {e}");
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

    /// One look at the outbox: the rows that are due, run by run, for at
    /// most [`LOOK_BUDGET`].
    pub async fn tick_outbox(&self) -> Result<OutboxReport> {
        self.tick_outbox_until(self.now() + LOOK_BUDGET).await
    }

    /// One look at the outbox that sends no mail after `until`: what is
    /// left then waits for the next look, as it is.
    async fn tick_outbox_until(&self, until: Millis) -> Result<OutboxReport> {
        let mut report = OutboxReport::default();
        let Some(mail) = self.mail() else {
            return Ok(report);
        };
        let rows = self.inner.store.due_mail(self.now(), BATCH).await?;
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
        let mut look = Look {
            until,
            server_down: false,
            out_of_time: false,
            dropped: BTreeMap::new(),
            limited: HashSet::new(),
        };
        for (run, rows) in runs {
            if look.out_of_time || self.now() >= until {
                break;
            }
            if let Err(e) = self
                .mail_run(&mail, run, rows, &mut look, &mut report)
                .await
            {
                tracing::warn!(%run, "the mail of a run could not be dealt with: {e}");
            }
        }
        for row in follows {
            if look.out_of_time || self.now() >= until {
                break;
            }
            let space = row.space_id;
            if let Err(e) = self.mail_follow(&mail, row, &mut look, &mut report).await {
                tracing::warn!(%space, "a mail about a followed commit could not be dealt with: {e}");
            }
        }
        // One event per space and hour: the hour in which the mails were
        // dropped, as they were counted.
        for ((space, hour), (run, count)) in look.dropped {
            let before = self
                .inner
                .store
                .add_mail_count(
                    Some(space),
                    hour,
                    MailCount {
                        dropped: count,
                        ..MailCount::default()
                    },
                )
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
        look: &mut Look,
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
        // Who has been dealt with already: kept on every row of the run,
        // and written there after each mail.
        let all = store.mail_of_run(run).await?;
        let mut done: HashSet<String> = all.iter().flat_map(|r| r.done.clone()).collect();
        let mut given_up = all.iter().map(|r| r.given_up).max().unwrap_or(0);
        let save = |done: &HashSet<String>, given_up: i64| {
            let list = sorted(done);
            async move { store.mark_mail_done(run, &list, given_up).await }
        };
        let rank = |row: &OutboxRow| Entry::parse(&row.entry).map_or(u8::MAX, |e| e.rank());
        rows.sort_by_key(rank);
        let url = self
            .inner
            .config
            .space_address(&PrimaryAddress::generated(space.name.as_str()))
            .url;
        for row in &rows {
            let expired = self.now() - row.created_at >= GIVE_UP_AFTER;
            let targets = match self.targets(mail, &space, row).await {
                Ok(targets) => targets,
                Err(e) => {
                    tracing::warn!(
                        space = %space.name, %run,
                        "the recipients of a mail of a run could not be worked out: {e}"
                    );
                    if expired {
                        // Too old: given up as one mail, since who it
                        // names is not known.
                        given_up += 1;
                        report.given_up += 1;
                        save(&done, given_up).await?;
                        store.delete_mail(&[row.id]).await?;
                    } else {
                        let attempts = row.attempts + 1;
                        let list = sorted(&done);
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
                    }
                    continue;
                }
            };
            let mut pending = false;
            // Set when the Hub's limit holds back the owner's failure mail
            // until the next hour.
            let mut next_hour: Option<Millis> = None;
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
                if look.server_down {
                    pending = true;
                    continue;
                }
                if self.now() >= look.until {
                    look.out_of_time = true;
                    break;
                }
                let now = self.now();
                let hour = hour_of(now);
                let hub = store.mail_count(None, hour).await?;
                let here = store.mail_count(Some(space.id), hour).await?;
                let over_hub = hub.sent >= i64::from(mail.per_hour);
                let drop = if target.exempt {
                    // The owner already heard this many times this hour.
                    here.exempt >= OWNER_FAILURES_PER_HOUR
                } else {
                    // A drop in this look means a limit was reached; it
                    // stays reached for the hour.
                    over_hub
                        || here.sent >= i64::from(mail.per_space_per_hour)
                        || look.limited.contains(&(space.id, hour))
                };
                if drop {
                    if !target.exempt {
                        look.limited.insert((space.id, hour));
                    }
                    done.insert(key);
                    look.dropped
                        .entry((space.id, hour))
                        .or_insert((Some(run), 0))
                        .1 += 1;
                    report.dropped += 1;
                    continue;
                }
                if over_hub {
                    // Never dropped for the Hub's limit: it waits.
                    next_hour = Some(hour + HOUR);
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
                        // Written at once: a Hub that stops now mails
                        // nobody twice.
                        save(&done, given_up).await?;
                        let one = MailCount {
                            sent: 1,
                            ..MailCount::default()
                        };
                        store.add_mail_count(None, hour, one).await?;
                        let here = if target.exempt {
                            MailCount {
                                exempt: 1,
                                ..MailCount::default()
                            }
                        } else {
                            one
                        };
                        store.add_mail_count(Some(space.id), hour, here).await?;
                    }
                    Err(error) if error.for_good => {
                        tracing::warn!(
                            space = %space.name, %run,
                            "the mail server refused a mail of a run for good: {}", error.message
                        );
                        done.insert(key);
                        given_up += 1;
                        report.given_up += 1;
                        save(&done, given_up).await?;
                    }
                    Err(error) => {
                        tracing::warn!(
                            space = %space.name, %run,
                            "a mail of a run could not be sent now: {}", error.message
                        );
                        look.server_down |= error.server;
                        pending = true;
                    }
                }
            }
            if look.out_of_time {
                // The row stays due as it is; the next look goes on.
                break;
            }
            if pending {
                let attempts = row.attempts + 1;
                store
                    .postpone_mail(
                        &[row.id],
                        attempts,
                        self.now() + backoff(attempts),
                        &sorted(&done),
                        given_up,
                    )
                    .await?;
                report.postponed += 1;
            } else if let Some(at) = next_hour {
                // Not a failed try: the count of attempts stays.
                store
                    .postpone_mail(&[row.id], row.attempts, at, &sorted(&done), given_up)
                    .await?;
                report.postponed += 1;
            } else {
                store.delete_mail(&[row.id]).await?;
            }
        }
        // What the rows of the run that are left must know.
        save(&done, given_up).await?;
        let left = store.mail_of_run(run).await?;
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
        look: &mut Look,
        report: &mut OutboxReport,
    ) -> Result<()> {
        let store = &self.inner.store;
        let Some(space) = store.space(row.space_id).await? else {
            return Ok(store.delete_mail(&[row.id]).await?);
        };
        let commit = row.commit.clone().unwrap_or_default();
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
        let expired = self.now() - row.created_at >= GIVE_UP_AFTER;
        // The source owner, if they are still the space's owner or one of
        // its collaborators, and want mail.
        let owner: Option<UserId> = row.entry.parse().ok();
        let mut to = None;
        for role in [MailRole::Owner, MailRole::Collaborators] {
            let found = match mail.recipients.resolve(space.id, role).await {
                Ok(found) => found,
                Err(e) => {
                    tracing::warn!(
                        space = %space.name,
                        "the recipient of a mail about a followed commit could not be worked out: {e}"
                    );
                    if expired {
                        given_up(report);
                        return Ok(store.delete_mail(&[row.id]).await?);
                    }
                    let attempts = row.attempts + 1;
                    store
                        .postpone_mail(&[row.id], attempts, self.now() + backoff(attempts), &[], 0)
                        .await?;
                    report.postponed += 1;
                    return Ok(());
                }
            };
            if let Some(found) = found.into_iter().find(|r| Some(r.user) == owner) {
                to = Some(found.address);
                break;
            }
        }
        let Some(to) = to else {
            return Ok(store.delete_mail(&[row.id]).await?);
        };
        if expired {
            given_up(report);
            return Ok(store.delete_mail(&[row.id]).await?);
        }
        if look.server_down {
            report.postponed += 1;
            return Ok(());
        }
        let now = self.now();
        let hour = hour_of(now);
        let here = store.mail_count(Some(space.id), hour).await?;
        if here.exempt >= OWNER_FAILURES_PER_HOUR {
            look.dropped.entry((space.id, hour)).or_insert((None, 0)).1 += 1;
            report.dropped += 1;
            return Ok(store.delete_mail(&[row.id]).await?);
        }
        if store.mail_count(None, hour).await?.sent >= i64::from(mail.per_hour) {
            // Never dropped for the Hub's limit: it waits.
            store
                .postpone_mail(&[row.id], row.attempts, hour + HOUR, &[], 0)
                .await?;
            report.postponed += 1;
            return Ok(());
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
                // Deleted at once: a Hub that stops now mails nobody twice.
                store.delete_mail(&[row.id]).await?;
                let one = MailCount {
                    sent: 1,
                    ..MailCount::default()
                };
                store.add_mail_count(None, hour, one).await?;
                let exempt = MailCount {
                    exempt: 1,
                    ..MailCount::default()
                };
                store.add_mail_count(Some(space.id), hour, exempt).await?;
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
                look.server_down |= error.server;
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
            assert_eq!(mail_kind(trigger, Succeeded), Some(MailKind::Success));
            for state in [Failed, TimedOut, Lost] {
                assert_eq!(mail_kind(trigger, state), Some(MailKind::Failure));
            }
            assert_eq!(mail_kind(trigger, Cancelled), None);
        }
        // The render of a deployment, or of a rollback: the person doing
        // it is watching.
        for trigger in [RunTrigger::Deploy, RunTrigger::Rollback] {
            for state in RunState::ALL {
                assert_eq!(mail_kind(trigger, state), None);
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
