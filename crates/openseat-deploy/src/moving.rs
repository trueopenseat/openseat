//! Moving a space to another backend (stage 4, C57 as amended by C78).
//!
//! A move is a rebuild with `to_backend`: each space's turn is a
//! deployment of its active version's bundle, with its settings kept, on
//! the target. An administrator asks for it, so it approves nothing for
//! the owner (C56): after a move the owner approves the new backend with
//! `openseat integrations approve`.
//!
//! The checks come first, when the rebuild is asked for and again at the
//! space's turn, before anything stops: the space is on an open or closed
//! backend that is configured and not stopped; the target is another
//! backend, configured, not stopped, open, and admits the space's owner
//! (`publishers`); both backends implement the three operations of a
//! move; and the target has every protection the source has, for
//! instances and for builds, unless `allow_weaker` (`backend.weaker`).
//!
//! The deployment plans and builds on the target while the space still
//! serves on its source. Then it takes the space's gate and holds it to
//! the activation, and goes through the phases of the move, each stored
//! in the rebuild's row before it starts:
//!
//! * `stopping`: the dispatcher holds the space ([`Dispatcher::hold`]), so
//!   that no instance of it starts but the move's own; its instances
//!   drain, and its queued and running runs are cancelled.
//! * `draining`: the old instances and runs end. Only then is the source
//!   asked whether the space's data directory is empty. If it is, nothing
//!   is handed over: the target prepares an empty directory.
//! * `handed_over`: the source hands the data to the Hub's user, in the
//!   neutral form (C78).
//! * `taken`: the target takes it.
//! * `deploying`: the new version starts on the target and becomes
//!   active. The activation and the change of `spaces.backend` are one
//!   step of the store; for a script or a document they are two, and a
//!   Hub stopped in between finishes the second at its next start.
//!
//! A move that fails is undone by its phase: before `handed_over` the
//! space starts again on its source; from `handed_over` on, the data goes
//! back first (from the target, then to the source), and then the space
//! starts there. The same holds for a Hub stopped during a move: at its
//! next start the move either finishes, when the space's record names
//! the target, or is undone. A step that fails while the data is given
//! back leaves the space held, and its phase stored; the task that drives
//! rebuilds tries again.
//!
//! [`Dispatcher::hold`]: openseat_dispatch::Dispatcher::hold

use crate::{Deployer, locked};
use openseat_dispatch::Hold;
use openseat_exec::set::BackendState;
use openseat_store::model::{RebuildSpaceRow, Space};
use openseat_store::repo::{Store, StoreError};
use openseat_types::api::runs::RunState;
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::id::{DeploymentId, RebuildId, SpaceId, UserId, VersionId};
use serde_json::json;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::OwnedMutexGuard;

/// The phases of a move, stored in the rebuild's row before each begins.
pub const STOPPING: &str = "stopping";
pub const DRAINING: &str = "draining";
pub const HANDED_OVER: &str = "handed_over";
pub const TAKEN: &str = "taken";
pub const DEPLOYING: &str = "deploying";

/// Why a space is left out of a move of all spaces, or skipped at its
/// turn: it is on the target already.
pub fn already_on(to: &str) -> String {
    format!("the space is on the backend `{to}` already")
}

/// How often the end of the old instances and runs is looked at.
const LOOK: Duration = Duration::from_millis(20);

/// The moves this process drives, by space.
#[derive(Default)]
pub(crate) struct Moves {
    moves: Mutex<HashMap<SpaceId, Moving>>,
}

/// One move under way.
#[derive(Clone)]
pub(crate) struct Moving {
    pub rebuild: RebuildId,
    pub from: String,
    pub to: String,
    pub by: UserId,
    /// The space's row of the rebuild. Every write of it during a move
    /// goes through this copy, so that a phase is never overwritten.
    pub row: Arc<tokio::sync::Mutex<RebuildSpaceRow>>,
    /// The space's gate and the dispatcher's hold, from `stopping` to the
    /// end of the move.
    held: Option<Arc<Held>>,
    /// Whether the data was handed over; `None` until known.
    handed_over: Option<bool>,
    /// Set once the move's deployment has ended it: finished, or undone.
    ended: Option<MoveEnd>,
}

