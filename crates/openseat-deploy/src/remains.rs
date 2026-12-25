//! What deletions and moves still have to remove (stage 4, C126, C131).
//!
//! A deletion writes, in the one store step that deletes the space's rows,
//! a row of remains for each thing of the space still to be removed: its
//! data on each backend that may hold some, each private environment, and
//! the Hub's own files of the space with its logs. The store makes the rows
//! of the environments and of the files from the rows it deletes (C131(1)).
//! A move writes the rows for the place it is about to put data on and for
//! the place it leaves with the phase that begins it, and deletes a row
//! when its place is known to hold nothing of the space or has become the
//! space's own (C131(2)). Each removal is tried by itself and deletes its
//! row once what it names is gone; one that fails leaves its row with the
//! error and the count of tries. The start of the Hub and the housekeeping
//! try the rows again, a bounded number per pass, the one looked at
//! longest ago first; every look at a row is noted as its last try, also
//! when the row only waits (C131(4)). `admin status` names every row.
//!
//! Every removal holds the space's gate. The data of a space that still
//! lives is removed only while no version of the space and no move of it
//! names that backend: a row of remains never leads to the removal of data
//! the space uses. The space's container-side id is released by the store,
//! in the step that deletes the last row of a deleted space's data, and
//! nowhere else (C131(9), C132(1)). Rows of a backend that is not
//! configured are kept, and so is the id (C132(2)).

use crate::util::remove_tree;
use crate::{Deployer, locked};
use openseat_exec::error::Error as Kind;
use openseat_store::model::{Millis, Remain, RemainKind};
use openseat_store::repo::{Store, StoreError};
use openseat_types::error::{Error, Result};
use openseat_types::id::SpaceId;
use std::path::Path;
use std::time::Duration;

/// How many rows of remains one pass of the start or the housekeeping
/// works on at most. A deleted space's data or environment can take up to
/// [`crate::moving::DELETION_WAIT`] while its backend answers `busy`.
pub const PER_PASS: u32 = 20;

/// How long a deletion tries its removals in all before it answers
/// (C131(7)): what is not gone by then is the housekeeping's.
pub const INLINE: Duration = Duration::from_secs(10);

/// How many rows `admin status` names at most.
const NAMED_MOST: u32 = 200;

/// What names one row: its space, backend, kind and key.
pub(crate) type RowKey = (SpaceId, String, &'static str, String);

fn row_key(row: &Remain) -> RowKey {
    (
        row.space_id,
        row.backend.clone().unwrap_or_default(),
        row.kind.as_str(),
        row.key.clone().unwrap_or_default(),
    )
}

/// What one pass over rows of remains did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemainsPass {
    /// Rows whose thing is gone now.
    pub removed: u64,
    /// One line per row that still waits, with why.
    pub errors: Vec<String>,
    /// Each row that still waits, with why.
    pub waiting: Vec<(Remain, String)>,
}

/// How the work on one row ended.
enum Outcome {
    /// What it names is gone, and so is the row.
    Removed,
    /// It waits for a later pass, with why.
    Waits(String),
}

/// What a row names, for an operator.
pub(crate) fn what(row: &Remain) -> String {
    let on = row.backend.as_deref().unwrap_or_default();
    match row.kind {
        RemainKind::Data => format!("its data on `{on}`"),
        RemainKind::Environment => format!(
            "its environment `{}` on `{on}`",
            row.key.as_deref().unwrap_or_default()
        ),
        RemainKind::Files => {
            "its files on the Hub (logs, held archives, outputs, bundles)".to_owned()
        }
    }
}

/// What a row names, for a space's owner: no path of the Hub and no key.
fn owner_what(row: &Remain) -> String {
    match row.kind {
        RemainKind::Data => format!(
            "its data on the backend `{}`",
            row.backend.as_deref().unwrap_or_default()
        ),
        RemainKind::Environment => "a private environment of it".to_owned(),
        RemainKind::Files => "its files on the Hub".to_owned(),
    }
}

/// What an administrator who deleted a space is told when things of it
/// wait (C126(5)): each thing and why.
pub(crate) fn waiting_message(name: &str, waiting: &[(Remain, String)]) -> String {
    let things = waiting
        .iter()
        .map(|(row, why)| format!("{}: {why}", what(row)))
        .collect::<Vec<_>>()
        .join("; ");
    format!(
        "space `{name}` was deleted, but {} thing(s) of it could not be removed yet: {things}. \
         The Hub tries again in its housekeeping until they are gone; `openseat admin status` \
         names them",
        waiting.len()
    )
}

