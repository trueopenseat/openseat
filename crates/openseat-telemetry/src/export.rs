//! Batched export that never makes a caller wait.
//!
//! Spans and log records go into a bounded queue; one thread per signal
//! takes batches from it and hands them to the exporter. What does not fit
//! in the queue, and what the collector does not take, is dropped and
//! counted. The queue is written here, rather than taken from the SDK,
//! because the SDK's own does not say how much it dropped.

use crate::metrics::{DropCounts, Signal};
use opentelemetry::InstrumentationScope;
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::error::{OTelSdkError, OTelSdkResult};
use opentelemetry_sdk::logs::{LogBatch, LogExporter, LogProcessor, SdkLogRecord};
use opentelemetry_sdk::metrics::Temporality;
use opentelemetry_sdk::metrics::data::ResourceMetrics;
use opentelemetry_sdk::metrics::exporter::PushMetricExporter;
use opentelemetry_sdk::trace::{Span, SpanData, SpanExporter, SpanProcessor};
use std::collections::VecDeque;
use std::fmt;
use std::future::Future;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::task::{Context, Poll, Wake, Waker};
use std::thread;
use std::time::{Duration, Instant};

/// The sizes and times of one queue.
#[derive(Clone, Copy, Debug)]
pub(crate) struct QueueConfig {
    /// Items held at most. More are dropped.
    pub capacity: usize,
    /// Items in one export.
    pub batch_size: usize,
    /// The longest an item waits before it is exported.
    pub delay: Duration,
}

impl Default for QueueConfig {
    fn default() -> Self {
        Self {
            capacity: 4096,
            batch_size: 512,
            delay: Duration::from_secs(2),
        }
    }
}

/// What the worker does with a batch.
pub(crate) trait BatchSink<T>: Send + 'static {
    /// Exports the batch. `false` if the collector did not take it.
    fn export(&mut self, batch: Vec<T>) -> bool;
    fn set_resource(&mut self, resource: &Resource);
    fn shutdown(&mut self);
}

struct State<T> {
    items: VecDeque<T>,
    resource: Option<Resource>,
    flushes_asked: u64,
    flushes_done: u64,
    /// No new items; export what is queued, then stop.
    closing: bool,
    /// Stop after the export in progress and drop the rest.
    abandon: bool,
    stopped: bool,
}

struct Shared<T> {
    state: Mutex<State<T>>,
    /// Wakes the worker.
    work: Condvar,
    /// Wakes those who wait for a flush or for the end.
    progress: Condvar,
    config: QueueConfig,
    signal: Signal,
    drops: Arc<DropCounts>,
}

impl<T> Shared<T> {
    /// The state, also after a panic elsewhere: telemetry must not take the
    /// process down with it.
    fn lock(&self) -> MutexGuard<'_, State<T>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The caller's side of a queue.
pub(crate) struct Queue<T> {
    shared: Arc<Shared<T>>,
}

impl<T> fmt::Debug for Queue<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Queue")
            .field("signal", &self.shared.signal)
            .finish_non_exhaustive()
    }
}

