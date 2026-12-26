//! `space_notify` and `notify_outbox` (webhooks, §4, §10).

use super::spaces::LOCK_SPACE;
use super::tx::{End, Tx, TxResult};
use super::{PgStore, corrupt, get, parsed, parsed_opt, sql, word};
use crate::model::{
    DueNotify, Millis, NotifyCaps, NotifyEnqueued, NotifyFacts, NotifyRow, NotifySealed,
    NotifyTold, NotifyWait, SpaceNotify,
};
use crate::notify_body::{test, text};
use crate::repo::{NotifyRepo, StoreError, StoreResult};
use openseat_types::api::hooks::{NotifyCap, NotifyEvent, NotifyOn, NotifySuspended};
use openseat_types::id::{DeliveryId, SpaceId};
use sqlx::postgres::PgRow;

const NOTIFY: &str = "SELECT * FROM space_notify WHERE space_id = $1";

/// A clock hour, in milliseconds.
const HOUR: Millis = 3_600_000;

fn notify_from(row: &PgRow) -> StoreResult<SpaceNotify> {
    let suspended: Option<String> = get(row, "suspended")?;
    let suspended = match suspended {
        None => None,
        Some(text) => Some(NotifySuspended::parse(&text).ok_or_else(|| corrupt("suspended"))?),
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
        dead: get::<i64, _>(row, "dead")? != 0,
        delivered_once: get::<i64, _>(row, "delivered_once")? != 0,
        last_outcome: get(row, "last_outcome")?,
        last_outcome_at: get(row, "last_outcome_at")?,
        given_up: get(row, "given_up")?,
        dropped: get(row, "dropped")?,
        told_hour: get(row, "told_hour")?,
    })
}

fn outbox_from(row: &PgRow) -> StoreResult<NotifyRow> {
    Ok(NotifyRow {
        id: parsed(row, "id")?,
        created_at: get(row, "created_at")?,
        space_id: parsed(row, "space_id")?,
        event: get(row, "event")?,
        payload: get(row, "payload")?,
        attempts: get(row, "attempts")?,
    })
}

/// Drops the oldest waiting row of `space` and counts it on the space's
/// notification. Returns whether there was one.
async fn drop_oldest(tx: &mut Tx<'_>, space: &str) -> TxResult<bool> {
    let dropped = tx
        .execute(
            sql(
                "DELETE FROM notify_outbox WHERE id = (SELECT id FROM notify_outbox
                    WHERE space_id = $1 ORDER BY created_at, id LIMIT 1)",
            )
            .bind(space.to_owned()),
        )
        .await?;
    if dropped == 0 {
        return Ok(false);
    }
    tx.execute(
        sql("UPDATE space_notify SET dropped = dropped + 1 WHERE space_id = $1")
            .bind(space.to_owned()),
    )
    .await?;
    Ok(true)
}

