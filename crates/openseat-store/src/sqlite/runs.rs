//! `runs` and `outputs`, and the two columns that point at them.

use super::{
    SqliteStore, built, corrupt, execute, fetch_list, fetch_opt, get, map_error, parsed,
    parsed_opt, repeated_insert, unmatched, word,
};
use crate::model::{
    Activated, Admitted, Millis, NodeId, Output, Run, RunGate, Space, StrayUnit, TakeGate, Taken,
};
use crate::repo::{RunRepo, StoreError, StoreResult};
use openseat_types::api::runs::{RunState, RunTrigger};
use openseat_types::error::ErrorCode;
use openseat_types::id::{DeploymentId, OutputId, RunId, SpaceId};
use openseat_types::params::ParamDecls;
use sqlx::sqlite::SqliteRow;

/// The condition on `runs` that selects those that are over: the states
/// for which [`RunState::is_terminal`] holds.
const RUN_OVER: &str = "state NOT IN ('queued', 'running')";

pub(super) fn run_from(row: &SqliteRow) -> StoreResult<Run> {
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
            .map(|code| i32::try_from(code).map_err(|_| corrupt("exit_code", &code.to_string())))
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
/// message does not repeat what it holds, which may be a value.
fn values(row: &SqliteRow) -> StoreResult<Option<serde_json::Map<String, serde_json::Value>>> {
    let text: Option<String> = get(row, "params")?;
    match text.map(|t| serde_json::from_str::<serde_json::Value>(&t)) {
        None => Ok(None),
        Some(Ok(serde_json::Value::Object(map))) => Ok(Some(map)),
        Some(_) => Err(corrupt("params", "(not an object of values)")),
    }
}

fn output_from(row: &SqliteRow) -> StoreResult<Output> {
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

/// The insert of a run, safe to repeat: a run already stored is left as
/// it is.
pub(super) fn insert_query(run: &Run) -> super::Query<'static> {
    sqlx::query(
        "INSERT INTO runs (id, created_at, updated_at, revision, space_id, version_id,
            version_number, trigger, retry_of, attempt, requested_by, state, not_before,
            exit_code, reason, message, started_at, finished_at, instance_id, time_limit,
            node_id, scheduled_for, params, params_given, variant, hook_id)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (id) DO NOTHING",
    )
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
    .bind(run.exit_code)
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

/// The compare-and-set write of a run: its revision and its state.
pub(super) fn update_query(run: &Run, expected: RunState) -> super::Query<'static> {
    sqlx::query(
        "UPDATE runs SET updated_at = ?, revision = revision + 1, state = ?,
            not_before = ?, exit_code = ?, reason = ?, message = ?, started_at = ?,
            finished_at = ?, instance_id = ?, time_limit = ?
         WHERE id = ? AND revision = ? AND state = ?",
    )
    .bind(run.updated_at)
    .bind(run.state.as_str())
    .bind(run.not_before)
    .bind(run.exit_code)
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

/// As [`update_query`], on the condition that the row names `holder`
/// (C83).
pub(super) fn update_as_query(
    run: &Run,
    expected: RunState,
    holder: &NodeId,
) -> super::Query<'static> {
    sqlx::query(
        "UPDATE runs SET updated_at = ?, revision = revision + 1, state = ?,
            not_before = ?, exit_code = ?, reason = ?, message = ?, started_at = ?,
            finished_at = ?, instance_id = ?, time_limit = ?
         WHERE id = ? AND revision = ? AND state = ? AND node_id = ?",
    )
    .bind(run.updated_at)
    .bind(run.state.as_str())
    .bind(run.not_before)
    .bind(run.exit_code)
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

/// The answer of the gate of a request for `run`, over the space's
/// unfinished runs. The one writer is the lock (C84).
pub(super) async fn admitted(
    tx: &mut sqlx::SqliteConnection,
    run: &Run,
    gate: RunGate,
) -> StoreResult<Admitted> {
    let unfinished = fetch_list(
        sqlx::query(
            "SELECT id, state, variant FROM runs
             WHERE space_id = ? AND state IN ('queued', 'running') ORDER BY id",
        )
        .bind(run.space_id.to_string()),
        &mut *tx,
        |row| {
            Ok((
                parsed::<RunId>(row, "id")?,
                word(row, "state", RunState::parse)?,
                get::<String>(row, "variant")?,
            ))
        },
    )
    .await?
    .into_iter()
    .filter(|(id, _, _)| *id != run.id)
    .collect::<Vec<_>>();
    Ok(gate.admits(&unfinished, &run.variant))
}

/// The insert of an output's record, safe to repeat.
fn output_insert(output: &Output) -> super::Query<'static> {
    sqlx::query(
        "INSERT INTO outputs (id, created_at, space_id, run_id, version_id,
            version_number, size, file_count, index_file, superseded_at, variant)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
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
    .bind(output.index_file.clone())
    .bind(output.superseded_at)
    .bind(output.variant.clone())
}

