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
//! first repeated to its end when this process did not see it succeed,
//! then `giving_back` is stored and the target hands the data over, then
//! `given_back` is stored and the source takes it. A repeated undo starts
//! from the phase stored last.
//!
//! An operation counts as ended only when it succeeded (C119). The undo
//! goes on past a repeat that failed only when the error says that the
//! call changed nothing ([`changed_nothing`]): a refusal by a rule, a
//! thing not found, a backend stopped or missing before it began. Any
//! other error may have left the operation part-done; the same operation
//! is asked again, and the kind finishes it. A step that fails leaves the
//! space held and its phase stored; it is tried again without end, with a
//! rebuild's pauses, by a task of its own that holds up no other space and
//! no later rebuild. The row of the rebuild says how often, when last, and
//! with what error. At a Hub's start the space is held at once, and the
//! work goes to that task. A deletion of the space waits for the step
//! under way; then the tries end, and what lies on either backend or with
//! the Hub's user is removed.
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
/// The phase of the row of a deleted space whose data could not be
/// removed everywhere yet (C122): followed by the backends, separated by
/// commas, where something of it may be left. The housekeeping tries
/// again until it is gone; the row then ends.
pub const LEFT: &str = "left:";

/// Why a space is left out of a move of all spaces, or skipped at its
/// turn: it is on the target already.
pub fn already_on(to: &str) -> String {
    format!("the space is on the backend `{to}` already")
}

/// Why a space is skipped at its turn while an earlier move holds it.
pub const NOT_ENDED: &str = "an earlier move of the space is not finished or undone yet; the \
     Hub tries it again, and the space can be rebuilt once it has ended";

/// How often the end of the old runs is looked at: first after this, then
/// after twice as long each time, up to [`LOOK_MOST`].
const LOOK: Duration = Duration::from_millis(20);
const LOOK_MOST: Duration = Duration::from_secs(5);

/// How long a deletion waits for the step of a move under way.
pub(crate) const DELETION_WAIT: Duration = Duration::from_secs(60);

/// Whether the error of an operation of a move says that the call changed
/// nothing (C119): a refusal by a rule of the kind made before anything
/// changed, a thing not found, a kind that does not move, or a backend
/// that was stopped or missing before the operation began. Read from the
/// error's kind together with its code. Anything else, `busy` included,
/// may have left the operation part-done: it is asked again.
pub fn changed_nothing(error: &Error) -> bool {
    use openseat_exec::error::Error as Kind;
    match Kind::of(error) {
        Some(
            kind @ (Kind::Refused(_)
            | Kind::NotFound(_)
            | Kind::Unsupported
            | Kind::Stopped(_)
            | Kind::Missing(_)),
        ) => kind.code() == error.code,
        Some(Kind::Busy(_) | Kind::Unassigned(_) | Kind::Mismatch { .. }) | None => false,
    }
}

/// What an operator and a second deletion are told of a deleted space's
/// data that could not be removed everywhere yet (C122).
fn left_message(name: &str, on: &[(String, Error)]) -> String {
    let places = on
        .iter()
        .map(|(backend, error)| format!("on `{backend}`: {}", error.message))
        .collect::<Vec<_>>()
        .join("; ");
    format!(
        "space `{name}` was deleted, but its data could not be removed everywhere yet: \
         {places}. The Hub tries again in its housekeeping until it is gone"
    )
}

/// The moves this process drives, by space.
#[derive(Default)]
pub(crate) struct Moves {
    moves: Mutex<HashMap<SpaceId, Moving>>,
    /// The spaces whose move a task of its own tries to end again.
    retrying: Mutex<HashSet<SpaceId>>,
    /// The spaces deleted while a move held them: their tries end, and
    /// nothing of a move begins for them again.
    deleted: Mutex<HashSet<SpaceId>>,
    /// What deleted spaces left on a backend or with the Hub's user, by
    /// space, until the housekeeping removed it (C122).
    left: Mutex<HashMap<SpaceId, Left>>,
}

/// What a deleted space's data left, and where (C122).
#[derive(Clone)]
pub(crate) struct Left {
    name: String,
    /// The space's row of the rebuild that records it, when there is one.
    row: Option<RebuildSpaceRow>,
    /// The backends where something may be left, each with the error that
    /// kept it there.
    on: Vec<(String, Error)>,
    /// When the deletion first left it.
    since: openseat_store::model::Millis,
}

