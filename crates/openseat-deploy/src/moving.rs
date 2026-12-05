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
//! * `stopping`: the checks are made again, under the gate. The
//!   dispatcher holds the space ([`Dispatcher::hold`]), so that no
//!   instance of it starts but the move's own, and no run of it starts;
//!   its instances drain. A run that is going is waited for; queued runs
//!   wait, and start after the move with the version active then (C114).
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
//! An operation of a move that was started is never cut off: a cancel or
//! a time limit is seen only between the phases. Whether a space has
//! moved is decided from its active version and its backend together:
//! when either names the target the move finishes; otherwise it is undone
//! by its phase, and nothing is undone when that cannot be read.
//!
//! The undo records its own progress (C114): before `handed_over` the
//! space starts again on its source, and an empty directory the target
//! made goes; from `handed_over` on, the operation of the stored phase is
//! first repeated to its end when this process did not see it end, then
//! `giving_back` is stored and the target hands the data over, then
//! `given_back` is stored and the source takes it. A repeated undo starts
//! from the phase stored last. A step that fails leaves the space held and
//! its phase stored; it is tried again without end, with a rebuild's
//! pauses, and holds up no other space and no later rebuild. Deleting the
//! space ends the hold, and removes what lies with the Hub's user.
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
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::OwnedMutexGuard;

/// The phases of a move, stored in the rebuild's row before each begins.
pub const STOPPING: &str = "stopping";
pub const DRAINING: &str = "draining";
pub const HANDED_OVER: &str = "handed_over";
pub const TAKEN: &str = "taken";
pub const DEPLOYING: &str = "deploying";
/// The phases of an undo: the target hands the data back, then the source
/// takes it.
pub const GIVING_BACK: &str = "giving_back";
pub const GIVEN_BACK: &str = "given_back";

/// Why a space is left out of a move of all spaces, or skipped at its
/// turn: it is on the target already.
pub fn already_on(to: &str) -> String {
    format!("the space is on the backend `{to}` already")
}

/// Why a space is skipped at its turn while an earlier move holds it.
pub const NOT_ENDED: &str = "an earlier move of the space is not finished or undone yet; the \
     Hub tries it again, and the space can be rebuilt once it has ended";

/// How often the end of the old instances and runs is looked at.
const LOOK: Duration = Duration::from_millis(20);

/// The moves this process drives, by space.
#[derive(Default)]
pub(crate) struct Moves {
    moves: Mutex<HashMap<SpaceId, Moving>>,
    /// The spaces whose move a task of its own tries to end again.
    retrying: Mutex<HashSet<SpaceId>>,
    /// The spaces deleted while a move held them: their tries end.
    deleted: Mutex<HashSet<SpaceId>>,
}