/// What an owner who does not hold `server.status.read` is told (C131(7)):
/// which kinds of things are still being removed, without the Hub's paths
/// and without a command that needs that permission.
pub(crate) fn owner_message(name: &str, waiting: &[(Remain, String)]) -> String {
    let mut things: Vec<String> = Vec::new();
    for (row, _) in waiting {
        let thing = owner_what(row);
        if !things.contains(&thing) {
            things.push(thing);
        }
    }
    format!(
        "space `{name}` was deleted. Some of its files are still being removed: {}. The Hub \
         removes them by itself; its administrator sees the details",
        things.join(", ")
    )
}

/// Removes one leftover: a tree that is not there is gone already.
fn remove_files(path: &Path, what: &str, errors: &mut Vec<String>) {
    if let Err(e) = remove_tree(path) {
        errors.push(format!("{what}: {e}"));
    }
}

/// Removes one log: a log that is not there is gone already.
fn remove_log(path: &Path, errors: &mut Vec<String>) {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => errors.push(format!("the log {}: {e}", path.display())),
    }
}

/// Lets the row go from the set of rows being worked on when dropped.
struct Working<'a, S: Store + 'static> {
    deployer: &'a Deployer<S>,
    key: RowKey,
}

impl<S: Store + 'static> Drop for Working<'_, S> {
    fn drop(&mut self) {
        locked(&self.deployer.inner.moves.remains_working).remove(&self.key);
    }
}

