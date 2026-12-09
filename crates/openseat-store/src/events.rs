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

    fn flush(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(EventWriter::flush(self))
    }
}
