//! `schedules`: the mark and the pause of each schedule, kept beside the
//! space's settings that hold its fields.

use super::tx::{End, Tx, TxResult};
use super::{PgStore, get, parsed, parsed_opt, sql};
use crate::model::{Admitted, Firing, Millis, Run, RunGate, ScheduleRow, Space};
use crate::repo::{ScheduleRepo, StoreResult};
use openseat_types::id::SpaceId;
use sqlx::postgres::PgRow;

/// The first statement of a firing: the row decides (kind R).
pub(crate) const FIRE: &str = "UPDATE schedules SET mark = $1, next_at = $2, updated_at = $3,
        revision = revision + 1,
        last_fired_at = CASE WHEN $4 THEN $5 ELSE last_fired_at END,
        last_run_id = CASE WHEN $4 THEN $6 ELSE last_run_id END
     WHERE space_id = $7 AND variant = $8 AND key = $9 AND mark < $10
        AND ($11 OR paused = false)";

const SCHEDULE: &str = "SELECT * FROM schedules WHERE space_id = $1 AND variant = $2";

fn schedule_from(row: &PgRow) -> StoreResult<ScheduleRow> {
    Ok(ScheduleRow {
        space_id: parsed(row, "space_id")?,
        variant: get(row, "variant")?,
        created_at: get(row, "created_at")?,
        updated_at: get(row, "updated_at")?,
        revision: get(row, "revision")?,
        key: get(row, "key")?,
        mark: get(row, "mark")?,
        paused: get(row, "paused")?,
        last_fired_at: get(row, "last_fired_at")?,
        last_run_id: parsed_opt(row, "last_run_id")?,
        next_at: get(row, "next_at")?,
    })
}

fn variant_from(row: &PgRow) -> StoreResult<String> {
    get(row, "variant")
}

/// Makes the schedules' rows follow the settings just written for
/// `space`, in the caller's transaction, as on SQLite (see
/// `sqlite::schedules::sync_schedule`). The callers hold the space's
/// guard, or have just inserted the space.
pub(super) async fn sync_schedule(tx: &mut Tx<'_>, space: &Space) -> TxResult<()> {
    let id = space.id.to_string();
    let mut wanted: Vec<(String, String)> = Vec::new();
    if let Some(key) = space.settings.job.schedule_key() {
        wanted.push((String::new(), key));
    }
    for (name, variant) in &space.settings.variants {
        if let Some(key) = variant.as_job().schedule_key() {
            wanted.push((name.as_str().to_owned(), key));
        }
    }
    let stored = tx
        .all(
            sql("SELECT variant FROM schedules WHERE space_id = $1 ORDER BY variant").bind(&id),
            variant_from,
        )
        .await?;
    for variant in stored {
        if !wanted.iter().any(|(name, _)| *name == variant) {
            tx.execute(
                sql("DELETE FROM schedules WHERE space_id = $1 AND variant = $2")
                    .bind(&id)
                    .bind(variant),
            )
            .await?;
        }
    }
    for (variant, key) in wanted {
        tx.execute(
            sql(
                "INSERT INTO schedules (space_id, variant, created_at, updated_at, revision, key,
                    mark, paused)
                 VALUES ($1, $2, $3, $3, 1, $4, $3, false)
                 ON CONFLICT (space_id, variant) DO UPDATE SET
                    mark = GREATEST(schedules.mark, EXCLUDED.mark), key = EXCLUDED.key,
                    next_at = NULL,
                    updated_at = EXCLUDED.updated_at, revision = schedules.revision + 1
                 WHERE schedules.key <> EXCLUDED.key",
            )
            .bind(&id)
            .bind(variant)
            .bind(space.updated_at)
            .bind(key),
        )
        .await?;
    }
    Ok(())
}

impl ScheduleRepo for PgStore {
    async fn variant_schedule(
        &self,
        space: SpaceId,
        variant: &str,
    ) -> StoreResult<Option<ScheduleRow>> {
        self.fetch_opt(
            sql(SCHEDULE).bind(space.to_string()).bind(variant),
            schedule_from,
        )
        .await
    }

    async fn space_schedules(&self, space: SpaceId) -> StoreResult<Vec<ScheduleRow>> {
        self.fetch_list(
            sql("SELECT * FROM schedules WHERE space_id = $1 ORDER BY variant")
                .bind(space.to_string()),
            schedule_from,
        )
        .await
    }

    async fn list_schedules(&self) -> StoreResult<Vec<ScheduleRow>> {
        self.fetch_list(
            sql("SELECT * FROM schedules ORDER BY space_id, variant"),
            schedule_from,
        )
        .await
    }

