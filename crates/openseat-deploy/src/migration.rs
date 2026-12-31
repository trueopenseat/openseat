//! The migration of a deployment (EL5): the command `before_start` of a
//! service's plan. It runs once, as a run of the space with the trigger
//! `migrate`, after the environment is ready and before the first instance
//! of the new version starts. The version before serves all the while, and
//! goes on when the migration fails.
//!
//! Only a deployment has this step. A rollback, an activation, a restart and
//! a change of settings or secrets start a version whose migration ran when
//! it was deployed, and a rebuild builds that same version again.

use crate::Deployer;
use crate::deployment::Run;
use crate::runner::RenderOf;
use openseat_store::model::{DeploymentState, Space, Version};
use openseat_store::repo::Store;
use openseat_types::api::deployments::DeploymentTrigger;
use openseat_types::api::runs::RunTrigger;
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::id::SpaceId;
use openseat_types::plan::{
    JobMark, JobPlan, Placeholders, Plan, RunPlan, Tools, VersionPlan, Workdir,
};

/// What a migration that began may leave behind.
const NOT_UNDONE: &str =
    "A part of the changes may already be in the database, and the Hub does not undo them.";

/// What a migration that never began leaves behind.
const UNCHANGED: &str = "The database was not changed by it.";

/// Whether a deployment with this trigger runs the migration of `plan`.
pub(crate) fn applies(plan: &VersionPlan, trigger: DeploymentTrigger) -> bool {
    let VersionPlan::Service(plan) = plan else {
        return false;
    };
    plan.before_start.is_some()
        && match trigger {
            DeploymentTrigger::Request | DeploymentTrigger::Follow => true,
            // The version a rebuild builds again has migrated already.
            // `Unknown` is never stored.
            DeploymentTrigger::Rebuild | DeploymentTrigger::Unknown => false,
        }
}

/// The job that the run of a migration is: the plan's command in the
/// environment of an instance. It has no output, no copy of the bundle and
/// no loopback interface. `None` for a plan without `before_start`.
///
/// A variable of the plan that names the socket is left out: a migration
/// listens on nothing.
pub(crate) fn job_of(plan: &Plan) -> Option<JobPlan> {
    let without_socket = Placeholders {
        tools: Tools::Any,
        ..Placeholders::default()
    };
    Some(JobPlan {
        kind: JobMark::Job,
        plan_version: plan.plan_version,
        environment: Some(plan.environment.clone()),
        run: RunPlan {
            command: plan.before_start.clone()?,
            env: plan
                .launch
                .env
                .iter()
                .filter(|(_, text)| without_socket.substitute(text).is_ok())
                .map(|(name, text)| (name.clone(), text.clone()))
                .collect(),
            workdir: Workdir::Bundle,
            loopback: false,
        },
        outputs: None,
        run_on_deploy: false,
        defaults: plan.defaults.clone(),
        build: Vec::new(),
        params: None,
    })
}

/// `message` with a full stop, so that a sentence can follow it.
pub(crate) fn sentence(message: &str) -> String {
    format!("{}.", message.trim_end().trim_end_matches('.'))
}

/// Which version a space has after a deployment that failed. `serves`: it
/// had an active version.
pub(crate) fn still_active(serves: bool) -> &'static str {
    if serves {
        "The previous version is still active."
    } else {
        "No version of this space is active yet."
    }
}

/// The message of a deployment that failed after its migration succeeded.
pub(crate) fn with_its_changes(message: &str) -> String {
    let message = sentence(message);
    format!(
        "{message} The migration of this deployment succeeded, and its changes stay in the \
         database."
    )
}