/// One move under way.
#[derive(Clone)]
pub(crate) struct Moving {
    pub rebuild: RebuildId,
    /// The space's name, for what an operator is told.
    name: String,
    pub from: String,
    pub to: String,
    /// Whether `from` is known: a move a stopped Hub left is held before
    /// its source is read from the store (C119).
    from_known: bool,
    pub by: Option<UserId>,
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
    /// Since when the space is held (C122).
    held_since: Option<openseat_store::model::Millis>,
    /// Held by each attempt to finish or undo the move, and by a deletion
    /// of the space: no two of them run at once.
    step: Arc<tokio::sync::Mutex<()>>,
    /// How often the move could not be finished or undone, and the last
    /// error with its time.
    tries: u32,
    last_error: Option<(String, openseat_store::model::Millis)>,
    /// Whether the data was handed over; `None` until known.
    handed_over: Option<bool>,
    /// Set once the move's deployment has ended it: finished, or undone.
    ended: Option<MoveEnd>,
}

impl Moving {
    fn new(
        rebuild: RebuildId,
        row: &RebuildSpaceRow,
        from: &str,
        to: &str,
        by: Option<UserId>,
        allow_weaker: bool,
    ) -> Self {
        Self {
            rebuild,
            name: row.space_name.to_string(),
            from: from.to_owned(),
            to: to.to_owned(),
            from_known: true,
            by,
            allow_weaker,
            op_ended: false,
            row: Arc::new(tokio::sync::Mutex::new(row.clone())),
            held: None,
            held_since: None,
            step: Arc::new(tokio::sync::Mutex::new(())),
            tries: 0,
            last_error: None,
            handed_over: None,
            ended: None,
        }
    }
}

pub(crate) struct Held {
    _gate: OwnedMutexGuard<()>,
    hold: Hold,
}

