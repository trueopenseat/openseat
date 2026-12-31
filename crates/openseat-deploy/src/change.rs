//! Changes to what a space runs without a new bundle: settings, secrets,
//! a rollback to a kept version, a restart, and the choice of the primary
//! address. Aliases are added and removed here too; those change nothing
//! that runs.
//!
//! All of them follow the sequence of the core specification, section 9:
//! one instance with the new spec is started and must become ready before
//! the existing instances drain. What is stored follows what runs: a
//! change that is not forced is written to the database only after its
//! instance became ready, so a change that fails leaves the stored
//! settings and secrets as they were, which is what still serves. A
//! forced change is written first and replaces the instances at once.

use crate::config::PrimaryAddress;
use crate::same_owner;
use crate::{Asked, Deployer, KnownChange, locked};
use openseat_dispatch::{ChangeHandle, Gate};
use openseat_secrets::secret_binding;
use openseat_store::model::{
    Address, AddressAdded, Change, ChangeKind, ChangeState, SecretChange, Space, SpaceKind, Version,
};
use openseat_store::repo::{Store, StoreError};
use openseat_types::api::ErrorBody;
use openseat_types::api::addresses::AddressKind;
use openseat_types::api::runs::RunTrigger;
use openseat_types::domain::DomainName;
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::id::{AddressId, ChangeId, SpaceId, SpaceName, UserId, VersionId};
use openseat_types::plan::{PLAN_VERSION, Plan, Readiness, Routing, SlotUnit};
use openseat_types::project::Visibility;
use openseat_types::settings::{Identity, SettingsPatch, SpaceSettings, check_env_name, resolve};
use serde_json::json;
use std::time::Duration;
use tokio::sync::watch;

/// How many finished changes are remembered with their full error.
const KNOWN_CHANGES: usize = 2048;
const CAS_ATTEMPTS: usize = 8;
/// The most secrets one batch request may name, set and removed together.
pub const MAX_BATCH_SECRETS: usize = 100;

/// What a change of the owner's says when the settings stored hold a key
/// another person set, so that the owner's approval was not recorded.
const APPROVAL_NOT_RECORDED: &str = "The settings were stored together with a change another \
    person made meanwhile, so your approval for the owner's token was not recorded; approve \
    the space's state to give it.";

/// The answer to a settings change.
#[derive(Clone, Debug, PartialEq)]
pub enum SettingsOutcome {
    /// Only dispatch settings changed. They are in effect and nothing was
    /// restarted.
    ///
    /// The second part says what the answer carries besides the space: that
    /// the owner's approval was not recorded, because what is stored holds
    /// a key another person set (DB-31 (3)).
    Applied(Box<Space>, Option<String>),
    /// Instances must be replaced; the change says how that goes.
    Change(Change),
}

/// What a request stores together with settings, in the same transaction
/// and on the revision the caller read: a title and the self-access
/// permission. Taken only with settings that take effect at once, so that
/// the request is all or nothing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WithSettings {
    /// The new title, when it changes.
    pub title: Option<Option<String>>,
    pub self_access: Option<bool>,
}

/// What a change does once it holds the space's gate.
enum Work {
    /// The keys of the settings that change and their new values, not the
    /// whole settings (DB-28 (1)): they are laid on the settings as they
    /// stand where they are stored, so a key another person set while the
    /// instances were replaced stays.
    Settings {
        patch: SettingsPatch,
        /// What this change made of the settings: those of the revision it
        /// was prepared on with its own keys, and nothing else. The
        /// owner's approval is recorded only when the stored settings are
        /// these (DB-31 (1)); the settings as read when the change is
        /// applied may hold a key another person stored since.
        made: Box<SpaceSettings>,
        force: bool,
    },
    /// One or more secrets, set or removed together, each with its new
    /// value or `None` for a removal.
    Secret {
        changes: Vec<(SecretChange, Option<String>)>,
        force: bool,
        /// The batch of stage 3b: removing a secret that is not set is no
        /// error, whatever the number of names.
        batch: bool,
        /// For a single secret: whether it must be there (`true`) or must
        /// not be, as the transaction that stores it finds it (DB-28 (2)).
        expect: Option<bool>,
    },
    Rollback {
        version: Box<Version>,
        keep_settings: bool,
        /// The request: its credential, and where it came from.
        asked: Asked,
    },
    Restart,
    /// Makes the address with this value the primary one.
    Primary {
        value: String,
    },
    /// Replaces the instances after the space's mounts were stored, for a
    /// space that belonged to `owner` then.
    Mounts {
        owner: openseat_store::model::Owner,
    },
}

/// A failed change: the error and the last output of the instance that
/// did not become ready.
struct Failed {
    error: Error,
    output: Vec<String>,
}

impl From<Error> for Failed {
    fn from(error: Error) -> Self {
        Self {
            error,
            output: Vec::new(),
        }
    }
}

impl From<StoreError> for Failed {
    fn from(error: StoreError) -> Self {
        Error::from(error).into()
    }
}

/// A plan that only serves to check settings of a space that has no
/// version yet, and so no content type defaults.
fn stand_in_plan() -> Plan {
    let mut plan = Plan {
        health: None,
        warmup: None,
        build: Vec::new(),
        before_start: None,
        plan_version: PLAN_VERSION,
        slot_unit: SlotUnit::Request,
        environment: openseat_types::plan::EnvironmentPlan::PythonUv {
            lockfile: "uv.lock".into(),
            python: None,
        },
        launch: openseat_types::plan::LaunchPlan {
            command: vec!["true".into()],
            listen: openseat_types::plan::Listen::UnixSocket,
            env: Default::default(),
            workdir: "{bundle}".into(),
        },
        readiness: Readiness::HttpGet {
            path: "/".into(),
            expect_status: vec![200],
            interval: openseat_types::units::Duration::from_secs(1),
            timeout: None,
        },
        routing: Routing::new(false),
        defaults: SpaceSettings::default(),
    };
    plan.defaults.capacity.slots_per_instance = Some(1);
    plan
}