impl<S: Store + 'static> Deployer<S> {
    /// Runs the migration of `version` and waits for its end. The caller
    /// holds the space's gate; the deployment is `migrating` meanwhile.
    ///
    /// Errors: `deploy.migration_failed`, `deploy.migration_timeout`,
    /// `run.lost` when the Hub does not know how far it came,
    /// `deploy.in_progress` when it waited for too long to begin, and
    /// `deploy.cancelled` when the deployment was cancelled. A run that a
    /// backend refused keeps that code, and so does a value of the space
    /// that does not open (`storage.database_unavailable`).
    pub(crate) async fn migrate(
        &self,
        run: &mut Run,
        space: &Space,
        version: &Version,
    ) -> Result<()> {
        self.enter(run, DeploymentState::Migrating).await?;
        let serves = space.active_version_id.is_some();
        // The run opens them again. Here nothing is asked for yet, so a value
        // that does not open is no run that was lost.
        if let Err(error) = self.values_open(space, version).await {
            return Err(failed(error, false, serves));
        }
        let of = RenderOf {
            deployment: run.row.id,
            log: &run.log,
            cancel: &run.cancel,
        };
        let ended = self
            .run_for(
                space,
                version,
                RunTrigger::Migrate,
                run.row.user_id,
                Some(of),
            )
            .await;
        match ended {
            Ok((ended, _)) => {
                run.row.run_id = Some(ended.id);
                run.migrated = true;
                run.log.hub("the migration succeeded");
                Ok(())
            }
            Err(mut error) => {
                // Cancelled at another node: the holder may have ended the
                // run for it before this task was asked to stop.
                if error.code != ErrorCode::DeployCancelled
                    && self.is_deployment_cancelled(run.row.id).await
                {
                    error = crate::deployment::cancelled();
                }
                let began = self.migration_began(run).await;
                Err(failed(error, began, serves))
            }
        }
    }

    /// Whether the migration of `version` succeeded, or it has none. A
    /// version whose migration did not is not activated by anybody.
    ///
    /// A version is stored when its deployment makes it active, which is
    /// after its migration. The one stored earlier is that of a deployment
    /// whose space another node holds (`run_for`): it has no
    /// `definition_version`, and only the rows of its run, its deployment or
    /// its space show that its migration succeeded.
    pub(crate) async fn has_migrated(&self, version: &Version) -> Result<bool> {
        let migrates = version
            .plan
            .service()
            .is_some_and(|plan| plan.before_start.is_some());
        if !migrates || !version.definition_version.is_empty() {
            return Ok(true);
        }
        Ok(self.inner.store.migration_succeeded(version.id).await?)
    }

    /// The versions of a space, newest first, without one whose migration
    /// has not succeeded ([`Deployer::has_migrated`]).
    pub async fn versions_of(&self, space: SpaceId) -> Result<Vec<Version>> {
        let mut versions = Vec::new();
        for version in self.inner.store.list_versions(space).await? {
            if self.has_migrated(&version).await? {
                versions.push(version);
            }
        }
        Ok(versions)
    }

    /// Whether the secrets of the space open, and what the Hub made for it
    /// ([`Deployer::generated_env`]).
    async fn values_open(&self, space: &Space, version: &Version) -> Result<()> {
        let secrets = self.open_secrets(space.id).await?;
        if let Some(plan) = version.plan.service() {
            let given = [&secrets, &version.settings.launch.env, &plan.launch.env];
            self.generated_env(space, &plan.environment, &given).await?;
        }
        Ok(())
    }

    /// Whether a node took the run of this deployment's migration. `true`
    /// when that cannot be read: the text then claims no more than is known.
    async fn migration_began(&self, run: &Run) -> bool {
        let store = &self.inner.store;
        let row = match store.deployment(run.row.id).await {
            Ok(Some(row)) => row,
            Ok(None) | Err(_) => return true,
        };
        // Named right after it was stored, and taken only then.
        let Some(id) = row.run_id else {
            return false;
        };
        match store.run(id).await {
            Ok(Some(migration)) => migration.started_at.is_some(),
            Ok(None) | Err(_) => true,
        }
    }
}

