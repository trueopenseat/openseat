//! `space_mail`, `mail_outbox`, `mail_counts` and `users.mail_off`.

use super::{
    SqliteStore, execute, fetch_list, fetch_opt, get, json, map_error, parsed, parsed_opt,
    unmatched, word,
};
use crate::model::{
    EndWrites, Ended, EndedRun, MailCount, MailKind, Millis, NodeId, OUTBOX_PER_SPACE, OutboxRow,
    Run, SpaceMail, User,
};
use crate::notify_body::{run_ended, text, wants_run};
use crate::repo::{MailRepo, StoreError, StoreResult};
use openseat_types::ErrorCode;
use openseat_types::api::hooks::NotifyEvent;
use openseat_types::api::runs::RunState;
use openseat_types::event::Event;
use openseat_types::id::{DeploymentId, MailId, RunId, SpaceId, UserId};
use sqlx::sqlite::SqliteRow;

fn settings_from(row: &SqliteRow) -> StoreResult<SpaceMail> {
    Ok(SpaceMail {
        space_id: parsed(row, "space_id")?,
        variant: get(row, "variant")?,
        created_at: get(row, "created_at")?,
        updated_at: get(row, "updated_at")?,
        revision: get(row, "revision")?,
        on_success: json(row, "on_success")?,
        on_failure: json(row, "on_failure")?,
        set_by: parsed_opt(row, "set_by")?,
    })
}

fn outbox_from(row: &SqliteRow) -> StoreResult<OutboxRow> {
    let run: Option<RunId> = parsed_opt(row, "run_id")?;
    let kind = word(row, "kind", MailKind::parse)?;
    // Every kind but `follow_failed` is about a run.
    if run.is_none() && kind != MailKind::FollowFailed {
        return Err(super::corrupt("run_id", "NULL"));
    }
    Ok(OutboxRow {
        id: parsed(row, "id")?,
        created_at: get(row, "created_at")?,
        space_id: parsed(row, "space_id")?,
        run_id: run,
        variant: get(row, "variant")?,
        deployment_id: parsed_opt(row, "deployment_id")?,
        commit: get(row, "commit_id")?,
        entry: get(row, "entry")?,
        kind,
        attempts: get(row, "attempts")?,
        next_attempt_at: get(row, "next_attempt_at")?,
        version_number: get(row, "version_number")?,
        result: word(row, "result", RunState::parse)?,
        reason: parsed_opt(row, "reason")?,
        started_at: get(row, "started_at")?,
        finished_at: get(row, "finished_at")?,
        done: json(row, "done")?,
        given_up: get(row, "given_up")?,
    })
}

fn count_from((sent, dropped, exempt, follow): (i64, i64, i64, i64)) -> MailCount {
    MailCount {
        sent,
        dropped,
        exempt,
        follow,
    }
}

fn list_text(list: &[String]) -> String {
    serde_json::to_string(list).unwrap_or_else(|_| "[]".to_owned())
}

/// The settings of `variant` of `space`, in the caller's transaction.
async fn settings_of(
    tx: &mut sqlx::SqliteConnection,
    space: SpaceId,
    variant: &str,
) -> StoreResult<Option<SpaceMail>> {
    fetch_opt(
        sqlx::query("SELECT * FROM space_mail WHERE space_id = ? AND variant = ?")
            .bind(space.to_string())
            .bind(variant),
        &mut *tx,
        settings_from,
    )
    .await
}

/// The entries the end of `run` mails for `kind`: those of the list of
/// the run's variant. A variant without settings of its own mails its
/// failures to the `on_failure` list of the default's, and its successes
/// to nobody (C24): the owner hears of a failing variant, and the readers
/// of the default report get no other variant's.
async fn entries_for(
    tx: &mut sqlx::SqliteConnection,
    run: &Run,
    kind: MailKind,
) -> StoreResult<Vec<String>> {
    if let Some(own) = settings_of(tx, run.space_id, &run.variant).await? {
        return Ok(own.list(kind).to_vec());
    }
    if run.variant.is_empty() || kind != MailKind::Failure {
        return Ok(Vec::new());
    }
    Ok(settings_of(tx, run.space_id, "")
        .await?
        .map(|default| default.on_failure)
        .unwrap_or_default())
}

