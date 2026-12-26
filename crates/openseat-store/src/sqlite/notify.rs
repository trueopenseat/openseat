//! `space_notify` and `notify_outbox` (webhooks, §4, §10).

use super::{
    SqliteStore, execute, fetch_list, fetch_opt, get, map_error, parsed, parsed_opt, word,
};
use crate::model::{
    DueNotify, Millis, NotifyCaps, NotifyEnqueued, NotifyFacts, NotifyRow, NotifySealed,
    NotifyTold, NotifyWait, SpaceNotify,
};
use crate::notify_body::{test, text};
use crate::repo::{NotifyRepo, StoreError, StoreResult};
use openseat_types::api::hooks::{NotifyCap, NotifyEvent, NotifyOn, NotifySuspended};
use openseat_types::id::{DeliveryId, SpaceId};
use sqlx::sqlite::SqliteRow;

fn notify_from(row: &SqliteRow) -> StoreResult<SpaceNotify> {
    let suspended: Option<String> = get(row, "suspended")?;
    let suspended = match suspended {
        None => None,
        Some(text) => {
            Some(NotifySuspended::parse(&text).ok_or_else(|| super::corrupt("suspended", &text))?)
        }
    };
    Ok(SpaceNotify {
        space_id: parsed(row, "space_id")?,
        created_at: get(row, "created_at")?,
        updated_at: get(row, "updated_at")?,
        revision: get(row, "revision")?,
        host: get(row, "host")?,
        url_key_id: get(row, "url_key_id")?,
        url_ciphertext: get(row, "url_ciphertext")?,
        secret_key_id: get(row, "secret_key_id")?,
        secret_ciphertext: get(row, "secret_ciphertext")?,
        on: word(row, "on_what", NotifyOn::parse)?,
        set_by: parsed_opt(row, "set_by")?,
        owner: super::recorded_owner(row)?,
        suspended,
        failures: get(row, "failures")?,
        next_attempt_at: get(row, "next_attempt_at")?,
        dead: get::<i64>(row, "dead")? != 0,
        delivered_once: get::<i64>(row, "delivered_once")? != 0,
        last_outcome: get(row, "last_outcome")?,
        last_outcome_at: get(row, "last_outcome_at")?,
        given_up: get(row, "given_up")?,
        dropped: get(row, "dropped")?,
        told_hour: get(row, "told_hour")?,
    })
}

fn outbox_from(row: &SqliteRow) -> StoreResult<NotifyRow> {
    Ok(NotifyRow {
        id: parsed(row, "id")?,
        created_at: get(row, "created_at")?,
        space_id: parsed(row, "space_id")?,
        event: get(row, "event")?,
        payload: get(row, "payload")?,
        attempts: get(row, "attempts")?,
    })
}

const NOTIFY: &str = "SELECT * FROM space_notify WHERE space_id = ?";

/// A clock hour, in milliseconds.
const HOUR: Millis = 3_600_000;

/// Drops the oldest waiting row of `space` and counts it on the space's
/// notification. Returns whether there was one.
async fn drop_oldest(tx: &mut sqlx::SqliteConnection, space: &str) -> StoreResult<bool> {
    let dropped = execute(
        sqlx::query(
            "DELETE FROM notify_outbox WHERE id = (SELECT id FROM notify_outbox
                WHERE space_id = ? ORDER BY created_at, id LIMIT 1)",
        )
        .bind(space),
        &mut *tx,
    )
    .await?;
    if dropped == 0 {
        return Ok(false);
    }
    execute(
        sqlx::query("UPDATE space_notify SET dropped = dropped + 1 WHERE space_id = ?").bind(space),
        &mut *tx,
    )
    .await?;
    Ok(true)
}

