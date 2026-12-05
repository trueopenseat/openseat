//! What deletions and moves still have to remove (stage 4, C126).
//!
//! A deletion writes, in the one store step that deletes the space's rows,
//! a row of remains for each thing of the space still to be removed: its
//! data on each backend that may hold some, each private environment, and
//! the Hub's own files of the space. A move that could not remove what it
//! left on a backend writes one for that backend. Each removal is tried by
//! itself and deletes its row once what it names is gone; one that fails
//! leaves its row with the error and the count of tries. The start of the
//! Hub and the housekeeping try the rows again, a bounded number per pass,
//! oldest try first, and `admin status` names every row.
//!
//! The data of a space that still lives is removed only under the space's
//! gate, and only while no version of the space and no move of it names
//! that backend: a row of remains never leads to the removal of data the
//! space uses. A move towards a backend deletes the row for it in the
//! store write that records the move's first phase.

use crate::util::remove_tree;
use crate::{Deployer, locked};
use openseat_exec::error::Error as Kind;
use openseat_store::model::{Remain, RemainKind};
use openseat_store::repo::{Store, StoreError};
use openseat_types::error::{Error, Result};
use openseat_types::id::SpaceId;
use serde_json::json;
use std::path::Path;

/// How many rows of remains one pass of the start or the housekeeping
/// works on at most. Each can take up to [`crate::moving::DELETION_WAIT`]
/// while its backend answers `busy`.
pub const PER_PASS: u32 = 20;

/// How many rows `admin status` names at most.
const NAMED_MOST: u32 = 200;

/// What one pass over rows of remains did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemainsPass {
    /// Rows whose thing is gone now, and the rows ended because their
    /// backend is no longer configured.
    pub removed: u64,
    /// One line per row that still waits, with why.
    pub errors: Vec<String>,
    /// What each row that still waits names, with why.
    pub waiting: Vec<(String, String)>,
}

/// How the work on one row ended.
enum Outcome {
    /// What it names is gone, and so is the row.
    Removed,
    /// Its backend is no longer configured: the row was ended, with an
    /// event.
    Dropped,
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
        RemainKind::Files => "its files on the Hub (held archives, outputs, bundles)".to_owned(),
    }
}

/// What the caller of a deletion is told when things of the space wait
/// (C122, C126(5)).
pub(crate) fn waiting_message(name: &str, waiting: &[(String, String)]) -> String {
    let things = waiting
        .iter()
        .map(|(what, why)| format!("{what}: {why}"))
        .collect::<Vec<_>>()
        .join("; ");
    format!(
        "space `{name}` was deleted, but {} thing(s) of it could not be removed yet: {things}. \
         The Hub tries again in its housekeeping until they are gone; `openseat admin status` \
         names them",
        waiting.len()
    )
}

/// Removes one leftover: a tree that is not there is gone already.
fn remove_files(path: &Path, what: &str, errors: &mut Vec<String>) {
    if let Err(e) = remove_tree(path) {
        errors.push(format!("{what}: {e}"));
    }
}

/// Lets the space go from the set of spaces being worked on when dropped.
struct Working<'a, S: Store + 'static> {
    deployer: &'a Deployer<S>,
    space: SpaceId,
}

impl<S: Store + 'static> Drop for Working<'_, S> {
    fn drop(&mut self) {
        locked(&self.deployer.inner.moves.remains_working).remove(&self.space);
    }
}