/// What a deletion holds of a space's move while it deletes the space:
/// the move's step, and its gate and hold when it has them.
pub(crate) struct ForDeletion {
    /// The move's two backends, when this process knows them.
    pub ends: Option<(String, String)>,
    /// The space's gate and the dispatcher's hold, as the move took them.
    pub held: Option<Arc<Held>>,
    _step: tokio::sync::OwnedMutexGuard<()>,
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
    /// is public: content there could read what the Hub's user reads. A
    /// deployer with no check set refuses every move, as it refuses every
    /// `public` (C119).
    async fn unprotected_refusal(&self, space: &Space, to: &str) -> Result<Option<Error>> {
        let Some(check) = self.inner.unprotected_check.get() else {
            return Ok(Some(
                Error::new(
                    ErrorCode::SafeguardsBackendUnprotected,
                    format!(
                        "no check of unprotected backends is set on this deployer, so space `{}` \
                         does not move to the backend `{to}`",
                        space.name
                    ),
                )
                .with_detail(json!({ "backend": to })),
            ));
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
        locked(&self.inner.moves.moves).insert(
            row.space_id,
            Moving::new(rebuild, row, from, to, Some(by), allow_weaker),
        );
    }

    /// Holds the space of a move no deployment of this process drives (a
    /// move a stopped Hub left, or one whose task was let go), before
    /// anything of it is read: its gate and the dispatcher's hold are
    /// taken, so that nothing of the space starts and no deployment of it
    /// goes on while the move is not ended (C119). Its source is read
    /// later. Nothing when the move is known already.
    pub(crate) async fn hold_move(&self, row: &RebuildSpaceRow, to: &str, by: Option<UserId>) {
        let space = row.space_id;
        if self.is_moving(space) || locked(&self.inner.moves.deleted).contains(&space) {
            return;
        }
        let gate = self.gate(space).lock_owned().await;
        // A deletion that held the gate meanwhile ended it for good.
        if self.was_deleted(space) {
            return;
        }
        let hold = self.inner.dispatcher.hold(space);
        let mut moves = locked(&self.inner.moves.moves);
        if moves.contains_key(&space) {
            return;
        }
        let mut moving = Moving::new(row.rebuild_id, row, to, to, by, false);
        moving.from_known = false;
        moving.held = Some(Arc::new(Held { _gate: gate, hold }));
        moving.held_since = Some(self.now());
        moves.insert(space, moving);
    }

    /// The spaces a move holds in this process, by name, from the moment
    /// they are held (C122), with what an operator is told: the backends,
    /// since when, and, once a try failed, how often it was tried, when
    /// last, and the error (C119). A move whose end could not be stored
    /// yet is named too.
    pub fn held_moves(&self) -> Vec<String> {
        let retrying = locked(&self.inner.moves.retrying).clone();
        let mut held: Vec<String> = Vec::new();
        for (space, moving) in locked(&self.inner.moves.moves).iter() {
            if moving.held.is_none() && !retrying.contains(space) {
                continue;
            }
            // A move a stopped Hub left may not have read its source yet.
            let from = if moving.from_known {
                format!("from `{}` ", moving.from)
            } else {
                String::new()
            };
            let since = match (&moving.held, moving.held_since) {
                (Some(_), Some(since)) => format!(
                    "the space is stopped since {}",
                    openseat_types::api::Timestamp::from_millis(since)
                ),
                _ => "its end could not be stored yet".to_owned(),
            };
            let tries = match &moving.last_error {
                Some((error, at)) => format!(
                    "tried {} time(s), last at {}: {error}",
                    moving.tries,
                    openseat_types::api::Timestamp::from_millis(*at)
                ),
                None => "its step is under way".to_owned(),
            };
            held.push(format!(
                "space `{}` is held by a move {from}to `{}` that is not finished or undone \
                 yet; {since}; {tries}. The Hub keeps trying; see `openseat admin rebuilds {}`",
                moving.name, moving.to, moving.rebuild
            ));
        }
        held.sort();
        held
    }

    /// The deleted spaces whose data could not be removed everywhere yet
    /// (C122), each with where and why, for `admin status`.
    pub fn left_data(&self) -> Vec<String> {
        let mut left: Vec<String> = locked(&self.inner.moves.left)
            .values()
            .map(|left| {
                format!(
                    "{} (since {})",
                    left_message(&left.name, &left.on),
                    openseat_types::api::Timestamp::from_millis(left.since)
                )
            })
            .collect();
        left.sort();
        left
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
            m.held_since = Some(self.now());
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
        // `busy` is asked again, with a rebuild's pauses: a unit of the
        // space that stopped a moment ago may still be known (C122). Only a
        // final answer undoes the move.
        let backends = &inner.backends;
        let empty = self
            .asked_again(
                cancel,
                log,
                "the check that the data directory is empty",
                || backends.space_data_empty_on(from, space.id),
            )
            .await?;
        go_on()?;
        if empty {
            log.hub(&format!(
                "the space's data directory on `{from}` is empty; nothing is handed over"
            ));
            self.asked_again(cancel, log, "the preparation of the directory", || {
                backends.prepare_space_on(to, space.id)
            })
            .await?;
            self.set_op_ended(space.id, true);
        } else {
            self.enter_phase(space.id, deployment, HANDED_OVER).await?;
            // Ended only when it succeeded (C119): an error may have left
            // it part-done, and the undo asks for it again first.
            self.asked_again(cancel, log, "the hand-over", || {
                backends.hand_over_space(from, space.id)
            })
            .await?;
            self.set_op_ended(space.id, true);
            log.hub(&format!("`{from}` handed the space's data over"));
            go_on()?;
            self.enter_phase(space.id, deployment, TAKEN).await?;
            self.asked_again(cancel, log, "the take", || {
                backends.take_space(to, space.id)
            })
            .await?;
            self.set_op_ended(space.id, true);
            log.hub(&format!("`{to}` took the space's data"));
        }
        if let Some(m) = locked(&inner.moves.moves).get_mut(&space.id) {
            m.handed_over = Some(!empty);
        }
        go_on()?;
        self.enter_phase(space.id, deployment, DEPLOYING).await
    }

    /// An operation of a move on its way forward, asked again while it
    /// answers `busy`, with a rebuild's pauses (C122): `busy` is never
    /// final, and a repeat finishes what the busy call may have left. Any
    /// other answer is returned. A cancel is seen between the tries: the
    /// last `busy` is then returned, and the undo asks again.
    async fn asked_again<T, F, Fut>(
        &self,
        cancel: &tokio::sync::watch::Receiver<bool>,
        log: &crate::DeployLog,
        what: &str,
        mut operation: F,
    ) -> Result<T>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        use openseat_exec::error::Error as Kind;
        let pauses = crate::rebuild::PAUSES;
        let mut tries = 0;
        loop {
            let error = match operation().await {
                Err(e) if matches!(Kind::of(&e), Some(k @ Kind::Busy(_)) if k.code() == e.code) => {
                    e
                }
                done => return done,
            };
            let pause = pauses[tries.min(pauses.len() - 1)];
            tries += 1;
            log.hub(&format!(
                "{what} answered busy ({}); asked again in {} s",
                error.message,
                pause.as_secs()
            ));
            let mut cancelled = cancel.clone();
            tokio::select! {
                _ = cancelled.wait_for(|c| *c) => return Err(error),
                () = self.inner.clock.sleep(pause) => {}
            }
        }
    }

