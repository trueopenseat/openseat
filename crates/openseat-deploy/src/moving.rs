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
//! from the phase stored last. A hand-over the source refuses again
//! changed nothing: the source only confirms its data, and when it refuses
//! that too by the same rules, its data directory there and not empty
//! ends the undo.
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
use openseat_store::model::{RebuildSpaceRow, Space, SpaceKind};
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

/// How often the end of the old runs is looked at: first after this, then
/// after twice as long each time, up to [`LOOK_MOST`].
const LOOK: Duration = Duration::from_millis(20);
const LOOK_MOST: Duration = Duration::from_secs(5);

/// How long an operation of a move on its way forward is asked again
/// while it answers `busy` (C121(5), C126(9)).
pub(crate) const FORWARD_BUSY: Duration = Duration::from_secs(300);

/// How long a deletion waits for the step of a move under way.
pub(crate) const DELETION_WAIT: Duration = Duration::from_secs(60);

/// The error of a write of a move's row that the store refused.
fn row_error(e: StoreError) -> Error {
    match e {
        StoreError::NotFound | StoreError::Conflict => Error::new(
            ErrorCode::DeployCancelled,
            "the move's row of the rebuild cannot be written any more; the space is left as it \
             was",
        ),
        other => other.into(),
    }
}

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

/// The moves this process drives, by space.
#[derive(Default)]
pub(crate) struct Moves {
    moves: Mutex<HashMap<SpaceId, Moving>>,
    /// The spaces whose move a task of its own tries to end again.
    retrying: Mutex<HashSet<SpaceId>>,
    /// The spaces deleted while a move held them: their tries end, and
    /// nothing of a move begins for them again.
    deleted: Mutex<HashSet<SpaceId>>,
    /// The rows of remains being worked on: one worker per row at a time
    /// (C131(9)).
    pub(crate) remains_working: Mutex<HashSet<crate::remains::RowKey>>,
    /// Set by a test: the next deletion's store step that goes through is
    /// answered as one whose outcome is unknown (C131(5)).
    pub(crate) lose_deletion_answer: std::sync::atomic::AtomicBool,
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
    /// The space's gate; taken out by the end of a move that keeps it a
    /// little longer than the hold (C131(9)).
    gate: Mutex<Option<OwnedMutexGuard<()>>>,
    hold: Hold,
}

impl Held {
    fn new(gate: OwnedMutexGuard<()>, hold: Hold) -> Self {
        Self {
            gate: Mutex::new(Some(gate)),
            hold,
        }
    }

