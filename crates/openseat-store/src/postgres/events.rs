//! `events`.

use super::tx::End;
use super::{PgStore, corrupt, get, parsed, parsed_opt, sql};
use crate::model::Millis;
use crate::repo::{EventRepo, StoreResult};
use openseat_types::event::Event;
use openseat_types::id::{EventId, SpaceId};
use sqlx::postgres::PgRow;

/// The one statement of `insert_events` (kind N): every event at once.
pub(crate) const INSERT_EVENTS: &str = "INSERT INTO events (id, created_at, space_id, actor_id,
        kind, reason, detail, source_addr)
    SELECT * FROM UNNEST($1::text[], $2::bigint[], $3::text[], $4::text[], $5::text[],
        $6::text[], $7::text[], $8::text[])
    ON CONFLICT (id) DO NOTHING";

fn event_from(row: &PgRow) -> StoreResult<Event> {
    let detail: String = get(row, "detail")?;
    Ok(Event {
        id: parsed(row, "id")?,
        created_at: get(row, "created_at")?,
        space_id: parsed_opt(row, "space_id")?,
        actor_id: parsed_opt(row, "actor_id")?,
        kind: get(row, "kind")?,
        reason: parsed_opt(row, "reason")?,
        detail: serde_json::from_str(&detail).map_err(|_| corrupt("detail"))?,
        source_addr: parsed_opt(row, "source_addr")?,
    })
}

impl EventRepo for PgStore {
    async fn insert_events(&self, events: &[Event]) -> StoreResult<()> {
        if events.is_empty() {
            return Ok(());
        }
        let ids: Vec<String> = events.iter().map(|e| e.id.to_string()).collect();
        let created: Vec<i64> = events.iter().map(|e| e.created_at).collect();
        let spaces: Vec<Option<String>> = events
            .iter()
            .map(|e| e.space_id.map(|s| s.to_string()))
            .collect();
        let actors: Vec<Option<String>> = events
            .iter()
            .map(|e| e.actor_id.map(|a| a.to_string()))
            .collect();
        let kinds: Vec<String> = events.iter().map(|e| e.kind.clone()).collect();
        let reasons: Vec<Option<String>> = events
            .iter()
            .map(|e| e.reason.map(|r| r.as_str().to_owned()))
            .collect();
        let details: Vec<String> = events.iter().map(|e| e.detail.to_string()).collect();
        let addrs: Vec<Option<String>> = events
            .iter()
            .map(|e| e.source_addr.map(|a| a.to_string()))
            .collect();
        with_retry!(self, "insert_events", |tx| {
            tx.execute(
                sql(INSERT_EVENTS)
                    .bind(&ids)
                    .bind(&created)
                    .bind(&spaces)
                    .bind(&actors)
                    .bind(&kinds)
                    .bind(&reasons)
                    .bind(&details)
                    .bind(&addrs),
            )
            .await?;
            Ok(End::Commit(()))
        })
    }

    async fn list_events(
        &self,
        space: Option<SpaceId>,
        before: Option<EventId>,
        limit: u32,
    ) -> StoreResult<Vec<Event>> {
        // Ids are UUIDv7 in their canonical text, so their order as text is
        // their order in time.
        self.fetch_list(
            sql("SELECT * FROM events
                 WHERE ($1::text IS NULL OR space_id = $1) AND ($2::text IS NULL OR id < $2)
                 ORDER BY id DESC LIMIT $3")
            .bind(space.map(|s| s.to_string()))
            .bind(before.map(|b| b.to_string()))
            .bind(i64::from(limit)),
            event_from,
        )
        .await
    }

    async fn delete_events_before(&self, cutoff: Millis) -> StoreResult<u64> {
        with_retry!(self, "delete_events_before", |tx| {
            let n = tx
                .execute(sql("DELETE FROM events WHERE created_at < $1").bind(cutoff))
                .await?;
            Ok(End::Commit(n))
        })
    }
}

impl PgStore {
    /// The events of a space after the event `after`, oldest first, and
    /// only those created at or after `since`. For reading the log forward
    /// and for following it.
    pub async fn list_events_after(
        &self,
        space: SpaceId,
        after: Option<EventId>,
        since: Option<Millis>,
        limit: u32,
    ) -> StoreResult<Vec<Event>> {
        self.fetch_list(
            sql("SELECT * FROM events
                 WHERE space_id = $1 AND ($2::text IS NULL OR id > $2)
                   AND ($3::bigint IS NULL OR created_at >= $3)
                 ORDER BY id ASC LIMIT $4")
            .bind(space.to_string())
            .bind(after.map(|a| a.to_string()))
            .bind(since)
            .bind(i64::from(limit)),
            event_from,
        )
        .await
    }
}