/// Whether the run `run` names the member `holder` and is `running`:
/// the condition of a write "as" the run's holder.
async fn held_by(
    tx: &mut sqlx::SqliteConnection,
    run: RunId,
    holder: &NodeId,
) -> StoreResult<bool> {
    let found: Option<String> = sqlx::query_scalar(
        "SELECT id FROM runs WHERE id = ? AND node_id = ? AND state = 'running'",
    )
    .bind(run.to_string())
    .bind(holder.as_str())
    .fetch_optional(&mut *tx)
    .await
    .map_err(map_error)?;
    Ok(found.is_some())
}

impl SqliteStore {
    /// Makes an output current, as `publish_output` says. With `holder`,
    /// only while the output's run names that member and is `running`
    /// (C83).
    async fn publish(
        &self,
        output: OutputId,
        holder: Option<&NodeId>,
        now: Millis,
    ) -> StoreResult<bool> {
        let id = output.to_string();
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let Some(stored) = fetch_opt(
            sqlx::query("SELECT * FROM outputs WHERE id = ?").bind(&id),
            &mut *tx,
            output_from,
        )
        .await?
        else {
            return Err(StoreError::NotFound);
        };
        super::spaces::refuse_elsewhere(&mut tx, &stored.space_id.to_string()).await?;
        if let Some(holder) = holder
            && !held_by(&mut tx, stored.run_id, holder).await?
        {
            return Ok(false);
        }
        if !stored.variant.is_empty() {
            let published = publish_variant_output(&mut tx, &stored, now).await?;
            if published {
                tx.commit().await.map_err(map_error)?;
            }
            return Ok(published);
        }
        let space = stored.space_id.to_string();
        let previous: Option<Option<String>> =
            sqlx::query_scalar("SELECT current_output_id FROM spaces WHERE id = ?")
                .bind(&space)
                .fetch_optional(&mut *tx)
                .await
                .map_err(map_error)?;
        let previous = previous.flatten();
        if previous.as_deref() == Some(id.as_str()) {
            return Ok(true);
        }
        // The decision is one statement: the version is still the active
        // one, what is current, if anything, is of an earlier run, and the
        // output's run was not cancelled.
        let changed = execute(
            sqlx::query(
                "UPDATE spaces SET current_output_id = ?1
                 WHERE id = ?2 AND active_version_id = ?3
                    AND (current_output_id IS NULL
                        OR (SELECT run_id FROM outputs WHERE id = spaces.current_output_id) < ?4)
                    AND NOT EXISTS (SELECT 1 FROM runs WHERE id = ?4 AND reason = ?5)",
            )
            .bind(&id)
            .bind(&space)
            .bind(stored.version_id.to_string())
            .bind(stored.run_id.to_string())
            .bind(ErrorCode::RunCancelled.as_str()),
            &mut *tx,
        )
        .await?;
        if changed == 0 {
            return Ok(false);
        }
        switch_marks(&mut tx, previous.as_deref(), Some(&id), now).await?;
        tx.commit().await.map_err(map_error)?;
        Ok(true)
    }

    pub(super) async fn run_on(
        &self,
        pool: &sqlx::SqlitePool,
        id: RunId,
    ) -> StoreResult<Option<Run>> {
        fetch_opt(
            sqlx::query("SELECT * FROM runs WHERE id = ?").bind(id.to_string()),
            pool,
            run_from,
        )
        .await
    }

    async fn output_on(
        &self,
        pool: &sqlx::SqlitePool,
        id: OutputId,
    ) -> StoreResult<Option<Output>> {
        fetch_opt(
            sqlx::query("SELECT * FROM outputs WHERE id = ?").bind(id.to_string()),
            pool,
            output_from,
        )
        .await
    }
}