/// Writes one outbox row per entry of the list for `kind` that the run's
/// variant uses ([`entries_for`]), due at `now`, in the caller's
/// transaction, unless the space would then have more than
/// [`OUTBOX_PER_SPACE`] rows waiting; the `owner` entry of a failure is
/// written all the same. Returns how many rows were not written for that.
async fn enqueue(
    tx: &mut sqlx::SqliteConnection,
    run: &Run,
    kind: MailKind,
    now: Millis,
) -> StoreResult<usize> {
    let entries = entries_for(tx, run, kind).await?;
    if entries.is_empty() {
        return Ok(0);
    }
    let waiting: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mail_outbox WHERE space_id = ?")
        .bind(run.space_id.to_string())
        .fetch_one(&mut *tx)
        .await
        .map_err(map_error)?;
    // The owner's failure mail is outside the cap: rows that others'
    // lists pile up while no mail goes out must not silence it. It is one
    // row per failed run, and bounded per hour when it is sent.
    let outside = |entry: &String| matches!(kind, MailKind::Failure) && entry == "owner";
    let capped = entries.iter().filter(|e| !outside(e)).count();
    let over = waiting + i64::try_from(capped).unwrap_or(i64::MAX) > OUTBOX_PER_SPACE;
    for entry in &entries {
        if over && !outside(entry) {
            continue;
        }
        execute(
            sqlx::query(
                "INSERT INTO mail_outbox (id, created_at, space_id, run_id, deployment_id, entry,
                    kind, attempts, next_attempt_at, version_number, result, reason, started_at,
                    finished_at, done, given_up, variant)
                 VALUES (?, ?, ?, ?, NULL, ?, ?, 0, ?, ?, ?, ?, ?, ?, '[]', 0, ?)",
            )
            .bind(MailId::new().to_string())
            .bind(now)
            .bind(run.space_id.to_string())
            .bind(run.id.to_string())
            .bind(entry.clone())
            .bind(kind.as_str())
            .bind(now)
            .bind(run.version_number)
            .bind(run.state.as_str())
            .bind(run.reason.map(|c| c.as_str()))
            .bind(run.started_at)
            .bind(run.finished_at)
            .bind(&run.variant),
            &mut *tx,
        )
        .await?;
    }
    Ok(if over { capped } else { 0 })
}

