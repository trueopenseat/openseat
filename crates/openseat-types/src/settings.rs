//! Space settings: what a publisher may set, the defaults, how the sources
//! are merged, and the rules a merged result must satisfy.

use crate::error::{Error, ErrorCode, Result};
use crate::params::{ParamDecls, VariantName, shown_name};
use crate::schedule::{DEFAULT_FIRINGS_PER_DAY, Missed, Schedule};
use crate::units::{ByteSize, Duration};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// How a new session picks an instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Assignment {
    /// Fill the busiest instance that has a free slot.
    Pack,
    /// Use the emptiest instance.
    Spread,
}

/// How many nodes of a cluster may run a space at once (stage 5, C75).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Nodes {
    /// Any node may run instances and runs of the space.
    #[default]
    Any,
    /// One member at a time holds the space: every instance and run of it
    /// is on that member. Accepted and inert on an installation with one
    /// node.
    One,
}

/// How an application learns who the viewer is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Identity {
    /// A header on each request.
    Header,
    /// One instance per user: the user is told to the process at its
    /// start, in `OPENSEAT_USER` and `OPENSEAT_GROUPS`.
    Start,
}

/// Whether an instance may open outbound connections.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Network {
    Allow,
    Deny,
}

/// The `[capacity]` table. A field that is `None` was not set.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapacitySettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_instances: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_instances: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slots_per_instance: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spare_slots: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup_timeout: Option<Duration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_timeout: Option<Duration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drain_timeout: Option<Duration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_limit: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_timeout: Option<Duration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_timeout: Option<Duration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_failures: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_grace: Option<Duration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_lifetime: Option<Duration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignment: Option<Assignment>,
    /// `"any"` or `"one"` (stage 5, C75).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nodes: Option<Nodes>,
}

/// The `[session]` table.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_idle_timeout: Option<Duration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_confirm_timeout: Option<Duration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_sessions_per_user: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<Identity>,
    /// Whether a client's `Authorization` header reaches the application
    /// even when no `X-OpenSeat-Auth` header carries the caller's Hub
    /// token. A Hub credential is removed all the same. Off when not set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pass_authorization: Option<bool>,
}

/// The `[launch]` table: overrides of the plan.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaunchSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}

/// The `[resources]` table: limits for each instance.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceSettings {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::units::float::option::deserialize"
    )]
    pub cpu: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<ByteSize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pids: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<Network>,
}

/// The `[retention]` table.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetentionSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub versions_kept: Option<u32>,
    /// Run records, with their logs, kept for a job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runs_kept: Option<u32>,
    /// Published outputs kept for a job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outputs_kept: Option<u32>,
}

/// What happens to a request for a run while a run of the space is queued
/// or running.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Concurrency {
    /// The request is refused.
    Skip,
    /// The request waits.
    Queue,
    /// Runs overlap, up to the server's `limits.runs_per_space`.
    Allow,
}

/// The `[compat]` table (stage 3b): how the space behaves for programs
/// written for another server.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompatSettings {
    /// Whether the proxy tells the application who the viewer is in the
    /// header another server uses. Off when not set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connect_identity: Option<bool>,
}

/// The `[job]` table: settings of a job-kind space.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobSettings {
    /// The longest a run may take.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_timeout: Option<Duration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrency: Option<Concurrency>,
    /// How often a run that failed or was lost is tried again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retries: Option<u32>,
    /// Five cron fields: when a run starts by itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<String>,
    /// The IANA zone `schedule` is read in. UTC when not set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    /// What happens to firings that were not started on time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missed: Option<Missed>,
}

impl JobSettings {
    /// The schedule these settings hold, checked against the grammar and
    /// the zone data. `None` without a schedule.
    ///
    /// Errors: `schedule.invalid`, also for `timezone` or `missed`
    /// without `schedule`.
    pub fn parsed_schedule(&self) -> Result<Option<Schedule>> {
        match &self.schedule {
            Some(text) => Schedule::parse(text, self.timezone.as_deref()).map(Some),
            None if self.timezone.is_some() || self.missed.is_some() => Err(Error::new(
                ErrorCode::ScheduleInvalid,
                "`[job] timezone` and `[job] missed` apply to a schedule, and `[job] schedule` \
                 is not set",
            )),
            None => Ok(None),
        }
    }

    /// The key that changes when the firing times change: the fields and
    /// the zone. `None` without a schedule.
    pub fn schedule_key(&self) -> Option<String> {
        crate::schedule::key(self.schedule.as_deref(), self.timezone.as_deref())
    }

    /// The same settings with the schedule written as the Hub shows it:
    /// fields separated by one space, the zone by its canonical name.
    /// Settings whose schedule does not parse are returned as they are.
    #[must_use]
    pub fn with_canonical_schedule(mut self) -> JobSettings {
        if let Ok(Some(schedule)) = self.parsed_schedule() {
            self.schedule = Some(schedule.fields().to_owned());
            if self.timezone.is_some() {
                self.timezone = Some(schedule.zone_name().to_owned());
            }
        }
        self
    }
}

/// Checks the schedule of settings that are being set: by a deployment's
/// plan phase or through the API. The grammar, the zone, that it fires at
/// all, and the daily limit. A schedule already stored is not
/// checked again when the operator lowers the limit, so this is not part
/// of [`resolve_for`], which every run calls.
///
/// Errors: `schedule.not_job` for a service, `schedule.invalid`,
/// `schedule.too_frequent`.
pub fn check_schedule(kind: SettingsFor, job: &JobSettings, limits: &OperatorLimits) -> Result<()> {
    let has_any = job.schedule.is_some() || job.timezone.is_some() || job.missed.is_some();
    if kind == SettingsFor::Service && has_any {
        return Err(not_job());
    }
    if let Some(schedule) = job.parsed_schedule()? {
        schedule.check(limits.schedule_firings_per_day)?;
    }
    Ok(())
}

fn not_job() -> Error {
    Error::new(
        ErrorCode::ScheduleNotJob,
        "a schedule applies to scripts and documents only; this space is a service",
    )
}

fn is_default<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

/// Space settings as one source gives them: the project file, a later
/// change through the API, or a content type's defaults.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpaceSettings {
    #[serde(default)]
    pub capacity: CapacitySettings,
    #[serde(default)]
    pub session: SessionSettings,
    #[serde(default)]
    pub launch: LaunchSettings,
    #[serde(default)]
    pub resources: ResourceSettings,
    #[serde(default)]
    pub retention: RetentionSettings,
    /// Left out when nothing in it is set, so that the stored settings and
    /// the spec hash of a service are what they were before jobs existed.
    #[serde(default, skip_serializing_if = "is_default")]
    pub job: JobSettings,
    /// Left out when nothing in it is set, for the same reason.
    #[serde(default, skip_serializing_if = "is_default")]
    pub compat: CompatSettings,
    /// The variants of a document (stage 3d), by name. Left out when there
    /// are none, so that the settings digest of a space without variants
    /// is what it was before variants existed (C28).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub variants: BTreeMap<VariantName, VariantSettings>,
}

impl SpaceSettings {
    /// Reads the settings a row stores. A field this release does not know,
    /// written by the next one, does not stop the row from being read; it is
    /// left out here and put back by [`SpaceSettings::to_stored`] (C13).
    /// What is read from a project file or a request does not come through
    /// here and stays strict.
    pub fn from_stored(text: &str) -> std::result::Result<SpaceSettings, serde_json::Error> {
        crate::stored::parse::<SpaceSettings>(text).map(|stored| stored.value)
    }

    /// The text to store for these settings over a row that holds `old`:
    /// the fields of `old` this release does not know are kept (C13). A
    /// variant that these settings no longer have does not come back for
    /// the sake of a field inside it.
    pub fn to_stored(&self, old: Option<&str>) -> String {
        crate::stored::write(self, old, |path| {
            path.first().map(String::as_str) != Some("variants")
        })
    }
}

/// One `[variants.<name>]` table: a named set of values of a document's
/// parameters, rendered and published by itself (stage 3d).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VariantSettings {
    /// Values for some or all of the parameters, by name; the rest take
    /// their defaults. Checked against the version's declarations.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, serde_json::Value>,
    /// The variant's own schedule, as in `[job]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missed: Option<Missed>,
}

impl VariantSettings {
    /// The values as a request would give them.
    pub fn given(&self) -> serde_json::Map<String, serde_json::Value> {
        self.params
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect()
    }

    /// The variant's schedule as `[job]` settings, for the checks and the
    /// key of a schedule.
    pub fn as_job(&self) -> JobSettings {
        JobSettings {
            schedule: self.schedule.clone(),
            timezone: self.timezone.clone(),
            missed: self.missed,
            ..JobSettings::default()
        }
    }
}

/// The most variants any space may have, whatever the run queue: it
/// bounds the runs one activation queues.
pub const MAX_VARIANTS: u32 = 32;

/// The most variants a space may have with a run queue of `run_queue`:
/// one fewer than the queue, so that a run of each variant and of the
/// default has a place, and at most [`MAX_VARIANTS`]. A queue of 0 or 1
/// allows none.
pub const fn max_variants(run_queue: u32) -> u32 {
    let below = run_queue.saturating_sub(1);
    if below < MAX_VARIANTS {
        below
    } else {
        MAX_VARIANTS
    }
}