impl<S: Store + 'static> Deployer<S> {
    /// Ends the row of a thing that is gone, under the space's gate. The
    /// store releases the space's container-side id in the same step when
    /// the row was the last row of a deleted space's data (C125(1),
    /// C132(1)); a deletion that fails keeps the row, and releases nothing,
    /// and its caller notes the try. Answers whether this call deleted the
    /// row.
    pub(crate) async fn end_remain(&self, row: &Remain) -> Result<bool> {
        Ok(self.inner.store.delete_remain(row).await?)
    }

    /// Notes a look at a row (C131(4)): one more try, now, with why it
    /// waits. A row that is gone meanwhile is left so.
    pub(crate) async fn note_look(&self, row: &Remain, why: &str) {
        match self.inner.store.note_remain_try(row, self.now(), why).await {
            Ok(()) | Err(StoreError::NotFound) => {}
            Err(e) => {
                tracing::warn!(space = %row.space_name, "a look at a row of remains could not be noted: {e}");
            }
        }
    }

    /// One pass of the start or the housekeeping over the rows of remains:
    /// at most [`PER_PASS`] rows, the one looked at longest ago first.
    pub async fn remains_pass(&self) -> Result<RemainsPass> {
        let rows = self.inner.store.list_remains(PER_PASS).await?;
        Ok(self.work_on_remains(&rows, false, None).await)
    }

    /// Works on each of `rows`, each by itself: one that fails does not
    /// stop the others (C126(3)). `held` when the caller holds the gate of
    /// the rows' space. With `until`, no row is begun and `busy` is not
    /// asked again after that time: the rows not tried are the
    /// housekeeping's (C131(7)).
    pub(crate) async fn work_on_remains(
        &self,
        rows: &[Remain],
        held: bool,
        until: Option<Millis>,
    ) -> RemainsPass {
        let mut pass = RemainsPass::default();
        for row in rows {
            let outcome = if until.is_some_and(|until| self.now() >= until) {
                Outcome::Waits("not tried yet; the Hub removes it in its housekeeping".to_owned())
            } else {
                self.work_on_remain(row, held, until).await
            };
            match outcome {
                Outcome::Removed => pass.removed += 1,
                Outcome::Waits(why) => {
                    pass.errors.push(format!(
                        "remains of space `{}`: {}: {why}",
                        row.space_name,
                        what(row)
                    ));
                    pass.waiting.push((row.clone(), why));
                }
            }
        }
        pass
    }

    /// Removes what one row names and deletes the row, under the space's
    /// gate; or notes the look, with why the row waits.
    async fn work_on_remain(&self, row: &Remain, held: bool, until: Option<Millis>) -> Outcome {
        let inner = &self.inner;
        // Two removals at once are kept apart by row (C131(9)).
        let key = row_key(row);
        if !locked(&inner.moves.remains_working).insert(key.clone()) {
            return self
                .waits(row, "another removal of it is under way".to_owned())
                .await;
        }
        let _working = Working {
            deployer: self,
            key,
        };
        // Every removal holds the space's gate; it is not waited for.
        let gate = if held {
            None
        } else {
            match self.gate(row.space_id).try_lock_owned() {
                Ok(gate) => Some(gate),
                Err(_) => {
                    return self
                        .waits(
                            row,
                            "a change, a move or a deletion of the space holds it".to_owned(),
                        )
                        .await;
                }
            }
        };
        // A backend that is not configured: nothing can be removed there.
        // The row is kept and named (C131(8)).
        if let Some(backend) = row.backend.as_deref()
            && let Err(e) = inner.backends.configured(Some(backend))
            && matches!(Kind::of(&e), Some(Kind::Missing(_)))
        {
            return self
                .waits(
                    row,
                    format!(
                        "the backend `{backend}` is not configured; the row stays until it is \
                         configured again"
                    ),
                )
                .await;
        }
        let space = match inner.store.space(row.space_id).await {
            Ok(space) => space,
            Err(e) => return self.waits(row, Error::from(e).message).await,
        };
        // The data of a space this release does not run is not touched: the
        // names of a newer release's move or version may be unknown here.
        if let Some(Err(elsewhere)) = space.as_ref().map(|space| self.runs_here(space)) {
            return self.waits(row, elsewhere.message).await;
        }
        let deleted = space.is_none();
        let removed = match space {
            None => self.remove_deleted(row, until).await.map(|()| true),
            Some(_) => self.remove_living(row).await,
        };
        let outcome = match removed {
            Ok(true) => match self.end_remain(row).await {
                Ok(_) => Outcome::Removed,
                Err(e) => self.waits(row, e.message).await,
            },
            Ok(false) => {
                self.waits(
                    row,
                    "the space still lives, and a version or a move of it names that backend"
                        .to_owned(),
                )
                .await
            }
            Err(e) => {
                tracing::warn!(space = %row.space_name, "{} could not be removed yet: {}; the Hub tries again", what(row), e.message);
                self.waits(row, e.message).await
            }
        };
        if let Some(gate) = gate {
            drop(gate);
            if deleted {
                self.forget_gate(row.space_id);
            }
        }
        outcome
    }

    /// A row that waits: the look is noted (C131(4)).
    async fn waits(&self, row: &Remain, why: String) -> Outcome {
        self.note_look(row, &why).await;
        Outcome::Waits(why)
    }

    /// Removes what a row of a deleted space names. `busy` is asked again
    /// as a deletion asks it (C122(3)), up to `until` when given.
    async fn remove_deleted(&self, row: &Remain, until: Option<Millis>) -> Result<()> {
        let inner = &self.inner;
        let space = row.space_id;
        match row.kind {
            RemainKind::Data => {
                let Some(backend) = row.backend.as_deref() else {
                    return Ok(());
                };
                let backends = &inner.backends;
                // What lies with the Hub's user is taken by the backend
                // first (C114); a kind that does not move has none.
                if backends.moves(backend).await? {
                    match self
                        .busy_again(until, || backends.take_space(backend, space))
                        .await
                    {
                        Ok(_) => {}
                        Err(e)
                            if matches!(
                                Kind::of(&e),
                                Some(Kind::NotFound(_) | Kind::Unsupported)
                            ) => {}
                        Err(e) => return Err(e),
                    }
                }
                self.busy_again(until, || backends.remove_space_on(Some(backend), space))
                    .await
            }
            RemainKind::Environment => {
                let Some(key) = row.key.as_deref() else {
                    return Ok(());
                };
                self.busy_again(until, || {
                    inner
                        .backends
                        .remove_environment_on(row.backend.as_deref(), key, None)
                })
                .await
            }
            RemainKind::Files => {
                let layout = inner.layout.clone();
                let logs: Vec<_> = row
                    .logs
                    .deployments
                    .iter()
                    .map(|id| inner.logs.path(*id))
                    // The note of a result the log did not take goes with
                    // its log (C135(4)).
                    .chain(
                        row.logs
                            .deployments
                            .iter()
                            .map(|id| inner.logs.note_path(*id)),
                    )
                    // And the note an earlier version left beside it.
                    .chain(
                        row.logs
                            .deployments
                            .iter()
                            .map(|id| inner.logs.old_note_path(*id)),
                    )
                    .chain(
                        row.logs
                            .runs
                            .iter()
                            .map(|id| openseat_exec::runs::run_log(&inner.layout, *id)),
                    )
                    .collect();
                let errors = tokio::task::spawn_blocking(move || {
                    let mut errors = Vec::new();
                    for log in &logs {
                        remove_log(log, &mut errors);
                    }
                    remove_files(&layout.held_dir(space), "the held archives", &mut errors);
                    remove_files(&layout.outputs(space), "the outputs", &mut errors);
                    if let Some(bundles) = layout
                        .bundle(space, openseat_types::id::BundleId::new())
                        .parent()
                    {
                        remove_files(bundles, "the bundles", &mut errors);
                    }
                    errors
                })
                .await
                .map_err(|e| crate::util::internal(e.to_string()))?;
                if errors.is_empty() {
                    Ok(())
                } else {
                    Err(crate::util::internal(errors.join("; ")))
                }
            }
        }
    }

    /// Removes the data a move left on a backend of a space that lives
    /// (C126(6)), under the space's gate, which the caller holds, and only
    /// while no version of the space, its record, and no move of it, in
    /// this process or in the store, names that backend. Nothing is taken:
    /// what lies with the Hub's user may be the space's own data. One call,
    /// without asking again on `busy`, so that the gate is not kept long.
    /// `false` when the row is left for a later pass.
    async fn remove_living(&self, row: &Remain) -> Result<bool> {
        let (RemainKind::Data, Some(backend)) = (row.kind, row.backend.as_deref()) else {
            return Ok(false);
        };
        if self.names_backend(row.space_id, backend).await? {
            return Ok(false);
        }
        self.inner
            .backends
            .remove_space_on(Some(backend), row.space_id)
            .await?;
        Ok(true)
    }

    /// Whether anything of the living space names `backend`: its record,
    /// a version, or a move of it in this process or in the store.
    async fn names_backend(&self, space: SpaceId, backend: &str) -> Result<bool> {
        let store = &self.inner.store;
        if store.space_backend(space).await?.as_deref() == Some(backend) {
            return Ok(true);
        }
        if store
            .list_versions(space)
            .await?
            .iter()
            .any(|v| v.backend.as_deref() == Some(backend))
        {
            return Ok(true);
        }
        if self.is_moving(space) {
            return Ok(true);
        }
        Ok(self
            .stored_move(space)
            .await?
            .is_some_and(|(_, (from, to))| from == backend || to == backend))
    }

    /// The row of the space's data on `backend`, as a move writes it.
    pub(crate) fn data_row(&self, space: SpaceId, name: &str, backend: &str) -> Remain {
        Remain::new(
            space,
            name,
            Some(backend),
            RemainKind::Data,
            None,
            self.now(),
        )
    }

    /// Removes the data a move left on `backend` of a space that lives on
    /// (C126(6)), whose row of remains is stored. The row goes once the
    /// data is gone, under the space's gate: `held` when the caller holds
    /// it, else it is taken if it is free, and otherwise the row is left to
    /// the housekeeping. A removal that fails leaves the row with the
    /// error. `error`, when given, is why the move did not remove it, and
    /// nothing is tried now.
    pub(crate) async fn remove_left(&self, row: &Remain, held: bool, error: Option<&Error>) {
        let backend = row.backend.as_deref().unwrap_or_default();
        let failed = match error {
            Some(error) => error.clone(),
            None => match self
                .inner
                .backends
                .remove_space_on(Some(backend), row.space_id)
                .await
            {
                Ok(()) => {
                    let gate = if held {
                        None
                    } else {
                        match self.gate(row.space_id).try_lock_owned() {
                            Ok(gate) => Some(gate),
                            // The housekeeping finds nothing to remove and
                            // deletes the row under the gate.
                            Err(_) => return,
                        }
                    };
                    if let Err(e) = self.end_remain(row).await {
                        tracing::warn!(space = %row.space_name, backend = %backend, "a row of remains could not be ended: {}; the housekeeping ends it", e.message);
                        self.note_look(row, &e.message).await;
                    }
                    drop(gate);
                    return;
                }
                Err(e) => e,
            },
        };
        tracing::warn!(space = %row.space_name, backend = %backend, "what the move left there could not be removed: {}; the housekeeping tries again", failed.message);
        self.note_look(row, &failed.message).await;
    }

    /// Each row of remains, for `admin status` (C126(4)): its space,
    /// backend and kind, since when (the row's own time), and its last
    /// look with why it waits. Rows of a backend that is not configured are
    /// named too (C131(8)).
    pub async fn remains_warnings(&self) -> Vec<String> {
        let rows = match self.inner.store.list_remains(NAMED_MOST + 1).await {
            Ok(rows) => rows,
            Err(e) => {
                return vec![format!(
                    "the rows of what deletions and moves still have to remove could not be \
                     read: {e}"
                )];
            }
        };
        let more = rows.len() > NAMED_MOST as usize;
        let mut lines: Vec<String> = rows
            .iter()
            .take(NAMED_MOST as usize)
            .map(|row| {
                let tried = match (row.tried_at, row.last_error.as_deref()) {
                    (Some(at), Some(error)) => format!(
                        "tried {} time(s), last at {}: {error}",
                        row.tries,
                        openseat_types::api::Timestamp::from_millis(at)
                    ),
                    _ => "not tried yet".to_owned(),
                };
                format!(
                    "remains of space `{}`: {}, since {}; {tried}. The Hub tries again in its \
                     housekeeping until it is gone",
                    row.space_name,
                    what(row),
                    openseat_types::api::Timestamp::from_millis(row.since)
                )
            })
            .collect();
        if more {
            lines.push(format!(
                "more than {NAMED_MOST} rows of remains wait; the first {NAMED_MOST} are named"
            ));
        }
        lines
    }
}
