//! One initialisation of tracing and OpenTelemetry.
//!
//! Log records always go to standard error. With `telemetry.otlp_endpoint`
//! set, spans, metrics and log records also go to that collector over
//! OTLP (HTTP with protobuf). Export happens on threads of its own, from
//! bounded queues: a collector that is slow or away costs the Hub nothing
//! but the data, which is counted in `openseat.telemetry.dropped`.

use crate::export::{CountedMetrics, QueueConfig, QueuedLogs, QueuedSpans};
use crate::logtail::{LineSink, LogLine, Refused};
use crate::metrics::{DropCounts, Metrics, attr};
use opentelemetry::logs::{AnyValue, LogRecord as _, Logger as _, LoggerProvider as _};
use opentelemetry::metrics::MeterProvider as _;
use opentelemetry::trace::TracerProvider as _;
use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use opentelemetry_otlp::{LogExporter, MetricExporter, SpanExporter, WithExportConfig};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::logs::{SdkLogger, SdkLoggerProvider};
use opentelemetry_sdk::metrics::{PeriodicReader, SdkMeterProvider};
use opentelemetry_sdk::trace::SdkTracerProvider;
use std::fmt;
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};
use tracing::{Level, Metadata, Subscriber};
use tracing_subscriber::filter::{LevelFilter, filter_fn};
use tracing_subscriber::layer::{Layer as _, SubscriberExt as _};

/// The name of the instrumentation scope of everything the Hub records.
const SCOPE: &str = "openseat";

/// What the set-up needs to know.
#[derive(Clone, Debug)]
pub struct TelemetryConfig {
    /// `telemetry.otlp_endpoint`: the collector's base URL, such as
    /// `http://127.0.0.1:4318`. Nothing is exported when it is `None`.
    pub otlp_endpoint: Option<String>,
    /// `service.name` of everything exported.
    pub service_name: String,
    /// `service.version`.
    pub service_version: String,
    /// The least severe level written to standard error.
    pub stderr_level: Level,
}

impl TelemetryConfig {
    pub fn new(
        otlp_endpoint: Option<String>,
        service_name: impl Into<String>,
        service_version: impl Into<String>,
    ) -> Self {
        Self {
            otlp_endpoint,
            service_name: service_name.into(),
            service_version: service_version.into(),
            stderr_level: Level::INFO,
        }
    }
}

/// Why telemetry could not be set up. All of these are for the operator.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SetupError {
    /// `telemetry.otlp_endpoint` is not a URL this build can send to.
    Endpoint(String),
    /// An exporter could not be created.
    Exporter(String),
    /// `init` was called a second time, or something else installed a
    /// global `tracing` subscriber first.
    AlreadyInitialised,
}

impl fmt::Display for SetupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SetupError::Endpoint(m) => write!(f, "telemetry.otlp_endpoint: {m}"),
            SetupError::Exporter(m) => write!(
                f,
                "the telemetry exporter could not be created ({m}); correct \
                 telemetry.otlp_endpoint, or remove it to run without export"
            ),
            SetupError::AlreadyInitialised => f.write_str(
                "telemetry was already set up in this process; call init once, at start",
            ),
        }
    }
}

impl std::error::Error for SetupError {}

/// Sizes and times that tests shorten.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Tuning {
    pub queue: QueueConfig,
    /// The longest one request to the collector may take.
    pub export_timeout: Duration,
    /// How often metrics are sent.
    pub metric_interval: Duration,
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            queue: QueueConfig::default(),
            export_timeout: Duration::from_secs(5),
            metric_interval: Duration::from_secs(30),
        }
    }
}

struct Pipelines {
    tracer_provider: SdkTracerProvider,
    meter_provider: SdkMeterProvider,
    logger_provider: SdkLoggerProvider,
}

/// What `init` returns: the instruments, and the means to flush at the end.
pub struct Telemetry {
    metrics: Metrics,
    drops: Arc<DropCounts>,
    line_sink: Option<Arc<dyn LineSink>>,
    pipelines: Mutex<Option<Pipelines>>,
}

impl fmt::Debug for Telemetry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Telemetry")
            .field("exporting", &self.exporting())
            .finish_non_exhaustive()
    }
}

