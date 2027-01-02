//! Uploaded programs (RS6): who may put one into service, the check of its
//! file when a deployment is planned, and what the event log says of it.
//!
//! There is one gate, [`Deployer::may_put_in_service`]. It asks the
//! operator's switch `rust.allow_binary`, then the credential of the
//! request, then the account. It is asked for a deployment, a rollback and a
//! rebuild, before anything of the program is read. What serves already is
//! not asked about: a restart and a change of settings or secrets go on
//! with the switch off.

use crate::{Deployer, locked};
use openseat_content::{Origin, Registry};
use openseat_store::model::{EnvironmentKind, Owner, Space, Version};
use openseat_store::repo::Store;
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::event::Event;
use openseat_types::id::{SpaceId, UserId};
use openseat_types::plan::{CheckedBinary, EnvironmentPlan, Plan, VersionPlan};
use openseat_types::project::ProjectFile;
use serde_json::json;
use std::collections::HashMap;
use std::future::Future;
use std::net::IpAddr;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

/// What the credential of a request may do, and where the request came from.
/// Held in memory with the deployment or the change: one that this process
/// did not begin is not carried on.
#[derive(Clone, Copy, Debug)]
pub struct Asked {
    /// Whether the credential may give what the project file's visibility
    /// gives (AC-18). The account is asked besides.
    pub sets_visibility: bool,
    /// Whether the credential covers `space.deploy_binary` in the space. The
    /// account is asked besides.
    pub deploys_binary: bool,
    /// The address the request came from, for the event log.
    pub client: Option<IpAddr>,
    /// Who owned the space when the account and its credential were asked
    /// whether they may deploy there. Between that and the space's lock a
    /// fetch or a wait may take minutes, in which the space may move: what
    /// was allowed under this owner is not done under another. `None` where
    /// the owner is the one of the row the deployer reads first.
    pub owner: Option<Owner>,
    /// The person who asks, when they are signed in themselves: what earlier
    /// Rust builds of theirs in the space compiled is for them alone. `None`
    /// for a token made for a program, and for work that no request asks for.
    pub person: Option<UserId>,
    /// Whether a Rust build is to use nothing that an earlier one compiled.
    pub clean_build: bool,
}

impl Asked {
    /// Work that no request asks for now: following and the turn of a space
    /// in a rebuild. There is no credential, so the account alone decides.
    pub fn by_the_hub() -> Asked {
        Asked {
            sets_visibility: true,
            deploys_binary: true,
            client: None,
            owner: None,
            person: None,
            clean_build: false,
        }
    }
}

/// What a [`MayDeployBinary`] answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinaryMay {
    Yes,
    /// The account lacks `space.deploy` in the space.
    NoDeploy,
    /// The account may deploy, but lacks `space.deploy_binary`.
    NoDeployBinary,
}

/// Whether an account may put an uploaded program into service in a space,
/// by the permissions `space.deploy` and `space.deploy_binary`.
pub trait MayDeployBinary: Send + Sync {
    /// The account's own power now, whatever token it uses. `None` when
    /// this cannot be answered, which refuses.
    fn may_deploy_binary(
        &self,
        user: UserId,
        space: SpaceId,
    ) -> Pin<Box<dyn Future<Output = Option<BinaryMay>> + Send + '_>>;
}

/// A check that lets every account through: for a deployer used without a
/// Hub (its tests), set explicitly.
pub fn allow_binaries() -> Arc<dyn MayDeployBinary> {
    struct Every;
    impl MayDeployBinary for Every {
        fn may_deploy_binary(
            &self,
            _: UserId,
            _: SpaceId,
        ) -> Pin<Box<dyn Future<Output = Option<BinaryMay>> + Send + '_>> {
            Box::pin(async { Some(BinaryMay::Yes) })
        }
    }
    Arc::new(Every)
}

/// An account's refusals are recorded once in this time, in milliseconds.
const REFUSAL_EVERY: u64 = 60_000;
/// The most accounts whose last recorded refusal is remembered.
const REFUSED_ACCOUNTS: usize = 1024;

/// When a refusal of each account was last recorded.
#[derive(Default)]
pub(crate) struct Refusals(Mutex<HashMap<UserId, u64>>);

impl Refusals {
    /// Whether a refusal of `user` at `now` is recorded.
    fn record(&self, user: UserId, now: u64) -> bool {
        let mut last = locked(&self.0);
        last.retain(|_, at| now.saturating_sub(*at) < REFUSAL_EVERY);
        if last.contains_key(&user) {
            return false;
        }
        if last.len() >= REFUSED_ACCOUNTS
            && let Some(oldest) = last.iter().min_by_key(|(_, at)| **at).map(|(id, _)| *id)
        {
            last.remove(&oldest);
        }
        last.insert(user, now);
        true
    }
}