impl<S: Store + 'static> Deployer<S> {
    /// The release of the space's container-side id on `backend` (C125(1),
    /// C126(7)): called exactly where a row of remains for the space's
    /// data on that backend is deleted because the data is gone, and
    /// nowhere else. It does nothing yet: the store's release of the id
    /// comes with C125(1).
    pub(crate) fn release_space_id(&self, space: SpaceId, backend: &str) {
        let _ = (space, backend);
    }

    /// One pass of the start or the housekeeping over the rows of remains:
    /// at most [`PER_PASS`] rows, oldest try first.
    pub async fn remains_pass(&self) -> Result<RemainsPass> {
        let rows = self.inner.store.list_remains(PER_PASS).await?;
        Ok(self.work_on_remains(&rows).await)
    }

    /// Works on each of `rows`, each by itself: one that fails does not
    /// stop the others (C126(3)).
    pub(crate) async fn work_on_remains(&self, rows: &[Remain]) -> RemainsPass {
        let mut pass = RemainsPass::default();
        for row in rows {
            match self.work_on_remain(row).await {
                Outcome::Removed | Outcome::Dropped => pass.removed += 1,
                Outcome::Waits(why) => {
                    pass.errors.push(format!(
                        "remains of space `{}`: {}: {why}",
                        row.space_name,
                        what(row)
                    ));
                    pass.waiting.push((what(row), why));
                }
            }
        }
        pass
    }

    /// Removes what one row names and deletes the row, or notes the try.
    async fn work_on_remain(&self, row: &Remain) -> Outcome {
        let inner = &self.inner;
        // One worker per space at a time: a second one leaves it.
        if !locked(&inner.moves.remains_working).insert(row.space_id) {
            return Outcome::Waits("another removal of the space is under way".to_owned());
        }
        let _working = Working {
            deployer: self,
            space: row.space_id,
        };
        // A backend that is no longer configured: nothing can be removed
        // there, and the row ends, with an event that says so (C126(4)).
        if let Some(backend) = row.backend.as_deref()
            && let Err(e) = inner.backends.configured(Some(backend))
            && matches!(Kind::of(&e), Some(Kind::Missing(_)))
        {
            return self.drop_remain(row, backend).await;
        }
        let space = match inner.store.space(row.space_id).await {
            Ok(space) => space,
            Err(e) => return Outcome::Waits(Error::from(e).message),
        };
        let removed = match space {
            None => self.remove_deleted(row).await,
            Some(_) => match self.remove_living(row).await {
                Ok(true) => Ok(()),
                // Something names the backend, or the space's gate is held:
                // left for a later pass, and not counted as a try.
                Ok(false) => {
                    return Outcome::Waits(
                        "the space still lives, and its gate is held or a version or a move of \
                         it names that backend"
                            .to_owned(),
                    );
                }
                Err(e) => Err(e),
            },
        };
        match removed {
            Ok(()) => {
                match inner.store.delete_remain(row).await {
                    Ok(_) => {}
                    Err(e) => return Outcome::Waits(Error::from(e).message),
                }
                if row.kind == RemainKind::Data
                    && let Some(backend) = row.backend.as_deref()
                {
                    self.release_space_id(row.space_id, backend);
                }
                Outcome::Removed
            }
            Err(e) => {
                tracing::warn!(space = %row.space_name, "{} could not be removed yet: {}; the Hub tries again", what(row), e.message);
                match inner
                    .store
                    .note_remain_try(row, self.now(), &e.message)
                    .await
                {
                    Ok(()) | Err(StoreError::NotFound) => {}
                    Err(stored) => {
                        tracing::warn!(space = %row.space_name, "a try of a row of remains could not be noted: {stored}");
                    }
                }
                Outcome::Waits(e.message)
            }
        }
    }

    /// Ends a row whose backend is no longer configured (C126(4)).
    async fn drop_remain(&self, row: &Remain, backend: &str) -> Outcome {
        if let Err(e) = self.inner.store.delete_remain(row).await {
            return Outcome::Waits(Error::from(e).message);
        }
        tracing::warn!(space = %row.space_name, backend = %backend, "{} is not removed: the backend is no longer configured, and data of the space may remain there", what(row));
        self.event(
            "space.remains_dropped",
            row.space_id,
            None,
            None,
            json!({
                "name": row.space_name,
                "backend": backend,
                "kind": row.kind.as_str(),
                "key": row.key,
                "message": format!(
                    "the backend `{backend}` is no longer configured: {} of the deleted or \
                     moved space `{}` may remain there",
                    what(row),
                    row.space_name
                ),
            }),
        );
        Outcome::Dropped
    }

    /// Removes what a row of a deleted space names. `busy` is asked again
    /// as a deletion asks it (C122(3)).
    async fn remove_deleted(&self, row: &Remain) -> Result<()> {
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
                        .busy_again(|| backends.take_space(backend, space))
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
                self.busy_again(|| backends.remove_space_on(Some(backend), space))
                    .await
            }
            RemainKind::Environment => {
                let Some(key) = row.key.as_deref() else {
                    return Ok(());
                };
                self.busy_again(|| {
                    inner
                        .backends
                        .remove_environment_on(row.backend.as_deref(), key)
                })
                .await
            }
            RemainKind::Files => {
                let layout = inner.layout.clone();
                let errors = tokio::task::spawn_blocking(move || {
                    let mut errors = Vec::new();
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
    /// (C126(6)): only under the space's gate, which is not waited for,
    /// and only while no version of the space, its record, and no move of
    /// it, in this process or in the store, names that backend. Nothing is
    /// taken: what lies with the Hub's user may be the space's own data.
    /// `false` when the row is left for a later pass.
    async fn remove_living(&self, row: &Remain) -> Result<bool> {
        let inner = &self.inner;
        let space = row.space_id;
        let (RemainKind::Data, Some(backend)) = (row.kind, row.backend.as_deref()) else {
            return Ok(false);
        };
        let Ok(gate) = self.gate(space).try_lock_owned() else {
            return Ok(false);
        };
        // Read again under the gate: a deletion that came first holds it.
        if inner.store.space(space).await?.is_none() {
            drop(gate);
            return self.remove_deleted(row).await.map(|()| true);
        }
        if self.names_backend(space, backend).await? {
            return Ok(false);
        }
        self.busy_again(|| inner.backends.remove_space_on(Some(backend), space))
            .await?;
        drop(gate);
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

    /// The data a move left on `backend` of a space that lives on (C126(6)):
    /// a row of remains names it before it is removed, and goes once it is
    /// gone. A removal that fails leaves the row, with the error, for the
    /// housekeeping; `error`, when given, is why the move did not remove
    /// it, and nothing is tried now.
    pub(crate) async fn remains_of_move(
        &self,
        space: SpaceId,
        name: &str,
        backend: &str,
        error: Option<&Error>,
    ) {
        let inner = &self.inner;
        let row = Remain::new(
            space,
            name,
            Some(backend),
            RemainKind::Data,
            None,
            self.now(),
        );
        let stored = match inner.store.insert_remain(&row).await {
            Ok(_) => true,
            Err(e) => {
                tracing::warn!(space = %name, backend = %backend, "a row of remains for what a move left could not be written: {e}");
                false
            }
        };
        let failed = match error {
            Some(error) => error.clone(),
            None => match inner.backends.remove_space_on(Some(backend), space).await {
                Ok(()) => {
                    if stored && let Err(e) = inner.store.delete_remain(&row).await {
                        tracing::warn!(space = %name, backend = %backend, "a row of remains could not be deleted: {e}; the housekeeping deletes it");
                        return;
                    }
                    self.release_space_id(space, backend);
                    return;
                }
                Err(e) => e,
            },
        };
        tracing::warn!(space = %name, backend = %backend, "what the move left there could not be removed: {}; the housekeeping tries again", failed.message);
        if stored
            && let Err(e) = inner
                .store
                .note_remain_try(&row, self.now(), &failed.message)
                .await
        {
            tracing::warn!(space = %name, "a try of a row of remains could not be noted: {e}");
        }
    }

    /// Each row of remains, for `admin status` (C126(4)): its space,
    /// backend and kind, since when (the row's own time), and its last
    /// error.
    pub async fn remains_warnings(&self) -> Vec<String> {
        let rows = match self.inner.store.list_remains(NAMED_MOST).await {
            Ok(rows) => rows,
            Err(e) => {
                return vec![format!(
                    "the rows of what deletions and moves still have to remove could not be \
                     read: {e}"
                )];
            }
        };
        let mut lines: Vec<String> = rows
            .iter()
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
        if rows.len() >= NAMED_MOST as usize {
            lines.push(format!(
                "more than {NAMED_MOST} rows of remains wait; the first {NAMED_MOST} are named"
            ));
        }
        lines
    }
}
