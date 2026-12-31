//! `runs` and `outputs`, and the two columns that point at them.

use super::spaces::{LOCK_SPACE, SPACE, space_from};
use super::tx::{End, Tx, TxResult};
use super::{PgStore, corrupt, get, parsed, parsed_opt, repeated_insert, sql, unmatched, word};
use crate::model::{
    Activated, Admitted, Millis, NodeId, Output, Run, RunGate, Space, StrayUnit, TakeGate, Taken,
};
use crate::repo::{RunRepo, StoreError, StoreResult};
use openseat_types::api::runs::{RunState, RunTrigger};
use openseat_types::error::ErrorCode;
use openseat_types::id::{DeploymentId, OutputId, RunId, SpaceId};
use openseat_types::params::ParamDecls;
use sqlx::postgres::PgRow;

/// The runs a pruning deletes, locked before anything refers to them
/// (kind P): a retry inserted meanwhile waits, and then refers to a run
/// that is gone, instead of making the delete fail.
pub(crate) const LOCK_RUNS_TO_DELETE: &str =
    "SELECT id FROM runs WHERE id = ANY($1) ORDER BY id FOR UPDATE";
/// The runs of a space that `prune_runs` may delete.
const PRUNABLE: &str = "SELECT id FROM runs
    WHERE space_id = $1 AND state NOT IN ('queued', 'running')
       AND id NOT IN (SELECT id FROM runs WHERE space_id = $1 ORDER BY id DESC LIMIT $2)
       AND id NOT IN (SELECT run_id FROM outputs WHERE space_id = $1)
       AND NOT (trigger = 'migrate' AND state = 'succeeded' AND version_id IN
           (SELECT id FROM versions WHERE space_id = $1 AND definition_version = ''))
    ORDER BY id";
/// The output deleted (kind P).
pub(crate) const LOCK_OUTPUT_TO_DELETE: &str = "SELECT 1 FROM outputs WHERE id = $1 FOR UPDATE";

const RUN: &str = "SELECT * FROM runs WHERE id = $1";
const OUTPUT: &str = "SELECT * FROM outputs WHERE id = $1";
const SPACE_OF_OUTPUT: &str = "SELECT space_id FROM outputs WHERE id = $1";

const INSERT_RUN: &str = "INSERT INTO runs (id, created_at, updated_at, revision, space_id,
        version_id, version_number, trigger, retry_of, attempt, requested_by, state, not_before,
        exit_code, reason, message, started_at, finished_at, instance_id, time_limit, node_id,
        scheduled_for, params, params_given, variant, hook_id)
     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18,
        $19, $20, $21, $22, $23, $24, $25, $26)
     ON CONFLICT (id) DO NOTHING";

pub(crate) const UPDATE_RUN: &str =
    "UPDATE runs SET updated_at = $1, revision = revision + 1, state = $2,
        not_before = $3, exit_code = $4, reason = $5, message = $6, started_at = $7,
        finished_at = $8, instance_id = $9, time_limit = $10
     WHERE id = $11 AND revision = $12 AND state = $13
     RETURNING *";

/// The end of a run written as its holder (C83): [`UPDATE_RUN`] on the
/// condition that the row names the writer too.
pub(crate) const UPDATE_RUN_AS: &str =
    "UPDATE runs SET updated_at = $1, revision = revision + 1, state = $2,
        not_before = $3, exit_code = $4, reason = $5, message = $6, started_at = $7,
        finished_at = $8, instance_id = $9, time_limit = $10
     WHERE id = $11 AND revision = $12 AND state = $13 AND node_id = $14
     RETURNING *";

/// The take of a waiting run: the row decides whether it still waits.
/// The state of the member `$1`, when it has a row.
const MEMBER_STATE: &str = "SELECT state FROM nodes WHERE id = $1";

const TAKE_RUN: &str = "UPDATE runs SET updated_at = $1, revision = revision + 1,
        state = 'running', started_at = $2, instance_id = $3, time_limit = $4, node_id = $5,
        has_deadline = $6
     WHERE id = $7 AND revision = $8 AND state = 'queued'
     RETURNING *";

/// The move of a run to another member: the row decides (kind R). A
/// run is not moved from a member that is not ended (C129(2)): an ended
/// member is never a member again, so the look at its row needs no
/// lock.
const MOVE_RUN: &str = "UPDATE runs SET node_id = $3, updated_at = GREATEST(updated_at,
            (extract(epoch FROM clock_timestamp()) * 1000)::bigint),
        revision = revision + 1
     WHERE id = $1 AND node_id = $2 AND state = 'running'
        AND NOT EXISTS (SELECT 1 FROM nodes
            WHERE nodes.id = $2 AND nodes.ended_at IS NULL)";

/// The open row of the pod of the run `$1` that names the member `$2` is
/// the member `$3`'s, under its node's name and with the epoch it had: in
/// the transaction that moves the run (C32, C75 (5)).
const MOVE_RUN_POD: &str = "UPDATE remote_instances SET member_id = $3,
        owner_name = COALESCE((SELECT name FROM nodes WHERE id = $3), owner_name)
     WHERE id = (SELECT instance_id FROM runs WHERE id = $1)
        AND member_id = $2 AND state <> 'closed'";

/// The member that holds a space alone, if one does (C102).
const HOLDER: &str = "SELECT holder FROM space_placement WHERE space_id = $1";

/// The unfinished runs of a space, oldest first: what the gate of a
/// request decides over, under the placement row's lock.
const UNFINISHED_OF_SPACE: &str = "SELECT id, state, variant FROM runs
     WHERE space_id = $1 AND state IN ('queued', 'running') ORDER BY id";