impl<S: Store + 'static> Deployer<S> {
    async fn active_version(&self, space: &Space) -> Result<Option<Version>> {
        match space.active_version_id {
            Some(id) => match self.inner.store.version(id).await? {
                // Every reader of this one acts on the version's plan,
                // settings or parameters: a version this release cannot
                // read is refused, never used through its stand-ins.
                Some(version) if version.not_understood.is_some() => Err(
                    crate::backends::not_understood(&version, space.name.as_str()),
                ),
                other => Ok(other),
            },
            None => Ok(None),
        }
    }

    /// Stores a change in the state `pending` and starts the task that
    /// carries it out.
    async fn begin_change(
        &self,
        space: SpaceId,
        user: UserId,
        kind: ChangeKind,
        work: Work,
    ) -> Result<Change> {
        let inner = &self.inner;
        // Refused before a change is stored.
        self.space_to_run(space).await?;
        let now = self.now();
        let change = Change {
            id: ChangeId::new(),
            created_at: now,
            updated_at: now,
            revision: 1,
            space_id: space,
            user_id: user,
            kind,
            state: ChangeState::Pending,
            error_code: None,
            finished_at: None,
            note: None,
        };
        // What the change touches, by name, for the owner's approval
        // (L4 of the second review): the settings that differ, or the
        // secret. Never a value.
        let names: Vec<String> = match &work {
            Work::Settings { patch, .. } => match self.space(space).await {
                Ok(current) => match patch.apply(&current.settings) {
                    Ok(next) => crate::approval::changed_settings(&current.settings, &next),
                    Err(_) => Vec::new(),
                },
                Err(_) => Vec::new(),
            },
            Work::Secret { changes, .. } => changes
                .iter()
                .map(|(change, _)| secret_name(change).to_owned())
                .collect(),
            Work::Mounts { .. } => vec!["volumes".to_owned()],
            _ => Vec::new(),
        };
        inner.store.insert_change(&change).await?;
        let change = inner.store.change(change.id).await?.unwrap_or(change);
        // The next push would undo a rollback. Following stops once the
        // rollback is accepted, before it runs: one that is refused leaves
        // following as it was.
        if kind == ChangeKind::Rollback
            && let Err(e) = self.follow_superseded(space, user).await
        {
            tracing::warn!(%space, "following could not be stopped: {e}");
        }
        let (done_tx, done_rx) = watch::channel(false);
        {
            let mut known = locked(&inner.changes);
            known.insert(
                change.id,
                KnownChange {
                    done: done_rx,
                    error: None,
                    note: None,
                },
            );
            // Ids sort by time: the oldest finished ones go first.
            while known.len() > KNOWN_CHANGES {
                let oldest = known
                    .iter()
                    .find(|(_, change)| *change.done.borrow())
                    .map(|(id, _)| *id);
                match oldest {
                    Some(id) => known.remove(&id),
                    None => break,
                };
            }
        }
        self.event(
            "change.started",
            space,
            Some(user),
            None,
            json!({ "change": change.id.to_string(), "kind": kind.as_str(), "names": names }),
        );
        let deployer = self.clone();
        let row = change.clone();
        tokio::spawn(async move {
            let id = row.id;
            let worker = {
                let deployer = deployer.clone();
                tokio::spawn(openseat_store::pin_task(async move {
                    deployer.run_change(row, work).await
                }))
            };
            if worker.await.is_err() {
                // The task broke off; the change must still end.
                if let Ok(Some(mut left)) = deployer.inner.store.change(id).await
                    && !left.state.is_terminal()
                {
                    let expected = left.state;
                    left.state = ChangeState::Failed;
                    left.error_code = Some(ErrorCode::DeployInterrupted);
                    left.updated_at = deployer.now();
                    left.finished_at = Some(left.updated_at);
                    let _ = deployer.inner.store.update_change(&left, expected).await;
                }
            }
            let _ = done_tx.send(true);
        });
        Ok(change)
    }

    /// What the owner changed counts as approved for the owner's token
    /// (B13). A failure to record it is logged: the approval then stays
    /// as it was, which withholds the token, never releases it.
    async fn record_change_approval(&self, change: &Change, part: crate::approval::Part) {
        let Ok(space) = self.space(change.space_id).await else {
            return;
        };
        if let Err(e) =
            crate::approval::record(&*self.inner.store, &space, change.user_id, part, self.now())
                .await
        {
            tracing::warn!(space = %space.name, "the owner's approval was not recorded: {e}");
        }
    }

    /// The change that replaces the instances of a space whose mounts were
    /// just stored.
    pub(crate) async fn begin_mount_change(&self, space: &Space, user: UserId) -> Result<Change> {
        let work = Work::Mounts { owner: space.owner };
        self.begin_change(space.id, user, ChangeKind::Settings, work)
            .await
    }

    async fn run_change(&self, mut change: Change, work: Work) {
        let inner = &self.inner;
        let mounts = matches!(work, Work::Mounts { .. });
        let gate = self.gate(change.space_id);
        let held = gate.lock().await;
        let mut applying = change.clone();
        applying.state = ChangeState::Applying;
        applying.updated_at = self.now();
        let outcome = match inner
            .store
            .update_change(&applying, ChangeState::Pending)
            .await
        {
            Ok(stored) => {
                change = stored;
                let part = match &work {
                    // Recorded where the settings are stored, with what
                    // is stored there (DB-29 (4)).
                    Work::Settings { .. } => None,
                    Work::Secret { .. } => Some(crate::approval::Part::Secrets),
                    // With kept settings the owner approves the version
                    // and not settings that someone else may have set.
                    Work::Rollback {
                        keep_settings: true,
                        ..
                    } => Some(crate::approval::Part::VersionAlone),
                    Work::Rollback { .. } => Some(crate::approval::Part::Version),
                    _ => None,
                };
                // A batch that only removes secrets that are not set
                // changes nothing: no instance is replaced, and nothing is
                // approved.
                let work = self.without_absent_removals(change.space_id, work).await;
                let nothing = matches!(&work, Work::Secret { changes, .. } if changes.is_empty());
                let outcome = if nothing {
                    Ok(())
                } else {
                    self.apply(&change, work).await
                };
                if outcome.is_ok()
                    && !nothing
                    && let Some(part) = part
                {
                    self.record_change_approval(&change, part).await;
                }
                outcome
            }
            Err(e) => Err(e.into()),
        };
        drop(held);
        // The mounts are stored whatever became of the instances: those that
        // still have the ones of before are tried again.
        if mounts && self.changing_mounts(change.space_id).is_some() {
            self.replace_units(change.space_id, None);
        }

        let body = outcome.err().map(|failed| {
            let mut body = ErrorBody::from(failed.error);
            body.log_tail = failed.output;
            body
        });
        let expected = change.state;
        let mut last = change.clone();
        last.state = if body.is_some() {
            ChangeState::Failed
        } else {
            ChangeState::Succeeded
        };
        last.error_code = body.as_ref().map(|b| b.code);
        // Kept with the row: read after a restart and from another member
        // (DB-31 (4)).
        last.note = self.change_note_of(change.id);
        last.updated_at = self.now();
        last.finished_at = Some(last.updated_at);
        let _ = inner.store.update_change(&last, expected).await;
        self.event(
            if body.is_some() {
                "change.failed"
            } else {
                "change.succeeded"
            },
            change.space_id,
            Some(change.user_id),
            body.as_ref().map(|b| b.code),
            json!({
                "change": change.id.to_string(),
                "kind": change.kind.as_str(),
                "message": body.as_ref().map(|b| b.message.clone()),
                "detail": body.as_ref().and_then(|b| b.detail.clone()),
                "log_tail": body.as_ref().map(|b| b.log_tail.clone()),
                "note": self.change_note_of(change.id),
            }),
        );
        if let Some(known) = locked(&inner.changes).get_mut(&change.id) {
            known.error = body;
        }
    }

    /// Waits for the dispatcher to end a change sequence.
    async fn rollout(
        &self,
        space: SpaceId,
        handle: ChangeHandle,
        startup: Duration,
    ) -> std::result::Result<(), Failed> {
        let inner = &self.inner;
        let limit = startup + inner.config.timeouts.change_margin;
        tokio::select! {
            ended = handle.wait() => ended.map_err(|failure| {
                let output = failure.output.clone();
                Failed { error: failure.into_error(), output }
            }),
            () = inner.clock.sleep(limit) => {
                self.resync(space).await;
                Err(Error::new(
                    ErrorCode::SettingsNewSpecNotReady,
                    "the instance started with the new spec did not become ready in time; \
                     what ran before still runs",
                ).into())
            }
        }
    }

    async fn apply(&self, change: &Change, work: Work) -> std::result::Result<(), Failed> {
        let inner = &self.inner;
        let space = self.space_to_run(change.space_id).await?;
        let version = self.active_version(&space).await?;
        if space.kind == SpaceKind::Job {
            return self.apply_to_job(change, &space, work).await;
        }
        match work {
            Work::Restart => {
                let Some(version) = version else {
                    return Err(not_deployed(&space).into());
                };
                // Without numbers the spec in hand is started again, which
                // is not built anew from the version: it is asked here.
                self.check_uploaded(&version).await?;
                let startup = self.startup_timeout(&space.settings, &version)?;
                // Where places are asked for among nodes, the spec in hand
                // may carry a number the row has left: an activation raises
                // it after its instance started, and the poll moves the
                // spec only later. The restart's instance is claimed with
                // the spec built again, number first (C99, C144(2)).
                let numbering = inner.numbering.load(std::sync::atomic::Ordering::SeqCst);
                let fresh = if numbering {
                    self.wanted_spec(space.id).await?
                } else {
                    None
                };
                let handle = match fresh {
                    Some(spec) => inner
                        .dispatcher
                        .restart_with(space.id, spec, Gate::ReadyFirst),
                    None => inner.dispatcher.restart(space.id, Gate::ReadyFirst),
                };
                self.rollout(space.id, handle, startup).await
            }
            Work::Mounts { owner } => {
                crate::owned_by(owner, &space)?;
                let number = self.changing_mounts(space.id);
                if let Some(spec) = self.wanted_spec(space.id).await? {
                    let startup = spec.settings.startup_timeout.as_std();
                    let gate = if self.users_have_other_volumes(space.id, &spec).await? {
                        Gate::Force
                    } else {
                        Gate::ReadyFirst
                    };
                    let handle = inner.dispatcher.set_spec(space.id, spec, gate);
                    self.rollout(space.id, handle, startup).await?;
                }
                if let Some(number) = number {
                    self.clear_changing(space.id, number);
                }
                Ok(())
            }
            Work::Settings { patch, made, force } => {
                // The settings as they stand now, with the keys laid on:
                // what the instances are given. What the change made is
                // `made`.
                let settings = patch.apply(&space.settings)?;
                let Some(version) = version else {
                    let stored = self.store_patch(&space, &patch).await?;
                    self.settings_stored(change, &made, &stored).await;
                    return Ok(());
                };
                let secrets = self.open_secrets(space.id).await?;
                let spec = self
                    .spec_for(&space, &version, &settings, secrets, space.secrets_revision)
                    .await?;
                let startup = spec.settings.startup_timeout.as_std();
                if force {
                    let stored = self.store_patch(&space, &patch).await?;
                    self.settings_stored(change, &made, &stored).await;
                    let handle = inner.dispatcher.set_spec(space.id, spec, Gate::Force);
                    self.rollout(space.id, handle, startup).await?;
                    // A key that came in during the rollout was stored and
                    // never reached the instances: bring them to it.
                    let now = self.space(space.id).await?;
                    if now.settings != settings {
                        self.resync(space.id).await;
                    }
                    return Ok(());
                }
                let handle = inner.dispatcher.set_spec(space.id, spec, Gate::ReadyFirst);
                self.rollout(space.id, handle, startup).await?;
                let stored = match self.store_patch(&space, &patch).await {
                    Ok(stored) => stored,
                    Err(error) => {
                        self.resync(space.id).await;
                        return Err(error.into());
                    }
                };
                self.settings_stored(change, &made, &stored).await;
                // The instances were given `settings`; if another person's
                // key was stored meanwhile, they follow the database
                // (DB-29 (2)).
                if stored.settings != settings {
                    self.resync(space.id).await;
                }
                Ok(())
            }
            Work::Secret {
                changes,
                force,
                batch,
                expect,
            } => {
                let Some(version) = version else {
                    self.store_secrets(&space, &changes, batch, expect).await?;
                    return Ok(());
                };
                let startup = self.startup_timeout(&space.settings, &version)?;
                if force {
                    // Revoking a leaked secret: the stored value changes
                    // whatever becomes of the instances.
                    self.store_secrets(&space, &changes, batch, expect).await?;
                    let wanted = self.wanted_spec(space.id).await.map_err(|mut e| {
                        // Whoever revokes a leaked secret must know that the
                        // old one may still be used: the dispatcher keeps
                        // the spec it has, and a restart may start it again.
                        e.message = format!(
                            "{}. The change of the secrets is stored, but the space could not \
                             be given it: instances may go on, and new ones may start, with the \
                             old values until a deployment succeeds. A restart alone may not be \
                             enough",
                            e.message
                        );
                        e
                    })?;
                    let Some(spec) = wanted else {
                        return Ok(());
                    };
                    let handle = inner.dispatcher.set_spec(space.id, spec, Gate::Force);
                    return self.rollout(space.id, handle, startup).await;
                }
                // The new value is tried before it is stored.
                let mut secrets = self.open_secrets(space.id).await?;
                for (change, value) in &changes {
                    let name = secret_name(change).to_owned();
                    match value {
                        Some(value) => secrets.insert(name, value.clone()),
                        None => secrets.remove(&name),
                    };
                }
                let next_revision = space.secrets_revision + 1;
                let spec = self
                    .spec_for(&space, &version, &space.settings, secrets, next_revision)
                    .await?;
                let handle = inner.dispatcher.set_spec(space.id, spec, Gate::ReadyFirst);
                self.rollout(space.id, handle, startup).await?;
                let stored = self.store_secrets(&space, &changes, batch, expect).await;
                match stored {
                    Ok(revision) if revision == next_revision => Ok(()),
                    // Stored under another revision than the instances
                    // were started for: let them follow the database.
                    Ok(_) => {
                        self.resync(space.id).await;
                        Ok(())
                    }
                    Err(e) => {
                        self.resync(space.id).await;
                        Err(e.into())
                    }
                }
            }
            Work::Primary { value } => {
                let address = self.address_of(&space, &value).await?;
                let Some(version) = version else {
                    // Nothing runs: the next deployment starts with it.
                    self.store_primary(&space, &value).await?;
                    return Ok(());
                };
                // `OPENSEAT_URL` changes, so the instances are replaced,
                // by the usual sequence: the new address is stored once
                // an instance that was told it is ready.
                let secrets = self.open_secrets(space.id).await?;
                let spec = self
                    .spec_at(
                        &space,
                        &version,
                        &space.settings,
                        secrets,
                        space.secrets_revision,
                        PrimaryAddress {
                            value: address.value.clone(),
                            kind: address.kind,
                        },
                    )
                    .await?;
                let startup = spec.settings.startup_timeout.as_std();
                let handle = inner.dispatcher.set_spec(space.id, spec, Gate::ReadyFirst);
                self.rollout(space.id, handle, startup).await?;
                let stored = self.store_primary(&space, &value).await;
                self.stored_or_resync(space.id, stored).await
            }
            Work::Rollback {
                version: target,
                keep_settings,
                asked,
            } => {
                // Asked again under the space's gate: a move may have
                // ended since the request (C31), and the account may have
                // lost the right to put an uploaded program into service.
                self.check_rollback(&space, &target, change.user_id, &asked)
                    .await?;
                let settings = if keep_settings {
                    space.settings.clone()
                } else {
                    target.settings.clone()
                };
                let secrets = self.open_secrets(space.id).await?;
                let spec = self
                    .spec_for(&space, &target, &settings, secrets, space.secrets_revision)
                    .await?;
                let startup = spec.settings.startup_timeout.as_std();
                let handle = inner.dispatcher.set_spec(space.id, spec, Gate::ReadyFirst);
                self.rollout(space.id, handle, startup).await?;
                // Kept settings are not written back: the space is read
                // again where it is stored, under the revision check, so a
                // key another person stored during the rollout stays
                // (DB-31 (2)). The version's own settings replace them.
                let stored = match self
                    .activate_in_store(&space, &target, !keep_settings)
                    .await
                {
                    Err(e) if e.code == ErrorCode::RequestNotFound => {
                        Err(self.not_found_for(&space, &target).await)
                    }
                    other => other,
                };
                let stored = match stored {
                    Ok(stored) => stored,
                    Err(error) => {
                        self.resync(space.id).await;
                        return Err(error.into());
                    }
                };
                // The instances were given `settings`; a key stored meanwhile
                // reached them not: they follow the database (DB-29 (2)).
                if stored.settings != settings {
                    self.resync(space.id).await;
                }
                if let Some(environment) = target.environment_id {
                    let _ = inner.store.touch_environment(environment, self.now()).await;
                }
                self.event(
                    "version.activated",
                    space.id,
                    Some(change.user_id),
                    None,
                    json!({ "version": target.number, "change": change.id.to_string() }),
                );
                self.binary_in_service("binary.activated", &target, change.user_id, &asked);
                Ok(())
            }
        }
    }

    /// A change to a job-kind space. It has no instances, so nothing is
    /// replaced: settings and secrets are stored and apply to the next
    /// run, and a rollback switches the version and the output served.
    async fn apply_to_job(
        &self,
        change: &Change,
        space: &Space,
        work: Work,
    ) -> std::result::Result<(), Failed> {
        let inner = &self.inner;
        match work {
            Work::Restart => Err(no_instances(space).into()),
            // The next run reads them.
            Work::Mounts { .. } => {
                if let Some(number) = self.changing_mounts(space.id) {
                    self.clear_changing(space.id, number);
                }
                Ok(())
            }
            Work::Settings { patch, made, .. } => {
                // Checked as it stands now, as the path of a service does.
                patch.apply(&space.settings)?;
                let stored = self.store_patch(space, &patch).await?;
                self.settings_stored(change, &made, &stored).await;
                Ok(())
            }
            Work::Secret {
                changes,
                batch,
                expect,
                ..
            } => {
                self.store_secrets(space, &changes, batch, expect).await?;
                Ok(())
            }
            // The next run is told the new address.
            Work::Primary { value } => {
                self.address_of(space, &value).await?;
                self.store_primary(space, &value).await?;
                Ok(())
            }
            Work::Rollback {
                version: target,
                keep_settings,
                asked,
            } => {
                self.check_rollback(space, &target, change.user_id, &asked)
                    .await?;
                let Some(job) = target.plan.job().cloned() else {
                    return Err(no_instances(space).into());
                };
                let settings = if keep_settings {
                    space.settings.clone()
                } else {
                    target.settings.clone()
                };
                self.resolve_job(&settings, &job.defaults)?;
                // Variants, kept or the version's own, must fit the
                // version's parameters (stage 3d).
                self.check_variants_of(&settings, &space.settings, &target.params, &target.plan)?;
                // A version stored before values were typed may hold text.
                let settings =
                    openseat_types::settings::with_typed_variants(settings, &target.params)?;
                let before_params = self
                    .active_version(space)
                    .await?
                    .map(|v| v.params)
                    .unwrap_or_default();
                // The version's most recent kept output comes back. If it
                // has none and is a document, it is rendered first, as a
                // deployment would.
                let output = match self.kept_output_of(space.id, target.id).await? {
                    Some(output) => Some(output.id),
                    None if job.run_on_deploy => {
                        let (_, output) = self
                            .run_for(space, &target, RunTrigger::Rollback, change.user_id, None)
                            .await?;
                        match output {
                            Some(output) => Some(output.id),
                            None => {
                                return Err(crate::util::internal(
                                    "the run succeeded and its output is not stored",
                                )
                                .into());
                            }
                        }
                    }
                    None => None,
                };
                let mut stored = Err(Error::from(StoreError::Conflict));
                for _ in 0..CAS_ATTEMPTS {
                    let mut next = self.space(space.id).await?;
                    same_owner(space, &next)?;
                    next.active_version_id = Some(target.id);
                    if keep_settings {
                        // As stored now, with a key another person stored
                        // meanwhile (DB-31 (2)); checked as a whole.
                        self.check_merged(&next).await?;
                    } else {
                        next.settings = settings.clone();
                    }
                    next.updated_at = self.now();
                    // With the refresh of the variants (C18).
                    match self.activate_job(&next, output, &target).await {
                        Ok(activated) => {
                            stored = Ok(activated);
                            break;
                        }
                        Err(StoreError::Conflict) => {}
                        Err(StoreError::NotFound) => {
                            return Err(self.not_found_for(space, &target).await.into());
                        }
                        Err(e) => return Err(e.into()),
                    }
                }
                let activated = stored?;
                self.report_schedule_change(
                    space,
                    &space.settings.job,
                    &settings.job,
                    Some(change.user_id),
                    "rollback",
                    None,
                );
                self.report_variants_change(
                    space.id,
                    (&space.settings, &before_params),
                    (&settings, &target.params),
                    (Some(change.user_id), "rollback"),
                    json!({ "change": change.id.to_string() }),
                    None,
                );
                self.after_activation(
                    &activated,
                    Some(change.user_id),
                    &json!({ "change": change.id.to_string() }),
                )
                .await;
                self.refresh_output(space.id).await?;
                if let Some(environment) = target.environment_id {
                    let _ = inner.store.touch_environment(environment, self.now()).await;
                }
                self.event(
                    "version.activated",
                    space.id,
                    Some(change.user_id),
                    None,
                    json!({
                        "version": target.number,
                        "change": change.id.to_string(),
                        "output": output.map(|o| o.to_string()),
                    }),
                );
                self.binary_in_service("binary.activated", &target, change.user_id, &asked);
                Ok(())
            }
        }
    }

    /// The error of a rollback whose store refused the version: the one
    /// a request for a version the space does not keep gets, when the
    /// version was deleted after the rollback was asked for (retention
    /// may delete it meanwhile); otherwise the store's.
    async fn not_found_for(&self, space: &Space, target: &Version) -> Error {
        match self.inner.store.version(target.id).await {
            Ok(None) => Error::new(
                ErrorCode::RequestNotFound,
                format!(
                    "space `{}` has no version {} any more; `openseat versions` lists those \
                     it keeps",
                    space.name, target.number
                ),
            ),
            _ => StoreError::NotFound.into(),
        }
    }

    /// If what the instances were started for could not be stored, they
    /// go back to what the database says.
    async fn stored_or_resync<T>(
        &self,
        space: SpaceId,
        stored: Result<T>,
    ) -> std::result::Result<(), Failed> {
        match stored {
            Ok(_) => Ok(()),
            Err(error) => {
                self.resync(space).await;
                Err(error.into())
            }
        }
    }

    fn startup_timeout(&self, settings: &SpaceSettings, version: &Version) -> Result<Duration> {
        let config = &self.inner.config;
        Ok(resolve(
            settings,
            version.plan.defaults(),
            &config.server_defaults,
            &config.operator_limits,
        )?
        .startup_timeout
        .as_std())
    }

    /// Stores `settings` on the space: with `with`, together with it and
    /// on the revision of `read`; without, whoever else writes to it.
    async fn store_settings(
        &self,
        read: &Space,
        settings: &SpaceSettings,
        with: Option<&WithSettings>,
    ) -> Result<Space> {
        let Some(with) = with else {
            // Never whole settings: the keys that differ are laid on the
            // settings as they stand (DB-29 (1)).
            return self
                .store_patch(read, &SettingsPatch::between(&read.settings, settings))
                .await;
        };
        let mut next = read.clone();
        next.settings = settings.clone();
        if let Some(title) = &with.title {
            next.title = title.clone();
        }
        next.updated_at = self.now();
        Ok(self
            .inner
            .store
            .update_title_settings_and_self_access(&next, with.self_access)
            .await?)
    }

    /// Refuses with `conflict.revision` when the space changed after
    /// `read`. For a writer of whole settings that waited for the space's
    /// gate: a deployment that held it stored its own settings, which the
    /// ones worked out from `read` would replace.
    async fn unchanged_since(&self, read: &Space) -> Result<()> {
        if self.space(read.id).await?.revision != read.revision {
            return Err(StoreError::Conflict.into());
        }
        Ok(())
    }

    /// Makes `target` the active version of the service space `id`, where
    /// the space is stored and under its revision: read again and made
    /// again when another writer came first. With `own_settings` the
    /// version's settings replace the space's; without, the settings are
    /// left as they are stored, and are checked, as a whole, against the
    /// version's plan before anything is stored (DB-29 (3)).
    async fn activate_in_store(
        &self,
        read: &Space,
        target: &Version,
        own_settings: bool,
    ) -> Result<Space> {
        for _ in 0..CAS_ATTEMPTS {
            let mut space = self.space(read.id).await?;
            same_owner(read, &space)?;
            space.active_version_id = Some(target.id);
            if own_settings {
                space.settings = target.settings.clone();
            } else {
                self.check_merged(&space).await?;
            }
            space.updated_at = self.now();
            match self.inner.store.update_space(&space).await {
                Ok(stored) => return Ok(stored),
                Err(StoreError::Conflict) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Err(StoreError::Conflict.into())
    }

    /// Lays the keys of `patch` on the space's settings as they are in the
    /// database now, in the transaction of the write: the update is
    /// conditional on the revision it read, and is read and made again when
    /// another writer came first (DB-28 (1)). The merged settings are
    /// checked as a whole before they are stored, against the plan of the
    /// active version or its stand-in; a merge that is not valid is
    /// refused as a conflict and nothing is stored (DB-29 (3)).
    async fn store_patch(&self, read: &Space, patch: &SettingsPatch) -> Result<Space> {
        for _ in 0..CAS_ATTEMPTS {
            let mut space = self.space(read.id).await?;
            same_owner(read, &space)?;
            space.settings = patch.apply(&space.settings)?;
            self.check_merged(&space).await?;
            space.updated_at = self.now();
            match self.inner.store.update_space(&space).await {
                Ok(stored) => return Ok(stored),
                Err(StoreError::Conflict) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Err(StoreError::Conflict.into())
    }

    /// Refuses, as `conflict.revision`, settings that no deployment would
    /// accept for the space: two changes each valid alone can merge into
    /// such settings.
    async fn check_merged(&self, space: &Space) -> Result<()> {
        let version = self.active_version(space).await?;
        let invalid = |e: Error| {
            Error::new(
                ErrorCode::ConflictRevision,
                format!(
                    "the settings of space `{}` changed meanwhile and this change no longer \
                     goes with them, so nothing was stored: {}",
                    space.name, e.message
                ),
            )
        };
        if space.kind == SpaceKind::Job {
            let defaults = match &version {
                Some(version) => version.plan.defaults().clone(),
                None => SpaceSettings::default(),
            };
            return self
                .resolve_job(&space.settings, &defaults)
                .map(|_| ())
                .map_err(invalid);
        }
        let plan = version
            .and_then(|version| version.plan.service().cloned())
            .unwrap_or_else(stand_in_plan);
        let effective =
            crate::spec_builder::effective_settings(&space.settings, &plan, &self.inner.config)
                .map_err(invalid)?;
        per_user_needs_sign_in(effective.identity, space.visibility).map_err(invalid)
    }

    /// What follows the store of a change of settings: the owner's approval
    /// is recorded when what is stored is the settings this change made, and
    /// not when it holds more, a key another person set that the owner never
    /// saw (DB-29 (4)); the change then says so.
    async fn settings_stored(&self, change: &Change, made: &SpaceSettings, stored: &Space) {
        let note = self.settings_approval(change.user_id, made, stored).await;
        if let Some(note) = note
            && let Some(known) = locked(&self.inner.changes).get_mut(&change.id)
        {
            known.note = Some(note);
        }
    }

    /// Records the owner's approval of settings that were stored, when what
    /// is stored is `made`, the settings the change asked for; otherwise it
    /// records nothing and, for the owner's own change, returns what the
    /// answer says (DB-29 (4), DB-31 (3)).
    async fn settings_approval(
        &self,
        user: UserId,
        made: &SpaceSettings,
        stored: &Space,
    ) -> Option<String> {
        if &stored.settings == made {
            if let Err(e) = crate::approval::record(
                &*self.inner.store,
                stored,
                user,
                crate::approval::Part::Settings,
                self.now(),
            )
            .await
            {
                tracing::warn!(space = %stored.name, "the owner's approval was not recorded: {e}");
            }
            return None;
        }
        stored
            .owner
            .is_user(user)
            .then(|| APPROVAL_NOT_RECORDED.to_owned())
    }

    /// What a change says besides its error: for now, that the owner's
    /// approval was not recorded.
    pub fn change_note(&self, change: &Change) -> Option<String> {
        change
            .note
            .clone()
            .or_else(|| self.change_note_of(change.id))
    }

    fn change_note_of(&self, id: ChangeId) -> Option<String> {
        locked(&self.inner.changes)
            .get(&id)
            .and_then(|known| known.note.clone())
    }

    /// Whether replacing the space's settings with `settings` needs a
    /// change that replaces its instances, which
    /// [`Deployer::change_settings`] returns to follow instead of storing
    /// the settings at once. As the space is now: a deployment in between
    /// can change the answer.
    pub async fn settings_need_change(
        &self,
        space_id: SpaceId,
        settings: &SpaceSettings,
    ) -> Result<bool> {
        let space = self.space(space_id).await?;
        if space.kind == SpaceKind::Job {
            return Ok(false);
        }
        let Some(version) = self.active_version(&space).await? else {
            return Ok(false);
        };
        let current = self
            .spec_for(&space, &version, &space.settings, Default::default(), 0)
            .await?;
        let wanted = self
            .spec_for(&space, &version, settings, Default::default(), 0)
            .await?;
        Ok(current.spec_hash != wanted.spec_hash)
    }

    /// Replaces the space's own settings with `settings`.
    ///
    /// A change that touches only dispatch (limits on instances, timeouts,
    /// `assignment`, retention) is stored and applies at once; nothing is
    /// restarted. Any other change replaces the instances by the usual
    /// sequence, or at once with `force`, and is returned as a change to
    /// follow.
    ///
    /// `if_revision` is the revision the caller read, for `If-Match`.
    ///
    /// Errors: `settings.invalid`, `settings.reserved_name`,
    /// `plan.limit_exceeded`, `conflict.revision`.
    pub async fn change_settings(
        &self,
        space_id: SpaceId,
        user: UserId,
        settings: SpaceSettings,
        if_revision: Option<i64>,
        force: bool,
    ) -> Result<SettingsOutcome> {
        self.change_settings_with(space_id, user, settings, if_revision, force, None)
            .await
    }

    /// [`Deployer::change_settings`], storing `with` in the same
    /// transaction as the settings, on the revision read first (the one
    /// the caller read when `if_revision` is given): `conflict.revision`
    /// and nothing stored when the space changed meanwhile. Settings that
    /// need a change replacing the instances, which can still fail after
    /// it started, are refused with `request.invalid` while `with` is
    /// given, and nothing is started.
    pub async fn change_settings_with(
        &self,
        space_id: SpaceId,
        user: UserId,
        settings: SpaceSettings,
        if_revision: Option<i64>,
        force: bool,
        with: Option<&WithSettings>,
    ) -> Result<SettingsOutcome> {
        let inner = &self.inner;
        let space = self.space(space_id).await?;
        if if_revision.is_some_and(|revision| revision != space.revision) {
            return Err(StoreError::Conflict.into());
        }
        if space.kind == SpaceKind::Job {
            // A job has no instances to replace: the settings are checked
            // and stored, and the next run uses them.
            let defaults = match self.active_version(&space).await? {
                Some(version) => version.plan.defaults().clone(),
                None => SpaceSettings::default(),
            };
            self.resolve_job(&settings, &defaults)?;
            let names = crate::approval::changed_settings(&space.settings, &settings);
            let gate = self.gate(space_id);
            let _held = gate.lock().await;
            self.unchanged_since(&space).await?;
            let stored = self.store_settings(&space, &settings, with).await?;
            self.event(
                "space.settings_changed",
                space_id,
                Some(user),
                None,
                json!({ "restart": false, "names": names }),
            );
            let note = self.settings_approval(user, &settings, &stored).await;
            return Ok(SettingsOutcome::Applied(Box::new(stored), note));
        }
        let Some(version) = self.active_version(&space).await? else {
            // Nothing runs. The rules are checked without a content
            // type's defaults; the first deployment replaces the settings
            // with the project file's anyway.
            let effective = crate::spec_builder::effective_settings(
                &settings,
                &stand_in_plan(),
                &inner.config,
            )?;
            per_user_needs_sign_in(effective.identity, space.visibility)?;
            let names = crate::approval::changed_settings(&space.settings, &settings);
            let stored = self.store_settings(&space, &settings, with).await?;
            // Nothing runs, but who changed what is still the log's to say.
            self.event(
                "space.settings_changed",
                space_id,
                Some(user),
                None,
                json!({ "restart": false, "names": names }),
            );
            let note = self.settings_approval(user, &settings, &stored).await;
            return Ok(SettingsOutcome::Applied(Box::new(stored), note));
        };
        // The secrets do not matter for the comparison; they are the same
        // on both sides.
        let current = self
            .spec_for(&space, &version, &space.settings, Default::default(), 0)
            .await?;
        let wanted = self
            .spec_for(&space, &version, &settings, Default::default(), 0)
            .await?;
        per_user_needs_sign_in(wanted.settings.identity, space.visibility)?;
        if current.spec_hash != wanted.spec_hash {
            if with.is_some() {
                return Err(mixed_with_a_change(&space.name));
            }
            let change = self
                .begin_change(
                    space_id,
                    user,
                    ChangeKind::Settings,
                    Work::Settings {
                        patch: SettingsPatch::between(&space.settings, &settings),
                        made: Box::new(settings.clone()),
                        force,
                    },
                )
                .await?;
            return Ok(SettingsOutcome::Change(change));
        }

        let names = crate::approval::changed_settings(&space.settings, &settings);
        let gate = self.gate(space_id);
        let _held = gate.lock().await;
        self.unchanged_since(&space).await?;
        let stored = self.store_settings(&space, &settings, with).await?;
        if let Some(spec) = self.wanted_spec(space_id).await? {
            // The same hash: the dispatcher takes the new settings at once.
            let _ = inner
                .dispatcher
                .set_spec(space_id, spec, Gate::ReadyFirst)
                .wait()
                .await;
        }
        self.event(
            "space.settings_changed",
            space_id,
            Some(user),
            None,
            json!({ "restart": false, "names": names }),
        );
        let note = self.settings_approval(user, &settings, &stored).await;
        Ok(SettingsOutcome::Applied(Box::new(stored), note))
    }

    /// Sets a secret of the space. Without `force` the stored value
    /// changes only once an instance with the new value became ready.
    ///
    /// Errors: `settings.invalid` and `settings.reserved_name` for the
    /// name.
    pub async fn set_secret(
        &self,
        space_id: SpaceId,
        user: UserId,
        name: &str,
        value: &str,
        force: bool,
    ) -> Result<Change> {
        self.set_secret_expecting(space_id, user, name, value, force, None)
            .await
    }

    /// [`Deployer::set_secret`] that stores the value only if the secret is
    /// there (`Some(true)`) or is not (`Some(false)`) in the transaction of
    /// the write (DB-28 (2)); otherwise the change fails with
    /// `conflict.revision` and nothing is stored.
    pub async fn set_secret_expecting(
        &self,
        space_id: SpaceId,
        user: UserId,
        name: &str,
        value: &str,
        force: bool,
        expect: Option<bool>,
    ) -> Result<Change> {
        // A name neither database could index (C39), whatever else is
        // wrong with it.
        openseat_types::text::cap_indexed(name, "secret name")?;
        check_env_name(name)?;
        if value.contains('\0') {
            return Err(Error::new(
                ErrorCode::SettingsInvalid,
                "a secret's value may not contain a zero byte",
            ));
        }
        self.space(space_id).await?;
        let binding = secret_binding(&space_id.to_string(), name);
        let (key_id, ciphertext) =
            self.inner
                .sealer
                .seal(value.as_bytes(), &binding)
                .map_err(|e| {
                    Error::new(
                        ErrorCode::StorageDatabaseUnavailable,
                        format!(
                            "the secret cannot be encrypted ({e}); check the Hub's keys directory"
                        ),
                    )
                })?;
        self.begin_change(
            space_id,
            user,
            ChangeKind::Secrets,
            Work::Secret {
                changes: vec![(
                    SecretChange::Set {
                        name: name.to_owned(),
                        key_id,
                        ciphertext,
                    },
                    Some(value.to_owned()),
                )],
                force,
                batch: false,
                expect,
            },
        )
        .await
    }

    /// Sets and removes several secrets as one change (stage 3b), by the
    /// same sequence as setting one. Every name is checked before anything
    /// starts: one that may not be set refuses the whole request. Removing
    /// a secret that is not set is no error.
    pub async fn change_secrets(
        &self,
        space_id: SpaceId,
        user: UserId,
        set: &std::collections::BTreeMap<String, String>,
        unset: &[String],
        force: bool,
    ) -> Result<Change> {
        if set.is_empty() && unset.is_empty() {
            return Err(Error::new(
                ErrorCode::RequestInvalid,
                "name at least one secret to set or to remove",
            ));
        }
        if set.len().saturating_add(unset.len()) > MAX_BATCH_SECRETS {
            return Err(Error::new(
                ErrorCode::RequestInvalid,
                format!(
                    "the request names {} secrets; one request may name at most \
                     {MAX_BATCH_SECRETS}. Send the rest in another request",
                    set.len().saturating_add(unset.len())
                ),
            ));
        }
        for (name, value) in set {
            // A name neither database could index (C39), whatever else is
            // wrong with it.
            openseat_types::text::cap_indexed(name, "secret name")?;
            check_env_name(name)?;
            if value.contains('\0') {
                return Err(Error::new(
                    ErrorCode::SettingsInvalid,
                    format!(
                        "the value of `{name}` contains a zero byte, which a secret may not \
                         contain"
                    ),
                ));
            }
        }
        for name in unset {
            check_env_name(name)?;
            if set.contains_key(name) {
                return Err(Error::new(
                    ErrorCode::RequestInvalid,
                    format!("`{name}` is both set and removed; name it once"),
                ));
            }
        }
        self.space(space_id).await?;
        let mut changes = Vec::with_capacity(set.len() + unset.len());
        for (name, value) in set {
            let binding = secret_binding(&space_id.to_string(), name);
            let (key_id, ciphertext) = self.inner.sealer.seal(value.as_bytes(), &binding).map_err(
                |e| {
                    Error::new(
                        ErrorCode::StorageDatabaseUnavailable,
                        format!(
                            "the secret cannot be encrypted ({e}); check the Hub's keys directory"
                        ),
                    )
                },
            )?;
            changes.push((
                SecretChange::Set {
                    name: name.clone(),
                    key_id,
                    ciphertext,
                },
                Some(value.clone()),
            ));
        }
        for name in unset {
            changes.push((SecretChange::Delete { name: name.clone() }, None));
        }
        self.begin_change(
            space_id,
            user,
            ChangeKind::Secrets,
            Work::Secret {
                changes,
                force,
                batch: true,
                expect: None,
            },
        )
        .await
    }

    /// Stores the secret changes of one change: one of the single-secret
    /// routes as it always was, strictly, and a batch together, where
    /// removing a secret that is not set is no error.
    async fn store_secrets(
        &self,
        read: &Space,
        changes: &[(SecretChange, Option<String>)],
        batch: bool,
        expect: Option<bool>,
    ) -> std::result::Result<i64, StoreError> {
        let store = &self.inner.store;
        let space = read.id;
        let now = store.space(space).await?.ok_or(StoreError::NotFound)?;
        if now.owner != read.owner {
            return Err(StoreError::Conflict);
        }
        match changes {
            [(change, _)] if !batch => match expect {
                Some(present) => {
                    store
                        .change_secret_if(space, change, present, self.now())
                        .await
                }
                None => store.change_secret(space, change, self.now()).await,
            },
            _ => {
                let rows: Vec<SecretChange> =
                    changes.iter().map(|(change, _)| change.clone()).collect();
                store.change_secrets(space, &rows, self.now()).await
            }
        }
    }

    /// A batch without its removals of secrets that are not set. Read
    /// under the space's gate, so that nothing changes the secrets in
    /// between. Any other work is returned as it is.
    async fn without_absent_removals(&self, space: SpaceId, work: Work) -> Work {
        let Work::Secret {
            changes,
            force,
            batch: true,
            ..
        } = work
        else {
            return work;
        };
        // When the secrets cannot be read, the store decides as before.
        let Ok(stored) = self.inner.store.list_secrets(space).await else {
            return Work::Secret {
                changes,
                force,
                batch: true,
                expect: None,
            };
        };
        let changes = changes
            .into_iter()
            .filter(|(change, _)| match change {
                SecretChange::Delete { name } => stored.iter().any(|s| &s.name == name),
                SecretChange::Set { .. } => true,
            })
            .collect();
        Work::Secret {
            changes,
            force,
            batch: true,
            expect: None,
        }
    }

    /// Deletes a secret of the space, by the same sequence as setting one.
    pub async fn delete_secret(
        &self,
        space_id: SpaceId,
        user: UserId,
        name: &str,
        force: bool,
    ) -> Result<Change> {
        self.delete_secret_expecting(space_id, user, name, force, None)
            .await
    }

    /// [`Deployer::delete_secret`] with the check of
    /// [`Deployer::set_secret_expecting`].
    pub async fn delete_secret_expecting(
        &self,
        space_id: SpaceId,
        user: UserId,
        name: &str,
        force: bool,
        expect: Option<bool>,
    ) -> Result<Change> {
        if self.inner.store.secret(space_id, name).await?.is_none() {
            return Err(Error::new(
                ErrorCode::RequestNotFound,
                format!("the space has no secret `{}`", name.escape_default()),
            ));
        }
        self.begin_change(
            space_id,
            user,
            ChangeKind::Secrets,
            Work::Secret {
                changes: vec![(
                    SecretChange::Delete {
                        name: name.to_owned(),
                    },
                    None,
                )],
                force,
                batch: false,
                expect,
            },
        )
        .await
    }

    /// The kept version a rollback to `number` would activate, if the space
    /// may be rolled back to it by `user`: the checks of
    /// [`Deployer::activate_version`], made without making the change.
    ///
    /// Errors: `request.not_found` for a number the space does not keep,
    /// `backend.mismatch`, `version.not_understood`, `backend.not_allowed`,
    /// `binary.not_allowed`; `settings.invalid` for a version with an
    /// uploaded program when the settings it would run with, the space's own
    /// with `keep_settings`, do not go with it.
    pub async fn rollback_target(
        &self,
        space_id: SpaceId,
        user: UserId,
        number: u32,
        keep_settings: bool,
        asked: &Asked,
    ) -> Result<Version> {
        let space = self.space(space_id).await?;
        let version = self
            .inner
            .store
            .version_by_number(space_id, i64::from(number))
            .await?
            .ok_or_else(|| {
                Error::new(
                    ErrorCode::RequestNotFound,
                    format!(
                        "space `{}` has no version {number}; `openseat versions` lists those \
                         it keeps",
                        space.name
                    ),
                )
            })?;
        // A version of another backend is never activated, and the space's
        // backend must admit the user (C29, C31).
        self.check_rollback(&space, &version, user, asked).await?;
        // Asked again when the rollback is applied, where its spec is made.
        if crate::uploaded::is_uploaded(&version.plan)
            && let Some(plan) = version.plan.service()
        {
            let settings = if keep_settings {
                &space.settings
            } else {
                &version.settings
            };
            crate::spec_builder::effective_settings(settings, plan, &self.inner.config)?;
        }
        Ok(version)
    }

    /// Makes a kept version the active one again: a rollback. The
    /// settings stored with that version come back too, unless
    /// `keep_settings` is set.
    pub async fn activate_version(
        &self,
        space_id: SpaceId,
        user: UserId,
        number: u32,
        keep_settings: bool,
        asked: Asked,
    ) -> Result<Change> {
        let version = self
            .rollback_target(space_id, user, number, keep_settings, &asked)
            .await?;
        self.begin_change(
            space_id,
            user,
            ChangeKind::Rollback,
            Work::Rollback {
                version: Box::new(version),
                keep_settings,
                asked,
            },
        )
        .await
    }

    /// As [`Deployer::activate_version`], for a rollback a review showed:
    /// the version by its id, and the version that serves as the review
    /// gave it. It is refused (`review.object_changed`) when either is not
    /// as shown, or when another change of the space is not over, so that a
    /// rollback never runs on versions other than those it was shown on. The
    /// check and the beginning are made under the space's gate.
    #[allow(clippy::too_many_arguments)]
    pub async fn activate_version_shown(
        &self,
        space_id: SpaceId,
        user: UserId,
        version: VersionId,
        serving: Option<VersionId>,
        keep_settings: bool,
        shown_revision: Option<i64>,
        asked: Asked,
    ) -> Result<Change> {
        let changed = || {
            Error::new(
                ErrorCode::ReviewObjectChanged,
                "The versions of the space changed after this review was prepared, so the \
                 review makes nothing of what it shows. Prepare the change again.",
            )
        };
        let gate = self.gate(space_id);
        let _held = gate.lock().await;
        let space = self.space(space_id).await?;
        let Some(shown) = self.inner.store.version(version).await? else {
            return Err(changed());
        };
        // Settings that come back were shown as a difference from the
        // settings the space had: they are those of the revision shown.
        if shown.space_id != space_id
            || space.active_version_id != serving
            || shown_revision.is_some_and(|revision| space.revision != revision)
        {
            return Err(changed());
        }
        let pending = self.inner.store.list_unfinished_changes().await?;
        if pending.iter().any(|c| c.space_id == space_id) {
            return Err(changed());
        }
        let target = self
            .rollback_target(
                space_id,
                user,
                u32::try_from(shown.number).unwrap_or(0),
                keep_settings,
                &asked,
            )
            .await?;
        if target.id != version {
            return Err(changed());
        }
        self.begin_change(
            space_id,
            user,
            ChangeKind::Rollback,
            Work::Rollback {
                version: Box::new(target),
                keep_settings,
                asked,
            },
        )
        .await
    }

    /// Whether the space may have this visibility with the settings it
    /// has: a space with one instance per user cannot be public.
    ///
    /// Errors: `settings.invalid`.
    pub async fn check_visibility(&self, space_id: SpaceId, visibility: Visibility) -> Result<()> {
        let space = self.space(space_id).await?;
        if space.kind == SpaceKind::Job {
            return Ok(());
        }
        let plan = match self.active_version(&space).await? {
            Some(version) => version.plan.service().cloned(),
            None => None,
        };
        let plan = plan.unwrap_or_else(stand_in_plan);
        // Settings that are stored were valid when they were stored; if
        // they no longer resolve, they cannot ask for an instance per
        // user either.
        let Ok(effective) =
            crate::spec_builder::effective_settings(&space.settings, &plan, &self.inner.config)
        else {
            return Ok(());
        };
        per_user_needs_sign_in(effective.identity, visibility)
    }

    /// The addresses of the space: the one made from its name first, then
    /// its aliases by value.
    pub async fn addresses(&self, space_id: SpaceId) -> Result<Vec<Address>> {
        Ok(self.inner.store.addresses_of_space(space_id).await?)
    }

    /// The URL of an address, as `content.mode` forms it.
    pub fn address_url(&self, address: &Address) -> String {
        self.inner
            .config
            .address_url(address.value.as_str(), address.kind)
    }

    /// The address of the space with this value.
    async fn address_of(&self, space: &Space, value: &str) -> Result<Address> {
        let found = self.inner.store.address_by_value(value).await?;
        found.filter(|a| a.space_id == space.id).ok_or_else(|| {
            Error::new(
                ErrorCode::RequestNotFound,
                format!("space `{}` has no address `{value}`", space.name),
            )
        })
    }

    async fn store_primary(&self, space: &Space, value: &str) -> Result<Address> {
        same_owner(space, &self.space(space.id).await?)?;
        let stored = self
            .inner
            .store
            .set_primary_address(space.id, value, self.now())
            .await?;
        stored.ok_or_else(|| {
            Error::new(
                ErrorCode::RequestNotFound,
                format!("space `{}` has no address `{value}` any more", space.name),
            )
        })
    }

    /// Adds an alias to the space. It serves at once; nothing is
    /// restarted, because the primary address is as it was.
    ///
    /// Errors: `conflict.address_taken` when the value is a reserved name
    /// or an address already, of this space or another;
    /// `conflict.address_limit` when the space has as many aliases as
    /// `limits.aliases_per_space` allows.
    pub async fn add_alias(
        &self,
        space_id: SpaceId,
        user: UserId,
        value: &SpaceName,
    ) -> Result<Address> {
        let inner = &self.inner;
        let space = self.space(space_id).await?;
        if value.is_reserved() {
            return Err(Error::new(
                ErrorCode::ConflictAddressTaken,
                format!("`{value}` is a reserved name and cannot be an address of a space"),
            ));
        }
        if value.has_encoded_form() {
            return Err(Error::new(
                ErrorCode::RequestInvalid,
                format!(
                    "`{value}` cannot be an alias: a name with `--` as its third and fourth \
                     characters is the form of an encoded international name. Choose another."
                ),
            ));
        }
        let now = self.now();
        let alias = Address {
            id: AddressId::new(),
            created_at: now,
            updated_at: now,
            revision: 1,
            space_id,
            kind: AddressKind::Alias,
            value: value.to_string(),
            is_primary: false,
        };
        let limit = inner.config.aliases_per_space;
        match inner.store.insert_address(&alias, limit).await {
            Ok(AddressAdded::Added) => {}
            Ok(AddressAdded::LimitReached) => {
                return Err(Error::new(
                    ErrorCode::ConflictAddressLimit,
                    format!(
                        "space `{}` has {limit} aliases already, which is as many as this \
                         server allows (`limits.aliases_per_space`). Remove one first",
                        space.name
                    ),
                ));
            }
            Err(StoreError::NameTaken) => {
                return Err(Error::new(
                    ErrorCode::ConflictAddressTaken,
                    format!(
                        "`{value}` is the name or an alias of a space already; an address \
                         belongs to one space"
                    ),
                ));
            }
            Err(e) => return Err(e.into()),
        }
        self.event(
            "space.address_added",
            space_id,
            Some(user),
            None,
            json!({ "address": value.as_str(), "kind": "alias" }),
        );
        Ok(alias)
    }

    /// Adds a custom domain to the space. The caller has checked that the
    /// name may be attached. It serves once a certificate covers it, or at
    /// once where TLS ends in front of the Hub. With `make_primary` it
    /// becomes the primary address: the instances are replaced by the usual
    /// sequence, which the returned change follows.
    ///
    /// Errors: `conflict.address_taken` when the name is an address
    /// already, of this space or another; `conflict.address_limit` when the
    /// space has as many domains as `limits.domains_per_space` allows.
    pub async fn add_domain(
        &self,
        space_id: SpaceId,
        user: UserId,
        value: &DomainName,
        make_primary: bool,
    ) -> Result<(Address, Option<Change>)> {
        let inner = &self.inner;
        let space = self.space(space_id).await?;
        let now = self.now();
        let domain = Address {
            id: AddressId::new(),
            created_at: now,
            updated_at: now,
            revision: 1,
            space_id,
            kind: AddressKind::Domain,
            value: value.to_string(),
            is_primary: false,
        };
        let limit = inner.config.domains_per_space;
        match inner.store.insert_address(&domain, limit).await {
            Ok(AddressAdded::Added) => {}
            Ok(AddressAdded::LimitReached) => {
                return Err(Error::new(
                    ErrorCode::ConflictAddressLimit,
                    format!(
                        "space `{}` has {limit} custom domains already, which is as many as \
                         this server allows (`limits.domains_per_space`). Remove one first",
                        space.name
                    ),
                ));
            }
            Err(StoreError::NameTaken) => {
                return Err(Error::new(
                    ErrorCode::ConflictAddressTaken,
                    format!(
                        "`{value}` is an address of a space already; an address belongs to one space"
                    ),
                ));
            }
            Err(e) => return Err(e.into()),
        }
        self.event(
            "space.address_added",
            space_id,
            Some(user),
            None,
            json!({ "address": value.as_str(), "kind": "domain" }),
        );
        let change = if make_primary {
            Some(
                self.set_primary_address(space_id, user, value.as_str())
                    .await?,
            )
        } else {
            None
        };
        Ok((domain, change))
    }

    /// Removes an alias or a custom domain of the space. It stops serving
    /// at once, and the content sessions issued for it end.
    ///
    /// Errors: `request.not_found` when the space has no such address;
    /// `request.invalid` for the address made from the space's name, which
    /// cannot be removed, and for the primary address, which the space's
    /// instances were told: another address is made primary first.
    pub async fn remove_address(&self, space_id: SpaceId, user: UserId, value: &str) -> Result<()> {
        let space = self.space(space_id).await?;
        // Under the gate, so that the alias does not become primary
        // between the check and the removal.
        let gate = self.gate(space_id);
        let _held = gate.lock().await;
        let address = self.address_of(&space, value).await?;
        if address.kind == AddressKind::Generated {
            return Err(Error::new(
                ErrorCode::RequestInvalid,
                format!(
                    "`{value}` is the address made from the name of the space; it cannot be \
                     removed"
                ),
            ));
        }
        if address.is_primary {
            return Err(Error::new(
                ErrorCode::RequestInvalid,
                format!(
                    "`{value}` is the primary address of space `{0}`. Make another address \
                     the primary one first: `openseat addresses set-primary {0} {0}`",
                    space.name
                ),
            ));
        }
        let removed = self
            .inner
            .store
            .delete_address(space_id, value, self.now())
            .await?;
        if removed.is_none() {
            return Err(Error::new(
                ErrorCode::RequestNotFound,
                format!("space `{}` has no address `{value}`", space.name),
            ));
        }
        self.event(
            "space.address_removed",
            space_id,
            Some(user),
            None,
            json!({ "address": value, "kind": address.kind.as_str() }),
        );
        Ok(())
    }

    /// Makes one address of the space its primary address: the one in
    /// `OPENSEAT_URL`. The instances are replaced by the usual sequence,
    /// and the choice is stored once an instance that was told the new
    /// address is ready. Returned as a change to follow.
    ///
    /// Errors: `request.not_found` when the space has no such address.
    pub async fn set_primary_address(
        &self,
        space_id: SpaceId,
        user: UserId,
        value: &str,
    ) -> Result<Change> {
        let space = self.space(space_id).await?;
        self.address_of(&space, value).await?;
        self.begin_change(
            space_id,
            user,
            ChangeKind::Address,
            Work::Primary {
                value: value.to_owned(),
            },
        )
        .await
    }

    /// Replaces every instance of the space with a fresh one of the same
    /// spec.
    pub async fn restart(&self, space_id: SpaceId, user: UserId) -> Result<Change> {
        let space = self.space_to_run(space_id).await?;
        if space.kind == SpaceKind::Job {
            return Err(no_instances(&space));
        }
        if space.active_version_id.is_none() {
            return Err(not_deployed(&space));
        }
        self.begin_change(space_id, user, ChangeKind::Restart, Work::Restart)
            .await
    }

    /// Waits until the change has ended and returns it.
    pub async fn wait_change(&self, id: ChangeId) -> Result<Change> {
        let done = locked(&self.inner.changes)
            .get(&id)
            .map(|known| known.done.clone());
        if let Some(mut done) = done {
            let _ = done.wait_for(|done| *done).await;
        }
        self.inner.store.change(id).await?.ok_or_else(|| {
            Error::new(
                ErrorCode::RequestNotFound,
                format!("there is no change `{id}`"),
            )
        })
    }

    /// The error of a failed change. The message, the instance's reason
    /// and its last output are kept in memory and in the event log; after
    /// a Hub restart only the code stored with the change remains.
    pub fn change_error(&self, change: &Change) -> Option<ErrorBody> {
        let code = change.error_code?;
        let known = locked(&self.inner.changes)
            .get(&change.id)
            .and_then(|known| known.error.clone());
        Some(known.unwrap_or_else(|| {
            ErrorBody::from(Error::new(
                code,
                "the change failed; `openseat events` has the details",
            ))
        }))
    }
}

fn secret_name(change: &SecretChange) -> &str {
    match change {
        SecretChange::Set { name, .. } | SecretChange::Delete { name } => name,
    }
}

/// One instance per user needs a user: a public space is open to visitors
/// who are not signed in, and there is nobody to start their instance for.
pub(crate) fn per_user_needs_sign_in(identity: Identity, visibility: Visibility) -> Result<()> {
    if identity == Identity::Start && visibility == Visibility::Public {
        return Err(Error::new(
            ErrorCode::SettingsInvalid,
            "`identity = \"start\"` cannot be used on a space with `visibility = \"public\"`: \
             an instance is started for one signed-in user, and a public space is open to \
             visitors who are not signed in",
        ));
    }
    Ok(())
}

/// The refusal of settings that restart the space's instances, asked for
/// together with a title or the self-access permission.
pub fn mixed_with_a_change(name: &SpaceName) -> Error {
    Error::new(
        ErrorCode::RequestInvalid,
        format!(
            "These settings of space `{name}` restart its instances, which can still fail after \
             the request is answered; nothing was changed. Change them in a request without a \
             title or `self_access`, and those in a request of their own."
        ),
    )
}

fn not_deployed(space: &Space) -> Error {
    Error::new(
        ErrorCode::SpaceNotDeployed,
        format!(
            "space `{}` has no active version; deploy it first",
            space.name
        ),
    )
}

fn no_instances(space: &Space) -> Error {
    Error::new(
        ErrorCode::RequestInvalid,
        format!(
            "space `{}` is a script or a document and has no instances to restart; start a \
             run with `openseat run {}`",
            space.name, space.name
        ),
    )
}