/// The space that holds the most waiting rows, among the owner's (`owner`
/// given: its kind and its id) or the Hub's, the one whose oldest row is the oldest first.
async fn fullest(
    tx: &mut Tx<'_>,
    owner: Option<&(&'static str, String)>,
) -> TxResult<Option<String>> {
    tx.optional(
        sql("SELECT o.space_id FROM notify_outbox o
             JOIN space_notify n ON n.space_id = o.space_id
             WHERE $1::text IS NULL OR (n.owner_kind = $1 AND n.owner_id = $2)
             GROUP BY o.space_id ORDER BY count(*) DESC, min(o.created_at), o.space_id LIMIT 1")
        .bind(owner.map(|(kind, _)| *kind))
        .bind(owner.map(|(_, id)| id.clone())),
        |row| get::<String, _>(row, "space_id"),
    )
    .await
}

/// The caps of C29, applied under the space's guard: a cap across spaces
/// may be passed by the number of ends that race, as the mail outbox's
/// may (webhooks, §10).
async fn enqueue_in(
    tx: &mut Tx<'_>,
    space: SpaceId,
    event: &str,
    payload: &str,
    now: Millis,
    caps: &NotifyCaps,
) -> TxResult<NotifyEnqueued> {
    enqueue_made_in(tx, space, event, now, caps, |_, _| Some(payload.to_owned())).await
}

/// As [`enqueue_in`], for a row whose body is made from the notification
/// and the row's own id (the delivery id is in the body): `make` answers
/// `None` when the notification does not want this end, and then nothing
/// is written and nothing dropped. A run's or a deployment's end writes
/// its row through this, in the transaction of the end (C14).
pub(super) async fn enqueue_made_in(
    tx: &mut Tx<'_>,
    space: SpaceId,
    event: &str,
    now: Millis,
    caps: &NotifyCaps,
    make: impl FnOnce(&SpaceNotify, DeliveryId) -> Option<String>,
) -> TxResult<NotifyEnqueued> {
    let id = space.to_string();
    let Some(notify) = tx
        .optional(sql(NOTIFY).bind(id.clone()), notify_from)
        .await?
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
    let (own, cause) = if notify.dead {
        (caps.dead_space, NotifyCap::DeadSpace)
    } else {
        (caps.space, NotifyCap::Space)
    };
    loop {
        let waiting = tx
            .one(
                sql("SELECT count(*) AS n FROM notify_outbox WHERE space_id = $1").bind(id.clone()),
                |row| get::<i64, _>(row, "n"),
            )
            .await?;
        if waiting < own || !drop_oldest(tx, &id).await? {
            break;
        }
        dropped.push((space, cause));
    }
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
            let waiting = tx
                .one(
                    sql("SELECT count(*) AS n FROM notify_outbox o
                         JOIN space_notify n ON n.space_id = o.space_id
                         WHERE $1::text IS NULL OR (n.owner_kind = $1 AND n.owner_id = $2)")
                    .bind(scope.map(|(kind, _)| *kind))
                    .bind(scope.map(|(_, id)| id.clone())),
                    |row| get::<i64, _>(row, "n"),
                )
                .await?;
            if waiting < limit {
                break;
            }
            let Some(victim) = fullest(tx, scope).await? else {
                break;
            };
            if !drop_oldest(tx, &victim).await? {
                break;
            }
            let victim: SpaceId = victim.parse().map_err(|_| corrupt("space_id"))?;
            dropped.push((victim, cause));
        }
    }
    tx.execute(
        sql(
            "INSERT INTO notify_outbox (id, created_at, space_id, event, payload, attempts)
             VALUES ($1, $2, $3, $4, $5, 0)",
        )
        .bind(delivery.to_string())
        .bind(now)
        .bind(id)
        .bind(event.to_owned())
        .bind(payload),
    )
    .await?;
    Ok(NotifyEnqueued {
        written: true,
        dropped,
    })
}

/// A change of a space's owner suspends its notification and deletes its
/// waiting rows, in the owner change's own transaction (C30), which holds
/// the space's guard.
pub(super) async fn suspend_for_owner_change(
    tx: &mut Tx<'_>,
    space: &str,
    now: Millis,
) -> TxResult<bool> {
    let suspended = tx
        .execute(
            sql(
                "UPDATE space_notify SET suspended = $1, updated_at = $2, revision = revision + 1
             WHERE space_id = $3",
            )
            .bind(NotifySuspended::OwnerChanged.as_str())
            .bind(now)
            .bind(space.to_owned()),
        )
        .await?
        > 0;
    tx.execute(sql("DELETE FROM notify_outbox WHERE space_id = $1").bind(space.to_owned()))
        .await?;
    Ok(suspended)
}

impl NotifyRepo for PgStore {
    async fn notify(&self, space: SpaceId) -> StoreResult<Option<SpaceNotify>> {
        self.fetch_opt(sql(NOTIFY).bind(space.to_string()), notify_from)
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
        with_retry!(self, "put_notify", |tx| {
            // The revision compared is that of a row that may not exist:
            // two first writes at once would both see none.
            tx.guard_known(sql(LOCK_SPACE).bind(&id)).await?;
            let Some(owner) = tx
                .optional(
                    sql("SELECT owner_id, galaxy_id FROM spaces WHERE id = $1").bind(&id),
                    super::spaces::owner_from,
                )
                .await?
            else {
                return Err(StoreError::NotFound.into());
            };
            // The owner the row is written for is the space's, under the
            // guard: a transfer made meanwhile is a conflict (C30).
            if owner != notify.owner {
                return Err(StoreError::Conflict.into());
            }
            let current = tx.optional(sql(NOTIFY).bind(&id), notify_from).await?;
            // What a row of an unknown kind of owner means is not known, so
            // it is not written over.
            if let Some(row) = &current {
                row.owner.refuse_unknown()?;
            }
            let current = current.map(|row| row.revision);
            if current.unwrap_or(0) != expected {
                return Err(StoreError::Conflict.into());
            }
            let stored = if current.is_none() {
                tx.one(
                    sql(
                        "INSERT INTO space_notify (space_id, created_at, updated_at, revision,
                            host, url_key_id, url_ciphertext, secret_key_id, secret_ciphertext,
                            on_what, set_by, owner_kind, owner_id, suspended)
                         VALUES ($1, $2, $3, 1, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
                         RETURNING *",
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
                    notify_from,
                )
                .await?
            } else {
                let reset = wait == NotifyWait::Reset;
                tx.one(
                    sql(
                        "UPDATE space_notify SET updated_at = $1, revision = revision + 1,
                            host = $2, url_key_id = $3, url_ciphertext = $4,
                            secret_key_id = $5, secret_ciphertext = $6, on_what = $7,
                            set_by = $8, owner_kind = $9, owner_id = $10, suspended = $11,
                            failures = CASE WHEN $12 THEN 0 ELSE failures END,
                            next_attempt_at = CASE WHEN $12 THEN 0 ELSE next_attempt_at END,
                            dead = CASE WHEN $12 THEN 0 ELSE dead END,
                            delivered_once = CASE WHEN $12 THEN 0 ELSE delivered_once END
                         WHERE space_id = $13
                         RETURNING *",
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
                    .bind(reset)
                    .bind(&id),
                    notify_from,
                )
                .await?
            };
            Ok(End::Commit(stored))
        })
    }

    async fn clear_notify(
        &self,
        space: SpaceId,
        expected: Option<(i64, Millis)>,
    ) -> StoreResult<bool> {
        let id = space.to_string();
        with_retry!(self, "clear_notify", |tx| {
            tx.guard_known(sql(LOCK_SPACE).bind(&id)).await?;
            let current = tx
                .optional(sql(NOTIFY).bind(&id), notify_from)
                .await?
                .map(|row| (row.revision, row.created_at));
            if let (Some(expected), Some(current)) = (expected, current)
                && expected != current
            {
                return Err(StoreError::Conflict.into());
            }
            tx.execute(sql("DELETE FROM notify_outbox WHERE space_id = $1").bind(&id))
                .await?;
            tx.execute(sql("DELETE FROM space_notify WHERE space_id = $1").bind(&id))
                .await?;
            Ok(End::Commit(current.is_some()))
        })
    }

    async fn enqueue_notify(
        &self,
        space: SpaceId,
        event: &str,
        payload: &str,
        now: Millis,
        caps: &NotifyCaps,
    ) -> StoreResult<NotifyEnqueued> {
        let id = space.to_string();
        with_retry!(self, "enqueue_notify", |tx| {
            tx.guard_row(sql(LOCK_SPACE).bind(&id)).await?;
            let enqueued = enqueue_in(tx, space, event, payload, now, caps).await?;
            Ok(End::Commit(enqueued))
        })
    }

    async fn enqueue_notify_test(
        &self,
        space: SpaceId,
        facts: &NotifyFacts,
        now: Millis,
    ) -> StoreResult<NotifyEnqueued> {
        let id = space.to_string();
        with_retry!(self, "enqueue_notify_test", |tx| {
            tx.guard_known(sql(LOCK_SPACE).bind(&id)).await?;
            let enqueued = enqueue_made_in(
                tx,
                space,
                NotifyEvent::Test.as_str(),
                now,
                &facts.caps,
                |_, delivery| Some(text(&test(delivery, facts, space, now))),
            )
            .await?;
            Ok(End::Commit(enqueued))
        })
    }

    async fn enqueue_deployment_notify(
        &self,
        deployment: openseat_types::id::DeploymentId,
        facts: &NotifyFacts,
    ) -> StoreResult<Vec<(SpaceId, NotifyCap)>> {
        with_retry!(self, "enqueue_deployment_notify", |tx| {
            let stored = tx
                .optional(
                    sql("SELECT * FROM deployments WHERE id = $1").bind(deployment.to_string()),
                    super::deploys::deployment_from,
                )
                .await?
                .ok_or(StoreError::NotFound)?;
            let dropped = super::deploys::notify_in(tx, &stored, facts, true).await?;
            Ok(End::Commit(dropped))
        })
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
        with_retry!(self, "tell_notify", |tx| {
            let changed = tx
                .execute(
                    sql("UPDATE space_notify
                         SET told_hour = CASE WHEN told_hour - (told_hour % 128) = $1
                                              THEN told_hour + $2 ELSE $1 + $2 END
                         WHERE space_id = $3
                           AND NOT (told_hour - (told_hour % 128) = $1
                                    AND (told_hour % 128) / $2 % 2 = 1)")
                    .bind(hour)
                    .bind(told.flag())
                    .bind(space.to_string()),
                )
                .await?;
            Ok(End::Commit(changed > 0))
        })
    }

    async fn notify_rows(&self, space: SpaceId) -> StoreResult<Vec<NotifyRow>> {
        self.fetch_list(
            sql("SELECT * FROM notify_outbox WHERE space_id = $1 ORDER BY created_at, id")
                .bind(space.to_string()),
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
        self.fetch_list(
            sql(
                "SELECT n.space_id, n.delivered_once, n.failures, n.next_attempt_at
                 FROM space_notify n
                 WHERE n.suspended IS NULL AND n.next_attempt_at <= $1
                   AND EXISTS (SELECT 1 FROM notify_outbox o WHERE o.space_id = n.space_id)
                   AND ($2::boolean IS NULL
                        OR (n.delivered_once <> 0 AND n.failures = 0) = $2)
                 ORDER BY (SELECT MIN(o.created_at) FROM notify_outbox o
                           WHERE o.space_id = n.space_id), n.space_id
                 LIMIT $3",
            )
            .bind(now)
            .bind(lane.map(|l| l == crate::model::NotifyLane::Proven))
            .bind(i64::from(limit)),
            |row| {
                Ok(DueNotify {
                    space_id: parsed(row, "space_id")?,
                    delivered_once: get::<i64, _>(row, "delivered_once")? != 0,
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
        with_retry!(self, "notify_delivered", |tx| {
            // The row is held at the revision the sender read: a record that
            // comes after a change of the receiver finds another revision and
            // writes nothing (C15).
            let held = tx
                .optional(
                    sql(
                        "SELECT 1 FROM space_notify WHERE space_id = $1 AND revision = $2
                         FOR UPDATE",
                    )
                    .bind(space.to_string())
                    .bind(revision),
                    |_| Ok(()),
                )
                .await?;
            if held.is_none() {
                return Ok(End::Commit(false));
            }
            let deleted = tx
                .execute(
                    sql("DELETE FROM notify_outbox WHERE id = $1 AND space_id = $2")
                        .bind(row.to_string())
                        .bind(space.to_string()),
                )
                .await?;
            tx.execute(
                sql(
                    "UPDATE space_notify SET failures = 0, dead = 0, delivered_once = 1,
                        next_attempt_at = 0, last_outcome = $1, last_outcome_at = $2
                     WHERE space_id = $3",
                )
                .bind(outcome)
                .bind(now)
                .bind(space.to_string()),
            )
            .await?;
            Ok(End::Commit(deleted > 0))
        })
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
        with_retry!(self, "notify_retry", |tx| {
            // The row is held at the revision the sender read: a record that
            // comes after a change of the receiver finds another revision and
            // writes nothing (C15).
            let held = tx
                .optional(
                    sql(
                        "SELECT 1 FROM space_notify WHERE space_id = $1 AND revision = $2
                         FOR UPDATE",
                    )
                    .bind(space.to_string())
                    .bind(revision),
                    |_| Ok(()),
                )
                .await?;
            if held.is_none() {
                return Ok(End::Commit(false));
            }
            tx.execute(
                sql("UPDATE notify_outbox SET attempts = attempts + 1
                     WHERE id = $1 AND space_id = $2")
                .bind(row.to_string())
                .bind(space.to_string()),
            )
            .await?;
            tx.execute(
                sql(
                    "UPDATE space_notify SET failures = failures + 1, next_attempt_at = $1,
                        last_outcome = $2, last_outcome_at = $3
                     WHERE space_id = $4",
                )
                .bind(next_attempt_at)
                .bind(outcome)
                .bind(now)
                .bind(space.to_string()),
            )
            .await?;
            Ok(End::Commit(true))
        })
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
        with_retry!(self, "notify_give_up", |tx| {
            // The row is held at the revision the sender read: a record that
            // comes after a change of the receiver finds another revision and
            // writes nothing (C15).
            let held = tx
                .optional(
                    sql(
                        "SELECT 1 FROM space_notify WHERE space_id = $1 AND revision = $2
                         FOR UPDATE",
                    )
                    .bind(space.to_string())
                    .bind(revision),
                    |_| Ok(()),
                )
                .await?;
            if held.is_none() {
                return Ok(End::Commit(false));
            }
            let deleted = tx
                .execute(
                    sql("DELETE FROM notify_outbox WHERE id = $1 AND space_id = $2")
                        .bind(row.to_string())
                        .bind(space.to_string()),
                )
                .await?;
            tx.execute(
                sql(
                    "UPDATE space_notify SET given_up = given_up + $1, failures = failures + 1,
                        dead = 1, next_attempt_at = $2, last_outcome = $3, last_outcome_at = $4
                     WHERE space_id = $5",
                )
                .bind(i64::try_from(deleted).unwrap_or(i64::MAX))
                .bind(next_attempt_at)
                .bind(outcome)
                .bind(now)
                .bind(space.to_string()),
            )
            .await?;
            Ok(End::Commit(deleted > 0))
        })
    }

    async fn give_up_old_notify_rows(
        &self,
        written_before: Millis,
        outcome: &str,
        now: Millis,
    ) -> StoreResult<Vec<(SpaceId, i64)>> {
        with_retry!(self, "give_up_old_notify_rows", |tx| {
            // One statement answers the rows it deletes; the counts are
            // made from them.
            let gone = tx
                .all(
                    sql("DELETE FROM notify_outbox WHERE created_at <= $1 RETURNING space_id")
                        .bind(written_before),
                    |row| parsed::<SpaceId>(row, "space_id"),
                )
                .await?;
            let mut counts: Vec<(SpaceId, i64)> = Vec::new();
            let mut gone = gone;
            gone.sort();
            for space in gone {
                match counts.last_mut() {
                    Some((last, n)) if *last == space => *n += 1,
                    _ => counts.push((space, 1)),
                }
            }
            for (space, n) in &counts {
                tx.execute(
                    sql("UPDATE space_notify SET given_up = given_up + $1, dead = 1,
                            last_outcome = $2, last_outcome_at = $3
                         WHERE space_id = $4")
                    .bind(*n)
                    .bind(outcome)
                    .bind(now)
                    .bind(space.to_string()),
                )
                .await?;
            }
            Ok(End::Commit(counts))
        })
    }

    async fn sealed_notifications(&self) -> StoreResult<Vec<SpaceNotify>> {
        self.fetch_list(
            sql("SELECT * FROM space_notify ORDER BY space_id"),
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
                "UPDATE space_notify SET url_key_id = $1, url_ciphertext = $2
                 WHERE space_id = $3 AND url_key_id = $4"
            }
            NotifySealed::Secret => {
                "UPDATE space_notify SET secret_key_id = $1, secret_ciphertext = $2
                 WHERE space_id = $3 AND secret_key_id = $4"
            }
        };
        with_retry!(self, "reseal_notify", |tx| {
            let changed = tx
                .execute(
                    sql(text)
                        .bind(key_id)
                        .bind(ciphertext)
                        .bind(space.to_string())
                        .bind(old_key_id),
                )
                .await?;
            Ok(End::Commit(changed > 0))
        })
    }
}