/// One move under way.
#[derive(Clone)]
pub(crate) struct Moving {
    pub rebuild: RebuildId,
    pub from: String,
    pub to: String,
    pub by: UserId,
    /// Whether the rebuild allows a weaker target, for the checks made
    /// again under the gate.
    allow_weaker: bool,
    /// Whether this process saw the operation of the phase stored last
    /// end. A move a stopped Hub left does not know: its undo repeats it.
    op_ended: bool,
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
        // The safeguards apply to a move as to a start, whatever
        // `allow_weaker` says (C50, C114).
        if let Some(refused) = self.unprotected_refusal(space, to).await? {
            return Ok(Some(refused));
        }
        if !allow_weaker && let Some(weaker) = self.weaker(&from, to) {
            return Ok(Some(weaker));
        }
        Ok(None)
    }

    /// `safeguards.backend_unprotected` when `to` is unprotected while the
    /// safeguards apply and the space holds secrets or integrations, or
    /// is public: content there could read what the Hub's user reads.
    async fn unprotected_refusal(&self, space: &Space, to: &str) -> Result<Option<Error>> {
        let Some(check) = self.inner.unprotected_check.get() else {
            return Ok(None);
        };
        if !check(to) {
            return Ok(None);
        }
        let store = &self.inner.store;
        let mut held = Vec::new();
        if !store.list_secrets(space.id).await?.is_empty() {
            held.push("secrets");
        }
        if !store.attachments(space.id).await?.is_empty() {
            held.push("integrations");
        }
        let public = store
            .space(space.id)
            .await?
            .is_some_and(|s| s.visibility == openseat_types::project::Visibility::Public);
        if held.is_empty() && !public {
            return Ok(None);
        }
        let what = match (held.is_empty(), public) {
            (false, true) => format!("holds {} and is public", held.join(" and ")),
            (false, false) => format!("holds {}", held.join(" and ")),
            _ => "is public".to_owned(),
        };
        Ok(Some(
            Error::new(
                ErrorCode::SafeguardsBackendUnprotected,
                format!(
                    "space `{}` {what}, so it does not move to the backend `{to}`: content there \
                     runs as the Hub's user and could read them. `--allow-weaker` does not \
                     change this. Remove them from the space first, or move it to a protected \
                     backend",
                    space.name
                ),
            )
            .with_detail(json!({ "backend": to })),
        ))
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
            // A protection still undecided on the source counts as present
            // (C114); on the target only a decided one counts.
            let had = |e: &openseat_exec::Established| {
                e.is_present() || matches!(e, openseat_exec::Established::Pending { .. })
            };
            let instances =
                had(&report.instances) && !there.is_some_and(|r| r.instances.is_present());
            let builds = had(&report.builds) && !there.is_some_and(|r| r.builds.is_present());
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
        allow_weaker: bool,
    ) {
        locked(&self.inner.moves.deleted).remove(&row.space_id);
        locked(&self.inner.moves.moves).insert(
            row.space_id,
            Moving {
                rebuild,
                from: from.to_owned(),
                to: to.to_owned(),
                by,
                allow_weaker,
                op_ended: false,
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
        drop(row);
        self.set_op_ended(space, false);
        Ok(())
    }

    /// Notes whether the operation of the phase stored last has ended.
    fn set_op_ended(&self, space: SpaceId, ended: bool) {
        if let Some(m) = locked(&self.inner.moves.moves).get_mut(&space) {
            m.op_ended = ended;
        }
    }

    /// Stores a phase of the undo before it begins.
    async fn undo_phase(&self, space: SpaceId, phase: &str) -> Result<()> {
        let moving = self
            .moving(space)
            .ok_or_else(|| crate::util::internal("the move is not known any more"))?;
        let mut row = moving.row.lock().await;
        let mut next = row.clone();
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
    /// which this takes over and keeps to the end of the move. A cancel,
    /// and the time limit of the drain, are seen only between operations:
    /// an operation that was started runs to its end (C114).
    pub(crate) async fn move_out(
        &self,
        space: &Space,
        deployment: DeploymentId,
        gate: OwnedMutexGuard<()>,
        cancel: &tokio::sync::watch::Receiver<bool>,
        log: &crate::DeployLog,
    ) -> Result<()> {
        let inner = &self.inner;
        let moving = self
            .moving(space.id)
            .ok_or_else(|| crate::util::internal("the move is not known any more"))?;
        let (from, to) = (moving.from.as_str(), moving.to.as_str());
        let go_on = || {
            if *cancel.borrow() {
                Err(crate::deployment::cancelled())
            } else {
                Ok(())
            }
        };

        // Checked again under the gate: the build may have taken long, and
        // the target may have been closed, or found weaker, meanwhile.
        let current = inner
            .store
            .space(space.id)
            .await?
            .ok_or_else(|| Error::new(ErrorCode::RequestNotFound, "the space was deleted"))?;
        if let Some(refused) = self.move_refusal(&current, to, moving.allow_weaker).await? {
            return Err(refused);
        }
        go_on()?;

        self.enter_phase(space.id, deployment, STOPPING).await?;
        log.hub(&format!(
            "notice: space `{}` stops now while it moves from the backend `{from}` to `{to}`. \
             Requests wait until it starts on `{to}`. A run that is going is waited for; \
             queued runs start after the move",
            space.name
        ));
        let hold = inner.dispatcher.hold(space.id);
        let held = Arc::new(Held { _gate: gate, hold });
        if let Some(m) = locked(&inner.moves.moves).get_mut(&space.id) {
            m.held = Some(Arc::clone(&held));
        }

        self.enter_phase(space.id, deployment, DRAINING).await?;
        crate::deployment::step(
            inner.clock.as_ref(),
            cancel,
            inner.config.timeouts.queue,
            || {
                Error::new(
                    ErrorCode::DeployInProgress,
                    "the space's instances and runs did not end in time; the move is undone",
                )
            },
            async {
                held.hold.drained().await;
                self.runs_ended(space.id).await
            },
        )
        .await?;

        // Asked only now: an instance that ran until a moment ago may have
        // written the directory.
        let empty = inner.backends.space_data_empty_on(from, space.id).await?;
        go_on()?;
        if empty {
            log.hub(&format!(
                "the space's data directory on `{from}` is empty; nothing is handed over"
            ));
            let prepared = inner.backends.prepare_space_on(to, space.id).await;
            self.set_op_ended(space.id, true);
            prepared?;
        } else {
            self.enter_phase(space.id, deployment, HANDED_OVER).await?;
            let handed = inner.backends.hand_over_space(from, space.id).await;
            self.set_op_ended(space.id, true);
            handed?;
            log.hub(&format!("`{from}` handed the space's data over"));
            go_on()?;
            self.enter_phase(space.id, deployment, TAKEN).await?;
            let taken = inner.backends.take_space(to, space.id).await;
            self.set_op_ended(space.id, true);
            taken?;
            log.hub(&format!("`{to}` took the space's data"));
        }
        if let Some(m) = locked(&inner.moves.moves).get_mut(&space.id) {
            m.handed_over = Some(!empty);
        }
        go_on()?;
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

    /// The end of a move whose activation was stored: the queued runs
    /// take the version active on the target, the space is let go, the
    /// source's directory is removed, and `space.moved` written. An error
    /// leaves the space held, to be tried again.
    pub(crate) async fn finish_move(
        &self,
        space: SpaceId,
        deployment: Option<DeploymentId>,
    ) -> Result<()> {
        let inner = &self.inner;
        let Some(moving) = self.moving(space) else {
            return Ok(());
        };
        // No run fails because of a move (C114): those queued before or
        // during it start on the target, with the version active there.
        if let Some(active) = inner
            .store
            .space(space)
            .await?
            .and_then(|s| s.active_version_id)
            && let Some(version) = inner.store.version(active).await?
        {
            inner
                .store
                .move_queued_runs(space, &moving.to, version.id, version.number, self.now())
                .await?;
        }
        if let Some(m) = locked(&inner.moves.moves).get_mut(&space) {
            m.held = None;
            m.ended = Some(MoveEnd::Moved);
        }
        drop(moving.held);
        // At a Hub's start the dispatcher does not know the space yet.
        if inner.dispatcher.status(space).is_none() {
            self.resync(space).await;
        }
        // The source is never taken to be the target (C114): when a
        // restart could not tell the source, nothing is removed.
        let from = (moving.from != moving.to).then_some(moving.from.as_str());
        if let Some(from) = from
            && let Err(e) = inner.backends.remove_space_on(Some(from), space).await
        {
            tracing::warn!(space = %space, backend = %from, "what the move left on its source could not be removed: {}", e.message);
        }
        self.event(
            "space.moved",
            space,
            Some(moving.by),
            None,
            json!({
                "from": from,
                "to": moving.to,
                "handed_over": moving.handed_over,
                "deployment": deployment.map(|d| d.to_string()),
                "rebuild": moving.rebuild.to_string(),
            }),
        );
        inner.jobs.wake.notify_one();
        Ok(())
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
        // The operation of the stored phase, when this process did not see
        // it end, is repeated to its end before the reverse one starts: no
        // two operations ever run on one tree (C114). Its error is the
        // kind's to reverse; the undo goes on.
        let repeat = !moving.op_ended;
        let backends = &inner.backends;
        match phase.as_deref() {
            Some(HANDED_OVER) => {
                if repeat && let Err(e) = backends.hand_over_space(from, space).await {
                    tracing::warn!(space = %space, "the hand-over repeated before the undo failed: {}", e.message);
                }
                self.undo_phase(space, GIVEN_BACK).await?;
                backends.take_space(from, space).await?;
            }
            Some(TAKEN | DEPLOYING | GIVING_BACK) => {
                if repeat
                    && phase.as_deref() == Some(TAKEN)
                    && let Err(e) = backends.take_space(to, space).await
                {
                    tracing::warn!(space = %space, "the take repeated before the undo failed: {}", e.message);
                }
                if phase.as_deref() != Some(GIVING_BACK) {
                    self.undo_phase(space, GIVING_BACK).await?;
                }
                backends.hand_over_space(to, space).await?;
                self.undo_phase(space, GIVEN_BACK).await?;
                backends.take_space(from, space).await?;
            }
            Some(GIVEN_BACK) => {
                backends.take_space(from, space).await?;
            }
            // Nothing left the source. An empty directory the target made
            // for the move goes; one with anything in it stays.
            _ => {
                if matches!(backends.space_data_empty_on(to, space).await, Ok(true))
                    && let Err(e) = backends.remove_space_on(Some(to), space).await
                {
                    tracing::warn!(space = %space, backend = %to, "the move's empty directory could not be removed: {}", e.message);
                }
            }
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
        self.settle_move_with(row, to, by, None).await
    }

    /// [`Deployer::settle_move`], with the reason an undo gives.
    pub(crate) async fn settle_move_with(
        &self,
        row: &mut RebuildSpaceRow,
        to: &str,
        by: Option<UserId>,
        reason: Option<&str>,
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
        let from = match self.moving(space.id) {
            Some(moving) => moving.from,
            None => match &recorded {
                Some(name) if name != to => name.clone(),
                _ => {
                    // The record names the target: the source is where an
                    // older version was built. With none left it is not
                    // known, and `to` stands for it: nothing is removed.
                    inner
                        .store
                        .list_versions(space.id)
                        .await?
                        .iter()
                        .filter_map(|v| v.backend.clone())
                        .find(|b| b != to)
                        .unwrap_or_else(|| to.to_owned())
                }
            },
        };
        if self.moving(space.id).is_none() {
            self.begin_move(
                row.rebuild_id,
                row,
                &from,
                to,
                by.unwrap_or(space.owner_id),
                false,
            );
        }
        if recorded.as_deref() == Some(to) || on_target {
            if let Some(recorded) = recorded.as_deref()
                && recorded != to
            {
                // A script or a document: activated, and its record not
                // yet changed.
                match inner.store.set_space_backend(space.id, recorded, to).await {
                    Ok(_) | Err(StoreError::Conflict) => {}
                    Err(e) => return Err(e.into()),
                }
            }
            self.finish_move(space.id, row.deployment_id).await?;
            if let Some(moving) = self.moving(space.id) {
                *row = moving.row.lock().await.clone();
            }
            return Ok(Some(MoveEnd::Moved));
        }
        let reason = reason.map_or_else(
            || {
                format!(
                    "the Hub stopped while the space moved to `{to}`; the space is back on \
                     `{from}` with its data"
                )
            },
            str::to_owned,
        );
        self.undo_move(space.id, &reason).await?;
        if let Some(moving) = self.moving(space.id) {
            *row = moving.row.lock().await.clone();
        }
        Ok(Some(MoveEnd::Undone(reason)))
    }

    /// Whether a task of its own tries to end the move of the space.
    pub(crate) fn retrying_move(&self, space: SpaceId) -> bool {
        locked(&self.inner.moves.retrying).contains(&space)
    }

    /// Tries to end a move that could not be finished or undone, again
    /// and again, with the pauses of a rebuild, until it ends or the space
    /// is deleted (C114). One task per space; the space stays held
    /// meanwhile, and nothing else waits for it.
    pub(crate) fn retry_move(&self, row: RebuildSpaceRow, to: &str, by: Option<UserId>) {
        let space = row.space_id;
        if !locked(&self.inner.moves.retrying).insert(space) {
            return;
        }
        let (deployer, to) = (self.clone(), to.to_owned());
        tokio::spawn(async move {
            let inner = &deployer.inner;
            let mut row = row;
            let pauses = crate::rebuild::PAUSES;
            let mut tries = 0;
            loop {
                let pause = pauses[tries.min(pauses.len() - 1)];
                tries += 1;
                inner.clock.sleep(pause).await;
                if locked(&inner.moves.deleted).contains(&space) {
                    break;
                }
                match deployer.settle_move(&mut row, &to, by).await {
                    Ok(Some(end)) => match deployer.end_move_row(&mut row, end).await {
                        Ok(()) => break,
                        Err(e) => {
                            tracing::warn!(space = %space, "the end of a move could not be stored yet: {}; the Hub tries again", e.message);
                        }
                    },
                    Ok(None) => {
                        deployer.forget_move(space);
                        break;
                    }
                    Err(e) => {
                        tracing::warn!(space = %space, "a move could not be finished or undone yet: {}; the Hub tries again", e.message);
                    }
                }
            }
            locked(&inner.moves.retrying).remove(&space);
            inner.jobs.wake.notify_one();
        });
    }

    /// Ends the hold of a move on a space about to be deleted (C114): its
    /// tries stop, and the backends of the move are returned, so that
    /// what lies with the Hub's user can be removed after the deletion.
    pub(crate) fn end_move_for_deletion(&self, space: SpaceId) -> Option<(String, String)> {
        let gone = locked(&self.inner.moves.moves).remove(&space)?;
        locked(&self.inner.moves.deleted).insert(space);
        let ends = (gone.from.clone(), gone.to.clone());
        drop(gone);
        self.inner.jobs.wake.notify_one();
        Some(ends)
    }

    /// Removes what a deleted space's move left with the Hub's user, and
    /// any directory of it on the move's two backends: a backend that
    /// takes the data back removes it then. Best effort, logged.
    pub(crate) async fn discard_moved_data(&self, space: SpaceId, ends: (String, String)) {
        let backends = &self.inner.backends;
        for name in [ends.0.as_str(), ends.1.as_str()] {
            if backends.take_space(name, space).await.is_ok()
                && let Err(e) = backends.remove_space_on(Some(name), space).await
            {
                tracing::warn!(space = %space, backend = %name, "what a deleted space's move left could not be removed: {}", e.message);
            }
        }
    }

    /// The spaces a move holds, by the store: those whose row of a rebuild
    /// is `deploying` with a phase. Read at a Hub's start, before the
    /// moves left by a stopped Hub are settled.
    pub(crate) async fn moving_spaces(&self) -> Result<HashSet<SpaceId>> {
        let store = &self.inner.store;
        // A move holds runs back only from `stopping` on (C114): while it
        // builds on the target, the space runs on its source as before.
        let mut moving: HashSet<SpaceId> = locked(&self.inner.moves.moves)
            .iter()
            .filter(|(_, m)| m.held.is_some())
            .map(|(space, _)| *space)
            .collect();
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
