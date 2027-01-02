//! The systemd backend: each instance is a transient service unit started
//! by the root helper. This module is the Hub's side of it.
//!
//! Run against systemd 255 and the real helper by the host tests
//! (`tests/systemd_conformance.rs`, `tests/g3_isolation.rs`; see
//! `scripts/host-tests.sh`). The tests in this file use a stand-in helper
//! socket and need no host.
//!
//! This backend declares every protection pending until `establish` has
//! asked the helper to attempt the forbidden actions in probe units. What
//! the probe did not see refused is never declared present; only an
//! attempt that succeeded, or could not be judged, makes it missing.

pub mod helper_client;
pub mod protocol;
pub mod runtime_dir;
#[cfg(test)]
mod target_reuse;
pub mod volumes;

use crate::backend::{
    Backend, BoxStream, Capabilities, Capacity, Check, EnvKind, EnvironmentRef, EnvironmentSpec,
    Established, ExitReason, FileWork, HubSocketPlace, InstanceRef, ListedInstance, ListenMode,
    Location, LogSink, MadeVolume, Output, ProbeResult, Protection, ProtectionReport, RunRef,
    Status, Storage, VolumeSupport, VolumeUse, io_error, unknown_instance,
};
use crate::connect;
use crate::env::{
    BuildJob, BuildOutcome, BuildRunner, BuildSettings, CachePlaces, EnvBuilder, JobTarget,
    StillCurrent,
};
use crate::logs::{self, LogStream};
use crate::probe;
use crate::runs;
use helper_client::{HelperClient, HelperError};
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::id::{InstanceId, SpaceId, VolumeId};
use openseat_types::paths::{Layout, SOCKET_NAME};
use openseat_types::plan::EnvironmentPlan;
use openseat_types::spec::{InstanceSpec, RunFinished, RunSpec, RunStatus};
use protocol::{
    ENV_FILE_NAME, HelperErrorCode, Operation, ProbeCheck, ProbeOutcome, ProbeScope, Procedure,
    UnitInfo, UnitState,
};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

/// How the standing warning starts while this host has not been seen to
/// provide every protection.
pub const NOT_FIT_HERE: &str = "NOT FIT FOR UNTRUSTED CODE ON THIS HOST";

/// What was verified nowhere, however a host's probe ends. Said wherever
/// the backend's state is shown.
pub const UNVERIFIED: &str = "The systemd backend was verified on Ubuntu 24.04 with systemd \
     255 only. Not verified anywhere: hosts with AppArmor profiles for instances, a host \
     with public IPv6 (the IPv6 of instances was tested on a test network only), other \
     distributions, a reading of \
     the helper and the build proxy by a second person, and a 24-hour run.";

/// The sources of `passwd` and `group` the helper's `getent` sees: files,
/// systemd's records, and modules that ask a local daemon over a Unix
/// socket (sssd) or read a local file.
const SEEN_SOURCES: [&str; 8] = [
    "files",
    "systemd",
    "sss",
    "compat",
    "db",
    "altfiles",
    "mymachines",
    "myhostname",
];

/// The sources that `/etc/nsswitch.conf`
/// names for `passwd` or `group` and that the helper may not see. The
/// helper asks the name service, through `getent`, whether an id it is
/// about to give a space has an account it did not make (C121(4)); its unit
/// can reach no other host (`IPAddressDeny=any`), so a module that asks a
/// directory over the network itself (`ldap`, `nis`, ...)
/// answers "not found" there, and an account it holds is not seen.
pub fn name_service_warning(nsswitch_conf: &str) -> Option<String> {
    let mut unseen = Vec::new();
    for line in nsswitch_conf.lines() {
        let line = line.split('#').next().unwrap_or("");
        let Some((database, sources)) = line.split_once(':') else {
            continue;
        };
        let database = database.trim();
        if database != "passwd" && database != "group" {
            continue;
        }
        for source in sources.split_whitespace() {
            // `[NOTFOUND=return]` and the like are actions, not sources.
            if source.starts_with('[') || SEEN_SOURCES.contains(&source) {
                continue;
            }
            unseen.push(format!("`{source}` for `{database}`"));
        }
    }
    if unseen.is_empty() {
        return None;
    }
    Some(format!(
        "/etc/nsswitch.conf names {}: the helper's unit cannot reach another host, so the \
         helper does not see accounts that such a source holds, and may give a space the id \
         of one of them. Serve those accounts through a local daemon (sssd), or choose an \
         `isolation.uid_range` that none of them uses (see docs/platforms.md)",
        unseen.join(", ")
    ))
}

/// The standing warning, from what the probe established on this host.
/// `None` when every protection was established by test here: then the
/// backend is not called unfit, and only `UNVERIFIED` is said.
pub fn standing_warning(protections: &[ProtectionReport]) -> Option<String> {
    let open: Vec<&str> = protections
        .iter()
        .filter(|r| !r.instances.is_present() || !r.builds.is_present())
        .map(|r| r.protection.as_str())
        .collect();
    if open.is_empty() && protections.len() == Protection::ALL.len() {
        return None;
    }
    Some(format!(
        "{NOT_FIT_HERE}: the helper's probe has not established {} here. `openseat-hub check` \
         attempts each forbidden action and says which succeeded and why.",
        open.join(", ")
    ))
}

/// Which owners of a space's data directory are taken as the space's
/// user, whom an instance's socket must belong to (C74).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OwnerPolicy {
    /// Never root, never the Hub's own user, and the group must be the
    /// user's own, as the helper makes every space's user. Every
    /// construction outside this module's tests.
    Strict,
    /// Any owner: for the tests on a fake directory, which run as one
    /// user that is both the Hub's and the space's.
    #[cfg_attr(not(test), allow(dead_code))]
    AnyOwner,
}

/// Why the owner of a space's data directory is not taken as the space's
/// user, or `None` when it is.
fn refuse_space_owner(uid: u32, gid: u32, hub: u32, policy: OwnerPolicy) -> Option<String> {
    if policy == OwnerPolicy::AnyOwner {
        return None;
    }
    if uid == 0 {
        Some("belongs to root".to_owned())
    } else if uid == hub {
        Some(format!("belongs to the Hub's own user (uid {uid})"))
    } else if gid != uid {
        Some(format!(
            "has group {gid}, not the group {uid} of its owner, as the helper makes it"
        ))
    } else {
        None
    }
}

/// The backend over the helper.
#[derive(Debug)]
pub struct SystemdBackend {
    layout: Layout,
    client: Arc<HelperClient>,
    builder: EnvBuilder,
    protections: RwLock<Vec<ProtectionReport>>,
    owner_policy: OwnerPolicy,
    /// The uid each instance's socket must belong to, from its first
    /// lookup until `stop`, or until its runtime directory is found gone.
    /// An instance never changes its space, and a space's user does not
    /// change while it has an instance (the helper removes a space only
    /// without instances).
    socket_owners: std::sync::Mutex<std::collections::HashMap<InstanceId, u32>>,
    /// The attempts of the last probe that answered.
    attempts: RwLock<Option<Vec<ProbeCheck>>>,
    /// What the helper cannot see of the host's name service, read from
    /// `/etc/nsswitch.conf` once (C121(4)).
    name_service: Option<String>,
    /// Whether the helper has answered that it can arm a deadline (C141(1)).
    /// A helper of the release before does not know the request, and a
    /// run on it has no moving deadline: until the helper has answered,
    /// the backend does not say that it stops a run at one.
    can_arm: std::sync::atomic::AtomicBool,
    /// What the kind knows of its volumes beside the helper's answers.
    volumes: volumes::Volumes,
    /// See [`Self::with_still_current`].
    still_current: Option<Asked>,
}

/// A [`StillCurrent`] that can be printed.
#[derive(Clone)]
struct Asked(StillCurrent);

impl std::fmt::Debug for Asked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StillCurrent")
    }
}

impl SystemdBackend {
    pub fn new(layout: Layout, client: HelperClient, builds: BuildSettings) -> Self {
        let slots = crate::env::BuildSlots::for_settings(&builds);
        Self::with_slots(layout, client, builds, slots)
    }

    /// Has builds keep their `target` directories, each only when
    /// `still_current` says that no clearing came meanwhile.
    #[must_use]
    pub fn with_still_current(mut self, still_current: StillCurrent) -> Self {
        self.still_current = Some(Asked(still_current));
        self
    }

    /// As `new`, with builds that take their turn from `slots`, shared with
    /// the Hub's other backends.
    pub fn with_slots(
        layout: Layout,
        client: HelperClient,
        mut builds: BuildSettings,
        slots: crate::env::BuildSlots,
    ) -> Self {
        builds.backend = "systemd".to_owned();
        let not_checked = Established::pending(
            "not established yet; `openseat-hub check` tests each protection through the helper",
        );
        Self {
            builder: EnvBuilder::with_slots(
                layout.clone(),
                builds,
                crate::env::Platform::detect(),
                slots,
            )
            .with_secrets_kept(true),
            layout,
            client: Arc::new(client),
            protections: RwLock::new(Capabilities::uniform("systemd", &not_checked).protections),
            owner_policy: OwnerPolicy::Strict,
            socket_owners: std::sync::Mutex::default(),
            attempts: RwLock::new(None),
            name_service: std::fs::read_to_string("/etc/nsswitch.conf")
                .ok()
                .and_then(|text| name_service_warning(&text)),
            can_arm: std::sync::atomic::AtomicBool::new(false),
            volumes: volumes::Volumes::default(),
            still_current: None,
        }
    }

    /// Asks the helper whether it can arm a deadline, and keeps the
    /// answer: the backend says that it stops a run at a deadline only
    /// after the helper has answered that it can (C141(1)). A helper that
    /// did not answer leaves the answer as it was.
    pub async fn learn_deadline(&self) {
        match self.client.can_set_deadline().await {
            Ok(can) => {
                self.can_arm.store(can, std::sync::atomic::Ordering::SeqCst);
                if !can {
                    tracing::warn!(
                        "the helper is of an earlier release and cannot arm a deadline: runs on \
                         this node have no moving deadline and are not tried again by themselves \
                         when the node is gone"
                    );
                }
            }
            Err(error) => {
                tracing::warn!("the helper was not asked about its deadlines: {error}");
            }
        }
    }

    /// Records what a probe established. Until this is called, every
    /// protection is declared pending.
    pub fn set_protections(&self, protections: Vec<ProtectionReport>) {
        *self.protections.write().unwrap_or_else(|e| e.into_inner()) = protections;
    }

    /// Has the helper attempt every forbidden action in probe units,
    /// records which protections held, and returns the single checks.
    /// When the helper cannot be asked, every protection is recorded as
    /// pending with the reason: nothing was seen.
    pub async fn establish(&self) -> Result<Vec<ProbeCheck>> {
        match self.client.probe().await {
            Ok(checks) => {
                self.set_protections(protections_from(&checks));
                *self.attempts.write().unwrap_or_else(|e| e.into_inner()) = Some(checks.clone());
                Ok(checks)
            }
            Err(e) => {
                *self.attempts.write().unwrap_or_else(|e| e.into_inner()) = None;
                let reason = Established::pending(format!("the host could not be probed: {e}"));
                self.set_protections(Capabilities::uniform("systemd", &reason).protections);
                Err(e.into())
            }
        }
    }

    pub fn env_builder(&self) -> &EnvBuilder {
        &self.builder
    }

    /// Chooses package versions for a package file in a resolution unit
    /// of the helper (protocol version 3, stage 3b). An operation keeps
    /// the protocol version that added it (C99).
    pub async fn resolve(
        &self,
        request: &crate::env::ResolveRequest,
        log: LogSink,
    ) -> Result<crate::env::Resolved> {
        self.builder
            .resolve(request, log, &self.build_runner())
            .await
    }

    /// Removes what a resolution of this id left, after a restart or a
    /// resolution that was given up: its unit is stopped, the helper
    /// removes the directories that are still the unit's, and the Hub
    /// those it owns already (an output directory handed over by
    /// `finish_build`, scratch directories made before `prepare_build`).
    /// Succeeds when there is nothing.
    pub async fn discard_resolution(&self, id: openseat_types::id::BuildId) -> Result<()> {
        let removed = discard_build(&self.client, id, crate::env::resolve_key(id)).await;
        let owned = self.builder.discard_resolution(id).await;
        removed.and(owned)
    }

    fn status_of(&self, instance: &InstanceId, info: &UnitInfo) -> Status {
        match info.state {
            UnitState::Activating => Status::Starting,
            UnitState::Active if self.has_socket(instance) => Status::Running,
            UnitState::Active => Status::Starting,
            UnitState::Exited | UnitState::Failed => {
                self.forget_socket_owner(instance);
                Status::Exited {
                    code: info.exit_code,
                    reason: if info.oom_killed {
                        ExitReason::OomKilled
                    } else if let Some(signal) = info.signal {
                        ExitReason::Signalled(signal)
                    } else {
                        ExitReason::Exited
                    },
                }
            }
        }
    }
}

/// What a set of probe checks establishes for one protection in one
/// scope. Only attempts that were made and refused count:
///
/// *   no check at all, or none refused: missing;
/// *   every check refused: present;
/// *   some refused and some not: partial, which does not meet a
///     requirement. The limit names each attempt that was not refused.
///
/// An attempt that was not made is never counted as refused: it leaves
/// the protection unestablished like one that succeeded, and is named as
/// what it is. `undecided` tells the two apart.
fn established(protection: Protection, scope: ProbeScope, checks: &[ProbeCheck]) -> Established {
    let mine: Vec<&ProbeCheck> = checks
        .iter()
        .filter(|c| c.protection.as_str() == protection.as_str() && c.scope == scope)
        .collect();
    if mine.is_empty() {
        return Established::missing("the helper made no attempt that tests it");
    }
    // Attempts with the same outcome and reason are named together, so
    // that a long reason many share (a network namespace that could not
    // be made) is given once.
    let mut groups: Vec<(ProbeOutcome, &str, Vec<&str>)> = Vec::new();
    for c in mine.iter().filter(|c| c.outcome != ProbeOutcome::Refused) {
        match groups
            .iter_mut()
            .find(|(outcome, detail, _)| *outcome == c.outcome && *detail == c.detail)
        {
            Some((_, _, names)) => names.push(&c.name),
            None => groups.push((c.outcome, &c.detail, vec![&c.name])),
        }
    }
    let open: Vec<String> = groups
        .iter()
        .map(|(outcome, detail, names)| {
            let (one, many) = match outcome {
                ProbeOutcome::Allowed => ("succeeded", "succeeded"),
                ProbeOutcome::NotAttempted => ("was not attempted", "were not attempted"),
                _ => ("could not be judged", "could not be judged"),
            };
            let named: Vec<String> = names.iter().map(|name| format!("`{name}`")).collect();
            let how = if names.len() == 1 { one } else { many };
            format!("{} {how}: {detail}", named.join(", "))
        })
        .collect();
    let open_count: usize = groups.iter().map(|(_, _, names)| names.len()).sum();
    if open.is_empty() {
        return if protection == Protection::SurvivesHubRestart {
            // Not attempted by ending the Hub; it follows from where
            // systemd keeps the unit.
            Established::Derived {
                from: mine[0].detail.clone(),
            }
        } else {
            Established::Tested
        };
    }
    let text = open.join("; ");
    if open_count == mine.len() {
        Established::Missing { reason: text }
    } else {
        Established::Partial { limit: text }
    }
}

/// Why the runs' column of this kind is the instances' (C139(2)).
pub const RUNS_AS_INSTANCES: &str = "a run's unit is made by the helper from an instance's \
    properties, with its working copy and output as the space's own directories";

/// The six protections as a probe established them. A protection the
/// probe left undecided (see [`undecided`]) is pending where it is not
/// present: no attempt of it succeeded.
pub fn protections_from(checks: &[ProbeCheck]) -> Vec<ProtectionReport> {
    let undecided = undecided(checks);
    let pending = |state: Established| match state {
        Established::Missing { reason } => Established::Pending { reason },
        Established::Partial { limit } => Established::Pending { reason: limit },
        other => other,
    };
    Protection::ALL
        .into_iter()
        .map(|protection| {
            let instances = established(protection, ProbeScope::Instances, checks);
            let builds = established(protection, ProbeScope::Builds, checks);
            let (instances, builds) = if undecided.contains(&protection) {
                (pending(instances), pending(builds))
            } else {
                (instances, builds)
            };
            // A run's unit is made by the helper as an instance's is, from
            // the same properties (C139(2)): the instances' attempts hold
            // for it, reused by name.
            let runs = instances.reused_for_runs(RUNS_AS_INSTANCES);
            ProtectionReport {
                protection,
                instances,
                builds,
                runs,
            }
        })
        .collect()
}

/// The protections a probe left undecided: not established, and only
/// because attempts were not made. No forbidden action of theirs
/// succeeded and none went unjudged, so nothing speaks against them; a
/// later probe may establish them. A protection one of whose attempts
/// succeeded is not undecided: it is missing.
pub fn undecided(checks: &[ProbeCheck]) -> Vec<Protection> {
    Protection::ALL
        .into_iter()
        .filter(|protection| {
            let mine: Vec<&ProbeCheck> = checks
                .iter()
                .filter(|c| c.protection.as_str() == protection.as_str())
                .collect();
            // A sandbox no attempt tests at all is not a matter of time.
            let both_tested = [ProbeScope::Instances, ProbeScope::Builds]
                .into_iter()
                .all(|scope| mine.iter().any(|c| c.scope == scope));
            let mut open = mine.iter().filter(|c| c.outcome != ProbeOutcome::Refused);
            both_tested
                && open.clone().next().is_some()
                && open.all(|c| c.outcome == ProbeOutcome::NotAttempted)
        })
        .collect()
}

impl Backend for SystemdBackend {
    fn capabilities(&self) -> Capabilities {
        let mut caps = Capabilities::uniform("systemd", &Established::Tested);
        caps.protections = self
            .protections
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        caps.warning = standing_warning(&caps.protections);
        // Said wherever the note is: at start, by `check` and in the
        // status of the backends.
        caps.note = Some(match &self.name_service {
            Some(unseen) => format!("{UNVERIFIED} {unseen}"),
            None => UNVERIFIED.to_owned(),
        });
        caps.location = Location::Node;
        caps.moving_deadline = self.can_arm.load(std::sync::atomic::Ordering::SeqCst);
        caps.listen_modes = vec![ListenMode::Unix];
        caps.storage = Storage::Path;
        caps.output = Output::File;
        caps.file_work = FileWork::Backend;
        caps.capacity = Capacity::Host;
        caps.testing_only = false;
        caps
    }

    /// The helper's probe. A probe that could not be run leaves every
    /// protection pending, and is the error.
    async fn establish(&self) -> Result<Capabilities> {
        // Whether the helper can arm a deadline is asked after the probe,
        // and whatever the probe finds: the two are separate answers, and
        // the probe is the first thing the helper is asked.
        let probed = SystemdBackend::establish(self).await;
        self.learn_deadline().await;
        probed?;
        Ok(Backend::capabilities(self))
    }

    /// Nothing of its own: the helper cleans up after its units.
    async fn housekeeping(&self) -> Result<()> {
        Ok(())
    }

    /// No images.
    async fn images(&self) -> Result<Vec<crate::backend::FoundImage>> {
        Ok(Vec::new())
    }

    /// No notes of its own: the helper keeps its records.
    async fn unreadable_notes(&self) -> Vec<String> {
        Vec::new()
    }

    /// The helper probes at every establishment: no record is taken.
    async fn establish_needed(&self, _last: Option<crate::LastEstablished>) -> bool {
        true
    }