    async fn due_schedules(
        &self,
        now: Millis,
        mark_above: Millis,
    ) -> StoreResult<Vec<ScheduleRow>> {
        self.fetch_list(
            sql("SELECT * FROM schedules
                 WHERE next_at IS NULL OR next_at <= $1 OR mark > $2
                 ORDER BY space_id, variant")
            .bind(now)
            .bind(mark_above),
            schedule_from,
        )
        .await
    }

    async fn forget_schedule_nexts(&self) -> StoreResult<()> {
        with_retry!(self, "forget_schedule_nexts", |tx| {
            tx.execute(sql(
                "UPDATE schedules SET next_at = NULL WHERE next_at IS NOT NULL",
            ))
            .await?;
            Ok(End::Commit(()))
        })
    }

    async fn set_schedule_next(
        &self,
        space: SpaceId,
        variant: &str,
        revision: i64,
        next_at: Millis,
    ) -> StoreResult<bool> {
        let space = space.to_string();
        with_retry!(self, "set_schedule_next", |tx| {
            let changed = tx
                .execute(
                    sql("UPDATE schedules SET next_at = $1
                         WHERE space_id = $2 AND variant = $3 AND revision = $4")
                    .bind(next_at)
                    .bind(&space)
                    .bind(variant)
                    .bind(revision),
                )
                .await?;
            Ok(End::Commit(changed == 1))
        })
    }

    async fn set_schedule_paused(
        &self,
        space: SpaceId,
        variant: &str,
        paused: bool,
        now: Millis,
    ) -> StoreResult<Option<ScheduleRow>> {
        let space = space.to_string();
        with_retry!(self, "set_schedule_paused", |tx| {
            tx.guard_personal(sql(super::spaces::LOCK_SPACE).bind(&space))
                .await?;
            tx.execute(
                sql(
                    "UPDATE schedules SET paused = $1, updated_at = $2, revision = revision + 1,
                        mark = CASE WHEN $1 THEN mark ELSE GREATEST(mark, $2) END,
                        next_at = CASE WHEN $1 THEN next_at ELSE NULL END
                     WHERE space_id = $3 AND variant = $4 AND paused <> $1",
                )
                .bind(paused)
                .bind(now)
                .bind(&space)
                .bind(variant),
            )
            .await?;
            let row = tx
                .optional(sql(SCHEDULE).bind(&space).bind(variant), schedule_from)
                .await?;
            Ok(End::Commit(row))
        })
    }

    async fn fire_schedule(
        &self,
        space: SpaceId,
        firing: &Firing,
        run: Option<&Run>,
        now: Millis,
    ) -> StoreResult<bool> {
        let space = space.to_string();
        with_retry!(self, "fire_schedule", |tx| {
            let moved = tx
                .execute(
                    sql(FIRE)
                        .bind(firing.at)
                        .bind(firing.next_at)
                        .bind(now)
                        .bind(run.is_some())
                        .bind(firing.at)
                        .bind(run.map(|r| r.id.to_string()))
                        .bind(&space)
                        .bind(&firing.variant)
                        .bind(&firing.key)
                        .bind(firing.at)
                        // A run does not start for a schedule paused since
                        // the look read it; the next look moves the mark
                        // without one.
                        .bind(run.is_none()),
                )
                .await?;
            if moved == 0 {
                // Dealt with already, or the schedule is gone: nothing is
                // written.
                return Ok(End::Rollback(false));
            }
            if let Some(run) = run {
                tx.execute(super::runs::insert_query(run)).await?;
            }
            Ok(End::Commit(true))
        })
    }

    async fn fire_run(
        &self,
        space: SpaceId,
        firing: &Firing,
        run: &Run,
        gate: RunGate,
        now: Millis,
    ) -> StoreResult<Option<Admitted>> {
        let space = space.to_string();
        with_retry!(self, "fire_run", |tx| {
            // The placement row first (C99). The gate is asked before
            // the firing's row is touched, as a request's is: a firing
            // that the gate refuses moves no mark, and what the caller
            // does with it is its own next write.
            tx.guard_placement(&space).await?;
            match super::runs::admitted(tx, run, gate).await? {
                Admitted::Yes => {}
                refused => return Ok(End::Rollback(Some(refused))),
            }
            let moved = tx
                .execute(
                    sql(FIRE)
                        .bind(firing.at)
                        .bind(firing.next_at)
                        .bind(now)
                        .bind(true)
                        .bind(firing.at)
                        .bind(run.id.to_string())
                        .bind(&space)
                        .bind(&firing.variant)
                        .bind(&firing.key)
                        .bind(firing.at)
                        .bind(false),
                )
                .await?;
            if moved == 0 {
                return Ok(End::Rollback(None));
            }
            tx.execute(super::runs::insert_query(run)).await?;
            Ok(End::Commit(Some(Admitted::Yes)))
        })
    }

    async fn reset_schedule_mark(
        &self,
        space: SpaceId,
        variant: &str,
        expected: Millis,
        now: Millis,
    ) -> StoreResult<bool> {
        let space = space.to_string();
        with_retry!(self, "reset_schedule_mark", |tx| {
            let changed = tx
                .execute(
                    sql(
                        "UPDATE schedules SET mark = $1, next_at = NULL, updated_at = $1,
                            revision = revision + 1
                         WHERE space_id = $2 AND variant = $3 AND mark = $4",
                    )
                    .bind(now)
                    .bind(&space)
                    .bind(variant)
                    .bind(expected),
                )
                .await?;
            Ok(End::Commit(changed == 1))
        })
    }
}
