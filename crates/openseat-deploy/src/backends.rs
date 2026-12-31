//! Which backend a space's work goes to, and the states of backends
//! (stage 4, C28, C29, C31, C32, C59).
//!
//! A space's backend is chosen once, by the user of its first
//! deployment: the project file's `[backend] name`, or the default
//! backend. Afterwards it is the space's, and only a move changes it. A
//! project file that names another backend fails the plan phase with
//! `backend.mismatch`; a rollback to a version built on another backend
//! fails the same way.
//!
//! Every deployment, rollback and rebuild checks that the backend is
//! configured (`backend.unknown`), is not stopped (`backend.stopped`), is
//! open when the space is new to it (`backend.closed`), and admits the
//! user by its `publishers` (`backend.not_allowed`): the user who starts
//! the work, the follower for a deployment that following started, the
//! space's owner for a rebuild. Nothing ever falls through to another
//! backend: each refusal names the backend and what to change.
//!
//! The state of a backend is written by [`Deployer::set_backend_state`],
//! while nothing starts on it. A stop then stops the instances and the
//! runs of its spaces; opening it again gives its spaces their instances
//! back.

use crate::Deployer;
use openseat_exec::set::BackendState;
use openseat_store::model::{BackendRow, Space, Version};
use openseat_store::repo::{Store, StoreError};
use openseat_types::api::runs::RunState;
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::event::Event;
use openseat_types::id::{SpaceId, UserId};
use openseat_types::project::ProjectFile;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

/// How long an instance left on a stopped backend has to end by itself.
const STOP_GRACE: Duration = Duration::from_secs(10);