/// The program of a plan that brings one: its path, and what the Hub found
/// in it.
fn program(plan: &VersionPlan) -> Option<(&str, Option<&CheckedBinary>)> {
    match plan.environment() {
        Some(EnvironmentPlan::PrebuiltBinary { path, checked }) => Some((path, checked.as_ref())),
        _ => None,
    }
}

/// Whether the plan brings a finished program.
pub(crate) fn is_uploaded(plan: &VersionPlan) -> bool {
    program(plan).is_some()
}

/// Whether the project file names a finished program: it sets
/// `[runtime] binary`, and the type is one of the Hub's own that take it for
/// a program. `space_type` is the space's, or empty: then the project file's
/// counts. For any other type the word is a setting like another, or none,
/// and what its plan brings decides ([`is_uploaded`]).
pub(crate) fn names_one(registry: &Registry, space_type: &str, project: &ProjectFile) -> bool {
    let content_type = if space_type.is_empty() {
        &project.space.content_type
    } else {
        space_type
    };
    project.runtime.contains_key("binary")
        && matches!(content_type, "rust" | "script-rust")
        && registry
            .get(content_type)
            .is_some_and(|known| known.origin == Origin::Builtin)
}

/// Whether the plan's command starts the program it brings: the copy at
/// `{env}/bin/<name>`, written so. Another file of the bundle would run
/// unchecked, and under the name of the checked one in the event log.
fn starts_its_program(plan: &VersionPlan, path: &str) -> bool {
    let command = match plan {
        VersionPlan::Service(service) => &service.launch.command,
        VersionPlan::Job(job) => &job.run.command,
    };
    command.first() == Some(&copy_of(path))
}

/// Refuses, with `settings.invalid`, a space's own launch `command` that
/// starts another file than the program its version brings: it replaces the
/// plan's. It may add arguments. Part of
/// [`effective_settings`](crate::spec_builder::effective_settings), through
/// which the settings of every spec go.
pub(crate) fn command_starts_its_program(plan: &Plan, command: &[String]) -> Result<()> {
    let EnvironmentPlan::PrebuiltBinary { path, .. } = &plan.environment else {
        return Ok(());
    };
    let copy = copy_of(path);
    if command.first() == Some(&copy) {
        return Ok(());
    }
    Err(Error::new(
        ErrorCode::SettingsInvalid,
        format!(
            "`[launch] command` must begin with `{}`: the version brings the program `{}`, and \
             the Hub checked that file alone. Arguments may follow it",
            copy.escape_default(),
            path.escape_default()
        ),
    ))
}

/// Where the copy of the program `path` is, as a command names it.
fn copy_of(path: &str) -> String {
    format!("{{env}}/bin/{}", path.rsplit('/').next().unwrap_or(path))
}

/// Refuses to start a stored version with an uploaded program unless it is
/// one this Hub makes: its plan says what the Hub found in the program and
/// starts it, and the row of its environment (`kind`) is an uploaded
/// program's too. A newer node, a restore or a write to the database may
/// have left another, whose program nothing checked.
///
/// This is the one place that says so: every path that makes a spec, asks
/// for a run or launches one comes through here. It does not ask who may:
/// that is asked when a version is put into service
/// ([`Deployer::may_put_in_service`]), and what serves goes on (RS-29).
pub(crate) fn may_start(plan: &VersionPlan, kind: Option<EnvironmentKind>) -> Result<()> {
    let row = kind == Some(EnvironmentKind::PrebuiltBinary);
    let fine = match program(plan) {
        None => !row,
        Some((path, checked)) => row && checked.is_some() && starts_its_program(plan, path),
    };
    if fine {
        return Ok(());
    }
    Err(openseat_exec::env::uploaded_program_refused())
}