    fn attempts(&self) -> Option<Vec<ProbeCheck>> {
        self.attempts
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn kind_version(&self) -> String {
        format!("helper protocol {}", protocol::PROTOCOL_VERSION)
    }

    async fn prepare(&self, spec: EnvironmentSpec, log: LogSink) -> Result<EnvironmentRef> {
        self.builder.prepare(spec, log, &self.build_runner()).await
    }

    async fn start(&self, spec: InstanceSpec) -> Result<InstanceRef> {
        let instance = InstanceRef::new(spec.instance_id.clone());
        if spec.command.is_empty() {
            return Err(Error::new(
                ErrorCode::InstanceExitedAtStart,
                "the launch command is empty; the content type or the space's `[launch]` \
                 must give one",
            ));
        }
        // A program that needs no interpreter is a request of version 7.
        if spec.interpreter_path.as_os_str().is_empty() {
            require_rust_helper(&self.client).await?;
        }
        let ids: Vec<_> = spec.volumes.iter().map(|m| m.volume_id).collect();
        let with_volumes = !ids.is_empty();
        if with_volumes {
            let able = self.require_volumes().await;
            able.map_err(crate::error::mark_not_started)?;
        }
        // The unit runs as the owner of the space's data directory, which
        // only the helper can make. Asking again for one that exists
        // changes nothing.
        Backend::prepare_space(self, spec.space_id).await?;
        // The secrets go into a file of the Hub, never into the request for
        // a unit, whose properties any local process can read.
        let run_dir = runtime_dir::create(&self.layout, &spec.metadata, &spec.env)
            .map_err(|e| io_error("cannot create the instance's runtime directory", &e))?;
        let hub_socket_dir = self.existing_hub_socket_dir(&spec.instance_id);
        let operation = Operation::StartInstance {
            hub_socket_dir,
            instance_id: spec.instance_id.clone(),
            space_id: spec.space_id,
            bundle_path: spec.bundle_path,
            env_path: spec.env_path,
            // An empty one is none: a program that needs no interpreter.
            interpreter_path: (!spec.interpreter_path.as_os_str().is_empty())
                .then_some(spec.interpreter_path),
            command: spec.command,
            workdir: spec.workdir,
            limits: spec.limits,
            network: spec.network,
            env_file: run_dir.join(ENV_FILE_NAME),
            volumes: spec.volumes,
        };
        if let Err(e) = self.start_unit(operation, with_volumes).await {
            let tidy = runtime_dir::remove(&self.layout, &instance.instance_id).is_ok();
            return Err(match with_volumes {
                true => volumes::start_error(e, tidy, &ids),
                false => e.into(),
            });
        }
        Ok(instance)
    }

    async fn stop(&self, instance: &InstanceRef, grace: Duration) -> Result<()> {
        let unit = self.client.prefix().instance_unit(&instance.instance_id);
        match self.client.stop(&unit, grace).await {
            Ok(()) => {}
            Err(e) if e.is_not_found() => {}
            Err(e) => return Err(e.into()),
        }
        self.forget_socket_owner(&instance.instance_id);
        runtime_dir::remove(&self.layout, &instance.instance_id)
            .map_err(|e| io_error("cannot remove the instance's runtime directory", &e))?;
        Backend::remove_hub_socket_dir(self, &instance.instance_id).await
    }

    async fn list(&self) -> Result<Vec<ListedInstance>> {
        let units = self.client.list().await.map_err(Error::from)?;
        let mut listed = Vec::new();
        for info in &units {
            // Build units and anything else are not instances.
            let Some(id) = self.client.prefix().instance_of_unit(&info.unit) else {
                continue;
            };
            listed.push(ListedInstance {
                metadata: runtime_dir::read_metadata(&self.layout, &id),
                status: self.status_of(&id, info),
                instance: InstanceRef::new(id),
            });
        }
        // A runtime directory without a unit is removed: its instance is
        // gone, for example since a reboot.
        let dirs = runtime_dir::list(&self.layout)
            .map_err(|e| io_error("cannot read the runtime directory", &e))?;
        for id in dirs {
            if !listed.iter().any(|l| l.instance.instance_id == id) {
                // As a stop, so that the helper is asked first: the
                // instance may have left files of its own user there,
                // which the Hub cannot remove, and the helper removes
                // them also when the unit is gone.
                let _ = self.stop(&InstanceRef::new(id), Duration::ZERO).await;
            }
        }
        listed.sort_by(|a, b| a.instance.instance_id.cmp(&b.instance.instance_id));
        Ok(listed)
    }

    async fn status(&self, instance: &InstanceRef) -> Result<Status> {
        let unit = self.client.prefix().instance_unit(&instance.instance_id);
        match self.client.unit_status(&unit).await {
            Ok(info) => Ok(self.status_of(&instance.instance_id, &info)),
            Err(e) if e.is_not_found() => {
                if self.layout.instance_run_dir(&instance.instance_id).exists() {
                    // Started by this Hub and no longer known to systemd.
                    Ok(Status::Exited {
                        code: None,
                        reason: ExitReason::Lost,
                    })
                } else {
                    Err(unknown_instance(instance))
                }
            }
            Err(e) => Err(e.into()),
        }
    }

    async fn probe(&self, instance: &InstanceRef, check: &Check) -> ProbeResult {
        let owner = match self.socket_owner(&instance.instance_id) {
            Ok(owner) => owner,
            Err(e) => {
                return ProbeResult::Failed(format!("cannot connect to the instance: {e}"));
            }
        };
        let dir = self.layout.instance_run_dir(&instance.instance_id);
        probe::probe_socket(&dir, SOCKET_NAME, owner, check).await
    }

    async fn connect(&self, instance: &InstanceRef) -> Result<BoxStream> {
        let dir = self.layout.instance_run_dir(&instance.instance_id);
        if !dir.exists() {
            self.forget_socket_owner(&instance.instance_id);
            return Err(unknown_instance(instance));
        }
        let owner = self.socket_owner(&instance.instance_id).map_err(|e| {
            Error::new(
                ErrorCode::InstanceLost,
                format!("cannot connect to instance `{instance}`: {e}"),
            )
        })?;
        connect::connect(&dir, SOCKET_NAME, owner)
            .await
            .map_err(|e| {
                Error::new(
                    ErrorCode::InstanceLost,
                    format!("cannot connect to instance `{instance}`: {e}"),
                )
            })
            .map(crate::backend::boxed)
    }

    async fn logs(
        &self,
        instance: &InstanceRef,
        from_offset: u64,
        follow: bool,
    ) -> Result<LogStream> {
        let path = logs::instance_log(&self.layout, &instance.instance_id);
        if !path.exists() && !self.layout.instance_run_dir(&instance.instance_id).exists() {
            return Err(unknown_instance(instance));
        }
        Ok(logs::read(path, from_offset, follow))
    }

    async fn prepare_space(&self, space: SpaceId) -> Result<PathBuf> {
        let path = self
            .client
            .path(Operation::PrepareSpace { space_id: space })
            .await
            .map_err(Error::from)?;
        // The helper is trusted; a wrong answer is still better caught here
        // than in an instance that writes to the wrong place.
        if path != self.layout.space_data(space) {
            return Err(Error::new(
                ErrorCode::InstanceLost,
                format!(
                    "openseat-helper prepared `{}`, not the space's data directory; the Hub \
                     and the helper disagree about the data directory",
                    path.display()
                ),
            ));
        }
        Ok(path)
    }

    async fn remove_space(&self, space: SpaceId) -> Result<()> {
        match self.client.remove_space(space).await {
            Err(e) if !e.is_not_found() => Err(e.into()),
            _ => Ok(()),
        }
    }

    /// Through the helper (protocol 4, C78): whether `spaces/<id>/data`
    /// has no entry. Refused while a unit of the space runs.
    async fn space_data_empty(&self, space: SpaceId) -> Result<bool> {
        self.client
            .space_data_empty(space)
            .await
            .map_err(|e| move_error("space_data_empty", e))
    }

    /// Through the helper: the space's data becomes the neutral form
    /// `moving/<id>`, the Hub's user's.
    async fn hand_over_space(&self, space: SpaceId) -> Result<()> {
        let path = self
            .client
            .move_space(Operation::HandOverSpace { space_id: space })
            .await
            .map_err(|e| move_error("hand_over_space", e))?;
        self.expect_path("hand_over_space", &path, &self.layout.moving(space))
    }

    /// Through the helper: the neutral form becomes the space's data
    /// directory, the space's user's.
    async fn take_space(&self, space: SpaceId) -> Result<PathBuf> {
        let path = self
            .client
            .move_space(Operation::TakeSpace { space_id: space })
            .await
            .map_err(|e| move_error("take_space", e))?;
        let data = self.layout.space_data(space);
        self.expect_path("take_space", &path, &data)?;
        Ok(data)
    }

    /// Not counted: the space's data is the space's user's, which the Hub
    /// cannot read, and the helper has no operation that counts it (4.3-K,
    /// K-15). A move from this kind goes on without the check of free
    /// space; the kind it goes to checks its own room when it takes.
    async fn space_data_size(&self, space: SpaceId) -> Result<Option<u64>> {
        let _ = space;
        Ok(None)
    }

    /// Always room: the helper hands over and takes by renaming within one
    /// file system (the data directory and `moving` are on it), so a move
    /// makes no copy here.
    async fn room_for_move(&self, bytes: u64) -> Result<()> {
        let _ = bytes;
        Ok(())
    }

    /// As it is: the refusals of this kind's moves still name paths of
    /// the host (left by C160(4)).
    fn move_refusal(
        &self,
        asked: &str,
        space: SpaceId,
        error: openseat_types::error::Error,
    ) -> openseat_types::error::Error {
        let _ = (asked, space);
        error
    }

    fn move_run_deadline(
        &self,
        run: &RunRef,
        deadline: Duration,
        grace: Duration,
    ) -> impl Future<Output = Result<crate::backend::DeadlineSet>> + Send {
        self.arm_unit(
            self.client.prefix().run_unit(&run.instance_id),
            deadline,
            grace,
        )
    }

    /// The same timer, for the instance's unit: the helper arms it on a
    /// run, a build or an instance unit of the Hub's own (C75, piece
    /// 5.2d3).
    fn move_instance_deadline(
        &self,
        instance: &InstanceRef,
        deadline: Duration,
        grace: Duration,
    ) -> impl Future<Output = Result<crate::backend::DeadlineSet>> + Send {
        self.arm_unit(
            self.client.prefix().instance_unit(&instance.instance_id),
            deadline,
            grace,
        )
    }

    async fn start_run(&self, spec: RunSpec) -> Result<RunRef> {
        let run = RunRef {
            run_id: spec.run_id,
            instance_id: spec.instance_id.clone(),
        };
        if spec.command.is_empty() {
            return Err(Error::new(ErrorCode::RunFailed, "the run command is empty"));
        }
        // An empty path is none: a program that needs no interpreter, which
        // is a request of version 7.
        let interpreter_path = spec
            .interpreter_path
            .clone()
            .filter(|path| !path.as_os_str().is_empty());
        if spec.env_path.is_some() && interpreter_path.is_none() {
            require_rust_helper(&self.client).await?;
        }
        let ids: Vec<_> = spec.volumes.iter().map(|m| m.volume_id).collect();
        let with_volumes = !ids.is_empty();
        if with_volumes {
            let able = self.require_volumes().await;
            able.map_err(crate::error::mark_not_started)?;
        }
        // The run is the space's user, the owner of the space's data
        // directory, which only the helper can make.
        Backend::prepare_space(self, spec.space_id).await?;
        // The secrets go into a file of the Hub, never into the request
        // for a unit, whose properties any local process can read.
        let run_dir = runtime_dir::create_for_run(&self.layout, &spec.instance_id, &spec.env)
            .map_err(|e| io_error("cannot create the run's runtime directory", &e))?;
        // The working copy is made here, as the Hub's user, from a bundle
        // the Hub's user owns. The helper then gives it to the space's
        // user; it copies nothing itself.
        if let Err(e) = runs::prepare_scratch_blocking(&self.layout, &spec).await {
            let _ = std::fs::remove_dir_all(&run_dir);
            return Err(io_error("cannot make the run's directories", &e));
        }
        let hub_socket_dir = self.existing_hub_socket_dir(&spec.instance_id);
        let operation = Operation::StartRun {
            hub_socket_dir,
            run_id: spec.run_id,
            instance_id: spec.instance_id.clone(),
            space_id: spec.space_id,
            bundle_path: spec.bundle_path,
            env_path: spec.env_path,
            interpreter_path,
            tool_paths: spec.tool_paths,
            command: spec.command,
            workdir: spec.workdir,
            limits: spec.limits,
            network: spec.network,
            loopback: spec.loopback,
            timeout_ms: spec.timeout.as_millis(),
            copy: spec.work_path.is_some(),
            output: spec.output_path.is_some(),
            env_file: run_dir.join(ENV_FILE_NAME),
            volumes: spec.volumes,
        };
        if let Err(e) = self.start_unit(operation, with_volumes).await {
            // The helper may have given directories to the space's user
            // before it failed; only it can remove those.
            let tidy = Backend::remove_run(self, &run).await.is_ok();
            return Err(match with_volumes {
                true => volumes::start_error(e, tidy, &ids),
                false => e.into(),
            });
        }
        Ok(run)
    }

    async fn volume_support(&self) -> VolumeSupport {
        self.volumes_here().await
    }

    /// The helper chooses the group; `_group` is another kind's.
    async fn create_volume(
        &self,
        id: VolumeId,
        quota: u64,
        hard: bool,
        _group: Option<u32>,
    ) -> Result<MadeVolume> {
        self.make_volume(id, quota, hard).await
    }

    async fn resize_volume(&self, id: VolumeId, quota: u64, hard: bool) -> Result<()> {
        self.set_volume_quota(id, quota, hard).await
    }

    async fn measure_volume(&self, id: VolumeId) -> Result<VolumeUse> {
        self.volume_use(id).await
    }

    async fn remove_volume(&self, id: VolumeId) -> Result<bool> {
        self.take_volume_away(id).await
    }

    async fn hub_socket_dir(
        &self,
        space: SpaceId,
        instance: &InstanceId,
    ) -> Result<HubSocketPlace> {
        // The unit runs as the owner of the space's data directory; a
        // connection to its Hub socket must come from that user.
        Backend::prepare_space(self, space).await?;
        let peer_uid = self
            .space_uid(space)
            .map_err(|e| io_error("cannot take the space's user", &e))?;
        let dir = crate::hub_dir::make(&self.layout.hub_socket_root(), instance.as_str())
            .map_err(|e| io_error("cannot create the unit's Hub socket directory", &e))?;
        Ok(HubSocketPlace::local(dir, peer_uid))
    }

    async fn remove_hub_socket_dir(&self, instance: &InstanceId) -> Result<()> {
        // The directory and the socket are the Hub's user's; the unit
        // could write nothing into them.
        crate::hub_dir::remove(&self.layout.hub_socket_root(), instance.as_str())
            .map_err(|e| io_error("cannot remove the unit's Hub socket directory", &e))
    }

    async fn hub_socket_dirs(&self) -> Result<Vec<InstanceId>> {
        Ok(crate::hub_dir::list(&self.layout.hub_socket_root())
            .map_err(|e| io_error("cannot read the Hub socket directories", &e))?
            .into_iter()
            .filter_map(|name| name.parse().ok())
            .collect())
    }

    async fn run_was_started(&self, run: &RunRef) -> Option<bool> {
        runs::helper_was_asked_to_start(&self.layout, run.run_id, &run.instance_id)
    }

    /// The helper's checks are made before each start; none stands after
    /// it.
    fn runtime_refusal(&self) -> Option<String> {
        None
    }

    async fn retry_runtime(&self) -> Result<()> {
        Ok(())
    }

    fn runtime_test(&self) -> bool {
        false
    }

    fn start_record_lasts(&self) -> bool {
        false
    }

    async fn run_status(&self, run: &RunRef) -> Result<RunStatus> {
        match self.client.run_status(run.run_id, &run.instance_id).await {
            Ok(status) => Ok(status),
            // The helper's record says these ids are not one run: that is
            // an answer about the run. Every other refusal (systemd could
            // not be asked, a file could not be read, the helper is of
            // another version) means it could not find out, and is no
            // answer at all.
            Err(
                refused @ HelperError::Refused {
                    code: HelperErrorCode::OtherRun,
                    ..
                },
            ) => Err(Error::new(ErrorCode::RunLost, refused.to_string())),
            Err(other) => Err(other.into()),
        }
    }

    async fn stop_run(&self, run: &RunRef, grace: Duration) -> Result<()> {
        match self
            .client
            .stop(&self.client.prefix().run_unit(&run.instance_id), grace)
            .await
        {
            Err(e) if !e.is_not_found() => Err(e.into()),
            _ => Ok(()),
        }
    }

    async fn finish_run(&self, run: &RunRef, keep_output: bool) -> Result<RunFinished> {
        Ok(self
            .client
            .finish_run(run.run_id, &run.instance_id, keep_output)
            .await?)
    }

    async fn remove_run(&self, run: &RunRef) -> Result<()> {
        let operation = Operation::RemoveRun {
            run_id: run.run_id,
            instance_id: run.instance_id.clone(),
        };
        match self.client.perform(operation).await {
            Err(e) if !e.is_not_found() => return Err(e.into()),
            _ => {}
        }
        // What the helper left is the Hub's own.
        runs::remove_scratch(&self.layout, run.run_id)
            .map_err(|e| io_error("cannot remove the run's directory", &e))?;
        Backend::remove_hub_socket_dir(self, &run.instance_id).await?;
        match std::fs::remove_dir_all(self.layout.run_run_dir(&run.instance_id)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(io_error("cannot remove the run's runtime directory", &e))
            }
            _ => Ok(()),
        }
    }
}

/// [`crate::env::JobTarget::only_its_own_failed`], of a compile.
async fn only_its_own_failed(compile: &BuildJob) -> bool {
    let Some(target) = compile
        .cache
        .as_ref()
        .and_then(|cache| cache.target.clone())
    else {
        return false;
    };
    let log = compile.log.clone();
    let asked = move || target.only_its_own_failed(&log);
    tokio::task::spawn_blocking(asked).await.unwrap_or(false)
}

/// For how long a removal that failed is asked for again.
const DISCARD_AGAIN: Duration = Duration::from_secs(60);

/// Stops the build unit of `id` and has the helper remove what is still
/// the unit's: its scratch directory and the unfinished tree at `key`'s
/// place. A tree the helper already handed to the Hub is left to the Hub.
/// Succeeds when there is nothing.
async fn discard_build(
    client: &HelperClient,
    id: openseat_types::id::BuildId,
    key: String,
) -> Result<()> {
    let unit = client.prefix().build_unit(id);
    // A stop can arrive before the helper has started the unit, which
    // then runs and makes the removal refuse: stop and remove again, a
    // few times, before giving up until the next call.
    let mut removed = Ok(());
    let began = Instant::now();
    for attempt in 0..4 {
        if attempt > 0 && began.elapsed() > DISCARD_AGAIN {
            break;
        }
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        let _ = client.stop(&unit, Duration::ZERO).await;
        // The helper may be at work on the files of this build for minutes, and
        // the removal waits for that.
        removed = match client
            .perform_long(Operation::RemoveBuild {
                build_id: id,
                environment_key: key.clone(),
            })
            .await
        {
            Ok(()) => Ok(()),
            Err(e) if e.is_not_found() => Ok(()),
            Err(e) => Err(Error::from(e)),
        };
        if removed.is_ok() {
            break;
        }
    }
    removed
}

/// `340 MiB` or `1.2 GiB`.
fn size_text(bytes: u64) -> String {
    const GIB: u64 = 1 << 30;
    if bytes < GIB {
        return format!("{} MiB", bytes.div_ceil(1 << 20));
    }
    format!("{}.{} GiB", bytes / GIB, bytes % GIB * 10 / GIB)
}

/// Runs a build in a build unit. The helper makes the unit's commands
/// itself from the procedure's name; the commands in the job are what the
/// `process` backend runs and are not sent.
struct HelperRunner {
    client: Arc<HelperClient>,
    layout: Layout,
    /// Without it no `target` directory is kept.
    still_current: Option<StillCurrent>,
}

impl BuildRunner for HelperRunner {
    /// A build unit has no network. Its proxy listens on a Unix socket in
    /// the build's runtime directory, which the helper shows to the unit.
    fn proxy_socket(&self, build: openseat_types::id::BuildId) -> Option<PathBuf> {
        Some(self.layout.build_proxy_socket(build))
    }