/// Names, quoted and listed for a message.
pub(crate) fn names_list(names: &[String]) -> String {
    names
        .iter()
        .map(|n| format!("`{n}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

impl<S: Store + 'static> Deployer<S> {
    /// The backend a deployment of `project` to `space` goes to, checked
    /// for `user` (C28, C29). The space's own backend when it has one; a
    /// project file that names another fails with `backend.mismatch`.
    /// For a space on none: the project file's `[backend] name`, or the
    /// default backend.
    ///
    /// Errors: `backend.mismatch`, `backend.unknown`, `backend.stopped`,
    /// `backend.closed` (a space new to the backend only) and
    /// `backend.not_allowed`. The choice is recorded later, by the set of
    /// backends, before anything is prepared (C54).
    pub async fn choose_backend(
        &self,
        space: &Space,
        project: &ProjectFile,
        user: UserId,
    ) -> Result<String> {
        self.choose_backend_named(space, project.backend.name.as_deref(), user)
            .await
    }

    /// [`Deployer::choose_backend`] with the name a project file asks for.
    pub(crate) async fn choose_backend_named(
        &self,
        space: &Space,
        asked: Option<&str>,
        user: UserId,
    ) -> Result<String> {
        // Read again: the row given may be older than a move (C53).
        let recorded = self.inner.store.space_backend(space.id).await?;
        let name = match (recorded.as_deref(), asked) {
            (Some(recorded), Some(asked)) if asked != recorded => {
                return Err(mismatch_of_project(space, recorded, asked));
            }
            (Some(recorded), _) => recorded.to_owned(),
            (None, Some(asked)) => asked.to_owned(),
            (None, None) => self.inner.backends.default_name().to_owned(),
        };
        self.admit(space, &name, user, recorded.is_none(), asked.is_some())
            .await?;
        Ok(name)
    }

    /// The checks of every deployment, rollback and rebuild on `name`.
    /// `first`: the space is not on a backend yet, so `closed` refuses.
    /// `asked`: the project file named the backend.
    async fn admit(
        &self,
        space: &Space,
        name: &str,
        user: UserId,
        first: bool,
        asked: bool,
    ) -> Result<()> {
        let backends = &self.inner.backends;
        match backends.state_of(name).await? {
            BackendState::Missing if first => {
                let known = backends
                    .names()
                    .into_iter()
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                let why = if asked {
                    "`[backend] name` in the project file names"
                } else {
                    "the default backend is"
                };
                return Err(Error::new(
                    ErrorCode::BackendUnknown,
                    format!(
                        "{why} `{name}`, and this Hub has no backend of that name. Its backends \
                         are {}: name one of them, or remove `[backend]` to use the default",
                        names_list(&known)
                    ),
                )
                .with_detail(json!({ "backend": name })));
            }
            BackendState::Missing => {
                return Err(Error::new(
                    ErrorCode::BackendUnknown,
                    format!(
                        "space `{}` is on the backend `{name}`, which is no longer in the Hub's \
                         configuration. Nothing of the space runs until the operator puts the \
                         entry of `{name}` back in `[[backends]]`",
                        space.name
                    ),
                )
                .with_detail(json!({ "backend": name })));
            }
            // A state this release does not know is never stored; if one
            // were, nothing would start where the state is not clear.
            BackendState::Stopped | BackendState::Unknown => {
                return Err(openseat_exec::error::Error::Stopped(name.to_owned()).into());
            }
            BackendState::Closed if first => {
                return Err(closed(name, asked));
            }
            BackendState::Open | BackendState::Closed => {}
        }
        self.check_publishers(name, user).await
    }

    /// `backend.not_allowed` unless `user` is a member of one of the
    /// backend's `publishers`, when it has any. Administrators too (C29).
    pub(crate) async fn check_publishers(&self, name: &str, user: UserId) -> Result<()> {
        let Some(groups) = self
            .inner
            .config
            .publishers
            .get(name)
            .filter(|g| !g.is_empty())
        else {
            return Ok(());
        };
        let store = &self.inner.store;
        let member = store
            .list_groups_of_user(user)
            .await?
            .iter()
            .any(|g| groups.contains(&g.name));
        if member {
            return Ok(());
        }
        let who = store
            .user(user)
            .await?
            .map_or_else(|| user.to_string(), |u| u.name);
        Err(Error::new(
            ErrorCode::BackendNotAllowed,
            format!(
                "`{who}` may not deploy to the backend `{name}`: its `publishers` admit only \
                 members of the groups {}. An administrator adds `{who}` to one of them; or \
                 deploy the space to another backend",
                names_list(groups)
            ),
        )
        .with_detail(json!({ "backend": name })))
    }

    /// [`may_start`](crate::uploaded::may_start) for a stored version, with
    /// its environment's row.
    pub(crate) async fn check_uploaded(&self, version: &Version) -> Result<()> {
        let kind = match version.environment_id {
            Some(id) => self.inner.store.environment(id).await?.map(|row| row.kind),
            None => None,
        };
        crate::uploaded::may_start(&version.plan, kind)
    }

    /// The checks of a rollback to `version` by `user` (C29, C31): the
    /// version was built on the space's own backend, which is configured,
    /// not stopped, and admits the user. A version of another backend
    /// fails with `backend.mismatch`, and one whose migration has not
    /// succeeded with `deploy.migration_failed`. A version with an uploaded program is
    /// put into service again, so the gate for one is asked (RS-38).
    pub(crate) async fn check_rollback(
        &self,
        space: &Space,
        version: &Version,
        user: UserId,
        asked: &crate::Asked,
    ) -> Result<()> {
        if let Some(owner) = asked.owner {
            crate::owned_by(owner, space)?;
        }
        if version.not_understood.is_some() {
            return Err(not_understood(version, space.name.as_str()));
        }
        // Its first instance could find a database that is not ready for it.
        if !self.has_migrated(version).await? {
            return Err(Error::new(
                ErrorCode::DeployMigrationFailed,
                format!(
                    "version {} of space `{}` cannot be activated: its migration has not \
                     succeeded. The deployment that made it still runs the migration, or was \
                     stopped before the migration ended. Deploy this version's files again: \
                     that runs the migration again",
                    version.number, space.name
                ),
            ));
        }
        self.check_uploaded(version).await?;
        if crate::uploaded::is_uploaded(&version.plan) {
            self.may_put_in_service(space, user, asked).await?;
        }
        // A version of Rust content is not made the active one while a
        // member of an earlier release could be handed it.
        self.check_cluster_knows(&version.plan).await?;
        let recorded = self.inner.store.space_backend(space.id).await?;
        match (recorded.as_deref(), version.backend.as_deref()) {
            (Some(on), Some(built)) if on == built => {
                self.admit(space, on, user, false, false).await
            }
            (on, built) => {
                let on = on.unwrap_or("none");
                let built = built.unwrap_or("none");
                Err(Error::new(
                    ErrorCode::BackendMismatch,
                    format!(
                        "version {} of space `{}` was built on the backend `{built}`, and the \
                         space is on `{on}`: it cannot be activated here. `openseat versions` \
                         marks such versions; deploy the space again instead",
                        version.number, space.name
                    ),
                )
                .with_detail(json!({ "backend": on, "chosen": built })))
            }
        }
    }

    /// Why a space is not rebuilt for its backend, if it is not: it is on
    /// no backend, on a stopped one, or on one no longer configured.
    pub(crate) async fn backend_skip_reason(&self, space: &Space) -> Result<Option<String>> {
        let Some(name) = self.inner.store.space_backend(space.id).await? else {
            return Ok(Some(
                "the space is on no backend; deploy it once, which chooses one".to_owned(),
            ));
        };
        Ok(match self.inner.backends.state_of(&name).await? {
            BackendState::Open | BackendState::Closed => None,
            BackendState::Stopped | BackendState::Unknown => Some(format!(
                "the space's backend `{name}` is stopped; open it with `openseat admin backends \
                 open {name}`, then rebuild the space"
            )),
            BackendState::Missing => Some(format!(
                "the space's backend `{name}` is not in the Hub's configuration; put its entry \
                 back in `[[backends]]`, then rebuild the space"
            )),
        })
    }

    /// Whether the space is on a backend that is no longer configured: its
    /// state is then `platform_changed` with the detail `backend_missing`
    /// (C32).
    pub async fn backend_missing(&self, space: SpaceId) -> Result<bool> {
        Ok(match self.inner.store.space_backend(space).await? {
            Some(name) => self.inner.backends.get(&name).is_none(),
            None => false,
        })
    }

    /// Whether the space is on a backend that is stopped, or whose state
    /// is not clear. Nothing of it runs then.
    pub async fn backend_stopped(&self, space: SpaceId) -> Result<bool> {
        Ok(match self.inner.store.space_backend(space).await? {
            Some(name) => matches!(
                self.inner.backends.state_of(&name).await?,
                BackendState::Stopped | BackendState::Unknown
            ),
            None => false,
        })
    }

    /// What `set_backend_state` refuses before it looks at the backend or
    /// writes anything: a state that is shown and never set, and closing
    /// the default backend. Used to refuse a review when it is prepared.
    pub fn check_backend_state(&self, name: &str, to: BackendState) -> Result<()> {
        let inner = &self.inner;
        if matches!(to, BackendState::Missing | BackendState::Unknown) {
            return Err(Error::new(
                ErrorCode::RequestInvalid,
                "a backend's state is set to `open`, `closed` or `stopped`",
            ));
        }
        if to == BackendState::Closed && name == inner.backends.default_name() {
            return Err(Error::new(
                ErrorCode::BackendIsDefault,
                format!(
                    "`{name}` is the default backend, where every new space that names no \
                     backend goes, so it cannot be closed. Move `default = true` to another \
                     entry of `[[backends]]` and restart the Hub first; `stop` is allowed"
                ),
            )
            .with_detail(json!({ "backend": name })));
        }
        Ok(())
    }

    /// Changes a backend's state for an administrator, `by` (C59), and
    /// returns the row as stored. The state is written while nothing
    /// starts on the backend. A stop then stops the instances of its
    /// spaces through the dispatcher, cancels their runs, and stops what
    /// else the backend still lists; opening or closing a stopped backend
    /// gives its spaces their instances back.
    ///
    /// Errors: `request.not_found` for a name that no backend has;
    /// `backend.is_default` for closing the default backend;
    /// `request.invalid` for `missing`, which is shown and never set.
    pub async fn set_backend_state(
        &self,
        name: &str,
        to: BackendState,
        by: UserId,
    ) -> Result<BackendRow> {
        self.set_backend_state_expecting(name, to, by, None).await
    }

    /// [`Self::set_backend_state`], refused with `review.object_changed`
    /// when the row, read under the backend's lock, is not the revision and
    /// state `expect` names (a review's).
    pub async fn set_backend_state_expecting(
        &self,
        name: &str,
        to: BackendState,
        by: UserId,
        expect: Option<(i64, BackendState)>,
    ) -> Result<BackendRow> {
        let inner = &self.inner;
        self.check_backend_state(name, to)?;
        let not_found = || {
            Error::new(
                ErrorCode::RequestNotFound,
                format!("there is no backend `{name}`; `openseat admin backends` lists them"),
            )
        };
        // The whole change, from the read of the state before it to the
        // last instance stopped or space placed, is one at a time per
        // backend: a stop and an open that overlap would otherwise leave
        // an open backend whose spaces are not placed, or stop what the
        // open just started.
        let lock = {
            let mut locks = inner
                .state_changes
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            Arc::clone(locks.entry(name.to_owned()).or_default())
        };
        let _changing = lock.lock().await;
        let Some(before) = inner
            .store
            .backends()
            .await?
            .into_iter()
            .find(|b| b.name == name)
        else {
            return Err(not_found());
        };
        if let Some((revision, state)) = expect
            && (before.revision != revision || before.state != state)
        {
            return Err(Error::new(
                ErrorCode::ReviewObjectChanged,
                format!(
                    "The backend `{name}` changed after this review was prepared, so the review \
                     makes nothing of what it shows. Prepare the change again."
                ),
            ));
        }
        let now = self.now();
        let stored = inner
            .backends
            .change_state(name, async {
                inner
                    .store
                    .set_backend_state(name, to, Some(by), now)
                    .await
                    .map_err(|e| match e {
                        StoreError::NotFound => not_found(),
                        other => other.into(),
                    })
            })
            .await?;
        if before.state != to {
            inner.events.record(
                Event::new("backend.state_changed", now)
                    .actor(by, None)
                    .detail(json!({
                        "backend": name,
                        "from": before.state.as_str(),
                        "to": to.as_str(),
                    })),
            );
        }
        // The state is written. What fails now is reported at the end,
        // after the rest is done; the same command again does it again.
        let failed = if to == BackendState::Stopped {
            self.stop_backend(name, by).await
        } else if before.state == BackendState::Stopped {
            self.resume_backend(name).await
        } else {
            Vec::new()
        };
        if let Some(first) = failed.first() {
            return Err(Error::new(
                first.code,
                format!(
                    "the backend `{name}` is {to}, but {} step(s) of the change failed: {}. \
                     Give the same command again to try them again",
                    failed.len(),
                    failed
                        .iter()
                        .map(|e| e.message.as_str())
                        .collect::<Vec<_>>()
                        .join("; ")
                ),
            )
            .with_detail(json!({ "backend": name, "state": to.as_str() })));
        }
        Ok(stored)
    }

    /// Stops what runs on a backend that was just written `stopped`: the
    /// instances of its spaces, through the dispatcher, which forgets
    /// them; their runs, cancelled; and anything else the backend still
    /// lists on this node, such as an instance a move left draining.
    /// Called under the backend's state lock. Goes on past a failure and
    /// returns every failure.
    async fn stop_backend(&self, name: &str, by: UserId) -> Vec<Error> {
        let inner = &self.inner;
        let mut failed = Vec::new();
        match inner.store.spaces_on(name).await {
            Ok(spaces) => {
                for space in &spaces {
                    inner.dispatcher.remove_space(*space).await;
                }
            }
            Err(e) => failed.push(Error::from(e)),
        }
        match inner.store.list_unfinished_runs().await {
            Ok(runs) => {
                for run in runs {
                    if !matches!(run.state, RunState::Queued | RunState::Running) {
                        continue;
                    }
                    // A waiting run of a space this release does not run
                    // goes on waiting, for a newer node.
                    if run.state == RunState::Queued {
                        match self.left_to_newer(run.space_id).await {
                            Ok(false) => {}
                            Ok(true) => continue,
                            Err(e) => {
                                failed.push(e);
                                continue;
                            }
                        }
                    }
                    let on = match inner.store.run_backend(run.id).await {
                        Ok(Some(on)) => Some(on),
                        Ok(None) => match inner.store.space_backend(run.space_id).await {
                            Ok(on) => on,
                            Err(e) => {
                                failed.push(e.into());
                                continue;
                            }
                        },
                        Err(e) => {
                            failed.push(e.into());
                            continue;
                        }
                    };
                    if on.as_deref() == Some(name)
                        && let Err(e) = self.cancel_run(run.id, Some(by)).await
                    {
                        tracing::warn!(run = %run.id, backend = name, "a run on a stopped backend could not be cancelled: {}", e.message);
                        failed.push(e);
                    }
                }
            }
            Err(e) => failed.push(e.into()),
        }
        // Nothing can change the state meanwhile (the lock is held), so
        // nothing has started on the backend since it was written
        // `stopped`. Read it again all the same: what is listed is
        // stopped only while the backend is stopped.
        match inner.backends.state_of(name).await {
            Ok(BackendState::Stopped) => {}
            Ok(_) => return failed,
            Err(e) => {
                failed.push(e);
                return failed;
            }
        }
        match inner.backends.list_backend(name).await {
            Ok(listed) => {
                for left in listed {
                    if let Err(e) = inner.backends.stop(&left.instance, STOP_GRACE).await {
                        tracing::warn!(
                            backend = name,
                            instance = %left.instance.instance_id,
                            "an instance on a stopped backend could not be stopped: {}",
                            e.message
                        );
                        failed.push(e);
                    }
                }
            }
            Err(e) => {
                tracing::warn!(
                    backend = name,
                    "the stopped backend's instances cannot be listed: {}; they are stopped at \
                     the next start of the Hub",
                    e.message
                );
                failed.push(e);
            }
        }
        failed
    }

    /// Gives the spaces of a backend that is no longer stopped what they
    /// want to run. The dispatcher is told before the lock is let go; the
    /// instances start after. Goes on past a failure and returns every
    /// failure.
    async fn resume_backend(&self, name: &str) -> Vec<Error> {
        let mut failed = Vec::new();
        let spaces = match self.inner.store.spaces_on(name).await {
            Ok(spaces) => spaces,
            Err(e) => return vec![e.into()],
        };
        for space in spaces {
            match self.resume_space(space).await {
                Ok(()) => {}
                Err(e) => {
                    tracing::warn!(space = %space, backend = name, "a space of an opened backend could not be placed: {}", e.message);
                    failed.push(e);
                }
            }
        }
        failed
    }

    async fn resume_space(&self, space: SpaceId) -> Result<()> {
        let Some(row) = self.inner.store.space(space).await? else {
            return Ok(());
        };
        // The mark of an image found absent is not trusted here: the
        // start asks the backend again (C141(3)).
        if row.active_version_id.is_none() || self.platform_changed_with(space, false).await? {
            return Ok(());
        }
        if let Some(spec) = self.wanted_spec(space).await? {
            // The handle is not waited for: the change goes on by itself.
            drop(
                self.inner
                    .dispatcher
                    .set_spec(space, spec, openseat_dispatch::Gate::ReadyFirst),
            );
        }
        Ok(())
    }
}

/// `backend.mismatch` for a project file that names another backend than
/// the space's (C28).
fn mismatch_of_project(space: &Space, recorded: &str, asked: &str) -> Error {
    Error::new(
        ErrorCode::BackendMismatch,
        format!(
            "space `{}` is on the backend `{recorded}`, and `[backend] name` in the project file \
             names `{asked}`. A space changes its backend only by a move, which an \
             administrator makes with `openseat admin rebuild {} --to-backend {asked}`. \
             Otherwise name `{recorded}`, or remove `[backend] name`",
            space.name, space.name
        ),
    )
    .with_detail(json!({ "backend": recorded, "chosen": asked }))
}

/// `backend.closed`: the backend takes no new space.
pub(crate) fn closed(name: &str, asked: bool) -> Error {
    let cure = if asked {
        "Name another backend in `[backend] name`, or remove it to use the default; or ask an \
         administrator to open it"
    } else {
        "Ask an administrator to open it"
    };
    Error::new(
        ErrorCode::BackendClosed,
        format!("the backend `{name}` is closed: it takes no new spaces. {cure}"),
    )
    .with_detail(json!({ "backend": name }))
}

/// The refusal of anything that would build on, run or replace an
/// environment of a kind a newer release wrote (the store reads it as
/// `Unknown` and keeps it).
pub(crate) fn environment_not_understood(key: &str) -> Error {
    Error::new(
        ErrorCode::RequestInvalid,
        format!(
            "the environment `{}` was made by a newer release: this release does not know its \
             kind, so it does not build, run or delete it (node.version_unavailable). Upgrade \
             this node, or deploy again with a bundle this release can build",
            key.escape_default()
        ),
    )
}

/// The refusal of anything that would act on the contents of a version this
/// release cannot read (C13, §7): its plan, settings or parameters hold
/// stand-ins, never real values.
pub(crate) fn not_understood(version: &openseat_store::model::Version, space: &str) -> Error {
    Error::new(
        ErrorCode::RequestInvalid,
        format!(
            "version {} of space `{space}` was written by a newer release: this release cannot \
             read its {}, so it does not build, change, move or activate anything from it \
             (node.version_unavailable). Upgrade this node, or choose another version",
            version.number,
            version.not_understood.unwrap_or("contents")
        ),
    )
}