impl<S: Store + 'static> Deployer<S> {
    /// Sets who may put an uploaded program into service. Only the first
    /// call counts. The Hub sets it at start; a deployer without one refuses
    /// everyone. A deployer used on its own sets [`allow_binaries`]
    /// explicitly.
    pub fn set_may_deploy_binary(&self, check: Arc<dyn MayDeployBinary>) {
        let _ = self.inner.may_deploy_binary.set(check);
    }

    /// Whether `user`, by the credential `asked`, may put an uploaded
    /// program into service in the space: the switch first, then the
    /// credential, then the account. An answer that cannot be had refuses.
    /// `binary.not_allowed` says which of them it is, and is recorded.
    pub(crate) async fn may_put_in_service(
        &self,
        space: &Space,
        user: UserId,
        asked: &Asked,
    ) -> Result<()> {
        let why = if !self.inner.config.rust.allow_binary {
            "this server takes no uploaded program: `rust.allow_binary` is `false` in its \
             configuration. Ask the operator to turn it on, or deploy the source"
                .to_owned()
        } else if !asked.deploys_binary {
            format!(
                "the token of this request does not cover `space.deploy_binary` in the space \
                 `{}`. Use a token that does, or deploy the source",
                space.name
            )
        } else {
            let answer = match self.inner.may_deploy_binary.get() {
                Some(check) => check.may_deploy_binary(user, space.id).await,
                None => None,
            };
            let lacks = |permission: &str| {
                format!(
                    "the account that asks for it lacks the permission `{permission}` in the \
                     space `{}`. Ask an administrator for a role that has it, or deploy the source",
                    space.name
                )
            };
            match answer {
                Some(BinaryMay::Yes) => return Ok(()),
                Some(BinaryMay::NoDeploy) => lacks("space.deploy"),
                Some(BinaryMay::NoDeployBinary) => lacks("space.deploy_binary"),
                None => format!(
                    "the Hub could not find out whether the account that asks for it has the \
                     permission `space.deploy_binary` in the space `{}`. Try again",
                    space.name
                ),
            }
        };
        let refused = Error::new(
            ErrorCode::BinaryNotAllowed,
            format!("an uploaded program may not be put into service: {why}"),
        );
        self.binary_refused(space.id, user, asked, refused.code);
        Err(refused)
    }

    /// Checks the program of `plan`, if it brings one, for the backend named
    /// `backend`, and writes what was found into the plan in place of
    /// whatever was there. The gate comes before this.
    pub(crate) async fn check_program(
        &self,
        space: SpaceId,
        (user, asked): (UserId, &Asked),
        backend: &str,
        bundle_dir: &Path,
        plan: &mut VersionPlan,
        log: &crate::DeployLog,
    ) -> Result<()> {
        let environment = match plan {
            VersionPlan::Service(service) => Some(&mut service.environment),
            VersionPlan::Job(job) => job.environment.as_mut(),
        };
        let Some(EnvironmentPlan::PrebuiltBinary { path, checked }) = environment else {
            return Ok(());
        };
        let max = self.inner.config.rust.binary_max_size.as_bytes();
        let found = self
            .inner
            .backends
            .check_binary(backend, bundle_dir, path, max)
            .await
            .inspect_err(|refused| self.file_refused(space, (user, asked), refused))?;
        let glibc = match &found.glibc {
            Some(version) => format!(", needs glibc {version}"),
            None => String::new(),
        };
        log.hub(&format!(
            "the program `{}`: ELF 64-bit, {}, {}{glibc}; {} bytes; sha256 {}",
            path.escape_default(),
            found.arch,
            found.linking,
            found.size,
            found.sha256
        ));
        log.hub("this program was not built by the Hub");
        *checked = Some(found);
        Ok(())
    }

    /// Records the refusal of a program's file, when it is one: by its check
    /// or, in the restore phase, by its copy, for a file that changed in
    /// between. A fault of the host says nothing about the program.
    pub(crate) fn file_refused(&self, space: SpaceId, (user, asked): (UserId, &Asked), e: &Error) {
        if e.code == ErrorCode::RequestInvalid || e.code.as_str().starts_with("binary.") {
            self.binary_refused(space, user, asked, e.code);
        }
    }

    /// `binary.refused` with the code, at most once a minute for an account.
    /// The Hub's own log has those left out.
    fn binary_refused(&self, space: SpaceId, user: UserId, asked: &Asked, code: ErrorCode) {
        if !self
            .inner
            .binary_refusals
            .record(user, self.inner.clock.now())
        {
            tracing::warn!(
                account = %user, space = %space, code = code.as_str(),
                "an uploaded program was refused again within a minute; no event is written"
            );
            return;
        }
        self.inner.events.record(
            Event::new("binary.refused", self.now())
                .space(space)
                .actor(user, asked.client)
                .reason(code),
        );
    }

    /// Records that a version with an uploaded program is active now, as
    /// `kind`; nothing for any other version. The caller has just made it so.
    pub(crate) fn binary_in_service(
        &self,
        kind: &str,
        version: &Version,
        user: UserId,
        asked: &Asked,
    ) {
        let Some((_, Some(checked))) = program(&version.plan) else {
            return;
        };
        self.inner.events.record(
            Event::new(kind, self.now())
                .space(version.space_id)
                .actor(user, asked.client)
                .detail(json!({
                    "version": version.number,
                    "sha256": checked.sha256,
                    "size": checked.size,
                    "arch": checked.arch,
                    "linking": checked.linking,
                    "glibc": checked.glibc,
                })),
        );
    }
}