    /// The two places that every unit of a cached build has (D19). An earlier
    /// helper cannot make them: the build then goes on without the cache.
    fn cache_places(
        &self,
        _build: openseat_types::id::BuildId,
    ) -> crate::backend::BoxFuture<'_, Result<Option<CachePlaces>>> {
        use openseat_types::helper_protocol::{RUST_CRATES, RUST_SCRATCH};
        Box::pin(async {
            if self.client.can_cache_cargo().await? {
                return Ok(Some(CachePlaces {
                    scratch: RUST_SCRATCH.into(),
                    crates: RUST_CRATES.into(),
                }));
            }
            Err(Error::new(
                ErrorCode::PlanToolUnavailable,
                "openseat-helper is of an earlier release; the operator installs the helper of \
                 the Hub's release for builds with a cache",
            ))
        })
    }

    fn collect_crates(
        &self,
        build: openseat_types::id::BuildId,
    ) -> crate::backend::BoxFuture<'_, Result<()>> {
        Box::pin(async move { Ok(self.client.collect_crates(build).await?) })
    }

    /// A build unit writes as a user of its own: only the helper can
    /// remove what it left. Its unit is stopped first.
    fn discard(
        &self,
        key: &str,
        build: openseat_types::id::BuildId,
    ) -> crate::backend::BoxFuture<'static, Result<()>> {
        let client = Arc::clone(&self.client);
        let key = key.to_owned();
        Box::pin(async move { discard_build(&client, build, key).await })
    }

    /// A resolution unit: `prepare_build` makes the scratch and output
    /// directories the unit's, `start_resolve` runs `uv pip compile`, and
    /// `finish_build` hands the output to the Hub, read-only, as it hands
    /// over an environment. A helper of an earlier release, which does
    /// not know `start_resolve`, is named as such.
    async fn resolve(&self, job: &BuildJob, python_version: &str) -> Result<BuildOutcome> {
        let key = job.environment_key.clone();
        let cleanup = || async {
            let _ = self
                .client
                .perform(Operation::RemoveBuild {
                    build_id: job.build_id,
                    environment_key: key.clone(),
                })
                .await;
        };
        self.client
            .perform(Operation::PrepareBuild {
                build_id: job.build_id,
                environment_key: key.clone(),
            })
            .await
            .map_err(Error::from)?;
        let started = self
            .client
            .start(Operation::StartResolve {
                resolve_id: job.build_id,
                environment_key: key.clone(),
                package_file: self
                    .layout
                    .build(job.build_id)
                    .join("project")
                    .join(openseat_types::requirements::FILE_NAME),
                python_version: python_version.to_owned(),
                interpreter_path: job.interpreter.clone(),
                proxy_port: job.proxy_port,
            })
            .await;
        if let Err(e) = started {
            cleanup().await;
            return Err(if e.is_older_helper() {
                // The server's fault, not the publisher's: the code is the
                // operator's.
                Error::new(
                    ErrorCode::PlanToolUnavailable,
                    format!(
                        "this server cannot choose package versions for the bundle: its \
                         openseat-helper is of an earlier release ({e}). The operator \
                         upgrades the helper to the Hub's release"
                    ),
                )
            } else {
                e.into()
            });
        }
        let unit = self.client.prefix().build_unit(job.build_id);
        let deadline = Instant::now() + job.timeout;
        let outcome = loop {
            match self.client.unit_status(&unit).await {
                Ok(info) => match info.state {
                    UnitState::Exited => break BuildOutcome::Succeeded,
                    UnitState::Failed => {
                        break BuildOutcome::Failed {
                            step: 0,
                            code: info.exit_code,
                        };
                    }
                    UnitState::Activating | UnitState::Active => {}
                },
                Err(e) => {
                    let _ = self.client.stop(&unit, Duration::ZERO).await;
                    cleanup().await;
                    return Err(explain_lost_build(e));
                }
            }
            if Instant::now() >= deadline {
                break BuildOutcome::TimedOut;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        };
        let _ = self.client.stop(&unit, Duration::ZERO).await;
        if outcome == BuildOutcome::Succeeded {
            let finished = self
                .client
                .perform(Operation::FinishBuild {
                    build_id: job.build_id,
                    environment_key: key.clone(),
                })
                .await;
            if let Err(e) = finished {
                // What the helper did not hand over is still the unit's.
                cleanup().await;
                return Err(e.into());
            }
        } else {
            cleanup().await;
        }
        Ok(outcome)
    }

    fn sandboxed(&self) -> bool {
        true
    }

    fn keeps_secrets_from_builds(&self) -> bool {
        true
    }

    /// A Rust or an Elixir build: the build's directory is handed to the
    /// build user once, then a fetch unit with the build's proxy, `close`, and
    /// a compile unit with no network; the environment is handed back once.
    /// One deadline covers both units, and the compile has what is left of it.
    async fn run_two_phases(
        &self,
        fetch: Option<&BuildJob>,
        compile: &BuildJob,
        close: crate::backend::BoxFuture<'_, Result<()>>,
    ) -> Result<BuildOutcome> {
        // The helper's version is found first: a helper of an earlier
        // release cannot read the request, and says `invalid` with no id.
        if compile.elixir.is_some() {
            require_elixir_helper(&self.client).await?;
        } else {
            require_rust_helper(&self.client).await?;
        }
        // A fetch given registry tokens is a request of version 8, which
        // an earlier helper cannot read: asked here, so that it is said
        // plainly and before anything is prepared.
        if fetch.is_some_and(|f| {
            f.rust
                .as_ref()
                .is_some_and(|r| !r.registry_credentials.is_empty())
        }) {
            match self.client.can_pass_credentials().await {
                Ok(true) => {}
                Ok(false) => return Err(older_helper_for_credentials()),
                Err(e) => return Err(e.into()),
            }
        }
        let key = compile.environment_key.clone();
        let id = compile.build_id;
        // A request about a build that keeps its `target` directory may take
        // long, or wait for the one before it.
        let long = compile.cache.as_ref().is_some_and(|c| c.target.is_some());
        let perform = |operation| async move {
            if long {
                self.client.perform_long(operation).await
            } else {
                self.client.perform(operation).await
            }
        };
        let cleanup = || async {
            let _ = perform(Operation::RemoveBuild {
                build_id: id,
                environment_key: key.clone(),
            })
            .await;
        };
        let unit = self.client.prefix().build_unit(id);
        let deadline = Instant::now() + fetch.map_or(compile.timeout, |f| f.timeout);
        let prepare = Operation::PrepareBuild {
            build_id: id,
            environment_key: key.clone(),
        };
        // First, while the build's directory is still the Hub's: what was kept
        // is handed to the build's user with the rest.
        let took = match self.take_target(compile).await {
            Ok(took) => took,
            Err(e) => {
                cleanup().await;
                return Err(e);
            }
        };
        if let Err(e) = perform(prepare).await {
            if let Some(target) = took {
                // The build is made again without what it took.
                target.spoiled.set();
                cleanup().await;
            }
            return Err(e.into());
        }
        let mut close = Some(close);
        let phases = fetch.into_iter().map(|job| (job, 0)).chain([(compile, 1)]);
        for (job, step) in phases {
            if step == 1 {
                // The proxy is stopped, and its directory goes with it.
                if let Some(close) = close.take()
                    && let Err(e) = close.await
                {
                    // The compile never starts after a close that failed.
                    cleanup().await;
                    return Err(e);
                }
                if Instant::now() >= deadline {
                    cleanup().await;
                    return Ok(BuildOutcome::TimedOut);
                }
            }
            let (procedure, lockfile) = match (&job.rust, &job.elixir) {
                (Some(_), None) => (Procedure::RustCargo, "Cargo.lock"),
                (None, Some(_)) => (Procedure::ElixirMix, "mix.lock"),
                _ => {
                    cleanup().await;
                    return Err(crate::env::rust_cargo::not_built_yet());
                }
            };
            let started = self
                .client
                .start(Operation::StartBuild {
                    build_id: id,
                    lockfile: self.layout.build(id).join("project").join(lockfile),
                    interpreter_path: job.interpreter.clone(),
                    environment_key: key.clone(),
                    procedure,
                    proxy_port: job.proxy_port,
                    steps: Vec::new(),
                    bundle_path: None,
                    rust: job.rust.clone(),
                    elixir: job.elixir.clone(),
                })
                .await;
            if let Err(e) = started {
                cleanup().await;
                return Err(match procedure {
                    Procedure::ElixirMix => elixir_start_error(e),
                    _ => rust_start_error(e),
                });
            }
            let waited = self.wait_for_unit(&unit, deadline, step).await;
            // The unit's record is released in every case.
            let _ = self.client.stop(&unit, Duration::ZERO).await;
            match waited {
                Err(e) => {
                    cleanup().await;
                    return Err(e);
                }
                Ok(BuildOutcome::Succeeded) => {}
                Ok(other) => {
                    // Cargo ended by itself with an error of the project's own
                    // crates: what it compiled until then is as good as after
                    // a success (D25, D28), and the next build needs it after
                    // a typing error.
                    if let BuildOutcome::Failed { step: 1, code } = other
                        && code == Some(crate::env::rust_cargo::CARGO_ERROR)
                        && only_its_own_failed(compile).await
                    {
                        self.keep_target(compile).await;
                    }
                    cleanup().await;
                    return Ok(crate::env::elixir_mix::command_of_unit(other, job));
                }
            }
        }
        self.keep_target(compile).await;
        let finish = Operation::FinishBuild {
            build_id: id,
            environment_key: key.clone(),
        };
        if let Err(e) = perform(finish).await {
            // What the helper did not hand over is still the unit's.
            cleanup().await;
            return Err(e.into());
        }
        let environment = self.layout.environment(&key);
        allow_owner_to_write(&environment)
            .map_err(|e| io_error("cannot open the handed-over environment for its record", &e))?;
        Ok(BuildOutcome::Succeeded)
    }

    async fn run(&self, job: &BuildJob) -> Result<BuildOutcome> {
        let (procedure, lockfile) = match job.kind {
            EnvKind::PythonUvLock => (Procedure::PythonUvLock, "uv.lock"),
            EnvKind::PythonPylock => (Procedure::PythonPylock, "pylock.toml"),
            EnvKind::RRenv => (Procedure::RRenv, "renv.lock"),
            EnvKind::RustCargo => return Err(crate::env::rust_cargo::not_built_yet()),
            EnvKind::ElixirMix => return Err(crate::env::elixir_mix::built_in_two_phases()),
            // It is copied, not built: no unit is started for it.
            EnvKind::PrebuiltBinary => return Err(crate::env::uploaded_program_refused()),
        };
        let build = |make: fn(openseat_types::id::BuildId, String) -> Operation| {
            make(job.build_id, job.environment_key.clone())
        };
        let cleanup = || async {
            let _ = self
                .client
                .perform(build(|build_id, environment_key| Operation::RemoveBuild {
                    build_id,
                    environment_key,
                }))
                .await;
        };
        self.client
            .perform(build(|build_id, environment_key| Operation::PrepareBuild {
                build_id,
                environment_key,
            }))
            .await
            .map_err(Error::from)?;
        let started = self
            .client
            .start(Operation::StartBuild {
                build_id: job.build_id,
                lockfile: self
                    .layout
                    .build(job.build_id)
                    .join("project")
                    .join(lockfile),
                interpreter_path: job.interpreter.clone(),
                environment_key: job.environment_key.clone(),
                procedure,
                proxy_port: job.proxy_port,
                steps: job.extra.clone(),
                bundle_path: job.bundle.clone(),
                rust: None,
                elixir: None,
            })
            .await;
        if let Err(e) = started {
            cleanup().await;
            return Err(e.into());
        }
        let unit = self.client.prefix().build_unit(job.build_id);
        let deadline = Instant::now() + job.timeout;
        let outcome = loop {
            match self.client.unit_status(&unit).await {
                Ok(info) => match info.state {
                    UnitState::Exited => break BuildOutcome::Succeeded,
                    UnitState::Failed => {
                        // The unit says that a command failed, not which.
                        // The helper's relay ends with a status of a
                        // range of its own when a step of the content
                        // type failed, and with no such status for any
                        // other command. systemd's statuses for a unit
                        // it could not set up are outside that range.
                        // The log, which the build writes, is not asked.
                        let failed = openseat_types::helper_protocol::failed_build_step(
                            info.exit_code,
                            job.extra.len(),
                        );
                        break match failed {
                            // The step's own status is in the log.
                            Some(number) => BuildOutcome::Failed {
                                step: job.steps.len() + number - 1,
                                code: None,
                            },
                            None => BuildOutcome::Failed {
                                step: 0,
                                code: info.exit_code,
                            },
                        };
                    }
                    UnitState::Activating | UnitState::Active => {}
                },
                Err(e) => {
                    let _ = self.client.stop(&unit, Duration::ZERO).await;
                    cleanup().await;
                    return Err(explain_lost_build(e));
                }
            }
            if Instant::now() >= deadline {
                break BuildOutcome::TimedOut;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        };
        // The unit's record is released in every case.
        let _ = self.client.stop(&unit, Duration::ZERO).await;
        if outcome == BuildOutcome::Succeeded {
            // Hands the environment to the Hub's user and removes the
            // scratch directory.
            self.client
                .perform(build(|build_id, environment_key| Operation::FinishBuild {
                    build_id,
                    environment_key,
                }))
                .await
                .map_err(Error::from)?;
            // The helper hands the tree over read-only. It is the Hub's
            // now, and the Hub still has to add its launch scripts and the
            // environment's record before it makes the tree read-only
            // again; that needs the top directory writable by its owner.
            let environment = self.layout.environment(&job.environment_key);
            allow_owner_to_write(&environment).map_err(|e| {
                io_error("cannot open the handed-over environment for its record", &e)
            })?;
        } else {
            cleanup().await;
        }
        Ok(outcome)
    }
}

/// How long the Hub may take to say whether a generation is still the space's.
const STILL_CURRENT_LIMIT: Duration = Duration::from_secs(10);

impl HelperRunner {
    /// Gives the build the `target` directory that an earlier one of its space
    /// left, if there is one, and says so in the build's log. Whatever fails
    /// costs time alone: the build compiles everything. An error says that the
    /// directory may be there and must not be used, and the job's `spoiled`
    /// is set.
    async fn take_target<'a>(&self, job: &'a BuildJob) -> Result<Option<&'a JobTarget>> {
        let Some(target) = job.cache.as_ref().and_then(|cache| cache.target.as_ref()) else {
            return Ok(None);
        };
        let taken = self
            .client
            .move_target(Operation::TakeTarget {
                build_id: job.build_id,
                space_id: target.space,
                slot: target.slot.clone(),
            })
            .await;
        match taken {
            Ok(true) => {}
            Ok(false) => {
                self.say(job, "cache    none: first build");
                return Ok(None);
            }
            Err(e) => {
                tracing::warn!("a build cannot take a kept target directory: {e}");
                self.say(
                    job,
                    "cache    none: what an earlier build left cannot be used",
                );
                // Without an answer the helper may still move it.
                if !matches!(e, HelperError::Refused { .. }) {
                    target.spoiled.set();
                    return Err(e.into());
                }
                return Ok(None);
            }
        }
        let (dir, ready) = (self.layout.build(job.build_id), target.clone());
        let made = tokio::task::spawn_blocking(move || {
            ready.make_ready(&dir).map_err(|why| {
                // The build goes on with an empty one.
                let target = dir.join("target");
                let emptied = crate::env::remove_tree(&target)
                    .and_then(|()| std::fs::create_dir(&target))
                    .is_ok();
                (why, emptied)
            })
        });
        match made.await {
            Ok(Ok(bytes)) => {
                target.taken.set();
                self.say(
                    job,
                    &format!("cache    target of {} taken", size_text(bytes)),
                );
                Ok(Some(target))
            }
            Ok(Err((why, true))) => {
                self.say(
                    job,
                    &format!("cache    none: what was kept is not used: {why}"),
                );
                Ok(None)
            }
            _ => {
                target.spoiled.set();
                Err(Error::new(
                    ErrorCode::RestorePackageBuildFailed,
                    "what an earlier build left cannot be used or removed",
                ))
            }
        }
    }

    /// Keeps the `target` directory of a build whose compile ended by itself,
    /// for the next build of its space. Whatever fails costs the next build time.
    async fn keep_target(&self, job: &BuildJob) {
        let Some((cache, target)) =
            (job.cache.as_ref()).and_then(|cache| Some((cache, cache.target.as_ref()?)))
        else {
            return;
        };
        if !cache.target_lasts.get() {
            return;
        }
        // Asked last, so that a clearing during the build wins. One that comes
        // later finds the directory, or the slot's generation is no longer
        // asked for.
        let current = match &self.still_current {
            Some(ask) => {
                tokio::time::timeout(STILL_CURRENT_LIMIT, ask(target.space, target.generation))
                    .await
                    .unwrap_or(false)
            }
            None => false,
        };
        if !current {
            return;
        }
        let kept = self
            .client
            .move_target(Operation::KeepTarget {
                build_id: job.build_id,
                space_id: target.space,
                slot: target.slot.clone(),
            })
            .await;
        if let Err(e) = kept {
            tracing::warn!("the target directory of a build cannot be kept: {e}");
            self.say(
                job,
                "cache    target not kept; the next build compiles everything",
            );
        }
    }

    /// Adds a line to the log of a build.
    fn say(&self, job: &BuildJob, line: &str) {
        if let Err(e) = logs::append_line(&job.log, line) {
            tracing::warn!("cannot write the build log: {e}");
        }
    }

    /// Waits until the build unit of a phase has ended or `deadline`
    /// has passed. The unit's end is told from its record: the kernel's
    /// out-of-memory kill, the disk watch's own status, or any other failure.
    /// A unit that cannot be looked at is the error; the caller stops it.
    async fn wait_for_unit(
        &self,
        unit: &str,
        deadline: Instant,
        step: usize,
    ) -> Result<BuildOutcome> {
        loop {
            match self.client.unit_status(unit).await {
                Ok(info) => match info.state {
                    UnitState::Exited => return Ok(BuildOutcome::Succeeded),
                    UnitState::Failed => {
                        // A unit found failed once the one deadline has
                        // passed was ended by it, or by the stop that came
                        // with it: the limit is what is told.
                        if Instant::now() >= deadline && !info.oom_killed {
                            return Ok(BuildOutcome::TimedOut);
                        }
                        return Ok(if info.oom_killed {
                            BuildOutcome::OutOfMemory { step }
                        } else if info.exit_code
                            == Some(i32::from(
                                openseat_types::helper_protocol::DISK_LIMIT_STATUS,
                            ))
                        {
                            BuildOutcome::DiskLimit { step }
                        } else if info.exit_code
                            == Some(i32::from(openseat_types::helper_protocol::DISK_LOW_STATUS))
                        {
                            BuildOutcome::DiskLow { step }
                        } else {
                            BuildOutcome::Failed {
                                step,
                                code: info.exit_code,
                            }
                        });
                    }
                    UnitState::Activating | UnitState::Active => {}
                },
                Err(e) => {
                    let _ = self.client.stop(unit, Duration::ZERO).await;
                    return Err(explain_lost_build(e));
                }
            }
            if Instant::now() >= deadline {
                return Ok(BuildOutcome::TimedOut);
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
}

/// The error of a helper that cannot build Rust: the server's fault, so the
/// operator's code.
fn older_helper_for_rust() -> Error {
    Error::new(
        ErrorCode::PlanToolUnavailable,
        "this server's openseat-helper is of an earlier release and cannot build Rust; the \
         operator upgrades the helper to the Hub's release",
    )
}

/// The error of a helper that cannot give a build a registry token.
fn older_helper_for_credentials() -> Error {
    Error::new(
        ErrorCode::PlanToolUnavailable,
        "this server's openseat-helper is of an earlier release and cannot give a build a \
         registry token; the operator upgrades the helper to the Hub's release",
    )
}

/// Refuses, as the operator's to fix, when the helper is of a release before
/// the Rust kind.
async fn require_rust_helper(client: &HelperClient) -> Result<()> {
    match client.can_build_rust().await {
        Ok(true) => Ok(()),
        Ok(false) => Err(older_helper_for_rust()),
        Err(e) => Err(e.into()),
    }
}

/// What a helper's refusal of the start of a Rust phase is.
fn rust_start_error(e: HelperError) -> Error {
    if e.is_older_helper() {
        older_helper_for_rust()
    } else {
        e.into()
    }
}

/// Refuses, as the operator's to fix, when the helper is of a release before
/// the Elixir kind.
async fn require_elixir_helper(client: &HelperClient) -> Result<()> {
    match client.can_build_elixir().await {
        Ok(true) => Ok(()),
        Ok(false) => Err(older_helper_for_elixir()),
        Err(e) => Err(e.into()),
    }
}

/// The error of a helper that cannot build Elixir: the server's fault, so
/// the operator's code.
fn older_helper_for_elixir() -> Error {
    Error::new(
        ErrorCode::PlanToolUnavailable,
        openseat_types::helper_protocol::OLDER_HELPER_FOR_ELIXIR,
    )
}

/// What a helper's refusal of the start of a phase of an Elixir build is.
fn elixir_start_error(e: HelperError) -> Error {
    if e.is_older_helper() {
        older_helper_for_elixir()
    } else {
        e.into()
    }
}

/// Gives the owner write access to one directory. Fails on a link.
impl SystemdBackend {
    /// Whom an instance's socket must belong to: the space's user, which
    /// the unit runs as, the owner of the space's data directory (as
    /// `hub_socket_dir` reads it). The space is the one the Hub wrote into
    /// the instance's metadata file, which belongs to the Hub's user in a
    /// sticky directory: the instance can neither change nor replace it.
    /// Nothing is read from the socket's own path. See `connect` for what
    /// the instance can change in its runtime directory (C74).
    fn socket_owner(&self, instance: &InstanceId) -> std::io::Result<connect::Owner> {
        if let Some(uid) = self.cached_owners().get(instance) {
            return Ok(connect::Owner::Uid(*uid));
        }
        let meta_path = self
            .layout
            .instance_run_dir(instance)
            .join(runtime_dir::META_FILE_NAME);
        let hub = crate::hub_dir::own_uid();
        if !std::fs::symlink_metadata(&meta_path).is_ok_and(|m| m.is_file() && m.uid() == hub) {
            return Err(std::io::Error::other(
                "the instance's metadata file is missing or not the Hub's",
            ));
        }
        let metadata = runtime_dir::read_metadata(&self.layout, instance)
            .ok_or_else(|| std::io::Error::other("the instance's metadata cannot be read"))?;
        let uid = self.space_uid(metadata.space_id)?;
        self.cached_owners().insert(instance.clone(), uid);
        Ok(connect::Owner::Uid(uid))
    }

    /// The space's user: the owner of its data directory, refused by the
    /// policy when it cannot be a space's user. A refusal leaves the
    /// instance unreachable and not ready, with this message in the Hub's
    /// log and the instance's events: a data directory restored as root,
    /// for one, shows as "belongs to root".
    fn space_uid(&self, space: SpaceId) -> std::io::Result<u32> {
        let data = self.layout.space_data(space);
        let meta = std::fs::symlink_metadata(&data)?;
        if !meta.is_dir() {
            return Err(std::io::Error::other(format!(
                "the space's data directory `{}` is not a directory",
                data.display()
            )));
        }
        let hub = crate::hub_dir::own_uid();
        if let Some(why) = refuse_space_owner(meta.uid(), meta.gid(), hub, self.owner_policy) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!(
                    "the space's data directory `{}` {why}, so it names no space's user to \
                     connect to; the helper gives it to the space's own user, and it must \
                     be given back to that user",
                    data.display()
                ),
            ));
        }
        Ok(meta.uid())
    }

    /// The helper answered with the path the layout names, or the two
    /// disagree about the data directory.
    fn expect_path(
        &self,
        operation: &str,
        path: &std::path::Path,
        expected: &std::path::Path,
    ) -> Result<()> {
        if path == expected {
            return Ok(());
        }
        Err(Error::new(
            ErrorCode::InstanceLost,
            format!(
                "openseat-helper answered `{operation}` with `{}`, not `{}`; the Hub and the \
                 helper disagree about the data directory",
                path.display(),
                expected.display()
            ),
        ))
    }

    fn cached_owners(
        &self,
    ) -> std::sync::MutexGuard<'_, std::collections::HashMap<InstanceId, u32>> {
        self.socket_owners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn forget_socket_owner(&self, instance: &InstanceId) {
        self.cached_owners().remove(instance);
    }

    /// Whether the instance listens: a socket of the space's user at `s`,
    /// looked at without following a link, so that a link never reads as
    /// running and tells nothing about where it points.
    fn has_socket(&self, instance: &InstanceId) -> bool {
        self.socket_owner(instance).is_ok_and(|owner| {
            connect::open_socket(&self.layout.instance_run_dir(instance), SOCKET_NAME, owner)
                .is_ok()
        })
    }

    /// Asks the helper to arm the deadline of `unit`: the answer says
    /// whether a timer holds it (C91, C151(1)).
    fn arm_unit(
        &self,
        unit: String,
        deadline: Duration,
        grace: Duration,
    ) -> impl Future<Output = Result<crate::backend::DeadlineSet>> + Send {
        use crate::backend::DeadlineSet;
        let client = Arc::clone(&self.client);
        let deadline_ms = u64::try_from(deadline.as_millis()).unwrap_or(u64::MAX);
        let can_arm = &self.can_arm;
        async move {
            // What the backend says it can do and what it does agree: until
            // the helper has answered that it can arm, nothing is armed and
            // the answer is that nothing is going to hold a deadline.
            if !can_arm.load(std::sync::atomic::Ordering::SeqCst) {
                return Ok(DeadlineSet::NotGoing);
            }
            match client.set_deadline(unit, deadline_ms, grace).await {
                Ok(_) => Ok(DeadlineSet::Armed),
                // The unit is not going: it is not started yet, it ended,
                // or the host was restarted. Nothing was armed, and the
                // caller must not take this for success (C151(1)).
                Err(HelperError::Refused {
                    code: HelperErrorCode::NotFound,
                    ..
                }) => Ok(DeadlineSet::NotGoing),
                Err(error) => {
                    // A helper of the release before does not arm; from
                    // now on the backend says so.
                    if error.is_unsupported_version() {
                        can_arm.store(false, std::sync::atomic::Ordering::SeqCst);
                    }
                    Err(Error::from(error))
                }
            }
        }
    }

    /// Starts a unit. One with volumes is asked for again while the helper
    /// is busy: a measure or a removal of one of them can be under way.
    async fn start_unit(
        &self,
        operation: Operation,
        with_volumes: bool,
    ) -> std::result::Result<(), HelperError> {
        if !with_volumes {
            return self.client.start(operation).await;
        }
        self.volumes
            .when_free(|| self.client.start(operation.clone()))
            .await
    }

    /// The unit's Hub socket directory, if the Hub made one for it.
    fn existing_hub_socket_dir(&self, instance: &InstanceId) -> Option<PathBuf> {
        let dir = self.layout.hub_socket_dir(instance);
        std::fs::symlink_metadata(&dir)
            .is_ok_and(|m| m.is_dir())
            .then_some(dir)
    }
}