/// Records a unit that may still run, and forgets those whose time is over.
pub(super) async fn put_stray(
    tx: &mut sqlx::SqliteConnection,
    unit: &StrayUnit,
    now: Millis,
) -> StoreResult<()> {
    execute(
        sqlx::query("DELETE FROM stray_units WHERE until <= ?").bind(now),
        &mut *tx,
    )
    .await?;
    execute(
        sqlx::query(
            "INSERT INTO stray_units (run_id, space_id, instance_id, until)
             VALUES (?, ?, ?, ?)
             ON CONFLICT (run_id) DO UPDATE SET
                space_id = excluded.space_id,
                instance_id = excluded.instance_id,
                until = excluded.until",
        )
        .bind(unit.run_id.to_string())
        .bind(unit.space_id.to_string())
        .bind(unit.instance_id.to_string())
        .bind(unit.until),
        &mut *tx,
    )
    .await?;
    Ok(())
}

impl RunRepo for SqliteStore {
    async fn insert_run(&self, run: &Run) -> StoreResult<()> {
        let changed = execute(insert_query(run), &self.writer).await?;
        if changed == 0 {
            return repeated_insert(self.run_on(&self.writer, run.id).await?, run);
        }
        Ok(())
    }

    async fn run(&self, id: RunId) -> StoreResult<Option<Run>> {
        self.run_on(&self.readers, id).await
    }

    async fn list_runs(
        &self,
        space: SpaceId,
        before: Option<RunId>,
        limit: u32,
    ) -> StoreResult<Vec<Run>> {
        // Ids are UUIDv7 in their canonical text, so their order as text
        // is their order in time.
        fetch_list(
            sqlx::query(
                "SELECT * FROM runs
                 WHERE space_id = ?1 AND (?2 IS NULL OR id < ?2)
                 ORDER BY id DESC LIMIT ?3",
            )
            .bind(space.to_string())
            .bind(before.map(|b| b.to_string()))
            .bind(limit),
            &self.readers,
            run_from,
        )
        .await
    }

    async fn list_unfinished_runs(&self) -> StoreResult<Vec<Run>> {
        let sql = built(
            "SELECT * FROM runs WHERE NOT ({RUN_OVER}) ORDER BY id",
            &[("{RUN_OVER}", RUN_OVER)],
        );
        fetch_list(sqlx::query(sql), &self.readers, run_from).await
    }

    async fn list_unfinished_runs_of(&self, space: SpaceId) -> StoreResult<Vec<Run>> {
        let sql = built(
            "SELECT * FROM runs WHERE space_id = ?1 AND NOT ({RUN_OVER}) ORDER BY id",
            &[("{RUN_OVER}", RUN_OVER)],
        );
        fetch_list(
            sqlx::query(sql).bind(space.to_string()),
            &self.readers,
            run_from,
        )
        .await
    }

    async fn update_run(&self, run: &Run, expected: RunState) -> StoreResult<Run> {
        let changed = execute(update_query(run, expected), &self.writer).await?;
        if changed == 0 {
            return Err(unmatched(self.run_on(&self.writer, run.id).await?));
        }
        self.run_on(&self.writer, run.id)
            .await?
            .ok_or(StoreError::NotFound)
    }

    async fn prune_runs(&self, space: SpaceId, keep: u32, now: Millis) -> StoreResult<Vec<RunId>> {
        let space = space.to_string();
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        if super::spaces::owned_elsewhere(&mut tx, &space).await? {
            return Ok(Vec::new());
        }
        let sql = built(
            "SELECT id FROM runs
             WHERE space_id = ?1 AND {RUN_OVER}
                AND id NOT IN (SELECT id FROM runs WHERE space_id = ?1 ORDER BY id DESC LIMIT ?2)
                AND id NOT IN (SELECT run_id FROM outputs WHERE space_id = ?1)
                AND NOT (trigger = 'migrate' AND state = 'succeeded' AND version_id IN
                    (SELECT id FROM versions WHERE space_id = ?1 AND definition_version = ''))
             ORDER BY id",
            &[("{RUN_OVER}", RUN_OVER)],
        );
        let ids: Vec<String> = sqlx::query_scalar(sql)
            .bind(&space)
            .bind(keep)
            .fetch_all(&mut *tx)
            .await
            .map_err(map_error)?;
        let mut pruned = Vec::with_capacity(ids.len());
        for id in &ids {
            // What refers to the run forgets it; the run's record goes.
            execute(
                sqlx::query(
                    "UPDATE deployments SET run_id = NULL, updated_at = ?,
                        revision = revision + 1
                     WHERE run_id = ?",
                )
                .bind(now)
                .bind(id),
                &mut *tx,
            )
            .await?;
            execute(
                sqlx::query("UPDATE runs SET retry_of = NULL WHERE retry_of = ?").bind(id),
                &mut *tx,
            )
            .await?;
            execute(
                sqlx::query("DELETE FROM runs WHERE id = ?").bind(id),
                &mut *tx,
            )
            .await?;
            pruned.push(id.parse().map_err(|_| corrupt("id", id))?);
        }
        tx.commit().await.map_err(map_error)?;
        Ok(pruned)
    }