/// Refuses a plan that brings a program and starts another file: a fault of
/// the content type's definition.
pub(crate) fn must_start_its_program(content_type: &str, plan: &VersionPlan) -> Result<()> {
    match program(plan) {
        Some((path, _)) if !starts_its_program(plan, path) => Err(Error::new(
            ErrorCode::PlanScriptError,
            format!(
                "the content type `{}` brings the program `{}` and its command starts something \
                 else. The Hub checks that program alone, so the first word of the command must \
                 be `{}`",
                content_type.escape_default(),
                path.escape_default(),
                copy_of(path).escape_default()
            ),
        )),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The plan of a service with this command and environment.
    fn plan(command: &str, environment: serde_json::Value) -> VersionPlan {
        let VersionPlan::Service(mut plan) = VersionPlan::placeholder() else {
            panic!("a service")
        };
        plan.launch.command = vec![command.to_owned()];
        plan.environment = serde_json::from_value(environment).unwrap();
        VersionPlan::Service(plan)
    }

    #[test]
    fn a_stored_version_starts_only_as_this_hub_makes_one() {
        let checked = json!({ "kind": "prebuilt_binary", "path": "dist/hello", "checked": {
            "sha256": "0".repeat(64), "size": 1, "arch": "x86_64", "linking": "static",
        }});
        let unchecked = json!({ "kind": "prebuilt_binary", "path": "dist/hello" });
        let python = json!({ "kind": "python_uv", "lockfile": "uv.lock" });
        let uploaded = Some(EnvironmentKind::PrebuiltBinary);
        let own = "{env}/bin/hello";
        for (command, environment, kind, starts) in [
            (own, &checked, uploaded, true),
            // Nothing checked it.
            (own, &unchecked, uploaded, false),
            // Its environment is not the copy of a program, or is gone.
            (own, &checked, Some(EnvironmentKind::PythonUv), false),
            (own, &checked, None, false),
            // It starts another file than the one checked.
            ("{bundle}/dist/hello", &checked, uploaded, false),
            ("{env}/bin/other", &checked, uploaded, false),
            // The row alone says it.
            ("{env}/bin/python", &python, uploaded, false),
            (
                "{env}/bin/python",
                &python,
                Some(EnvironmentKind::PythonUv),
                true,
            ),
        ] {
            let answer = may_start(&plan(command, environment.clone()), kind);
            assert_eq!(answer.is_ok(), starts, "{command} {environment} {kind:?}");
            if let Err(refused) = answer {
                assert_eq!(refused.code, ErrorCode::PlanToolUnavailable);
            }
        }
    }

    /// A run starts the program too: the same rules hold for a job's plan.
    #[test]
    fn a_job_starts_its_program_or_nothing() {
        let job = |command: &str, checked: bool| {
            let mut environment = json!({ "kind": "prebuilt_binary", "path": "dist/hello" });
            if checked {
                environment["checked"] = json!({
                    "sha256": "0".repeat(64), "size": 1, "arch": "x86_64", "linking": "static",
                });
            }
            let plan = json!({
                "kind": "job", "plan_version": 1, "environment": environment,
                "run": { "command": [command, "--once"] },
            });
            VersionPlan::Job(serde_json::from_value(plan).unwrap())
        };
        let uploaded = Some(EnvironmentKind::PrebuiltBinary);
        let own = "{env}/bin/hello";
        assert!(must_start_its_program("script-rust", &job(own, true)).is_ok());
        assert!(may_start(&job(own, true), uploaded).is_ok());
        assert!(may_start(&job(own, false), uploaded).is_err());
        assert!(may_start(&job(own, true), None).is_err());
        for other in ["{bundle}/dist/hello", "{env}/bin/other"] {
            let refused = must_start_its_program("mine", &job(other, true)).unwrap_err();
            assert_eq!(refused.code, ErrorCode::PlanScriptError, "{other}");
            assert!(may_start(&job(other, true), uploaded).is_err(), "{other}");
        }
    }

    #[test]
    fn an_account_is_recorded_once_a_minute_and_1024_are_remembered() {
        let refusals = Refusals::default();
        let one = UserId::new();
        assert!(refusals.record(one, 5));
        assert!(!refusals.record(one, 5 + REFUSAL_EVERY - 1));
        assert!(refusals.record(one, 5 + REFUSAL_EVERY));
        for _ in 0..2 * REFUSED_ACCOUNTS {
            assert!(refusals.record(UserId::new(), 10 + REFUSAL_EVERY));
        }
        assert_eq!(locked(&refusals.0).len(), REFUSED_ACCOUNTS);
    }
}