/// The error of an operation of a move. A helper of an earlier release,
/// which does not speak protocol 4, makes the kind one that does not move
/// spaces, with what the operator changes: the Hub then refuses a move to
/// or from this backend as it does for any kind that does not move.
fn move_error(operation: &str, error: HelperError) -> Error {
    if error.is_unsupported_version() {
        crate::error::unsupported_here(format!(
            "this backend cannot `{operation}`: openseat-helper is of an earlier release that \
             does not move spaces ({error}). Upgrade openseat-helper to the Hub's release"
        ))
    } else if error.is_busy() {
        // Asked again by the frame of a move; a refusal by a rule is not.
        crate::error::busy("the space's data", format!("`{operation}`: {error}"))
    } else {
        // The helper answers `refused`, `invalid` and `not_found` only
        // before the request changed anything (C117, C119): the frame of a
        // move goes on past them. Everything else, a walk stopped part-way
        // (`failed`) or a helper that did not answer, may have changed
        // something, and the same request is asked again.
        match &error {
            HelperError::Refused {
                code: protocol::HelperErrorCode::Refused | protocol::HelperErrorCode::Invalid,
                ..
            } => crate::error::refused(format!("`{operation}`"), error.to_string()),
            HelperError::Refused {
                code: protocol::HelperErrorCode::NotFound,
                ..
            } => crate::error::not_found(format!("`{operation}`"), error.to_string()),
            _ => error.into(),
        }
    }
}

fn allow_owner_to_write(dir: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::symlink_metadata(dir)?;
    if !meta.is_dir() {
        return Err(std::io::Error::other("it is not a directory"));
    }
    let mode = meta.permissions().mode() & 0o7777;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode | 0o200))
}

fn explain_lost_build(err: HelperError) -> Error {
    Error::new(
        ErrorCode::DeployInterrupted,
        format!("the build's unit could not be followed: {err}. Deploy again"),
    )
}

impl SystemdBackend {
    fn build_runner(&self) -> HelperRunner {
        HelperRunner {
            client: Arc::clone(&self.client),
            layout: self.layout.clone(),
            still_current: self.still_current.as_ref().map(|asked| asked.0.clone()),
        }
    }

    /// [`crate::env::EnvBuilder::heal`] with the helper's runner: what a
    /// build unit left is removed by the helper.
    pub async fn heal_environment(&self, key: &str) -> Result<()> {
        self.builder.heal(key, &self.build_runner()).await
    }

    /// [`crate::env::EnvBuilder::remove`] with this kind's runner, which
    /// puts right first what a build that was cut off left.
    pub async fn remove_environment(
        &self,
        key: &str,
        still_unused: Option<crate::backend::ReplaceCheck>,
    ) -> Result<()> {
        self.builder
            .remove(key, still_unused, &self.build_runner())
            .await
    }

    /// [`crate::env::EnvBuilder::heal_bare`] with the helper's runner.
    pub async fn heal_bare_environments(&self) -> Vec<(String, openseat_types::error::Error)> {
        self.builder.heal_bare(&self.build_runner()).await
    }
}

crate::backend::environments_of_backend!(SystemdBackend, {
    fn caches_rust(&self) -> bool {
        true
    }

    fn plan_with_cache(
        &self,
        plan: &EnvironmentPlan,
        bundle_dir: &std::path::Path,
        space: SpaceId,
        cache: crate::env::BuildCache,
    ) -> Result<EnvironmentSpec> {
        self.env_builder()
            .plan_with_cache(plan, bundle_dir, space, Some(cache))
    }

    /// Elixir needs a helper of its release. A Rust build asks for its own
    /// when it is restored.
    fn able_to_build(&self, plan: &EnvironmentPlan) -> crate::backend::BoxFuture<'_, Result<()>> {
        let elixir = matches!(plan, EnvironmentPlan::ElixirMix { .. });
        Box::pin(async move {
            if elixir {
                require_elixir_helper(&self.client).await?;
            }
            Ok(())
        })
    }
});

#[cfg(test)]
mod tests {
    use super::helper_client::fake_helper::FakeHelper;
    use super::protocol::{HelperErrorCode, Outcome, Reply, Request};
    use super::*;
    use crate::conformance::test_spec;
    use crate::env::{BuildStep, LocalRunner};
    use openseat_types::id::BuildId;
    use openseat_types::paths::Prefix;
    use std::collections::{BTreeMap, HashMap};
    use std::sync::Mutex;

    /// The names of the default prefix, which these tests' backends use.
    fn instance_unit(id: &InstanceId) -> String {
        Prefix::default().instance_unit(id)
    }

    fn build_unit(id: BuildId) -> String {
        Prefix::default().build_unit(id)
    }

    // Nothing here ran against systemd. The stand-in helper keeps units in
    // a map and answers as the protocol says a helper would.

    type Units = Arc<Mutex<HashMap<String, UnitInfo>>>;

    fn unit(name: &str, state: UnitState) -> UnitInfo {
        UnitInfo {
            unit: name.to_owned(),
            state,
            exit_code: None,
            signal: None,
            oom_killed: false,
        }
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        layout: Layout,
        helper: FakeHelper,
        units: Units,
        backend: SystemdBackend,
        /// The exit status of a build unit that fails.
        build_status: Arc<std::sync::atomic::AtomicI32>,
    }

    /// `build_ends` is the state a build unit is in when first asked.
    fn fixture(build_ends: UnitState) -> Fixture {
        let dir = tempfile::Builder::new()
            .prefix("oss")
            .tempdir_in("/tmp")
            .unwrap();
        let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
        let units: Units = Arc::default();
        let (map, data) = (Arc::clone(&units), layout.clone());
        let build_status = Arc::new(std::sync::atomic::AtomicI32::new(2));
        let failed_with = Arc::clone(&build_status);
        let helper = FakeHelper::start(Arc::new(move |request: &Request| {
            let mut units = map.lock().unwrap();
            let done = Outcome::Ok { reply: Reply::Done };
            let not_found = Outcome::Error {
                code: HelperErrorCode::NotFound,
                message: "no such unit".into(),
            };
            match &request.operation {
                Operation::StartInstance {
                    instance_id,
                    command,
                    ..
                } => {
                    if command[0] == "refuse-me" {
                        return Outcome::Error {
                            code: HelperErrorCode::Invalid,
                            message: "the command is not allowed".into(),
                        };
                    }
                    let name = instance_unit(instance_id);
                    units.insert(name.clone(), unit(&name, UnitState::Active));
                    done
                }
                Operation::StartBuild { build_id, .. }
                | Operation::StartResolve {
                    resolve_id: build_id,
                    ..
                } => {
                    let name = build_unit(*build_id);
                    let mut info = unit(&name, build_ends);
                    if build_ends == UnitState::Failed {
                        info.exit_code =
                            Some(failed_with.load(std::sync::atomic::Ordering::SeqCst));
                    }
                    units.insert(name, info);
                    done
                }
                Operation::Stop { unit, .. } => match units.remove(unit) {
                    Some(_) => done,
                    None => not_found,
                },
                Operation::List => Outcome::Ok {
                    reply: Reply::Units {
                        units: units.values().cloned().collect(),
                    },
                },
                Operation::UnitStatus { unit } => match units.get(unit) {
                    Some(info) => Outcome::Ok {
                        reply: Reply::Unit { unit: info.clone() },
                    },
                    None => not_found,
                },
                Operation::PrepareSpace { space_id } | Operation::TakeSpace { space_id } => {
                    Outcome::Ok {
                        reply: Reply::Path {
                            path: data.space_data(*space_id),
                        },
                    }
                }
                Operation::HandOverSpace { space_id } => Outcome::Ok {
                    reply: Reply::Path {
                        path: data.moving(*space_id),
                    },
                },
                Operation::SpaceDataEmpty { .. } => Outcome::Ok {
                    reply: Reply::Empty { empty: true },
                },
                Operation::Probe {} => Outcome::Ok {
                    reply: Reply::Probes {
                        checks: probe_answer(),
                    },
                },
                Operation::FinishBuild {
                    build_id,
                    environment_key,
                } => {
                    // As the helper leaves it: the Hub's, and read-only.
                    use std::os::unix::fs::PermissionsExt;
                    let env = data.environment(environment_key);
                    std::fs::create_dir_all(&env).unwrap();
                    // A resolution's output, as its unit wrote it.
                    if *environment_key == crate::env::resolve_key(*build_id) {
                        std::fs::write(
                            env.join("pylock.toml"),
                            include_str!("../../tests/fixtures/pylock/pylock.toml"),
                        )
                        .unwrap();
                    }
                    std::fs::set_permissions(&env, std::fs::Permissions::from_mode(0o555)).unwrap();
                    done
                }
                _ => done,
            }
        }));
        let mut backend = SystemdBackend::new(
            layout.clone(),
            HelperClient::new(&helper.socket),
            BuildSettings::default(),
        );
        // One user here is both the Hub's and the space's.
        backend.owner_policy = OwnerPolicy::AnyOwner;
        Fixture {
            _dir: dir,
            layout,
            helper,
            units,
            backend,
            build_status,
        }
    }

    fn check(
        name: &str,
        protection: openseat_types::config::Protection,
        scope: ProbeScope,
        outcome: ProbeOutcome,
    ) -> ProbeCheck {
        ProbeCheck {
            name: name.to_owned(),
            protection,
            scope,
            outcome,
            detail: format!("detail of {name}"),
        }
    }

    /// What the stand-in helper answers to `probe`: a host where the
    /// filesystem view holds, limits are not enforced, the network policy
    /// holds in part, and one attempt could not be judged.
    fn probe_answer() -> Vec<ProbeCheck> {
        use ProbeOutcome::{Allowed, Refused, Unknown};
        use ProbeScope::{Builds, Instances};
        use openseat_types::config::Protection as P;
        vec![
            check("read-hub-file", P::FsIsolation, Instances, Refused),
            check("system-bus", P::FsIsolation, Instances, Refused),
            check("build-read-hub-file", P::FsIsolation, Builds, Refused),
            check("distinct-users", P::DistinctIdentity, Instances, Refused),
            check("no-privilege", P::DistinctIdentity, Instances, Unknown),
            check("pids", P::ResourceLimits, Instances, Allowed),
            check("memory", P::ResourceLimits, Instances, Allowed),
            check("connect-loopback", P::NetworkPolicy, Instances, Refused),
            check("listen-tcp", P::NetworkPolicy, Instances, Allowed),
            check(
                "own-control-group",
                P::SurvivesHubRestart,
                Instances,
                Refused,
            ),
            check(
                "build-own-control-group",
                P::SurvivesHubRestart,
                Builds,
                Refused,
            ),
        ]
    }

    #[tokio::test]
    async fn a_probe_establishes_only_what_was_attempted_and_refused() {
        let f = fixture(UnitState::Exited);
        let checks = f.backend.establish().await.unwrap();
        assert_eq!(checks.len(), 11);
        assert_eq!(f.helper.operations(), ["probe"]);
        let caps = f.backend.capabilities();
        let report = |p| caps.report(p).unwrap().clone();

        // Every attempt refused: present, for instances and for builds.
        let fs = report(Protection::FsIsolation);
        assert_eq!(fs.instances, Established::Tested);
        assert_eq!(fs.builds, Established::Tested);
        assert!(caps.has(Protection::FsIsolation));

        // An attempt that could not be judged is not a protection.
        let identity = report(Protection::DistinctIdentity);
        match &identity.instances {
            Established::Partial { limit } => {
                assert!(
                    limit.contains("`no-privilege` could not be judged"),
                    "{limit}"
                );
            }
            other => panic!("{other:?}"),
        }
        // No build check for it at all: missing, not assumed.
        assert!(matches!(identity.builds, Established::Missing { .. }));
        assert!(!caps.has(Protection::DistinctIdentity));

        // Every attempt succeeded: missing, with each named.
        match &report(Protection::ResourceLimits).instances {
            Established::Missing { reason } => {
                assert!(reason.contains("`pids` succeeded"), "{reason}");
                assert!(reason.contains("`memory` succeeded"), "{reason}");
            }
            other => panic!("{other:?}"),
        }

        // One of two succeeded: partial, which does not meet a requirement.
        match &report(Protection::NetworkPolicy).instances {
            Established::Partial { limit } => {
                assert!(limit.contains("`listen-tcp` succeeded"), "{limit}");
                assert!(!limit.contains("connect-loopback"), "{limit}");
            }
            other => panic!("{other:?}"),
        }
        assert!(!caps.has(Protection::NetworkPolicy));

        // Nothing tests it: missing.
        assert!(matches!(
            report(Protection::PeerIsolation).instances,
            Established::Missing { .. }
        ));

        // Not attempted by ending the Hub: derived, and said so.
        assert!(matches!(
            report(Protection::SurvivesHubRestart).instances,
            Established::Derived { .. }
        ));
        assert!(caps.has(Protection::SurvivesHubRestart));

        let err = caps.require(&Protection::ALL).unwrap_err();
        assert_eq!(err.code, ErrorCode::IsolationProtectionMissing);
        for name in [
            "distinct_identity",
            "resource_limits",
            "peer_isolation",
            "network_policy",
        ] {
            assert!(err.message.contains(name), "{}", err.message);
        }
    }

    #[test]
    fn attempts_not_made_for_the_same_reason_are_named_together_with_it_once() {
        use openseat_types::config::Protection as P;
        let shared = |name: &str| ProbeCheck {
            detail: "not attempted: the network namespace could not be made".to_owned(),
            ..check(
                name,
                P::NetworkPolicy,
                ProbeScope::Instances,
                ProbeOutcome::NotAttempted,
            )
        };
        let checks = vec![
            shared("connect-loopback"),
            check(
                "abstract-socket-host",
                P::NetworkPolicy,
                ProbeScope::Instances,
                ProbeOutcome::Refused,
            ),
            shared("listen-tcp"),
            check(
                "connect-host-address",
                P::NetworkPolicy,
                ProbeScope::Instances,
                ProbeOutcome::NotAttempted,
            ),
        ];
        let report = protections_from(&checks)
            .into_iter()
            .find(|r| r.protection == Protection::NetworkPolicy)
            .unwrap();
        match report.instances {
            Established::Partial { limit } => assert_eq!(
                limit,
                "`connect-loopback`, `listen-tcp` were not attempted: not attempted: the network \
                 namespace could not be made; `connect-host-address` was not attempted: detail \
                 of connect-host-address"
            ),
            other => panic!("{other:?}"),
        }
        // None of them refused: missing, however they are named.
        let report = protections_from(&[shared("a"), shared("b")])
            .into_iter()
            .find(|r| r.protection == Protection::NetworkPolicy)
            .unwrap();
        assert!(
            matches!(report.instances, Established::Missing { .. }),
            "{:?}",
            report.instances
        );
    }

