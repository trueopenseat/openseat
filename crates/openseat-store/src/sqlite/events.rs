//! `events`. The event sink that writes to it is [`crate::events::EventWriter`],
//! named here too under its old path.

pub use crate::events::EventWriter;

use super::{SqliteStore, corrupt, get, map_error, parsed, parsed_opt};
use crate::model::Millis;
use crate::repo::{EventRepo, StoreResult};
use openseat_types::event::Event;
use openseat_types::id::{DeploymentId, EventId, SpaceId};
use sqlx::sqlite::SqliteRow;

/// The whole log from its oldest event, and from an event on. They are two
/// statements, for a condition that holds without an id too
/// (`?1 IS NULL OR id > ?1`) reads the log from its oldest event every time.
const ALL: &str = "SELECT * FROM events
    WHERE (?1 IS NULL OR created_at >= ?1)
    ORDER BY id ASC LIMIT ?2";
const ALL_AFTER: &str = "SELECT * FROM events
    WHERE id > ?1 AND (?2 IS NULL OR created_at >= ?2)
    ORDER BY id ASC LIMIT ?3";

fn event_from(row: &SqliteRow) -> StoreResult<Event> {
    let detail: String = get(row, "detail")?;
    Ok(Event {
        id: parsed(row, "id")?,
        created_at: get(row, "created_at")?,
        space_id: parsed_opt(row, "space_id")?,
        actor_id: parsed_opt(row, "actor_id")?,
        kind: get(row, "kind")?,
        reason: parsed_opt(row, "reason")?,
        detail: serde_json::from_str(&detail).map_err(|_| corrupt("detail", &detail))?,
        source_addr: parsed_opt(row, "source_addr")?,
    })
}

/// Writes one event in the caller's transaction, once.
pub(super) async fn insert_in(tx: &mut sqlx::SqliteConnection, event: &Event) -> StoreResult<()> {
    sqlx::query(
        "INSERT INTO events (id, created_at, space_id, actor_id, kind, reason, detail,
                    source_addr)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT (id) DO NOTHING",
    )
    .bind(event.id.to_string())
    .bind(event.created_at)
    .bind(event.space_id.map(|s| s.to_string()))
    .bind(event.actor_id.map(|a| a.to_string()))
    .bind(&event.kind)
    .bind(event.reason.map(|r| r.as_str()))
    .bind(event.detail.to_string())
    .bind(event.source_addr.map(|a| a.to_string()))
    .execute(&mut *tx)
    .await
    .map_err(map_error)?;
    Ok(())
}

impl EventRepo for SqliteStore {
    async fn insert_events(&self, events: &[Event]) -> StoreResult<()> {
        if events.is_empty() {
            return Ok(());
        }
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        for event in events {
            insert_in(&mut tx, event).await?;
        }
        tx.commit().await.map_err(map_error)
    }

    async fn list_events(
        &self,
        space: Option<SpaceId>,
        before: Option<EventId>,
        limit: u32,
    ) -> StoreResult<Vec<Event>> {
        // Ids are UUIDv7 in their canonical text, so their order as text is
        // their order in time.
        sqlx::query(
            "SELECT * FROM events
             WHERE (?1 IS NULL OR space_id = ?1) AND (?2 IS NULL OR id < ?2)
             ORDER BY id DESC LIMIT ?3",
        )
        .bind(space.map(|s| s.to_string()))
        .bind(before.map(|b| b.to_string()))
        .bind(limit)
        .fetch_all(&self.readers)
        .await
        .map_err(map_error)?
        .iter()
        .map(event_from)
        .collect()
    }

    async fn delete_events_before(&self, cutoff: Millis) -> StoreResult<u64> {
        let done = sqlx::query("DELETE FROM events WHERE created_at < ?")
            .bind(cutoff)
            .execute(&self.writer)
            .await
            .map_err(map_error)?;
        Ok(done.rows_affected())
    }