/// The variants of the running runs of a space: what the gate of a take
/// decides over, under the placement row's lock.
const GOING_OF_SPACE: &str = "SELECT variant FROM runs
     WHERE space_id = $1 AND state = 'running' ORDER BY id";

/// The deployment whose migration the run `$1` is, locked for sharing
/// while it is `migrating`: its end waits for the take.
const LOCK_MIGRATING: &str = "SELECT id FROM deployments
     WHERE run_id = $1 AND state = 'migrating' FOR SHARE";

/// Whether another migration of the space `$2` is under way beside the run
/// `$1`: one that runs, one that waits for longer, or a unit of one that may
/// still run at `$3`. One statement, so that a unit that is recorded before
/// its run is ended is seen as the one or as the other.
const MIGRATION_BESIDE: &str = "SELECT
        EXISTS (SELECT 1 FROM runs
                WHERE space_id = $2 AND trigger = 'migrate' AND id <> $1
                  AND (state = 'running' OR (state = 'queued' AND id < $1)))
     OR EXISTS (SELECT 1 FROM stray_units s
                WHERE s.space_id = $2 AND s.until > $3
                  AND NOT EXISTS (SELECT 1 FROM runs r
                                  WHERE r.id = s.run_id AND r.trigger <> 'migrate')) AS beside";

/// The run of an output, locked for sharing while it names the member
/// `$2` and is `running`: the row that owns the decision of a write "as"
/// the run's holder (kind O). Its move or its end waits for the writer.
pub(crate) const LOCK_HELD_RUN: &str = "SELECT id FROM runs
     WHERE id = $1 AND node_id = $2 AND state = 'running' FOR SHARE";

/// The answer of the gate of a request for `run`, read under the
/// placement row's lock. The run itself does not count: a transaction
/// run again after a lost answer may find it stored.
pub(super) async fn admitted(tx: &mut Tx<'_>, run: &Run, gate: RunGate) -> TxResult<Admitted> {
    let unfinished = tx
        .all(
            sql(UNFINISHED_OF_SPACE).bind(run.space_id.to_string()),
            |row| {
                Ok((
                    parsed::<RunId>(row, "id")?,
                    word(row, "state", RunState::parse)?,
                    get::<String, _>(row, "variant")?,
                ))
            },
        )
        .await?
        .into_iter()
        .filter(|(id, _, _)| *id != run.id)
        .collect::<Vec<_>>();
    Ok(gate.admits(&unfinished, &run.variant))
}

pub(super) fn run_from(row: &PgRow) -> StoreResult<Run> {
    let exit_code: Option<i64> = get(row, "exit_code")?;
    Ok(Run {
        id: parsed(row, "id")?,
        created_at: get(row, "created_at")?,
        updated_at: get(row, "updated_at")?,
        revision: get(row, "revision")?,
        space_id: parsed(row, "space_id")?,
        version_id: parsed(row, "version_id")?,
        version_number: get(row, "version_number")?,
        trigger: word(row, "trigger", RunTrigger::parse)?,
        retry_of: parsed_opt(row, "retry_of")?,
        attempt: get(row, "attempt")?,
        requested_by: parsed_opt(row, "requested_by")?,
        state: word(row, "state", RunState::parse)?,
        not_before: get(row, "not_before")?,
        exit_code: exit_code
            .map(|code| i32::try_from(code).map_err(|_| corrupt("exit_code")))
            .transpose()?,
        reason: parsed_opt(row, "reason")?,
        message: get(row, "message")?,
        started_at: get(row, "started_at")?,
        finished_at: get(row, "finished_at")?,
        instance_id: parsed_opt(row, "instance_id")?,
        time_limit: get(row, "time_limit")?,
        node_id: get(row, "node_id")?,
        scheduled_for: get(row, "scheduled_for")?,
        params: values(row)?,
        params_given: get(row, "params_given")?,
        variant: get(row, "variant")?,
        has_deadline: get(row, "has_deadline")?,
        hook_id: parsed_opt(row, "hook_id")?,
    })
}

/// Reads `runs.params`. A row that does not hold an object is corrupt; the
/// error does not repeat what it holds, which may be a value.
fn values(row: &PgRow) -> StoreResult<Option<serde_json::Map<String, serde_json::Value>>> {
    let text: Option<String> = get(row, "params")?;
    match text.map(|t| serde_json::from_str::<serde_json::Value>(&t)) {
        None => Ok(None),
        Some(Ok(serde_json::Value::Object(map))) => Ok(Some(map)),
        Some(_) => Err(corrupt("params")),
    }
}

pub(super) fn output_from(row: &PgRow) -> StoreResult<Output> {
    Ok(Output {
        id: parsed(row, "id")?,
        created_at: get(row, "created_at")?,
        space_id: parsed(row, "space_id")?,
        run_id: parsed(row, "run_id")?,
        version_id: parsed(row, "version_id")?,
        version_number: get(row, "version_number")?,
        size: get(row, "size")?,
        file_count: get(row, "file_count")?,
        index_file: get(row, "index_file")?,
        superseded_at: get(row, "superseded_at")?,
        variant: get(row, "variant")?,
    })
}

fn text_from(row: &PgRow) -> StoreResult<String> {
    get(row, 0)
}

fn optional_text_from(row: &PgRow) -> StoreResult<Option<String>> {
    get(row, 0)
}