/// The space that holds the most waiting rows, among the owner's (`owner`
/// given: its kind and its id) or the Hub's, the one whose oldest row is the oldest first.
async fn fullest(
    tx: &mut sqlx::SqliteConnection,
    owner: Option<&(&'static str, String)>,
) -> StoreResult<Option<String>> {
    sqlx::query_scalar(
        "SELECT o.space_id FROM notify_outbox o JOIN space_notify n ON n.space_id = o.space_id
         WHERE ?1 IS NULL OR (n.owner_kind = ?1 AND n.owner_id = ?2)
         GROUP BY o.space_id ORDER BY COUNT(*) DESC, MIN(o.created_at), o.space_id LIMIT 1",
    )
    .bind(owner.map(|(kind, _)| *kind))
    .bind(owner.map(|(_, id)| id))
    .fetch_optional(&mut *tx)
    .await
    .map_err(map_error)
}

/// Writes an outbox row for `space` in the caller's transaction, making
/// room by the caps of C29 (`enqueue_notify`).
pub(super) async fn enqueue_in(
    tx: &mut sqlx::SqliteConnection,
    space: SpaceId,
    event: &str,
    payload: &str,
    now: Millis,
    caps: &NotifyCaps,
) -> StoreResult<NotifyEnqueued> {
    enqueue_made_in(tx, space, event, now, caps, |_, _| Some(payload.to_owned())).await
}

/// As [`enqueue_in`], for a row whose body is made from the notification
/// and the row's own id (the delivery id is in the body): `make` answers
/// `None` when the notification does not want this end, and then nothing
/// is written and nothing dropped. A run's or a deployment's end writes
/// its row through this, in the transaction of the end (C14).
pub(super) async fn enqueue_made_in(
    tx: &mut sqlx::SqliteConnection,
    space: SpaceId,
    event: &str,
    now: Millis,
    caps: &NotifyCaps,
    make: impl FnOnce(&SpaceNotify, DeliveryId) -> Option<String>,
) -> StoreResult<NotifyEnqueued> {
    let id = space.to_string();
    let Some(notify) = fetch_opt(sqlx::query(NOTIFY).bind(&id), &mut *tx, notify_from).await?
    else {
        return Ok(NotifyEnqueued::default());
    };
    if notify.suspended.is_some() {
        return Ok(NotifyEnqueued::default());
    }
    let delivery = DeliveryId::new();
    let Some(payload) = make(&notify, delivery) else {
        return Ok(NotifyEnqueued::default());
    };
    let mut dropped = Vec::new();
    // The space's own cap, or the dead space's.
    let (own, cause) = if notify.dead {
        (caps.dead_space, NotifyCap::DeadSpace)
    } else {
        (caps.space, NotifyCap::Space)
    };
    loop {
        let waiting: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM notify_outbox WHERE space_id = ?")
                .bind(&id)
                .fetch_one(&mut *tx)
                .await
                .map_err(map_error)?;
        if waiting < own || !drop_oldest(tx, &id).await? {
            break;
        }
        dropped.push((space, cause));
    }
    // The owner's spaces together, then the Hub's: the oldest row of the
    // space that holds the most.
    // A space whose owner is not known has no owner's cap: its own cap and
    // the Hub's hold.
    let owner = notify.owner.recorded().ok();
    for (limit, cause, scope) in [
        (caps.owner, NotifyCap::Owner, owner.as_ref()),
        (caps.hub, NotifyCap::Hub, None),
    ] {
        if cause == NotifyCap::Owner && scope.is_none() {
            continue;
        }
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM notify_outbox o
                 JOIN space_notify n ON n.space_id = o.space_id
                 WHERE ?1 IS NULL OR (n.owner_kind = ?1 AND n.owner_id = ?2)",
            )
            .bind(scope.map(|(kind, _)| *kind))
            .bind(scope.map(|(_, id)| id))
            .fetch_one(&mut *tx)
            .await
            .map_err(map_error)?;
            if waiting < limit {
                break;
            }
            let Some(victim) = fullest(tx, scope).await? else {
                break;
            };
            if !drop_oldest(tx, &victim).await? {
                break;
            }
            let victim: SpaceId = victim
                .parse()
                .map_err(|_| super::corrupt("space_id", &victim))?;
            dropped.push((victim, cause));
        }
    }
    execute(
        sqlx::query(
            "INSERT INTO notify_outbox (id, created_at, space_id, event, payload, attempts)
             VALUES (?, ?, ?, ?, ?, 0)",
        )
        .bind(delivery.to_string())
        .bind(now)
        .bind(&id)
        .bind(event)
        .bind(&payload),
        &mut *tx,
    )
    .await?;
    Ok(NotifyEnqueued {
        written: true,
        dropped,
    })
}