/// What a version can do with variants.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VariantsAllowed {
    /// The version's runs publish output: it is a document.
    pub publishes: bool,
    /// The version's type takes parameters and it declares some.
    pub takes_params: bool,
}

fn variants_invalid(message: String) -> Error {
    Error::new(ErrorCode::VariantsInvalid, message)
}

/// Checks the variants of settings that are being set, by a deployment or
/// a rollback, against the parameters of the version they will run with.
/// `before` are the variants the space has now: when the operator has
/// lowered `limits.run_queue` below a space's variants, the space keeps
/// them, but may not add one (C31).
///
/// Errors: `variants.invalid`, naming the variant and the parameter and
/// never a value; `schedule.too_frequent` for a variant's schedule that
/// fires too often by itself.
pub fn check_variants(
    variants: &BTreeMap<VariantName, VariantSettings>,
    before: &BTreeMap<VariantName, VariantSettings>,
    decls: &ParamDecls,
    allowed: VariantsAllowed,
    run_queue: u32,
    limits: &OperatorLimits,
) -> Result<()> {
    if variants.is_empty() {
        return Ok(());
    }
    if !allowed.publishes {
        return Err(variants_invalid(
            "`[variants]` applies to documents only: a variant is a rendering that is \
             published by itself, and this space's runs publish no output"
                .to_owned(),
        ));
    }
    if !allowed.takes_params || decls.is_empty() {
        return Err(variants_invalid(
            "`[variants]` needs parameters: declare them in `[params]`, with a content type \
             that takes them"
                .to_owned(),
        ));
    }
    let most = max_variants(run_queue);
    let count = u32::try_from(variants.len()).unwrap_or(u32::MAX);
    if count > most && variants.keys().any(|name| !before.contains_key(name)) {
        return Err(variants_invalid(format!(
            "`[variants]` has {count}; this server allows at most {most} \
             (`limits.run_queue` less one, and at most {MAX_VARIANTS}). A space that has more \
             from before keeps them, but may not add one"
        )));
    }
    for (name, variant) in variants {
        let at = format!("`[variants.{}]`", shown_name(name.as_str()));
        if let Some(why) = VariantName::refused(name.as_str()) {
            return Err(variants_invalid(format!("{at}: the name {why}")));
        }
        typed_values(name, variant, decls)?;
        let job = variant.as_job();
        match job.parsed_schedule() {
            Ok(Some(schedule)) => schedule.check(limits.schedule_firings_per_day)?,
            Ok(None) => {}
            Err(e) => {
                let table = format!("[variants.{}]", shown_name(name.as_str()));
                return Err(variants_invalid(format!(
                    "{at}: {}",
                    e.message.replace("[job]", &table)
                )));
            }
        }
    }
    Ok(())
}

/// The values of the variant `name`, checked against `decls`, each as its
/// parameter's JSON type. Errors: `variants.invalid`, naming the variant
/// and the parameter, never a value.
fn typed_values(
    name: &VariantName,
    variant: &VariantSettings,
    decls: &ParamDecls,
) -> Result<serde_json::Map<String, serde_json::Value>> {
    decls.typed(&variant.given()).map_err(|e| {
        variants_invalid(format!(
            "`[variants.{}]`: {}",
            shown_name(name.as_str()),
            e.message
        ))
    })
}

/// `settings` with the values of each variant as their parameters' JSON
/// types, as [`ParamDecls::typed`] makes them: what a deployment or a
/// rollback writes, after [`check_variants`]. A project file may give
/// `"2027"` for an integer, as `openseat run --param` may; every reader
/// after the write reads values by their structure, and the digest the
/// owner approves is of the typed form.
///
/// Errors: `variants.invalid`, as [`check_variants`].
pub fn with_typed_variants(
    mut settings: SpaceSettings,
    decls: &ParamDecls,
) -> Result<SpaceSettings> {
    for (name, variant) in &mut settings.variants {
        variant.params = typed_values(name, variant, decls)?.into_iter().collect();
    }
    Ok(settings)
}

/// Checks that a space's schedules together, the default's and those of
/// its variants, fire at most `limits.schedule_firings_per_day` times a
/// day, each counted as one schedule is counted (C7). A schedule that does
/// not parse counts nothing here; its own check refuses it.
///
/// Errors: `schedule.too_frequent`.
pub fn check_schedule_budget(settings: &SpaceSettings, limits: &OperatorLimits) -> Result<()> {
    crate::schedule::check_total(firings_per_day(settings), limits.schedule_firings_per_day)
}

/// The firings a day of a space's schedules together, the default's and
/// its variants'. A schedule that does not parse counts nothing.
fn firings_per_day(settings: &SpaceSettings) -> u32 {
    let job = std::iter::once(settings.job.clone());
    let variants = settings.variants.values().map(VariantSettings::as_job);
    job.chain(variants)
        .filter_map(|job| job.parsed_schedule().ok().flatten())
        .fold(0u32, |sum, schedule| sum.saturating_add(schedule.per_day()))
}

/// [`check_schedule_budget`] for settings being set over `before`, the
/// space's settings now: when every schedule, the default's and the
/// variants', stays as it was, nothing is checked again, so that a space
/// over a lowered limit keeps its schedules (stage 3a), as it keeps its
/// variants (C31). A space that was over the limit already may change
/// its schedules as long as they do not fire more often than before: it
/// is refused only a total over the limit and higher than it had.
///
/// Errors: `schedule.too_frequent`.
pub fn check_schedule_budget_over(
    settings: &SpaceSettings,
    before: &SpaceSettings,
    limits: &OperatorLimits,
) -> Result<()> {
    let keys = |s: &SpaceSettings| {
        std::iter::once((String::new(), s.job.schedule_key()))
            .chain(
                s.variants
                    .iter()
                    .map(|(name, v)| (name.as_str().to_owned(), v.as_job().schedule_key())),
            )
            .filter(|(_, key)| key.is_some())
            .collect::<Vec<_>>()
    };
    if keys(settings) == keys(before) {
        return Ok(());
    }
    let limit = limits.schedule_firings_per_day;
    let (total, was) = (firings_per_day(settings), firings_per_day(before));
    if was > limit && total <= was {
        return Ok(());
    }
    crate::schedule::check_total(total, limit)
}

/// The part of a space's address under which a variant's output is
/// served: `<space address>/.openseat/variants/<name>/` (C17).
pub const VARIANTS_PATH: &str = ".openseat/variants/";

/// The address of the variant `name`'s output under the space's address
/// `space_url`, with or without its final `/`. The default rendering, the
/// empty name, is at the space's address itself.
pub fn variant_url(space_url: &str, name: &str) -> String {
    let base = space_url.trim_end_matches('/');
    if name.is_empty() {
        return format!("{base}/");
    }
    format!("{base}/{VARIANTS_PATH}{name}/")
}

macro_rules! fill {
    ($this:expr, $lower:expr; $( $field:ident ),* $(,)?) => {
        $( if $this.$field.is_none() { $this.$field = $lower.$field.clone(); } )*
    };
}

impl SpaceSettings {
    /// Fills every setting this source leaves unset from `lower`. Variables
    /// in `[launch] env` are joined; where both name one, this source wins.
    #[must_use]
    pub fn or(mut self, lower: &SpaceSettings) -> SpaceSettings {
        fill!(self.capacity, lower.capacity;
            min_instances, max_instances, slots_per_instance, spare_slots,
            startup_timeout, idle_timeout, drain_timeout, wait_limit,
            wait_timeout, request_timeout, health_failures, stop_grace,
            max_lifetime, assignment, nodes);
        fill!(self.session, lower.session;
            session_idle_timeout, session_confirm_timeout,
            max_sessions_per_user, identity, pass_authorization);
        fill!(self.launch, lower.launch; command);
        for (name, value) in &lower.launch.env {
            self.launch
                .env
                .entry(name.clone())
                .or_insert_with(|| value.clone());
        }
        fill!(self.resources, lower.resources; cpu, memory, pids, network);
        fill!(self.retention, lower.retention; versions_kept, runs_kept, outputs_kept);
        // A schedule is never a default: it is the space's own or none.
        fill!(self.job, lower.job; run_timeout, concurrency, retries);
        fill!(self.compat, lower.compat; connect_identity);
        // Variants, like a schedule, are never a default: the space's own
        // are kept as they are.
        self
    }
}

/// The server's defaults: the lowest source. `slots_per_instance` has no
/// server default; a content type must give one.
#[derive(Clone, Debug, PartialEq)]
pub struct ServerDefaults {
    pub cpu: f64,
    pub memory: ByteSize,
    pub pids: u32,
    pub network: Network,
    /// `defaults.capacity.nodes` (C75).
    pub nodes: Nodes,
}

impl Default for ServerDefaults {
    fn default() -> Self {
        Self {
            cpu: 1.0,
            memory: ByteSize::from_gib(2),
            pids: 256,
            network: Network::Allow,
            nodes: Nodes::Any,
        }
    }
}

