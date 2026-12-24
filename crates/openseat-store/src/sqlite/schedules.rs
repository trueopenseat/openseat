//! `schedules`: the mark and the pause of each schedule, kept beside the
//! space's settings that hold its fields.

use super::{SqliteStore, execute, fetch_list, fetch_opt, get, map_error, parsed, parsed_opt};
use crate::model::{Admitted, Firing, Millis, Run, RunGate, ScheduleRow, Space};
use crate::repo::{ScheduleRepo, StoreResult};
use openseat_types::id::SpaceId;
use sqlx::sqlite::SqliteRow;

fn schedule_from(row: &SqliteRow) -> StoreResult<ScheduleRow> {
    let paused: i64 = get(row, "paused")?;
    Ok(ScheduleRow {
        space_id: parsed(row, "space_id")?,
        variant: get(row, "variant")?,
        created_at: get(row, "created_at")?,
        updated_at: get(row, "updated_at")?,
        revision: get(row, "revision")?,
        key: get(row, "key")?,
        mark: get(row, "mark")?,
        paused: paused != 0,
        last_fired_at: get(row, "last_fired_at")?,
        last_run_id: parsed_opt(row, "last_run_id")?,
        next_at: get(row, "next_at")?,
    })
}

/// Makes the schedules' rows follow the settings just written for
/// `space`, in the caller's transaction: the default's, from `[job]`, and
/// one per variant whose settings hold a schedule (stage 3d). A row is
/// created with `mark` at the time of the write when the settings first
/// hold its schedule, `mark` moved to that time when the fields or the
/// zone changed, but never back, and deleted when they hold none; the row
/// of a variant that left the settings is deleted too, so that one that
/// comes back starts afresh, not paused.
/// `paused` and the last firing stay as they were. `next_at` is worked
/// out again by the scheduler after a change of the fields or the zone.
pub(super) async fn sync_schedule(
    tx: &mut sqlx::SqliteConnection,
    space: &Space,
) -> StoreResult<()> {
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
    let stored: Vec<String> =
        sqlx::query_scalar("SELECT variant FROM schedules WHERE space_id = ?")
            .bind(&id)
            .fetch_all(&mut *tx)
            .await
            .map_err(map_error)?;
    for variant in stored {
        if !wanted.iter().any(|(name, _)| *name == variant) {
            execute(
                sqlx::query("DELETE FROM schedules WHERE space_id = ? AND variant = ?")
                    .bind(&id)
                    .bind(variant),
                &mut *tx,
            )
            .await?;
        }
    }
    for (variant, key) in wanted {
        execute(
            sqlx::query(
                "INSERT INTO schedules (space_id, variant, created_at, updated_at, revision, key,
                    mark, paused)
                 VALUES (?, ?, ?, ?, 1, ?, ?, 0)
                 ON CONFLICT (space_id, variant) DO UPDATE SET
                    mark = MAX(schedules.mark, excluded.mark), key = excluded.key,
                    next_at = NULL,
                    updated_at = excluded.updated_at, revision = revision + 1
                 WHERE schedules.key <> excluded.key",
            )
            .bind(&id)
            .bind(variant)
            .bind(space.updated_at)
            .bind(space.updated_at)
            .bind(key)
            .bind(space.updated_at),
            &mut *tx,
        )
        .await?;
    }
    Ok(())
}

impl ScheduleRepo for SqliteStore {
    async fn variant_schedule(
        &self,
        space: SpaceId,
        variant: &str,
    ) -> StoreResult<Option<ScheduleRow>> {
        fetch_opt(
            sqlx::query("SELECT * FROM schedules WHERE space_id = ? AND variant = ?")
                .bind(space.to_string())
                .bind(variant),
            &self.readers,
            schedule_from,
        )
        .await
    }

    async fn space_schedules(&self, space: SpaceId) -> StoreResult<Vec<ScheduleRow>> {
        fetch_list(
            sqlx::query("SELECT * FROM schedules WHERE space_id = ? ORDER BY variant")
                .bind(space.to_string()),
            &self.readers,
            schedule_from,
        )
        .await
    }

    async fn list_schedules(&self) -> StoreResult<Vec<ScheduleRow>> {
        fetch_list(
            sqlx::query("SELECT * FROM schedules ORDER BY space_id, variant"),
            &self.readers,
            schedule_from,
        )
        .await
    }

    async fn due_schedules(
        &self,
        now: Millis,
        mark_above: Millis,
    ) -> StoreResult<Vec<ScheduleRow>> {
        fetch_list(
            sqlx::query(
                "SELECT * FROM schedules
                 WHERE next_at IS NULL OR next_at <= ? OR mark > ?
                 ORDER BY space_id, variant",
            )
            .bind(now)
            .bind(mark_above),
            &self.readers,
            schedule_from,
        )
        .await
    }

    async fn forget_schedule_nexts(&self) -> StoreResult<()> {
        execute(
            sqlx::query("UPDATE schedules SET next_at = NULL WHERE next_at IS NOT NULL"),
            &self.writer,
        )
        .await?;
        Ok(())
    }