/// The error of a deployment whose migration ended with `error`. `began`:
/// the program may have run. `serves`: the space has an active version.
fn failed(error: Error, began: bool, serves: bool) -> Error {
    let active = still_active(serves);
    let why = error.message.trim_end().trim_end_matches('.');
    let mut detail = error.detail.clone();
    // Who cancels the run of the migration cancels its deployment.
    let code = match error.code {
        ErrorCode::RunCancelled => ErrorCode::DeployCancelled,
        code => code,
    };
    let (code, message) = match code {
        ErrorCode::DeployCancelled if began => (
            code,
            format!(
                "the deployment was cancelled during its migration. {active} {NOT_UNDONE} The \
                 next deployment runs the migration again."
            ),
        ),
        ErrorCode::DeployCancelled => (
            code,
            format!(
                "the deployment was cancelled before its migration started. {UNCHANGED} {active}"
            ),
        ),
        ErrorCode::RunTimedOut => (
            ErrorCode::DeployMigrationTimeout,
            format!(
                "the migration did not succeed: {why}. {active} {NOT_UNDONE} Correct the \
                 migration and deploy again."
            ),
        ),
        // The Hub's fault and not the bundle's. The mark keeps following
        // from trying the commit again by itself.
        ErrorCode::RunLost if began => {
            let detail = detail.get_or_insert_with(|| serde_json::json!({}));
            if let Some(detail) = detail.as_object_mut() {
                detail.insert(OF_A_MIGRATION.to_owned(), true.into());
            }
            (
                code,
                format!(
                    "the Hub lost the run of the migration and does not know how far it came: \
                     {why}. {active} {NOT_UNDONE} The migration is not tried again by itself. \
                     Look at the database, then deploy again: that runs the migration again."
                ),
            )
        }
        // The run's own ends: the program failed or used too much memory.
        code if began && code.as_str().starts_with("run.") => (
            ErrorCode::DeployMigrationFailed,
            format!(
                "the migration did not succeed: {why}. {active} {NOT_UNDONE} Correct the \
                 migration and deploy again."
            ),
        ),
        // It could not go on, or it is not certain that nothing ran.
        code if began => (
            code,
            format!("the migration could not run: {why}. {active} {NOT_UNDONE} Deploy again."),
        ),
        code => (
            // A lost run is the Hub's fault, also when nothing was run.
            if code != ErrorCode::RunLost && code.as_str().starts_with("run.") {
                ErrorCode::DeployMigrationFailed
            } else {
                code
            },
            format!("the migration was not started: {why}. {UNCHANGED} {active} Deploy again."),
        ),
    };
    let of = Error::new(code, message);
    match detail {
        Some(detail) => of.with_detail(detail),
        None => of,
    }
}

/// The key of an error's detail that says it is a migration's.
const OF_A_MIGRATION: &str = "migration";

/// Whether `error` is a migration's that the Hub lost: how far it came is
/// not known, so nobody but a person starts it again.
pub(crate) fn was_lost(error: &Error) -> bool {
    error.code == ErrorCode::RunLost
        && error
            .detail
            .as_ref()
            .is_some_and(|detail| detail.get(OF_A_MIGRATION).is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PART: &str = " A part of the changes may already be in the database, and the Hub does \
                        not undo them.";

    fn said(code: ErrorCode, began: bool, serves: bool) -> (ErrorCode, String) {
        let error = Error::new(code, "why").with_detail(serde_json::json!({ "run": "x" }));
        let error = failed(error, began, serves);
        assert_eq!(was_lost(&error), code == ErrorCode::RunLost && began);
        (error.code, error.message)
    }

    #[test]
    fn the_text_says_what_is_active_and_what_may_be_changed() {
        for (serves, active) in [
            (true, "The previous version is still active."),
            (false, "No version of this space is active yet."),
        ] {
            let correct = format!("{active}{PART} Correct the migration and deploy again.");
            for (code, of) in [
                (ErrorCode::RunFailed, ErrorCode::DeployMigrationFailed),
                (ErrorCode::RunOomKilled, ErrorCode::DeployMigrationFailed),
                (ErrorCode::RunTimedOut, ErrorCode::DeployMigrationTimeout),
            ] {
                let (code, message) = said(code, true, serves);
                assert_eq!(code, of);
                assert_eq!(
                    message,
                    format!("the migration did not succeed: why. {correct}")
                );
            }
            let cancelled = ErrorCode::DeployCancelled;
            for began in [true, false] {
                assert_eq!(
                    said(ErrorCode::RunCancelled, began, serves),
                    said(cancelled, began, serves),
                    "cancelled by its run"
                );
            }
            assert_eq!(
                said(cancelled, true, serves),
                (
                    cancelled,
                    format!(
                        "the deployment was cancelled during its migration. {active}{PART} The \
                         next deployment runs the migration again."
                    )
                )
            );
            assert_eq!(
                said(cancelled, false, serves),
                (
                    cancelled,
                    format!(
                        "the deployment was cancelled before its migration started. The database \
                         was not changed by it. {active}"
                    )
                )
            );
            let (code, message) = said(ErrorCode::RunLost, true, serves);
            assert_eq!(code, ErrorCode::RunLost);
            assert!(message.contains(&format!(
                "does not know how far it came: why. {active}{PART}"
            )));
            for passes in [ErrorCode::DeployInProgress, ErrorCode::RunLost] {
                let (code, message) = said(passes, false, serves);
                assert_eq!(code, passes);
                assert_eq!(
                    message,
                    format!(
                        "the migration was not started: why. The database was not changed by \
                         it. {active} Deploy again."
                    )
                );
            }
        }
        assert_eq!(
            with_its_changes("it did not start; the previous version is still active"),
            "it did not start; the previous version is still active. The migration of this \
             deployment succeeded, and its changes stay in the database."
        );
    }
}