/// The most a space may ask for.
#[derive(Clone, Debug, PartialEq)]
pub struct OperatorLimits {
    pub max_instances: u32,
    pub slots_per_instance: u32,
    pub cpu: f64,
    pub memory: ByteSize,
    pub pids: u32,
    pub allow_launch_override: bool,
    /// The longest `[job] run_timeout` a space may set.
    pub run_timeout: Duration,
    /// The most firings a schedule may have on one local day.
    pub schedule_firings_per_day: u32,
}

impl Default for OperatorLimits {
    fn default() -> Self {
        Self {
            max_instances: 20,
            slots_per_instance: 200,
            cpu: 8.0,
            memory: ByteSize::from_gib(16),
            pids: 512,
            allow_launch_override: true,
            run_timeout: Duration::from_mins(360),
            schedule_firings_per_day: DEFAULT_FIRINGS_PER_DAY,
        }
    }
}

/// Settings with every value decided.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EffectiveSettings {
    pub min_instances: u32,
    pub max_instances: u32,
    pub slots_per_instance: u32,
    pub spare_slots: u32,
    pub startup_timeout: Duration,
    pub idle_timeout: Duration,
    pub drain_timeout: Duration,
    pub wait_limit: u32,
    pub wait_timeout: Duration,
    pub request_timeout: Duration,
    pub health_failures: u32,
    pub stop_grace: Duration,
    pub max_lifetime: Option<Duration>,
    pub assignment: Assignment,
    /// Left out when `any`, so that the stored form of a space that does
    /// not set it is what it was before (C75).
    #[serde(default, skip_serializing_if = "is_any")]
    pub nodes: Nodes,
    pub session_idle_timeout: Duration,
    pub session_confirm_timeout: Duration,
    pub max_sessions_per_user: u32,
    pub identity: Identity,
    pub command: Option<Vec<String>>,
    pub env: BTreeMap<String, String>,
    #[serde(deserialize_with = "crate::units::float::deserialize")]
    pub cpu: f64,
    pub memory: ByteSize,
    pub pids: u32,
    pub network: Network,
    pub versions_kept: u32,
    #[serde(default = "default_run_timeout")]
    pub run_timeout: Duration,
    #[serde(default = "default_concurrency")]
    pub concurrency: Concurrency,
    #[serde(default)]
    pub retries: u32,
    #[serde(default = "default_runs_kept")]
    pub runs_kept: u32,
    #[serde(default = "default_outputs_kept")]
    pub outputs_kept: u32,
    /// `[session] pass_authorization`. Left out when off, so that the spec
    /// of a space that does not set it is what it was before.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pass_authorization: bool,
}

/// The most retries a space may ask for.
pub const MAX_RETRIES: u32 = 10;

/// The most run records, each with a log, a space may keep.
pub const MAX_RUNS_KEPT: u32 = 1000;

/// The most published outputs a space may keep. Each can be as large as
/// `limits.output_size`.
pub const MAX_OUTPUTS_KEPT: u32 = 100;

fn is_any(nodes: &Nodes) -> bool {
    *nodes == Nodes::Any
}

fn default_run_timeout() -> Duration {
    Duration::from_mins(60)
}

const fn default_concurrency() -> Concurrency {
    Concurrency::Skip
}

const fn default_runs_kept() -> u32 {
    50
}

const fn default_outputs_kept() -> u32 {
    5
}

/// What kind of space the settings are decided for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsFor {
    Service,
    /// A job has no instances that serve and no slots: the capacity and
    /// session settings do not apply to it.
    Job,
}

/// Decides every setting: the space's own value, then the content type's
/// default, then the server's. Checks the result against the rules and the
/// operator's limits.
///
/// Errors: `settings.invalid` for a value that breaks a rule,
/// `settings.reserved_name` for a reserved variable name, and
/// `plan.limit_exceeded` for a value above an operator limit.
pub fn resolve(
    space: &SpaceSettings,
    type_defaults: &SpaceSettings,
    server: &ServerDefaults,
    limits: &OperatorLimits,
) -> Result<EffectiveSettings> {
    resolve_for(SettingsFor::Service, space, type_defaults, server, limits)
}

/// As [`resolve`], for a service or for a job. A job needs no
/// `slots_per_instance`, and may not set `identity = "start"`.
pub fn resolve_for(
    kind: SettingsFor,
    space: &SpaceSettings,
    type_defaults: &SpaceSettings,
    server: &ServerDefaults,
    limits: &OperatorLimits,
) -> Result<EffectiveSettings> {
    let s = space.clone().or(type_defaults);
    let c = &s.capacity;
    let slots_per_instance = match (c.slots_per_instance, kind) {
        (Some(slots), _) => slots,
        (None, SettingsFor::Job) => 1,
        (None, SettingsFor::Service) => {
            return Err(invalid(
                "`slots_per_instance` is not set and the content type gives no default",
            ));
        }
    };
    // A schedule on a service has its own code, from the plan phase and
    // from the API alike.
    if kind == SettingsFor::Service
        && (s.job.schedule.is_some() || s.job.timezone.is_some() || s.job.missed.is_some())
    {
        return Err(not_job());
    }
    if kind == SettingsFor::Service && s.job != JobSettings::default() {
        return Err(invalid(
            "`[job]` is set, but the space is a service; `[job]` applies to scripts and \
             documents only",
        ));
    }
    if kind == SettingsFor::Job && s.session.identity == Some(Identity::Start) {
        return Err(invalid(
            "`identity = \"start\"` cannot be used on a script or a document: a run has no \
             viewer, so there is no user to start it for",
        ));
    }
    let e = EffectiveSettings {
        min_instances: c.min_instances.unwrap_or(0),
        max_instances: c.max_instances.unwrap_or(3),
        slots_per_instance,
        spare_slots: c.spare_slots.unwrap_or(0),
        startup_timeout: c.startup_timeout.unwrap_or(Duration::from_mins(2)),
        idle_timeout: c.idle_timeout.unwrap_or(Duration::from_mins(5)),
        drain_timeout: c.drain_timeout.unwrap_or(Duration::from_mins(30)),
        wait_limit: c.wait_limit.unwrap_or(100),
        wait_timeout: c.wait_timeout.unwrap_or(Duration::from_secs(30)),
        request_timeout: c.request_timeout.unwrap_or(Duration::from_mins(5)),
        health_failures: c.health_failures.unwrap_or(3),
        stop_grace: c.stop_grace.unwrap_or(Duration::from_secs(10)),
        max_lifetime: c.max_lifetime,
        assignment: c.assignment.unwrap_or(Assignment::Pack),
        nodes: c.nodes.unwrap_or(server.nodes),
        session_idle_timeout: s
            .session
            .session_idle_timeout
            .unwrap_or(Duration::from_mins(15)),
        session_confirm_timeout: s
            .session
            .session_confirm_timeout
            .unwrap_or(Duration::from_secs(60)),
        max_sessions_per_user: s.session.max_sessions_per_user.unwrap_or(10),
        identity: s.session.identity.unwrap_or(Identity::Header),
        command: s.launch.command.clone(),
        env: s.launch.env.clone(),
        cpu: s.resources.cpu.unwrap_or(server.cpu),
        memory: s.resources.memory.unwrap_or(server.memory),
        pids: s.resources.pids.unwrap_or(server.pids),
        network: s.resources.network.unwrap_or(server.network),
        versions_kept: s.retention.versions_kept.unwrap_or(5),
        run_timeout: s.job.run_timeout.unwrap_or_else(default_run_timeout),
        concurrency: s.job.concurrency.unwrap_or(default_concurrency()),
        retries: s.job.retries.unwrap_or(0),
        runs_kept: s.retention.runs_kept.unwrap_or(default_runs_kept()),
        outputs_kept: s.retention.outputs_kept.unwrap_or(default_outputs_kept()),
        pass_authorization: s.session.pass_authorization.unwrap_or(false),
    };
    check_rules(&e)?;
    check_limits(&e, space, limits)?;
    Ok(e)
}

fn invalid(message: impl Into<String>) -> Error {
    Error::new(ErrorCode::SettingsInvalid, message)
}

