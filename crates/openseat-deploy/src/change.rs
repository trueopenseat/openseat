//! Changes to what a space runs without a new bundle: settings, secrets,
//! a rollback to a kept version, and a restart.
//!
//! All of them follow the sequence of the core specification, section 9:
//! one instance with the new spec is started and must become ready before
//! the existing instances drain. What is stored follows what runs: a
//! change that is not forced is written to the database only after its
//! instance became ready, so a change that fails leaves the stored
//! settings and secrets as they were, which is what still serves. A
//! forced change is written first and replaces the instances at once.

use crate::{Deployer, KnownChange, locked};
use openseat_dispatch::{ChangeHandle, Gate};
use openseat_secrets::secret_binding;
use openseat_store::model::{
    Change, ChangeKind, ChangeState, SecretChange, Space, SpaceKind, Version,
};
use openseat_store::repo::{Store, StoreError};
use openseat_types::api::ErrorBody;
use openseat_types::api::runs::RunTrigger;
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::id::{ChangeId, SpaceId, UserId};
use openseat_types::plan::{PLAN_VERSION, Plan, Readiness, Routing, SlotUnit};
use openseat_types::settings::{SpaceSettings, check_env_name, resolve};
use serde_json::json;
use std::time::Duration;
use tokio::sync::watch;

/// How many finished changes are remembered with their full error.
const KNOWN_CHANGES: usize = 2048;
const CAS_ATTEMPTS: usize = 8;

/// The answer to a settings change.
#[derive(Clone, Debug, PartialEq)]
pub enum SettingsOutcome {
    /// Only dispatch settings changed. They are in effect and nothing was
    /// restarted.
    Applied(Box<Space>),
    /// Instances must be replaced; the change says how that goes.
    Change(Change),
}

/// What a change does once it holds the space's gate.
enum Work {
    Settings {
        settings: Box<SpaceSettings>,
        force: bool,
    },
    Secret {
        change: SecretChange,
        value: Option<String>,
        force: bool,
    },
    Rollback {
        version: Box<Version>,
        keep_settings: bool,
    },
    Restart,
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
        routing: Routing { websocket: false },
        defaults: SpaceSettings::default(),
    };
    plan.defaults.capacity.slots_per_instance = Some(1);
    plan
}