    /// The space's gate, for the caller to keep after the hold goes.
    fn take_gate(&self) -> Option<OwnedMutexGuard<()>> {
        locked(&self.gate).take()
    }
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
    /// `volume.backend_mismatch` for a space that mounts volumes;
    /// `backend.unknown` or `backend.missing`, `backend.stopped`,
    /// `backend.closed` and `backend.not_allowed` for the target or the
    /// source; `backend.weaker` unless `allow_weaker`. `by` asked for the
    /// move: the target's `publishers` must admit that account for a
    /// galaxy's space, and the owner for a personal one.
    pub async fn move_refusal(
        &self,
        space: &Space,
        to: &str,
        allow_weaker: bool,
        by: Option<UserId>,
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
        // Its data would stay behind: a volume belongs to one kind or one
        // backend. A mount made after the last of these looks is refused by
        // the store, since the deployment of the move is stored by then.
        let mounts = self.inner.store.mounts_of_space(space.id).await?;
        if !mounts.is_empty() {
            // The refusal is stored with a rebuild and with a deployment too,
            // and read by who may not read the settings of the space: it has
            // the number, and the names are for the log.
            let names: Vec<_> = mounts.iter().map(|(_, v)| v.name.as_str()).collect();
            tracing::info!(space = %space.name, volumes = ?names, "not moved: it mounts volumes");
            let (count, they) = match names.len() {
                1 => ("1 volume, which does".to_owned(), "it"),
                many => (format!("{many} volumes, which do"), "them"),
            };
            return Ok(Some(Error::new(
                ErrorCode::VolumeBackendMismatch,
                format!(
                    "space `{}` mounts {count} not move to another backend. Unmount {they} first",
                    space.name
                ),
            )));
        }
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
                             of a kind that does not; `systemd` and `podman` move spaces, between \
                             each other. Leave out `--to-backend` to rebuild the space where it is"
                        ),
                    )
                    .with_detail(json!({ "backend": name })),
                ));
            }
        }
        // The owner's work runs there from now on (C29). A galaxy has no
        // account: whoever asked for the move is asked about.
        self.runs_here(space)?;
        let Some(publisher) = space.owner.user().or(by) else {
            return Ok(Some(Error::new(
                ErrorCode::BackendNotAllowed,
                format!(
                    "space `{}` belongs to a galaxy, and the account that asked for its move is \
                     gone; ask for the move again",
                    space.name
                ),
            )));
        };
        if let Err(refused) = self.check_publishers(to, publisher).await {
            return Ok(Some(refused));
        }
        // The safeguards apply to a move as to a start, whatever
        // `allow_weaker` says (C50, C114).
        if let Some(refused) = self.unprotected_refusal(space, to).await? {
            return Ok(Some(refused));
        }
        if !allow_weaker && let Some(weaker) = self.weaker(&from, to, space.kind == SpaceKind::Job)
        {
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
        // A value the Hub made for the space is none of its secrets, and
        // does not hold the space back.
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
    /// or for builds, and for runs of a space with jobs (`jobs`, R9), is not
    /// present on `to` (C34).
    fn weaker(&self, from: &str, to: &str, jobs: bool) -> Option<Error> {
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
            let runs = jobs && had(&report.runs) && !there.is_some_and(|r| r.runs.is_present());
            if instances || builds || runs {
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
        // The source the move's first phase stored (C131(2)); a row of an
        // earlier release names none, and it is read later.
        let mut moving = match row.from_backend.as_deref() {
            Some(from) if from != to => Moving::new(row.rebuild_id, row, from, to, by, false),
            _ => {
                let mut moving = Moving::new(row.rebuild_id, row, to, to, by, false);
                moving.from_known = false;
                moving
            }
        };
        moving.held = Some(Arc::new(Held::new(gate, hold)));
        // Since the phase that stopped it was stored, not since this start
        // (C126(10)).
        moving.held_since = row.held_since.or(Some(self.now()));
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
        // The space is held from the first phase on; since when is stored
        // with it (C126(10)).
        if next.phase.is_none() {
            next.held_since = Some(self.now());
        }
        next.phase = Some(phase.to_owned());
        if phase == STOPPING {
            // Intent first (C131(2)): with the phase that begins the move,
            // its source is stored, and so are the rows of remains of the
            // space's data on the target, where the move is about to put
            // it, and on the source, which it starts to leave. Each goes
            // once its place holds nothing of the space or is the space's.
            next.from_backend = Some(moving.from.clone());
            let rows = [
                self.data_row(space, &moving.name, &moving.to),
                self.data_row(space, &moving.name, &moving.from),
            ];
            self.write_move_row_remains(&next, &rows, &[]).await?;
        } else {
            self.write_move_row(&next).await?;
        }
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
            .map_err(row_error)
    }

    /// [`Deployer::write_move_row`], writing the rows of remains of
    /// `written` and deleting those of `ended` in the same store write
    /// (C131(2)).
    async fn write_move_row_remains(
        &self,
        row: &RebuildSpaceRow,
        written: &[openseat_store::model::Remain],
        ended: &[openseat_store::model::Remain],
    ) -> Result<()> {
        self.inner
            .store
            .update_rebuild_space_remains(row, self.now(), written, ended)
            .await
            .map_err(row_error)
    }

    /// Removes what an earlier move left of the space's data on `to`
    /// before the move puts the data there (C131(3)), under the space's
    /// gate, which the caller holds, before anything of the space stops.
    /// Its row goes once it is gone. While it cannot be removed the move
    /// does not go on: the error is returned, and the space stays as it
    /// was.
    async fn clear_target(&self, space: SpaceId, to: &str) -> Result<()> {
        let inner = &self.inner;
        let Some(row) = inner.store.remains_of(space).await?.into_iter().find(|r| {
            r.kind == openseat_store::model::RemainKind::Data && r.backend.as_deref() == Some(to)
        }) else {
            return Ok(());
        };
        if let Err(e) = self
            .busy_again(None, || inner.backends.remove_space_for_move(to, space))
            .await
        {
            self.note_look(&row, &e.message).await;
            return Err(Error::new(
                e.code,
                format!(
                    "what an earlier move left of the space's data on `{to}` could not be \
                     removed: {}; the move does not go on, and the space stays where it is",
                    e.message
                ),
            ));
        }
        if let Err(e) = self.end_remain(&row).await {
            self.note_look(&row, &e.message).await;
            return Err(e);
        }
        Ok(())
    }

    /// The check of free space before anything of a move stops (K-15): the
    /// source counts the space's data while it still runs, and each of the
    /// two backends answers whether it has the room its copies of that
    /// much data need, in either direction (an undo moves the data back).
    /// A source that cannot count (the `systemd` kind: its data is the
    /// space's user's, and its helper renames) skips the check, and says
    /// so; the target then checks its own room when it takes, and a take
    /// refused for room is undone like any refusal. An answer other than
    /// a count or room, a refusal included, is returned: the move does not
    /// begin, and the space stays where it is.
    async fn room_checked(
        &self,
        space: &Space,
        from: &str,
        to: &str,
        log: &crate::DeployLog,
    ) -> Result<()> {
        let backends = &self.inner.backends;
        let ended = |e: Error| {
            Error::new(
                e.code,
                format!(
                    "{}; the move does not begin, and the space stays on `{from}` as it was",
                    e.message
                ),
            )
            .with_detail(json!({ "backend": from }))
        };
        let Some(bytes) = backends
            .space_data_size_on(from, space.id)
            .await
            .map_err(ended)?
        else {
            log.hub(&format!(
                "`{from}` cannot count the space's data before the move, so the free space \
                 for it is checked by `{to}` when it takes the data"
            ));
            return Ok(());
        };
        for name in [from, to] {
            backends
                .room_for_move_on(name, bytes)
                .await
                .map_err(|e| ended(e).with_detail(json!({ "backend": name })))?;
        }
        log.hub(&format!(
            "the space's data holds {bytes} bytes; `{from}` and `{to}` have room for its copies"
        ));
        Ok(())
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
        if let Some(refused) = self
            .move_refusal(&current, to, moving.allow_weaker, moving.by)
            .await?
        {
            return Err(refused);
        }
        go_on()?;
        // Data an earlier move left on the target is never taken for the
        // space's data (C131(3)).
        self.clear_target(space.id, to).await?;
        go_on()?;
        // Room for the copies before anything stops (K-15).
        self.room_checked(space, from, to, log).await?;
        go_on()?;

        self.enter_phase(space.id, deployment, STOPPING).await?;
        log.hub(&format!(
            "notice: space `{}` stops now while it moves from the backend `{from}` to `{to}`. \
             Requests wait until it starts on `{to}`. A run that is going is waited for; \
             queued runs start after the move",
            space.name
        ));
        let hold = inner.dispatcher.hold(space.id);
        let held = Arc::new(Held::new(gate, hold));
        let since = moving.row.lock().await.held_since;
        if let Some(m) = locked(&inner.moves.moves).get_mut(&space.id) {
            m.held = Some(Arc::clone(&held));
            m.held_since = since.or(Some(self.now()));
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
                space.id,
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
            self.asked_again(
                space.id,
                cancel,
                log,
                "the preparation of the directory",
                || backends.prepare_space_for_move(to, space.id),
            )
            .await?;
            self.set_op_ended(space.id, true);
        } else {
            self.enter_phase(space.id, deployment, HANDED_OVER).await?;
            // Ended only when it succeeded (C119): an error may have left
            // it part-done, and the undo asks for it again first.
            self.asked_again(space.id, cancel, log, "the hand-over", || {
                backends.hand_over_space(from, space.id)
            })
            .await?;
            self.set_op_ended(space.id, true);
            log.hub(&format!("`{from}` handed the space's data over"));
            go_on()?;
            self.enter_phase(space.id, deployment, TAKEN).await?;
            self.asked_again(space.id, cancel, log, "the take", || {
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
    /// answers `busy`, with a rebuild's pauses, for at most
    /// [`FORWARD_BUSY`] (C122, C126(9)): `busy` is not final, and a repeat
    /// finishes what the busy call may have left. Each `busy` is kept as
    /// the move's last error, with what the backend said holds the space,
    /// so that `admin status` shows it. After [`FORWARD_BUSY`] the last
    /// `busy` is returned: the move is undone, and held and tried again by
    /// a task of its own, which keeps neither the rebuild's turn nor a
    /// deletion waiting. Any other answer is returned. A cancel is seen
    /// between the tries: the last `busy` is then returned, and the undo
    /// asks again.
    async fn asked_again<T, F, Fut>(
        &self,
        space: SpaceId,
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
        let mut waited = Duration::ZERO;
        loop {
            let error = match operation().await {
                Err(e) if matches!(Kind::of(&e), Some(k @ Kind::Busy(_)) if k.code() == e.code) => {
                    e
                }
                done => return done,
            };
            let mut noted = error.clone();
            noted.message = format!("{what} answered busy: {}", error.message);
            self.note_failed_try(space, &noted).await;
            if waited >= FORWARD_BUSY {
                log.hub(&format!(
                    "{what} answered busy for {} s ({}); the move is undone, and the Hub tries \
                     again",
                    waited.as_secs(),
                    error.message
                ));
                return Err(error);
            }
            let pause = pauses[tries.min(pauses.len() - 1)].min(FORWARD_BUSY - waited);
            tries += 1;
            waited += pause;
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
    /// [`DELETION_WAIT`] in all (C124(8)), and not after `until` when it is
    /// given (C131(7)): a unit of the space that was stopped a moment ago
    /// may still be settling. Then, or for any other answer, the answer is
    /// returned.
    pub(crate) async fn busy_again<T, F, Fut>(
        &self,
        until: Option<openseat_store::model::Millis>,
        mut operation: F,
    ) -> Result<T>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        use openseat_exec::error::Error as Kind;
        let pauses = crate::rebuild::PAUSES;
        let mut waited = Duration::ZERO;
        let mut tries = 0;
        loop {
            let left = match until {
                Some(until) => Duration::from_millis(
                    u64::try_from(until.saturating_sub(self.now())).unwrap_or(0),
                )
                .min(DELETION_WAIT - waited),
                None => DELETION_WAIT - waited,
            };
            match operation().await {
                Err(e)
                    if matches!(Kind::of(&e), Some(k @ Kind::Busy(_)) if k.code() == e.code)
                        && !left.is_zero() =>
                {
                    let pause = pauses[tries.min(pauses.len() - 1)].min(left);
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
        // The source is never taken to be the target (C114): when a
        // restart could not tell the source, nothing is removed.
        let from = (moving.from != moving.to).then_some(moving.from.as_str());
        // Before the space is let go (C131(2)): the target is the space's
        // place now, and its row goes; the source is named by a row, which
        // the first phase wrote, and which is written again for a move an
        // earlier release began. A store that refuses either leaves the
        // move held, to be tried again.
        let left = from.map(|from| self.data_row(space, &moving.name, from));
        inner
            .store
            .delete_remain(&self.data_row(space, &moving.name, &moving.to))
            .await?;
        if let Some(left) = &left {
            inner.store.insert_remain(left).await?;
        }
        // The gate is kept while what the move left on its source goes, so
        // that its row is deleted, and the space's id there released, under
        // it (C131(9)); the hold goes now, and the space serves on its
        // target meanwhile.
        let gate = moving.held.as_ref().and_then(|held| held.take_gate());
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
        // What the move left on its source goes; the row stays when the
        // removal fails (C126(6)).
        if let Some(left) = &left {
            self.remove_left(left, gate.is_some(), None).await;
        }
        drop(gate);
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
            let held = Arc::new(Held::new(gate, hold));
            let since = moving.row.lock().await.held_since;
            if let Some(m) = locked(&inner.moves.moves).get_mut(&space) {
                m.held = Some(held);
                m.held_since = since.or(Some(self.now()));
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
                // A hand-over the source refuses again changed nothing:
                // the data is with the source, which only confirms it. The
                // phase stays, so that a repeated undo asks again.
                let mut kept = false;
                if repeat {
                    let repeated = backends.hand_over_space(from, space).await;
                    kept = matches!(&repeated, Err(e) if matches!(
                        openseat_exec::error::Error::of(e),
                        Some(openseat_exec::error::Error::Refused(_))
                    ));
                    self.repeated(space, "hand-over", repeated)?;
                }
                if !kept {
                    self.undo_phase(space, GIVEN_BACK).await?;
                }
                self.take_back(from, space, kept).await?;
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
                self.take_back(from, space, false).await?;
            }
            Some(GIVEN_BACK) => {
                self.take_back(from, space, false).await?;
            }
            _ => {}
        }
        // The data is on the source again. What the move put on the
        // target goes, and its row with it, under the gate; a removal that
        // fails leaves the row with the error, for the housekeeping
        // (C126(6), C131(2)). Nothing left the source before the hand-over:
        // only an empty directory the target made is removed now, and a
        // directory with anything in it is not the space's data, which the
        // row names until the housekeeping removes it.
        let target = self.data_row(space, &moving.name, to);
        // A source a restart could not tell stands for the target: then
        // nothing is removed there.
        if phase.is_some() && from != to {
            match phase.as_deref() {
                Some(HANDED_OVER | TAKEN | DEPLOYING | GIVING_BACK | GIVEN_BACK) => {
                    self.remove_left(&target, true, None).await;
                }
                _ => match backends.space_data_empty_on(to, space).await {
                    Ok(true) => self.remove_left(&target, true, None).await,
                    Ok(false) => {
                        let why = crate::util::internal(
                            "the directory the move found on the target is not empty, so it is \
                             not removed with the undo; it is not the space's data, and the \
                             housekeeping removes it once no version or move of the space names \
                             the backend",
                        );
                        self.remove_left(&target, true, Some(&why)).await;
                    }
                    Err(e) => self.remove_left(&target, true, Some(&e)).await,
                },
            }
        }
        {
            let mut row = moving.row.lock().await;
            let mut next = row.clone();
            next.phase = None;
            next.held_since = None;
            next.reason = Some(reason.to_owned());
            // The source is the space's place again: its row goes with the
            // end of the undo (C131(2)).
            let ended: Vec<_> = (phase.is_some() && from != to)
                .then(|| self.data_row(space, &moving.name, from))
                .into_iter()
                .collect();
            if let Err(e) = self.write_move_row_remains(&next, &[], &ended).await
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
    ///
    /// `own`: the undo of a hand-over the source refused again, so the
    /// data never left it. A source whose take (which confirms the data in place by
    /// walking it) and hand-over both refuse the tree, and whose data
    /// directory is there and not empty, holds its data where it was: the
    /// refused hand-over changed nothing, and the entry it refuses (such
    /// as a pipe) stays the space's. Both kinds answer that question only
    /// when no note and no neutral form of the space exists (C145(1)): a
    /// neutral form means the data may have left, and the undo is asked
    /// again. Without this the undo of a hand-over
    /// refused by the move's rules was tried again without end.
    async fn take_back(&self, from: &str, space: SpaceId, own: bool) -> Result<()> {
        use openseat_exec::error::Error as Kind;
        let backends = &self.inner.backends;
        let refused = |e: &Error| matches!(Kind::of(e), Some(Kind::Refused(_)));
        match backends.take_space(from, space).await {
            Ok(_) => Ok(()),
            Err(e) if refused(&e) => {
                tracing::info!(space = %space, backend = %from, "the source refused to take the data back: {}; its hand-over is asked first", e.message);
                match backends.hand_over_space(from, space).await {
                    Ok(()) => backends.take_space(from, space).await.map(|_| ()),
                    Err(h) if own && refused(&h) => {
                        match backends.space_data_empty_on(from, space).await {
                            Ok(false) => {
                                tracing::info!(space = %space, backend = %from, "the source refuses to hand over its data as it refuses to take it: {}; its data directory is there and not empty, so the data never left it", h.message);
                                Ok(())
                            }
                            _ => Err(h),
                        }
                    }
                    Err(h) => Err(h),
                }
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
                // Said, so that the operator (and the real test, C144(3))
                // sees which step was finished again.
                tracing::info!(space = %space, "the {what} this process did not see end was repeated to its end before the undo");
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
                m.by = m.by.or(by).or(space.owner.user());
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
                // A move this process tried before: not one a stopped Hub
                // left, so the undo says why it ended so late.
                let reason = (!now).then(|| {
                    format!(
                        "the move to `{to}` could not be undone at once and was undone when tried \
                         again ({tries} time(s)); the space is back on its source with its data"
                    )
                });
                match deployer
                    .settle_move_with(&mut row, &to, by, reason.as_deref())
                    .await
                {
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
            let Some(row) = rows
                .into_iter()
                .find(|r| r.space_id == space && r.phase.is_some())
            else {
                continue;
            };
            let from = match (row.from_backend.clone(), store.space_backend(space).await?) {
                // Stored with the move's first phase (C131(2)).
                (Some(from), _) if from != to => from,
                (_, Some(name)) if name != to => name,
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
