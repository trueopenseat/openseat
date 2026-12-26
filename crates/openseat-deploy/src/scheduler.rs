//! Schedules of job-kind spaces: the loop that starts their firings, and
//! setting, clearing, pausing and showing a schedule.
//!
//! A schedule's fields are in the space's settings; the store keeps its
//! mark, the time of the last firing dealt with, beside them. One look at
//! a schedule finds its firings after the mark and up to now. A firing is
//! started only by the update that moves the mark to it on the condition
//! that the mark is still earlier, so a restart, a second scheduler on the
//! same database and a clock set back never start one firing twice.
//!
//! Of the firings due at one look, only the newest can start: when it is
//! at most a minute old, or when the space asks for `missed = "run_once"`.
//! Every other one is missed, and one event says how many. So a Hub that
//! was stopped, a stall and a clock that jumped forward are one case, and
//! none of them starts more than one run.
//!
//! The row keeps the first firing after the mark (`next_at`), so a look
//! reads only the schedules that are due, those whose firing is still to
//! be worked out after a change, and those whose mark is ahead of the
//! clock. A schedule that does not fire or does not parse is worked out
//! once per change of its row, and then never read until it changes.
//!
//! A variant of a document (stage 3d) may have a schedule of its own, in
//! `[variants.<name>]`: a row of its own with its own mark and pause,
//! dealt with as the default's, whose firings start runs of that variant.
//! Their events name the variant. The firings a day of all of a space's
//! schedules share one budget
//! ([`openseat_types::settings::check_schedule_budget`]).

use crate::Deployer;
use crate::deploy_log::DeployLog;
use openseat_store::model::{
    Firing, LeaseHeld, Leased, Millis, NEVER, NodeId, ScheduleRow, Space, SpaceKind,
};
use openseat_store::repo::{Store, StoreError};
use openseat_types::api::runs::RunTrigger;
use openseat_types::api::schedules::{
    LastFiring, Schedule as ScheduleView, ScheduleState, SetSchedule,
};
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::id::{RunId, SpaceId, UserId};
use openseat_types::schedule::{Missed, SHOWN_FIRINGS, Schedule};
use openseat_types::settings::{
    JobSettings, SettingsFor, SpaceSettings, check_schedule, check_schedule_budget_over,
};
use serde_json::json;
use std::sync::atomic::Ordering;
use std::time::Duration;

/// A firing at most this old when it is looked at is started; an older
/// one is missed.
pub const ON_TIME: Millis = 60_000;

/// A mark further ahead of the clock than this was written while the
/// clock was wrong.
pub const CLOCK_AHEAD: Millis = 3_600_000;

/// How often the scheduler looks at the schedules that are due: every
/// five seconds, as the specification asks.
pub const LOOK_EVERY: Duration = Duration::from_secs(5);

/// The lease under which schedules are looked at.
pub const LEASE: &str = "scheduler";

/// How long the lease is held without being renewed.
pub(crate) const LEASE_TTL: Millis = 30_000;

/// How long after taking or renewing the lease the holder renews it: a
/// third of its time, so that two looks can fail before it lapses.
pub(crate) const LEASE_RENEW_AFTER: Millis = LEASE_TTL / 3;

/// Firings counted one by one before the count stops.
const COUNT_CAP: u64 = 100_000;

/// What one look at the schedules did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TickReport {
    /// Runs started for firings.
    pub started: Vec<RunId>,
    /// Firings that were missed.
    pub missed: u64,
    /// Firings that `concurrency` or a limit refused.
    pub refused: usize,
    /// Schedules whose mark was ahead of the clock and was reset.
    pub reset: usize,
    /// Schedules whose space was read: those that were due, or whose
    /// next firing was worked out.
    pub looked_at: usize,
}

/// The schedule settings as they are shown and compared: the fields, the
/// zone and `missed`, written canonically. `None` without a schedule.
fn shown(job: &JobSettings) -> Option<(String, String, Missed)> {
    let job = job.clone().with_canonical_schedule();
    let fields = job.schedule?;
    let zone = match job.timezone {
        Some(zone) => openseat_types::schedule::canonical_zone(&zone).unwrap_or(zone),
        None => openseat_types::schedule::DEFAULT_ZONE.to_owned(),
    };
    Some((fields, zone, job.missed.unwrap_or_default()))
}