    #[test]
    fn an_attempt_that_was_not_made_is_never_counted_as_refused_and_leaves_the_protection_undecided()
     {
        use ProbeOutcome::{Allowed, NotAttempted, Refused, Unknown};
        use ProbeScope::{Builds, Instances};
        use openseat_types::config::Protection as P;
        let checks = vec![
            // Every attempt for instances was not made; builds are fine.
            check("memory", P::ResourceLimits, Instances, NotAttempted),
            check("pids", P::ResourceLimits, Instances, NotAttempted),
            check("build-memory", P::ResourceLimits, Builds, Refused),
            // One made and refused, one not made.
            check("peer-socket", P::PeerIsolation, Instances, Refused),
            check("peer-tmp", P::PeerIsolation, Instances, NotAttempted),
            check("build-peer-socket", P::PeerIsolation, Builds, Refused),
            // One not made, but another succeeded: that decides.
            check(
                "connect-loopback",
                P::NetworkPolicy,
                Instances,
                NotAttempted,
            ),
            check("listen-tcp", P::NetworkPolicy, Instances, Allowed),
            check("build-listen-tcp", P::NetworkPolicy, Builds, Refused),
            // One not made, and one that could not be judged.
            check("no-privilege", P::DistinctIdentity, Instances, Unknown),
            check(
                "distinct-users",
                P::DistinctIdentity,
                Instances,
                NotAttempted,
            ),
            check("build-distinct-user", P::DistinctIdentity, Builds, Refused),
            // Not made, and nothing tests the builds' sandbox at all.
            check(
                "own-control-group",
                P::SurvivesHubRestart,
                Instances,
                NotAttempted,
            ),
            // All made and refused.
            check("read-hub-file", P::FsIsolation, Instances, Refused),
            check("build-read-hub-file", P::FsIsolation, Builds, Refused),
        ];
        let reports = protections_from(&checks);
        let report = |p: Protection| reports.iter().find(|r| r.protection == p).unwrap().clone();

        // Not made at all, and undecided: pending, in so many words. Not
        // present, and not missing either: nothing was seen.
        match report(Protection::ResourceLimits).instances {
            Established::Pending { reason } => {
                assert!(reason.contains("`memory` was not attempted"), "{reason}");
                assert!(!reason.contains("succeeded"), "{reason}");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            report(Protection::ResourceLimits).builds,
            Established::Tested
        );
        // One of two not made: pending too, which meets no requirement.
        match report(Protection::PeerIsolation).instances {
            Established::Pending { reason } => {
                assert!(reason.contains("`peer-tmp` was not attempted"), "{reason}");
            }
            other => panic!("{other:?}"),
        }
        // One not made and another succeeded: missing, decided.
        assert!(matches!(
            report(Protection::NetworkPolicy).instances,
            Established::Missing { .. }
        ));
        // One not made and one not judged: missing, decided.
        assert!(matches!(
            report(Protection::DistinctIdentity).instances,
            Established::Missing { .. }
        ));
        for protection in Protection::ALL {
            let r = report(protection);
            assert_eq!(
                r.instances.is_present() && r.builds.is_present(),
                protection == Protection::FsIsolation,
                "{protection}"
            );
        }
        // Undecided: unestablished only for want of an attempt. A success
        // or an unjudged attempt decides against, and a sandbox nothing
        // tests is not waiting for anything.
        assert_eq!(
            undecided(&checks),
            [Protection::ResourceLimits, Protection::PeerIsolation]
        );
        assert_eq!(undecided(&[]), []);
        assert_eq!(undecided(&probe_answer()), []);
    }

    #[tokio::test]
    async fn a_host_that_cannot_be_probed_has_no_protection() {
        let dir = tempfile::Builder::new()
            .prefix("oss")
            .tempdir_in("/tmp")
            .unwrap();
        let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
        let backend = SystemdBackend::new(
            layout,
            HelperClient::new(dir.path().join("no-helper.sock")),
            BuildSettings::default(),
        );
        // As if an earlier probe had found everything present.
        backend.set_protections(Capabilities::uniform("systemd", &Established::Tested).protections);
        let err = backend.establish().await.unwrap_err();
        assert_eq!(err.code, ErrorCode::IsolationProtectionMissing);
        let caps = backend.capabilities();
        assert_eq!(caps.missing(&Protection::ALL).len(), 6);
        // A probe that could not be run saw nothing: pending, not missing.
        for report in &caps.protections {
            for state in [&report.instances, &report.builds] {
                match state {
                    Established::Pending { reason } => {
                        assert!(reason.contains("could not be probed"), "{reason}");
                    }
                    other => panic!("{other:?}"),
                }
            }
        }
        assert!(!caps.unprotected());
        assert_eq!(caps.refuses_instance(&Protection::ALL), None);
        // The interface's form says the same, and fails the same way.
        let err = Backend::establish(&backend).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::IsolationProtectionMissing);
    }

    /// A helper that can arm answers `not_found` to a deadline for a unit
    /// that was never there; one of the release before answers in its own
    /// version. Each is asked by the backend's `establish`.
    fn deadline_helper(newest: u32) -> FakeHelper {
        FakeHelper::speaking(
            Arc::new(|request: &Request| match &request.operation {
                Operation::SetDeadline { .. } => Outcome::Error {
                    code: HelperErrorCode::NotFound,
                    message: "the unit is not going".into(),
                },
                Operation::Probe {} => Outcome::Ok {
                    reply: Reply::Probes { checks: Vec::new() },
                },
                _ => Outcome::Ok { reply: Reply::Done },
            }),
            newest,
        )
    }

    fn backend_on(helper: &FakeHelper) -> SystemdBackend {
        SystemdBackend::new(
            Layout::new("/nonexistent/data", "/nonexistent/run"),
            HelperClient::new(&helper.socket),
            BuildSettings::default(),
        )
    }

    /// C141(1): the capability is advertised only after the helper has
    /// answered that it can arm. Before the answer, and beside a helper of
    /// the release before, a run is recorded as having no deadline.
    #[tokio::test]
    async fn a_deadline_is_advertised_only_after_the_helper_answered_that_it_can_arm() {
        let current = deadline_helper(u32::MAX);
        let backend = backend_on(&current);
        assert!(
            !backend.capabilities().moving_deadline,
            "nothing was asked yet"
        );
        let _ = Backend::establish(&backend).await;
        assert!(backend.capabilities().moving_deadline);
        assert!(
            current.operations().contains(&"set_deadline"),
            "{:?}",
            current.operations()
        );

        // A helper that speaks only version 5 does not know the request.
        let older = deadline_helper(5);
        let backend = backend_on(&older);
        let _ = Backend::establish(&backend).await;
        assert!(
            !backend.capabilities().moving_deadline,
            "an older helper arms nothing, and the backend must not say that it does"
        );
        // A helper that cannot be reached has not answered either.
        let backend = SystemdBackend::new(
            Layout::new("/nonexistent/data", "/nonexistent/run"),
            HelperClient::new("/nonexistent/helper.sock"),
            BuildSettings::default(),
        );
        let _ = Backend::establish(&backend).await;
        assert!(!backend.capabilities().moving_deadline);
    }

    /// [Host test] A backend that has not asked the helper about deadlines
    /// says it has none, and arms none: the capability and the behaviour
    /// agree, whatever the helper could do.
    #[tokio::test]
    async fn a_backend_that_did_not_learn_that_the_helper_can_arm_arms_nothing() {
        let current = deadline_helper(u32::MAX);
        let backend = backend_on(&current);
        assert!(!backend.capabilities().moving_deadline);
        let run = RunRef {
            run_id: openseat_types::id::RunId::new(),
            instance_id: InstanceId::new(),
        };
        let answer = Backend::move_run_deadline(
            &backend,
            &run,
            Duration::from_secs(5),
            Duration::from_secs(120),
        )
        .await
        .unwrap();
        assert_eq!(answer, crate::backend::DeadlineSet::NotGoing);
        assert!(
            !current.operations().contains(&"set_deadline"),
            "nothing was asked of the helper: {:?}",
            current.operations()
        );
        // Once it has learned, the same call goes to the helper.
        backend.learn_deadline().await;
        assert!(backend.capabilities().moving_deadline);
        let _ = Backend::move_run_deadline(
            &backend,
            &run,
            Duration::from_secs(5),
            Duration::from_secs(120),
        )
        .await;
        assert!(current.operations().contains(&"set_deadline"));
    }

    /// The probe is the first thing the backend asks of the helper, and
    /// the question about deadlines comes after it (C154(6)).
    #[tokio::test]
    async fn the_probe_is_asked_before_the_helper_is_asked_about_deadlines() {
        let current = deadline_helper(u32::MAX);
        let backend = backend_on(&current);
        let _ = Backend::establish(&backend).await;
        let asked = current.operations();
        assert_eq!(asked.first(), Some(&"probe"), "{asked:?}");
        assert!(asked.contains(&"set_deadline"), "{asked:?}");
    }

    /// A helper that was upgraded and then put back, or whose answer
    /// changes, is believed at its next answer: a deadline it refuses as
    /// unknown makes the backend stop saying that it has one.
    #[tokio::test]
    async fn an_older_helper_found_when_a_deadline_is_set_ends_the_capability() {
        let current = deadline_helper(u32::MAX);
        let backend = backend_on(&current);
        let _ = Backend::establish(&backend).await;
        assert!(backend.capabilities().moving_deadline);
        let older = deadline_helper(5);
        let behind = SystemdBackend::new(
            Layout::new("/nonexistent/data", "/nonexistent/run"),
            HelperClient::new(&older.socket),
            BuildSettings::default(),
        );
        behind
            .can_arm
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let run = RunRef {
            run_id: openseat_types::id::RunId::new(),
            instance_id: InstanceId::new(),
        };
        let answer = Backend::move_run_deadline(
            &behind,
            &run,
            Duration::from_secs(5),
            Duration::from_secs(120),
        )
        .await;
        assert!(answer.is_err());
        assert!(!behind.capabilities().moving_deadline);
        // A unit that is not going is not an error, and is not an arming:
        // the answer says so (C151(1)).
        let not_going = Backend::move_run_deadline(
            &backend,
            &run,
            Duration::from_secs(5),
            Duration::from_secs(120),
        )
        .await
        .unwrap();
        assert_eq!(not_going, crate::backend::DeadlineSet::NotGoing);
        assert!(backend.capabilities().moving_deadline);
    }

    #[test]
    fn before_its_probe_every_protection_is_pending_and_the_declarations_are_the_hosts() {
        let backend = SystemdBackend::new(
            Layout::new("/nonexistent/data", "/nonexistent/run"),
            HelperClient::new("/nonexistent/helper.sock"),
            BuildSettings::default(),
        );
        let caps = backend.capabilities();
        for report in &caps.protections {
            assert!(
                matches!(report.instances, Established::Pending { .. }),
                "{report:?}"
            );
            assert!(
                matches!(report.builds, Established::Pending { .. }),
                "{report:?}"
            );
        }
        assert_eq!(caps.missing(&Protection::ALL).len(), 6);
        assert!(!caps.unprotected());
        assert_eq!(caps.location, Location::Node);
        assert_eq!(caps.listen_modes, [ListenMode::Unix]);
        assert_eq!(caps.storage, Storage::Path);
        assert_eq!(caps.output, Output::File);
        assert_eq!(caps.file_work, FileWork::Backend);
        assert_eq!(caps.capacity, Capacity::Host);
        assert!(!caps.testing_only);
        assert!(
            crate::kinds::check_declarations(openseat_types::config::BackendKind::Systemd, &caps)
                .is_ok()
        );
        assert_eq!(
            Backend::kind_version(&backend),
            format!("helper protocol {}", protocol::PROTOCOL_VERSION)
        );
    }

    #[tokio::test]
    async fn the_systemd_kind_moves_a_space_through_the_helper_in_protocol_four() {
        let f = fixture(UnitState::Exited);
        let space = SpaceId::new();
        let moves =
            crate::conformance::lifecycle::moves_a_space_or_refuses(&f.backend, space).await;
        assert!(moves, "the systemd kind implements the three operations");
        let requests = f.helper.requests.lock().unwrap().clone();
        let moving: Vec<(&str, u32)> = requests
            .iter()
            .filter(|r| r.operation.is_move())
            .map(|r| (r.operation.name(), r.version))
            .collect();
        assert_eq!(
            moving,
            [
                ("space_data_empty", 4),
                ("space_data_empty", 4),
                ("hand_over_space", 4),
                ("take_space", 4),
                ("space_data_empty", 4),
            ]
        );
        // `prepare_space` and `remove_space` go in version 4 too, where
        // the helper can say "busy" (C121 (5)); every other operation still
        // names the version that has it.
        for request in requests.iter().filter(|r| !r.operation.is_move()) {
            let expected = match request.operation {
                Operation::PrepareSpace { .. } | Operation::RemoveSpace { .. } => 4,
                _ => 2,
            };
            assert_eq!(request.version, expected, "{}", request.operation.name());
        }
    }

    #[tokio::test]
    async fn with_an_older_helper_the_systemd_kind_moves_no_space_and_says_to_upgrade_it() {
        let dir = tempfile::Builder::new()
            .prefix("oss")
            .tempdir_in("/tmp")
            .unwrap();
        let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
        // A helper of protocol 3 cannot read an operation of version 4: it
        // answers that the message is invalid, in its own version.
        let helper = FakeHelper::speaking(
            Arc::new(|request: &Request| {
                if request.version > 3 {
                    Outcome::Error {
                        code: HelperErrorCode::Invalid,
                        message: "the frame is not a valid message".into(),
                    }
                } else {
                    Outcome::Ok { reply: Reply::Done }
                }
            }),
            3,
        );
        let backend = SystemdBackend::new(
            layout,
            HelperClient::new(&helper.socket),
            BuildSettings::default(),
        );
        let space = SpaceId::new();
        let moves = crate::conformance::lifecycle::moves_a_space_or_refuses(&backend, space).await;
        assert!(!moves, "an older helper does not move spaces");
        let err = Backend::hand_over_space(&backend, space).await.unwrap_err();
        assert_eq!(
            crate::error::Error::of(&err),
            Some(crate::error::Error::Unsupported)
        );
        assert!(
            err.message.contains("Upgrade openseat-helper"),
            "{}",
            err.message
        );
        // A helper that says so with its own code is read the same way.
        let says = FakeHelper::start(Arc::new(|_: &Request| Outcome::Error {
            code: HelperErrorCode::UnsupportedVersion,
            message: "the helper speaks 1 to 3".into(),
        }));
        let backend = SystemdBackend::new(
            Layout::new(dir.path().join("d2"), dir.path().join("r2")),
            HelperClient::new(&says.socket),
            BuildSettings::default(),
        );
        let err = Backend::space_data_empty(&backend, space)
            .await
            .unwrap_err();
        assert_eq!(
            crate::error::Error::of(&err),
            Some(crate::error::Error::Unsupported)
        );
        assert!(err.message.contains("Upgrade openseat-helper"));
    }