impl SqliteStore {
    /// Records the end of a run, its retry and its mail rows in one
    /// transaction. With `holder`, only while the row names that member
    /// (C83): a row that names another answers [`Ended::NotMine`].
    async fn end(
        &self,
        run: &Run,
        expected: RunState,
        writes: &EndWrites,
        holder: Option<&NodeId>,
        event: Option<&Event>,
    ) -> StoreResult<Ended> {
        use sqlx::Acquire;
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let query = match holder {
            None => super::runs::update_query(run, expected),
            Some(holder) => super::runs::update_as_query(run, expected, holder),
        };
        let changed = execute(query, &mut *tx).await?;
        let read = || sqlx::query("SELECT * FROM runs WHERE id = ?").bind(run.id.to_string());
        if changed == 0 {
            let stored = fetch_opt(read(), &mut *tx, super::runs::run_from).await?;
            if let (Some(stored), Some(holder)) = (&stored, holder)
                && stored.node_id != holder.as_str()
            {
                return Ok(Ended::NotMine);
            }
            return Err(unmatched(stored));
        }
        let stored = fetch_opt(read(), &mut *tx, super::runs::run_from)
            .await?
            .ok_or(StoreError::NotFound)?;
        if let Some(unit) = &writes.unit {
            super::runs::put_stray(&mut tx, unit, stored.updated_at).await?;
        }
        // The retry, under a savepoint: if it cannot be stored, the end
        // and the mail are all the same.
        let mut retry = None;
        if let Some(wanted) = &writes.retry {
            let mut savepoint = tx.begin().await.map_err(map_error)?;
            let inserted = execute(super::runs::insert_query(wanted), &mut *savepoint).await;
            if matches!(inserted, Ok(1..)) {
                savepoint.commit().await.map_err(map_error)?;
                retry = Some(wanted.clone());
            } else {
                savepoint.rollback().await.map_err(map_error)?;
            }
        }
        let mut unwritten = 0;
        if retry.is_none()
            && let Some(kind) = writes.mail
        {
            unwritten = enqueue(&mut tx, &stored, kind, stored.updated_at).await?;
        }
        // The notification of the same end, in the same transaction (C14,
        // C15): not for a run that is tried again.
        let mut notify_dropped = Vec::new();
        if retry.is_none()
            && let Some(facts) = &writes.notify
        {
            let enqueued = super::notify::enqueue_made_in(
                &mut tx,
                stored.space_id,
                NotifyEvent::RunEnded.as_str(),
                stored.updated_at,
                &facts.caps,
                |notify, delivery| {
                    wants_run(notify.on, stored.state)
                        .then(|| text(&run_ended(delivery, facts, &stored)))
                },
            )
            .await?;
            notify_dropped = enqueued.dropped;
        }
        if let Some(event) = event
            && let Some(space) = event.space_id
        {
            // The same transaction as the end (C133(3)). A repeat of this
            // id stores nothing.
            execute(
                sqlx::query(
                    "INSERT INTO events (id, created_at, space_id, actor_id, kind, reason,
                        detail, source_addr)
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?)
                     ON CONFLICT (id) DO NOTHING",
                )
                .bind(event.id.to_string())
                .bind(event.created_at)
                .bind(space.to_string())
                .bind(event.actor_id.map(|actor| actor.to_string()))
                .bind(&event.kind)
                .bind(event.reason.map(|reason| reason.as_str()))
                .bind(event.detail.to_string())
                .bind(event.source_addr.map(|addr| addr.to_string())),
                &mut *tx,
            )
            .await?;
        }
        tx.commit().await.map_err(map_error)?;
        Ok(Ended::Yes(EndedRun {
            run: stored,
            retry,
            unwritten,
            notify_dropped,
        }))
    }
}

impl MailRepo for SqliteStore {
    async fn variant_mail_settings(
        &self,
        space: SpaceId,
        variant: &str,
    ) -> StoreResult<Option<SpaceMail>> {
        fetch_opt(
            sqlx::query("SELECT * FROM space_mail WHERE space_id = ? AND variant = ?")
                .bind(space.to_string())
                .bind(variant),
            &self.readers,
            settings_from,
        )
        .await
    }