impl<S: Store + 'static> Deployer<S> {
    async fn active_version(&self, space: &Space) -> Result<Option<Version>> {
        match space.active_version_id {
            Some(id) => Ok(self.inner.store.version(id).await?),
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
        };
        inner.store.insert_change(&change).await?;
        let change = inner.store.change(change.id).await?.unwrap_or(change);
        let (done_tx, done_rx) = watch::channel(false);
        {
            let mut known = locked(&inner.changes);
            known.insert(
                change.id,
                KnownChange {
                    done: done_rx,
                    error: None,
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
            json!({ "change": change.id.to_string(), "kind": kind.as_str() }),
        );
        let deployer = self.clone();
        let row = change.clone();
        tokio::spawn(async move {
            let id = row.id;
            let worker = {
                let deployer = deployer.clone();
                tokio::spawn(async move { deployer.run_change(row, work).await })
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

    async fn run_change(&self, mut change: Change, work: Work) {
        let inner = &self.inner;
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
                self.apply(&change, work).await
            }
            Err(e) => Err(e.into()),
        };
        drop(held);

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
        let space = self.space(change.space_id).await?;
        let version = self.active_version(&space).await?;
        if space.kind == SpaceKind::Job {
            return self.apply_to_job(change, &space, work).await;
        }
        match work {
            Work::Restart => {
                let Some(version) = version else {
                    return Err(not_deployed(&space).into());
                };
                let startup = self.startup_timeout(&space.settings, &version)?;
                let handle = inner.dispatcher.restart(space.id, Gate::ReadyFirst);
                self.rollout(space.id, handle, startup).await
            }
            Work::Settings { settings, force } => {
                let settings = *settings;
                let Some(version) = version else {
                    self.store_space(space.id, |s| s.settings = settings.clone())
                        .await?;
                    return Ok(());
                };
                let secrets = self.open_secrets(space.id).await?;
                let spec = self
                    .spec_for(&space, &version, &settings, secrets, space.secrets_revision)
                    .await?;
                let startup = spec.settings.startup_timeout.as_std();
                if force {
                    self.store_space(space.id, |s| s.settings = settings.clone())
                        .await?;
                    let handle = inner.dispatcher.set_spec(space.id, spec, Gate::Force);
                    return self.rollout(space.id, handle, startup).await;
                }
                let handle = inner.dispatcher.set_spec(space.id, spec, Gate::ReadyFirst);
                self.rollout(space.id, handle, startup).await?;
                self.stored_or_resync(
                    space.id,
                    self.store_space(space.id, |s| s.settings = settings.clone())
                        .await,
                )
                .await
            }
            Work::Secret {
                change: secret,
                value,
                force,
            } => {
                let Some(version) = version else {
                    inner
                        .store
                        .change_secret(space.id, &secret, self.now())
                        .await?;
                    return Ok(());
                };
                let startup = self.startup_timeout(&space.settings, &version)?;
                if force {
                    // Revoking a leaked secret: the stored value changes
                    // whatever becomes of the instances.
                    inner
                        .store
                        .change_secret(space.id, &secret, self.now())
                        .await?;
                    let Some(spec) = self.wanted_spec(space.id).await? else {
                        return Ok(());
                    };
                    let handle = inner.dispatcher.set_spec(space.id, spec, Gate::Force);
                    return self.rollout(space.id, handle, startup).await;
                }
                // The new value is tried before it is stored.
                let mut secrets = self.open_secrets(space.id).await?;
                let name = match &secret {
                    SecretChange::Set { name, .. } | SecretChange::Delete { name } => name.clone(),
                };
                match value {
                    Some(value) => secrets.insert(name, value),
                    None => secrets.remove(&name),
                };
                let next_revision = space.secrets_revision + 1;
                let spec = self
                    .spec_for(&space, &version, &space.settings, secrets, next_revision)
                    .await?;
                let handle = inner.dispatcher.set_spec(space.id, spec, Gate::ReadyFirst);
                self.rollout(space.id, handle, startup).await?;
                let stored = inner
                    .store
                    .change_secret(space.id, &secret, self.now())
                    .await;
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
            Work::Rollback {
                version: target,
                keep_settings,
            } => {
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
                let stored = self
                    .store_space(space.id, |s| {
                        s.active_version_id = Some(target.id);
                        s.settings = settings.clone();
                    })
                    .await;
                self.stored_or_resync(space.id, stored).await?;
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
            Work::Settings { settings, .. } => {
                let settings = *settings;
                self.store_space(space.id, |s| s.settings = settings.clone())
                    .await?;
                Ok(())
            }
            Work::Secret { change: secret, .. } => {
                inner
                    .store
                    .change_secret(space.id, &secret, self.now())
                    .await?;
                Ok(())
            }
            Work::Rollback {
                version: target,
                keep_settings,
            } => {
                let Some(job) = target.plan.job().cloned() else {
                    return Err(no_instances(space).into());
                };
                let settings = if keep_settings {
                    space.settings.clone()
                } else {
                    target.settings.clone()
                };
                self.resolve_job(&settings, &job.defaults)?;
                // The version's most recent kept output comes back. If it
                // has none and is a document, it is rendered first, as a
                // deployment would.
                let output = match self.kept_output_of(space.id, target.id).await? {
                    Some(output) => Some(output.id),
                    None if job.run_on_deploy => {
                        let (_, output) = self
                            .run_for(
                                space,
                                &target,
                                RunTrigger::Rollback,
                                change.user_id,
                                None,
                                None,
                            )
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
                    next.active_version_id = Some(target.id);
                    next.settings = settings.clone();
                    next.updated_at = self.now();
                    match inner.store.activate_job_version(&next, output).await {
                        Ok(space) => {
                            stored = Ok(space);
                            break;
                        }
                        Err(StoreError::Conflict) => {}
                        Err(e) => return Err(e.into()),
                    }
                }
                stored?;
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
                Ok(())
            }
        }
    }

    /// If what the instances were started for could not be stored, they
    /// go back to what the database says.
    async fn stored_or_resync(
        &self,
        space: SpaceId,
        stored: Result<Space>,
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

    /// Changes the stored space, whoever else writes to it.
    async fn store_space(&self, id: SpaceId, change: impl Fn(&mut Space)) -> Result<Space> {
        for _ in 0..CAS_ATTEMPTS {
            let mut space = self.space(id).await?;
            change(&mut space);
            space.updated_at = self.now();
            match self.inner.store.update_space(&space).await {
                Ok(stored) => return Ok(stored),
                Err(StoreError::Conflict) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Err(StoreError::Conflict.into())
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
            let gate = self.gate(space_id);
            let _held = gate.lock().await;
            let stored = self
                .store_space(space_id, |s| s.settings = settings.clone())
                .await?;
            self.event(
                "space.settings_changed",
                space_id,
                Some(user),
                None,
                json!({ "restart": false }),
            );
            return Ok(SettingsOutcome::Applied(Box::new(stored)));
        }
        let Some(version) = self.active_version(&space).await? else {
            // Nothing runs. The rules are checked without a content
            // type's defaults; the first deployment replaces the settings
            // with the project file's anyway.
            crate::spec_builder::effective_settings(&settings, &stand_in_plan(), &inner.config)?;
            let stored = self
                .store_space(space_id, |s| s.settings = settings.clone())
                .await?;
            return Ok(SettingsOutcome::Applied(Box::new(stored)));
        };
        // The secrets do not matter for the comparison; they are the same
        // on both sides.
        let current = self
            .spec_for(&space, &version, &space.settings, Default::default(), 0)
            .await?;
        let wanted = self
            .spec_for(&space, &version, &settings, Default::default(), 0)
            .await?;
        if current.spec_hash != wanted.spec_hash {
            let change = self
                .begin_change(
                    space_id,
                    user,
                    ChangeKind::Settings,
                    Work::Settings {
                        settings: Box::new(settings),
                        force,
                    },
                )
                .await?;
            return Ok(SettingsOutcome::Change(change));
        }

        let gate = self.gate(space_id);
        let _held = gate.lock().await;
        let stored = self
            .store_space(space_id, |s| s.settings = settings.clone())
            .await?;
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
            json!({ "restart": false }),
        );
        Ok(SettingsOutcome::Applied(Box::new(stored)))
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
                change: SecretChange::Set {
                    name: name.to_owned(),
                    key_id,
                    ciphertext,
                },
                value: Some(value.to_owned()),
                force,
            },
        )
        .await
    }

    /// Deletes a secret of the space, by the same sequence as setting one.
    pub async fn delete_secret(
        &self,
        space_id: SpaceId,
        user: UserId,
        name: &str,
        force: bool,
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
                change: SecretChange::Delete {
                    name: name.to_owned(),
                },
                value: None,
                force,
            },
        )
        .await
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
    ) -> Result<Change> {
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
        self.begin_change(
            space_id,
            user,
            ChangeKind::Rollback,
            Work::Rollback {
                version: Box::new(version),
                keep_settings,
            },
        )
        .await
    }

    /// Replaces every instance of the space with a fresh one of the same
    /// spec.
    pub async fn restart(&self, space_id: SpaceId, user: UserId) -> Result<Change> {
        let space = self.space(space_id).await?;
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