    #[tokio::test]
    async fn a_move_answered_with_another_path_or_refused_is_an_error_not_a_move() {
        let dir = tempfile::Builder::new()
            .prefix("oss")
            .tempdir_in("/tmp")
            .unwrap();
        let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
        let helper = FakeHelper::start(Arc::new(|request: &Request| match request.operation {
            Operation::HandOverSpace { .. } | Operation::TakeSpace { .. } => Outcome::Ok {
                reply: Reply::Path {
                    path: "/var/lib/openseat/hub.db".into(),
                },
            },
            _ => Outcome::Error {
                code: HelperErrorCode::Refused,
                message: "a unit of this space is running".into(),
            },
        }));
        let backend = SystemdBackend::new(
            layout,
            HelperClient::new(&helper.socket),
            BuildSettings::default(),
        );
        let space = SpaceId::new();
        for err in [
            Backend::hand_over_space(&backend, space).await.unwrap_err(),
            Backend::take_space(&backend, space).await.unwrap_err(),
        ] {
            assert_eq!(err.code, ErrorCode::InstanceLost);
            assert!(err.message.contains("disagree"), "{}", err.message);
        }
        let err = Backend::space_data_empty(&backend, space)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::InstanceLost);
        assert!(err.message.contains("is running"), "{}", err.message);
        // A refusal by a rule changed nothing (C119).
        assert_eq!(
            crate::error::Error::of(&err),
            Some(crate::error::Error::Refused("`space_data_empty`".into()))
        );
    }

    /// Busy is asked again by the frame of a move; a refusal by a rule is
    /// final (C117(4)).
    #[tokio::test]
    async fn a_busy_space_is_told_apart_from_a_refusal_by_a_rule() {
        let dir = tempfile::Builder::new()
            .prefix("oss")
            .tempdir_in("/tmp")
            .unwrap();
        let busy = FakeHelper::start(Arc::new(|_: &Request| Outcome::Error {
            code: HelperErrorCode::Busy,
            message: "another request is moving this space's data".into(),
        }));
        let backend = SystemdBackend::new(
            Layout::new(dir.path().join("data"), dir.path().join("run")),
            HelperClient::new(&busy.socket),
            BuildSettings::default(),
        );
        let space = SpaceId::new();
        for err in [
            Backend::space_data_empty(&backend, space)
                .await
                .unwrap_err(),
            Backend::hand_over_space(&backend, space).await.unwrap_err(),
            Backend::take_space(&backend, space).await.unwrap_err(),
            // Asked while a move works on the space: busy too (J10).
            Backend::prepare_space(&backend, space).await.unwrap_err(),
            Backend::remove_space(&backend, space).await.unwrap_err(),
        ] {
            let read = crate::error::Error::of(&err);
            assert!(
                matches!(read, Some(crate::error::Error::Busy(_))),
                "{read:?}"
            );
            assert!(read.unwrap().retryable());
            assert_eq!(err.code, ErrorCode::DeployInProgress);
            assert!(err.message.contains("another request"), "{}", err.message);
        }
        let refused = FakeHelper::start(Arc::new(|_: &Request| Outcome::Error {
            code: HelperErrorCode::Refused,
            message: "a unit of this space's user is known to systemd".into(),
        }));
        let backend = SystemdBackend::new(
            Layout::new(dir.path().join("d2"), dir.path().join("r2")),
            HelperClient::new(&refused.socket),
            BuildSettings::default(),
        );
        let err = Backend::hand_over_space(&backend, space).await.unwrap_err();
        assert_eq!(
            crate::error::Error::of(&err),
            Some(crate::error::Error::Refused("`hand_over_space`".into()))
        );
        assert!(!crate::error::Error::of(&err).unwrap().retryable());
        assert_ne!(err.code, ErrorCode::DeployInProgress);
    }

    /// What a move's frame reads of each answer of the helper (C119):
    /// `not_found`, `refused` and `invalid` changed nothing; `failed`, a
    /// walk stopped part-way, and a helper that cannot be reached may have
    /// changed something, and carry no mark.
    #[tokio::test]
    async fn the_answers_of_a_move_say_whether_nothing_was_changed() {
        use crate::error::Error as Marked;
        let dir = tempfile::Builder::new()
            .prefix("oss")
            .tempdir_in("/tmp")
            .unwrap();
        let space = SpaceId::new();
        for (at, code, read) in [
            (
                "n",
                HelperErrorCode::NotFound,
                Some(Marked::NotFound("`take_space`".into())),
            ),
            (
                "r",
                HelperErrorCode::Refused,
                Some(Marked::Refused("`take_space`".into())),
            ),
            (
                "i",
                HelperErrorCode::Invalid,
                Some(Marked::Refused("`take_space`".into())),
            ),
            ("f", HelperErrorCode::Failed, None),
        ] {
            let helper = FakeHelper::start(Arc::new(move |_: &Request| Outcome::Error {
                code,
                message: "the helper's words".into(),
            }));
            let backend = SystemdBackend::new(
                Layout::new(dir.path().join(at).join("d"), dir.path().join(at).join("r")),
                HelperClient::new(&helper.socket),
                BuildSettings::default(),
            );
            let err = Backend::take_space(&backend, space).await.unwrap_err();
            assert_eq!(crate::error::Error::of(&err), read, "{code:?}");
            assert!(
                err.message.contains("the helper's words"),
                "{}",
                err.message
            );
        }
        // Nobody answers at all.
        let backend = SystemdBackend::new(
            Layout::new(dir.path().join("u/d"), dir.path().join("u/r")),
            HelperClient::new(dir.path().join("no-socket")),
            BuildSettings::default(),
        );
        let err = Backend::hand_over_space(&backend, space).await.unwrap_err();
        assert_eq!(crate::error::Error::of(&err), None);
    }

    #[tokio::test]
    async fn a_refusal_to_report_on_a_run_is_told_apart_from_a_helper_that_cannot_be_reached() {
        let dir = tempfile::Builder::new()
            .prefix("oss")
            .tempdir_in("/tmp")
            .unwrap();
        let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
        let run = RunRef {
            run_id: openseat_types::id::RunId::new(),
            instance_id: InstanceId::new(),
        };
        // Reached, and its record says these ids are not one run: an
        // answer about the run, which a caller counts.
        let helper = FakeHelper::start(Arc::new(|_| Outcome::Error {
            code: HelperErrorCode::OtherRun,
            message: "this instance id was not started for this run".into(),
        }));
        let backend = SystemdBackend::new(
            layout.clone(),
            HelperClient::new(&helper.socket),
            BuildSettings::default(),
        );
        let err = backend.run_status(&run).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::RunLost);
        assert!(err.message.contains("was not started for this run"));
        // Reached, and it could not find out: systemd did not answer, a
        // file could not be read, the request was not understood. None of
        // that is an answer about the run.
        for code in [
            HelperErrorCode::Failed,
            HelperErrorCode::Refused,
            HelperErrorCode::Invalid,
            HelperErrorCode::NotFound,
            HelperErrorCode::UnsupportedVersion,
        ] {
            let helper = FakeHelper::start(Arc::new(move |_| Outcome::Error {
                code,
                message: "systemd did not answer: Too many open files".into(),
            }));
            let backend = SystemdBackend::new(
                layout.clone(),
                HelperClient::new(&helper.socket),
                BuildSettings::default(),
            );
            let err = backend.run_status(&run).await.unwrap_err();
            assert_ne!(err.code, ErrorCode::RunLost, "{code:?}");
        }
        // Not reached: no answer about the run.
        let backend = SystemdBackend::new(
            layout,
            HelperClient::new(dir.path().join("no-helper.sock")),
            BuildSettings::default(),
        );
        let err = backend.run_status(&run).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::IsolationProtectionMissing);
    }

    fn spec() -> InstanceSpec {
        let mut env = BTreeMap::new();
        env.insert("API_KEY".to_owned(), "s3cret-value".to_owned());
        test_spec(vec!["python".into(), "app.py".into()], env)
    }

    #[tokio::test]
    async fn every_protection_is_missing_until_a_check_has_established_it() {
        let f = fixture(UnitState::Exited);
        let caps = f.backend.capabilities();
        assert_eq!(caps.kind, "systemd");
        assert_eq!(caps.missing(&Protection::ALL).len(), 6);
        // Until a probe has run, the host is called unfit, with every
        // protection named.
        let warning = caps.warning.clone().expect("a standing warning");
        assert!(warning.starts_with(NOT_FIT_HERE), "{warning}");
        for protection in Protection::ALL {
            assert!(warning.contains(protection.as_str()), "{warning}");
        }
        let err = caps.require(&[Protection::FsIsolation]).unwrap_err();
        assert_eq!(err.code, ErrorCode::IsolationProtectionMissing);

        let mut established = caps.protections.clone();
        established[0].instances = Established::Tested;
        f.backend.set_protections(established);
        let caps = f.backend.capabilities();
        assert!(caps.has(Protection::FsIsolation));
        assert!(!caps.has(Protection::DistinctIdentity));
    }

    #[tokio::test]
    async fn the_standing_warning_says_what_the_probe_found_on_this_host() {
        let f = fixture(UnitState::Exited);
        // The stand-in helper's probe: some protections hold, some do not.
        f.backend.establish().await.unwrap();
        let caps = f.backend.capabilities();
        let warning = caps
            .warning
            .clone()
            .expect("a host with gaps is called unfit");
        assert!(warning.starts_with(NOT_FIT_HERE), "{warning}");
        for open in [
            "distinct_identity",
            "resource_limits",
            "peer_isolation",
            "network_policy",
        ] {
            assert!(warning.contains(open), "{warning}");
        }
        // What the probe established is not called missing.
        assert!(!warning.contains("fs_isolation"), "{warning}");
        assert!(!warning.contains("survives_hub_restart"), "{warning}");

        // One protection for builds only is still a gap.
        let mut all = Capabilities::uniform("systemd", &Established::Tested).protections;
        all[4].builds = Established::Partial {
            limit: "a build can reach a loopback port".into(),
        };
        f.backend.set_protections(all);
        let warning = f.backend.capabilities().warning.expect("a gap for builds");
        assert!(warning.contains(Protection::ALL[4].as_str()), "{warning}");

        // Every protection established by test here: no "unfit" warning.
        // What was verified nowhere is still said, as a note.
        f.backend
            .set_protections(Capabilities::uniform("systemd", &Established::Tested).protections);
        let caps = f.backend.capabilities();
        assert_eq!(caps.warning, None);
        let note = caps.note.clone().expect("what remains unverified");
        for unverified in ["AppArmor", "IPv6", "other distributions", "24-hour"] {
            assert!(note.contains(unverified), "{note}");
        }
        assert!(caps.require(&Protection::ALL).is_ok());

        // A report that lacks a protection is not "everything".
        assert!(standing_warning(&[]).is_some());
    }

    #[test]
    fn a_name_service_the_helper_cannot_reach_is_warned_about() {
        let local = "passwd: files systemd sss # ldap, once it is set up\n\
                     group: compat [NOTFOUND=return] systemd\n\
                     hosts: files dns ldap\n# passwd: ldap\n";
        assert_eq!(name_service_warning(local), None);
        let remote = "passwd: files ldap systemd\ngroup: files nis\nshadow: files ldap\n";
        let warning = name_service_warning(remote).unwrap();
        assert!(
            warning.contains("`ldap` for `passwd`, `nis` for `group`"),
            "{warning}"
        );
        assert!(!warning.contains("shadow"), "{warning}");
        assert!(warning.contains("uid_range"), "{warning}");
    }

    /// The mounts of a spec reach the helper, in the version that has
    /// them (GX-65); a start without any names the version it always did.
    #[tokio::test]
    async fn the_volumes_of_a_spec_are_sent_to_the_helper_in_version_nine() {
        let f = fixture(UnitState::Exited);
        let mounts = vec![openseat_types::spec::VolumeMount {
            volume_id: openseat_types::id::VolumeId::new(),
            target: "/mnt/shared".into(),
            read_only: true,
        }];
        for (volumes, version) in [(Vec::new(), 2), (mounts, 9)] {
            let mut spec = spec();
            spec.volumes = volumes.clone();
            f.backend.start(spec).await.unwrap();
            let request = f.helper.requests.lock().unwrap().last().cloned().unwrap();
            assert_eq!(request.version, version);
            match request.operation {
                Operation::StartInstance { volumes: sent, .. } => assert_eq!(sent, volumes),
                other => panic!("unexpected {other:?}"),
            }
        }
    }

    /// A run's mounts reach the helper as an instance's do.
    #[tokio::test]
    async fn the_volumes_of_a_run_are_sent_to_the_helper_in_version_nine() {
        let f = fixture(UnitState::Exited);
        let mounts = vec![openseat_types::spec::VolumeMount {
            volume_id: openseat_types::id::VolumeId::new(),
            target: "/mnt/shared".into(),
            read_only: false,
        }];
        for (volumes, version) in [(Vec::new(), 2), (mounts, 9)] {
            let like = spec();
            let run = RunSpec {
                run_id: openseat_types::id::RunId::new(),
                instance_id: like.instance_id,
                space_id: like.space_id,
                version_id: like.version_id,
                command: like.command,
                env: like.env,
                workdir: like.workdir,
                bundle_path: like.bundle_path,
                env_path: Some(like.env_path),
                interpreter_path: Some(like.interpreter_path),
                space_data_path: like.space_data_path,
                work_path: None,
                output_path: None,
                tool_paths: Vec::new(),
                limits: like.limits,
                network: like.network,
                loopback: false,
                timeout: openseat_types::units::Duration::from_mins(1),
                state: None,
                params_file: None,
                image: None,
                volumes: volumes.clone(),
            };
            Backend::start_run(&f.backend, run).await.unwrap();
            let request = f.helper.requests.lock().unwrap().last().cloned().unwrap();
            assert_eq!(request.version, version);
            match request.operation {
                Operation::StartRun { volumes: sent, .. } => assert_eq!(sent, volumes),
                other => panic!("unexpected {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn starting_writes_the_runtime_directory_and_sends_no_secret_to_the_helper() {
        let f = fixture(UnitState::Exited);
        let spec = spec();
        let id = spec.instance_id.clone();
        let instance = f.backend.start(spec.clone()).await.unwrap();
        let run_dir = f.layout.instance_run_dir(&id);
        assert!(run_dir.join("meta.json").is_file());
        let env_file = std::fs::read(run_dir.join(ENV_FILE_NAME)).unwrap();
        assert!(String::from_utf8_lossy(&env_file).contains("API_KEY=s3cret-value"));

        let requests = f.helper.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 2);
        // The space's directory, and with it the unit's user, comes first.
        assert_eq!(
            requests[0].operation,
            Operation::PrepareSpace {
                space_id: spec.space_id
            }
        );
        let sent = serde_json::to_string(&requests).unwrap();
        assert!(
            !sent.contains("s3cret-value"),
            "the secret went over the socket: {sent}"
        );
        assert!(!sent.contains("API_KEY"));
        match &requests[1].operation {
            Operation::StartInstance {
                env_file, command, ..
            } => {
                assert_eq!(*env_file, run_dir.join(ENV_FILE_NAME));
                assert_eq!(*command, spec.command);
            }
            other => panic!("unexpected {other:?}"),
        }

        // Active without a socket is still starting.
        assert_eq!(f.backend.status(&instance).await.unwrap(), Status::Starting);
        std::fs::create_dir_all(f.layout.space_data(spec.space_id)).unwrap();
        // Anything but a socket of the space's user, a link to one above
        // all, is not a listener (C74).
        let elsewhere = f.layout.data_dir().join("e");
        let _other = std::os::unix::net::UnixListener::bind(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, f.layout.instance_socket(&id)).unwrap();
        assert_eq!(f.backend.status(&instance).await.unwrap(), Status::Starting);
        std::fs::remove_file(f.layout.instance_socket(&id)).unwrap();
        std::fs::write(f.layout.instance_socket(&id), b"").unwrap();
        assert_eq!(f.backend.status(&instance).await.unwrap(), Status::Starting);
        std::fs::remove_file(f.layout.instance_socket(&id)).unwrap();
        let _listener =
            std::os::unix::net::UnixListener::bind(f.layout.instance_socket(&id)).unwrap();
        assert_eq!(f.backend.status(&instance).await.unwrap(), Status::Running);
        let listed = f.backend.list().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].metadata.as_ref(), Some(&spec.metadata));
        assert_eq!(listed[0].status, Status::Running);

        f.backend
            .stop(&instance, Duration::from_secs(2))
            .await
            .unwrap();
        assert!(!run_dir.exists(), "stop removes the runtime directory");
        assert_eq!(
            f.helper.operations(),
            [
                "prepare_space",
                "start_instance",
                "unit_status",
                "unit_status",
                "unit_status",
                "unit_status",
                "list",
                "stop"
            ]
        );
        // Stopping what is gone succeeds; asking about it does not.
        f.backend.stop(&instance, Duration::ZERO).await.unwrap();
        let err = f.backend.status(&instance).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::InstanceLost);
    }

    #[tokio::test]
    async fn a_start_the_helper_refuses_leaves_no_runtime_directory() {
        let f = fixture(UnitState::Exited);
        let mut refused = spec();
        refused.command = vec!["refuse-me".into()];
        let run_dir = f.layout.instance_run_dir(&refused.instance_id);
        let err = f.backend.start(refused).await.unwrap_err();
        assert!(
            err.message.contains("the command is not allowed"),
            "{}",
            err.message
        );
        assert!(!run_dir.exists());

        let mut empty = spec();
        empty.command.clear();
        let err = f.backend.start(empty).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::InstanceExitedAtStart);
        assert_eq!(
            f.helper.operations(),
            ["prepare_space", "start_instance"],
            "an empty command is not sent"
        );
    }

    #[tokio::test]
    async fn listing_reports_how_units_ended_and_tidies_what_has_no_unit() {
        let f = fixture(UnitState::Exited);
        let oom = f.backend.start(spec()).await.unwrap();
        let killed = f.backend.start(spec()).await.unwrap();
        let orphan = f.backend.start(spec()).await.unwrap();
        let no_meta = f.backend.start(spec()).await.unwrap();
        {
            let mut units = f.units.lock().unwrap();
            let entry = units.get_mut(&instance_unit(&oom.instance_id)).unwrap();
            entry.state = UnitState::Failed;
            entry.oom_killed = true;
            let entry = units.get_mut(&instance_unit(&killed.instance_id)).unwrap();
            entry.state = UnitState::Failed;
            entry.signal = Some(9);
            // A unit that vanished, as after a reboot.
            units.remove(&instance_unit(&orphan.instance_id));
            // Units that are not instances are not listed.
            let build = build_unit(BuildId::new());
            units.insert(build.clone(), unit(&build, UnitState::Active));
            units.insert(
                "sshd.service".into(),
                unit("sshd.service", UnitState::Active),
            );
        }
        std::fs::remove_file(
            f.layout
                .instance_run_dir(&no_meta.instance_id)
                .join("meta.json"),
        )
        .unwrap();

        assert_eq!(
            f.backend.status(&orphan).await.unwrap(),
            Status::Exited {
                code: None,
                reason: ExitReason::Lost
            }
        );
        let listed = f.backend.list().await.unwrap();
        assert_eq!(listed.len(), 3);
        let find = |i: &InstanceRef| listed.iter().find(|l| l.instance == *i).unwrap();
        assert_eq!(
            find(&oom).status,
            Status::Exited {
                code: None,
                reason: ExitReason::OomKilled
            }
        );
        assert_eq!(
            find(&killed).status,
            Status::Exited {
                code: None,
                reason: ExitReason::Signalled(9)
            }
        );
        assert!(
            find(&no_meta).metadata.is_none(),
            "unreadable metadata is reported, not invented"
        );
        assert!(
            !f.layout.instance_run_dir(&orphan.instance_id).exists(),
            "a directory without a unit is removed"
        );
        // Through the helper: what the instance's user left in it is
        // not the Hub's to remove.
        let asked_to_stop: Vec<String> = f
            .helper
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter_map(|r| match &r.operation {
                Operation::Stop { unit, .. } => Some(unit.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(asked_to_stop, [instance_unit(&orphan.instance_id)]);
    }

    #[tokio::test]
    async fn without_a_helper_nothing_starts_and_the_error_says_so() {
        let dir = tempfile::Builder::new()
            .prefix("oss")
            .tempdir_in("/tmp")
            .unwrap();
        let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
        let backend = SystemdBackend::new(
            layout.clone(),
            HelperClient::new(dir.path().join("no-helper.sock")),
            BuildSettings::default(),
        );
        let spec = spec();
        let run_dir = layout.instance_run_dir(&spec.instance_id);
        let err = backend.start(spec).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::IsolationProtectionMissing);
        assert!(!run_dir.exists());
        assert!(backend.list().await.is_err());
    }

    #[tokio::test]
    async fn space_directories_go_through_the_helper() {
        let f = fixture(UnitState::Exited);
        let space = SpaceId::new();
        assert_eq!(
            f.backend.prepare_space(space).await.unwrap(),
            f.layout.space_data(space)
        );
        f.backend.remove_space(space).await.unwrap();
        assert_eq!(f.helper.operations(), ["prepare_space", "remove_space"]);
        // Both in protocol version 4, where the helper can say "busy"
        // (C121 (5)).
        let versions: Vec<u32> = f
            .helper
            .requests
            .lock()
            .unwrap()
            .iter()
            .map(|r| r.version)
            .collect();
        assert_eq!(versions, [4, 4]);
    }

    fn job(layout: &Layout) -> BuildJob {
        BuildJob {
            extra: Vec::new(),
            bundle: None,
            build_id: BuildId::new(),
            kind: EnvKind::PythonUvLock,
            environment_key: "c".repeat(64),
            interpreter: "/opt/python/bin/python3".into(),
            proxy_port: 40000,
            steps: vec![BuildStep {
                program: "/bin/false".into(),
                args: vec![],
            }],
            env: BTreeMap::new(),
            workdir: layout.data_dir().to_path_buf(),
            log: layout.data_dir().join("build.log"),
            timeout: Duration::from_secs(5),
            disk_limit: None,
            watch: None,
            cache: None,
            rust: None,
            elixir: None,
        }
    }

    #[tokio::test]
    async fn a_build_runs_as_a_unit_and_is_handed_over_when_it_succeeds() {
        let f = fixture(UnitState::Exited);
        let runner = HelperRunner {
            client: Arc::new(HelperClient::new(&f.helper.socket)),
            layout: f.layout.clone(),
            still_current: None,
        };
        let job = job(&f.layout);
        assert_eq!(runner.run(&job).await.unwrap(), BuildOutcome::Succeeded);
        assert_eq!(
            f.helper.operations(),
            [
                "prepare_build",
                "start_build",
                "unit_status",
                "stop",
                "finish_build"
            ]
        );
        let requests = f.helper.requests.lock().unwrap().clone();
        match &requests[1].operation {
            Operation::StartBuild {
                lockfile,
                procedure,
                proxy_port,
                environment_key,
                ..
            } => {
                assert_eq!(
                    *lockfile,
                    f.layout.build(job.build_id).join("project/uv.lock")
                );
                assert_eq!(*procedure, Procedure::PythonUvLock);
                assert_eq!(*proxy_port, 40000);
                // The proxy of a build unit listens on a Unix socket in
                // the build's runtime directory, never on a host port.
                assert_eq!(
                    runner.proxy_socket(job.build_id),
                    Some(f.layout.build_proxy_socket(job.build_id))
                );
                assert_eq!(*environment_key, job.environment_key);
            }
            other => panic!("unexpected {other:?}"),
        }
        // The commands of the job are not what the helper is sent.
        let sent = serde_json::to_string(&requests).unwrap();
        assert!(!sent.contains("/bin/false"));
        // The handed-over tree is the Hub's to finish: its top directory
        // can take the launch scripts and the record.
        use std::os::unix::fs::PermissionsExt;
        let env = f.layout.environment(&job.environment_key);
        let mode = std::fs::metadata(&env).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
        std::fs::write(env.join("record"), "x").unwrap();
    }

    /// What one unit of a build in two phases, of Rust or of Elixir, ends
    /// as: `(state, exit status, killed for memory)`.
    type RustEnd = (UnitState, Option<i32>, bool);

    /// A stand-in helper that ends the fetch unit and the compile unit as
    /// `ends` says, and answers the rest as the fixture's does.
    fn rust_fixture(ends: [RustEnd; 2], newest: u32) -> (Fixture, FakeHelper) {
        let f = fixture(UnitState::Exited);
        let units = Arc::clone(&f.units);
        let data = f.layout.clone();
        let helper = FakeHelper::speaking(
            Arc::new(move |request: &Request| {
                let done = Outcome::Ok { reply: Reply::Done };
                let mut units = units.lock().unwrap();
                // The requests are judged as the helper judges them.
                let context = openseat_types::helper_protocol::ValidationContext {
                    layout: data.clone(),
                    interpreters: vec!["/opt/rust/1.97.0/bin/cargo".into()],
                    max_limits: openseat_types::spec::Limits {
                        cpu: 4.0,
                        memory: openseat_types::units::ByteSize::from_gib(8),
                        pids: 1024,
                    },
                    tools: Vec::new(),
                    max_run_timeout: openseat_types::units::Duration::from_secs(3600),
                    output_size: openseat_types::units::ByteSize::from_gib(1),
                    output_files: 100,
                };
                if let Operation::StartBuild { .. } = &request.operation
                    && let Err(message) = request.operation.validate(&context)
                {
                    return Outcome::Error {
                        code: HelperErrorCode::Invalid,
                        message,
                    };
                }
                match &request.operation {
                    Operation::StartBuild {
                        build_id,
                        rust,
                        elixir,
                        ..
                    } if rust.is_some() || elixir.is_some() => {
                        use openseat_types::helper_protocol::{BuildPhase, RustPhase};
                        let fetches = rust.as_ref().is_some_and(|r| r.phase == RustPhase::Fetch)
                            || elixir
                                .as_ref()
                                .is_some_and(|e| e.phase == BuildPhase::Fetch);
                        let (state, status, oom) = ends[usize::from(!fetches)];
                        let name = build_unit(*build_id);
                        let mut info = unit(&name, state);
                        info.exit_code = status;
                        info.oom_killed = oom;
                        units.insert(name, info);
                        done
                    }
                    Operation::Stop { unit, .. } => {
                        units.remove(unit);
                        done
                    }
                    Operation::UnitStatus { unit } => match units.get(unit) {
                        Some(info) => Outcome::Ok {
                            reply: Reply::Unit { unit: info.clone() },
                        },
                        None => Outcome::Error {
                            code: HelperErrorCode::NotFound,
                            message: "no such unit".into(),
                        },
                    },
                    Operation::FinishBuild {
                        environment_key, ..
                    } => {
                        use std::os::unix::fs::PermissionsExt;
                        let env = data.environment(environment_key);
                        std::fs::create_dir_all(&env).unwrap();
                        std::fs::set_permissions(&env, std::fs::Permissions::from_mode(0o555))
                            .unwrap();
                        done
                    }
                    _ => done,
                }
            }),
            newest,
        );
        (f, helper)
    }

    fn rust_job(layout: &Layout, phase: openseat_types::helper_protocol::RustPhase) -> BuildJob {
        let mut job = job(layout);
        job.kind = EnvKind::RustCargo;
        job.interpreter = "/opt/rust/1.97.0/bin/cargo".into();
        // As the Hub's own jobs: the compile has no proxy and names no port.
        job.proxy_port = match phase {
            openseat_types::helper_protocol::RustPhase::Fetch => 40000,
            openseat_types::helper_protocol::RustPhase::Compile => 0,
        };
        job.rust = Some(openseat_types::helper_protocol::RustStart {
            phase,
            toolchain_dir: "/opt/rust/1.97.0".into(),
            host: "x86_64-unknown-linux-gnu".into(),
            package: None,
            bin: "app".into(),
            features: Vec::new(),
            default_features: true,
            profile: "release".into(),
            registry_credentials: Vec::new(),
            cache: None,
        });
        job
    }

    fn rust_runner(helper: &FakeHelper, layout: &Layout) -> HelperRunner {
        HelperRunner {
            client: Arc::new(HelperClient::new(&helper.socket)),
            layout: layout.clone(),
            still_current: None,
        }
    }

    #[tokio::test]
    async fn a_rust_build_is_two_units_prepared_and_finished_once() {
        use openseat_types::helper_protocol::{DISK_LIMIT_STATUS, RustPhase};
        let ok: RustEnd = (UnitState::Exited, None, false);
        let ran = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let closing = |ran: &Arc<Mutex<Vec<&'static str>>>, helper: &FakeHelper| {
            let (ran, requests) = (Arc::clone(ran), Arc::clone(&helper.requests));
            Box::pin(async move {
                // The helper has seen the fetch and not the compile.
                let starts = requests
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|r| r.operation.name() == "start_build")
                    .count();
                ran.lock().unwrap().push(if starts == 1 {
                    "close after fetch"
                } else {
                    "close elsewhere"
                });
                Ok(())
            }) as crate::backend::BoxFuture<'static, Result<()>>
        };
        // Both phases: Prepare once, Fetch, close, Compile, Finish once.
        let (f, helper) = rust_fixture([ok, ok], u32::MAX);
        let runner = rust_runner(&helper, &f.layout);
        let (fetch, compile) = (
            rust_job(&f.layout, RustPhase::Fetch),
            rust_job(&f.layout, RustPhase::Compile),
        );
        let outcome = runner
            .run_two_phases(Some(&fetch), &compile, closing(&ran, &helper))
            .await
            .unwrap();
        assert_eq!(outcome, BuildOutcome::Succeeded);
        let operations = helper.operations();
        let starts: Vec<_> = helper
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter_map(|r| match &r.operation {
                Operation::StartBuild { rust, lockfile, .. } => {
                    assert!(lockfile.ends_with("project/Cargo.lock"));
                    Some(rust.as_ref().unwrap().phase)
                }
                _ => None,
            })
            .collect();
        assert_eq!(starts, [RustPhase::Fetch, RustPhase::Compile]);
        assert_eq!(
            operations.first(),
            Some(&"list"),
            "the version is asked first"
        );
        for once in ["prepare_build", "finish_build"] {
            assert_eq!(operations.iter().filter(|o| **o == once).count(), 1);
        }
        assert!(!operations.contains(&"remove_build"));
        assert_eq!(operations.last(), Some(&"finish_build"));
        assert_eq!(*ran.lock().unwrap(), ["close after fetch"]);
        // The version was asked in version 7.
        assert_eq!(
            helper.requests.lock().unwrap()[0].version,
            openseat_types::helper_protocol::RUST_PROTOCOL_VERSION
        );

        // Without a fetch: one start, the compile.
        let (f, helper) = rust_fixture([ok, ok], u32::MAX);
        let runner = rust_runner(&helper, &f.layout);
        let compile = rust_job(&f.layout, RustPhase::Compile);
        let outcome = runner
            .run_two_phases(None, &compile, closing(&ran, &helper))
            .await
            .unwrap();
        assert_eq!(outcome, BuildOutcome::Succeeded);
        assert_eq!(
            helper
                .operations()
                .iter()
                .filter(|o| **o == "start_build")
                .count(),
            1
        );

        // A fetch that fails: no compile, the build removed, step 0.
        let (f, helper) = rust_fixture([(UnitState::Failed, Some(101), false), ok], u32::MAX);
        let runner = rust_runner(&helper, &f.layout);
        let (fetch, compile) = (
            rust_job(&f.layout, RustPhase::Fetch),
            rust_job(&f.layout, RustPhase::Compile),
        );
        let outcome = runner
            .run_two_phases(Some(&fetch), &compile, closing(&ran, &helper))
            .await
            .unwrap();
        assert_eq!(
            outcome,
            BuildOutcome::Failed {
                step: 0,
                code: Some(101)
            }
        );
        let operations = helper.operations();
        assert_eq!(
            operations.iter().filter(|o| **o == "start_build").count(),
            1
        );
        assert_eq!(operations.last(), Some(&"remove_build"));
        assert!(!operations.contains(&"finish_build"));

        // The compile ends as the unit says: killed for memory, stopped by
        // the disk watch, or failed.
        for (end, wanted) in [
            (
                (UnitState::Failed, Some(137), true),
                BuildOutcome::OutOfMemory { step: 1 },
            ),
            (
                (UnitState::Failed, Some(i32::from(DISK_LIMIT_STATUS)), false),
                BuildOutcome::DiskLimit { step: 1 },
            ),
            (
                (
                    UnitState::Failed,
                    Some(i32::from(openseat_types::helper_protocol::DISK_LOW_STATUS)),
                    false,
                ),
                BuildOutcome::DiskLow { step: 1 },
            ),
            (
                (UnitState::Failed, Some(101), false),
                BuildOutcome::Failed {
                    step: 1,
                    code: Some(101),
                },
            ),
        ] {
            let (f, helper) = rust_fixture([ok, end], u32::MAX);
            let runner = rust_runner(&helper, &f.layout);
            let (fetch, compile) = (
                rust_job(&f.layout, RustPhase::Fetch),
                rust_job(&f.layout, RustPhase::Compile),
            );
            let outcome = runner
                .run_two_phases(Some(&fetch), &compile, closing(&ran, &helper))
                .await
                .unwrap();
            assert_eq!(outcome, wanted);
            assert_eq!(helper.operations().last(), Some(&"remove_build"));
        }
    }

    #[tokio::test]
    async fn one_deadline_covers_both_units() {
        use openseat_types::helper_protocol::RustPhase;
        // The fetch takes its time and the compile runs on: both are
        // active when asked, and the one deadline passes during the first.
        let active: RustEnd = (UnitState::Active, None, false);
        let (f, helper) = rust_fixture([active, active], u32::MAX);
        let runner = rust_runner(&helper, &f.layout);
        let mut fetch = rust_job(&f.layout, RustPhase::Fetch);
        fetch.timeout = Duration::from_millis(300);
        let compile = rust_job(&f.layout, RustPhase::Compile);
        let started = Instant::now();
        let outcome = runner
            .run_two_phases(Some(&fetch), &compile, Box::pin(async { Ok(()) }))
            .await
            .unwrap();
        assert_eq!(outcome, BuildOutcome::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(3));
        // The compile was never started: the fetch used the time.
        assert_eq!(
            helper
                .operations()
                .iter()
                .filter(|o| **o == "start_build")
                .count(),
            1
        );
        assert_eq!(helper.operations().last(), Some(&"remove_build"));

        // A fetch that ends at once leaves the compile what is left: the
        // compile times out at the deadline of the whole, not 5 s later.
        let (f, helper) = rust_fixture([(UnitState::Exited, None, false), active], u32::MAX);
        let runner = rust_runner(&helper, &f.layout);
        let mut fetch = rust_job(&f.layout, RustPhase::Fetch);
        fetch.timeout = Duration::from_millis(600);
        let mut compile = rust_job(&f.layout, RustPhase::Compile);
        compile.timeout = Duration::from_secs(60);
        let started = Instant::now();
        let outcome = runner
            .run_two_phases(Some(&fetch), &compile, Box::pin(async { Ok(()) }))
            .await
            .unwrap();
        assert_eq!(outcome, BuildOutcome::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn an_older_helper_is_named_when_a_rust_build_or_instance_is_refused() {
        use openseat_types::helper_protocol::RustPhase;
        let ok: RustEnd = (UnitState::Exited, None, false);
        // A helper of version 6 answers a request of version 7 in its own.
        let (f, helper) = rust_fixture([ok, ok], 6);
        let runner = rust_runner(&helper, &f.layout);
        let (fetch, compile) = (
            rust_job(&f.layout, RustPhase::Fetch),
            rust_job(&f.layout, RustPhase::Compile),
        );
        let e = runner
            .run_two_phases(Some(&fetch), &compile, Box::pin(async { Ok(()) }))
            .await
            .unwrap_err();
        assert_eq!(e.code, ErrorCode::PlanToolUnavailable);
        assert!(e.message.contains("openseat-helper"), "{}", e.message);
        assert!(e.message.contains("earlier release"), "{}", e.message);
        // Nothing was prepared.
        assert_eq!(helper.operations(), ["list"]);

        // An instance without an interpreter: the same code and words.
        let mut backend = SystemdBackend::new(
            f.layout.clone(),
            HelperClient::new(&helper.socket),
            BuildSettings::default(),
        );
        backend.owner_policy = OwnerPolicy::AnyOwner;
        let mut spec = spec();
        spec.interpreter_path = PathBuf::new();
        let e = backend.start(spec).await.unwrap_err();
        assert_eq!(e.code, ErrorCode::PlanToolUnavailable);
        assert!(e.message.contains("openseat-helper"), "{}", e.message);
        assert!(e.message.contains("earlier release"), "{}", e.message);
    }

    #[tokio::test]
    async fn only_a_helper_of_version_eleven_gives_a_build_its_fixed_places() {
        let ok: RustEnd = (UnitState::Exited, None, false);
        let build = BuildId::new();
        let (f, helper) = rust_fixture([ok, ok], 11);
        let runner = rust_runner(&helper, &f.layout);
        let places = runner.cache_places(build).await.unwrap().unwrap();
        assert_eq!(places.scratch, PathBuf::from("/openseat-build/scratch"));
        assert_eq!(places.crates, PathBuf::from("/openseat-build/crates"));
        runner.collect_crates(build).await.unwrap();
        // The helper is asked its version once, by an old operation.
        runner.cache_places(build).await.unwrap();
        let sent: Vec<_> = (helper.requests.lock().unwrap().iter())
            .map(|r| (r.version, r.operation.name()))
            .collect();
        assert_eq!(sent, [(11, "list"), (11, "collect_crates")]);

        let (f, helper) = rust_fixture([ok, ok], 10);
        let runner = rust_runner(&helper, &f.layout);
        let why = runner.cache_places(build).await.unwrap_err();
        assert!(why.message.contains("of an earlier release"), "{why:?}");
        assert!(!why.message.contains(['/', '\n']), "{why:?}");
    }

    #[tokio::test]
    async fn a_fetch_with_registry_tokens_asks_for_version_eight_and_names_them() {
        use openseat_types::helper_protocol::{CREDENTIALS_PROTOCOL_VERSION, RustPhase};
        let ok: RustEnd = (UnitState::Exited, None, false);
        let with_names = |layout: &Layout| {
            let mut fetch = rust_job(layout, RustPhase::Fetch);
            fetch.rust.as_mut().unwrap().registry_credentials = vec!["corp".into()];
            fetch
        };
        // A helper of version 7 reads Rust and not tokens: said plainly,
        // and nothing is prepared.
        let (f, helper) = rust_fixture([ok, ok], 7);
        let runner = rust_runner(&helper, &f.layout);
        let compile = rust_job(&f.layout, RustPhase::Compile);
        let e = runner
            .run_two_phases(
                Some(&with_names(&f.layout)),
                &compile,
                Box::pin(async { Ok(()) }),
            )
            .await
            .unwrap_err();
        assert_eq!(e.code, ErrorCode::PlanToolUnavailable);
        assert!(e.message.contains("registry token"), "{}", e.message);
        assert!(e.message.contains("earlier release"), "{}", e.message);
        assert_eq!(helper.operations(), ["list", "list"]);

        // A helper of version 8: the fetch start carries the names, in
        // version 8, and the compile start none.
        let (f, helper) = rust_fixture([ok, ok], u32::MAX);
        let runner = rust_runner(&helper, &f.layout);
        let compile = rust_job(&f.layout, RustPhase::Compile);
        let outcome = runner
            .run_two_phases(
                Some(&with_names(&f.layout)),
                &compile,
                Box::pin(async { Ok(()) }),
            )
            .await
            .unwrap();
        assert_eq!(outcome, BuildOutcome::Succeeded);
        let requests = helper.requests.lock().unwrap();
        let starts: Vec<(u32, Vec<String>)> = requests
            .iter()
            .filter_map(|r| match &r.operation {
                Operation::StartBuild { rust, .. } => Some((
                    r.version,
                    rust.as_ref().unwrap().registry_credentials.clone(),
                )),
                _ => None,
            })
            .collect();
        assert_eq!(
            starts,
            [
                (CREDENTIALS_PROTOCOL_VERSION, vec!["corp".to_owned()]),
                (
                    openseat_types::helper_protocol::RUST_PROTOCOL_VERSION,
                    vec![]
                ),
            ]
        );
        // The version was asked in 7, and again in 8.
        let versions: Vec<u32> = requests
            .iter()
            .filter(|r| r.operation.name() == "list")
            .map(|r| r.version)
            .collect();
        assert_eq!(versions, [7, CREDENTIALS_PROTOCOL_VERSION]);
    }

    fn elixir_job(
        layout: &Layout,
        phase: openseat_types::helper_protocol::BuildPhase,
        assets: bool,
    ) -> BuildJob {
        use openseat_types::helper_protocol::{BuildPhase, ElixirStart};
        let mut job = job(layout);
        let step = job.steps[0].clone();
        job.kind = EnvKind::ElixirMix;
        job.interpreter = "/opt/elixir/1.18.4/bin/elixir".into();
        (job.proxy_port, job.steps) = match phase {
            BuildPhase::Fetch => (40000, vec![step]),
            BuildPhase::Compile => (0, vec![step; if assets { 5 } else { 4 }]),
        };
        job.elixir = Some(ElixirStart {
            phase,
            elixir_dir: "/opt/elixir/1.18.4".into(),
            erlang_dir: "/opt/erlang/27.3".into(),
            mix_home: "/opt/elixir/mix-1.18".into(),
            release: Some("web".into()),
            assets: assets.then(|| "assets.deploy".to_owned()),
        });
        job
    }

    /// Runs both phases of an Elixir build whose units end so, on a helper
    /// that reads the protocol up to `newest`.
    async fn elixir_build(
        ends: [RustEnd; 2],
        assets: bool,
        newest: u32,
    ) -> (Result<BuildOutcome>, FakeHelper, Fixture) {
        use openseat_types::helper_protocol::BuildPhase;
        let (f, helper) = rust_fixture(ends, newest);
        let runner = rust_runner(&helper, &f.layout);
        let fetch = elixir_job(&f.layout, BuildPhase::Fetch, assets);
        let compile = elixir_job(&f.layout, BuildPhase::Compile, assets);
        let outcome = runner
            .run_two_phases(Some(&fetch), &compile, Box::pin(async { Ok(()) }))
            .await;
        (outcome, helper, f)
    }

    #[tokio::test]
    async fn an_elixir_build_is_two_units_prepared_and_finished_once() {
        use openseat_types::helper_protocol::{BuildPhase, ELIXIR_PROTOCOL_VERSION};
        let ok: RustEnd = (UnitState::Exited, None, false);
        let (outcome, helper, f) = elixir_build([ok, ok], true, u32::MAX).await;
        assert_eq!(outcome.unwrap(), BuildOutcome::Succeeded);
        assert_eq!(
            helper.operations(),
            [
                "list",
                "prepare_build",
                "start_build",
                "unit_status",
                "stop",
                "start_build",
                "unit_status",
                "stop",
                "finish_build"
            ]
        );
        let requests = helper.requests.lock().unwrap();
        assert_eq!(requests[0].version, ELIXIR_PROTOCOL_VERSION);
        let mut phases = Vec::new();
        for request in requests.iter() {
            let Operation::StartBuild {
                build_id,
                lockfile,
                interpreter_path,
                procedure,
                proxy_port,
                steps,
                bundle_path,
                rust,
                elixir,
                ..
            } = &request.operation
            else {
                continue;
            };
            assert_eq!(request.version, ELIXIR_PROTOCOL_VERSION);
            assert_eq!(*procedure, Procedure::ElixirMix);
            assert_eq!(
                *lockfile,
                f.layout.build(*build_id).join("project/mix.lock")
            );
            assert!(steps.is_empty() && bundle_path.is_none() && rust.is_none());
            // The whole of the job's own words for the helper, and nothing
            // of its commands or variables.
            let elixir = elixir.clone().unwrap();
            let sent = elixir_job(&f.layout, elixir.phase, true);
            assert_eq!(*interpreter_path, sent.interpreter);
            assert_eq!(*proxy_port, sent.proxy_port);
            assert_eq!(Some(&elixir), sent.elixir.as_ref());
            phases.push(elixir.phase);
        }
        assert_eq!(phases, [BuildPhase::Fetch, BuildPhase::Compile]);
        let sent = serde_json::to_string(&*requests).unwrap();
        assert!(!sent.contains("/bin/false"));
    }

    /// The unit's status names the command. The Hub counts the commands that
    /// it has, so without assets the two after them are one place before.
    #[tokio::test]
    async fn the_status_of_an_elixir_unit_says_which_command_failed() {
        use openseat_types::helper_protocol::{DISK_LIMIT_STATUS, DISK_LOW_STATUS};
        let ok: RustEnd = (UnitState::Exited, None, false);
        let failed = |status: i32| (UnitState::Failed, Some(status), false);
        for (assets, places) in [(true, [1, 2, 3, 4, 5]), (false, [1, 2, 5, 3, 4])] {
            for (status, place) in (91..=95).zip(places) {
                let ends = [ok, failed(status)];
                let (outcome, helper, _f) = elixir_build(ends, assets, u32::MAX).await;
                let wanted = BuildOutcome::Failed {
                    step: place,
                    code: Some(status),
                };
                assert_eq!(outcome.unwrap(), wanted, "{status}, assets: {assets}");
                assert_eq!(helper.operations().last(), Some(&"remove_build"));
            }
        }
        // What is no command's own: a place after the last. The watch could
        // not start the command, systemd could not make the unit, and the
        // project's code killed the watch.
        for end in [
            failed(126),
            failed(226),
            failed(1),
            failed(90),
            failed(96),
            (UnitState::Failed, None, false),
        ] {
            let (outcome, ..) = elixir_build([ok, end], true, u32::MAX).await;
            let wanted = BuildOutcome::Failed {
                step: 6,
                code: end.1,
            };
            assert_eq!(outcome.unwrap(), wanted, "{:?}", end.1);
        }
        for (end, wanted) in [
            (
                (UnitState::Failed, Some(92), true),
                BuildOutcome::OutOfMemory { step: 1 },
            ),
            (
                failed(DISK_LIMIT_STATUS.into()),
                BuildOutcome::DiskLimit { step: 1 },
            ),
            (
                failed(DISK_LOW_STATUS.into()),
                BuildOutcome::DiskLow { step: 1 },
            ),
        ] {
            let (outcome, helper, _f) = elixir_build([ok, end], true, u32::MAX).await;
            assert_eq!(outcome.unwrap(), wanted);
            assert_eq!(helper.operations().last(), Some(&"remove_build"));
        }
        // The one command of the fetch keeps its own status.
        let (outcome, helper, _f) = elixir_build([failed(92), ok], true, u32::MAX).await;
        let wanted = BuildOutcome::Failed {
            step: 0,
            code: Some(92),
        };
        assert_eq!(outcome.unwrap(), wanted);
        let starts = helper.operations();
        assert_eq!(starts.iter().filter(|o| **o == "start_build").count(), 1);
    }

    #[tokio::test]
    async fn an_older_helper_is_named_when_an_elixir_build_is_refused() {
        use openseat_types::helper_protocol::OLDER_HELPER_FOR_ELIXIR;
        let ok: RustEnd = (UnitState::Exited, None, false);
        // Version 9 builds Rust, and not Elixir.
        let (outcome, helper, _f) = elixir_build([ok, ok], false, 9).await;
        let e = outcome.unwrap_err();
        assert_eq!(e.code, ErrorCode::PlanToolUnavailable);
        assert_eq!(e.message, OLDER_HELPER_FOR_ELIXIR);
        assert_eq!(helper.operations(), ["list"], "nothing was prepared");

        // Asked at plan already, so nothing is copied or fetched first. The
        // helper is asked for Elixir alone.
        let able = async |helper: &FakeHelper, plan: &EnvironmentPlan| {
            let backend = backend_on(helper);
            crate::backend::Environments::able_to_build(&backend, plan).await
        };
        let elixir = EnvironmentPlan::ElixirMix {
            lockfile: "mix.lock".into(),
            elixir: None,
            tool_versions: None,
            release: None,
            assets: None,
        };
        let python = EnvironmentPlan::PythonUv {
            lockfile: "uv.lock".into(),
            python: None,
        };
        let e = able(&helper, &elixir).await.unwrap_err();
        assert_eq!(e.code, ErrorCode::PlanToolUnavailable);
        assert_eq!(e.message, OLDER_HELPER_FOR_ELIXIR);
        able(&helper, &python).await.unwrap();
        assert_eq!(helper.operations(), ["list", "list"]);
        let (_f, helper) = rust_fixture([ok, ok], u32::MAX);
        able(&helper, &elixir).await.unwrap();
    }

    #[tokio::test]
    async fn a_failed_build_is_removed_not_handed_over() {
        let f = fixture(UnitState::Failed);
        let runner = HelperRunner {
            client: Arc::new(HelperClient::new(&f.helper.socket)),
            layout: f.layout.clone(),
            still_current: None,
        };
        let outcome = runner.run(&job(&f.layout)).await.unwrap();
        assert_eq!(
            outcome,
            BuildOutcome::Failed {
                step: 0,
                code: Some(2)
            }
        );
        assert_eq!(
            f.helper.operations(),
            [
                "prepare_build",
                "start_build",
                "unit_status",
                "stop",
                "remove_build"
            ]
        );
    }

    #[tokio::test]
    async fn a_unit_that_systemd_could_not_set_up_is_not_reported_as_a_failed_step() {
        use openseat_types::plan::PlanStep;
        let f = fixture(UnitState::Failed);
        let runner = HelperRunner {
            client: Arc::new(HelperClient::new(&f.helper.socket)),
            layout: f.layout.clone(),
            still_current: None,
        };
        let with_steps = || {
            let mut job = job(&f.layout);
            job.extra = vec![
                PlanStep {
                    command: vec!["/usr/bin/true".into()],
                    env: BTreeMap::new(),
                };
                8
            ];
            job
        };
        let ends_with = |status: i32| {
            f.build_status
                .store(status, std::sync::atomic::Ordering::SeqCst);
        };
        // The relay's status for a failed step names the step.
        ends_with(93);
        assert_eq!(
            runner.run(&with_steps()).await.unwrap(),
            BuildOutcome::Failed {
                step: with_steps().steps.len() + 2,
                code: None
            }
        );
        // systemd's statuses for a failure to set the unit up: the
        // working directory, the program, the filesystem view, the user.
        // The build has steps with these numbers, and none of them ran.
        for status in [200, 201, 203, 208, 217, 226, 243] {
            ends_with(status);
            assert_eq!(
                runner.run(&with_steps()).await.unwrap(),
                BuildOutcome::Failed {
                    step: 0,
                    code: Some(status)
                },
                "{status}"
            );
        }
    }

    /// A build whose caller gave up (a backend stop drops it) leaves its
    /// unit running; `discard` stops that unit and has the helper remove
    /// what it wrote, before the Hub puts an earlier environment back.
    #[tokio::test]
    async fn a_cancelled_build_is_stopped_and_discarded_through_the_helper() {
        let f = fixture(UnitState::Active);
        let runner = HelperRunner {
            client: Arc::new(HelperClient::new(&f.helper.socket)),
            layout: f.layout.clone(),
            still_current: None,
        };
        let job = job(&f.layout);
        let cut = tokio::time::timeout(Duration::from_millis(300), runner.run(&job)).await;
        assert!(cut.is_err(), "the build was still running");
        assert!(
            f.units
                .lock()
                .unwrap()
                .contains_key(&build_unit(job.build_id)),
            "nothing stopped it"
        );
        runner
            .discard(&job.environment_key, job.build_id)
            .await
            .unwrap();
        let operations = f.helper.operations();
        assert_eq!(operations[operations.len() - 2..], ["stop", "remove_build"]);
        assert!(f.units.lock().unwrap().is_empty(), "the unit was stopped");
    }

    #[tokio::test]
    async fn a_build_that_runs_past_its_time_limit_is_stopped() {
        let f = fixture(UnitState::Active);
        let runner = HelperRunner {
            client: Arc::new(HelperClient::new(&f.helper.socket)),
            layout: f.layout.clone(),
            still_current: None,
        };
        let mut job = job(&f.layout);
        job.timeout = Duration::from_millis(300);
        assert_eq!(runner.run(&job).await.unwrap(), BuildOutcome::TimedOut);
        let operations = f.helper.operations();
        assert_eq!(operations[operations.len() - 2..], ["stop", "remove_build"]);
        assert!(f.units.lock().unwrap().is_empty(), "the unit was stopped");
    }

    fn resolving_backend(f: &Fixture, socket: &std::path::Path) -> SystemdBackend {
        let settings = BuildSettings {
            python: vec![crate::backend::Interpreter {
                version: "3.13".into(),
                path: "/opt/python/bin/python3".into(),
            }],
            ..BuildSettings::default()
        };
        SystemdBackend::new(f.layout.clone(), HelperClient::new(socket), settings)
    }

    #[tokio::test]
    async fn a_resolution_runs_as_a_unit_of_version_three_and_its_output_is_handed_over() {
        let f = fixture(UnitState::Exited);
        let backend = resolving_backend(&f, &f.helper.socket);
        let request = crate::env::ResolveRequest {
            id: BuildId::new(),
            requirements: "idna==3.10\n".into(),
            python: "3.13".into(),
        };
        let resolved = backend.resolve(&request, LogSink::discard()).await.unwrap();
        assert!(resolved.lockfile.contains("idna"));
        assert_eq!(
            f.helper.operations(),
            [
                "prepare_build",
                "start_resolve",
                "unit_status",
                "stop",
                "finish_build"
            ]
        );
        let requests = f.helper.requests.lock().unwrap().clone();
        assert_eq!(requests[1].version, 3);
        assert!(requests.iter().filter(|r| r.version == 2).count() == 4);
        match &requests[1].operation {
            Operation::StartResolve {
                resolve_id,
                package_file,
                python_version,
                environment_key,
                ..
            } => {
                assert_eq!(*resolve_id, request.id);
                assert_eq!(
                    *package_file,
                    f.layout.build(request.id).join("project/requirements.txt")
                );
                assert_eq!(python_version, "3.13");
                assert_eq!(*environment_key, crate::env::resolve_key(request.id));
            }
            other => panic!("unexpected {other:?}"),
        }
        // Nothing of it is left: the output was read and removed.
        assert!(
            !f.layout
                .environment(&crate::env::resolve_key(request.id))
                .exists()
        );
    }

    #[tokio::test]
    async fn a_failed_resolution_is_removed_and_an_older_helper_is_named() {
        let f = fixture(UnitState::Failed);
        let backend = resolving_backend(&f, &f.helper.socket);
        let request = crate::env::ResolveRequest {
            id: BuildId::new(),
            requirements: "idna==3.10\n".into(),
            python: "3.13".into(),
        };
        let err = backend
            .resolve(&request, LogSink::discard())
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::RestorePackageBuildFailed, "{err:?}");
        let operations = f.helper.operations();
        assert_eq!(operations[operations.len() - 1], "remove_build");

        // A helper of the earlier release cannot read the request and
        // answers in its own version: the error says so, at once.
        let old = FakeHelper::speaking(
            Arc::new(|request: &Request| match request.operation {
                Operation::StartResolve { .. } => Outcome::Error {
                    code: HelperErrorCode::Invalid,
                    message: "unknown variant `start_resolve`".into(),
                },
                _ => Outcome::Ok { reply: Reply::Done },
            }),
            2,
        );
        let backend = resolving_backend(&f, &old.socket);
        let began = Instant::now();
        let err = backend
            .resolve(&request, LogSink::discard())
            .await
            .unwrap_err();
        assert!(began.elapsed() < Duration::from_secs(10));
        assert!(err.message.contains("earlier release"), "{}", err.message);
        assert!(
            err.message.contains("upgrades the helper"),
            "{}",
            err.message
        );
        // The server's fault: not the publisher's `connect.resolve_failed`.
        assert_eq!(err.code, ErrorCode::PlanToolUnavailable, "{err:?}");
    }

    /// A resolution whose caller gave up (a cancelled or timed-out
    /// deployment) leaves its unit running; `discard_resolution` stops it
    /// and has the helper remove its directories.
    #[tokio::test]
    async fn a_resolution_given_up_is_stopped_and_removed_by_discarding_it() {
        let f = fixture(UnitState::Active);
        let backend = resolving_backend(&f, &f.helper.socket);
        let request = crate::env::ResolveRequest {
            id: BuildId::new(),
            requirements: "idna==3.10\n".into(),
            python: "3.13".into(),
        };
        let given_up = tokio::time::timeout(
            Duration::from_millis(600),
            backend.resolve(&request, LogSink::discard()),
        )
        .await;
        assert!(given_up.is_err(), "the unit is still running");
        assert_eq!(f.units.lock().unwrap().len(), 1, "left running");
        backend.discard_resolution(request.id).await.unwrap();
        assert!(f.units.lock().unwrap().is_empty(), "the unit was stopped");
        let operations = f.helper.operations();
        assert_eq!(operations[operations.len() - 2..], ["stop", "remove_build"]);
        // Again: nothing is left, and that is no error.
        backend.discard_resolution(request.id).await.unwrap();
    }

    /// An output directory `finish_build` already handed to the Hub is
    /// the Hub's to remove: the helper does not touch it.
    #[tokio::test]
    async fn discarding_a_resolution_removes_an_output_directory_the_hub_owns() {
        use std::os::unix::fs::PermissionsExt;
        let f = fixture(UnitState::Exited);
        let id = BuildId::new();
        let out = f.layout.environment(&crate::env::resolve_key(id));
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(out.join("pylock.toml"), "lock-version = \"1.0\"\n").unwrap();
        std::fs::set_permissions(&out, std::fs::Permissions::from_mode(0o555)).unwrap();
        f.backend.discard_resolution(id).await.unwrap();
        assert!(!out.exists());
    }

    /// A hand-over that fails leaves the unit's directories: they are
    /// removed at once.
    #[tokio::test]
    async fn a_resolution_whose_hand_over_fails_is_removed() {
        let f = fixture(UnitState::Exited);
        let refusing = FakeHelper::start(Arc::new(|request: &Request| match &request.operation {
            Operation::UnitStatus { unit: name } => Outcome::Ok {
                reply: Reply::Unit {
                    unit: unit(name, UnitState::Exited),
                },
            },
            Operation::FinishBuild { .. } => Outcome::Error {
                code: HelperErrorCode::Refused,
                message: "a file of the output is a link".into(),
            },
            _ => Outcome::Ok { reply: Reply::Done },
        }));
        let backend = resolving_backend(&f, &refusing.socket);
        let request = crate::env::ResolveRequest {
            id: BuildId::new(),
            requirements: "idna==3.10\n".into(),
            python: "3.13".into(),
        };
        let err = backend
            .resolve(&request, LogSink::discard())
            .await
            .unwrap_err();
        assert!(err.message.contains("is a link"), "{}", err.message);
        let operations = refusing.operations();
        assert_eq!(
            operations[operations.len() - 2..],
            ["finish_build", "remove_build"]
        );
    }

    #[tokio::test]
    async fn the_same_job_runs_as_plain_commands_on_the_local_runner() {
        // The two runners take one job: this is what lets the `process`
        // backend and this one share the procedures.
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
        std::fs::create_dir_all(layout.data_dir()).unwrap();
        let outcome = LocalRunner.run(&job(&layout)).await.unwrap();
        assert_eq!(
            outcome,
            BuildOutcome::Failed {
                step: 0,
                code: Some(1)
            }
        );
    }

    /// C74 on a fake runtime directory: the instance's socket is connected
    /// to only when it is a socket of the space's user, never through a
    /// link the content left there.
    #[tokio::test]
    async fn a_link_or_anything_but_the_spaces_socket_is_never_connected_to() {
        use std::os::unix::net::UnixListener;
        let f = fixture(UnitState::Active);
        let spec = spec();
        let id = spec.instance_id.clone();
        let instance = f.backend.start(spec.clone()).await.unwrap();
        // The helper makes the space's data directory; here it is the test
        // user's, so the space's user is this one.
        std::fs::create_dir_all(f.layout.space_data(spec.space_id)).unwrap();
        let check = Check {
            path: "/".to_owned(),
            expect_status: vec![200],
            timeout: Duration::from_secs(2),
        };
        let socket = f.layout.instance_socket(&id);
        let decoy_path = f.layout.data_dir().join("d");
        let decoy = UnixListener::bind(&decoy_path).unwrap();
        decoy.set_nonblocking(true).unwrap();

        // The honest socket.
        let honest = UnixListener::bind(&socket).unwrap();
        honest.set_nonblocking(true).unwrap();
        let stream = Backend::connect(&f.backend, &instance).await.unwrap();
        drop(stream);
        assert!(honest.accept().is_ok());
        drop(honest);

        // A link to a live socket, a regular file, a hard link to a socket
        // of another user: each refused by `connect` and `probe`.
        std::fs::remove_file(&socket).unwrap();
        std::os::unix::fs::symlink(&decoy_path, &socket).unwrap();
        let err = Backend::connect(&f.backend, &instance).await.unwrap_err();
        assert!(err.message.contains("symbolic link"), "{}", err.message);
        assert!(err.message.contains(id.as_str()), "{}", err.message);
        let probed = Backend::probe(&f.backend, &instance, &check).await;
        assert!(
            matches!(&probed, ProbeResult::Failed(r) if r.contains("symbolic link")),
            "{probed:?}"
        );
        std::fs::remove_file(&socket).unwrap();
        std::fs::write(&socket, b"").unwrap();
        let err = Backend::connect(&f.backend, &instance).await.unwrap_err();
        assert!(err.message.contains("regular file"), "{}", err.message);
        std::fs::remove_file(&socket).unwrap();
        if crate::hub_dir::own_uid() == 0 {
            // The space's user is another one: the Hub's (root's) socket,
            // hard-linked into the runtime directory, is not the space's.
            std::fs::hard_link(&decoy_path, &socket).unwrap();
            let nobody = rustix::fs::Uid::from_raw(65534);
            rustix::fs::chown(f.layout.space_data(spec.space_id), Some(nobody), None).unwrap();
            // The space's user is remembered per instance; a new one is
            // taken here as a new instance would.
            f.backend.forget_socket_owner(&id);
            let err = Backend::connect(&f.backend, &instance).await.unwrap_err();
            assert!(err.message.contains("belongs to uid 0"), "{}", err.message);
            let probed = Backend::probe(&f.backend, &instance, &check).await;
            assert!(matches!(probed, ProbeResult::Failed(_)), "{probed:?}");
        }
        assert!(decoy.accept().is_err(), "the decoy was connected to");
    }

    #[test]
    fn a_spaces_user_is_never_root_nor_the_hubs_and_has_its_own_group() {
        let strict = OwnerPolicy::Strict;
        let hub = 999;
        assert_eq!(refuse_space_owner(20001, 20001, hub, strict), None);
        let root = refuse_space_owner(0, 0, hub, strict).expect("root");
        assert!(root.contains("belongs to root"), "{root}");
        let own = refuse_space_owner(hub, hub, hub, strict).expect("the Hub's");
        assert!(own.contains("the Hub's own user"), "{own}");
        let group = refuse_space_owner(20001, 100, hub, strict).expect("another group");
        assert!(group.contains("has group 100"), "{group}");
        for (uid, gid) in [(0, 0), (hub, hub), (20001, 100)] {
            assert_eq!(
                refuse_space_owner(uid, gid, hub, OwnerPolicy::AnyOwner),
                None
            );
        }
    }

    /// The strict policy on a fake directory: the space's data directory
    /// is this test's user's, who is the Hub's user here (and root when the
    /// tests run as root), so the instance is unreachable and not ready,
    /// and the message names the cause. So would a data directory restored
    /// as root show on a host.
    #[tokio::test]
    async fn a_data_directory_of_root_or_the_hub_names_no_user_to_connect_to() {
        use std::os::unix::net::UnixListener;
        let mut f = fixture(UnitState::Active);
        f.backend.owner_policy = OwnerPolicy::Strict;
        let spec = spec();
        let id = spec.instance_id.clone();
        let instance = f.backend.start(spec.clone()).await.unwrap();
        std::fs::create_dir_all(f.layout.space_data(spec.space_id)).unwrap();
        let listener = UnixListener::bind(f.layout.instance_socket(&id)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let cause = if crate::hub_dir::own_uid() == 0 {
            "belongs to root"
        } else {
            "belongs to the Hub's own user"
        };
        let err = Backend::connect(&f.backend, &instance).await.unwrap_err();
        assert!(err.message.contains(cause), "{}", err.message);
        assert!(err.message.contains(id.as_str()), "{}", err.message);
        let check = Check {
            path: "/".to_owned(),
            expect_status: vec![200],
            timeout: Duration::from_secs(2),
        };
        let probed = Backend::probe(&f.backend, &instance, &check).await;
        assert!(
            matches!(&probed, ProbeResult::Failed(r) if r.contains(cause)),
            "{probed:?}"
        );
        assert_eq!(f.backend.status(&instance).await.unwrap(), Status::Starting);
        let err = Backend::hub_socket_dir(&f.backend, spec.space_id, &id)
            .await
            .unwrap_err();
        assert!(err.message.contains(cause), "{}", err.message);
        assert!(listener.accept().is_err(), "nothing was connected to");
    }

    /// The expected uid is looked up once for an instance and forgotten
    /// when it is stopped.
    #[tokio::test]
    async fn the_spaces_user_is_remembered_until_the_instance_is_stopped() {
        let f = fixture(UnitState::Active);
        let spec = spec();
        let id = spec.instance_id.clone();
        let instance = f.backend.start(spec.clone()).await.unwrap();
        let data = f.layout.space_data(spec.space_id);
        std::fs::create_dir_all(&data).unwrap();
        let _listener =
            std::os::unix::net::UnixListener::bind(f.layout.instance_socket(&id)).unwrap();
        drop(Backend::connect(&f.backend, &instance).await.unwrap());
        // Not read again: the directory gone, the instance still reached.
        std::fs::remove_dir(&data).unwrap();
        drop(Backend::connect(&f.backend, &instance).await.unwrap());
        f.backend
            .stop(&instance, Duration::from_secs(2))
            .await
            .unwrap();
        assert!(f.backend.cached_owners().is_empty());
    }

    #[tokio::test]
    async fn a_unit_found_failed_after_the_deadline_is_a_timeout() {
        use openseat_types::helper_protocol::RustPhase;
        let failed: RustEnd = (UnitState::Failed, Some(143), false);
        let ok: RustEnd = (UnitState::Exited, None, false);
        let (f, helper) = rust_fixture([failed, ok], u32::MAX);
        let runner = rust_runner(&helper, &f.layout);
        let mut fetch = rust_job(&f.layout, RustPhase::Fetch);
        fetch.timeout = Duration::ZERO;
        let compile = rust_job(&f.layout, RustPhase::Compile);
        let outcome = runner
            .run_two_phases(Some(&fetch), &compile, Box::pin(async { Ok(()) }))
            .await
            .unwrap();
        assert_eq!(outcome, BuildOutcome::TimedOut);
    }
}