/// Sets up telemetry for the process: the global `tracing` subscriber, the
/// global OpenTelemetry providers and the W3C trace context propagator.
/// Call once, before anything is logged.
///
/// Fails only for a configuration that cannot work. A collector that is not
/// reachable is not a failure, now or later.
pub fn init(config: &TelemetryConfig) -> Result<Telemetry, SetupError> {
    let (telemetry, subscriber) = build(config)?;
    tracing::subscriber::set_global_default(subscriber)
        .map_err(|_| SetupError::AlreadyInitialised)?;
    opentelemetry::global::set_text_map_propagator(
        opentelemetry_sdk::propagation::TraceContextPropagator::new(),
    );
    if let Some(p) = telemetry.lock().as_ref() {
        opentelemetry::global::set_tracer_provider(p.tracer_provider.clone());
        opentelemetry::global::set_meter_provider(p.meter_provider.clone());
    }
    Ok(telemetry)
}

/// The same as [`init`] without touching anything global: the caller
/// installs the subscriber. For tests and for programs that embed the Hub.
pub fn build(
    config: &TelemetryConfig,
) -> Result<(Telemetry, Box<dyn Subscriber + Send + Sync>), SetupError> {
    build_with(config, Tuning::default())
}

pub(crate) fn build_with(
    config: &TelemetryConfig,
    tuning: Tuning,
) -> Result<(Telemetry, Box<dyn Subscriber + Send + Sync>), SetupError> {
    let drops = Arc::new(DropCounts::default());
    let pipelines = match config.otlp_endpoint.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(endpoint) => Some(pipelines(config, endpoint, tuning, &drops)?),
    };

    let metrics = match &pipelines {
        Some(p) => Metrics::new(&p.meter_provider.meter(SCOPE), drops.clone()),
        None => {
            let none = opentelemetry::metrics::noop::NoopMeterProvider::new();
            Metrics::new(&none.meter(SCOPE), drops.clone())
        }
    };
    let line_sink = pipelines.as_ref().map(|p| {
        Arc::new(OtlpLines {
            logger: p.logger_provider.logger("openseat.logtail"),
        }) as Arc<dyn LineSink>
    });

    let stderr = tracing_subscriber::fmt::layer()
        .with_writer(std::io::stderr)
        .with_filter(LevelFilter::from_level(config.stderr_level));
    let spans = pipelines.as_ref().map(|p| {
        tracing_opentelemetry::layer()
            .with_tracer(p.tracer_provider.tracer(SCOPE))
            .with_filter(filter_fn(exported))
    });
    // The one bridge from `tracing` events to OpenTelemetry log records.
    let logs = pipelines.as_ref().map(|p| {
        OpenTelemetryTracingBridge::new(&p.logger_provider).with_filter(filter_fn(exported))
    });
    let subscriber = tracing_subscriber::registry()
        .with(stderr)
        .with(spans)
        .with(logs);

    let telemetry = Telemetry {
        metrics,
        drops,
        line_sink,
        pipelines: Mutex::new(pipelines),
    };
    Ok((telemetry, Box::new(subscriber)))
}

/// What is exported: the Hub's own spans and events at `INFO` and above.
/// The export path's own events are left out, since exporting them would
/// produce more of them without end.
fn exported(meta: &Metadata<'_>) -> bool {
    is_exported(*meta.level(), meta.target())
}

fn is_exported(level: Level, target: &str) -> bool {
    if level > Level::INFO {
        return false;
    }
    !EXPORT_PATH.iter().any(|prefix| {
        target
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with([':', '_', '-']))
    })
}

const EXPORT_PATH: &[&str] = &[
    "opentelemetry",
    "openseat_telemetry::export",
    "reqwest",
    "hyper",
    "hyper_util",
    "h2",
];

/// The collector's base URL without a trailing slash.
fn base_url(endpoint: &str) -> Result<&str, SetupError> {
    let fix = "give the collector's OTLP/HTTP address, such as http://127.0.0.1:4318";
    if endpoint.starts_with("https://") {
        return Err(SetupError::Endpoint(format!(
            "this build sends telemetry over plain HTTP only; run a collector on this host or a \
             trusted network and {fix}"
        )));
    }
    let Some(rest) = endpoint.strip_prefix("http://") else {
        return Err(SetupError::Endpoint(format!(
            "\"{endpoint}\" is not an http:// URL; {fix}"
        )));
    };
    let host = rest.split('/').next().unwrap_or_default();
    if host.is_empty()
        || endpoint
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '?' || c == '#')
    {
        return Err(SetupError::Endpoint(format!(
            "\"{endpoint}\" is not a usable URL; {fix}"
        )));
    }
    Ok(endpoint.trim_end_matches('/'))
}