impl<T: Send + 'static> Queue<T> {
    /// Starts the worker thread. If the thread cannot be started, every
    /// item is dropped and counted.
    pub fn start(
        signal: Signal,
        config: QueueConfig,
        drops: Arc<DropCounts>,
        sink: impl BatchSink<T>,
    ) -> Self {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                items: VecDeque::new(),
                resource: None,
                flushes_asked: 0,
                flushes_done: 0,
                closing: false,
                abandon: false,
                stopped: false,
            }),
            work: Condvar::new(),
            progress: Condvar::new(),
            config,
            signal,
            drops,
        });
        let for_worker = shared.clone();
        let spawned = thread::Builder::new()
            .name(format!("openseat-otlp-{}", signal.as_str()))
            .spawn(move || worker(for_worker, sink));
        if spawned.is_err() {
            shared.lock().stopped = true;
        }
        Queue { shared }
    }

    /// Queues an item, or drops and counts it if the queue is full or
    /// closed. Never waits for the exporter.
    pub fn push(&self, item: T) {
        let mut state = self.shared.lock();
        if state.closing || state.stopped || state.items.len() >= self.shared.config.capacity {
            drop(state);
            self.shared.drops.add(self.shared.signal, 1);
            return;
        }
        state.items.push_back(item);
        let wake = state.items.len() >= self.shared.config.batch_size;
        drop(state);
        if wake {
            self.shared.work.notify_one();
        }
    }

    pub fn set_resource(&self, resource: &Resource) {
        self.shared.lock().resource = Some(resource.clone());
    }

    /// Exports what is queued now. `false` if that took longer than `limit`.
    pub fn flush(&self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        let mut state = self.shared.lock();
        state.flushes_asked += 1;
        let wanted = state.flushes_asked;
        self.shared.work.notify_one();
        while state.flushes_done < wanted && !state.stopped {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            state = self
                .shared
                .progress
                .wait_timeout(state, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        true
    }

    /// Exports what is queued and stops the worker. After `limit` the rest
    /// is dropped and counted, and `false` is returned; the worker then
    /// ends by itself after the export it is in.
    pub fn close(&self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        let mut state = self.shared.lock();
        state.closing = true;
        self.shared.work.notify_one();
        while !state.stopped {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                // Account for what is queued now: the worker may be inside
                // an export for a long time yet.
                state.abandon = true;
                let queued = state.items.len() as u64;
                state.items.clear();
                drop(state);
                self.shared.drops.add(self.shared.signal, queued);
                self.shared.work.notify_one();
                return false;
            };
            state = self
                .shared
                .progress
                .wait_timeout(state, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        true
    }
}

impl<T> Drop for Queue<T> {
    /// Lets the worker end when the provider is dropped without a shutdown.
    fn drop(&mut self) {
        let mut state = self.shared.lock();
        state.closing = true;
        state.abandon = true;
        drop(state);
        self.shared.work.notify_one();
    }
}

fn worker<T>(shared: Arc<Shared<T>>, mut sink: impl BatchSink<T>) {
    let config = shared.config;
    let mut failures = FailureLog::new(shared.signal);
    loop {
        let mut state = shared.lock();
        let idle = |s: &mut State<T>| {
            s.items.len() < config.batch_size
                && s.flushes_done == s.flushes_asked
                && !s.closing
                && !s.abandon
        };
        if idle(&mut state) {
            state = shared
                .work
                .wait_timeout_while(state, config.delay, idle)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        if state.abandon {
            let left = state.items.len() as u64;
            state.items.clear();
            state.stopped = true;
            drop(state);
            shared.drops.add(shared.signal, left);
            shared.progress.notify_all();
            sink.shutdown();
            return;
        }
        let flush_target = state.flushes_asked;
        let take = state.items.len().min(config.batch_size);
        let batch: Vec<T> = state.items.drain(..take).collect();
        let resource = state.resource.take();
        drop(state);

        if let Some(resource) = resource {
            sink.set_resource(&resource);
        }
        if !batch.is_empty() {
            let n = batch.len() as u64;
            if sink.export(batch) {
                failures.succeeded();
            } else {
                shared.drops.add(shared.signal, n);
                failures.failed(n);
            }
        }

        let mut state = shared.lock();
        if state.items.is_empty() {
            if state.flushes_done < flush_target {
                state.flushes_done = flush_target;
                shared.progress.notify_all();
            }
            if state.closing {
                // The exporter is shut down before the close is reported
                // done: a caller that exits right after `close` returns
                // must not cut the exporter's own shutdown short.
                drop(state);
                sink.shutdown();
                shared.lock().stopped = true;
                shared.progress.notify_all();
                return;
            }
        }
    }
}

/// Says in the Hub's log that the collector does not take data: at the
/// first failure, then at most once a minute, with the number dropped.
struct FailureLog {
    signal: Signal,
    last: Option<Instant>,
    since_last: u64,
    failing: bool,
}

impl FailureLog {
    const EVERY: Duration = Duration::from_secs(60);

    fn new(signal: Signal) -> Self {
        Self {
            signal,
            last: None,
            since_last: 0,
            failing: false,
        }
    }

    fn failed(&mut self, n: u64) {
        self.since_last += n;
        self.failing = true;
        if self.last.is_none_or(|t| t.elapsed() >= Self::EVERY) {
            tracing::warn!(
                signal = self.signal.as_str(),
                dropped = self.since_last,
                "the telemetry collector did not accept data, which was dropped; check \
                 telemetry.otlp_endpoint and the collector"
            );
            self.last = Some(Instant::now());
            self.since_last = 0;
        }
    }

    fn succeeded(&mut self) {
        if self.failing {
            self.failing = false;
            self.last = None;
            tracing::info!(
                signal = self.signal.as_str(),
                "the telemetry collector accepts data again"
            );
        }
    }
}

/// Runs a future on this thread. The exporters do blocking input and output
/// inside their futures, so nothing more than this is needed.
fn block_on<F: Future>(future: F) -> F::Output {
    struct Unpark(thread::Thread);
    impl Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = Waker::from(Arc::new(Unpark(thread::current())));
    let mut cx = Context::from_waker(&waker);
    let mut future = std::pin::pin!(future);
    loop {
        match future.as_mut().poll(&mut cx) {
            Poll::Ready(output) => return output,
            Poll::Pending => thread::park(),
        }
    }
}

fn result_of(done: bool, limit: Duration) -> OTelSdkResult {
    if done {
        Ok(())
    } else {
        Err(OTelSdkError::Timeout(limit))
    }
}

/// How long a flush that the SDK asks for may take.
const FLUSH_LIMIT: Duration = Duration::from_secs(5);

// Spans.

struct SpanSink<E>(E);

impl<E: SpanExporter + 'static> BatchSink<SpanData> for SpanSink<E> {
    fn export(&mut self, batch: Vec<SpanData>) -> bool {
        block_on(self.0.export(batch)).is_ok()
    }
    fn set_resource(&mut self, resource: &Resource) {
        self.0.set_resource(resource);
    }
    fn shutdown(&mut self) {
        let _ = self.0.shutdown_with_timeout(Duration::from_secs(1));
    }
}

/// A span processor over a counted queue.
#[derive(Debug)]
pub(crate) struct QueuedSpans {
    queue: Queue<SpanData>,
}

impl QueuedSpans {
    pub fn new(
        exporter: impl SpanExporter + 'static,
        config: QueueConfig,
        drops: Arc<DropCounts>,
    ) -> Self {
        Self {
            queue: Queue::start(Signal::Traces, config, drops, SpanSink(exporter)),
        }
    }
}

impl SpanProcessor for QueuedSpans {
    fn on_start(&self, _span: &mut Span, _cx: &opentelemetry::Context) {}

    fn on_end(&self, span: SpanData) {
        if span.span_context.is_sampled() {
            self.queue.push(span);
        }
    }

    fn force_flush(&self) -> OTelSdkResult {
        result_of(self.queue.flush(FLUSH_LIMIT), FLUSH_LIMIT)
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        result_of(self.queue.close(timeout), timeout)
    }

    fn set_resource(&mut self, resource: &Resource) {
        self.queue.set_resource(resource);
    }
}

// Log records.

type OwnedLog = (SdkLogRecord, InstrumentationScope);

struct LogSink<E>(E);

impl<E: LogExporter + 'static> BatchSink<OwnedLog> for LogSink<E> {
    fn export(&mut self, batch: Vec<OwnedLog>) -> bool {
        let refs: Vec<(&SdkLogRecord, &InstrumentationScope)> = batch
            .iter()
            .map(|(record, scope)| (record, scope))
            .collect();
        block_on(self.0.export(LogBatch::new(&refs))).is_ok()
    }
    fn set_resource(&mut self, resource: &Resource) {
        self.0.set_resource(resource);
    }
    fn shutdown(&mut self) {
        let _ = self.0.shutdown_with_timeout(Duration::from_secs(1));
    }
}

/// A log processor over a counted queue.
#[derive(Debug)]
pub(crate) struct QueuedLogs {
    queue: Queue<OwnedLog>,
}

impl QueuedLogs {
    pub fn new(
        exporter: impl LogExporter + 'static,
        config: QueueConfig,
        drops: Arc<DropCounts>,
    ) -> Self {
        Self {
            queue: Queue::start(Signal::Logs, config, drops, LogSink(exporter)),
        }
    }
}

impl LogProcessor for QueuedLogs {
    fn emit(&self, record: &mut SdkLogRecord, scope: &InstrumentationScope) {
        self.queue.push((record.clone(), scope.clone()));
    }

    fn force_flush(&self) -> OTelSdkResult {
        result_of(self.queue.flush(FLUSH_LIMIT), FLUSH_LIMIT)
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        result_of(self.queue.close(timeout), timeout)
    }

    fn set_resource(&mut self, resource: &Resource) {
        self.queue.set_resource(resource);
    }
}

// Metrics. The SDK's periodic reader has a thread of its own and no queue;
// only failed exports need counting.

/// Counts the metrics of exports the collector did not take.
pub(crate) struct CountedMetrics<E> {
    inner: E,
    drops: Arc<DropCounts>,
}

impl<E> CountedMetrics<E> {
    pub fn new(inner: E, drops: Arc<DropCounts>) -> Self {
        Self { inner, drops }
    }
}

impl<E: PushMetricExporter> PushMetricExporter for CountedMetrics<E> {
    async fn export(&self, metrics: &ResourceMetrics) -> OTelSdkResult {
        let result = self.inner.export(metrics).await;
        if result.is_err() {
            let n: usize = metrics.scope_metrics().map(|s| s.metrics().count()).sum();
            self.drops.add(Signal::Metrics, n as u64);
        }
        result
    }

    fn force_flush(&self) -> OTelSdkResult {
        self.inner.force_flush()
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        self.inner.shutdown_with_timeout(timeout)
    }

    fn temporality(&self) -> Temporality {
        self.inner.temporality()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    /// A sink that records what it gets, can fail, and can be slow.
    #[derive(Clone, Default)]
    struct Probe {
        got: Arc<Mutex<Vec<Vec<u32>>>>,
        fail: Arc<AtomicBool>,
        slow_ms: Arc<AtomicU64>,
        shut: Arc<AtomicBool>,
    }

    impl Probe {
        fn total(&self) -> usize {
            self.got.lock().unwrap().iter().map(Vec::len).sum()
        }
    }

    impl BatchSink<u32> for Probe {
        fn export(&mut self, batch: Vec<u32>) -> bool {
            thread::sleep(Duration::from_millis(self.slow_ms.load(Ordering::SeqCst)));
            if self.fail.load(Ordering::SeqCst) {
                return false;
            }
            self.got.lock().unwrap().push(batch);
            true
        }
        fn set_resource(&mut self, _resource: &Resource) {}
        fn shutdown(&mut self) {
            self.shut.store(true, Ordering::SeqCst);
        }
    }

    fn queue(
        capacity: usize,
        batch_size: usize,
        delay_ms: u64,
        probe: &Probe,
    ) -> (Queue<u32>, Arc<DropCounts>) {
        let drops = Arc::new(DropCounts::default());
        let q = Queue::start(
            Signal::Traces,
            QueueConfig {
                capacity,
                batch_size,
                delay: Duration::from_millis(delay_ms),
            },
            drops.clone(),
            probe.clone(),
        );
        (q, drops)
    }

    #[test]
    fn items_are_exported_in_order_in_batches_of_the_set_size() {
        let probe = Probe::default();
        let (q, drops) = queue(100, 10, 10_000, &probe);
        for i in 0..35 {
            q.push(i);
        }
        assert!(q.flush(Duration::from_secs(5)));
        let got = probe.got.lock().unwrap().clone();
        assert!(got.iter().all(|b| b.len() <= 10));
        assert_eq!(got.concat(), (0..35).collect::<Vec<_>>());
        assert_eq!(drops.total(), 0);
    }

    #[test]
    fn an_item_is_exported_after_the_delay_without_a_flush() {
        let probe = Probe::default();
        let (q, _drops) = queue(100, 10, 50, &probe);
        q.push(1);
        let start = Instant::now();
        while probe.total() == 0 {
            assert!(start.elapsed() < Duration::from_secs(5));
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn what_does_not_fit_in_the_queue_is_dropped_and_counted_and_the_caller_does_not_wait() {
        let probe = Probe::default();
        probe.slow_ms.store(300, Ordering::SeqCst);
        let (q, drops) = queue(50, 10, 10_000, &probe);
        let start = Instant::now();
        for i in 0..10_000 {
            q.push(i);
        }
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "{:?}",
            start.elapsed()
        );
        probe.slow_ms.store(0, Ordering::SeqCst);
        assert!(q.close(Duration::from_secs(10)));
        let exported = probe.total() as u64;
        assert!(exported >= 50, "{exported}");
        assert_eq!(exported + drops.get(Signal::Traces), 10_000);
        assert_eq!(drops.get(Signal::Logs), 0);
    }

    #[test]
    fn a_batch_the_collector_refuses_is_dropped_and_counted() {
        let probe = Probe::default();
        probe.fail.store(true, Ordering::SeqCst);
        let (q, drops) = queue(100, 10, 10_000, &probe);
        for i in 0..25 {
            q.push(i);
        }
        assert!(q.flush(Duration::from_secs(5)));
        assert_eq!(drops.get(Signal::Traces), 25);

        // The collector comes back: later items arrive.
        probe.fail.store(false, Ordering::SeqCst);
        q.push(99);
        assert!(q.flush(Duration::from_secs(5)));
        assert_eq!(probe.got.lock().unwrap().concat(), [99]);
        assert_eq!(drops.get(Signal::Traces), 25);
    }

    #[test]
    fn closing_exports_the_rest_and_shuts_the_exporter_down() {
        let probe = Probe::default();
        let (q, drops) = queue(100, 10, 10_000, &probe);
        for i in 0..7 {
            q.push(i);
        }
        // A generous limit: closing returns as soon as the queue is empty,
        // and a loaded machine once took longer than five seconds.
        assert!(q.close(Duration::from_secs(60)));
        assert_eq!(probe.total(), 7);
        assert!(probe.shut.load(Ordering::SeqCst));

        // After the end, items are dropped and counted, not lost in silence.
        q.push(8);
        assert_eq!(drops.get(Signal::Traces), 1);
        assert!(q.flush(Duration::from_secs(1)));
        assert!(q.close(Duration::from_secs(1)));
    }

    #[test]
    fn closing_returns_at_its_limit_when_the_exporter_is_stuck_and_counts_the_rest() {
        let probe = Probe::default();
        probe.slow_ms.store(1500, Ordering::SeqCst);
        let (q, drops) = queue(100, 1, 10_000, &probe);
        for i in 0..20 {
            q.push(i);
        }
        let start = Instant::now();
        assert!(!q.close(Duration::from_millis(100)));
        let took = start.elapsed();
        assert!(took < Duration::from_millis(1000), "{took:?}");

        // The worker ends by itself and accounts for every item.
        let start = Instant::now();
        while !probe.shut.load(Ordering::SeqCst) {
            assert!(start.elapsed() < Duration::from_secs(5));
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(probe.total() as u64 + drops.get(Signal::Traces), 20);
        assert!(drops.get(Signal::Traces) >= 17);
    }

    #[test]
    fn a_flush_gives_up_at_its_limit() {
        let probe = Probe::default();
        probe.slow_ms.store(2000, Ordering::SeqCst);
        let (q, _drops) = queue(100, 10, 10_000, &probe);
        q.push(1);
        let start = Instant::now();
        assert!(!q.flush(Duration::from_millis(50)));
        assert!(start.elapsed() < Duration::from_millis(1000));
    }

    #[test]
    fn dropping_the_queue_ends_its_worker() {
        let probe = Probe::default();
        let (q, _drops) = queue(100, 10, 10_000, &probe);
        q.push(1);
        drop(q);
        let start = Instant::now();
        while !probe.shut.load(Ordering::SeqCst) {
            assert!(start.elapsed() < Duration::from_secs(5));
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_future_that_is_woken_from_another_thread_completes() {
        let (tx, rx) = std::sync::mpsc::channel::<Waker>();
        thread::spawn(move || {
            let waker = rx.recv().unwrap();
            thread::sleep(Duration::from_millis(20));
            waker.wake();
        });
        let mut sent = false;
        let started = Instant::now();
        let value = block_on(std::future::poll_fn(move |cx| {
            if !sent {
                sent = true;
                tx.send(cx.waker().clone()).unwrap();
                return Poll::Pending;
            }
            if started.elapsed() < Duration::from_millis(15) {
                return Poll::Pending;
            }
            Poll::Ready(7)
        }));
        assert_eq!(value, 7);
    }
}
