//! `events`, and the event sink that writes to it.

use super::{SqliteStore, corrupt, get, map_error, parsed, parsed_opt};
use crate::model::Millis;
use crate::repo::{EventRepo, StoreResult};
use openseat_types::event::{Event, EventSink};
use openseat_types::id::{EventId, SpaceId};
use sqlx::sqlite::SqliteRow;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::{mpsc, oneshot};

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

impl EventRepo for SqliteStore {
    async fn insert_events(&self, events: &[Event]) -> StoreResult<()> {
        if events.is_empty() {
            return Ok(());
        }
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        for event in events {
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
}

impl SqliteStore {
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

enum Message {
    Event(Box<Event>),
    Flush(oneshot::Sender<()>),
}

/// The default event sink: a queue in front of the event log.
///
/// [`EventSink::record`] puts the event on the queue and returns. A task
/// writes queued events in batches. If the queue is full, or a batch cannot
/// be written, the events are dropped and counted: recording an event never
/// delays or fails the work that caused it.
#[derive(Clone)]
pub struct EventWriter {
    queue: mpsc::Sender<Message>,
    dropped: Arc<AtomicU64>,
}

impl EventWriter {
    /// Events the queue holds before new ones are dropped.
    pub const QUEUE: usize = 4096;
    const BATCH: usize = 256;

    /// Starts the writing task on the current runtime.
    pub fn start(store: SqliteStore) -> EventWriter {
        let (queue, mut receive) = mpsc::channel(Self::QUEUE);
        let dropped = Arc::new(AtomicU64::new(0));
        let dropped_by_task = Arc::clone(&dropped);
        tokio::spawn(async move {
            let mut messages = Vec::with_capacity(Self::BATCH);
            while receive.recv_many(&mut messages, Self::BATCH).await > 0 {
                let mut events = Vec::new();
                let mut flushes = Vec::new();
                for message in messages.drain(..) {
                    match message {
                        Message::Event(event) => events.push(*event),
                        Message::Flush(done) => flushes.push(done),
                    }
                }
                if store.insert_events(&events).await.is_err() {
                    dropped_by_task.fetch_add(events.len() as u64, Ordering::Relaxed);
                }
                for done in flushes {
                    let _ = done.send(());
                }
            }
        });
        EventWriter { queue, dropped }
    }

    /// Waits until every event recorded before this call is written or
    /// dropped. For shutdown and for tests.
    pub async fn flush(&self) {
        let (done, wait) = oneshot::channel();
        if self.queue.send(Message::Flush(done)).await.is_ok() {
            let _ = wait.await;
        }
    }

    /// How many events were dropped since the writer started.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

impl EventSink for EventWriter {
    fn record(&self, event: Event) {
        if self
            .queue
            .try_send(Message::Event(Box::new(event)))
            .is_err()
        {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}