/// A change of a space's owner suspends its notification and deletes its
/// waiting rows, in the owner change's own transaction (C30).
pub(super) async fn suspend_for_owner_change(
    tx: &mut sqlx::SqliteConnection,
    space: &str,
    now: Millis,
) -> StoreResult<bool> {
    let suspended = execute(
        sqlx::query(
            "UPDATE space_notify SET suspended = ?, updated_at = ?, revision = revision + 1
             WHERE space_id = ?",
        )
        .bind(NotifySuspended::OwnerChanged.as_str())
        .bind(now)
        .bind(space),
        &mut *tx,
    )
    .await?
        > 0;
    execute(
        sqlx::query("DELETE FROM notify_outbox WHERE space_id = ?").bind(space),
        &mut *tx,
    )
    .await?;
    Ok(suspended)
}

impl NotifyRepo for SqliteStore {
    async fn notify(&self, space: SpaceId) -> StoreResult<Option<SpaceNotify>> {
        fetch_opt(
            sqlx::query(NOTIFY).bind(space.to_string()),
            &self.readers,
            notify_from,
        )
        .await
    }

    async fn put_notify(
        &self,
        notify: &SpaceNotify,
        expected: i64,
        wait: NotifyWait,
    ) -> StoreResult<SpaceNotify> {
        let id = notify.space_id.to_string();
        let (owner_kind, owner_id) = notify.owner.recorded()?;
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        super::spaces::refuse_elsewhere(&mut tx, &id).await?;
        let owner = fetch_opt(
            sqlx::query(super::spaces::SPACE).bind(&id),
            &mut *tx,
            super::spaces::owner_from,
        )
        .await?;
        let Some(owner) = owner else {
            return Err(StoreError::NotFound);
        };
        // The owner the row is written for is the space's: a transfer made
        // meanwhile is a conflict (C30).
        if owner != notify.owner {
            return Err(StoreError::Conflict);
        }
        let current = fetch_opt(sqlx::query(NOTIFY).bind(&id), &mut *tx, notify_from).await?;
        // What a row of an unknown kind of owner means is not known, so it is
        // not written over.
        if let Some(row) = &current {
            row.owner.refuse_unknown()?;
        }
        let current = current.map(|row| row.revision);
        if current.unwrap_or(0) != expected {
            return Err(StoreError::Conflict);
        }
        if current.is_none() {
            execute(
                sqlx::query(
                    "INSERT INTO space_notify (space_id, created_at, updated_at, revision, host,
                        url_key_id, url_ciphertext, secret_key_id, secret_ciphertext, on_what,
                        set_by, owner_kind, owner_id, suspended)
                     VALUES (?, ?, ?, 1, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                )
                .bind(&id)
                .bind(notify.created_at)
                .bind(notify.updated_at)
                .bind(&notify.host)
                .bind(&notify.url_key_id)
                .bind(&notify.url_ciphertext)
                .bind(&notify.secret_key_id)
                .bind(&notify.secret_ciphertext)
                .bind(notify.on.as_str())
                .bind(notify.set_by.map(|u| u.to_string()))
                .bind(owner_kind)
                .bind(&owner_id)
                .bind(notify.suspended.map(|s| s.as_str())),
                &mut *tx,
            )
            .await?;
        } else {
            execute(
                sqlx::query(
                    "UPDATE space_notify SET updated_at = ?, revision = revision + 1, host = ?,
                        url_key_id = ?, url_ciphertext = ?, secret_key_id = ?,
                        secret_ciphertext = ?, on_what = ?, set_by = ?, owner_kind = ?,
                        owner_id = ?, suspended = ?
                     WHERE space_id = ?",
                )
                .bind(notify.updated_at)
                .bind(&notify.host)
                .bind(&notify.url_key_id)
                .bind(&notify.url_ciphertext)
                .bind(&notify.secret_key_id)
                .bind(&notify.secret_ciphertext)
                .bind(notify.on.as_str())
                .bind(notify.set_by.map(|u| u.to_string()))
                .bind(owner_kind)
                .bind(&owner_id)
                .bind(notify.suspended.map(|s| s.as_str()))
                .bind(&id),
                &mut *tx,
            )
            .await?;
            if wait == NotifyWait::Reset {
                execute(
                    sqlx::query(
                        "UPDATE space_notify SET failures = 0, next_attempt_at = 0, dead = 0,
                            delivered_once = 0 WHERE space_id = ?",
                    )
                    .bind(&id),
                    &mut *tx,
                )
                .await?;
            }
        }
        let stored = fetch_opt(sqlx::query(NOTIFY).bind(&id), &mut *tx, notify_from).await?;
        tx.commit().await.map_err(map_error)?;
        stored.ok_or(StoreError::NotFound)
    }