    /// An operation of a deletion on a space's data, asked again while it
    /// answers `busy`, with a rebuild's pauses, for up to
    /// [`DELETION_WAIT`] in all (C124(8)): a unit of the space that was
    /// stopped a moment ago may still be settling. Then, or for any other
    /// answer, the answer is returned.
    pub(crate) async fn busy_again<T, F, Fut>(&self, mut operation: F) -> Result<T>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        use openseat_exec::error::Error as Kind;
        let pauses = crate::rebuild::PAUSES;
        let mut waited = Duration::ZERO;
        let mut tries = 0;
        loop {
            match operation().await {
                Err(e)
                    if matches!(Kind::of(&e), Some(k @ Kind::Busy(_)) if k.code() == e.code)
                        && waited < DELETION_WAIT =>
                {
                    let pause = pauses[tries.min(pauses.len() - 1)].min(DELETION_WAIT - waited);
                    tries += 1;
                    waited += pause;
                    self.inner.clock.sleep(pause).await;
                }
                done => return done,
            }
        }
    }

    /// Waits until no run of the space is going: only the space's own
    /// unfinished runs are read, with pauses that grow (C119).
    async fn runs_ended(&self, space: SpaceId) -> Result<()> {
        let mut pause = LOOK;
        loop {
            let going = self
                .inner
                .store
                .list_unfinished_runs_of(space)
                .await?
                .iter()
                .any(|r| r.state == RunState::Running);
            if !going {
                return Ok(());
            }
            self.inner.jobs.wake.notify_one();
            tokio::time::sleep(pause).await;
            pause = pause.saturating_mul(2).min(LOOK_MOST);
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

    /// The end of a move whose activation was stored: the space is let go,
    /// the source's directory is removed, and `space.moved` written. The
    /// runs queued before or during the move take the version active on
    /// the target when they are picked to start (C114, C119). An error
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
        if let Some(m) = locked(&inner.moves.moves).get_mut(&space) {
            m.held = None;
            m.held_since = None;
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
            moving.by,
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
                m.held_since = Some(self.now());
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
        // it succeed, is repeated to its end before the reverse one starts:
        // no two operations ever run on one tree (C114). The undo goes on
        // past it only when it succeeded or its error says that nothing was
        // changed; otherwise the phase stays, and it is asked again (C119).
        let repeat = !moving.op_ended;
        let backends = &inner.backends;
        match phase.as_deref() {
            Some(HANDED_OVER) => {
                if repeat {
                    let repeated = backends.hand_over_space(from, space).await;
                    self.repeated(space, "hand-over", repeated)?;
                }
                self.undo_phase(space, GIVEN_BACK).await?;
                self.take_back(from, space).await?;
            }
            Some(TAKEN | DEPLOYING | GIVING_BACK) => {
                if repeat && phase.as_deref() == Some(TAKEN) {
                    let repeated = backends.take_space(to, space).await.map(|_| ());
                    self.repeated(space, "take", repeated)?;
                }
                if phase.as_deref() != Some(GIVING_BACK) {
                    self.undo_phase(space, GIVING_BACK).await?;
                }
                backends.hand_over_space(to, space).await?;
                self.undo_phase(space, GIVEN_BACK).await?;
                self.take_back(from, space).await?;
            }
            Some(GIVEN_BACK) => {
                self.take_back(from, space).await?;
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
            m.held_since = None;
            m.ended = Some(MoveEnd::Undone(reason.to_owned()));
        }
        drop(moving.held);
        if phase.is_some() {
            self.resync(space).await;
        }
        inner.jobs.wake.notify_one();
        Ok(())
    }

    /// The source takes the space's data back. A take it refuses is
    /// followed by a hand-over of the source and a second take: a refused
    /// hand-over may have left the tree in the neutral place with its top
    /// still the space's user's (the helper's check that nothing of the
    /// user runs, made again before the account goes), which a take
    /// refuses and a hand-over finishes. In every other case of a refused
    /// take the hand-over confirms, or refuses, and changes nothing
    /// (C119, piece 4.3-J).
    async fn take_back(&self, from: &str, space: SpaceId) -> Result<()> {
        use openseat_exec::error::Error as Kind;
        let backends = &self.inner.backends;
        match backends.take_space(from, space).await {
            Ok(_) => Ok(()),
            Err(e) if matches!(Kind::of(&e), Some(Kind::Refused(_))) => {
                tracing::info!(space = %space, backend = %from, "the source refused to take the data back: {}; its hand-over is asked first", e.message);
                backends.hand_over_space(from, space).await?;
                backends.take_space(from, space).await.map(|_| ())
            }
            Err(e) => Err(e),
        }
    }

    /// The end of an operation repeated before an undo: it counts as ended
    /// when it succeeded; the undo goes on past an error only when the
    /// error says that nothing was changed ([`changed_nothing`]).
    fn repeated(&self, space: SpaceId, what: &str, result: Result<()>) -> Result<()> {
        match result {
            Ok(()) => {
                self.set_op_ended(space, true);
                Ok(())
            }
            Err(e) if changed_nothing(&e) => {
                tracing::info!(space = %space, "the {what} repeated before the undo changed nothing: {}; the undo goes on", e.message);
                Ok(())
            }
            Err(e) => Err(e),
        }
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
    ///
    /// The space is held before anything is read (C119): a move a stopped
    /// Hub left takes the space's gate and the dispatcher's hold first, so
    /// that a store that cannot be read leaves it held, not open. Each
    /// attempt holds the move's step, which a deletion waits for; one that
    /// finds the space deleted ends and touches no data.
    pub(crate) async fn settle_move_with(
        &self,
        row: &mut RebuildSpaceRow,
        to: &str,
        by: Option<UserId>,
        reason: Option<&str>,
    ) -> Result<Option<MoveEnd>> {
        let inner = &self.inner;
        let id = row.space_id;
        let deleted = || Ok(Some(MoveEnd::Undone("the space was deleted".to_owned())));
        if let Some(moving) = self.moving(id) {
            if let Some(ended) = moving.ended.clone() {
                *row = moving.row.lock().await.clone();
                return Ok(Some(ended));
            }
            *row = moving.row.lock().await.clone();
        }
        if row.phase.is_none() {
            return Ok(None);
        }
        if self.was_deleted(id) {
            return deleted();
        }
        self.hold_move(row, to, by).await;
        let Some(moving) = self.moving(id) else {
            return deleted();
        };
        let _step = Arc::clone(&moving.step).lock_owned().await;
        if self.was_deleted(id) {
            return deleted();
        }
        // Another attempt may have ended it meanwhile.
        let Some(moving) = self.moving(id) else {
            return Ok(None);
        };
        if let Some(ended) = moving.ended.clone() {
            *row = moving.row.lock().await.clone();
            return Ok(Some(ended));
        }
        *row = moving.row.lock().await.clone();
        if row.phase.is_none() {
            return Ok(None);
        }
        let Some(space) = inner.store.space(id).await? else {
            // Deleted: its deletion removed its directories.
            self.forget_move(id);
            row.phase = None;
            return deleted();
        };
        let recorded = inner.store.space_backend(space.id).await?;
        let active = match space.active_version_id {
            Some(id) => inner.store.version(id).await?,
            None => None,
        };
        let on_target = active.as_ref().and_then(|v| v.backend.as_deref()) == Some(to);
        let from = if moving.from_known {
            moving.from.clone()
        } else {
            let from = match &recorded {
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
            };
            if let Some(m) = locked(&inner.moves.moves).get_mut(&id) {
                m.from.clone_from(&from);
                m.from_known = true;
                m.by = m.by.or(by).or(Some(space.owner_id));
            }
            from
        };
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

    fn was_deleted(&self, space: SpaceId) -> bool {
        locked(&self.inner.moves.deleted).contains(&space)
    }

    /// Whether a task of its own tries to end the move of the space.
    pub(crate) fn retrying_move(&self, space: SpaceId) -> bool {
        locked(&self.inner.moves.retrying).contains(&space)
    }

    /// Notes a try of a move that could not be finished or undone (C119):
    /// how often, when, and the error, in memory for `admin status` and in
    /// the reason of the space's row of the rebuild, whose phase stays.
    pub(crate) async fn note_failed_try(&self, space: SpaceId, error: &Error) {
        let now = self.now();
        let noted = locked(&self.inner.moves.moves).get_mut(&space).map(|m| {
            m.tries += 1;
            m.last_error = Some((error.message.clone(), now));
            (m.tries, Arc::clone(&m.row))
        });
        let Some((tries, row)) = noted else {
            return;
        };
        let mut row = row.lock().await;
        let mut next = row.clone();
        next.reason = Some(format!(
            "the move is not finished or undone yet; tried {tries} time(s), last at {}: {}. The \
             Hub keeps trying, and the space stays stopped meanwhile",
            openseat_types::api::Timestamp::from_millis(now),
            error.message
        ));
        if self.write_move_row(&next).await.is_ok() {
            *row = next;
        }
    }

    /// Tries to end a move that could not be finished or undone, again
    /// and again, with the pauses of a rebuild, until it ends or the space
    /// is deleted (C114). One task per space; the space stays held
    /// meanwhile, and nothing else waits for it. With `now`, the first try
    /// is made at once: a move a stopped Hub left (C119).
    pub(crate) fn retry_move(&self, row: RebuildSpaceRow, to: &str, by: Option<UserId>, now: bool) {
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
                if !(now && tries == 0) {
                    let pause = pauses[(tries - usize::from(now)).min(pauses.len() - 1)];
                    inner.clock.sleep(pause).await;
                }
                tries += 1;
                if deployer.was_deleted(space) {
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
                        deployer.note_failed_try(space, &e).await;
                    }
                }
            }
            locked(&inner.moves.retrying).remove(&space);
            inner.jobs.wake.notify_one();
        });
    }

    /// Waits, up to [`DELETION_WAIT`], for the step of the space's move
    /// under way, and keeps it from the next one: what a deletion holds
    /// while it deletes the space (C119). `None` when no move is known in
    /// this process; an error when the step did not end in time, and then
    /// nothing of the move has changed.
    pub(crate) async fn move_for_deletion(&self, space: SpaceId) -> Result<Option<ForDeletion>> {
        let Some(moving) = self.moving(space) else {
            return Ok(None);
        };
        let step = tokio::select! {
            step = Arc::clone(&moving.step).lock_owned() => step,
            () = self.inner.clock.sleep(DELETION_WAIT) => {
                return Err(Error::new(
                    ErrorCode::DeployInProgress,
                    "a step of the space's move did not end in time; the move goes on as it \
                     was. Delete the space again",
                ));
            }
        };
        // The step that ran may have ended the move.
        let Some(moving) = self.moving(space) else {
            return Ok(None);
        };
        Ok(Some(ForDeletion {
            ends: moving
                .from_known
                .then(|| (moving.from.clone(), moving.to.clone())),
            held: moving.held.clone(),
            _step: step,
        }))
    }

    /// Ends the move of a deleted space (C114, C119): its tries stop,
    /// nothing of a move begins for it again, and its hold goes.
    pub(crate) fn end_move_for_deletion(&self, space: SpaceId) {
        locked(&self.inner.moves.deleted).insert(space);
        let gone = locked(&self.inner.moves.moves).remove(&space);
        drop(gone);
        self.inner.jobs.wake.notify_one();
    }

    /// The space's row of a move that the store holds a phase for, with
    /// the move's two backends: the rebuild's target, and the source that
    /// the space's record or its versions name. Read before a deletion, so
    /// that a deletion repeated after a failed one finds them still (C119).
    /// A row of a deleted space whose data is left ([`LEFT`]) is not a
    /// move's.
    pub(crate) async fn stored_move(
        &self,
        space: SpaceId,
    ) -> Result<Option<(RebuildSpaceRow, (String, String))>> {
        let store = &self.inner.store;
        let mut rebuilds = store.unsettled_rebuilds().await?;
        if let Some(running) = store.running_rebuild().await? {
            rebuilds.push(running);
        }
        for (rebuild, rows) in rebuilds {
            let Some(to) = rebuild.to_backend else {
                continue;
            };
            let Some(row) = rows.into_iter().find(|r| {
                r.space_id == space && r.phase.as_deref().is_some_and(|p| !p.starts_with(LEFT))
            }) else {
                continue;
            };
            let from = match store.space_backend(space).await? {
                Some(name) if name != to => name,
                _ => store
                    .list_versions(space)
                    .await?
                    .iter()
                    .filter_map(|v| v.backend.clone())
                    .find(|b| *b != to)
                    .unwrap_or_else(|| to.clone()),
            };
            return Ok(Some((row, (from, to))));
        }
        Ok(None)
    }

    /// Removes a deleted space's data on each of `names`: what lies with
    /// the Hub's user is taken by the backend first, then the backend's
    /// directory goes (C114). What cannot be removed is recorded, with
    /// where and why, in the space's row of the rebuild when there is one
    /// and in memory, the housekeeping tries again until it is gone, and
    /// `admin status` names it (C122). An error says what is left.
    pub(crate) async fn discard_deleted_data(
        &self,
        space: SpaceId,
        name: &str,
        row: Option<RebuildSpaceRow>,
        names: Vec<String>,
    ) -> Result<()> {
        let since = locked(&self.inner.moves.left)
            .get(&space)
            .map_or_else(|| self.now(), |left| left.since);
        let on = self.discard_on(space, &names, true).await;
        let left = Left {
            name: name.to_owned(),
            row,
            on,
            since,
        };
        self.record_left(space, left).await
    }

    /// Takes and removes on each backend; what failed, with its error.
    /// A deletion asks again on `busy` (`patient`); the housekeeping, which
    /// comes back anyway, does not wait.
    async fn discard_on(
        &self,
        space: SpaceId,
        names: &[String],
        patient: bool,
    ) -> Vec<(String, Error)> {
        let backends = &self.inner.backends;
        let mut unique: Vec<&String> = Vec::new();
        for name in names {
            if !unique.contains(&name) {
                unique.push(name);
            }
        }
        let mut left = Vec::new();
        for name in unique {
            let take = || backends.take_space(name, space);
            let taken = if patient {
                self.busy_again(take).await
            } else {
                take().await
            };
            let taken = match taken {
                Ok(_) => Ok(()),
                // Nothing of the space is there.
                Err(e)
                    if matches!(
                        openseat_exec::error::Error::of(&e),
                        Some(openseat_exec::error::Error::NotFound(_))
                    ) =>
                {
                    Ok(())
                }
                Err(e) => Err(e),
            };
            let remove = || backends.remove_space_on(Some(name), space);
            let removed = match taken {
                Ok(()) if patient => self.busy_again(remove).await,
                Ok(()) => remove().await,
                Err(e) => Err(e),
            };
            if let Err(e) = removed {
                tracing::warn!(space = %space, backend = %name, "what a deleted space left could not be removed yet: {}; the housekeeping tries again", e.message);
                left.push((name.clone(), e));
            }
        }
        left
    }

    /// Stores what is left of a deleted space, or that nothing is left any
    /// more: its row of the rebuild takes the phase [`LEFT`] with the
    /// backends and a reason that names them, or ends.
    async fn record_left(&self, space: SpaceId, mut left: Left) -> Result<()> {
        let message = left_message(&left.name, &left.on);
        if left.on.is_empty() {
            // Nothing of the space is left on any backend: its
            // container-side id, being released since its rows were
            // deleted, may be given again (C125(1)). Released before the
            // row ends, so that a failure leaves the row's `left:` phase,
            // and the housekeeping, also after a restart, tries again.
            if let Err(e) = self.inner.store.release_container_uid(space).await {
                tracing::warn!(space = %space, "the container-side id of a deleted space could not be released yet: {e}; the housekeeping tries again");
                locked(&self.inner.moves.left).insert(space, left);
                return Err(e.into());
            }
        }
        if let Some(row) = left.row.as_mut() {
            let mut next = row.clone();
            if left.on.is_empty() {
                next.state = openseat_types::api::rebuilds::RebuildSpaceState::Skipped;
                next.phase = None;
                next.reason = Some(openseat_store::model::REBUILD_SPACE_DELETED.to_owned());
            } else {
                next.state = openseat_types::api::rebuilds::RebuildSpaceState::Deploying;
                next.phase = Some(format!(
                    "{LEFT}{}",
                    left.on
                        .iter()
                        .map(|(name, _)| name.as_str())
                        .collect::<Vec<_>>()
                        .join(",")
                ));
                next.reason = Some(message.clone());
            }
            match self
                .inner
                .store
                .update_rebuild_space(&next, self.now())
                .await
            {
                Ok(()) => *row = next,
                // A row the store keeps as it is: what is left stays in
                // memory, and is still tried again.
                Err(e) => {
                    tracing::warn!(space = %space, "what a deleted space left could not be recorded in its row of the rebuild: {e}")
                }
            }
        }
        let first = left.on.first().map(|(_, e)| e.code);
        if left.on.is_empty() {
            locked(&self.inner.moves.left).remove(&space);
            return Ok(());
        }
        locked(&self.inner.moves.left).insert(space, left);
        Err(Error::new(
            first.unwrap_or(ErrorCode::InstanceLost),
            message,
        ))
    }

    /// Notes a row of a deleted space whose data is left, found in the
    /// store (at a start): `admin status` names it, and the housekeeping
    /// tries again.
    pub(crate) fn note_left_row(&self, row: &RebuildSpaceRow) {
        let Some(on) = row.phase.as_deref().and_then(|p| p.strip_prefix(LEFT)) else {
            return;
        };
        let mut left = locked(&self.inner.moves.left);
        left.entry(row.space_id).or_insert_with(|| Left {
            name: row.space_name.to_string(),
            row: Some(row.clone()),
            on: on
                .split(',')
                .filter(|n| !n.is_empty())
                .map(|n| {
                    (
                        n.to_owned(),
                        Error::new(
                            ErrorCode::InstanceLost,
                            "not removed yet when the Hub started",
                        ),
                    )
                })
                .collect(),
            since: self.now(),
        });
    }

    /// Tries again to remove what deleted spaces left (C122): the rows the
    /// store records and what this process keeps. The number of spaces
    /// whose data is now gone.
    pub(crate) async fn retry_left_data(&self) -> Result<u64> {
        let store = &self.inner.store;
        let mut rebuilds = store.unsettled_rebuilds().await?;
        if let Some(running) = store.running_rebuild().await? {
            rebuilds.push(running);
        }
        for (_, rows) in rebuilds {
            for row in rows {
                self.note_left_row(&row);
            }
        }
        let spaces: Vec<SpaceId> = locked(&self.inner.moves.left).keys().copied().collect();
        let mut gone = 0;
        for space in spaces {
            if self.retry_left_of(space).await == Some(Ok(())) {
                gone += 1;
            }
        }
        Ok(gone)
    }

    /// Tries again to remove what the deleted space left, if anything is
    /// known to be left: `None` when nothing is, otherwise whether all of
    /// it is gone now, or what is still left.
    pub(crate) async fn retry_left_of(&self, space: SpaceId) -> Option<Result<()>> {
        let left = locked(&self.inner.moves.left).get(&space).cloned()?;
        let names: Vec<String> = left.on.iter().map(|(name, _)| name.clone()).collect();
        let on = self.discard_on(space, &names, false).await;
        Some(self.record_left(space, Left { on, ..left }).await)
    }

    /// What is left of a deleted space found in the store, read before a
    /// second deletion: noted, so that the deletion tries again.
    pub(crate) async fn find_left_of(&self, space: SpaceId) -> Result<()> {
        if locked(&self.inner.moves.left).contains_key(&space) {
            return Ok(());
        }
        let store = &self.inner.store;
        let mut rebuilds = store.unsettled_rebuilds().await?;
        if let Some(running) = store.running_rebuild().await? {
            rebuilds.push(running);
        }
        for (_, rows) in rebuilds {
            for row in rows.iter().filter(|r| r.space_id == space) {
                self.note_left_row(row);
            }
        }
        Ok(())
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
                        r.phase.as_deref().is_some_and(|p| !p.starts_with(LEFT))
                            && r.state
                                == openseat_types::api::rebuilds::RebuildSpaceState::Deploying
                    })
                    .map(|r| r.space_id),
            );
        }
        Ok(moving)
    }
}