fn describe(shown: Option<&(String, String, Missed)>) -> String {
    match shown {
        Some((fields, zone, missed)) => {
            format!("`{fields}` in {zone}, missed = \"{}\"", missed.as_str())
        }
        None => "none".to_owned(),
    }
}

fn as_json(shown: Option<&(String, String, Missed)>) -> serde_json::Value {
    match shown {
        Some((fields, zone, missed)) => json!({
            "schedule": fields, "timezone": zone, "missed": missed.as_str(),
        }),
        None => serde_json::Value::Null,
    }
}

/// Whether an error of starting a run is one of the refusals after which
/// a firing is dealt with without a run: a run already active under
/// `concurrency = "skip"`, a full queue, no active version, or one whose
/// program this release does not run. Any other error leaves the mark where
/// it was.
fn is_refusal(code: ErrorCode) -> bool {
    matches!(
        code,
        ErrorCode::RunAlreadyActive
            | ErrorCode::RunQueueFull
            | ErrorCode::SpaceNotDeployed
            | ErrorCode::PlanToolUnavailable
    )
}

/// The settings of the schedule of `variant`: `[job]` for the default,
/// `""`, and the variant's own keys otherwise. `None` for a variant the
/// settings do not have.
fn job_of(settings: &SpaceSettings, variant: &str) -> Option<JobSettings> {
    if variant.is_empty() {
        return Some(settings.job.clone());
    }
    settings
        .variants
        .iter()
        .find(|(name, _)| name.as_str() == variant)
        .map(|(_, settings)| settings.as_job())
}

/// `detail` with the variant's name in it, unless it is the default.
fn with_variant(mut detail: serde_json::Value, variant: &str) -> serde_json::Value {
    if !variant.is_empty() {
        detail["variant"] = json!(variant);
    }
    detail
}

fn unknown_variant(space: &Space, variant: &str) -> Error {
    Error::new(
        ErrorCode::VariantsUnknown,
        format!(
            "space `{}` has no variant `{}`; the variants are those of its project file",
            space.name,
            openseat_types::params::shown_name(variant)
        ),
    )
}

/// The settings of the schedule of `variant`, which the space must have.
///
/// Errors: `variants.unknown`.
fn job_of_known(space: &Space, variant: &str) -> Result<JobSettings> {
    job_of(&space.settings, variant).ok_or_else(|| unknown_variant(space, variant))
}

fn variant_not_set(space: &Space, variant: &str) -> Error {
    Error::new(
        ErrorCode::ScheduleNotSet,
        format!(
            "variant `{variant}` of space `{}` has no schedule; give it one in \
             `[variants.{variant}]` of the project file",
            space.name
        ),
    )
}

fn not_set(space: &Space) -> Error {
    Error::new(
        ErrorCode::ScheduleNotSet,
        format!(
            "space `{}` has no schedule; set one with `openseat schedule {} \"<fields>\"` or in \
             `[job]` of the project file",
            space.name, space.name
        ),
    )
}

fn not_job(space: &Space) -> Error {
    if !space.has_type() {
        return crate::no_type_yet(space);
    }
    Error::new(
        ErrorCode::ScheduleNotJob,
        format!(
            "space `{}` is a service; only scripts and documents can have a schedule",
            space.name
        ),
    )
}