    async fn clear_notify(
        &self,
        space: SpaceId,
        expected: Option<(i64, Millis)>,
    ) -> StoreResult<bool> {
        let id = space.to_string();
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        super::spaces::refuse_elsewhere(&mut tx, &id).await?;
        let current: Option<(i64, Millis)> =
            sqlx::query_as("SELECT revision, created_at FROM space_notify WHERE space_id = ?")
                .bind(&id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(map_error)?;
        if let (Some(expected), Some(current)) = (expected, current)
            && expected != current
        {
            return Err(StoreError::Conflict);
        }
        execute(
            sqlx::query("DELETE FROM notify_outbox WHERE space_id = ?").bind(&id),
            &mut *tx,
        )
        .await?;
        execute(
            sqlx::query("DELETE FROM space_notify WHERE space_id = ?").bind(&id),
            &mut *tx,
        )
        .await?;
        tx.commit().await.map_err(map_error)?;
        Ok(current.is_some())
    }

    async fn enqueue_notify(
        &self,
        space: SpaceId,
        event: &str,
        payload: &str,
        now: Millis,
        caps: &NotifyCaps,
    ) -> StoreResult<NotifyEnqueued> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let enqueued = enqueue_in(&mut tx, space, event, payload, now, caps).await?;
        tx.commit().await.map_err(map_error)?;
        Ok(enqueued)
    }