fn pipelines(
    config: &TelemetryConfig,
    endpoint: &str,
    tuning: Tuning,
    drops: &Arc<DropCounts>,
) -> Result<Pipelines, SetupError> {
    let base = base_url(endpoint)?;
    let failed = |e: &dyn fmt::Display| SetupError::Exporter(e.to_string());
    let resource = Resource::builder()
        .with_service_name(config.service_name.clone())
        .with_attribute(opentelemetry::KeyValue::new(
            "service.version",
            config.service_version.clone(),
        ))
        .build();

    // The exporters' HTTP client is the one of the whole program. Where
    // another crate has it built with TLS and without a choice of
    // cryptography (`openseat-auth` does, for sign-in providers), it
    // cannot be made before the choice is: it would panic. Making the
    // choice twice does no harm.
    let _ = rustls::crypto::ring::default_provider().install_default();

    let spans = SpanExporter::builder()
        .with_http()
        .with_endpoint(format!("{base}/v1/traces"))
        .with_timeout(tuning.export_timeout)
        .build()
        .map_err(|e| failed(&e))?;
    let metrics = MetricExporter::builder()
        .with_http()
        .with_endpoint(format!("{base}/v1/metrics"))
        .with_timeout(tuning.export_timeout)
        .build()
        .map_err(|e| failed(&e))?;
    let logs = LogExporter::builder()
        .with_http()
        .with_endpoint(format!("{base}/v1/logs"))
        .with_timeout(tuning.export_timeout)
        .build()
        .map_err(|e| failed(&e))?;

    let tracer_provider = SdkTracerProvider::builder()
        .with_resource(resource.clone())
        .with_span_processor(QueuedSpans::new(spans, tuning.queue, drops.clone()))
        .build();
    let meter_provider = SdkMeterProvider::builder()
        .with_resource(resource.clone())
        .with_reader(
            PeriodicReader::builder(CountedMetrics::new(metrics, drops.clone()))
                .with_interval(tuning.metric_interval)
                .build(),
        )
        .build();
    let logger_provider = SdkLoggerProvider::builder()
        .with_resource(resource)
        .with_log_processor(QueuedLogs::new(logs, tuning.queue, drops.clone()))
        .build();
    Ok(Pipelines {
        tracer_provider,
        meter_provider,
        logger_provider,
    })
}

impl Telemetry {
    /// The instruments of the specification.
    pub fn metrics(&self) -> &Metrics {
        &self.metrics
    }

    /// What was dropped so far, by signal.
    pub fn dropped(&self) -> &Arc<DropCounts> {
        &self.drops
    }

    /// Whether a collector endpoint is configured.
    pub fn exporting(&self) -> bool {
        self.lock().is_some()
    }

    /// Where `LogTail` sends the lines of instances and builds. `None`
    /// without a collector endpoint.
    pub fn line_sink(&self) -> Option<Arc<dyn LineSink>> {
        self.line_sink.clone()
    }