impl<S: Store + 'static> Deployer<S> {
    /// Starts the task that looks at every schedule, at least once every
    /// five seconds, while this process holds the lease `scheduler`. Call
    /// it once, after [`Deployer::start_runner`]. Later calls do nothing.
    pub fn start_scheduler(&self) {
        if self.inner.scheduler_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let deployer = self.clone();
        tokio::spawn(async move {
            // The lease, and when this process last took or renewed it.
            let mut held_since: Option<(LeaseHeld, Millis)> = None;
            // A `next_at` stored by another release may be wrong for this
            // one's grammar or zone data: each is worked out again once.
            let mut forgotten = false;
            loop {
                if deployer.inner.jobs.released() {
                    return;
                }
                let now = deployer.now();
                let fresh = held_since
                    .as_ref()
                    .is_some_and(|(_, at)| (0..LEASE_RENEW_AFTER).contains(&(now - at)));
                if !fresh {
                    held_since = deployer
                        .hold_scheduler_lease()
                        .await
                        .map(|lease| (lease, now));
                }
                // Every write of a look is made under the lease (C5).
                if let Some((lease, _)) = &held_since {
                    openseat_store::under_lease(lease, async {
                        if !forgotten {
                            match deployer.inner.store.forget_schedule_nexts().await {
                                Ok(()) => forgotten = true,
                                Err(e) => {
                                    tracing::warn!("the schedules could not be read again: {e}");
                                }
                            }
                        }
                        // No firing while the Hub may not work (stage 5,
                        // C57(3)).
                        if forgotten
                            && deployer.may_start()
                            && let Err(e) = deployer.tick_schedules().await
                        {
                            tracing::warn!("the schedules could not be looked at: {e}");
                        }
                    })
                    .await;
                }
                deployer.inner.clock.sleep(LOOK_EVERY).await;
            }
        });
    }

    /// Takes or renews the lease `scheduler`. With one node the same node
    /// always holds it; it is taken all the same, so that more nodes
    /// change nothing here. A second process on the same database that
    /// looks at the schedules anyway starts no firing twice: the mark
    /// decides.
    ///
    /// The holder is the member this process is (stage 5, C5): a process
    /// that is no member, or an ended one, gets no lease. The lease is
    /// timed by the database's clock; what is written under it goes
    /// through [`openseat_store::under_lease`]. A holder whose renewal
    /// fails stops its work at once, which is within 20 s of the renewal
    /// that last succeeded.
    pub(crate) async fn hold_scheduler_lease(&self) -> Option<LeaseHeld> {
        // A node that drains holds no lease (stage 5, piece 5.2e1).
        if self.is_draining() {
            return None;
        }
        let holder = NodeId(self.node_id());
        let ttl = Duration::from_millis(u64::try_from(LEASE_TTL).unwrap_or(30_000));
        match self.inner.store.hold_lease(LEASE, &holder, ttl).await {
            Ok(Leased::Held(lease)) => Some(lease),
            Ok(Leased::Other(_)) => None,
            Ok(Leased::NotAMember) => {
                tracing::debug!("the lease `{LEASE}` is not taken: this process is no member");
                None
            }
            Err(e) => {
                tracing::warn!("the lease `{LEASE}` could not be taken: {e}");
                None
            }
        }
    }

    /// One look at the schedules that are due, at the clock's time.
    pub async fn tick_schedules(&self) -> Result<TickReport> {
        let mut report = TickReport::default();
        let now = self.now();
        let rows = self
            .inner
            .store
            .due_schedules(now, now.saturating_add(CLOCK_AHEAD))
            .await?;
        for row in rows {
            let space = row.space_id;
            let variant = row.variant.clone();
            if let Err(e) = self.tick_one(row, &mut report).await {
                tracing::warn!(%space, %variant, "a schedule could not be looked at: {e}");
            }
        }
        Ok(report)
    }

    /// Deals with a firing that starts no run; false when another scheduler
    /// did. The space is read again: a firing of one given since to an owner
    /// this release cannot read stays due, for a newer node.
    async fn pass_firing(&self, space: SpaceId, firing: &Firing, now: Millis) -> Result<bool> {
        if self.left_to_newer(space).await? {
            return Ok(false);
        }
        let store = &self.inner.store;
        Ok(store.fire_schedule(space, firing, None, now).await?)
    }

    async fn tick_one(&self, row: ScheduleRow, report: &mut TickReport) -> Result<()> {
        let inner = &self.inner;
        let now = self.now();
        let Some(space) = inner.store.space(row.space_id).await? else {
            return Ok(());
        };
        // Before anything of the row is written: its next time and its mark
        // stay as they are, so that a newer node fires what is due.
        if self.runs_here(&space).is_err() {
            return Ok(());
        }
        report.looked_at += 1;
        let variant = row.variant.as_str();
        let Some(job) = job_of(&space.settings, variant) else {
            // The variant left the settings after the row was read; the
            // write that removed it removed its row.
            return Ok(());
        };
        if job.schedule_key().as_deref() != Some(row.key.as_str()) {
            // The settings changed after the row was read; the next look
            // reads the row they wrote.
            return Ok(());
        }
        if row.mark > now.saturating_add(CLOCK_AHEAD) {
            return self.reset_mark(&space, &row, now, report).await;
        }
        let schedule = match job.parsed_schedule() {
            Ok(Some(schedule)) => schedule,
            Ok(None) => return Ok(()),
            Err(e) => {
                // Only a schedule stored by an earlier release that this
                // one reads differently gets here. It is said once per
                // change of the row, and then not read again until it
                // changes.
                if row.next_at != Some(NEVER) {
                    tracing::warn!(
                        space = %space.name, variant,
                        "the stored schedule is not valid and does not fire: {e}"
                    );
                    inner
                        .store
                        .set_schedule_next(space.id, variant, row.revision, NEVER)
                        .await?;
                }
                return Ok(());
            }
        };
        let next_of = |at: Millis| schedule.next_after(at).unwrap_or(NEVER);
        if row.next_at.is_none() {
            // Worked out once after each change of the row.
            let next = next_of(row.mark);
            inner
                .store
                .set_schedule_next(space.id, variant, row.revision, next)
                .await?;
            if next > now {
                return Ok(());
            }
        }
        let due = schedule.due(row.mark, now, COUNT_CAP);
        let Some(newest) = due.newest else {
            // `next_at` was stored for a clock that has since been set
            // back.
            inner
                .store
                .set_schedule_next(space.id, variant, row.revision, next_of(row.mark))
                .await?;
            return Ok(());
        };
        let firing = Firing {
            variant: row.variant.clone(),
            key: row.key.clone(),
            at: newest,
            next_at: next_of(newest),
        };
        // A version this release cannot read is not run (C13, §7).
        let version = match space.active_version_id {
            Some(id) => inner
                .store
                .version(id)
                .await?
                .filter(|v| v.not_understood.is_none()),
            None => None,
        };
        let missed_rule = job.missed.unwrap_or_default();
        let missed = |count: u64, why: &str, report: &mut TickReport| {
            self.missed(&space, variant, &schedule, count, newest, why, report);
        };
        if row.paused {
            // Firings while paused do not happen, and leave no event.
            self.pass_firing(space.id, &firing, now).await?;
            return Ok(());
        }
        if version.is_none() {
            if self.pass_firing(space.id, &firing, now).await? {
                missed(due.count, "no_version", report);
            }
            return Ok(());
        }
        let on_time = now.saturating_sub(newest) <= ON_TIME;
        if !on_time && missed_rule == Missed::Skip {
            if self.pass_firing(space.id, &firing, now).await? {
                missed(due.count, "late", report);
            }
            return Ok(());
        }
        // The newest firing starts, by the path of every request; a
        // variant's firing starts a run of that variant.
        match self
            .enqueue_run(space.id, None, RunTrigger::Schedule, Some(&firing))
            .await
        {
            Ok(Some(run)) => {
                report.started.push(run.id);
                if due.count > 1 {
                    missed(due.count - 1, "late", report);
                }
            }
            // Another scheduler dealt with the firing.
            Ok(None) => {}
            // The space was given away since it was read: the firing is a
            // newer node's, and the mark stays.
            Err(error) if error.code == ErrorCode::NodeSpaceElsewhere => {}
            Err(error) if !is_refusal(error.code) && on_time => {
                // Not an answer about the firing: the store or the Hub
                // failed. The mark stays, and the next look tries again
                // while the firing is on time. After that it is dealt
                // with as refused, whatever `missed` says: an error that
                // does not go away would be tried for ever.
                return Err(error);
            }
            Err(refusal) => {
                // `concurrency` or a limit refused the run, or the space
                // has no version to run. The firing is dealt with all the
                // same: an event, not a run record.
                if self.pass_firing(space.id, &firing, now).await? {
                    report.refused += 1;
                    self.event(
                        "schedule.firing_refused",
                        space.id,
                        None,
                        Some(refusal.code),
                        with_variant(
                            json!({
                                "scheduled_for": schedule.local_text(newest),
                                "message": refusal.message,
                            }),
                            variant,
                        ),
                    );
                    if due.count > 1 {
                        missed(due.count - 1, "late", report);
                    }
                }
            }
        }
        Ok(())
    }

    /// The mark was written while the clock was ahead. Without a reset the
    /// schedule would be silent until that time came round.
    async fn reset_mark(
        &self,
        space: &Space,
        row: &ScheduleRow,
        now: Millis,
        report: &mut TickReport,
    ) -> Result<()> {
        if self
            .inner
            .store
            .reset_schedule_mark(space.id, &row.variant, row.mark, now)
            .await?
        {
            report.reset += 1;
            self.event(
                "schedule.clock_reset",
                space.id,
                None,
                None,
                with_variant(json!({ "mark": row.mark, "now": now }), &row.variant),
            );
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn missed(
        &self,
        space: &Space,
        variant: &str,
        schedule: &Schedule,
        count: u64,
        newest: Millis,
        why: &str,
        report: &mut TickReport,
    ) {
        report.missed += count;
        self.event(
            "schedule.firings_missed",
            space.id,
            None,
            None,
            with_variant(
                json!({
                    "count": count,
                    "reason": why,
                    "newest": schedule.local_text(newest),
                }),
                variant,
            ),
        );
    }

    /// Reports a change of a space's schedule made by a deployment, a
    /// rollback or a request: a line in the deployment's log when there
    /// is one, and the event `schedule.changed`. Nothing when the
    /// schedule stays as it was.
    pub(crate) fn report_schedule_change(
        &self,
        space: &Space,
        before: &JobSettings,
        after: &JobSettings,
        actor: Option<UserId>,
        by: &str,
        log: Option<&DeployLog>,
    ) {
        let (old, new) = (shown(before), shown(after));
        if old == new {
            return;
        }
        if let Some(log) = log {
            let line = match (&old, &new) {
                (Some(_), None) => format!(
                    "notice: this deployment removes the schedule of space `{}` ({}). A schedule \
                     set with `openseat schedule` lasts until the next deployment; to keep one, \
                     put it in `[job]` of the project file",
                    space.name,
                    describe(old.as_ref()),
                ),
                _ => format!(
                    "notice: this deployment changes the schedule of space `{}` from {} to {}",
                    space.name,
                    describe(old.as_ref()),
                    describe(new.as_ref()),
                ),
            };
            log.hub(&line);
        }
        self.event(
            "schedule.changed",
            space.id,
            actor,
            None,
            json!({ "old": as_json(old.as_ref()), "new": as_json(new.as_ref()), "by": by }),
        );
    }

    /// Reports the changes of the variants' schedules made by a
    /// deployment or a rollback, as [`Self::report_schedule_change`] does
    /// for the default's: a line in the deployment's log when there is
    /// one, and one `schedule.changed` per variant whose schedule changed,
    /// with its name. A variant added with a schedule, or removed with
    /// one, counts as a change. `by` is `deployment` or `rollback`.
    pub(crate) fn report_variant_schedule_changes(
        &self,
        space: SpaceId,
        before: &SpaceSettings,
        after: &SpaceSettings,
        actor: Option<UserId>,
        by: &str,
        log: Option<&DeployLog>,
    ) {
        let mut names: Vec<&str> = before
            .variants
            .keys()
            .chain(after.variants.keys())
            .map(|name| name.as_str())
            .collect();
        names.sort_unstable();
        names.dedup();
        for name in names {
            let of = |settings: &SpaceSettings| job_of(settings, name).and_then(|job| shown(&job));
            let (old, new) = (of(before), of(after));
            if old == new {
                continue;
            }
            if let Some(log) = log {
                log.hub(&format!(
                    "notice: this deployment changes the schedule of variant `{name}` from {} to \
                     {}",
                    describe(old.as_ref()),
                    describe(new.as_ref()),
                ));
            }
            self.event(
                "schedule.changed",
                space,
                actor,
                None,
                json!({
                    "old": as_json(old.as_ref()),
                    "new": as_json(new.as_ref()),
                    "by": by,
                    "variant": name,
                }),
            );
        }
    }

    /// The space's schedule as shown: the settings, the state, the next
    /// firings and the last firing that started a run.
    ///
    /// Errors: `schedule.not_set`.
    pub async fn schedule_of(&self, space_id: SpaceId) -> Result<ScheduleView> {
        self.variant_schedule_of(space_id, "").await
    }

    /// The schedule of the space's variant `variant` as shown, as
    /// [`Self::schedule_of`] shows the default's (`""`).
    ///
    /// Errors: `variants.unknown` for a variant the space's settings do
    /// not have; `schedule.not_set` for one without a schedule.
    pub async fn variant_schedule_of(
        &self,
        space_id: SpaceId,
        variant: &str,
    ) -> Result<ScheduleView> {
        let space = self.space(space_id).await?;
        let job = job_of_known(&space, variant)?;
        self.view_of(&space, variant, &job).await
    }

    /// The schedules of the space's variants that have one, by name, as
    /// [`Self::variant_schedule_of`] shows each. The default's is not
    /// among them.
    pub async fn variant_schedules(
        &self,
        space_id: SpaceId,
    ) -> Result<std::collections::BTreeMap<String, ScheduleView>> {
        let space = self.space(space_id).await?;
        let mut views = std::collections::BTreeMap::new();
        for (name, settings) in &space.settings.variants {
            let job = settings.as_job();
            if job.schedule.is_none() {
                continue;
            }
            let view = self.view_of(&space, name.as_str(), &job).await?;
            views.insert(name.as_str().to_owned(), view);
        }
        Ok(views)
    }

    async fn view_of(
        &self,
        space: &Space,
        variant: &str,
        job: &JobSettings,
    ) -> Result<ScheduleView> {
        let Some(schedule) = job.parsed_schedule()? else {
            return Err(if variant.is_empty() {
                not_set(space)
            } else {
                variant_not_set(space, variant)
            });
        };
        let row = self.inner.store.variant_schedule(space.id, variant).await?;
        let paused = row.as_ref().is_some_and(|r| r.paused);
        let version = match space.active_version_id {
            Some(id) => self.inner.store.version(id).await?,
            None => None,
        };
        let state = match (paused, version) {
            (true, _) => ScheduleState::Paused,
            (false, None) => ScheduleState::Waiting,
            // A version this release cannot read starts no run here.
            (false, Some(version)) if version.not_understood.is_some() => ScheduleState::Waiting,
            (false, Some(version)) => match self.check_uploaded(&version).await {
                Ok(()) => ScheduleState::Active,
                Err(e) if e.code == ErrorCode::PlanToolUnavailable => ScheduleState::Waiting,
                Err(e) => return Err(e),
            },
        };
        let next = schedule
            .firings_between(self.now(), Millis::MAX, SHOWN_FIRINGS)
            .into_iter()
            .map(|at| schedule.local_text(at))
            .collect();
        let last = row.and_then(|r| match (r.last_fired_at, r.last_run_id) {
            (Some(at), Some(run_id)) => Some(LastFiring {
                scheduled_for: schedule.local_text(at),
                run_id,
            }),
            _ => None,
        });
        Ok(ScheduleView {
            schedule: schedule.fields().to_owned(),
            timezone: schedule.zone_name().to_owned(),
            missed: job.missed.unwrap_or_default(),
            state,
            next,
            last,
        })
    }

    /// Sets the space's schedule through its settings, until the next
    /// deployment takes the settings from the project file. `paused`
    /// stays as it was; the mark moves to now when the fields or the
    /// zone change.
    ///
    /// `read` is the revision of the space the caller read, if any; the
    /// settings are stored on that revision, or on the one read here.
    ///
    /// Errors: `schedule.not_job`, `schedule.invalid`,
    /// `schedule.too_frequent`, `conflict.revision` when the space changed
    /// in between.
    pub async fn set_schedule(
        &self,
        space_id: SpaceId,
        user: UserId,
        asked: &SetSchedule,
        read: Option<i64>,
    ) -> Result<ScheduleView> {
        let space = self.space_at(space_id, read).await?;
        if space.kind != SpaceKind::Job {
            return Err(not_job(&space));
        }
        let mut settings = space.settings.clone();
        settings.job.schedule = Some(asked.schedule.clone());
        settings.job.timezone = asked.timezone.clone();
        settings.job.missed = asked.missed;
        check_schedule(
            SettingsFor::Job,
            &settings.job,
            &self.inner.config.operator_limits,
        )?;
        // With its variants' schedules, within the space's one budget.
        check_schedule_budget_over(
            &settings,
            &space.settings,
            &self.inner.config.operator_limits,
        )?;
        settings.job = settings.job.with_canonical_schedule();
        self.change_settings(
            space_id,
            user,
            settings.clone(),
            Some(space.revision),
            false,
        )
        .await?;
        self.report_schedule_change(
            &space,
            &space.settings.job,
            &settings.job,
            Some(user),
            "api",
            None,
        );
        self.schedule_of(space_id).await
    }

    /// Removes the space's schedule, until the next deployment. `read`
    /// as for [`Deployer::set_schedule`].
    ///
    /// Errors: `schedule.not_set`, `conflict.revision`.
    pub async fn clear_schedule(
        &self,
        space_id: SpaceId,
        user: UserId,
        read: Option<i64>,
    ) -> Result<()> {
        let space = self.space_at(space_id, read).await?;
        if space.settings.job.schedule.is_none() {
            return Err(not_set(&space));
        }
        let mut settings = space.settings.clone();
        settings.job.schedule = None;
        settings.job.timezone = None;
        settings.job.missed = None;
        self.change_settings(
            space_id,
            user,
            settings.clone(),
            Some(space.revision),
            false,
        )
        .await?;
        self.report_schedule_change(
            &space,
            &space.settings.job,
            &settings.job,
            Some(user),
            "api",
            None,
        );
        Ok(())
    }

    /// The space, if it is still at the revision `read` when one is given.
    async fn space_at(&self, space_id: SpaceId, read: Option<i64>) -> Result<Space> {
        let space = self.space(space_id).await?;
        if read.is_some_and(|revision| revision != space.revision) {
            return Err(StoreError::Conflict.into());
        }
        Ok(space)
    }

    /// Pauses or resumes the schedule, as `user`, and records
    /// `schedule.paused` or `schedule.resumed` with them when the state
    /// changes. Firings while it is paused are not made up afterwards. A
    /// deployment does not change it.
    ///
    /// Errors: `schedule.not_set`.
    pub async fn pause_schedule(
        &self,
        space_id: SpaceId,
        user: UserId,
        paused: bool,
    ) -> Result<ScheduleView> {
        self.pause_variant_schedule(space_id, "", user, paused)
            .await
    }

    /// Pauses or resumes the schedule of the variant `variant`, as
    /// [`Self::pause_schedule`] does the default's (`""`). The events
    /// name the variant.
    ///
    /// Errors: `variants.unknown`, `schedule.not_set`.
    pub async fn pause_variant_schedule(
        &self,
        space_id: SpaceId,
        variant: &str,
        user: UserId,
        paused: bool,
    ) -> Result<ScheduleView> {
        let space = self.space(space_id).await?;
        let job = job_of_known(&space, variant)?;
        let not_set = || {
            if variant.is_empty() {
                not_set(&space)
            } else {
                variant_not_set(&space, variant)
            }
        };
        let store = &self.inner.store;
        let before = match job.schedule {
            Some(_) => store.variant_schedule(space_id, variant).await?,
            None => None,
        };
        let Some(before) = before else {
            return Err(not_set());
        };
        let Some(after) = store
            .set_schedule_paused(space_id, variant, paused, self.now())
            .await?
        else {
            return Err(not_set());
        };
        if before.paused != paused && after.revision != before.revision {
            let kind = if paused {
                "schedule.paused"
            } else {
                "schedule.resumed"
            };
            self.event(
                kind,
                space_id,
                Some(user),
                None,
                with_variant(json!({}), variant),
            );
        }
        self.variant_schedule_of(space_id, variant).await
    }
}
