//! `space_mail`, `mail_outbox`, `mail_counts` and `users.mail_off`.

use super::spaces::{LOCK_SPACE, space_exists};
use super::tx::{End, Tx, TxError, TxResult};
use super::{PgStore, corrupt, get, json, parsed, parsed_opt, sql, unmatched, word};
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
use sqlx::postgres::PgRow;

const SETTINGS: &str = "SELECT * FROM space_mail WHERE space_id = $1 AND variant = $2";

fn settings_from(row: &PgRow) -> StoreResult<SpaceMail> {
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

fn outbox_from(row: &PgRow) -> StoreResult<OutboxRow> {
    let run: Option<RunId> = parsed_opt(row, "run_id")?;
    let kind = word(row, "kind", MailKind::parse)?;
    // Every kind but `follow_failed` is about a run.
    if run.is_none() && kind != MailKind::FollowFailed {
        return Err(corrupt("run_id"));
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

fn count_from(row: &PgRow) -> StoreResult<MailCount> {
    Ok(MailCount {
        sent: get(row, "sent")?,
        dropped: get(row, "dropped")?,
        exempt: get(row, "exempt")?,
        follow: get(row, "follow")?,
    })
}

fn list_text(list: &[String]) -> String {
    serde_json::to_string(list).unwrap_or_else(|_| "[]".to_owned())
}

/// The settings of `variant` of `space`, in the caller's transaction.
async fn settings_of(
    tx: &mut Tx<'_>,
    space: SpaceId,
    variant: &str,
) -> TxResult<Option<SpaceMail>> {
    tx.optional(
        sql(SETTINGS)
            .bind(space.to_string())
            .bind(variant.to_owned()),
        settings_from,
    )
    .await
}

/// The entries the end of `run` mails for `kind`, as on SQLite: those of
/// the list of the run's variant; a variant without settings of its own
/// mails its failures to the `on_failure` list of the default's, and its
/// successes to nobody (C24).
async fn entries_for(tx: &mut Tx<'_>, run: &Run, kind: MailKind) -> TxResult<Vec<String>> {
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
/// variant uses, due at `now`, unless the space would then have more than
/// [`OUTBOX_PER_SPACE`] rows waiting; the `owner` entry of a failure is
/// written all the same. Returns how many rows were not written for that.
///
/// The count is read without the space's guard: ends of runs of one space
/// at once may each pass the cap by their own rows. The cap is soft on
/// Postgres, as the plan states for `end_run`.
async fn enqueue(tx: &mut Tx<'_>, run: &Run, kind: MailKind, now: Millis) -> TxResult<usize> {
    let entries = entries_for(tx, run, kind).await?;
    if entries.is_empty() {
        return Ok(0);
    }
    let waiting = tx
        .one(
            sql("SELECT COUNT(*) AS waiting FROM mail_outbox WHERE space_id = $1")
                .bind(run.space_id.to_string()),
            |r| get::<i64, _>(r, "waiting"),
        )
        .await?;
    // The owner's failure mail is outside the cap: rows that others'
    // lists pile up while no mail goes out must not silence it.
    let outside = |entry: &String| matches!(kind, MailKind::Failure) && entry == "owner";
    let capped = entries.iter().filter(|e| !outside(e)).count();
    let over = waiting + i64::try_from(capped).unwrap_or(i64::MAX) > OUTBOX_PER_SPACE;
    for entry in &entries {
        if over && !outside(entry) {
            continue;
        }
        tx.execute(
            sql(
                "INSERT INTO mail_outbox (id, created_at, space_id, run_id, deployment_id, entry,
                    kind, attempts, next_attempt_at, version_number, result, reason, started_at,
                    finished_at, done, given_up, variant)
                 VALUES ($1, $2, $3, $4, NULL, $5, $6, 0, $2, $7, $8, $9, $10, $11, '[]', 0, $12)",
            )
            .bind(MailId::new().to_string())
            .bind(now)
            .bind(run.space_id.to_string())
            .bind(run.id.to_string())
            .bind(entry.clone())
            .bind(kind.as_str())
            .bind(run.version_number)
            .bind(run.state.as_str())
            .bind(run.reason.map(|c| c.as_str()))
            .bind(run.started_at)
            .bind(run.finished_at)
            .bind(run.variant.clone()),
        )
        .await?;
    }
    Ok(if over { capped } else { 0 })
}

impl PgStore {
    /// Records the end of a run, its retry and its mail rows in one
    /// transaction. With `holder`, only while the row names that member
    /// (C83): a row that names another answers [`Ended::NotMine`].
    async fn end(
        &self,
        method: &'static str,
        run: &Run,
        expected: RunState,
        writes: &EndWrites,
        holder: Option<&NodeId>,
        event: Option<&Event>,
    ) -> StoreResult<Ended> {
        with_retry!(self, method, |tx| {
            // The run's compare-and-set first: it locks the run's row.
            let query = match holder {
                None => super::runs::update_query(run, expected),
                Some(holder) => super::runs::update_as_query(run, expected, holder),
            };
            let Some(stored) = tx.optional(query, super::runs::run_from).await? else {
                let stored = tx
                    .optional(
                        sql("SELECT * FROM runs WHERE id = $1").bind(run.id.to_string()),
                        super::runs::run_from,
                    )
                    .await?;
                if let (Some(stored), Some(holder)) = (&stored, holder)
                    && stored.node_id != holder.as_str()
                {
                    return Ok(End::Rollback(Ended::NotMine));
                }
                return Err(unmatched(stored).into());
            };
            if let Some(unit) = &writes.unit {
                super::runs::put_stray(tx, unit, stored.updated_at).await?;
            }
            // The retry, under a savepoint: if it cannot be stored, the end
            // and the mail are all the same, as on SQLite. Every answer of
            // the store is swallowed, a refused key as much as any other:
            // the caller retries a run's end while the process runs (C41),
            // and an error that comes again each time would keep the run
            // `running` for ever. Only a failure that runs the whole
            // transaction again (a serialization failure, a deadlock, a lost
            // connection) is passed on.
            let mut retry = None;
            if let Some(wanted) = &writes.retry {
                tx.execute(sql("SAVEPOINT retry")).await?;
                match tx.execute(super::runs::insert_query(wanted)).await {
                    Ok(1..) => {
                        tx.execute(sql("RELEASE SAVEPOINT retry")).await?;
                        retry = Some(wanted.clone());
                    }
                    Ok(0) => {
                        tx.execute(sql("ROLLBACK TO SAVEPOINT retry")).await?;
                    }
                    Err(TxError::Store(e)) => {
                        tracing::warn!(
                            run = %run.id,
                            error = %e,
                            "the retry of a run could not be stored; the run ends without one"
                        );
                        tx.execute(sql("ROLLBACK TO SAVEPOINT retry")).await?;
                    }
                    Err(e) => return Err(e),
                }
            }
            let mut unwritten = 0;
            if retry.is_none()
                && let Some(kind) = writes.mail
            {
                unwritten = enqueue(tx, &stored, kind, stored.updated_at).await?;
            }
            // The notification of the same end, in the same transaction
            // (C14, C15): not for a run that is tried again. The caps are
            // counted without a lock of the space, as the mail outbox's
            // are: concurrent ends of one space may pass a cap by their
            // number (webhooks, §10).
            let mut notify_dropped = Vec::new();
            if retry.is_none()
                && let Some(facts) = &writes.notify
            {
                let enqueued = super::notify::enqueue_made_in(
                    tx,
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
                // The same transaction as the end (C133(3)). A repeat of
                // this id stores nothing.
                tx.execute(
                    sql(
                        "INSERT INTO events (id, created_at, space_id, actor_id, kind, reason,
                            detail, source_addr)
                         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
                         ON CONFLICT (id) DO NOTHING",
                    )
                    .bind(event.id.to_string())
                    .bind(event.created_at)
                    .bind(space.to_string())
                    .bind(event.actor_id.map(|actor| actor.to_string()))
                    .bind(&event.kind)
                    .bind(event.reason.map(|reason| reason.as_str().to_owned()))
                    .bind(event.detail.to_string())
                    .bind(event.source_addr.map(|addr| addr.to_string())),
                )
                .await?;
            }
            Ok(End::Commit(Ended::Yes(EndedRun {
                run: stored,
                retry,
                unwritten,
                notify_dropped,
            })))
        })
    }
}

impl MailRepo for PgStore {
    async fn variant_mail_settings(
        &self,
        space: SpaceId,
        variant: &str,
    ) -> StoreResult<Option<SpaceMail>> {
        self.fetch_opt(
            sql(SETTINGS).bind(space.to_string()).bind(variant),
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
        let variant = settings.variant.as_str();
        with_retry!(self, "put_mail_settings", |tx| {
            // The revision compared is that of a row that may not exist:
            // two first writes at once would both see none.
            tx.guard_known(sql(LOCK_SPACE).bind(&id)).await?;
            if !space_exists(tx, &id).await? {
                return Err(StoreError::NotFound.into());
            }
            let current = tx
                .optional(
                    sql("SELECT revision FROM space_mail WHERE space_id = $1 AND variant = $2")
                        .bind(&id)
                        .bind(variant),
                    |r| get::<i64, _>(r, "revision"),
                )
                .await?;
            if current.unwrap_or(0) != expected {
                return Err(StoreError::Conflict.into());
            }
            if settings.on_success.is_empty() && settings.on_failure.is_empty() {
                tx.execute(
                    sql("DELETE FROM space_mail WHERE space_id = $1 AND variant = $2")
                        .bind(&id)
                        .bind(variant),
                )
                .await?;
                return Ok(End::Commit(None));
            }
            let stored = tx
                .optional(
                    sql(
                        "INSERT INTO space_mail (space_id, variant, created_at, updated_at,
                            revision, on_success, on_failure, set_by)
                         VALUES ($1, $2, $3, $4, 1, $5, $6, $7)
                         ON CONFLICT (space_id, variant) DO UPDATE SET
                            updated_at = EXCLUDED.updated_at,
                            revision = space_mail.revision + 1,
                            on_success = EXCLUDED.on_success,
                            on_failure = EXCLUDED.on_failure, set_by = EXCLUDED.set_by
                         RETURNING *",
                    )
                    .bind(&id)
                    .bind(variant)
                    .bind(settings.created_at)
                    .bind(settings.updated_at)
                    .bind(list_text(&settings.on_success))
                    .bind(list_text(&settings.on_failure))
                    .bind(settings.set_by.map(|u| u.to_string())),
                    settings_from,
                )
                .await?;
            Ok(End::Commit(stored))
        })
    }

    async fn end_run(
        &self,
        run: &Run,
        expected: RunState,
        writes: &EndWrites,
    ) -> StoreResult<EndedRun> {
        match self
            .end("end_run", run, expected, writes, None, None)
            .await?
        {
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
        self.end(
            "end_run_as",
            run,
            RunState::Running,
            writes,
            Some(node),
            event,
        )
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
        with_retry!(self, "enqueue_follow_mail", |tx| {
            tx.execute(
                sql(
                    "INSERT INTO mail_outbox (id, created_at, space_id, run_id, deployment_id,
                        entry, kind, attempts, next_attempt_at, version_number, result, reason,
                        started_at, finished_at, done, given_up, commit_id)
                     VALUES ($1, $2, $3, NULL, $4, $5, $6, 0, $2, 0, $7, $8, NULL, $2, '[]', 0,
                        $9)",
                )
                .bind(MailId::new().to_string())
                .bind(now)
                .bind(space.to_string())
                .bind(deployment.map(|d| d.to_string()))
                .bind(owner.to_string())
                .bind(MailKind::FollowFailed.as_str())
                .bind(RunState::Failed.as_str())
                .bind(reason.as_str())
                .bind(commit),
            )
            .await?;
            Ok(End::Commit(()))
        })
    }

    async fn due_mail(&self, now: Millis, limit: u32) -> StoreResult<Vec<OutboxRow>> {
        self.fetch_list(
            sql("SELECT * FROM mail_outbox WHERE next_attempt_at <= $1 ORDER BY id LIMIT $2")
                .bind(now)
                .bind(i64::from(limit)),
            outbox_from,
        )
        .await
    }

    async fn mail_of_run(&self, run: RunId) -> StoreResult<Vec<OutboxRow>> {
        self.fetch_list(
            sql("SELECT * FROM mail_outbox WHERE run_id = $1 ORDER BY id").bind(run.to_string()),
            outbox_from,
        )
        .await
    }

    async fn mark_mail_done(&self, run: RunId, done: &[String], given_up: i64) -> StoreResult<()> {
        let done = list_text(done);
        with_retry!(self, "mark_mail_done", |tx| {
            tx.execute(
                sql("UPDATE mail_outbox SET done = $1, given_up = $2 WHERE run_id = $3")
                    .bind(&done)
                    .bind(given_up)
                    .bind(run.to_string()),
            )
            .await?;
            Ok(End::Commit(()))
        })
    }

    async fn delete_mail(&self, ids: &[MailId]) -> StoreResult<()> {
        let ids = super::accounts::texts(ids);
        with_retry!(self, "delete_mail", |tx| {
            tx.execute(sql("DELETE FROM mail_outbox WHERE id = ANY($1)").bind(&ids))
                .await?;
            Ok(End::Commit(()))
        })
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
        let ids = super::accounts::texts(ids);
        with_retry!(self, "postpone_mail", |tx| {
            tx.execute(
                sql(
                    "UPDATE mail_outbox SET attempts = $1, next_attempt_at = $2, done = $3,
                        given_up = $4
                     WHERE id = ANY($5)",
                )
                .bind(attempts)
                .bind(next_attempt_at)
                .bind(&done)
                .bind(given_up)
                .bind(&ids),
            )
            .await?;
            Ok(End::Commit(()))
        })
    }

    async fn mail_count(&self, space: Option<SpaceId>, hour: Millis) -> StoreResult<MailCount> {
        Ok(self
            .fetch_opt(
                sql("SELECT sent, dropped, exempt, follow FROM mail_counts
                     WHERE space_id IS NOT DISTINCT FROM $1::text AND hour = $2")
                .bind(space.map(|s| s.to_string()))
                .bind(hour),
                count_from,
            )
            .await?
            .unwrap_or_default())
    }

    async fn add_mail_count(
        &self,
        space: Option<SpaceId>,
        hour: Millis,
        add: MailCount,
    ) -> StoreResult<MailCount> {
        let space = space.map(|s| s.to_string());
        with_retry!(self, "add_mail_count", |tx| {
            // One upsert on the key `NULLS NOT DISTINCT (space_id, hour)`,
            // so that the Hub's own row (no space) is one row too. The
            // counts before are the new ones less what was added.
            let after = tx
                .one(
                    sql(
                        "INSERT INTO mail_counts (space_id, hour, sent, dropped, exempt, follow)
                         VALUES ($1, $2, $3, $4, $5, $6)
                         ON CONFLICT (space_id, hour) DO UPDATE SET
                            sent = mail_counts.sent + EXCLUDED.sent,
                            dropped = mail_counts.dropped + EXCLUDED.dropped,
                            exempt = mail_counts.exempt + EXCLUDED.exempt,
                            follow = mail_counts.follow + EXCLUDED.follow
                         RETURNING sent, dropped, exempt, follow",
                    )
                    .bind(&space)
                    .bind(hour)
                    .bind(add.sent)
                    .bind(add.dropped)
                    .bind(add.exempt)
                    .bind(add.follow),
                    count_from,
                )
                .await?;
            Ok(End::Commit(MailCount {
                sent: after.sent - add.sent,
                dropped: after.dropped - add.dropped,
                exempt: after.exempt - add.exempt,
                follow: after.follow - add.follow,
            }))
        })
    }

    async fn delete_mail_counts_before(&self, hour: Millis) -> StoreResult<u64> {
        with_retry!(self, "delete_mail_counts_before", |tx| {
            let deleted = tx
                .execute(sql("DELETE FROM mail_counts WHERE hour < $1").bind(hour))
                .await?;
            Ok(End::Commit(deleted))
        })
    }

    async fn set_mail_off(&self, user: UserId, off: bool, now: Millis) -> StoreResult<User> {
        let id = user.to_string();
        with_retry!(self, "set_mail_off", |tx| {
            tx.execute(
                sql(
                    "UPDATE users SET mail_off = $1, updated_at = $2, revision = revision + 1
                     WHERE id = $3 AND mail_off <> $1",
                )
                .bind(off)
                .bind(now)
                .bind(&id),
            )
            .await?;
            let stored = tx
                .optional(
                    sql("SELECT * FROM users WHERE id = $1").bind(&id),
                    super::accounts::user_from,
                )
                .await?;
            match stored {
                Some(user) => Ok(End::Commit(user)),
                None => Err(StoreError::NotFound.into()),
            }
        })
    }
}