    /// Sends what is queued and stops exporting. Returns after `limit` at
    /// the latest; `false` if not everything was sent by then, in which
    /// case the rest is dropped and counted. Later calls do nothing.
    pub fn shutdown(&self, limit: Duration) -> bool {
        let Some(pipelines) = self.lock().take() else {
            return true;
        };
        let deadline = Instant::now() + limit;
        let (done, wait) = mpsc::channel::<bool>();
        let Pipelines {
            tracer_provider,
            meter_provider,
            logger_provider,
        } = pipelines;
        // Each signal on a thread of its own: one that is stuck does not
        // take the time of the others, and the SDK's metric reader has no
        // time limit of its own.
        // The queues get a little less than the limit, so that they have
        // counted what they give up on before this function returns.
        let inner = limit.mul_f32(0.9);
        let jobs: [Box<dyn FnOnce() -> bool + Send>; 3] = [
            Box::new(move || tracer_provider.shutdown_with_timeout(inner).is_ok()),
            Box::new(move || logger_provider.shutdown_with_timeout(inner).is_ok()),
            Box::new(move || meter_provider.shutdown_with_timeout(inner).is_ok()),
        ];
        let mut started = 0;
        for (i, job) in jobs.into_iter().enumerate() {
            let done = done.clone();
            let spawned = thread::Builder::new()
                .name(format!("openseat-otlp-end-{i}"))
                .spawn(move || {
                    let _ = done.send(job());
                });
            started += usize::from(spawned.is_ok());
        }
        drop(done);
        let mut all = started == 3;
        for _ in 0..started {
            let left = deadline.saturating_duration_since(Instant::now());
            match wait.recv_timeout(left) {
                Ok(ok) => all &= ok,
                Err(_) => return false,
            }
        }
        all
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Pipelines>> {
        self.pipelines.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Lines of instance and build output as OpenTelemetry log records.
struct OtlpLines {
    logger: SdkLogger,
}

impl LineSink for OtlpLines {
    fn export(&self, line: LogLine) -> Result<(), Refused> {
        let mut record = self.logger.create_log_record();
        record.set_observed_timestamp(line.observed);
        record.set_body(AnyValue::from(line.body));
        let a = &line.attributes;
        record.add_attribute(attr::SPACE, a.space.clone());
        if let Some(version) = &a.version {
            record.add_attribute(attr::VERSION, version.clone());
        }
        if let Some(instance) = &a.instance {
            record.add_attribute(attr::INSTANCE, instance.clone());
        }
        record.add_attribute(attr::STREAM, a.stream.clone());
        if line.truncated {
            record.add_attribute("openseat.truncated", true);
        }
        // The queue behind the logger counts what it cannot take.
        self.logger.emit(record);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logtail::LineAttributes;
    use crate::metrics::Signal;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::time::SystemTime;

    fn config(endpoint: Option<String>) -> TelemetryConfig {
        TelemetryConfig::new(endpoint, "openseat-test", "1.2.3")
    }

    fn quick() -> Tuning {
        Tuning {
            queue: QueueConfig {
                capacity: 2048,
                batch_size: 256,
                delay: Duration::from_millis(20),
            },
            export_timeout: Duration::from_secs(2),
            metric_interval: Duration::from_millis(50),
        }
    }

    /// An address on which nothing listens.
    fn refusing_endpoint() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        format!("http://127.0.0.1:{port}")
    }

    fn line(body: &str) -> LogLine {
        LogLine {
            body: body.into(),
            truncated: false,
            observed: SystemTime::now(),
            attributes: Arc::new(LineAttributes {
                space: "demo-space".into(),
                version: Some("version-7".into()),
                instance: Some("instance-9".into()),
                stream: "stderr".into(),
            }),
        }
    }

    fn record(telemetry: &Telemetry, spans: usize) {
        for i in 0..spans {
            let span = tracing::info_span!("proxy.request", "openseat.space" = "demo-space", i);
            let _entered = span.enter();
            if i % 100 == 0 {
                tracing::info!(i, "a hub log record");
            }
            telemetry
                .metrics()
                .request(Duration::from_millis(3), "GET", 200, Some("demo-space"));
        }
        telemetry
            .metrics()
            .instance_crash("demo-space", "instance.lost");
    }

    fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let start = Instant::now();
        while !done() {
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "waited for {what}"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn with_a_collector_that_refuses_connections_recording_does_not_block_and_drops_are_counted() {
        let (telemetry, subscriber) =
            build_with(&config(Some(refusing_endpoint())), quick()).unwrap();
        assert!(telemetry.exporting());
        let sink = telemetry.line_sink().unwrap();

        let start = Instant::now();
        tracing::subscriber::with_default(subscriber, || {
            record(&telemetry, 5000);
            for i in 0..1000 {
                sink.export(line(&format!("line {i}"))).unwrap();
            }
        });
        let took = start.elapsed();
        assert!(took < Duration::from_secs(3), "recording took {took:?}");

        let drops = telemetry.dropped().clone();
        wait_until("drops of every signal", || {
            Signal::ALL.iter().all(|s| drops.get(*s) > 0)
        });

        let start = Instant::now();
        telemetry.shutdown(Duration::from_secs(3));
        let took = start.elapsed();
        assert!(took < Duration::from_millis(3500), "shutdown took {took:?}");

        // Nothing arrived anywhere, so every span and record is counted:
        // at once, but for a batch that was on its way when the limit
        // passed.
        wait_until("the last batches to give up", || {
            drops.get(Signal::Traces) == 5000 && drops.get(Signal::Logs) == 50 + 1000
        });
        thread::sleep(Duration::from_millis(100));
        assert_eq!(drops.get(Signal::Traces), 5000);
        assert_eq!(drops.get(Signal::Logs), 50 + 1000);
    }

    #[test]
    fn with_a_collector_that_never_answers_shutdown_returns_at_its_limit() {
        // Accepts connections and says nothing.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let held = Arc::new(Mutex::new(Vec::<TcpStream>::new()));
        let holder = held.clone();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                holder.lock().unwrap().push(stream);
            }
        });

        let tuning = Tuning {
            export_timeout: Duration::from_secs(30),
            ..quick()
        };
        let (telemetry, subscriber) = build_with(&config(Some(endpoint)), tuning).unwrap();
        let start = Instant::now();
        tracing::subscriber::with_default(subscriber, || record(&telemetry, 3000));
        assert!(start.elapsed() < Duration::from_secs(3));
        wait_until("a connection to the silent collector", || {
            !held.lock().unwrap().is_empty()
        });

        let start = Instant::now();
        let complete = telemetry.shutdown(Duration::from_millis(400));
        let took = start.elapsed();
        assert!(!complete);
        assert!(took >= Duration::from_millis(350), "{took:?}");
        assert!(took < Duration::from_millis(1500), "{took:?}");

        // What was still queued is counted at once; the batch in flight is
        // counted when its request gives up.
        assert!(telemetry.dropped().get(Signal::Traces) >= 3000 - 256);
        // A second shutdown has nothing to do.
        assert!(telemetry.shutdown(Duration::from_millis(10)));
    }

    /// Path and body of each request.
    type Requests = Mutex<Vec<(String, Vec<u8>)>>;

    /// A collector that takes everything and remembers path and body.
    fn collector() -> (String, Arc<Requests>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let store = seen.clone();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let store = store.clone();
                thread::spawn(move || serve(stream, &store));
            }
        });
        (endpoint, seen)
    }

    fn serve(mut stream: TcpStream, store: &Requests) {
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            let head_end = loop {
                if let Some(at) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                    break at + 4;
                }
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => return,
                    Ok(n) => buffer.extend_from_slice(&chunk[..n]),
                }
            };
            let head = String::from_utf8_lossy(&buffer[..head_end]).into_owned();
            let path = head.split(' ').nth(1).unwrap_or_default().to_owned();
            let length: usize = head
                .lines()
                .find_map(|l| {
                    let (name, value) = l.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse().ok())?
                })
                .unwrap_or(0);
            while buffer.len() < head_end + length {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => return,
                    Ok(n) => buffer.extend_from_slice(&chunk[..n]),
                }
            }
            let body = buffer[head_end..head_end + length].to_vec();
            buffer.drain(..head_end + length);
            store.lock().unwrap().push((path, body));
            let answer = "HTTP/1.1 200 OK\r\ncontent-type: application/x-protobuf\r\ncontent-length: 0\r\n\r\n";
            if stream.write_all(answer.as_bytes()).is_err() {
                return;
            }
        }
    }

    fn contains(haystack: &[u8], needle: &str) -> bool {
        haystack
            .windows(needle.len())
            .any(|w| w == needle.as_bytes())
    }

    #[test]
    fn with_a_collector_spans_metrics_and_logs_arrive_on_their_paths_and_nothing_is_dropped() {
        let (endpoint, seen) = collector();
        // A trailing slash in the setting does not double the slash.
        let (telemetry, subscriber) =
            build_with(&config(Some(format!("{endpoint}/"))), quick()).unwrap();
        tracing::subscriber::with_default(subscriber, || {
            record(&telemetry, 300);
            tracing::debug!("a debug record that is not exported");
            tracing::warn!(target: "opentelemetry_sdk", "an event of the export path itself");
        });
        telemetry
            .line_sink()
            .unwrap()
            .export(line("output of the application"))
            .unwrap();
        thread::sleep(Duration::from_millis(120));
        assert!(telemetry.shutdown(Duration::from_secs(10)));

        let seen = seen.lock().unwrap();
        let bodies = |path: &str| -> Vec<u8> {
            seen.iter()
                .filter(|(p, _)| p == path)
                .flat_map(|(_, body)| body.clone())
                .collect()
        };
        let traces = bodies("/v1/traces");
        let metrics = bodies("/v1/metrics");
        let logs = bodies("/v1/logs");
        let paths: std::collections::BTreeSet<&str> =
            seen.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(
            paths.into_iter().collect::<Vec<_>>(),
            ["/v1/logs", "/v1/metrics", "/v1/traces"]
        );

        for (name, body) in [("traces", &traces), ("metrics", &metrics), ("logs", &logs)] {
            assert!(contains(body, "openseat-test"), "service name in {name}");
            assert!(contains(body, "1.2.3"), "service version in {name}");
        }
        assert!(contains(&traces, "proxy.request"));
        assert!(contains(&traces, "demo-space"));
        assert!(contains(&metrics, "http.server.request.duration"));
        assert!(contains(&metrics, "openseat.instance.crashes"));
        assert!(contains(&metrics, "openseat.telemetry.dropped"));
        assert!(contains(&logs, "a hub log record"));
        assert!(!contains(&logs, "a debug record"));
        assert!(!contains(&logs, "an event of the export path itself"));
        assert!(contains(&logs, "output of the application"));
        for attribute in [
            "openseat.space",
            "openseat.version",
            "version-7",
            "openseat.instance",
            "instance-9",
            "stream",
            "stderr",
        ] {
            assert!(contains(&logs, attribute), "{attribute}");
        }
        assert_eq!(telemetry.dropped().total(), 0);
    }

    #[test]
    fn records_made_after_shutdown_do_not_block_and_log_records_are_counted_as_dropped() {
        let (endpoint, _seen) = collector();
        let (telemetry, subscriber) = build_with(&config(Some(endpoint)), quick()).unwrap();
        tracing::subscriber::with_default(subscriber, || {
            record(&telemetry, 10);
            assert!(telemetry.shutdown(Duration::from_secs(10)));
            assert_eq!(telemetry.dropped().total(), 0);
            let start = Instant::now();
            record(&telemetry, 1000);
            assert!(start.elapsed() < Duration::from_secs(1));
        });
        // The SDK discards spans made after the end by itself; log records
        // still reach the closed queue, which counts them.
        assert_eq!(telemetry.dropped().get(Signal::Logs), 10);
    }

    #[test]
    fn set_up_recording_and_shutdown_work_inside_an_async_runtime() {
        // The Hub calls all of this from its runtime, where a blocking
        // HTTP client must be neither created nor dropped.
        let (endpoint, seen) = collector();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .build()
            .unwrap();
        runtime.block_on(async {
            let (telemetry, subscriber) = build_with(&config(Some(endpoint)), quick()).unwrap();
            tracing::subscriber::with_default(subscriber, || record(&telemetry, 50));
            assert!(telemetry.shutdown(Duration::from_secs(10)));
            assert_eq!(telemetry.dropped().total(), 0);
            drop(telemetry);
        });
        let seen = seen.lock().unwrap();
        assert!(seen.iter().any(|(path, _)| path == "/v1/traces"));
        assert!(seen.iter().any(|(path, _)| path == "/v1/metrics"));
    }

    #[test]
    fn an_endpoint_that_cannot_work_is_refused_with_what_to_write_instead() {
        for endpoint in [
            "https://collector.example:4318",
            "collector:4318",
            "grpc://collector:4317",
            "http://",
            "http:///v1",
            "http://host:4318/?x=1",
            "http://ho st:4318",
            "http://host:4318\r\nx: y",
        ] {
            let error = build(&config(Some(endpoint.into()))).err().unwrap();
            assert!(matches!(error, SetupError::Endpoint(_)), "{endpoint}");
            let text = error.to_string();
            assert!(text.contains("telemetry.otlp_endpoint"), "{text}");
            assert!(text.contains("http://127.0.0.1:4318"), "{text}");
        }
    }

    #[test]
    fn an_empty_endpoint_means_no_export() {
        for endpoint in [None, Some(String::new()), Some("  ".into())] {
            let (telemetry, _subscriber) = build(&config(endpoint)).unwrap();
            assert!(!telemetry.exporting());
            assert!(telemetry.line_sink().is_none());
            assert!(telemetry.shutdown(Duration::from_millis(1)));
        }
    }

    #[test]
    fn only_the_hubs_own_records_at_info_and_above_are_exported() {
        fn ok(target: &str, level: Level) -> bool {
            is_exported(level, target)
        }
        assert!(ok("openseat_proxy::request", Level::INFO));
        assert!(ok("openseat_hub", Level::ERROR));
        assert!(ok("hyperion", Level::INFO));
        assert!(!ok("openseat_proxy::request", Level::DEBUG));
        assert!(!ok("openseat_telemetry::export", Level::WARN));
        assert!(!ok("opentelemetry_sdk", Level::ERROR));
        assert!(!ok("opentelemetry-otlp", Level::ERROR));
        assert!(!ok("hyper::proto", Level::INFO));
        assert!(!ok("hyper_util::client", Level::INFO));
        assert!(!ok("reqwest::connect", Level::INFO));
        assert!(!ok("h2", Level::INFO));
    }
}