    async fn set_deployment_run(&self, deployment: DeploymentId, run: RunId) -> StoreResult<()> {
        let changed = execute(
            sqlx::query("UPDATE deployments SET run_id = ? WHERE id = ?")
                .bind(run.to_string())
                .bind(deployment.to_string()),
            &self.writer,
        )
        .await?;
        if changed == 0 {
            return Err(StoreError::NotFound);
        }
        Ok(())
    }

    async fn request_run(&self, run: &Run, gate: RunGate) -> StoreResult<Admitted> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        match admitted(&mut tx, run, gate).await? {
            Admitted::Yes => {}
            refused => return Ok(refused),
        }
        if execute(insert_query(run), &mut *tx).await? == 0 {
            let stored = fetch_opt(
                sqlx::query("SELECT * FROM runs WHERE id = ?").bind(run.id.to_string()),
                &mut *tx,
                run_from,
            )
            .await?;
            return repeated_insert(stored, run).map(|()| Admitted::Yes);
        }
        tx.commit().await.map_err(map_error)?;
        Ok(Admitted::Yes)
    }

    async fn take_run(
        &self,
        run: &Run,
        node: &NodeId,
        gate: TakeGate,
        deadline: bool,
    ) -> StoreResult<Taken> {
        let space = run.space_id.to_string();
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        // Only an `active` member takes a run (piece 5.2e1).
        if let Some(state) = sqlx::query_scalar::<_, String>("SELECT state FROM nodes WHERE id = ?")
            .bind(node.as_str())
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_error)?
            && state != "active"
        {
            return Ok(Taken::NoRoom);
        }
        let holder = if gate.one {
            super::placement::hold_in(&mut tx, &space, node.as_str()).await?
        } else {
            sqlx::query_scalar::<_, Option<String>>(
                "SELECT holder FROM space_placement WHERE space_id = ?",
            )
            .bind(&space)
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_error)?
            .flatten()
        };
        if let Some(holder) = &holder
            && holder.as_str() != node.as_str()
        {
            return Ok(Taken::HeldBy(NodeId(holder.clone())));
        }
        // A member that may hold no place (a draining one) takes no run
        // of a one-node space that has no holder (C158(3)): the run
        // waits for one that may.
        if gate.one && holder.is_none() {
            return Ok(Taken::NoRoom);
        }
        // A take whose answer was lost was made (C41, C129(3)).
        if let Some(stored) = fetch_opt(
            sqlx::query("SELECT * FROM runs WHERE id = ?").bind(run.id.to_string()),
            &mut *tx,
            run_from,
        )
        .await?
            && Taken::was_made(&stored, run, node)
        {
            return Ok(Taken::Yes(stored));
        }
        let going: Vec<String> = sqlx::query_scalar(
            "SELECT variant FROM runs WHERE space_id = ? AND state = 'running' ORDER BY id",
        )
        .bind(&space)
        .fetch_all(&mut *tx)
        .await
        .map_err(map_error)?;
        if !gate.admits(&going, &run.variant) {
            return Ok(Taken::NoRoom);
        }
        // A migration belongs to a deployment that is `migrating`, and no
        // other of the space may be under way (EL5).
        if run.trigger == RunTrigger::Migrate {
            let may: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM deployments
                                WHERE run_id = ?1 AND state = 'migrating')
                    AND NOT EXISTS (SELECT 1 FROM runs
                                    WHERE space_id = ?2 AND trigger = 'migrate' AND id <> ?1
                                      AND (state = 'running' OR (state = 'queued' AND id < ?1)))
                    AND NOT EXISTS (SELECT 1 FROM stray_units s
                                    WHERE s.space_id = ?2 AND s.until > ?3
                                      AND NOT EXISTS (SELECT 1 FROM runs r
                                                      WHERE r.id = s.run_id
                                                        AND r.trigger <> 'migrate'))",
            )
            .bind(run.id.to_string())
            .bind(&space)
            .bind(run.updated_at)
            .fetch_one(&mut *tx)
            .await
            .map_err(map_error)?;
            if !may {
                return Ok(Taken::NoRoom);
            }
        }
        let changed = execute(
            sqlx::query(
                "UPDATE runs SET updated_at = ?, revision = revision + 1, state = 'running',
                    started_at = ?, instance_id = ?, time_limit = ?, node_id = ?,
                    has_deadline = ?
                 WHERE id = ? AND revision = ? AND state = 'queued'",
            )
            .bind(run.updated_at)
            .bind(run.started_at)
            .bind(run.instance_id.as_ref().map(|i| i.to_string()))
            .bind(run.time_limit)
            .bind(node.as_str())
            .bind(deadline)
            .bind(run.id.to_string())
            .bind(run.revision),
            &mut *tx,
        )
        .await?;
        if changed == 0 {
            return Ok(Taken::NotQueued);
        }
        let stored = fetch_opt(
            sqlx::query("SELECT * FROM runs WHERE id = ?").bind(run.id.to_string()),
            &mut *tx,
            run_from,
        )
        .await?
        .ok_or(StoreError::NotFound)?;
        tx.commit().await.map_err(map_error)?;
        Ok(Taken::Yes(stored))
    }

    async fn update_run_as(
        &self,
        run: &Run,
        expected: RunState,
        node: &NodeId,
    ) -> StoreResult<Run> {
        let changed = execute(update_as_query(run, expected, node), &self.writer).await?;
        if changed == 0 {
            return Err(unmatched(self.run_on(&self.writer, run.id).await?));
        }
        self.run_on(&self.writer, run.id)
            .await?
            .ok_or(StoreError::NotFound)
    }

    async fn set_run_deadline(&self, run: RunId, node: &NodeId, has: bool) -> StoreResult<bool> {
        let found = execute(
            sqlx::query(
                "UPDATE runs SET has_deadline = ?3
                 WHERE id = ?1 AND node_id = ?2 AND state = 'running'",
            )
            .bind(run.to_string())
            .bind(node.as_str())
            .bind(has),
            &self.writer,
        )
        .await?;
        Ok(found == 1)
    }

    async fn move_run(&self, run: RunId, from: &NodeId, to: &NodeId) -> StoreResult<bool> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let moved = execute(
            sqlx::query(
                "UPDATE runs SET node_id = ?3, revision = revision + 1,
                    updated_at = MAX(updated_at, CAST(unixepoch('subsec') * 1000 AS INTEGER))
                 WHERE id = ?1 AND node_id = ?2 AND state = 'running'
                    AND NOT EXISTS (SELECT 1 FROM nodes
                        WHERE nodes.id = ?2 AND nodes.ended_at IS NULL)",
            )
            .bind(run.to_string())
            .bind(from.as_str())
            .bind(to.as_str()),
            &mut *tx,
        )
        .await?;
        if moved != 1 {
            return Ok(false);
        }
        // The run's pod passes with it (piece 6.3-A, C32, C75 (5)).
        execute(
            sqlx::query(
                "UPDATE remote_instances SET member_id = ?3,
                    owner_name = COALESCE((SELECT name FROM nodes WHERE id = ?3), owner_name)
                 WHERE id = (SELECT instance_id FROM runs WHERE id = ?1)
                    AND member_id = ?2 AND state <> 'closed'",
            )
            .bind(run.to_string())
            .bind(from.as_str())
            .bind(to.as_str()),
            &mut *tx,
        )
        .await?;
        tx.commit().await.map_err(map_error)?;
        Ok(true)
    }

    async fn insert_output_as(&self, output: &Output, node: &NodeId) -> StoreResult<bool> {
        // The look at the run and the insert in one transaction.
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        if !held_by(&mut tx, output.run_id, node).await? {
            return Ok(false);
        }
        let changed = execute(output_insert(output), &mut *tx).await?;
        if changed == 0 {
            // A repeat is the same output, whatever became of it since.
            let stored = fetch_opt(
                sqlx::query("SELECT * FROM outputs WHERE id = ?").bind(output.id.to_string()),
                &mut *tx,
                output_from,
            )
            .await?
            .map(|stored| Output {
                superseded_at: output.superseded_at,
                ..stored
            });
            return repeated_insert(stored, output).map(|()| true);
        }
        tx.commit().await.map_err(map_error)?;
        Ok(true)
    }

    async fn insert_output(&self, output: &Output) -> StoreResult<()> {
        let changed = execute(output_insert(output), &self.writer).await?;
        if changed == 0 {
            // A repeat is the same output, whatever became of it since.
            let stored = self
                .output_on(&self.writer, output.id)
                .await?
                .map(|stored| Output {
                    superseded_at: output.superseded_at,
                    ..stored
                });
            return repeated_insert(stored, output);
        }
        Ok(())
    }

    async fn output(&self, id: OutputId) -> StoreResult<Option<Output>> {
        self.output_on(&self.readers, id).await
    }

    async fn list_outputs(&self, space: SpaceId) -> StoreResult<Vec<Output>> {
        fetch_list(
            sqlx::query("SELECT * FROM outputs WHERE space_id = ? ORDER BY id DESC")
                .bind(space.to_string()),
            &self.readers,
            output_from,
        )
        .await
    }

    async fn current_output(&self, space: SpaceId, variant: &str) -> StoreResult<Option<Output>> {
        let query = if variant.is_empty() {
            sqlx::query(
                "SELECT outputs.* FROM outputs
                 JOIN spaces ON spaces.current_output_id = outputs.id
                 WHERE spaces.id = ?",
            )
            .bind(space.to_string())
        } else {
            sqlx::query(
                "SELECT outputs.* FROM outputs
                 JOIN variant_outputs ON variant_outputs.output_id = outputs.id
                 WHERE variant_outputs.space_id = ? AND variant_outputs.variant = ?",
            )
            .bind(space.to_string())
            .bind(variant.to_owned())
        };
        fetch_opt(query, &self.readers, output_from).await
    }

    async fn publish_output(&self, output: OutputId, now: Millis) -> StoreResult<bool> {
        self.publish(output, None, now).await
    }

    async fn publish_output_as(
        &self,
        output: OutputId,
        node: &NodeId,
        now: Millis,
    ) -> StoreResult<bool> {
        self.publish(output, Some(node), now).await
    }

    async fn activate_job_version(
        &self,
        space: &Space,
        output: Option<OutputId>,
    ) -> StoreResult<Space> {
        self.activate_job_version_with(space, output, &[])
            .await
            .map(|activated| activated.space)
    }

    async fn activate_job_version_with(
        &self,
        space: &Space,
        output: Option<OutputId>,
        refresh: &[Run],
    ) -> StoreResult<Activated> {
        let id = space.id.to_string();
        let output = output.map(|o| o.to_string());
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        super::spaces::refuse_elsewhere(&mut tx, &id).await?;
        let stored: Option<(i64, Option<String>)> =
            sqlx::query_as("SELECT revision, current_output_id FROM spaces WHERE id = ?")
                .bind(&id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(map_error)?;
        let previous = match stored {
            None => return Err(StoreError::NotFound),
            Some((stored, _)) if stored != space.revision => return Err(StoreError::Conflict),
            Some((_, previous)) => previous,
        };
        // The space as it was, for the variants that leave or come back.
        let before = fetch_opt(
            sqlx::query("SELECT * FROM spaces WHERE id = ?").bind(&id),
            &mut *tx,
            super::spaces::space_from,
        )
        .await?
        .ok_or(StoreError::NotFound)?;
        before.owner.refuse_move(&space.owner)?;
        super::spaces::check_active_version(&mut tx, space, before.active_version_id).await?;
        if let Some(output) = &output {
            let of_space: Option<i64> =
                sqlx::query_scalar("SELECT 1 FROM outputs WHERE id = ? AND space_id = ?")
                    .bind(output)
                    .bind(&id)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(map_error)?;
            if of_space.is_none() {
                return Err(StoreError::NotFound);
            }
        }
        let old = super::spaces::stored_settings(&mut tx, &id).await?;
        let settings = super::spaces::settings_json(space, old.as_deref());
        let changed = execute(
            super::spaces::update_query(space, settings)?
                .bind(output.clone())
                .bind(id.clone())
                .bind(space.revision),
            &mut *tx,
        )
        .await?;
        // The compare-and-set decides; the revision read above only gives
        // the early answer. Nothing below runs for an activation that did
        // not happen: dropping the transaction undoes it.
        if changed == 0 {
            return Err(StoreError::Conflict);
        }
        super::schedules::sync_schedule(&mut tx, space).await?;
        // An activation that writes another owner suspends the notification
        // like any change of owner (webhooks, C30).
        if before.owner != space.owner {
            super::notify::suspend_for_owner_change(&mut tx, &id, space.updated_at).await?;
        }
        let moved = super::variants::gone_and_returned(&mut tx, &before, space).await?;
        drop_changed_variants(&mut tx, space, space.updated_at).await?;
        if previous != output {
            switch_marks(
                &mut tx,
                previous.as_deref(),
                output.as_deref(),
                space.updated_at,
            )
            .await?;
        }
        let cancelled =
            super::variants::cancel_other_refresh(&mut tx, space, space.updated_at).await?;
        let refresh = super::variants::insert_refresh(&mut tx, refresh).await?;
        let kept = super::spaces::kept_columns(&mut tx, space.id).await?;
        // An activation changes what a spec is built from: the space's
        // number moves with the write (stage 5, piece 5.2c2).
        super::placement::raise_in(&mut tx, &id).await?;
        tx.commit().await.map_err(map_error)?;
        Ok(Activated {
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
        })
    }

    async fn delete_output(&self, id: OutputId) -> StoreResult<()> {
        let id = id.to_string();
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let space: Option<String> = sqlx::query_scalar("SELECT space_id FROM outputs WHERE id = ?")
            .bind(&id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_error)?;
        if let Some(space) = space
            && super::spaces::owned_elsewhere(&mut tx, &space).await?
        {
            // Kept, as one in use: the clean-up goes on without it.
            return Err(StoreError::InUse);
        }
        // `spaces.current_output_id` is not a declared reference, so the
        // database would not refuse this by itself.
        let current: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM spaces WHERE current_output_id = ?1
             UNION ALL SELECT 1 FROM variant_outputs WHERE output_id = ?1",
        )
        .bind(&id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_error)?;
        if current.is_some() {
            return Err(StoreError::InUse);
        }
        execute(
            sqlx::query("DELETE FROM outputs WHERE id = ?").bind(&id),
            &mut *tx,
        )
        .await?;
        tx.commit().await.map_err(map_error)
    }

    async fn put_stray_unit(&self, unit: &StrayUnit, now: Millis) -> StoreResult<()> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        put_stray(&mut tx, unit, now).await?;
        tx.commit().await.map_err(map_error)
    }

    async fn stray_units(&self, space: SpaceId, now: Millis) -> StoreResult<Vec<StrayUnit>> {
        fetch_list(
            sqlx::query(
                "SELECT * FROM stray_units WHERE space_id = ? AND until > ? ORDER BY run_id",
            )
            .bind(space.to_string())
            .bind(now),
            &self.readers,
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
        execute(
            sqlx::query("DELETE FROM stray_units WHERE run_id = ?").bind(run.to_string()),
            &self.writer,
        )
        .await?;
        Ok(())
    }
}