/// The insert of a run, safe to repeat: a run already stored is left as
/// it is.
pub(super) fn insert_query(run: &Run) -> super::Query<'static> {
    sql(INSERT_RUN)
        .bind(run.id.to_string())
        .bind(run.created_at)
        .bind(run.updated_at)
        .bind(run.revision)
        .bind(run.space_id.to_string())
        .bind(run.version_id.to_string())
        .bind(run.version_number)
        .bind(run.trigger.as_str())
        .bind(run.retry_of.map(|r| r.to_string()))
        .bind(run.attempt)
        .bind(run.requested_by.map(|u| u.to_string()))
        .bind(run.state.as_str())
        .bind(run.not_before)
        // The column is `bigint`; the code is bound at that width.
        .bind(run.exit_code.map(i64::from))
        .bind(run.reason.map(|c| c.as_str()))
        .bind(run.message.clone())
        .bind(run.started_at)
        .bind(run.finished_at)
        .bind(run.instance_id.as_ref().map(|i| i.to_string()))
        .bind(run.time_limit)
        .bind(run.node_id.clone())
        .bind(run.scheduled_for)
        .bind(
            run.params
                .as_ref()
                .map(|values| serde_json::to_string(values).expect("values serialise to JSON")),
        )
        .bind(run.params_given)
        .bind(run.variant.clone())
        .bind(run.hook_id.map(|h| h.to_string()))
}

/// The compare-and-set write of a run, its revision and its state, which
/// answers the row written.
pub(super) fn update_query(run: &Run, expected: RunState) -> super::Query<'static> {
    sql(UPDATE_RUN)
        .bind(run.updated_at)
        .bind(run.state.as_str())
        .bind(run.not_before)
        .bind(run.exit_code.map(i64::from))
        .bind(run.reason.map(|c| c.as_str()))
        .bind(run.message.clone())
        .bind(run.started_at)
        .bind(run.finished_at)
        .bind(run.instance_id.as_ref().map(|i| i.to_string()))
        .bind(run.time_limit)
        .bind(run.id.to_string())
        .bind(run.revision)
        .bind(expected.as_str())
}

/// As [`update_query`], on the condition that the row names `holder`.
pub(super) fn update_as_query(
    run: &Run,
    expected: RunState,
    holder: &NodeId,
) -> super::Query<'static> {
    sql(UPDATE_RUN_AS)
        .bind(run.updated_at)
        .bind(run.state.as_str())
        .bind(run.not_before)
        .bind(run.exit_code.map(i64::from))
        .bind(run.reason.map(|c| c.as_str()))
        .bind(run.message.clone())
        .bind(run.started_at)
        .bind(run.finished_at)
        .bind(run.instance_id.as_ref().map(|i| i.to_string()))
        .bind(run.time_limit)
        .bind(run.id.to_string())
        .bind(run.revision)
        .bind(expected.as_str())
        .bind(holder.as_str().to_owned())
}

impl PgStore {
    /// Stores the record of an output. With `holder`, only while the
    /// output's run names that member and is `running` (C124(4)); the
    /// answer says whether the record is stored.
    async fn record_output(
        &self,
        method: &'static str,
        output: &Output,
        holder: Option<&NodeId>,
    ) -> StoreResult<bool> {
        with_retry!(self, method, |tx| {
            if let Some(holder) = holder
                && tx
                    .optional(
                        sql(LOCK_HELD_RUN)
                            .bind(output.run_id.to_string())
                            .bind(holder.as_str().to_owned()),
                        text_from,
                    )
                    .await?
                    .is_none()
            {
                return Ok(End::Rollback(Ok(false)));
            }
            let changed = tx
                .execute(
                    sql(
                        "INSERT INTO outputs (id, created_at, space_id, run_id, version_id,
                            version_number, size, file_count, index_file, superseded_at, variant)
                         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
                         ON CONFLICT (id) DO NOTHING",
                    )
                    .bind(output.id.to_string())
                    .bind(output.created_at)
                    .bind(output.space_id.to_string())
                    .bind(output.run_id.to_string())
                    .bind(output.version_id.to_string())
                    .bind(output.version_number)
                    .bind(output.size)
                    .bind(output.file_count)
                    .bind(&output.index_file)
                    .bind(output.superseded_at)
                    .bind(&output.variant),
                )
                .await?;
            if changed == 0 {
                // A repeat is the same output, whatever became of it since.
                let stored = tx
                    .optional(sql(OUTPUT).bind(output.id.to_string()), output_from)
                    .await?
                    .map(|stored| Output {
                        superseded_at: output.superseded_at,
                        ..stored
                    });
                return Ok(End::Rollback(
                    repeated_insert(stored, output).map(|()| true),
                ));
            }
            Ok(End::Commit(Ok(true)))
        })?
    }
}