fn check_rules(e: &EffectiveSettings) -> Result<()> {
    if e.max_instances == 0 {
        return Err(invalid("`max_instances` must be at least 1"));
    }
    if e.min_instances > e.max_instances {
        return Err(invalid(format!(
            "`min_instances` ({}) is greater than `max_instances` ({})",
            e.min_instances, e.max_instances
        )));
    }
    if e.slots_per_instance == 0 {
        return Err(invalid("`slots_per_instance` must be at least 1"));
    }
    if e.health_failures == 0 {
        return Err(invalid("`health_failures` must be at least 1"));
    }
    if e.max_sessions_per_user == 0 {
        return Err(invalid("`max_sessions_per_user` must be at least 1"));
    }
    if e.versions_kept == 0 {
        return Err(invalid("`versions_kept` must be at least 1"));
    }
    if e.runs_kept == 0 {
        return Err(invalid("`runs_kept` must be at least 1"));
    }
    if e.runs_kept > MAX_RUNS_KEPT {
        return Err(invalid(format!(
            "`runs_kept` is {}; at most {MAX_RUNS_KEPT} are allowed",
            e.runs_kept
        )));
    }
    if e.outputs_kept == 0 {
        return Err(invalid("`outputs_kept` must be at least 1"));
    }
    if e.outputs_kept > MAX_OUTPUTS_KEPT {
        return Err(invalid(format!(
            "`outputs_kept` is {}; at most {MAX_OUTPUTS_KEPT} are allowed",
            e.outputs_kept
        )));
    }
    if e.run_timeout.as_millis() == 0 {
        return Err(invalid("`run_timeout` must be greater than zero"));
    }
    if e.retries > MAX_RETRIES {
        return Err(invalid(format!(
            "`retries` is {}; at most {MAX_RETRIES} are allowed",
            e.retries
        )));
    }
    for (name, value) in [
        ("startup_timeout", e.startup_timeout),
        ("request_timeout", e.request_timeout),
        ("session_idle_timeout", e.session_idle_timeout),
        ("session_confirm_timeout", e.session_confirm_timeout),
    ] {
        if value.as_millis() == 0 {
            return Err(invalid(format!("`{name}` must be greater than zero")));
        }
    }
    if e.max_lifetime.is_some_and(|d| d.as_millis() == 0) {
        return Err(invalid("`max_lifetime` must be greater than zero"));
    }
    if !(e.cpu.is_finite() && e.cpu > 0.0) {
        return Err(invalid("`cpu` must be greater than zero"));
    }
    if e.memory.as_bytes() == 0 {
        return Err(invalid("`memory` must be greater than zero"));
    }
    if e.pids == 0 {
        return Err(invalid("`pids` must be at least 1"));
    }
    // One instance per user: an instance belongs to the user it was
    // started for, so none can be started ahead of a user.
    if e.identity == Identity::Start && (e.spare_slots != 0 || e.min_instances != 0) {
        return Err(invalid(
            "`identity = \"start\"` requires `spare_slots = 0` and `min_instances = 0`: an \
             instance is started for one user and cannot be started before that user arrives",
        ));
    }
    if e.command.as_ref().is_some_and(Vec::is_empty) {
        return Err(invalid("`[launch] command` may not be an empty list"));
    }
    for name in e.env.keys() {
        check_env_name(name)?;
    }
    Ok(())
}

fn check_limits(
    e: &EffectiveSettings,
    space: &SpaceSettings,
    limits: &OperatorLimits,
) -> Result<()> {
    let over = |name: &str, asked: String, most: String| {
        Error::new(
            ErrorCode::PlanLimitExceeded,
            format!("`{name}` is {asked}; this server allows at most {most}"),
        )
    };
    if e.max_instances > limits.max_instances {
        return Err(over(
            "max_instances",
            e.max_instances.to_string(),
            limits.max_instances.to_string(),
        ));
    }
    if e.slots_per_instance > limits.slots_per_instance {
        return Err(over(
            "slots_per_instance",
            e.slots_per_instance.to_string(),
            limits.slots_per_instance.to_string(),
        ));
    }
    if e.cpu > limits.cpu {
        return Err(over("cpu", e.cpu.to_string(), limits.cpu.to_string()));
    }
    if e.memory > limits.memory {
        return Err(over(
            "memory",
            e.memory.to_string(),
            limits.memory.to_string(),
        ));
    }
    if e.pids > limits.pids {
        return Err(over("pids", e.pids.to_string(), limits.pids.to_string()));
    }
    if e.run_timeout > limits.run_timeout {
        return Err(over(
            "run_timeout",
            e.run_timeout.to_string(),
            limits.run_timeout.to_string(),
        ));
    }
    // Only the publisher's own override is limited, not a content type's.
    if space.launch.command.is_some() && !limits.allow_launch_override {
        return Err(Error::new(
            ErrorCode::PlanLimitExceeded,
            "`[launch] command` is set; this server does not allow replacing the launch command",
        ));
    }
    Ok(())
}

/// Prefixes of variable names that only the Hub may set.
pub const RESERVED_ENV_PREFIXES: &[&str] = &["OPENSEAT_", "CONNECT_"];

/// Variables an environment kind sets for an instance to work. A space may
/// not set them.
pub const RESERVED_ENV_NAMES: &[&str] = &[
    "PATH",
    "HOME",
    "TMPDIR",
    "VIRTUAL_ENV",
    "R_LIBS",
    "R_LIBS_USER",
    "R_LIBS_SITE",
];

