//! The event sink: a queue in front of the event log of any store.

use crate::repo::EventRepo;
use openseat_types::event::{Event, EventSink};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::{mpsc, oneshot};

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
    /// How many events were dropped when a flush last looked.
    told: Arc<AtomicU64>,
}

impl EventWriter {
    /// Events the queue holds before new ones are dropped.
    pub const QUEUE: usize = 4096;
    const BATCH: usize = 256;

    /// Starts the writing task on the current runtime.
    pub fn start<S: EventRepo + Clone + 'static>(store: S) -> EventWriter {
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
        EventWriter {
            queue,
            dropped,
            told: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Waits until every event recorded before this call is written or
    /// dropped. Whether all of them were written (stage 5, C127(2)):
    /// `false` when an event was dropped since the flush before this
    /// one, because the queue was full or the store refused a batch, or
    /// when the writing task has ended. Of two flushes at one time, one
    /// is told of a drop; the other may be answered `true`.
    pub async fn flush(&self) -> bool {
        let (done, wait) = oneshot::channel();
        let answered = self.queue.send(Message::Flush(done)).await.is_ok() && wait.await.is_ok();
        let dropped = self.dropped();
        let told = self.told.fetch_max(dropped, Ordering::Relaxed);
        answered && dropped <= told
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

    fn flush(&self) -> Pin<Box<dyn Future<Output = bool> + Send + '_>> {
        Box::pin(EventWriter::flush(self))
    }

    /// Nothing: the event log has the event, and this queue would only
    /// write it there again. A full queue has dropped nothing then
    /// (stage 5, C130(4)).
    fn record_stored(&self, _event: Event) {}
}

/// The pattern that the detail of an event of the deployment's end
/// matches (stage 5, C130(2)): the detail is written without spaces, and
/// a quotation mark inside a text of it is written with a backslash
/// before it, so only the member `deployment` itself can match.
pub(crate) fn end_of(deployment: openseat_types::id::DeploymentId) -> String {
    format!("%\"deployment\":\"{deployment}\"%")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Millis;
    use crate::repo::{StoreError, StoreResult};
    use openseat_types::id::{EventId, SpaceId};
    use std::sync::atomic::AtomicBool;

    /// An event log that refuses every batch while `refuses` is set.
    #[derive(Clone, Default)]
    struct Refusing {
        refuses: Arc<AtomicBool>,
        stored: Arc<AtomicU64>,
    }

    impl EventRepo for Refusing {
        async fn insert_events(&self, events: &[Event]) -> StoreResult<()> {
            if self.refuses.load(Ordering::SeqCst) {
                return Err(StoreError::Unavailable("refused by the test".to_owned()));
            }
            self.stored.fetch_add(events.len() as u64, Ordering::SeqCst);
            Ok(())
        }

        async fn list_events(
            &self,
            _space: Option<SpaceId>,
            _before: Option<EventId>,
            _limit: u32,
        ) -> StoreResult<Vec<Event>> {
            Ok(Vec::new())
        }

        async fn delete_events_before(&self, _cutoff: Millis) -> StoreResult<u64> {
            Ok(0)
        }

        async fn insert_end_event(
            &self,
            _deployment: openseat_types::id::DeploymentId,
            _event: &Event,
        ) -> StoreResult<bool> {
            Ok(false)
        }

        async fn end_event_stored(
            &self,
            _deployment: openseat_types::id::DeploymentId,
            _kind: &str,
        ) -> StoreResult<bool> {
            Ok(false)
        }
    }

    /// [C127(2)] The flush says whether an event was dropped since the
    /// flush before it: a batch the store refused is one, and so is an
    /// event that found the queue full.
    #[tokio::test]
    async fn a_flush_says_whether_an_event_was_dropped_since_the_flush_before() {
        let store = Refusing::default();
        let writer = EventWriter::start(store.clone());
        assert!(writer.flush().await, "nothing was recorded");
        writer.record(Event::new("test.one", 1));
        assert!(writer.flush().await);
        assert_eq!(store.stored.load(Ordering::SeqCst), 1);

        // The store refuses the batch: the event is dropped.
        store.refuses.store(true, Ordering::SeqCst);
        writer.record(Event::new("test.two", 2));
        assert!(!writer.flush().await, "a dropped event was not told");
        assert_eq!(writer.dropped(), 1);
        // The drop is told once; the next flush is about what came after.
        store.refuses.store(false, Ordering::SeqCst);
        assert!(writer.flush().await);
        writer.record(Event::new("test.three", 3));
        assert!(writer.flush().await);
        assert_eq!(store.stored.load(Ordering::SeqCst), 2);

        // A full queue: the events over its size are dropped as they
        // are recorded. This test's thread is the runtime's only one,
        // so the writing task takes nothing meanwhile.
        for at in 0..=EventWriter::QUEUE {
            writer.record(Event::new("test.many", i64::try_from(at).unwrap()));
        }
        assert_eq!(writer.dropped(), 2);
        assert!(!writer.flush().await);
        assert!(writer.flush().await);
    }

    /// [C130(4)] A copy of an event that the caller stored itself is
    /// not counted as dropped when the queue has no room for it: the
    /// store has the event.
    #[tokio::test]
    async fn a_copy_of_a_stored_event_is_not_counted_as_dropped() {
        let store = Refusing::default();
        let writer = EventWriter::start(store.clone());
        // The queue is full: this test's thread is the runtime's only
        // one, so the writing task takes nothing meanwhile.
        for at in 0..EventWriter::QUEUE {
            writer.record(Event::new("test.many", i64::try_from(at).unwrap()));
        }
        assert_eq!(writer.dropped(), 0);
        writer.record_stored(Event::new("deployment.failed", 1));
        assert_eq!(writer.dropped(), 0, "the copy was counted as dropped");
        assert!(writer.flush().await);
        // It is not written a second time either.
        assert_eq!(
            store.stored.load(Ordering::SeqCst),
            EventWriter::QUEUE as u64
        );
    }
}