/// The complete values a variant has now, as JSON: its values in the
/// space's settings, the rest at the defaults of the space's active
/// version. `None` when the space has no such variant, or its values do
/// not fit the version.
pub(super) async fn present_values(
    conn: &mut sqlx::SqliteConnection,
    settings: &openseat_types::settings::SpaceSettings,
    active: Option<&str>,
    variant: &str,
) -> StoreResult<Option<serde_json::Value>> {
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
    let text: Option<String> = sqlx::query_scalar("SELECT params FROM versions WHERE id = ?")
        .bind(active)
        .fetch_optional(&mut *conn)
        .await
        .map_err(map_error)?;
    let Some(text) = text else {
        return Ok(None);
    };
    let decls: ParamDecls =
        serde_json::from_str(&text).map_err(|_| corrupt("params", "(not declarations)"))?;
    // By structure only: the values were checked when the settings were
    // written, and a rule added since must not drop every variant's output
    // at the next write of the settings.
    Ok(decls
        .stored(&entry.given())
        .ok()
        .map(|values| values.to_json_value()))
}

/// Makes a variant's output what the variant serves, if: its version is
/// still the space's active version; no later run of the variant has
/// published; its run was not cancelled; and the variant is in the
/// space's settings with the complete values the run used (C8, C30).
async fn publish_variant_output(
    tx: &mut sqlx::SqliteConnection,
    output: &Output,
    now: Millis,
) -> StoreResult<bool> {
    let id = output.id.to_string();
    let Some(space) = fetch_opt(
        sqlx::query("SELECT * FROM spaces WHERE id = ?").bind(output.space_id.to_string()),
        &mut *tx,
        super::spaces::space_from,
    )
    .await?
    else {
        return Err(StoreError::NotFound);
    };
    if space.active_version_id != Some(output.version_id) {
        return Ok(false);
    }
    let Some(run) = fetch_opt(
        sqlx::query("SELECT * FROM runs WHERE id = ?").bind(output.run_id.to_string()),
        &mut *tx,
        run_from,
    )
    .await?
    else {
        return Ok(false);
    };
    if run.reason == Some(ErrorCode::RunCancelled) || run.variant != output.variant {
        return Ok(false);
    }
    let active = output.version_id.to_string();
    let present = present_values(&mut *tx, &space.settings, Some(&active), &output.variant).await?;
    let used = run.params.map(serde_json::Value::Object);
    if present.is_none() || present != used {
        return Ok(false);
    }
    let previous: Option<(String, String)> = sqlx::query_as(
        "SELECT variant_outputs.output_id, outputs.run_id FROM variant_outputs
         JOIN outputs ON outputs.id = variant_outputs.output_id
         WHERE variant_outputs.space_id = ? AND variant_outputs.variant = ?",
    )
    .bind(output.space_id.to_string())
    .bind(&output.variant)
    .fetch_optional(&mut *tx)
    .await
    .map_err(map_error)?;
    if let Some((previous, of_run)) = &previous {
        if *previous == id {
            return Ok(true);
        }
        if *of_run >= output.run_id.to_string() {
            return Ok(false);
        }
    }
    execute(
        sqlx::query(
            "INSERT INTO variant_outputs (space_id, variant, output_id) VALUES (?, ?, ?)
             ON CONFLICT (space_id, variant) DO UPDATE SET output_id = excluded.output_id",
        )
        .bind(output.space_id.to_string())
        .bind(&output.variant)
        .bind(&id),
        &mut *tx,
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

/// Removes the current output of every variant in the space's settings
/// whose complete values are no longer those its output was rendered
/// with: its own values or a default changed (C30). The output stays in
/// the history. Variants no longer in the settings are left as they are.
/// In the update that writes the space's settings or active version.
pub(super) async fn drop_changed_variants(
    tx: &mut sqlx::SqliteConnection,
    space: &Space,
    now: Millis,
) -> StoreResult<()> {
    let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT variant_outputs.variant, variant_outputs.output_id, runs.params
         FROM variant_outputs
         JOIN outputs ON outputs.id = variant_outputs.output_id
         LEFT JOIN runs ON runs.id = outputs.run_id
         WHERE variant_outputs.space_id = ?",
    )
    .bind(space.id.to_string())
    .fetch_all(&mut *tx)
    .await
    .map_err(map_error)?;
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
        let present =
            present_values(&mut *tx, &space.settings, active.as_deref(), &variant).await?;
        let used = used.and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok());
        if present.is_some() && present == used {
            continue;
        }
        execute(
            sqlx::query("DELETE FROM variant_outputs WHERE space_id = ? AND variant = ?")
                .bind(space.id.to_string())
                .bind(&variant),
            &mut *tx,
        )
        .await?;
        switch_marks(tx, Some(&output), None, now).await?;
    }
    Ok(())
}

/// Records that the pointer went from one output to another.
pub(super) async fn switch_marks(
    tx: &mut sqlx::SqliteConnection,
    previous: Option<&str>,
    current: Option<&str>,
    now: Millis,
) -> StoreResult<()> {
    if let Some(previous) = previous {
        execute(
            sqlx::query("UPDATE outputs SET superseded_at = ? WHERE id = ?")
                .bind(now)
                .bind(previous),
            &mut *tx,
        )
        .await?;
    }
    if let Some(current) = current {
        execute(
            sqlx::query("UPDATE outputs SET superseded_at = NULL WHERE id = ?").bind(current),
            &mut *tx,
        )
        .await?;
    }
    Ok(())
}