    async fn set_schedule_next(
        &self,
        space: SpaceId,
        variant: &str,
        revision: i64,
        next_at: Millis,
    ) -> StoreResult<bool> {
        let changed = execute(
            sqlx::query(
                "UPDATE schedules SET next_at = ?
                 WHERE space_id = ? AND variant = ? AND revision = ?",
            )
            .bind(next_at)
            .bind(space.to_string())
            .bind(variant)
            .bind(revision),
            &self.writer,
        )
        .await?;
        Ok(changed == 1)
    }

    async fn set_schedule_paused(
        &self,
        space: SpaceId,
        variant: &str,
        paused: bool,
        now: Millis,
    ) -> StoreResult<Option<ScheduleRow>> {
        self.refuse_elsewhere(space).await?;
        execute(
            sqlx::query(
                "UPDATE schedules SET paused = ?, updated_at = ?, revision = revision + 1,
                    mark = CASE WHEN ? THEN mark ELSE MAX(mark, ?) END,
                    next_at = CASE WHEN ? THEN next_at ELSE NULL END
                 WHERE space_id = ? AND variant = ? AND paused <> ?",
            )
            .bind(i64::from(paused))
            .bind(now)
            .bind(paused)
            .bind(now)
            .bind(paused)
            .bind(space.to_string())
            .bind(variant)
            .bind(i64::from(paused)),
            &self.writer,
        )
        .await?;
        fetch_opt(
            sqlx::query("SELECT * FROM schedules WHERE space_id = ? AND variant = ?")
                .bind(space.to_string())
                .bind(variant),
            &self.writer,
            schedule_from,
        )
        .await
    }

    async fn fire_schedule(
        &self,
        space: SpaceId,
        firing: &Firing,
        run: Option<&Run>,
        now: Millis,
    ) -> StoreResult<bool> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let moved = execute(
            sqlx::query(
                "UPDATE schedules SET mark = ?, next_at = ?, updated_at = ?,
                    revision = revision + 1,
                    last_fired_at = CASE WHEN ? THEN ? ELSE last_fired_at END,
                    last_run_id = CASE WHEN ? THEN ? ELSE last_run_id END
                 WHERE space_id = ? AND variant = ? AND key = ? AND mark < ?
                    AND (? OR paused = 0)",
            )
            .bind(firing.at)
            .bind(firing.next_at)
            .bind(now)
            .bind(run.is_some())
            .bind(firing.at)
            .bind(run.is_some())
            .bind(run.map(|r| r.id.to_string()))
            .bind(space.to_string())
            .bind(&firing.variant)
            .bind(&firing.key)
            .bind(firing.at)
            // A run does not start for a schedule paused since the look
            // read it; the next look moves the mark without one.
            .bind(run.is_none()),
            &mut *tx,
        )
        .await?;
        if moved == 0 {
            // Dealt with already, or the schedule is gone: nothing is
            // written.
            return Ok(false);
        }
        if let Some(run) = run {
            execute(super::runs::insert_query(run), &mut *tx).await?;
        }
        tx.commit().await.map_err(map_error)?;
        Ok(true)
    }

    async fn fire_run(
        &self,
        space: SpaceId,
        firing: &Firing,
        run: &Run,
        gate: RunGate,
        now: Millis,
    ) -> StoreResult<Option<Admitted>> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        // The gate is asked before the firing's row is touched, as a
        // request's is: a firing that the gate refuses moves no mark.
        match super::runs::admitted(&mut tx, run, gate).await? {
            Admitted::Yes => {}
            refused => return Ok(Some(refused)),
        }
        let moved = execute(
            sqlx::query(
                "UPDATE schedules SET mark = ?, next_at = ?, updated_at = ?,
                    revision = revision + 1, last_fired_at = ?, last_run_id = ?
                 WHERE space_id = ? AND variant = ? AND key = ? AND mark < ?
                    AND paused = 0",
            )
            .bind(firing.at)
            .bind(firing.next_at)
            .bind(now)
            .bind(firing.at)
            .bind(run.id.to_string())
            .bind(space.to_string())
            .bind(&firing.variant)
            .bind(&firing.key)
            .bind(firing.at),
            &mut *tx,
        )
        .await?;
        if moved == 0 {
            return Ok(None);
        }
        execute(super::runs::insert_query(run), &mut *tx).await?;
        tx.commit().await.map_err(map_error)?;
        Ok(Some(Admitted::Yes))
    }

    async fn reset_schedule_mark(
        &self,
        space: SpaceId,
        variant: &str,
        expected: Millis,
        now: Millis,
    ) -> StoreResult<bool> {
        let changed = execute(
            sqlx::query(
                "UPDATE schedules SET mark = ?, next_at = NULL, updated_at = ?,
                    revision = revision + 1
                 WHERE space_id = ? AND variant = ? AND mark = ?",
            )
            .bind(now)
            .bind(now)
            .bind(space.to_string())
            .bind(variant)
            .bind(expected),
            &self.writer,
        )
        .await?;
        Ok(changed == 1)
    }
}