    async fn insert_end_event(&self, deployment: DeploymentId, event: &Event) -> StoreResult<bool> {
        // One statement of the one writer: nothing comes between its
        // question and its insert.
        let done = sqlx::query(
            "INSERT INTO events (id, created_at, space_id, actor_id, kind, reason, detail,
                source_addr)
             SELECT ?1, ?2, d.space_id, ?3, ?4, ?5, ?6, ?7 FROM deployments d
             WHERE d.id = ?8 AND NOT EXISTS (
                SELECT 1 FROM events e WHERE e.space_id = d.space_id
                    AND e.kind = ?4 AND e.detail LIKE ?9)
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(event.id.to_string())
        .bind(event.created_at)
        .bind(event.actor_id.map(|a| a.to_string()))
        .bind(&event.kind)
        .bind(event.reason.map(|r| r.as_str()))
        .bind(event.detail.to_string())
        .bind(event.source_addr.map(|a| a.to_string()))
        .bind(deployment.to_string())
        .bind(crate::events::end_of(deployment))
        .execute(&self.writer)
        .await
        .map_err(map_error)?;
        Ok(done.rows_affected() == 1)
    }

    async fn end_event_stored(&self, deployment: DeploymentId, kind: &str) -> StoreResult<bool> {
        let found = sqlx::query(
            "SELECT 1 FROM deployments d JOIN events e ON e.space_id = d.space_id
             WHERE d.id = ?1
                AND e.kind = ?3 AND e.detail LIKE ?2
             LIMIT 1",
        )
        .bind(deployment.to_string())
        .bind(crate::events::end_of(deployment))
        .bind(kind)
        .fetch_optional(&self.readers)
        .await
        .map_err(map_error)?;
        Ok(found.is_some())
    }
}

impl SqliteStore {
    /// The events of a space after the event `after`, oldest first, and
    /// only those created at or after `since`. For reading the log forward
    /// and for following it.
    /// The events of every space and the Hub's own, after `after`, oldest
    /// first, from `since` on.
    pub async fn list_all_events_after(
        &self,
        after: Option<EventId>,
        since: Option<Millis>,
        limit: u32,
    ) -> StoreResult<Vec<Event>> {
        match after {
            Some(after) => sqlx::query(ALL_AFTER).bind(after.to_string()),
            None => sqlx::query(ALL),
        }
        .bind(since)
        .bind(limit)
        .fetch_all(&self.readers)
        .await
        .map_err(map_error)?
        .iter()
        .map(event_from)
        .collect()
    }

    pub async fn list_events_after(
        &self,
        space: SpaceId,
        after: Option<EventId>,
        since: Option<Millis>,
        limit: u32,
    ) -> StoreResult<Vec<Event>> {
        sqlx::query(
            "SELECT * FROM events
             WHERE space_id = ?1 AND (?2 IS NULL OR id > ?2)
               AND (?3 IS NULL OR created_at >= ?3)
             ORDER BY id ASC LIMIT ?4",
        )
        .bind(space.to_string())
        .bind(after.map(|a| a.to_string()))
        .bind(since)
        .bind(limit)
        .fetch_all(&self.readers)
        .await
        .map_err(map_error)?
        .iter()
        .map(event_from)
        .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::Row;

    /// The log is read on from an event by a range of the index of the ids,
    /// not from its oldest event.
    #[tokio::test]
    async fn the_log_is_read_on_from_an_id_by_its_index() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(&dir.path().join("hub.db"), 0)
            .await
            .unwrap();
        let steps = sqlx::query(crate::sqlite::built(
            "EXPLAIN QUERY PLAN {ALL_AFTER}",
            &[("{ALL_AFTER}", ALL_AFTER)],
        ))
        .bind("")
        .bind(0_i64)
        .bind(1_i64)
        .fetch_all(&store.readers)
        .await
        .unwrap();
        let steps: Vec<String> = steps.iter().map(|row| row.get("detail")).collect();
        assert_eq!(
            steps,
            ["SEARCH events USING INDEX sqlite_autoindex_events_1 (id>?)"]
        );
    }
}