/// Checks the name of a plain variable or a secret.
pub fn check_env_name(name: &str) -> Result<()> {
    let well_formed = !name.is_empty()
        && !name.as_bytes()[0].is_ascii_digit()
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    if !well_formed {
        return Err(invalid(format!(
            "`{name}` is not a valid variable name: use letters, digits and `_`, not starting with a digit"
        )));
    }
    if RESERVED_ENV_PREFIXES.iter().any(|p| name.starts_with(p))
        || RESERVED_ENV_NAMES.contains(&name)
    {
        return Err(Error::new(
            ErrorCode::SettingsReservedName,
            format!("the variable name `{name}` is reserved for the Hub"),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    type Change = Box<dyn Fn(&mut SpaceSettings)>;

    fn type_defaults() -> SpaceSettings {
        let mut t = SpaceSettings::default();
        t.capacity.slots_per_instance = Some(10);
        t
    }

    fn resolve_with(space: &SpaceSettings) -> Result<EffectiveSettings> {
        resolve(
            space,
            &type_defaults(),
            &ServerDefaults::default(),
            &OperatorLimits::default(),
        )
    }

    fn code(r: Result<EffectiveSettings>) -> ErrorCode {
        r.unwrap_err().code
    }

    #[test]
    fn unset_settings_take_the_documented_defaults() {
        let e = resolve_with(&SpaceSettings::default()).unwrap();
        assert_eq!(e.min_instances, 0);
        assert_eq!(e.max_instances, 3);
        assert_eq!(e.slots_per_instance, 10);
        assert_eq!(e.spare_slots, 0);
        assert_eq!(e.startup_timeout, Duration::from_mins(2));
        assert_eq!(e.idle_timeout, Duration::from_mins(5));
        assert_eq!(e.drain_timeout, Duration::from_mins(30));
        assert_eq!(
            (e.wait_limit, e.wait_timeout),
            (100, Duration::from_secs(30))
        );
        assert_eq!(e.request_timeout, Duration::from_mins(5));
        assert_eq!(e.health_failures, 3);
        assert_eq!(e.stop_grace, Duration::from_secs(10));
        assert_eq!(e.max_lifetime, None);
        assert_eq!(e.assignment, Assignment::Pack);
        assert_eq!(e.session_idle_timeout, Duration::from_mins(15));
        assert_eq!(e.session_confirm_timeout, Duration::from_secs(60));
        assert_eq!(e.max_sessions_per_user, 10);
        assert_eq!(e.identity, Identity::Header);
        assert_eq!((e.cpu, e.memory, e.pids), (1.0, ByteSize::from_gib(2), 256));
        assert_eq!(e.network, Network::Allow);
        assert_eq!(e.versions_kept, 5);
    }

    #[test]
    fn the_space_wins_over_the_type_and_the_type_over_the_server() {
        let mut t = type_defaults();
        t.capacity.idle_timeout = Some(Duration::from_mins(20));
        t.capacity.max_instances = Some(2);
        t.launch.env.insert("A".into(), "type".into());
        t.launch.env.insert("B".into(), "type".into());
        let mut s = SpaceSettings::default();
        s.capacity.max_instances = Some(5);
        s.launch.env.insert("A".into(), "space".into());
        let e = resolve(
            &s,
            &t,
            &ServerDefaults::default(),
            &OperatorLimits::default(),
        )
        .unwrap();
        assert_eq!(e.max_instances, 5);
        assert_eq!(e.idle_timeout, Duration::from_mins(20));
        assert_eq!(e.env["A"], "space");
        assert_eq!(e.env["B"], "type");
    }

    #[test]
    fn a_type_without_slots_is_refused() {
        let r = resolve(
            &SpaceSettings::default(),
            &SpaceSettings::default(),
            &ServerDefaults::default(),
            &OperatorLimits::default(),
        );
        assert_eq!(code(r), ErrorCode::SettingsInvalid);
    }

    #[test]
    fn values_that_break_a_rule_are_refused() {
        let cases: Vec<Change> = vec![
            Box::new(|s| s.capacity.max_instances = Some(0)),
            Box::new(|s| {
                s.capacity.min_instances = Some(4);
                s.capacity.max_instances = Some(3);
            }),
            Box::new(|s| s.capacity.slots_per_instance = Some(0)),
            Box::new(|s| s.capacity.health_failures = Some(0)),
            Box::new(|s| s.capacity.startup_timeout = Some(Duration::from_millis(0))),
            Box::new(|s| s.capacity.max_lifetime = Some(Duration::from_millis(0))),
            Box::new(|s| s.session.max_sessions_per_user = Some(0)),
            Box::new(|s| s.resources.cpu = Some(0.0)),
            Box::new(|s| s.resources.cpu = Some(f64::NAN)),
            Box::new(|s| s.resources.memory = Some(ByteSize::from_bytes(0))),
            Box::new(|s| s.resources.pids = Some(0)),
            Box::new(|s| s.retention.versions_kept = Some(0)),
            Box::new(|s| s.retention.runs_kept = Some(0)),
            Box::new(|s| s.retention.runs_kept = Some(MAX_RUNS_KEPT + 1)),
            Box::new(|s| s.retention.outputs_kept = Some(0)),
            Box::new(|s| s.retention.outputs_kept = Some(MAX_OUTPUTS_KEPT + 1)),
            Box::new(|s| s.launch.command = Some(vec![])),
            Box::new(|s| {
                s.launch.env.insert("1BAD".into(), "x".into());
            }),
            Box::new(|s| {
                s.launch.env.insert("A=B".into(), "x".into());
            }),
        ];
        for (n, change) in cases.iter().enumerate() {
            let mut s = SpaceSettings::default();
            change(&mut s);
            assert_eq!(
                code(resolve_with(&s)),
                ErrorCode::SettingsInvalid,
                "case {n}"
            );
        }
    }

    #[test]
    fn identity_start_is_refused_for_a_script_or_a_document() {
        let mut s = SpaceSettings::default();
        s.session.identity = Some(Identity::Start);
        let error = resolve_for(
            SettingsFor::Job,
            &s,
            &SpaceSettings::default(),
            &ServerDefaults::default(),
            &OperatorLimits::default(),
        )
        .unwrap_err();
        assert_eq!(error.code, ErrorCode::SettingsInvalid);
        assert!(error.message.contains("no user"), "{}", error.message);
        // The identity headers a job never gets are no error.
        s.session.identity = Some(Identity::Header);
        resolve_for(
            SettingsFor::Job,
            &s,
            &SpaceSettings::default(),
            &ServerDefaults::default(),
            &OperatorLimits::default(),
        )
        .unwrap();
    }

    #[test]
    fn identity_start_needs_no_instances_ahead_of_users() {
        let mut s = SpaceSettings::default();
        s.session.identity = Some(Identity::Start);
        assert_eq!(resolve_with(&s).unwrap().identity, Identity::Start);
        s.capacity.min_instances = Some(1);
        let e = resolve_with(&s).unwrap_err();
        assert_eq!(e.code, ErrorCode::SettingsInvalid);
        assert!(e.message.contains("min_instances"));
        s.capacity.min_instances = None;
        s.capacity.spare_slots = Some(1);
        assert!(
            resolve_with(&s)
                .unwrap_err()
                .message
                .contains("spare_slots")
        );
    }

    #[test]
    fn reserved_variable_names_are_refused() {
        for name in [
            "OPENSEAT_URL",
            "OPENSEAT_ANYTHING",
            "CONNECT_SERVER",
            "PATH",
            "R_LIBS",
        ] {
            let mut s = SpaceSettings::default();
            s.launch.env.insert(name.into(), "x".into());
            assert_eq!(
                code(resolve_with(&s)),
                ErrorCode::SettingsReservedName,
                "{name}"
            );
        }
        assert!(check_env_name("SHINY_LOG_LEVEL").is_ok());
        assert!(check_env_name("openseat_lower").is_ok());
    }

    #[test]
    fn values_above_an_operator_limit_are_refused() {
        let cases: Vec<Change> = vec![
            Box::new(|s| s.capacity.max_instances = Some(21)),
            Box::new(|s| s.capacity.slots_per_instance = Some(201)),
            Box::new(|s| s.resources.cpu = Some(8.5)),
            Box::new(|s| s.resources.memory = Some(ByteSize::from_gib(17))),
            Box::new(|s| s.resources.pids = Some(513)),
        ];
        for (n, change) in cases.iter().enumerate() {
            let mut s = SpaceSettings::default();
            change(&mut s);
            assert_eq!(
                code(resolve_with(&s)),
                ErrorCode::PlanLimitExceeded,
                "case {n}"
            );
        }
        let mut at_limit = SpaceSettings::default();
        at_limit.capacity.max_instances = Some(20);
        at_limit.resources.memory = Some(ByteSize::from_gib(16));
        assert!(resolve_with(&at_limit).is_ok());
    }

    #[test]
    fn a_launch_override_can_be_forbidden() {
        let limits = OperatorLimits {
            allow_launch_override: false,
            ..OperatorLimits::default()
        };
        let mut s = SpaceSettings::default();
        s.launch.command = Some(vec!["python".into(), "other.py".into()]);
        let r = resolve(&s, &type_defaults(), &ServerDefaults::default(), &limits);
        assert_eq!(code(r), ErrorCode::PlanLimitExceeded);
        let r = resolve(
            &SpaceSettings::default(),
            &type_defaults(),
            &ServerDefaults::default(),
            &limits,
        );
        assert!(r.is_ok());
    }

    #[test]
    fn unknown_settings_are_refused() {
        let r: std::result::Result<SpaceSettings, _> =
            serde_json::from_str(r#"{"capacity": {"max_instance": 3}}"#);
        assert!(r.is_err());
    }

    #[test]
    fn stored_settings_of_the_most_variants_with_new_fields_are_read_and_kept() {
        let mut variants = serde_json::Map::new();
        for i in 0..MAX_VARIANTS {
            variants.insert(
                format!("v{i}"),
                serde_json::json!({"next_a": 1, "next_b": [2], "next_c": {"d": 3}}),
            );
        }
        let text = serde_json::json!({"variants": variants}).to_string();
        let read = SpaceSettings::from_stored(&text).unwrap();
        assert_eq!(read.variants.len(), MAX_VARIANTS as usize);
        let back: serde_json::Value = serde_json::from_str(&read.to_stored(Some(&text))).unwrap();
        for i in 0..MAX_VARIANTS {
            let v = &back["variants"][format!("v{i}")];
            assert_eq!(v["next_a"], 1);
            assert_eq!(v["next_c"]["d"], 3);
        }
    }

    #[test]
    fn a_variant_that_is_removed_does_not_come_back_for_its_new_fields() {
        let text = r#"{"variants":{"gone":{"next_a":1},"kept":{"next_b":2}}}"#;
        let mut read = SpaceSettings::from_stored(text).unwrap();
        let gone: crate::params::VariantName = crate::params::VariantName::parse("gone").unwrap();
        read.variants.remove(&gone);
        let back: serde_json::Value = serde_json::from_str(&read.to_stored(Some(text))).unwrap();
        assert!(back["variants"].get("gone").is_none(), "{back}");
        assert_eq!(back["variants"]["kept"]["next_b"], 2);
    }

    fn job(schedule: Option<&str>, timezone: Option<&str>, missed: Option<Missed>) -> JobSettings {
        JobSettings {
            schedule: schedule.map(str::to_owned),
            timezone: timezone.map(str::to_owned),
            missed,
            ..JobSettings::default()
        }
    }

    #[test]
    fn a_schedule_is_checked_when_it_is_set() {
        let limits = OperatorLimits::default();
        let check = |kind, job: &JobSettings| check_schedule(kind, job, &limits);
        check(SettingsFor::Job, &JobSettings::default()).unwrap();
        check(
            SettingsFor::Job,
            &job(
                Some("0 7 * * 1-5"),
                Some("Europe/Warsaw"),
                Some(Missed::RunOnce),
            ),
        )
        .unwrap();
        check(SettingsFor::Job, &job(Some("*/7 * * * *"), None, None)).unwrap();
        for (bad, code) in [
            (
                job(Some("0 7 * * * *"), None, None),
                ErrorCode::ScheduleInvalid,
            ),
            (
                job(Some("61 7 * * *"), None, None),
                ErrorCode::ScheduleInvalid,
            ),
            (
                job(Some("0 7 * * *"), Some("Nowhere/At_All"), None),
                ErrorCode::ScheduleInvalid,
            ),
            (
                job(Some("0 0 30 2 *"), None, None),
                ErrorCode::ScheduleInvalid,
            ),
            (job(None, Some("UTC"), None), ErrorCode::ScheduleInvalid),
            (
                job(None, None, Some(Missed::Skip)),
                ErrorCode::ScheduleInvalid,
            ),
            (
                job(Some("* * * * *"), None, None),
                ErrorCode::ScheduleTooFrequent,
            ),
        ] {
            assert_eq!(
                check(SettingsFor::Job, &bad).unwrap_err().code,
                code,
                "{bad:?}"
            );
        }
        assert_eq!(
            check(SettingsFor::Service, &job(Some("0 7 * * *"), None, None))
                .unwrap_err()
                .code,
            ErrorCode::ScheduleNotJob
        );
        // A lower limit refuses a schedule that is set anew.
        let low = OperatorLimits {
            schedule_firings_per_day: 10,
            ..OperatorLimits::default()
        };
        assert_eq!(
            check_schedule(SettingsFor::Job, &job(Some("0 * * * *"), None, None), &low,)
                .unwrap_err()
                .code,
            ErrorCode::ScheduleTooFrequent
        );
    }

    #[test]
    fn a_service_with_a_schedule_is_refused_as_not_a_job() {
        let space = SpaceSettings {
            job: job(Some("0 7 * * *"), None, None),
            ..SpaceSettings::default()
        };
        let defaults = SpaceSettings {
            capacity: CapacitySettings {
                slots_per_instance: Some(10),
                ..CapacitySettings::default()
            },
            ..SpaceSettings::default()
        };
        let e = resolve(
            &space,
            &defaults,
            &ServerDefaults::default(),
            &OperatorLimits::default(),
        )
        .unwrap_err();
        assert_eq!(e.code, ErrorCode::ScheduleNotJob);
        // A job's settings resolve with a schedule, and a schedule is never
        // a default of a content type.
        let typed = SpaceSettings {
            job: job(Some("0 7 * * *"), None, None),
            ..SpaceSettings::default()
        };
        let own = SpaceSettings::default().or(&typed);
        assert_eq!(own.job.schedule, None);
    }

    /// What the Hub stores, sends and compares by. These texts are in
    /// databases and in the answers of older servers.
    #[test]
    fn the_stored_and_sent_texts_of_a_schedule_are_what_they_were() {
        // Given: the schedule and the zone. Expected: the key, and the
        // JSON of the canonical settings.
        for (schedule, zone, key, json) in [
            (
                "0  7 * *\t1",
                Some("europe/warsaw"),
                "0 7 * * 1 Europe/Warsaw",
                r#"{"schedule":"0 7 * * 1","timezone":"Europe/Warsaw"}"#,
            ),
            (
                "  */5 9-17/2 1,15 JAN-mar Mon-SUN  ",
                None,
                "*/5 9-17/2 1,15 JAN-mar Mon-SUN UTC",
                r#"{"schedule":"*/5 9-17/2 1,15 JAN-mar Mon-SUN"}"#,
            ),
            // One that never fires has the form all the same.
            (
                "0 0  30 2 *",
                Some("UTC"),
                "0 0 30 2 * UTC",
                r#"{"schedule":"0 0 30 2 *","timezone":"UTC"}"#,
            ),
            // What does not parse stays as written: the fields, or the zone.
            (
                "0  7 * *",
                Some("europe/warsaw"),
                "0  7 * * Europe/Warsaw",
                r#"{"schedule":"0  7 * *","timezone":"europe/warsaw"}"#,
            ),
            (
                "0  7 * * 1",
                Some("Mars/Olympus"),
                "0 7 * * 1 Mars/Olympus",
                r#"{"schedule":"0  7 * * 1","timezone":"Mars/Olympus"}"#,
            ),
        ] {
            let given = job(Some(schedule), zone, None);
            assert_eq!(given.schedule_key().as_deref(), Some(key), "{schedule:?}");
            let canonical = given.with_canonical_schedule();
            assert_eq!(canonical.schedule_key().as_deref(), Some(key));
            assert_eq!(serde_json::to_string(&canonical).unwrap(), json);
            let read: JobSettings = serde_json::from_str(json).unwrap();
            assert_eq!(read, canonical, "{schedule:?}");
        }
        let missed = job(Some("0  7 * * 1"), None, Some(Missed::RunOnce));
        assert_eq!(
            serde_json::to_string(&missed).unwrap(),
            r#"{"schedule":"0  7 * * 1","missed":"run_once"}"#
        );
        assert_eq!(job(None, Some("UTC"), None).schedule_key(), None);
        assert_eq!(serde_json::to_string(&job(None, None, None)).unwrap(), "{}");
    }

    #[test]
    fn a_schedule_is_written_canonically() {
        let canonical =
            job(Some("0  7 * *\t1"), Some("europe/warsaw"), None).with_canonical_schedule();
        assert_eq!(canonical.schedule.as_deref(), Some("0 7 * * 1"));
        assert_eq!(canonical.timezone.as_deref(), Some("Europe/Warsaw"));
        let unset = job(Some("0 7 * * 1"), None, None).with_canonical_schedule();
        assert_eq!(unset.timezone, None);
        assert_eq!(
            job(Some("0 7 * * 1"), Some("europe/warsaw"), None).schedule_key(),
            job(
                Some("0 7 * * 1"),
                Some("Europe/Warsaw"),
                Some(Missed::RunOnce)
            )
            .schedule_key()
        );
    }

    fn decls() -> ParamDecls {
        let table: toml::Table = toml::from_str(
            r#"
region = { type = "string", default = "EMEA", choices = ["EMEA", "APAC"] }
year = { type = "integer", default = 2026 }
day = { type = "date", default = 2026-01-01 }
"#,
        )
        .unwrap();
        let table = table
            .into_iter()
            .map(|(name, value)| (name, value.try_into().unwrap()))
            .collect();
        ParamDecls::from_table(&table).unwrap()
    }

    fn variants(names: &[&str]) -> BTreeMap<VariantName, VariantSettings> {
        names
            .iter()
            .map(|name| {
                (
                    serde_json::from_value(serde_json::json!(name)).unwrap(),
                    VariantSettings::default(),
                )
            })
            .collect()
    }

    const DOCUMENT: VariantsAllowed = VariantsAllowed {
        publishes: true,
        takes_params: true,
    };

    fn check(
        variants: &BTreeMap<VariantName, VariantSettings>,
        before: &BTreeMap<VariantName, VariantSettings>,
        run_queue: u32,
    ) -> Result<()> {
        check_variants(
            variants,
            before,
            &decls(),
            DOCUMENT,
            run_queue,
            &OperatorLimits::default(),
        )
    }

    #[test]
    fn the_number_of_variants_is_bounded_by_the_queue_and_by_32() {
        assert_eq!(max_variants(0), 0);
        assert_eq!(max_variants(1), 0);
        assert_eq!(max_variants(3), 2);
        assert_eq!(max_variants(10), 9);
        assert_eq!(max_variants(40), 32);
        assert_eq!(max_variants(u32::MAX), 32);
        let none = BTreeMap::new();
        let names: Vec<String> = (0..33).map(|n| format!("v{n}")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        // A queue of 0 or 1 allows none; nothing to check without any.
        check(&none, &none, 0).unwrap();
        for queue in [0, 1] {
            let e = check(&variants(&names[..1]), &none, queue).unwrap_err();
            assert_eq!(e.code, ErrorCode::VariantsInvalid, "{queue}");
        }
        check(&variants(&names[..2]), &none, 3).unwrap();
        assert_eq!(
            check(&variants(&names[..3]), &none, 3).unwrap_err().code,
            ErrorCode::VariantsInvalid
        );
        check(&variants(&names[..9]), &none, 10).unwrap();
        assert!(check(&variants(&names[..10]), &none, 10).is_err());
        check(&variants(&names[..32]), &none, 40).unwrap();
        let e = check(&variants(&names[..33]), &none, 40).unwrap_err();
        assert_eq!(e.code, ErrorCode::VariantsInvalid);
        assert!(e.message.contains("at most 32"), "{e}");
    }

    #[test]
    fn a_space_over_a_lowered_limit_keeps_its_variants_but_adds_none() {
        let three = variants(&["a", "b", "c"]);
        // Allowed with the default queue.
        check(&three, &BTreeMap::new(), 10).unwrap();
        // The operator lowers `limits.run_queue` to 3: two are allowed.
        check(&three, &three, 3).unwrap();
        let four = variants(&["a", "b", "c", "d"]);
        assert_eq!(
            check(&four, &three, 3).unwrap_err().code,
            ErrorCode::VariantsInvalid
        );
        // One replaced by another is an addition.
        let other = variants(&["a", "b", "e"]);
        assert!(check(&other, &three, 3).is_err());
        // Fewer, within the old set, are kept.
        check(&variants(&["a", "b"]), &three, 3).unwrap();
    }

    /// Text for an integer, as `openseat run --param` gives it, is taken
    /// and written as an integer: what later readers, which read values
    /// by their structure, can read. Only the given names are written.
    #[test]
    fn a_variants_values_are_written_as_their_types() {
        let mut settings = SpaceSettings::default();
        settings.variants.insert(
            VariantName::parse("apac").unwrap(),
            serde_json::from_value::<VariantSettings>(
                serde_json::json!({ "params": { "year": "2027", "region": "APAC" } }),
            )
            .unwrap(),
        );
        let typed = with_typed_variants(settings.clone(), &decls()).unwrap();
        let apac = typed.variants.values().next().unwrap();
        assert_eq!(
            serde_json::to_value(&apac.params).unwrap(),
            serde_json::json!({ "year": 2027, "region": "APAC" })
        );
        assert!(decls().stored(&apac.given()).is_ok());
        assert!(
            decls()
                .stored(&settings.variants.values().next().unwrap().given())
                .is_err()
        );
        // What the check refuses, this refuses, naming the variant and
        // the parameter and never the value.
        settings.variants.values_mut().next().unwrap().params =
            [("year".to_owned(), serde_json::json!("20x7"))].into();
        let e = with_typed_variants(settings, &decls()).unwrap_err();
        assert_eq!(e.code, ErrorCode::VariantsInvalid);
        assert!(e.message.contains("[variants.apac]"), "{e}");
        assert!(e.message.contains("year"), "{e}");
        assert!(!e.message.contains("20x7"), "{e}");
    }

    #[test]
    fn a_variant_is_checked_against_the_parameters() {
        let none = BTreeMap::new();
        let with = |name: &str, params: serde_json::Value| {
            let mut map = BTreeMap::new();
            map.insert(
                serde_json::from_value::<VariantName>(serde_json::json!(name)).unwrap(),
                serde_json::from_value::<VariantSettings>(serde_json::json!({ "params": params }))
                    .unwrap(),
            );
            map
        };
        check(
            &with(
                "apac",
                serde_json::json!({ "region": "APAC", "day": "2026-11-28" }),
            ),
            &none,
            10,
        )
        .unwrap();
        for (name, params) in [
            ("apac", serde_json::json!({ "region": "MARS" })),
            ("apac", serde_json::json!({ "year": "abc" })),
            ("apac", serde_json::json!({ "area": "APAC" })),
            ("apac", serde_json::json!({ "day": "2026-02-30" })),
            ("Apac", serde_json::json!({})),
            ("a--b", serde_json::json!({})),
            ("apac-", serde_json::json!({})),
            ("1apac", serde_json::json!({})),
        ] {
            let e = check(&with(name, params.clone()), &none, 10).unwrap_err();
            assert_eq!(e.code, ErrorCode::VariantsInvalid, "{name} {params}");
            assert!(e.message.contains("[variants."), "{e}");
            assert!(!e.message.contains("MARS"), "{e}");
        }
        // The message names the parameter.
        let e = check(&with("apac", serde_json::json!({ "area": "x" })), &none, 10).unwrap_err();
        assert!(e.message.contains("area"), "{e}");
        // A script, a type without parameters, a document without any.
        let one = with("apac", serde_json::json!({}));
        for allowed in [
            VariantsAllowed {
                publishes: false,
                takes_params: true,
            },
            VariantsAllowed {
                publishes: true,
                takes_params: false,
            },
        ] {
            let e = check_variants(
                &one,
                &none,
                &decls(),
                allowed,
                10,
                &OperatorLimits::default(),
            )
            .unwrap_err();
            assert_eq!(e.code, ErrorCode::VariantsInvalid, "{allowed:?}");
        }
        let e = check_variants(
            &one,
            &none,
            &ParamDecls::default(),
            DOCUMENT,
            10,
            &OperatorLimits::default(),
        )
        .unwrap_err();
        assert_eq!(e.code, ErrorCode::VariantsInvalid);
    }

    #[test]
    fn a_variants_schedule_is_checked() {
        let none = BTreeMap::new();
        let with = |job: serde_json::Value| {
            let mut map = BTreeMap::new();
            map.insert(
                serde_json::from_value::<VariantName>(serde_json::json!("apac")).unwrap(),
                serde_json::from_value::<VariantSettings>(job).unwrap(),
            );
            map
        };
        check(
            &with(serde_json::json!({ "schedule": "0 6 * * 1", "timezone": "Asia/Singapore" })),
            &none,
            10,
        )
        .unwrap();
        let e = check(
            &with(serde_json::json!({ "schedule": "61 6 * * 1" })),
            &none,
            10,
        )
        .unwrap_err();
        assert_eq!(e.code, ErrorCode::VariantsInvalid);
        let e = check(&with(serde_json::json!({ "timezone": "UTC" })), &none, 10).unwrap_err();
        assert_eq!(e.code, ErrorCode::VariantsInvalid);
        assert!(e.message.contains("[variants.apac] timezone"), "{e}");
        let e = check(
            &with(serde_json::json!({ "schedule": "* * * * *" })),
            &none,
            10,
        )
        .unwrap_err();
        assert_eq!(e.code, ErrorCode::ScheduleTooFrequent);
    }

    #[test]
    fn a_spaces_schedules_share_one_daily_budget() {
        let limits = OperatorLimits {
            schedule_firings_per_day: 48,
            ..OperatorLimits::default()
        };
        // Every hour: 24 firings a day, each schedule alone within 48.
        let hourly = |name: &str| {
            (
                serde_json::from_value::<VariantName>(serde_json::json!(name)).unwrap(),
                serde_json::from_value::<VariantSettings>(
                    serde_json::json!({ "schedule": "0 * * * *" }),
                )
                .unwrap(),
            )
        };
        let mut s = SpaceSettings::default();
        s.job.schedule = Some("30 * * * *".into());
        check_schedule_budget(&s, &limits).unwrap();
        s.variants.extend([hourly("apac")]);
        check_schedule_budget(&s, &limits).unwrap();
        s.variants.extend([hourly("emea")]);
        let e = check_schedule_budget(&s, &limits).unwrap_err();
        assert_eq!(e.code, ErrorCode::ScheduleTooFrequent);
        assert!(e.message.contains("72 times a day"), "{e}");
        assert!(e.message.contains("at most 48"), "{e}");
        // Kept as they are, over the limit, they are not checked again;
        // a change that fires as often, or less, is taken; one that fires
        // more often is refused.
        check_schedule_budget_over(&s, &s.clone(), &limits).unwrap();
        let mut other = s.clone();
        other.job.schedule = Some("15 * * * *".into());
        check_schedule_budget_over(&other, &s, &limits).unwrap();
        // 72 to 49: still over 48, but lower.
        let mut lower = s.clone();
        lower.job.schedule = Some("0 7 * * *".into());
        assert_eq!(firings_per_day(&lower), 49);
        check_schedule_budget_over(&lower, &s, &limits).unwrap();
        // 72 to 73: higher.
        let mut higher = s.clone();
        higher.variants.extend([(
            serde_json::from_value::<VariantName>(serde_json::json!("amer")).unwrap(),
            serde_json::from_value::<VariantSettings>(
                serde_json::json!({ "schedule": "0 7 * * *" }),
            )
            .unwrap(),
        )]);
        assert_eq!(firings_per_day(&higher), 73);
        let e = check_schedule_budget_over(&higher, &s, &limits).unwrap_err();
        assert_eq!(e.code, ErrorCode::ScheduleTooFrequent);
        // 40 to 49: it was within the limit, and is over it now.
        let mut within = s.clone();
        within.variants.clear();
        within.job.schedule = Some("0,30 0-15 * * *".into());
        within.variants.extend([(
            serde_json::from_value::<VariantName>(serde_json::json!("apac")).unwrap(),
            serde_json::from_value::<VariantSettings>(
                serde_json::json!({ "schedule": "0 0-7 * * *" }),
            )
            .unwrap(),
        )]);
        assert_eq!(firings_per_day(&within), 40);
        let e = check_schedule_budget_over(&lower, &within, &limits).unwrap_err();
        assert_eq!(e.code, ErrorCode::ScheduleTooFrequent);
        // Without the default's schedule the two variants fit.
        s.job.schedule = None;
        check_schedule_budget(&s, &limits).unwrap();
        // A variant without a schedule counts nothing.
        s.variants.extend([(
            serde_json::from_value::<VariantName>(serde_json::json!("amer")).unwrap(),
            VariantSettings::default(),
        )]);
        check_schedule_budget(&s, &limits).unwrap();
    }

    #[test]
    fn a_variants_address_is_under_the_spaces() {
        for base in [
            "https://sales.apps.example.test/",
            "https://sales.apps.example.test",
        ] {
            assert_eq!(
                variant_url(base, "apac"),
                "https://sales.apps.example.test/.openseat/variants/apac/"
            );
            assert_eq!(variant_url(base, ""), "https://sales.apps.example.test/");
        }
        assert_eq!(
            variant_url("https://hub.example.test/s/sales/", "apac"),
            "https://hub.example.test/s/sales/.openseat/variants/apac/"
        );
    }

    #[test]
    fn settings_without_variants_serialise_as_before() {
        // The settings digest of stage 2b hashes this text (C28).
        let mut s = SpaceSettings::default();
        assert_eq!(
            serde_json::to_string(&s).unwrap(),
            r#"{"capacity":{},"session":{},"launch":{},"resources":{},"retention":{}}"#
        );
        s.job.retries = Some(2);
        assert_eq!(
            serde_json::to_string(&s).unwrap(),
            r#"{"capacity":{},"session":{},"launch":{},"resources":{},"retention":{},"job":{"retries":2}}"#
        );
        s.variants = variants(&["apac"]);
        let text = serde_json::to_string(&s).unwrap();
        assert!(text.ends_with(r#""variants":{"apac":{}}}"#), "{text}");
        assert_eq!(serde_json::from_str::<SpaceSettings>(&text).unwrap(), s);
        // Unknown keys of a variant are refused.
        assert!(
            serde_json::from_value::<VariantSettings>(serde_json::json!({ "param": {} })).is_err()
        );
    }
}

/// A change of a space's settings as **keys and their new values** (DB-28
/// (1)), not as the whole settings: what a writer that stores the change
/// later, after a rollout of minutes, lays on the settings as they then
/// stand, so that a key another person set meanwhile stays.
///
/// A key is a path of names (a variable of `launch.env` is one name, so a
/// name with a dot is whole). An entry with a value sets the key; one
/// without removes it, which returns it to its default. The value of a
/// variant's parameter is one key whatever its shape (null, `{}`, a
/// table), and a variant's table is a key of its own, so one with nothing
/// in it is kept and a variant that is gone is removed whole.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SettingsPatch {
    entries: Vec<(Vec<String>, Option<serde_json::Value>)>,
}

/// Whether `path` names the value of one parameter of a variant
/// (`variants.<name>.params.<parameter>`): a value of any shape, kept whole
/// as one key, so that a null, an empty table and a value that becomes a
/// table or a scalar are each a plain set of that key.
fn is_param_value(path: &[String]) -> bool {
    matches!(path, [first, _, third, _] if first == "variants" && third == "params")
}

/// Whether `path` names a variant's table itself (`variants.<name>`): kept
/// as a key of its own so that a table with nothing in it is still there,
/// and a variant that is gone is gone whole.
fn is_variant_table(path: &[String]) -> bool {
    matches!(path, [first, _] if first == "variants")
}

fn leaves_of(
    path: &mut Vec<String>,
    value: &serde_json::Value,
    out: &mut BTreeMap<Vec<String>, serde_json::Value>,
) {
    if is_param_value(path) {
        out.insert(path.clone(), value.clone());
        return;
    }
    match value {
        serde_json::Value::Object(map) => {
            if is_variant_table(path) {
                out.insert(path.clone(), serde_json::Value::Object(Default::default()));
            }
            for (key, inner) in map {
                path.push(key.clone());
                leaves_of(path, inner, out);
                path.pop();
            }
        }
        serde_json::Value::Null => {}
        other => {
            out.insert(path.clone(), other.clone());
        }
    }
}

fn leaves(settings: &SpaceSettings) -> BTreeMap<Vec<String>, serde_json::Value> {
    let mut out = BTreeMap::new();
    let value = serde_json::to_value(settings).unwrap_or_default();
    leaves_of(&mut Vec::new(), &value, &mut out);
    out
}

/// Sets (`Some`) or removes (`None`) the key at `path` in `node`; a removal
/// of a key whose parents are not there does nothing.
fn lay(node: &mut serde_json::Value, path: &[String], value: Option<&serde_json::Value>) {
    let serde_json::Value::Object(map) = node else {
        return;
    };
    match (path, value) {
        ([], _) => {}
        ([last], Some(value)) => {
            map.insert(last.clone(), value.clone());
        }
        ([last], None) => {
            map.remove(last);
        }
        ([first, rest @ ..], Some(_)) => {
            let inner = map
                .entry(first.clone())
                .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
            lay(inner, rest, value);
        }
        ([first, rest @ ..], None) => {
            if let Some(inner) = map.get_mut(first) {
                lay(inner, rest, value);
            }
        }
    }
}

impl SettingsPatch {
    /// The keys that differ between `old` and `new`, with their values in
    /// `new`.
    pub fn between(old: &SpaceSettings, new: &SpaceSettings) -> Self {
        let (before, after) = (leaves(old), leaves(new));
        let mut entries = Vec::new();
        for (key, value) in &after {
            if before.get(key) != Some(value) {
                entries.push((key.clone(), Some(value.clone())));
            }
        }
        for key in before.keys() {
            if !after.contains_key(key) {
                entries.push((key.clone(), None));
            }
        }
        Self { entries }
    }

    /// Whether the patch changes nothing.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The keys, for the names of what changes (never a value). Joined
    /// with "." for **display only**: a name that holds a dot (a variable
    /// of `launch.env`, a variant's parameter) makes two keys look alike,
    /// so never compare or look anything up by these strings.
    pub fn keys(&self) -> Vec<String> {
        self.entries.iter().map(|(key, _)| key.join(".")).collect()
    }

    /// `current` with the patch laid on it: each key is set or removed,
    /// and every other key is as `current` has it.
    pub fn apply(&self, current: &SpaceSettings) -> Result<SpaceSettings> {
        let broken = |_| {
            Error::new(
                ErrorCode::SettingsInvalid,
                "the settings could not be rewritten",
            )
        };
        let mut tree = serde_json::to_value(current).map_err(broken)?;
        for (path, value) in &self.entries {
            // A variant's table is made if it is not there; what another
            // writer put in it stays.
            if is_variant_table(path)
                && value.is_some()
                && tree
                    .get("variants")
                    .and_then(|variants| variants.get(&path[1]))
                    .is_some()
            {
                continue;
            }
            lay(&mut tree, path, value.as_ref());
        }
        serde_json::from_value(tree).map_err(broken)
    }
}

#[cfg(test)]
mod patch_tests {
    use super::*;

    fn with(f: impl FnOnce(&mut SpaceSettings)) -> SpaceSettings {
        let mut s = SpaceSettings::default();
        f(&mut s);
        s
    }

    #[test]
    fn a_patch_lays_its_keys_on_what_is_there_and_leaves_the_rest() {
        let old = SpaceSettings::default();
        let new = with(|s| {
            s.capacity.max_instances = Some(3);
            s.launch.env.insert("A.B".into(), "x".into());
        });
        let patch = SettingsPatch::between(&old, &new);
        assert_eq!(patch.keys().len(), 2);
        // Another person changed the launch command meanwhile.
        let other = with(|s| s.launch.command = Some(vec!["serve".into()]));
        let laid = patch.apply(&other).unwrap();
        assert_eq!(laid.capacity.max_instances, Some(3));
        assert_eq!(laid.launch.command, Some(vec!["serve".to_owned()]));
        assert_eq!(laid.launch.env.get("A.B").map(String::as_str), Some("x"));
        // The reverse removes a key and keeps the others.
        let back = SettingsPatch::between(&new, &old).apply(&laid).unwrap();
        assert_eq!(back.capacity.max_instances, None);
        assert!(back.launch.env.is_empty());
        assert_eq!(back.launch.command, Some(vec!["serve".to_owned()]));
        assert!(SettingsPatch::between(&new, &new).is_empty());
    }

    fn parsed(value: serde_json::Value) -> SpaceSettings {
        serde_json::from_value(value).expect("settings")
    }

    #[test]
    fn laying_the_patch_between_two_settings_on_the_first_gives_the_second() {
        use serde_json::json;
        let table = [
            json!({}),
            json!({ "capacity": { "max_instances": 3 } }),
            json!({ "capacity": { "min_instances": 1, "max_instances": 4 } }),
            json!({ "launch": { "command": ["serve", "--x"], "env": { "A.B": "1", "C": "2" } } }),
            json!({ "launch": { "env": { "A": "1.B" } } }),
            json!({ "variants": { "x": {} } }),
            json!({ "variants": { "x": { "params": { "p": null } } } }),
            json!({ "variants": { "x": { "params": { "p": {} } } } }),
            json!({ "variants": { "x": { "params": { "p": 5 } } } }),
            json!({ "variants": { "x": { "params": { "p": "text" } } } }),
            json!({ "variants": { "x": { "params": { "p": [1, { "a": null }] } } } }),
            json!({ "variants": { "x": { "params": { "p": { "a": 1, "b": { "c": null } } } } } }),
            json!({ "variants": { "x": { "params": { "p": { "a": 2 } } } } }),
            json!({ "variants": { "x": { "params": { "p": 1, "q": {} } }, "y": {} } }),
            json!({ "variants": { "y": {} } }),
            json!({ "variants": { "x": { "params": { "p": 1 } }, "y": { "params": { "z": null } } } }),
            json!({
                "capacity": { "max_instances": 2 },
                "variants": { "x": { "params": { "p": { "a": 1 } } } }
            }),
        ];
        for old in &table {
            for new in &table {
                let (old, new) = (parsed(old.clone()), parsed(new.clone()));
                let patch = SettingsPatch::between(&old, &new);
                assert_eq!(patch.apply(&old).unwrap(), new, "{old:?} -> {new:?}");
                assert_eq!(patch.is_empty(), old == new, "{old:?} -> {new:?}");
            }
        }
    }

    #[test]
    fn a_patch_of_a_variants_parameter_keeps_what_another_person_put_beside_it() {
        use serde_json::json;
        let old = parsed(json!({ "variants": { "x": { "params": { "p": 1 } } } }));
        let new = parsed(json!({ "variants": { "x": { "params": { "p": { "a": 1 } } } } }));
        // Someone else added a parameter and a variant meanwhile.
        let other = parsed(json!({ "variants": {
            "x": { "params": { "p": 1, "q": 2 } },
            "z": {}
        } }));
        let laid = SettingsPatch::between(&old, &new).apply(&other).unwrap();
        assert_eq!(
            laid,
            parsed(json!({ "variants": {
                "x": { "params": { "p": { "a": 1 }, "q": 2 } },
                "z": {}
            } }))
        );
        // An empty table that is asked for is made, and one that is there
        // keeps what it holds.
        let empty = parsed(json!({ "variants": { "x": {} } }));
        let none = SpaceSettings::default();
        assert_eq!(
            SettingsPatch::between(&none, &empty).apply(&other).unwrap(),
            other
        );
    }
}
