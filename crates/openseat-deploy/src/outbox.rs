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
//! the Hub's limit neither stops it nor counts it.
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
//! (`follow_failed`, stage 3a) is one row with no run. It goes to the
//! person who set up following, while they may still deploy to the space
//! (a role on it, or `admin`) and have not switched mail off. Like the
//! owner's failure mail it is exempt from the space's limit and the Hub's,
//! which neither hold it back nor count it; it is counted on its own, at
//! most [`FOLLOW_FAILURES_PER_HOUR`] per space and hour, so that failing
//! runs cannot use up its room. It is tried again and given up as a mail
//! about a run is.
//!
//! A variant of a document (stage 3d) has mail settings of its own, set
//! as the default's are. The end of a variant's run uses them; a variant
//! without its own mails its failures to the default's `on_failure` list
//! and its successes to nobody (C24). Its mail names the variant and links
//! to the variant's address, never to its values. The limits are the
//! space's, shared by the default and its variants.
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
use openseat_types::settings::variant_url;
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
    match trigger {
        RunTrigger::Api | RunTrigger::Retry | RunTrigger::SelfAccess | RunTrigger::Schedule => {}
        // `Unknown` is never stored.
        RunTrigger::Deploy
        | RunTrigger::Rollback
        | RunTrigger::Migrate
        | RunTrigger::Refresh
        | RunTrigger::Unknown => {
            return None;
        }
    }
    match state {
        RunState::Succeeded => Some(MailKind::Success),
        RunState::Failed | RunState::TimedOut | RunState::Lost => Some(MailKind::Failure),
        RunState::Queued | RunState::Running | RunState::Cancelled => None,
    }
}