    async fn enqueue_notify_test(
        &self,
        space: SpaceId,
        facts: &NotifyFacts,
        now: Millis,
    ) -> StoreResult<NotifyEnqueued> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        super::spaces::refuse_elsewhere(&mut tx, &space.to_string()).await?;
        let enqueued = enqueue_made_in(
            &mut tx,
            space,
            NotifyEvent::Test.as_str(),
            now,
            &facts.caps,
            |_, delivery| Some(text(&test(delivery, facts, space, now))),
        )
        .await?;
        tx.commit().await.map_err(map_error)?;
        Ok(enqueued)
    }

    async fn enqueue_deployment_notify(
        &self,
        deployment: openseat_types::id::DeploymentId,
        facts: &NotifyFacts,
    ) -> StoreResult<Vec<(SpaceId, NotifyCap)>> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let stored = fetch_opt(
            sqlx::query("SELECT * FROM deployments WHERE id = ?").bind(deployment.to_string()),
            &mut *tx,
            super::deploys::deployment_from,
        )
        .await?
        .ok_or(StoreError::NotFound)?;
        let dropped = super::deploys::notify_in(&mut tx, &stored, facts, true).await?;
        tx.commit().await.map_err(map_error)?;
        Ok(dropped)
    }

    async fn tell_notify(
        &self,
        space: SpaceId,
        told: NotifyTold,
        now: Millis,
    ) -> StoreResult<bool> {
        // The clock hour of `now`, a multiple of 128, and the event's bit
        // in the seven bits below it: told when the column does not hold
        // this hour with this bit already.
        let hour = now - now.rem_euclid(HOUR);
        let changed = execute(
            sqlx::query(
                "UPDATE space_notify
                 SET told_hour = CASE WHEN told_hour - (told_hour % 128) = ?1
                                      THEN told_hour + ?2 ELSE ?1 + ?2 END
                 WHERE space_id = ?3
                   AND NOT (told_hour - (told_hour % 128) = ?1
                            AND (told_hour % 128) / ?2 % 2 = 1)",
            )
            .bind(hour)
            .bind(told.flag())
            .bind(space.to_string()),
            &self.writer,
        )
        .await?;
        Ok(changed > 0)
    }

    async fn notify_rows(&self, space: SpaceId) -> StoreResult<Vec<NotifyRow>> {
        fetch_list(
            sqlx::query("SELECT * FROM notify_outbox WHERE space_id = ? ORDER BY created_at, id")
                .bind(space.to_string()),
            &self.readers,
            outbox_from,
        )
        .await
    }

    async fn due_notify_spaces(
        &self,
        now: Millis,
        lane: Option<crate::model::NotifyLane>,
        limit: u32,
    ) -> StoreResult<Vec<DueNotify>> {
        fetch_list(
            sqlx::query(
                "SELECT n.space_id, n.delivered_once, n.failures, n.next_attempt_at
                 FROM space_notify n
                 WHERE n.suspended IS NULL AND n.next_attempt_at <= ?1
                   AND EXISTS (SELECT 1 FROM notify_outbox o WHERE o.space_id = n.space_id)
                   AND (?2 IS NULL OR (n.delivered_once = 1 AND n.failures = 0) = ?2)
                 ORDER BY (SELECT MIN(o.created_at) FROM notify_outbox o
                           WHERE o.space_id = n.space_id), n.space_id
                 LIMIT ?3",
            )
            .bind(now)
            .bind(lane.map(|l| i64::from(l == crate::model::NotifyLane::Proven)))
            .bind(i64::from(limit)),
            &self.readers,
            |row| {
                Ok(DueNotify {
                    space_id: parsed(row, "space_id")?,
                    delivered_once: get::<i64>(row, "delivered_once")? != 0,
                    failures: get(row, "failures")?,
                    next_attempt_at: get(row, "next_attempt_at")?,
                })
            },
        )
        .await
    }

    async fn notify_delivered(
        &self,
        space: SpaceId,
        revision: i64,
        row: DeliveryId,
        outcome: &str,
        now: Millis,
    ) -> StoreResult<bool> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let held: Option<i64> =
            sqlx::query_scalar("SELECT 1 FROM space_notify WHERE space_id = ? AND revision = ?")
                .bind(space.to_string())
                .bind(revision)
                .fetch_optional(&mut *tx)
                .await
                .map_err(map_error)?;
        if held.is_none() {
            return Ok(false);
        }
        let deleted = execute(
            sqlx::query("DELETE FROM notify_outbox WHERE id = ? AND space_id = ?")
                .bind(row.to_string())
                .bind(space.to_string()),
            &mut *tx,
        )
        .await?;
        execute(
            sqlx::query(
                "UPDATE space_notify SET failures = 0, dead = 0, delivered_once = 1,
                    next_attempt_at = 0, last_outcome = ?, last_outcome_at = ?
                 WHERE space_id = ?",
            )
            .bind(outcome)
            .bind(now)
            .bind(space.to_string()),
            &mut *tx,
        )
        .await?;
        tx.commit().await.map_err(map_error)?;
        Ok(deleted > 0)
    }

    async fn notify_retry(
        &self,
        space: SpaceId,
        revision: i64,
        row: DeliveryId,
        next_attempt_at: Millis,
        outcome: &str,
        now: Millis,
    ) -> StoreResult<bool> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let held: Option<i64> =
            sqlx::query_scalar("SELECT 1 FROM space_notify WHERE space_id = ? AND revision = ?")
                .bind(space.to_string())
                .bind(revision)
                .fetch_optional(&mut *tx)
                .await
                .map_err(map_error)?;
        if held.is_none() {
            return Ok(false);
        }
        execute(
            sqlx::query(
                "UPDATE notify_outbox SET attempts = attempts + 1 WHERE id = ? AND space_id = ?",
            )
            .bind(row.to_string())
            .bind(space.to_string()),
            &mut *tx,
        )
        .await?;
        execute(
            sqlx::query(
                "UPDATE space_notify SET failures = failures + 1, next_attempt_at = ?,
                    last_outcome = ?, last_outcome_at = ?
                 WHERE space_id = ?",
            )
            .bind(next_attempt_at)
            .bind(outcome)
            .bind(now)
            .bind(space.to_string()),
            &mut *tx,
        )
        .await?;
        tx.commit().await.map_err(map_error)?;
        Ok(true)
    }

    async fn notify_give_up(
        &self,
        space: SpaceId,
        revision: i64,
        row: DeliveryId,
        next_attempt_at: Millis,
        outcome: &str,
        now: Millis,
    ) -> StoreResult<bool> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let held: Option<i64> =
            sqlx::query_scalar("SELECT 1 FROM space_notify WHERE space_id = ? AND revision = ?")
                .bind(space.to_string())
                .bind(revision)
                .fetch_optional(&mut *tx)
                .await
                .map_err(map_error)?;
        if held.is_none() {
            return Ok(false);
        }
        let deleted = execute(
            sqlx::query("DELETE FROM notify_outbox WHERE id = ? AND space_id = ?")
                .bind(row.to_string())
                .bind(space.to_string()),
            &mut *tx,
        )
        .await?;
        execute(
            sqlx::query(
                "UPDATE space_notify SET given_up = given_up + ?, failures = failures + 1,
                    dead = 1, next_attempt_at = ?, last_outcome = ?, last_outcome_at = ?
                 WHERE space_id = ?",
            )
            .bind(i64::try_from(deleted).unwrap_or(i64::MAX))
            .bind(next_attempt_at)
            .bind(outcome)
            .bind(now)
            .bind(space.to_string()),
            &mut *tx,
        )
        .await?;
        tx.commit().await.map_err(map_error)?;
        Ok(deleted > 0)
    }

    async fn give_up_old_notify_rows(
        &self,
        written_before: Millis,
        outcome: &str,
        now: Millis,
    ) -> StoreResult<Vec<(SpaceId, i64)>> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let counts = fetch_list(
            sqlx::query(
                "SELECT space_id, COUNT(*) AS n FROM notify_outbox WHERE created_at <= ?
                 GROUP BY space_id ORDER BY space_id",
            )
            .bind(written_before),
            &mut *tx,
            |row| Ok((parsed::<SpaceId>(row, "space_id")?, get::<i64>(row, "n")?)),
        )
        .await?;
        execute(
            sqlx::query("DELETE FROM notify_outbox WHERE created_at <= ?").bind(written_before),
            &mut *tx,
        )
        .await?;
        for (space, n) in &counts {
            execute(
                sqlx::query(
                    "UPDATE space_notify SET given_up = given_up + ?, dead = 1,
                        last_outcome = ?, last_outcome_at = ?
                     WHERE space_id = ?",
                )
                .bind(n)
                .bind(outcome)
                .bind(now)
                .bind(space.to_string()),
                &mut *tx,
            )
            .await?;
        }
        tx.commit().await.map_err(map_error)?;
        Ok(counts)
    }

    async fn sealed_notifications(&self) -> StoreResult<Vec<SpaceNotify>> {
        fetch_list(
            sqlx::query("SELECT * FROM space_notify ORDER BY space_id"),
            &self.readers,
            notify_from,
        )
        .await
    }

    async fn reseal_notify(
        &self,
        space: SpaceId,
        which: NotifySealed,
        old_key_id: &str,
        key_id: &str,
        ciphertext: &[u8],
    ) -> StoreResult<bool> {
        let text = match which {
            NotifySealed::Address => {
                "UPDATE space_notify SET url_key_id = ?, url_ciphertext = ?
                 WHERE space_id = ? AND url_key_id = ?"
            }
            NotifySealed::Secret => {
                "UPDATE space_notify SET secret_key_id = ?, secret_ciphertext = ?
                 WHERE space_id = ? AND secret_key_id = ?"
            }
        };
        let changed = execute(
            sqlx::query(text)
                .bind(key_id)
                .bind(ciphertext)
                .bind(space.to_string())
                .bind(old_key_id),
            &self.writer,
        )
        .await?;
        Ok(changed > 0)
    }
}