#[cfg(test)]
mod tests {
    use super::changed_nothing;
    use openseat_exec::error::{self as kind, Error as Kind};
    use openseat_types::error::{Error, ErrorCode};

    /// C119: one test for each class of error of an operation of a move.
    #[test]
    fn a_refusal_by_a_rule_changed_nothing() {
        assert!(changed_nothing(&kind::refused(
            "`take_space`",
            "a unit of the space's user runs"
        )));
        // A kind that does not move asked nothing either.
        assert!(changed_nothing(&kind::unsupported("take_space")));
    }

    #[test]
    fn a_thing_not_found_changed_nothing() {
        assert!(changed_nothing(&kind::not_found(
            "`hand_over_space`",
            "no data directory here"
        )));
    }

    #[test]
    fn a_backend_stopped_or_missing_before_the_operation_began_changed_nothing() {
        assert!(changed_nothing(&Error::from(Kind::Stopped("b".into()))));
        assert!(changed_nothing(&Error::from(Kind::Missing("b".into()))));
    }

    #[test]
    fn busy_is_always_asked_again() {
        assert!(!changed_nothing(&kind::busy(
            "the space's data",
            "another request moves it"
        )));
    }

    #[test]
    fn an_error_of_no_known_class_may_have_changed_something() {
        // A walk stopped part-way, a helper that did not answer, anything.
        for error in [
            Error::new(ErrorCode::InstanceLost, "the walk was stopped part-way"),
            Error::new(
                ErrorCode::IsolationProtectionMissing,
                "the helper is not there",
            ),
            Error::new(ErrorCode::DeployInterrupted, "anything"),
            Error::from(Kind::Mismatch {
                recorded: "a".into(),
                chosen: "b".into(),
            }),
        ] {
            assert!(!changed_nothing(&error), "{error:?}");
        }
        // A mark whose code is not its kind's is not believed.
        let mut odd = kind::refused("`take_space`", "refused");
        odd.code = ErrorCode::DeployInterrupted;
        assert!(!changed_nothing(&odd));
    }
}