    async fn put_mail_settings(
        &self,
        settings: &SpaceMail,
        expected: i64,
    ) -> StoreResult<Option<SpaceMail>> {
        let id = settings.space_id.to_string();
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        super::spaces::refuse_elsewhere(&mut tx, &id).await?;
        let exists: Option<String> = sqlx::query_scalar("SELECT id FROM spaces WHERE id = ?")
            .bind(&id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_error)?;
        if exists.is_none() {
            return Err(StoreError::NotFound);
        }
        let variant = settings.variant.as_str();
        let current: Option<i64> = sqlx::query_scalar(
            "SELECT revision FROM space_mail WHERE space_id = ? AND variant = ?",
        )
        .bind(&id)
        .bind(variant)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_error)?;
        if current.unwrap_or(0) != expected {
            return Err(StoreError::Conflict);
        }
        if settings.on_success.is_empty() && settings.on_failure.is_empty() {
            execute(
                sqlx::query("DELETE FROM space_mail WHERE space_id = ? AND variant = ?")
                    .bind(&id)
                    .bind(variant),
                &mut *tx,
            )
            .await?;
            tx.commit().await.map_err(map_error)?;
            return Ok(None);
        }
        execute(
            sqlx::query(
                "INSERT INTO space_mail (space_id, variant, created_at, updated_at, revision,
                    on_success, on_failure, set_by)
                 VALUES (?, ?, ?, ?, 1, ?, ?, ?)
                 ON CONFLICT (space_id, variant) DO UPDATE SET updated_at = excluded.updated_at,
                    revision = space_mail.revision + 1, on_success = excluded.on_success,
                    on_failure = excluded.on_failure, set_by = excluded.set_by",
            )
            .bind(&id)
            .bind(variant)
            .bind(settings.created_at)
            .bind(settings.updated_at)
            .bind(list_text(&settings.on_success))
            .bind(list_text(&settings.on_failure))
            .bind(settings.set_by.map(|u| u.to_string())),
            &mut *tx,
        )
        .await?;
        let stored = fetch_opt(
            sqlx::query("SELECT * FROM space_mail WHERE space_id = ? AND variant = ?")
                .bind(&id)
                .bind(variant),
            &mut *tx,
            settings_from,
        )
        .await?;
        tx.commit().await.map_err(map_error)?;
        Ok(stored)
    }

    async fn end_run(
        &self,
        run: &Run,
        expected: RunState,
        writes: &EndWrites,
    ) -> StoreResult<EndedRun> {
        match self.end(run, expected, writes, None, None).await? {
            Ended::Yes(ended) => Ok(ended),
            // Only a write with a holder is answered so.
            Ended::NotMine => Err(StoreError::Conflict),
        }
    }

    async fn end_run_as(
        &self,
        run: &Run,
        writes: &EndWrites,
        node: &NodeId,
        event: Option<&Event>,
    ) -> StoreResult<Ended> {
        self.end(run, RunState::Running, writes, Some(node), event)
            .await
    }

    async fn enqueue_follow_mail(
        &self,
        space: SpaceId,
        owner: UserId,
        commit: &str,
        reason: ErrorCode,
        deployment: Option<DeploymentId>,
        now: Millis,
    ) -> StoreResult<()> {
        execute(
            sqlx::query(
                "INSERT INTO mail_outbox (id, created_at, space_id, run_id, deployment_id, entry,
                    kind, attempts, next_attempt_at, version_number, result, reason, started_at,
                    finished_at, done, given_up, commit_id)
                 VALUES (?, ?, ?, NULL, ?, ?, ?, 0, ?, 0, ?, ?, NULL, ?, '[]', 0, ?)",
            )
            .bind(MailId::new().to_string())
            .bind(now)
            .bind(space.to_string())
            .bind(deployment.map(|d| d.to_string()))
            .bind(owner.to_string())
            .bind(MailKind::FollowFailed.as_str())
            .bind(now)
            .bind(RunState::Failed.as_str())
            .bind(reason.as_str())
            .bind(now)
            .bind(commit),
            &self.writer,
        )
        .await?;
        Ok(())
    }

    async fn due_mail(&self, now: Millis, limit: u32) -> StoreResult<Vec<OutboxRow>> {
        fetch_list(
            sqlx::query("SELECT * FROM mail_outbox WHERE next_attempt_at <= ? ORDER BY id LIMIT ?")
                .bind(now)
                .bind(limit),
            &self.readers,
            outbox_from,
        )
        .await
    }

    async fn mail_of_run(&self, run: RunId) -> StoreResult<Vec<OutboxRow>> {
        fetch_list(
            sqlx::query("SELECT * FROM mail_outbox WHERE run_id = ? ORDER BY id")
                .bind(run.to_string()),
            &self.readers,
            outbox_from,
        )
        .await
    }

    async fn mark_mail_done(&self, run: RunId, done: &[String], given_up: i64) -> StoreResult<()> {
        execute(
            sqlx::query("UPDATE mail_outbox SET done = ?, given_up = ? WHERE run_id = ?")
                .bind(list_text(done))
                .bind(given_up)
                .bind(run.to_string()),
            &self.writer,
        )
        .await
        .map(|_| ())
    }

    async fn delete_mail(&self, ids: &[MailId]) -> StoreResult<()> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        for id in ids {
            execute(
                sqlx::query("DELETE FROM mail_outbox WHERE id = ?").bind(id.to_string()),
                &mut *tx,
            )
            .await?;
        }
        tx.commit().await.map_err(map_error)
    }

    async fn postpone_mail(
        &self,
        ids: &[MailId],
        attempts: i64,
        next_attempt_at: Millis,
        done: &[String],
        given_up: i64,
    ) -> StoreResult<()> {
        let done = list_text(done);
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        for id in ids {
            execute(
                sqlx::query(
                    "UPDATE mail_outbox SET attempts = ?, next_attempt_at = ?, done = ?,
                        given_up = ?
                     WHERE id = ?",
                )
                .bind(attempts)
                .bind(next_attempt_at)
                .bind(&done)
                .bind(given_up)
                .bind(id.to_string()),
                &mut *tx,
            )
            .await?;
        }
        tx.commit().await.map_err(map_error)
    }

    async fn mail_count(&self, space: Option<SpaceId>, hour: Millis) -> StoreResult<MailCount> {
        let row: Option<(i64, i64, i64, i64)> = sqlx::query_as(
            "SELECT sent, dropped, exempt, follow FROM mail_counts WHERE space_id IS ? AND hour = ?",
        )
        .bind(space.map(|s| s.to_string()))
        .bind(hour)
        .fetch_optional(&self.readers)
        .await
        .map_err(map_error)?;
        Ok(row.map_or_else(MailCount::default, count_from))
    }

    async fn add_mail_count(
        &self,
        space: Option<SpaceId>,
        hour: Millis,
        add: MailCount,
    ) -> StoreResult<MailCount> {
        let space = space.map(|s| s.to_string());
        // A transaction on the one writer: the read and the write cannot
        // be split by another. NULL is never equal to NULL in a unique
        // key, so the Hub's row is found by `IS`, not by the key.
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let before: Option<(i64, i64, i64, i64)> = sqlx::query_as(
            "SELECT sent, dropped, exempt, follow FROM mail_counts WHERE space_id IS ? AND hour = ?",
        )
        .bind(&space)
        .bind(hour)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_error)?;
        match before {
            Some(_) => {
                execute(
                    sqlx::query(
                        "UPDATE mail_counts SET sent = sent + ?, dropped = dropped + ?,
                            exempt = exempt + ?, follow = follow + ?
                         WHERE space_id IS ? AND hour = ?",
                    )
                    .bind(add.sent)
                    .bind(add.dropped)
                    .bind(add.exempt)
                    .bind(add.follow)
                    .bind(&space)
                    .bind(hour),
                    &mut *tx,
                )
                .await?;
            }
            None => {
                execute(
                    sqlx::query(
                        "INSERT INTO mail_counts (space_id, hour, sent, dropped, exempt, follow)
                         VALUES (?, ?, ?, ?, ?, ?)",
                    )
                    .bind(&space)
                    .bind(hour)
                    .bind(add.sent)
                    .bind(add.dropped)
                    .bind(add.exempt)
                    .bind(add.follow),
                    &mut *tx,
                )
                .await?;
            }
        }
        tx.commit().await.map_err(map_error)?;
        Ok(before.map_or_else(MailCount::default, count_from))
    }

    async fn delete_mail_counts_before(&self, hour: Millis) -> StoreResult<u64> {
        execute(
            sqlx::query("DELETE FROM mail_counts WHERE hour < ?").bind(hour),
            &self.writer,
        )
        .await
    }

    async fn set_mail_off(&self, user: UserId, off: bool, now: Millis) -> StoreResult<User> {
        let id = user.to_string();
        execute(
            sqlx::query(
                "UPDATE users SET mail_off = ?, updated_at = ?, revision = revision + 1
                 WHERE id = ? AND mail_off <> ?",
            )
            .bind(off)
            .bind(now)
            .bind(&id)
            .bind(off),
            &self.writer,
        )
        .await?;
        self.user_on(&self.writer, user)
            .await?
            .ok_or(StoreError::NotFound)
    }
}