struct Held {
    _gate: OwnedMutexGuard<()>,
    hold: Hold,
}

/// How a move ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum MoveEnd {
    /// The space is on the target, with its data.
    Moved,
    /// The space is back on its source, with its data; the reason.
    Undone(String),
}

/// The backends of a move, as its deployment sees them.
#[derive(Clone, Debug)]
pub(crate) struct MoveEnds {
    pub from: String,
    pub to: String,
}

impl<S: Store + 'static> Deployer<S> {
    /// Why `space` may not be moved to `to`, if it may not. Asked when the
    /// rebuild is asked for and again at the space's turn; nothing has
    /// stopped then.
    ///
    /// The refusals: `request.invalid` for a space on no backend, one on
    /// the target already, and backends that do not implement the three
    /// operations of a move ("moves need a kind that supports them");
    /// `backend.unknown` or `backend.missing`, `backend.stopped`,
    /// `backend.closed` and `backend.not_allowed` for the target or the
    /// source; `backend.weaker` unless `allow_weaker`.
    pub async fn move_refusal(
        &self,
        space: &Space,
        to: &str,
        allow_weaker: bool,
    ) -> Result<Option<Error>> {
        let backends = &self.inner.backends;
        let Some(from) = self.inner.store.space_backend(space.id).await? else {
            return Ok(Some(Error::new(
                ErrorCode::RequestInvalid,
                format!(
                    "space `{}` is on no backend yet, so there is nothing to move; deploy it \
                     once, which chooses its backend",
                    space.name
                ),
            )));
        };
        if from == to {
            return Ok(Some(
                Error::new(
                    ErrorCode::RequestInvalid,
                    format!(
                        "space `{}` is on the backend `{to}` already; name another backend",
                        space.name
                    ),
                )
                .with_detail(json!({ "backend": to })),
            ));
        }
        match backends.state_of(&from).await? {
            BackendState::Open | BackendState::Closed => {}
            BackendState::Missing => {
                return Ok(Some(openseat_exec::error::Error::Missing(from).into()));
            }
            BackendState::Stopped | BackendState::Unknown => {
                return Ok(Some(openseat_exec::error::Error::Stopped(from).into()));
            }
        }
        match backends.state_of(to).await? {
            BackendState::Open => {}
            BackendState::Missing => {
                let known: Vec<String> = backends.names().into_iter().map(str::to_owned).collect();
                return Ok(Some(
                    Error::new(
                        ErrorCode::BackendUnknown,
                        format!(
                            "this Hub has no backend `{to}`. Its backends are {}",
                            crate::backends::names_list(&known)
                        ),
                    )
                    .with_detail(json!({ "backend": to })),
                ));
            }
            BackendState::Stopped | BackendState::Unknown => {
                return Ok(Some(
                    openseat_exec::error::Error::Stopped(to.to_owned()).into(),
                ));
            }
            BackendState::Closed => {
                return Ok(Some(
                    Error::new(
                        ErrorCode::BackendClosed,
                        format!(
                            "the backend `{to}` is closed: it takes no new spaces, and no space \
                             moves to it. Ask an administrator to open it"
                        ),
                    )
                    .with_detail(json!({ "backend": to })),
                ));
            }
        }
        for name in [from.as_str(), to] {
            if !backends.moves(name).await? {
                return Ok(Some(
                    Error::new(
                        ErrorCode::RequestInvalid,
                        format!(
                            "moves need a kind that supports them, and the backend `{name}` is \
                             of a kind that does not; no kind of this release does. Leave out \
                             `--to-backend` to rebuild the space where it is"
                        ),
                    )
                    .with_detail(json!({ "backend": name })),
                ));
            }
        }
        // The owner's work runs there from now on (C29).
        if let Err(refused) = self.check_publishers(to, space.owner_id).await {
            return Ok(Some(refused));
        }
        if !allow_weaker && let Some(weaker) = self.weaker(&from, to) {
            return Ok(Some(weaker));
        }
        Ok(None)
    }

    /// `backend.weaker` when a protection present on `from`, for instances
    /// or for builds, is not present on `to` (C34).
    fn weaker(&self, from: &str, to: &str) -> Option<Error> {
        let backends = &self.inner.backends;
        let (Some(source), Some(target)) = (backends.get(from), backends.get(to)) else {
            return None;
        };
        let had = source.backend.capabilities().protections;
        let has = target.backend.capabilities().protections;
        let mut lost = Vec::new();
        for report in &had {
            let there = has.iter().find(|r| r.protection == report.protection);
            let instances =
                report.instances.is_present() && !there.is_some_and(|r| r.instances.is_present());
            let builds =
                report.builds.is_present() && !there.is_some_and(|r| r.builds.is_present());
            if instances || builds {
                lost.push(report.protection.as_str());
            }
        }
        if lost.is_empty() {
            return None;
        }
        Some(
            Error::new(
                ErrorCode::BackendWeaker,
                format!(
                    "the backend `{to}` lacks protection(s) that `{from}` has: {}. The space's \
                     content would run with less isolation there. Move it with \
                     --allow-weaker if that is intended",
                    lost.join(", ")
                ),
            )
            .with_detail(json!({ "backend": to, "from": from, "lost": lost })),
        )
    }

    /// Registers the move of a space before its deployment is created, so
    /// that the deployment finds it. `row` is the space's row of the
    /// rebuild, `deploying`.
    pub(crate) fn begin_move(
        &self,
        rebuild: RebuildId,
        row: &RebuildSpaceRow,
        from: &str,
        to: &str,
        by: UserId,
    ) {
        locked(&self.inner.moves.moves).insert(
            row.space_id,
            Moving {
                rebuild,
                from: from.to_owned(),
                to: to.to_owned(),
                by,
                row: Arc::new(tokio::sync::Mutex::new(row.clone())),
                held: None,
                handed_over: None,
                ended: None,
            },
        );
    }

    /// The move of the space this process drives, if one.
    pub(crate) fn move_of(&self, space: SpaceId) -> Option<MoveEnds> {
        locked(&self.inner.moves.moves)
            .get(&space)
            .map(|m| MoveEnds {
                from: m.from.clone(),
                to: m.to.clone(),
            })
    }

    /// Whether a move of the space is under way in this process.
    pub(crate) fn is_moving(&self, space: SpaceId) -> bool {
        locked(&self.inner.moves.moves).contains_key(&space)
    }

    fn moving(&self, space: SpaceId) -> Option<Moving> {
        locked(&self.inner.moves.moves).get(&space).cloned()
    }

    /// Forgets the move of a space: it was never begun, or it has ended.
    /// Its gate and hold go with it.
    pub(crate) fn forget_move(&self, space: SpaceId) {
        let gone = locked(&self.inner.moves.moves).remove(&space);
        drop(gone);
        self.inner.jobs.wake.notify_one();
    }

    /// Records the move's deployment in the space's row.
    pub(crate) async fn move_deployment(
        &self,
        space: SpaceId,
        deployment: DeploymentId,
    ) -> Result<()> {
        let Some(moving) = self.moving(space) else {
            return Ok(());
        };
        let mut row = moving.row.lock().await;
        row.deployment_id = Some(deployment);
        self.write_move_row(&row).await
    }

    /// The space's row as the move last wrote it.
    pub(crate) async fn move_row(&self, space: SpaceId) -> Option<RebuildSpaceRow> {
        let moving = self.moving(space)?;
        let row = moving.row.lock().await;
        Some(row.clone())
    }

    /// Stores the phase before it begins. A phase that cannot be stored
    /// does not begin.
    async fn enter_phase(
        &self,
        space: SpaceId,
        deployment: DeploymentId,
        phase: &str,
    ) -> Result<()> {
        let moving = self
            .moving(space)
            .ok_or_else(|| crate::util::internal("the move is not known any more"))?;
        let mut row = moving.row.lock().await;
        let mut next = row.clone();
        next.deployment_id = Some(deployment);
        next.phase = Some(phase.to_owned());
        self.write_move_row(&next).await?;
        *row = next;
        Ok(())
    }

    async fn write_move_row(&self, row: &RebuildSpaceRow) -> Result<()> {
        self.inner
            .store
            .update_rebuild_space(row, self.now())
            .await
            .map_err(|e| match e {
                StoreError::NotFound | StoreError::Conflict => Error::new(
                    ErrorCode::DeployCancelled,
                    "the move's row of the rebuild cannot be written any more; the space is \
                     left as it was",
                ),
                other => other.into(),
            })
    }

    /// The phases from `stopping` to `deploying`, under the space's gate,
    /// which this takes over and keeps to the end of the move.
    pub(crate) async fn move_out(
        &self,
        space: &Space,
        deployment: DeploymentId,
        gate: OwnedMutexGuard<()>,
        log: &crate::DeployLog,
    ) -> Result<()> {
        let inner = &self.inner;
        let moving = self
            .moving(space.id)
            .ok_or_else(|| crate::util::internal("the move is not known any more"))?;
        let (from, to) = (moving.from.as_str(), moving.to.as_str());

        self.enter_phase(space.id, deployment, STOPPING).await?;
        log.hub(&format!(
            "notice: space `{}` stops now while it moves from the backend `{from}` to `{to}`. \
             Requests wait until it starts on `{to}`; its queued and running runs are cancelled",
            space.name
        ));
        let hold = inner.dispatcher.hold(space.id);
        let held = Arc::new(Held { _gate: gate, hold });
        if let Some(m) = locked(&inner.moves.moves).get_mut(&space.id) {
            m.held = Some(Arc::clone(&held));
        }
        for run in inner.store.list_unfinished_runs().await? {
            if run.space_id == space.id
                && matches!(run.state, RunState::Queued | RunState::Running)
                && let Err(e) = self.cancel_run(run.id, Some(moving.by)).await
            {
                tracing::warn!(run = %run.id, "a run of a moving space could not be cancelled: {}", e.message);
            }
        }

        self.enter_phase(space.id, deployment, DRAINING).await?;
        held.hold.drained().await;
        self.runs_ended(space.id).await?;

        // Asked only now: an instance that ran until a moment ago may have
        // written the directory.
        let empty = inner.backends.space_data_empty_on(from, space.id).await?;
        if empty {
            log.hub(&format!(
                "the space's data directory on `{from}` is empty; nothing is handed over"
            ));
            inner.backends.prepare_space_on(to, space.id).await?;
        } else {
            self.enter_phase(space.id, deployment, HANDED_OVER).await?;
            inner.backends.hand_over_space(from, space.id).await?;
            log.hub(&format!("`{from}` handed the space's data over"));
            self.enter_phase(space.id, deployment, TAKEN).await?;
            inner.backends.take_space(to, space.id).await?;
            log.hub(&format!("`{to}` took the space's data"));
        }
        if let Some(m) = locked(&inner.moves.moves).get_mut(&space.id) {
            m.handed_over = Some(!empty);
        }
        self.enter_phase(space.id, deployment, DEPLOYING).await
    }

    /// Waits until no run of the space is going.
    async fn runs_ended(&self, space: SpaceId) -> Result<()> {
        loop {
            let going = self
                .inner
                .store
                .list_unfinished_runs()
                .await?
                .iter()
                .any(|r| r.space_id == space && r.state == RunState::Running);
            if !going {
                return Ok(());
            }
            self.inner.jobs.wake.notify_one();
            tokio::time::sleep(LOOK).await;
        }
    }

    /// Lets the instances of the move's own version start.
    pub(crate) fn allow_moved_version(&self, space: SpaceId, version: VersionId) {
        let held = locked(&self.inner.moves.moves)
            .get(&space)
            .and_then(|m| m.held.clone());
        if let Some(held) = held {
            held.hold.allow(version);
        }
    }

    /// The end of a move whose activation was stored: the space is let
    /// go, the source's directory is removed, and `space.moved` written.
    pub(crate) async fn finish_move(&self, space: SpaceId, deployment: Option<DeploymentId>) {
        let inner = &self.inner;
        let Some(moving) = self.moving(space) else {
            return;
        };
        if let Some(m) = locked(&inner.moves.moves).get_mut(&space) {
            m.held = None;
            m.ended = Some(MoveEnd::Moved);
        }
        drop(moving.held);
        // At a Hub's start the dispatcher does not know the space yet.
        if inner.dispatcher.status(space).is_none() {
            self.resync(space).await;
        }
        if let Err(e) = inner
            .backends
            .remove_space_on(Some(&moving.from), space)
            .await
        {
            tracing::warn!(space = %space, backend = %moving.from, "what the move left on its source could not be removed: {}", e.message);
        }
        self.event(
            "space.moved",
            space,
            Some(moving.by),
            None,
            json!({
                "from": moving.from,
                "to": moving.to,
                "handed_over": moving.handed_over,
                "deployment": deployment.map(|d| d.to_string()),
                "rebuild": moving.rebuild.to_string(),
            }),
        );
        inner.jobs.wake.notify_one();
    }

    /// Undoes a move by its stored phase: the data goes back to the
    /// source if it left it, and the space starts there again. The
    /// space's row then has no phase, and `reason`. An error leaves the
    /// space held and the phase stored, to be tried again.
    pub(crate) async fn undo_move(&self, space: SpaceId, reason: &str) -> Result<()> {
        let inner = &self.inner;
        let Some(moving) = self.moving(space) else {
            return Ok(());
        };
        if moving.held.is_none() {
            // At a Hub's start, or after a deployment that never stopped
            // the space: held now, so that nothing of it starts meanwhile.
            let gate = self.gate(space).lock_owned().await;
            let hold = inner.dispatcher.hold(space);
            let held = Arc::new(Held { _gate: gate, hold });
            if let Some(m) = locked(&inner.moves.moves).get_mut(&space) {
                m.held = Some(held);
            }
        }
        let phase = moving.row.lock().await.phase.clone();
        let (from, to) = (moving.from.as_str(), moving.to.as_str());
        if phase.is_some() {
            // Nothing of the space may run on either side while its data
            // goes back.
            inner.dispatcher.remove_space(space).await;
        }
        match phase.as_deref() {
            Some(HANDED_OVER) => {
                inner.backends.take_space(from, space).await?;
            }
            Some(TAKEN | DEPLOYING) => {
                inner.backends.hand_over_space(to, space).await?;
                inner.backends.take_space(from, space).await?;
            }
            // Nothing left the source.
            _ => {}
        }
        {
            let mut row = moving.row.lock().await;
            let mut next = row.clone();
            next.phase = None;
            next.reason = Some(reason.to_owned());
            if let Err(e) = self.write_move_row(&next).await
                && e.code != ErrorCode::DeployCancelled
            {
                return Err(e);
            }
            *row = next;
        }
        if let Some(m) = locked(&inner.moves.moves).get_mut(&space) {
            m.held = None;
            m.ended = Some(MoveEnd::Undone(reason.to_owned()));
        }
        drop(moving.held);
        if phase.is_some() {
            self.resync(space).await;
        }
        inner.jobs.wake.notify_one();
        Ok(())
    }

    /// Ends a move no deployment of this process drives any more: one
    /// whose deployment ended, or one a stopped Hub left. It finishes if
    /// the space's record names the target, or its active version is on
    /// the target; otherwise it is undone. `None` when no move was under
    /// way: the row has no phase.
    pub(crate) async fn settle_move(
        &self,
        row: &mut RebuildSpaceRow,
        to: &str,
        by: Option<UserId>,
    ) -> Result<Option<MoveEnd>> {
        let inner = &self.inner;
        if let Some(moving) = self.moving(row.space_id) {
            if let Some(ended) = moving.ended.clone() {
                *row = moving.row.lock().await.clone();
                return Ok(Some(ended));
            }
            *row = moving.row.lock().await.clone();
        }
        if row.phase.is_none() {
            return Ok(None);
        }
        let Some(space) = inner.store.space(row.space_id).await? else {
            // Deleted: its deletion removed its directories.
            self.forget_move(row.space_id);
            row.phase = None;
            return Ok(Some(MoveEnd::Undone("the space was deleted".to_owned())));
        };
        let recorded = inner.store.space_backend(space.id).await?;
        let active = match space.active_version_id {
            Some(id) => inner.store.version(id).await?,
            None => None,
        };
        let on_target = active.as_ref().and_then(|v| v.backend.as_deref()) == Some(to);
        let from = match &recorded {
            Some(name) if name != to => name.clone(),
            _ => {
                // The record names the target: the source is where an
                // older version was built.
                inner
                    .store
                    .list_versions(space.id)
                    .await?
                    .iter()
                    .filter_map(|v| v.backend.clone())
                    .find(|b| b != to)
                    .unwrap_or_else(|| to.to_owned())
            }
        };
        if self.moving(space.id).is_none() {
            self.begin_move(row.rebuild_id, row, &from, to, by.unwrap_or(space.owner_id));
        }
        if recorded.as_deref() == Some(to) || on_target {
            if recorded.as_deref() != Some(to) {
                // A script or a document: activated, and its record not
                // yet changed.
                match inner.store.set_space_backend(space.id, &from, to).await {
                    Ok(_) | Err(StoreError::Conflict) => {}
                    Err(e) => return Err(e.into()),
                }
            }
            self.finish_move(space.id, row.deployment_id).await;
            if let Some(moving) = self.moving(space.id) {
                *row = moving.row.lock().await.clone();
            }
            return Ok(Some(MoveEnd::Moved));
        }
        let reason = format!(
            "the Hub stopped while the space moved to `{to}`; the space is back on `{from}` \
             with its data"
        );
        self.undo_move(space.id, &reason).await?;
        if let Some(moving) = self.moving(space.id) {
            *row = moving.row.lock().await.clone();
        }
        Ok(Some(MoveEnd::Undone(reason)))
    }

    /// The spaces a move holds, by the store: those whose row of a rebuild
    /// is `deploying` with a phase. Read at a Hub's start, before the
    /// moves left by a stopped Hub are settled.
    pub(crate) async fn moving_spaces(&self) -> Result<std::collections::HashSet<SpaceId>> {
        let store = &self.inner.store;
        let mut moving: std::collections::HashSet<SpaceId> =
            locked(&self.inner.moves.moves).keys().copied().collect();
        let mut rebuilds = store.unsettled_rebuilds().await?;
        if let Some(running) = store.running_rebuild().await? {
            rebuilds.push(running);
        }
        for (_, rows) in rebuilds {
            moving.extend(
                rows.iter()
                    .filter(|r| {
                        r.phase.is_some()
                            && r.state
                                == openseat_types::api::rebuilds::RebuildSpaceState::Deploying
                    })
                    .map(|r| r.space_id),
            );
        }
        Ok(moving)
    }
}