impl PgStore {
    /// Makes an output current, as `publish_output` says. With `holder`,
    /// only while the output's run names that member and is `running`
    /// (C83): the run's row is locked for sharing after the space's
    /// guard, so its move or its end waits for this transaction.
    async fn publish(
        &self,
        method: &'static str,
        output: OutputId,
        holder: Option<&NodeId>,
        now: Millis,
    ) -> StoreResult<bool> {
        let id = output.to_string();
        // An output never moves to another space, so its space is read
        // before the transaction, to name the guard.
        let Some(space) = self
            .fetch_opt(sql(SPACE_OF_OUTPUT).bind(&id), text_from)
            .await?
        else {
            return Err(StoreError::NotFound);
        };
        with_retry!(self, method, |tx| {
            tx.guard_known(sql(LOCK_SPACE).bind(&space)).await?;
            let Some(stored) = tx.optional(sql(OUTPUT).bind(&id), output_from).await? else {
                return Err(StoreError::NotFound.into());
            };
            if let Some(holder) = holder
                && tx
                    .optional(
                        sql(LOCK_HELD_RUN)
                            .bind(stored.run_id.to_string())
                            .bind(holder.as_str().to_owned()),
                        text_from,
                    )
                    .await?
                    .is_none()
            {
                return Ok(End::Rollback(false));
            }
            if !stored.variant.is_empty() {
                return Ok(match publish_variant_output(tx, &stored, now).await? {
                    true => End::Commit(true),
                    false => End::Rollback(false),
                });
            }
            let previous = tx
                .optional(
                    sql("SELECT current_output_id FROM spaces WHERE id = $1").bind(&space),
                    optional_text_from,
                )
                .await?
                .flatten();
            if previous.as_deref() == Some(id.as_str()) {
                return Ok(End::Rollback(true));
            }
            // The version is still the active one, what is current, if
            // anything, is of an earlier run, and the output's run was not
            // cancelled.
            let changed = tx
                .execute(
                    sql("UPDATE spaces SET current_output_id = $1
                         WHERE id = $2 AND active_version_id = $3
                            AND (current_output_id IS NULL
                                OR (SELECT run_id FROM outputs
                                    WHERE id = spaces.current_output_id) < $4)
                            AND NOT EXISTS (SELECT 1 FROM runs WHERE id = $4 AND reason = $5)")
                    .bind(&id)
                    .bind(&space)
                    .bind(stored.version_id.to_string())
                    .bind(stored.run_id.to_string())
                    .bind(ErrorCode::RunCancelled.as_str()),
                )
                .await?;
            if changed == 0 {
                return Ok(End::Rollback(false));
            }
            switch_marks(tx, previous.as_deref(), Some(&id), now).await?;
            Ok(End::Commit(true))
        })
    }
}

/// Records a unit that may still run, and forgets those whose time is over.
pub(super) async fn put_stray(tx: &mut Tx<'_>, unit: &StrayUnit, now: Millis) -> TxResult<()> {
    tx.execute(sql("DELETE FROM stray_units WHERE until <= $1").bind(now))
        .await?;
    tx.execute(
        sql(
            "INSERT INTO stray_units (run_id, space_id, instance_id, until)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (run_id) DO UPDATE SET
                space_id = EXCLUDED.space_id,
                instance_id = EXCLUDED.instance_id,
                until = EXCLUDED.until",
        )
        .bind(unit.run_id.to_string())
        .bind(unit.space_id.to_string())
        .bind(unit.instance_id.to_string())
        .bind(unit.until),
    )
    .await?;
    Ok(())
}

impl RunRepo for PgStore {
    async fn insert_run(&self, run: &Run) -> StoreResult<()> {
        with_retry!(self, "insert_run", |tx| {
            if tx.execute(insert_query(run)).await? == 0 {
                let stored = tx
                    .optional(sql(RUN).bind(run.id.to_string()), run_from)
                    .await?;
                return Ok(End::Rollback(repeated_insert(stored, run)));
            }
            Ok(End::Commit(Ok(())))
        })?
    }

    async fn run(&self, id: RunId) -> StoreResult<Option<Run>> {
        self.fetch_opt(sql(RUN).bind(id.to_string()), run_from)
            .await
    }