/// Checks that the space's settings have the variant `variant`; `""`,
/// the default, always is.
///
/// Errors: `variants.unknown`.
fn known_variant(space: &openseat_store::model::Space, variant: &str) -> Result<()> {
    if variant.is_empty()
        || space
            .settings
            .variants
            .keys()
            .any(|name| name.as_str() == variant)
    {
        return Ok(());
    }
    Err(Error::new(
        ErrorCode::VariantsUnknown,
        format!(
            "space `{}` has no variant `{}`; the variants are those of its project file",
            space.name,
            openseat_types::params::shown_name(variant)
        ),
    ))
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

/// The mails about commits that following gave up on that one space may
/// cause in a clock hour, counted apart from every other mail.
pub const FOLLOW_FAILURES_PER_HOUR: i64 = 12;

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

    /// The mail settings of the space's variant `variant` itself (stage
    /// 3d), with empty lists and revision 0 when it has none of its own;
    /// `""` is the default's. A variant without its own mails its failures
    /// to the default's `on_failure` list and its successes to nobody
    /// (C24).
    ///
    /// Errors: `variants.unknown` for a variant the space's settings do
    /// not have.
    pub async fn variant_mail_settings(
        &self,
        space: SpaceId,
        variant: &str,
    ) -> Result<MailSettings> {
        let space = self.space(space).await?;
        known_variant(&space, variant)?;
        let stored = self
            .inner
            .store
            .variant_mail_settings(space.id, variant)
            .await?;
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
        self.set_variant_mail_settings(space, "", actor, revision, wanted)
            .await
    }

    /// What setting the mail settings of `variant` (`""`: the space's own)
    /// checks before it writes anything: a Hub that sends mail, a space
    /// that has a type and is not a service, a known variant, and valid
    /// lists. Answers the space and the lists as they would be stored.
    /// A review of the settings is refused by the same checks when it is
    /// prepared.
    ///
    /// Errors: those of [`Self::set_variant_mail_settings`], except
    /// `conflict.revision`.
    pub async fn checked_mail_settings(
        &self,
        space: SpaceId,
        variant: &str,
        wanted: &SetMailSettings,
    ) -> Result<(openseat_store::model::Space, Vec<String>, Vec<String>)> {
        let Some(mail) = self.mail() else {
            return Err(Error::new(
                ErrorCode::MailNotConfigured,
                "this Hub sends no mail: the operator has set no `email.host`",
            ));
        };
        let space = self.space(space).await?;
        if !space.has_type() {
            return Err(crate::no_type_yet(&space));
        }
        if space.kind == SpaceKind::Service {
            return Err(Error::new(
                ErrorCode::MailNotJob,
                format!(
                    "space `{}` is a service; only the runs of scripts and documents are mailed",
                    space.name
                ),
            ));
        }
        known_variant(&space, variant)?;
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
        Ok((space, on_success, on_failure))
    }

    /// Sets the mail settings of the space's variant `variant` (stage
    /// 3d), as [`Self::set_mail_settings`] sets the default's (`""`), with
    /// the revision of that variant's own settings (0 when it has none).
    /// Two empty lists remove them, and the variant falls back on the
    /// default's `on_failure` again. `space.mail_changed` names the
    /// variant. The caller has checked that `actor` owns the space.
    ///
    /// Errors: those of [`Self::set_mail_settings`], and
    /// `variants.unknown` for a variant the space's settings do not have.
    pub async fn set_variant_mail_settings(
        &self,
        space: SpaceId,
        variant: &str,
        actor: UserId,
        revision: i64,
        wanted: &SetMailSettings,
    ) -> Result<MailSettings> {
        let (space, on_success, on_failure) =
            self.checked_mail_settings(space, variant, wanted).await?;
        let now = self.now();
        let stored = self
            .inner
            .store
            .put_mail_settings(
                &SpaceMail {
                    space_id: space.id,
                    variant: variant.to_owned(),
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
        let mut detail = json!({ "on_success": view.on_success, "on_failure": view.on_failure });
        if !variant.is_empty() {
            detail["variant"] = json!(variant);
        }
        self.event("space.mail_changed", space.id, Some(actor), None, detail);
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
            ..MailSettings::default()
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
                    // No mail is sent once the lease may have lapsed, and
                    // every row is marked under the lease (C5).
                    let until = (now + LOOK_BUDGET).min(held + crate::scheduler::LEASE_TTL);
                    let looked =
                        openseat_store::under_lease(lease, deployer.tick_outbox_until(until)).await;
                    if let Err(e) = looked {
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
        // While the Hub may not work, its writes are refused: a mail sent
        // now could not be marked done, and would be sent again at each
        // look (C58(2)). The rows wait as they are.
        if !self.may_start() {
            return Ok(report);
        }
        let rows = self.due_mail_here().await?;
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

    /// The oldest [`BATCH`] rows that are due, without those of a space
    /// this release does not run: these wait as they are for a newer node.
    /// Those of a space that cannot be read wait for the next look.
    /// More rows are read while they fill the page, so that they never
    /// hold back the mail of the other spaces.
    async fn due_mail_here(&self) -> Result<Vec<OutboxRow>> {
        let batch = usize::try_from(BATCH).unwrap_or(usize::MAX);
        let mut left: BTreeMap<SpaceId, bool> = BTreeMap::new();
        let mut limit = BATCH;
        loop {
            let due = self.inner.store.due_mail(self.now(), limit).await?;
            let all = due.len() < usize::try_from(limit).unwrap_or(usize::MAX);
            let mut here = Vec::new();
            for row in due {
                let space = row.space_id;
                let elsewhere = match left.get(&space) {
                    Some(known) => *known,
                    None => {
                        let read = self.passes_over(space).await;
                        left.insert(space, read);
                        read
                    }
                };
                if !elsewhere {
                    here.push(row);
                }
            }
            if all || here.len() >= batch || limit == u32::MAX {
                here.truncate(batch);
                return Ok(here);
            }
            limit = limit.saturating_mul(2);
        }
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
        // A variant's mail links to the variant's address and names it,
        // never its values (C16).
        let variant = (!first.variant.is_empty()).then(|| first.variant.clone());
        let url = match &variant {
            Some(name) => variant_url(&url, name),
            None => url,
        };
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
                let facts = MailFacts {
                    hub_host: mail.hub_host.clone(),
                    space: space.name.to_string(),
                    variant: variant.clone(),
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
                // No mail is sent while the Hub may not write: its row
                // could not be marked, and it would go again (C58(2)).
                if !self.may_start() {
                    look.out_of_time = true;
                    return Ok(());
                }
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
                        let here = if target.exempt {
                            // Outside the Hub's hour too: spaces that
                            // fail often cannot use it up, nor hold this
                            // mail back, for the others.
                            MailCount {
                                exempt: 1,
                                ..MailCount::default()
                            }
                        } else {
                            store.add_mail_count(None, hour, one).await?;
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
            } else {
                store.delete_mail(&[row.id]).await?;
            }
        }
        // What the rows of the run that are left must know.
        save(&done, given_up).await?;
        let left = store.mail_of_run(run).await?;
        if left.is_empty() && given_up > 0 {
            let mut detail = json!({ "run": run.to_string(), "given_up": given_up });
            if let Some(name) = &variant {
                detail["variant"] = json!(name);
            }
            self.event("mail.send_failed", space.id, None, None, detail);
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
        // The person who set up following, if they may still deploy to
        // the space and want mail.
        let found = match row.entry.parse::<UserId>() {
            Ok(owner) => mail.recipients.source_owner(space.id, owner).await,
            Err(_) => Ok(None),
        };
        let to = match found {
            Ok(Some(found)) => found.address,
            Ok(None) => return Ok(store.delete_mail(&[row.id]).await?),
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
        // Its own bound; the Hub's limit neither holds it back nor counts
        // it.
        let here = store.mail_count(Some(space.id), hour).await?;
        if here.follow >= FOLLOW_FAILURES_PER_HOUR {
            look.dropped.entry((space.id, hour)).or_insert((None, 0)).1 += 1;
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
        if !self.may_start() {
            look.out_of_time = true;
            return Ok(());
        }
        let message = (mail.compose_follow)(&facts);
        match mail.sender.send(&message).await {
            Ok(_) => {
                report.sent += 1;
                // Deleted at once: a Hub that stops now mails nobody twice.
                store.delete_mail(&[row.id]).await?;
                let one = MailCount {
                    follow: 1,
                    ..MailCount::default()
                };
                store.add_mail_count(Some(space.id), hour, one).await?;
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
        for trigger in [
            RunTrigger::Deploy,
            RunTrigger::Rollback,
            RunTrigger::Migrate,
        ] {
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
