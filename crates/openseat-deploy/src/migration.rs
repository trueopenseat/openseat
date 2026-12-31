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
use openseat_types::id::InstanceId;
use openseat_types::paths::Layout;
use openseat_types::plan::{
    JobMark, JobPlan, Placeholders, Plan, RunPlan, Tools, VersionPlan, Workdir,
};
use std::path::PathBuf;

/// What a person has to know after a migration that did not succeed.
const STILL_ACTIVE: &str = "The previous version is still active. A part of the changes may \
                            already be in the database, and the Hub does not undo them. Correct \
                            the migration and deploy again.";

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

/// `RELEASE_TMP` of a run of a release: a directory that goes with the run
/// (EL-24). A release may write its settings there before it starts, secrets
/// included. `backend` is the kind of the backend.
///
/// The unit or the container of a run has a `/tmp` of its own. The `process`
/// kind has none, so there it is in the run's runtime directory, which only
/// the Hub's user can enter and which is removed with the run.
pub(crate) fn release_tmp_of_run(backend: &str, layout: &Layout, run: &InstanceId) -> PathBuf {
    if backend == "process" {
        layout.run_run_dir(run).join("release")
    } else {
        PathBuf::from("/tmp/openseat-release")
    }
}

impl<S: Store + 'static> Deployer<S> {
    /// Runs the migration of `version` and waits for its end. The caller
    /// holds the space's gate; the deployment is `migrating` meanwhile.
    ///
    /// Errors: `deploy.migration_failed`, `deploy.migration_timeout`, and
    /// `deploy.cancelled` when the deployment was cancelled. A run that was
    /// never started keeps the code of what stood in its way.
    pub(crate) async fn migrate(
        &self,
        run: &mut Run,
        space: &Space,
        version: &Version,
    ) -> Result<()> {
        self.enter(run, DeploymentState::Migrating).await?;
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
                run.log.hub("the migration succeeded");
                Ok(())
            }
            Err(error) => Err(failed(error)),
        }
    }
}

/// The error of a deployment whose migration ended with `error`.
fn failed(error: Error) -> Error {
    let code = match error.code {
        ErrorCode::RunTimedOut => ErrorCode::DeployMigrationTimeout,
        // The run's own ends: the program failed, used too much memory, was
        // cancelled by itself, or was lost.
        code if code.as_str().starts_with("run.") => ErrorCode::DeployMigrationFailed,
        // The deployment was cancelled, or nothing was started.
        _ => return error,
    };
    let of = Error::new(
        code,
        format!(
            "the migration did not succeed: {}. {STILL_ACTIVE}",
            error.message
        ),
    );
    match error.detail {
        Some(detail) => of.with_detail(detail),
        None => of,
    }
}