    async fn list_runs(
        &self,
        space: SpaceId,
        before: Option<RunId>,
        limit: u32,
    ) -> StoreResult<Vec<Run>> {
        // Ids are UUIDv7 in their canonical text, so their order as text
        // (collation "C") is their order in time.
        self.fetch_list(
            sql("SELECT * FROM runs
                 WHERE space_id = $1 AND ($2::text IS NULL OR id < $2)
                 ORDER BY id DESC LIMIT $3")
            .bind(space.to_string())
            .bind(before.map(|b| b.to_string()))
            .bind(i64::from(limit)),
            run_from,
        )
        .await
    }

    async fn list_unfinished_runs(&self) -> StoreResult<Vec<Run>> {
        // The states for which `RunState::is_terminal` does not hold.
        self.fetch_list(
            sql("SELECT * FROM runs WHERE state IN ('queued', 'running') ORDER BY id"),
            run_from,
        )
        .await
    }

    async fn list_unfinished_runs_of(&self, space: SpaceId) -> StoreResult<Vec<Run>> {
        self.fetch_list(
            sql(
                "SELECT * FROM runs WHERE space_id = $1 AND state IN ('queued', 'running') \
                 ORDER BY id",
            )
            .bind(space.to_string()),
            run_from,
        )
        .await
    }

    async fn update_run(&self, run: &Run, expected: RunState) -> StoreResult<Run> {
        with_retry!(self, "update_run", |tx| {
            match tx.optional(update_query(run, expected), run_from).await? {
                Some(written) => Ok(End::Commit(written)),
                None => {
                    let stored = tx
                        .optional(sql(RUN).bind(run.id.to_string()), run_from)
                        .await?;
                    Err(unmatched(stored).into())
                }
            }
        })
    }

    async fn prune_runs(&self, space: SpaceId, keep: u32, now: Millis) -> StoreResult<Vec<RunId>> {
        let space = space.to_string();
        with_retry!(self, "prune_runs", |tx| {
            // The count kept is a decision over the space's runs.
            if !tx.guard_if_known(sql(LOCK_SPACE).bind(&space)).await? {
                return Ok(End::Rollback(Vec::new()));
            }
            let listed = tx
                .all(sql(PRUNABLE).bind(&space).bind(i64::from(keep)), text_from)
                .await?;
            if listed.is_empty() {
                return Ok(End::Commit(Vec::new()));
            }
            let mut ids = listed;
            // The runs locked, then listed again: an output may have come
            // for one of them between the list and the lock. A locked run
            // can get nothing new that refers to it.
            if let Some(locked) = tx.lock_ids(sql(LOCK_RUNS_TO_DELETE).bind(&ids)).await? {
                ids = tx
                    .all(sql(PRUNABLE).bind(&space).bind(i64::from(keep)), text_from)
                    .await?;
                ids.retain(|id| locked.contains(id));
            }
            let mut pruned = Vec::with_capacity(ids.len());
            for id in &ids {
                // What refers to the run forgets it; the run's record goes.
                tx.execute(
                    sql("UPDATE deployments SET run_id = NULL, updated_at = $1,
                            revision = revision + 1
                         WHERE run_id = $2")
                    .bind(now)
                    .bind(id),
                )
                .await?;
                tx.execute(sql("UPDATE runs SET retry_of = NULL WHERE retry_of = $1").bind(id))
                    .await?;
                tx.execute(sql("DELETE FROM runs WHERE id = $1").bind(id))
                    .await?;
                pruned.push(id.parse().map_err(|_| corrupt("id"))?);
            }
            Ok(End::Commit(pruned))
        })
    }

    async fn set_deployment_run(&self, deployment: DeploymentId, run: RunId) -> StoreResult<()> {
        with_retry!(self, "set_deployment_run", |tx| {
            let changed = tx
                .execute(
                    sql("UPDATE deployments SET run_id = $1 WHERE id = $2")
                        .bind(run.to_string())
                        .bind(deployment.to_string()),
                )
                .await?;
            if changed == 0 {
                return Err(StoreError::NotFound.into());
            }
            Ok(End::Commit(()))
        })
    }

    async fn request_run(&self, run: &Run, gate: RunGate) -> StoreResult<Admitted> {
        let space = run.space_id.to_string();
        with_retry!(self, "request_run", |tx| {
            tx.guard_placement(&space).await?;
            match admitted(tx, run, gate).await? {
                Admitted::Yes => {}
                refused => return Ok(End::Rollback(Ok(refused))),
            }
            if tx.execute(insert_query(run)).await? == 0 {
                let stored = tx
                    .optional(sql(RUN).bind(run.id.to_string()), run_from)
                    .await?;
                return Ok(End::Rollback(
                    repeated_insert(stored, run).map(|()| Admitted::Yes),
                ));
            }
            Ok(End::Commit(Ok(Admitted::Yes)))
        })?
    }

    async fn take_run(
        &self,
        run: &Run,
        node: &NodeId,
        gate: TakeGate,
        deadline: bool,
    ) -> StoreResult<Taken> {
        let space = run.space_id.to_string();
        with_retry!(self, "take_run", |tx| {
            tx.guard_placement(&space).await?;
            // Only an `active` member takes a run: a member that drains,
            // or has not joined, is refused in the transaction, not by
            // what it knows of itself (piece 5.2e1). The state is read
            // under the member's lock, shared, to the commit: a drain
            // cannot commit between the read and the commit.
            tx.lock_member_shared(node.as_str()).await?;
            if let Some(state) = tx
                .optional(sql(MEMBER_STATE).bind(node.as_str()), |row| {
                    get::<String, _>(row, "state")
                })
                .await?
                && state != "active"
            {
                return Ok(End::Rollback(Taken::NoRoom));
            }
            let holder = if gate.one {
                super::placement::hold_in(tx, &space, node.as_str()).await?
            } else {
                tx.optional(sql(HOLDER).bind(&space), optional_text_from)
                    .await?
                    .flatten()
            };
            if let Some(holder) = &holder
                && holder.as_str() != node.as_str()
            {
                return Ok(End::Rollback(Taken::HeldBy(NodeId(holder.clone()))));
            }
            // A member that may hold no place (a draining one) takes no
            // run of a one-node space that has no holder (C158(3)): the
            // run waits for one that may.
            if gate.one && holder.is_none() {
                return Ok(End::Rollback(Taken::NoRoom));
            }
            // A take whose answer was lost was made (C41, C129(3)): the
            // row is `running` under this member with the instance this
            // take gave it. Read before the room is counted, so that the
            // run does not count against itself.
            if let Some(stored) = tx
                .optional(sql(RUN).bind(run.id.to_string()), run_from)
                .await?
                && Taken::was_made(&stored, run, node)
            {
                return Ok(End::Rollback(Taken::Yes(stored)));
            }
            let going = tx.all(sql(GOING_OF_SPACE).bind(&space), text_from).await?;
            if !gate.admits(&going, &run.variant) {
                return Ok(End::Rollback(Taken::NoRoom));
            }
            // A migration belongs to a deployment that is `migrating`, and
            // no other of the space may be under way (EL5). The end of the
            // deployment waits for this take, or is seen by it.
            if run.trigger == RunTrigger::Migrate {
                let id = run.id.to_string();
                let open = tx
                    .optional(sql(LOCK_MIGRATING).bind(id.clone()), |row| {
                        get::<String, _>(row, "id")
                    })
                    .await?
                    .is_some();
                let beside = tx
                    .optional(
                        sql(MIGRATION_BESIDE)
                            .bind(id)
                            .bind(&space)
                            .bind(run.updated_at),
                        |row| get::<bool, _>(row, "beside"),
                    )
                    .await?
                    .unwrap_or(true);
                if !open || beside {
                    return Ok(End::Rollback(Taken::NoRoom));
                }
            }
            let taken = tx
                .optional(
                    sql(TAKE_RUN)
                        .bind(run.updated_at)
                        .bind(run.started_at)
                        .bind(run.instance_id.as_ref().map(|i| i.to_string()))
                        .bind(run.time_limit)
                        .bind(node.as_str().to_owned())
                        .bind(deadline)
                        .bind(run.id.to_string())
                        .bind(run.revision),
                    run_from,
                )
                .await?;
            Ok(match taken {
                Some(stored) => End::Commit(Taken::Yes(stored)),
                None => End::Rollback(Taken::NotQueued),
            })
        })
    }

    async fn update_run_as(
        &self,
        run: &Run,
        expected: RunState,
        node: &NodeId,
    ) -> StoreResult<Run> {
        with_retry!(self, "update_run_as", |tx| {
            match tx
                .optional(update_as_query(run, expected, node), run_from)
                .await?
            {
                Some(written) => Ok(End::Commit(written)),
                None => {
                    let stored = tx
                        .optional(sql(RUN).bind(run.id.to_string()), run_from)
                        .await?;
                    Err(unmatched(stored).into())
                }
            }
        })
    }

    async fn set_run_deadline(&self, run: RunId, node: &NodeId, has: bool) -> StoreResult<bool> {
        with_retry!(self, "set_run_deadline", |tx| {
            // The flag only; the revision stays, as the run's own task
            // writes the row by it. A run that has the flag is as it should
            // be: the answer is the same.
            let found = tx
                .execute(
                    sql("UPDATE runs SET has_deadline = $3
                         WHERE id = $1 AND node_id = $2 AND state = 'running'")
                    .bind(run.to_string())
                    .bind(node.as_str().to_owned())
                    .bind(has),
                )
                .await?;
            Ok(End::Commit(found == 1))
        })
    }

    async fn move_run(&self, run: RunId, from: &NodeId, to: &NodeId) -> StoreResult<bool> {
        with_retry!(self, "move_run", |tx| {
            let moved = tx
                .execute(
                    sql(MOVE_RUN)
                        .bind(run.to_string())
                        .bind(from.as_str().to_owned())
                        .bind(to.as_str().to_owned()),
                )
                .await?;
            if moved != 1 {
                return Ok(End::Rollback(false));
            }
            // The run's pod passes with it (piece 6.3-A, C75 (5)).
            tx.execute(
                sql(MOVE_RUN_POD)
                    .bind(run.to_string())
                    .bind(from.as_str().to_owned())
                    .bind(to.as_str().to_owned()),
            )
            .await?;
            Ok(End::Commit(true))
        })
    }

    async fn insert_output(&self, output: &Output) -> StoreResult<()> {
        self.record_output("insert_output", output, None)
            .await
            .map(|_| ())
    }

    async fn insert_output_as(&self, output: &Output, node: &NodeId) -> StoreResult<bool> {
        self.record_output("insert_output_as", output, Some(node))
            .await
    }

    async fn output(&self, id: OutputId) -> StoreResult<Option<Output>> {
        self.fetch_opt(sql(OUTPUT).bind(id.to_string()), output_from)
            .await
    }

    async fn list_outputs(&self, space: SpaceId) -> StoreResult<Vec<Output>> {
        self.fetch_list(
            sql("SELECT * FROM outputs WHERE space_id = $1 ORDER BY id DESC")
                .bind(space.to_string()),
            output_from,
        )
        .await
    }

    async fn current_output(&self, space: SpaceId, variant: &str) -> StoreResult<Option<Output>> {
        let query = if variant.is_empty() {
            sql("SELECT outputs.* FROM outputs
                 JOIN spaces ON spaces.current_output_id = outputs.id
                 WHERE spaces.id = $1")
            .bind(space.to_string())
        } else {
            sql("SELECT outputs.* FROM outputs
                 JOIN variant_outputs ON variant_outputs.output_id = outputs.id
                 WHERE variant_outputs.space_id = $1 AND variant_outputs.variant = $2")
            .bind(space.to_string())
            .bind(variant.to_owned())
        };
        self.fetch_opt(query, output_from).await
    }

    async fn publish_output(&self, output: OutputId, now: Millis) -> StoreResult<bool> {
        self.publish("publish_output", output, None, now).await
    }

    async fn publish_output_as(
        &self,
        output: OutputId,
        node: &NodeId,
        now: Millis,
    ) -> StoreResult<bool> {
        self.publish("publish_output_as", output, Some(node), now)
            .await
    }
    async fn activate_job_version(
        &self,
        space: &Space,
        output: Option<OutputId>,
    ) -> StoreResult<Space> {
        self.activate("activate_job_version", space, output, &[])
            .await
            .map(|activated| activated.space)
    }

    async fn activate_job_version_with(
        &self,
        space: &Space,
        output: Option<OutputId>,
        refresh: &[Run],
    ) -> StoreResult<Activated> {
        self.activate("activate_job_version_with", space, output, refresh)
            .await
    }

    async fn delete_output(&self, id: OutputId) -> StoreResult<()> {
        let id = id.to_string();
        let Some(space) = self
            .fetch_opt(sql(SPACE_OF_OUTPUT).bind(&id), text_from)
            .await?
        else {
            return Ok(());
        };
        with_retry!(self, "delete_output", |tx| {
            // The pointers at outputs are written under the space's guard.
            if !tx.guard_if_known(sql(LOCK_SPACE).bind(&space)).await? {
                // Kept, as one in use: the clean-up goes on without it.
                return Err(StoreError::InUse.into());
            }
            tx.guard_row(sql(LOCK_OUTPUT_TO_DELETE).bind(&id)).await?;
            // `spaces.current_output_id` is not a declared reference, so
            // the database would not refuse this by itself.
            let current = tx
                .optional(
                    sql(
                        "SELECT EXISTS (SELECT 1 FROM spaces WHERE current_output_id = $1
                         UNION ALL SELECT 1 FROM variant_outputs WHERE output_id = $1)
                         AS current",
                    )
                    .bind(&id),
                    |r| get::<bool, _>(r, "current"),
                )
                .await?;
            if current == Some(true) {
                return Err(StoreError::InUse.into());
            }
            tx.execute(sql("DELETE FROM outputs WHERE id = $1").bind(&id))
                .await?;
            Ok(End::Commit(()))
        })
    }

    async fn put_stray_unit(&self, unit: &StrayUnit, now: Millis) -> StoreResult<()> {
        with_retry!(self, "put_stray_unit", |tx| {
            put_stray(tx, unit, now).await?;
            Ok(End::Commit(()))
        })
    }

    async fn stray_units(&self, space: SpaceId, now: Millis) -> StoreResult<Vec<StrayUnit>> {
        self.fetch_list(
            sql("SELECT * FROM stray_units WHERE space_id = $1 AND until > $2 ORDER BY run_id")
                .bind(space.to_string())
                .bind(now),
            |row| {
                Ok(StrayUnit {
                    run_id: parsed(row, "run_id")?,
                    space_id: parsed(row, "space_id")?,
                    instance_id: parsed(row, "instance_id")?,
                    until: get(row, "until")?,
                })
            },
        )
        .await
    }

    async fn delete_stray_unit(&self, run: RunId) -> StoreResult<()> {
        with_retry!(self, "delete_stray_unit", |tx| {
            tx.execute(sql("DELETE FROM stray_units WHERE run_id = $1").bind(run.to_string()))
                .await?;
            Ok(End::Commit(()))
        })
    }
}

fn revision_and_output_from(row: &PgRow) -> StoreResult<(i64, Option<String>)> {
    Ok((get(row, "revision")?, get(row, "current_output_id")?))
}

impl PgStore {
    /// The activation of `activate_job_version` and
    /// `activate_job_version_with`, under the method's own name.
    async fn activate(
        &self,
        method: &'static str,
        space: &Space,
        output: Option<OutputId>,
        refresh: &[Run],
    ) -> StoreResult<Activated> {
        let id = space.id.to_string();
        let output = output.map(|o| o.to_string());
        with_retry!(self, method, |tx| {
            // Every write of the active version, the output pointers and the
            // variants' rows is under this guard (C36).
            tx.guard_known(sql(LOCK_SPACE).bind(&id)).await?;
            let previous = match tx
                .optional(
                    sql("SELECT revision, current_output_id FROM spaces WHERE id = $1").bind(&id),
                    revision_and_output_from,
                )
                .await?
            {
                None => return Err(StoreError::NotFound.into()),
                Some((stored, _)) if stored != space.revision => {
                    return Err(StoreError::Conflict.into());
                }
                Some((_, previous)) => previous,
            };
            // The space as it was, for the variants that leave or come back.
            let before = tx
                .optional(sql(SPACE).bind(&id), space_from)
                .await?
                .ok_or(StoreError::NotFound)?;
            before.owner.refuse_move(&space.owner)?;
            super::spaces::check_active_version(tx, space, before.active_version_id).await?;
            if let Some(output) = &output {
                let of_space = tx
                    .optional(
                        sql("SELECT id FROM outputs WHERE id = $1 AND space_id = $2")
                            .bind(output)
                            .bind(&id),
                        |_| Ok(()),
                    )
                    .await?;
                if of_space.is_none() {
                    return Err(StoreError::NotFound.into());
                }
            }
            let changed = super::spaces::update_with_output(tx, space, output.clone()).await?;
            // The compare-and-set decides (CR-2): nothing below runs for an
            // activation that did not happen.
            if changed == 0 {
                return Err(StoreError::Conflict.into());
            }
            super::schedules::sync_schedule(tx, space).await?;
            // An activation that writes another owner suspends the
            // notification like any change of owner (webhooks, C30).
            if before.owner != space.owner {
                super::notify::suspend_for_owner_change(tx, &id, space.updated_at).await?;
            }
            let moved = super::variants::gone_and_returned(tx, &before, space).await?;
            drop_changed_variants(tx, space, space.updated_at).await?;
            if previous != output {
                switch_marks(tx, previous.as_deref(), output.as_deref(), space.updated_at).await?;
            }
            let cancelled =
                super::variants::cancel_other_refresh(tx, space, space.updated_at).await?;
            let refresh = super::variants::insert_refresh(tx, refresh).await?;
            let kept = super::spaces::kept_columns(tx, space.id).await?;
            // An activation changes what a spec is built from: the
            // space's number moves with the write (stage 5, piece 5.2c2).
            super::placement::raise_in(tx, &id).await?;
            Ok(End::Commit(Activated {
                space: Space {
                    revision: space.revision + 1,
                    backend: kept.backend,
                    ..space.clone()
                },
                refresh,
                cancelled,
                gone: moved.gone,
                returned: moved.returned,
                purged: moved.purged,
                too_many: moved.too_many,
            }))
        })
    }
}

/// The complete values a variant has now, as JSON: its values in the
/// space's settings, the rest at the defaults of the space's active
/// version. `None` when the space has no such variant, or its values do
/// not fit the version.
pub(super) async fn present_values(
    tx: &mut Tx<'_>,
    settings: &openseat_types::settings::SpaceSettings,
    active: Option<&str>,
    variant: &str,
) -> TxResult<Option<serde_json::Value>> {
    let Some(entry) = settings
        .variants
        .iter()
        .find(|(name, _)| name.as_str() == variant)
        .map(|(_, entry)| entry)
    else {
        return Ok(None);
    };
    let Some(active) = active else {
        return Ok(None);
    };
    let text = tx
        .optional(
            sql("SELECT params FROM versions WHERE id = $1").bind(active.to_owned()),
            |r| get::<String, _>(r, "params"),
        )
        .await?;
    let Some(text) = text else {
        return Ok(None);
    };
    let decls: ParamDecls = serde_json::from_str(&text).map_err(|_| corrupt("params"))?;
    // By structure only: the values were checked when the settings were
    // written, and a rule added since must not drop every variant's output
    // at the next write of the settings.
    Ok(decls
        .stored(&entry.given())
        .ok()
        .map(|values| values.to_json_value()))
}

fn previous_variant_output_from(row: &PgRow) -> StoreResult<(String, String)> {
    Ok((get(row, "output_id")?, get(row, "run_id")?))
}

/// Makes a variant's output what the variant serves, if: its version is
/// still the space's active version; no later run of the variant has
/// published; its run was not cancelled; and the variant is in the
/// space's settings with the complete values the run used (C8, C30).
/// Under the space's guard.
async fn publish_variant_output(tx: &mut Tx<'_>, output: &Output, now: Millis) -> TxResult<bool> {
    let id = output.id.to_string();
    let Some(space) = tx
        .optional(sql(SPACE).bind(output.space_id.to_string()), space_from)
        .await?
    else {
        return Err(StoreError::NotFound.into());
    };
    if space.active_version_id != Some(output.version_id) {
        return Ok(false);
    }
    let Some(run) = tx
        .optional(sql(RUN).bind(output.run_id.to_string()), run_from)
        .await?
    else {
        return Ok(false);
    };
    if run.reason == Some(ErrorCode::RunCancelled) || run.variant != output.variant {
        return Ok(false);
    }
    let active = output.version_id.to_string();
    let present = present_values(tx, &space.settings, Some(&active), &output.variant).await?;
    let used = run.params.map(serde_json::Value::Object);
    if present.is_none() || present != used {
        return Ok(false);
    }
    let previous = tx
        .optional(
            sql(
                "SELECT variant_outputs.output_id, outputs.run_id FROM variant_outputs
                 JOIN outputs ON outputs.id = variant_outputs.output_id
                 WHERE variant_outputs.space_id = $1 AND variant_outputs.variant = $2",
            )
            .bind(output.space_id.to_string())
            .bind(&output.variant),
            previous_variant_output_from,
        )
        .await?;
    if let Some((previous, of_run)) = &previous {
        if *previous == id {
            return Ok(true);
        }
        if *of_run >= output.run_id.to_string() {
            return Ok(false);
        }
    }
    tx.execute(
        sql(
            "INSERT INTO variant_outputs (space_id, variant, output_id) VALUES ($1, $2, $3)
             ON CONFLICT (space_id, variant) DO UPDATE SET output_id = EXCLUDED.output_id",
        )
        .bind(output.space_id.to_string())
        .bind(&output.variant)
        .bind(&id),
    )
    .await?;
    switch_marks(
        tx,
        previous.as_ref().map(|(previous, _)| previous.as_str()),
        Some(&id),
        now,
    )
    .await?;
    Ok(true)
}

fn variant_output_from(row: &PgRow) -> StoreResult<(String, String, Option<String>)> {
    Ok((
        get(row, "variant")?,
        get(row, "output_id")?,
        get(row, "params")?,
    ))
}

/// Removes the current output of every variant in the space's settings
/// whose complete values are no longer those its output was rendered
/// with: its own values or a default changed (C30). The output stays in
/// the history. Variants no longer in the settings are left as they are.
/// In the update that writes the space's settings or active version,
/// under the space's guard.
pub(super) async fn drop_changed_variants(
    tx: &mut Tx<'_>,
    space: &Space,
    now: Millis,
) -> TxResult<()> {
    let rows = tx
        .all(
            sql(
                "SELECT variant_outputs.variant, variant_outputs.output_id, runs.params
                 FROM variant_outputs
                 JOIN outputs ON outputs.id = variant_outputs.output_id
                 LEFT JOIN runs ON runs.id = outputs.run_id
                 WHERE variant_outputs.space_id = $1
                 ORDER BY variant_outputs.variant",
            )
            .bind(space.id.to_string()),
            variant_output_from,
        )
        .await?;
    let active = space.active_version_id.map(|v| v.to_string());
    for (variant, output, used) in rows {
        if !space
            .settings
            .variants
            .keys()
            .any(|name| name.as_str() == variant)
        {
            continue;
        }
        let present = present_values(tx, &space.settings, active.as_deref(), &variant).await?;
        let used = used.and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok());
        if present.is_some() && present == used {
            continue;
        }
        tx.execute(
            sql("DELETE FROM variant_outputs WHERE space_id = $1 AND variant = $2")
                .bind(space.id.to_string())
                .bind(&variant),
        )
        .await?;
        switch_marks(tx, Some(&output), None, now).await?;
    }
    Ok(())
}

/// Records that the pointer went from one output to another.
pub(super) async fn switch_marks(
    tx: &mut Tx<'_>,
    previous: Option<&str>,
    current: Option<&str>,
    now: Millis,
) -> TxResult<()> {
    if let Some(previous) = previous {
        tx.execute(
            sql("UPDATE outputs SET superseded_at = $1 WHERE id = $2")
                .bind(now)
                .bind(previous.to_owned()),
        )
        .await?;
    }
    if let Some(current) = current {
        tx.execute(
            sql("UPDATE outputs SET superseded_at = NULL WHERE id = $1").bind(current.to_owned()),
        )
        .await?;
    }
    Ok(())
}
