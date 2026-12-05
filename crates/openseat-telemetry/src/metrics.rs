//! The instruments of the specification's "Telemetry names". They are
//! created once, here, so that a name or an attribute is spelled in one
//! place only.

use opentelemetry::KeyValue;
use opentelemetry::metrics::{Counter, Gauge, Histogram, Meter};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// The metric names, as the specification writes them.
pub mod names {
    pub const HTTP_SERVER_REQUEST_DURATION: &str = "http.server.request.duration";
    pub const INSTANCES: &str = "openseat.instances";
    pub const SLOTS_IN_USE: &str = "openseat.slots.in_use";
    pub const SLOTS_TOTAL: &str = "openseat.slots.total";
    pub const REQUESTS_WAITING: &str = "openseat.requests.waiting";
    pub const SLOT_WAIT_DURATION: &str = "openseat.slot.wait.duration";
    pub const INSTANCE_START_DURATION: &str = "openseat.instance.start.duration";
    pub const INSTANCE_CRASHES: &str = "openseat.instance.crashes";
    pub const DEPLOYMENTS: &str = "openseat.deployments";
    pub const BUILD_DURATION: &str = "openseat.build.duration";
    pub const ENVIRONMENT_REUSED: &str = "openseat.environment.reused";
    pub const TELEMETRY_DROPPED: &str = "openseat.telemetry.dropped";
    pub const INTEGRATION_TOKEN_REQUESTS: &str = "openseat.integration.token_requests";
    pub const CONNECT_REQUESTS: &str = "openseat.connect.requests";
    pub const SIGN_IN_ATTEMPTS: &str = "openseat.sign_in.attempts";
    pub const SAML_REFUSALS: &str = "openseat.saml.refusals";
    pub const PAM_WAIT_DURATION: &str = "openseat.pam.wait.duration";
    pub const SIGN_IN_BUDGET_EXCEEDED: &str = "openseat.sign_in.budget_exceeded";
    pub const BACKEND_UNPROTECTED: &str = "openseat.backend.unprotected";

    /// Every metric name.
    pub const ALL: &[&str] = &[
        HTTP_SERVER_REQUEST_DURATION,
        INSTANCES,
        SLOTS_IN_USE,
        SLOTS_TOTAL,
        REQUESTS_WAITING,
        SLOT_WAIT_DURATION,
        INSTANCE_START_DURATION,
        INSTANCE_CRASHES,
        DEPLOYMENTS,
        BUILD_DURATION,
        ENVIRONMENT_REUSED,
        TELEMETRY_DROPPED,
        INTEGRATION_TOKEN_REQUESTS,
        CONNECT_REQUESTS,
        SIGN_IN_ATTEMPTS,
        SAML_REFUSALS,
        PAM_WAIT_DURATION,
        SIGN_IN_BUDGET_EXCEEDED,
        BACKEND_UNPROTECTED,
    ];
}

/// The attribute names of metrics, spans and log records.
pub mod attr {
    pub const SPACE: &str = "openseat.space";
    pub const VERSION: &str = "openseat.version";
    pub const INSTANCE: &str = "openseat.instance";
    pub const CONTENT_TYPE: &str = "openseat.content_type";
    pub const SLOT_WAIT_MS: &str = "openseat.slot_wait_ms";
    pub const HTTP_REQUEST_METHOD: &str = "http.request.method";
    pub const HTTP_RESPONSE_STATUS_CODE: &str = "http.response.status_code";
    pub const ERROR_TYPE: &str = "error.type";
    pub const STATE: &str = "state";
    pub const REASON: &str = "reason";
    pub const RESULT: &str = "result";
    pub const KIND: &str = "kind";
    pub const SIGNAL: &str = "signal";
    pub const STREAM: &str = "stream";
    pub const INTEGRATION: &str = "openseat.integration";
    pub const ROUTE: &str = "route";
    pub const STATUS: &str = "status";
    pub const PROVIDER: &str = "openseat.provider";
    pub const OUTCOME: &str = "outcome";
    pub const BACKEND: &str = "backend";
}

/// The span names.
pub mod spans {
    pub const PROXY_REQUEST: &str = "proxy.request";
    pub const DEPLOYMENT: &str = "deployment";
    pub const INSTANCE_START: &str = "instance.start";

    /// The span of one phase of a deployment: `deployment.<phase>`.
    pub fn deployment_phase(phase: &str) -> String {
        format!("{DEPLOYMENT}.{phase}")
    }
}

/// The three kinds of telemetry, as the `signal` attribute names them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Signal {
    Traces,
    Metrics,
    Logs,
}

impl Signal {
    pub const ALL: [Signal; 3] = [Signal::Traces, Signal::Metrics, Signal::Logs];

    pub const fn as_str(self) -> &'static str {
        match self {
            Signal::Traces => "traces",
            Signal::Metrics => "metrics",
            Signal::Logs => "logs",
        }
    }
}

/// How much telemetry was dropped, by signal. Kept outside the metric
/// pipeline, because the pipeline itself reports into it, and so that the
/// numbers can be read when nothing is exported.
#[derive(Debug, Default)]
pub struct DropCounts {
    counts: [AtomicU64; 3],
}

impl DropCounts {
    /// Records that `n` spans, metrics or log records were dropped.
    pub fn add(&self, signal: Signal, n: u64) {
        self.counts[signal as usize].fetch_add(n, Ordering::Relaxed);
    }

    /// The number dropped since the process started.
    pub fn get(&self, signal: Signal) -> u64 {
        self.counts[signal as usize].load(Ordering::Relaxed)
    }

    pub fn total(&self) -> u64 {
        Signal::ALL.iter().map(|s| self.get(*s)).sum()
    }
}

/// The instruments. The fields are the instruments themselves; the methods
/// record a value with the attributes the specification gives, which is
/// what callers normally want.
#[derive(Clone, Debug)]
pub struct Metrics {
    pub http_server_request_duration: Histogram<f64>,
    pub instances: Gauge<i64>,
    pub slots_in_use: Gauge<i64>,
    pub slots_total: Gauge<i64>,
    pub requests_waiting: Gauge<i64>,
    pub slot_wait_duration: Histogram<f64>,
    pub instance_start_duration: Histogram<f64>,
    pub instance_crashes: Counter<u64>,
    pub deployments: Counter<u64>,
    pub build_duration: Histogram<f64>,
    pub environment_reused: Counter<u64>,
    pub integration_token_requests: Counter<u64>,
    pub connect_requests: Counter<u64>,
    pub sign_in_attempts: Counter<u64>,
    pub saml_refusals: Counter<u64>,
    pub pam_wait_duration: Histogram<f64>,
    pub sign_in_budget_exceeded: Counter<u64>,
    pub backend_unprotected: Gauge<i64>,
    /// `openseat.telemetry.dropped` is observed from these counts.
    pub telemetry_dropped: Arc<DropCounts>,
}

/// Buckets for durations of requests and waits, in seconds: those of the
/// HTTP semantic conventions, extended for long requests.
const REQUEST_SECONDS: &[f64] = &[
    0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1.0, 2.5, 5.0, 7.5, 10.0, 30.0, 60.0,
];
/// Buckets for instance starts and builds, which take seconds to minutes.
const WORK_SECONDS: &[f64] = &[
    0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0, 600.0, 1800.0,
];

impl Metrics {
    /// Creates every instrument on `meter`. Called once; the result is
    /// cloned or shared.
    pub fn new(meter: &Meter, dropped: Arc<DropCounts>) -> Self {
        let observed = dropped.clone();
        // The meter keeps the callback; the instrument needs no handle.
        let _ = meter
            .u64_observable_counter(names::TELEMETRY_DROPPED)
            .with_description("Spans, metrics and log records that were not exported.")
            .with_callback(move |observer| {
                for signal in Signal::ALL {
                    observer.observe(
                        observed.get(signal),
                        &[KeyValue::new(attr::SIGNAL, signal.as_str())],
                    );
                }
            })
            .build();

        let seconds = |name: &'static str, description: &'static str, buckets: &[f64]| {
            meter
                .f64_histogram(name)
                .with_unit("s")
                .with_description(description)
                .with_boundaries(buckets.to_vec())
                .build()
        };
        let gauge = |name: &'static str, description: &'static str| {
            meter.i64_gauge(name).with_description(description).build()
        };
        let counter = |name: &'static str, description: &'static str| {
            meter
                .u64_counter(name)
                .with_description(description)
                .build()
        };

        Metrics {
            http_server_request_duration: seconds(
                names::HTTP_SERVER_REQUEST_DURATION,
                "Duration of HTTP server requests.",
                REQUEST_SECONDS,
            ),
            instances: gauge(names::INSTANCES, "Instances of a space, by state."),
            slots_in_use: gauge(names::SLOTS_IN_USE, "Slots of a space that are in use."),
            slots_total: gauge(names::SLOTS_TOTAL, "Slots of a space."),
            requests_waiting: gauge(
                names::REQUESTS_WAITING,
                "Requests of a space that wait for a slot.",
            ),
            slot_wait_duration: seconds(
                names::SLOT_WAIT_DURATION,
                "Time a request waited for a slot.",
                REQUEST_SECONDS,
            ),
            instance_start_duration: seconds(
                names::INSTANCE_START_DURATION,
                "Time from starting an instance to its readiness.",
                WORK_SECONDS,
            ),
            instance_crashes: counter(
                names::INSTANCE_CRASHES,
                "Instances that ended without being stopped.",
            ),
            deployments: counter(names::DEPLOYMENTS, "Deployments that finished."),
            build_duration: seconds(
                names::BUILD_DURATION,
                "Duration of environment builds.",
                WORK_SECONDS,
            ),
            environment_reused: counter(
                names::ENVIRONMENT_REUSED,
                "Deployments that reused an existing environment.",
            ),
            integration_token_requests: counter(
                names::INTEGRATION_TOKEN_REQUESTS,
                "Token requests on Hub sockets, by space, integration and result.",
            ),
            connect_requests: counter(
                names::CONNECT_REQUESTS,
                "Requests to the Connect extension, by route and status class.",
            ),
            sign_in_attempts: counter(
                names::SIGN_IN_ATTEMPTS,
                "Sign-ins, by provider and outcome.",
            ),
            saml_refusals: counter(
                names::SAML_REFUSALS,
                "SAML responses refused, by provider and reason.",
            ),
            pam_wait_duration: seconds(
                names::PAM_WAIT_DURATION,
                "Time a host-account sign-in waited for a place at openseat-pam.",
                REQUEST_SECONDS,
            ),
            sign_in_budget_exceeded: counter(
                names::SIGN_IN_BUDGET_EXCEEDED,
                "Hours in which a provider's failed sign-ins passed its failure budget.",
            ),
            backend_unprotected: gauge(
                names::BACKEND_UNPROTECTED,
                "Protections a backend was established to lack, wholly or in part.",
            ),
            telemetry_dropped: dropped,
        }
    }

    /// One HTTP request. `space` is absent for the Hub's own API.
    pub fn request(&self, duration: Duration, method: &str, status: u16, space: Option<&str>) {
        let mut attrs = vec![
            KeyValue::new(attr::HTTP_REQUEST_METHOD, known_method(method)),
            KeyValue::new(attr::HTTP_RESPONSE_STATUS_CODE, i64::from(status)),
        ];
        if let Some(space) = space {
            attrs.push(KeyValue::new(attr::SPACE, space.to_owned()));
        }
        self.http_server_request_duration
            .record(duration.as_secs_f64(), &attrs);
    }

    /// The number of instances of a space in one state. A state that no
    /// instance is in any more has to be set to 0.
    pub fn set_instances(&self, space: &str, state: &str, count: u64) {
        self.instances.record(
            clamp(count),
            &[
                KeyValue::new(attr::SPACE, space.to_owned()),
                KeyValue::new(attr::STATE, state.to_owned()),
            ],
        );
    }

    /// How many of its protections a backend was established to lack,
    /// wholly or in part (stage 4, C43).
    pub fn set_backend_unprotected(&self, backend: &str, count: u64) {
        self.backend_unprotected.record(
            clamp(count),
            &[KeyValue::new(attr::BACKEND, backend.to_owned())],
        );
    }

    /// The slots of a space: in use, in total, and the requests waiting.
    pub fn set_slots(&self, space: &str, in_use: u64, total: u64, waiting: u64) {
        let attrs = [KeyValue::new(attr::SPACE, space.to_owned())];
        self.slots_in_use.record(clamp(in_use), &attrs);
        self.slots_total.record(clamp(total), &attrs);
        self.requests_waiting.record(clamp(waiting), &attrs);
    }

    /// How long a request waited for a slot.
    pub fn slot_wait(&self, space: &str, waited: Duration) {
        self.slot_wait_duration.record(
            waited.as_secs_f64(),
            &[KeyValue::new(attr::SPACE, space.to_owned())],
        );
    }

    /// How long an instance took to become ready.
    pub fn instance_start(&self, space: &str, content_type: &str, took: Duration) {
        self.instance_start_duration.record(
            took.as_secs_f64(),
            &[
                KeyValue::new(attr::SPACE, space.to_owned()),
                KeyValue::new(attr::CONTENT_TYPE, content_type.to_owned()),
            ],
        );
    }

    /// An instance ended without being stopped. `reason` is a reason code.
    pub fn instance_crash(&self, space: &str, reason: &str) {
        self.instance_crashes.add(
            1,
            &[
                KeyValue::new(attr::SPACE, space.to_owned()),
                KeyValue::new(attr::REASON, reason.to_owned()),
            ],
        );
    }

    /// A deployment finished. `error_type` is the error code of a failed
    /// one.
    pub fn deployment(&self, content_type: &str, result: &str, error_type: Option<&str>) {
        let mut attrs = vec![
            KeyValue::new(attr::CONTENT_TYPE, content_type.to_owned()),
            KeyValue::new(attr::RESULT, result.to_owned()),
        ];
        if let Some(code) = error_type {
            attrs.push(KeyValue::new(attr::ERROR_TYPE, code.to_owned()));
        }
        self.deployments.add(1, &attrs);
    }

    /// An environment build ended.
    pub fn build(&self, kind: &str, result: &str, took: Duration) {
        self.build_duration.record(
            took.as_secs_f64(),
            &[
                KeyValue::new(attr::KIND, kind.to_owned()),
                KeyValue::new(attr::RESULT, result.to_owned()),
            ],
        );
    }

    /// A deployment found its environment already built.
    pub fn environment_reuse(&self, kind: &str) {
        self.environment_reused
            .add(1, &[KeyValue::new(attr::KIND, kind.to_owned())]);
    }

    /// A token request on a Hub socket was answered. `result` is `ok` or
    /// the error code of the refusal.
    pub fn token_request(&self, space: &str, integration: &str, result: &str) {
        self.integration_token_requests.add(
            1,
            &[
                KeyValue::new(attr::SPACE, space.to_owned()),
                KeyValue::new(attr::INTEGRATION, integration.to_owned()),
                KeyValue::new(attr::RESULT, result.to_owned()),
            ],
        );
    }

    /// A request to the Connect extension was answered. `route` is one of
    /// the extension's fixed labels, or `other`, so that a client cannot
    /// make labels; `status` is the HTTP status.
    pub fn connect_request(&self, route: &'static str, status: u16) {
        self.connect_requests.add(
            1,
            &[
                KeyValue::new(attr::ROUTE, route),
                KeyValue::new(attr::STATUS, status_class(status)),
            ],
        );
    }

    /// A sign-in ended. `provider` is `local` or a configured provider's
    /// id; `outcome` is `succeeded`, `refused`, `throttled` or
    /// `unavailable`.
    pub fn sign_in_attempt(&self, provider: &str, outcome: &'static str) {
        self.sign_in_attempts.add(
            1,
            &[
                KeyValue::new(attr::PROVIDER, provider.to_owned()),
                KeyValue::new(attr::OUTCOME, outcome),
            ],
        );
    }

    /// A SAML response was refused. `reason` is one of a fixed list.
    pub fn saml_refusal(&self, provider: &str, reason: &str) {
        self.saml_refusals.add(
            1,
            &[
                KeyValue::new(attr::PROVIDER, provider.to_owned()),
                KeyValue::new(attr::REASON, reason.to_owned()),
            ],
        );
    }

    /// How long a host-account sign-in waited for a place at
    /// `openseat-pam` (stage 3c).
    pub fn pam_wait(&self, waited: Duration) {
        self.pam_wait_duration.record(waited.as_secs_f64(), &[]);
    }

    /// The failed sign-ins of an hour passed a provider's failure budget.
    pub fn budget_exceeded(&self, provider: &str) {
        self.sign_in_budget_exceeded
            .add(1, &[KeyValue::new(attr::PROVIDER, provider.to_owned())]);
    }

    /// Telemetry was dropped.
    pub fn dropped(&self, signal: Signal, n: u64) {
        self.telemetry_dropped.add(signal, n);
    }
}

/// An HTTP status as its class: `2xx`, `4xx`, ...
pub fn status_class(status: u16) -> &'static str {
    match status / 100 {
        1 => "1xx",
        2 => "2xx",
        3 => "3xx",
        4 => "4xx",
        _ => "5xx",
    }
}

fn clamp(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

/// The method as an attribute value. A client can send any text as the
/// method; unknown ones become `_OTHER`, as the HTTP conventions say, so
/// that a client cannot create time series at will.
fn known_method(method: &str) -> &'static str {
    match method {
        "GET" => "GET",
        "HEAD" => "HEAD",
        "POST" => "POST",
        "PUT" => "PUT",
        "DELETE" => "DELETE",
        "CONNECT" => "CONNECT",
        "OPTIONS" => "OPTIONS",
        "TRACE" => "TRACE",
        "PATCH" => "PATCH",
        _ => "_OTHER",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry::metrics::MeterProvider;
    use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};
    use opentelemetry_sdk::metrics::{InMemoryMetricExporter, PeriodicReader, SdkMeterProvider};
    use std::collections::{BTreeMap, BTreeSet};

    /// Copied from the table of "Telemetry names" in the specification of
    /// stage 1: name, kind, unit, attributes.
    const SPECIFIED: &[(&str, &str, &str, &[&str])] = &[
        (
            "http.server.request.duration",
            "histogram",
            "s",
            &[
                "http.request.method",
                "http.response.status_code",
                "openseat.space",
            ],
        ),
        (
            "openseat.instances",
            "gauge",
            "",
            &["openseat.space", "state"],
        ),
        ("openseat.slots.in_use", "gauge", "", &["openseat.space"]),
        ("openseat.slots.total", "gauge", "", &["openseat.space"]),
        (
            "openseat.requests.waiting",
            "gauge",
            "",
            &["openseat.space"],
        ),
        (
            "openseat.slot.wait.duration",
            "histogram",
            "s",
            &["openseat.space"],
        ),
        (
            "openseat.instance.start.duration",
            "histogram",
            "s",
            &["openseat.space", "openseat.content_type"],
        ),
        (
            "openseat.instance.crashes",
            "counter",
            "",
            &["openseat.space", "reason"],
        ),
        (
            "openseat.deployments",
            "counter",
            "",
            &["openseat.content_type", "result", "error.type"],
        ),
        (
            "openseat.build.duration",
            "histogram",
            "s",
            &["kind", "result"],
        ),
        ("openseat.environment.reused", "counter", "", &["kind"]),
        ("openseat.telemetry.dropped", "counter", "", &["signal"]),
        (
            "openseat.integration.token_requests",
            "counter",
            "",
            &["openseat.space", "openseat.integration", "result"],
        ),
        // Stage 3b, the Connect extension.
        (
            "openseat.connect.requests",
            "counter",
            "",
            &["route", "status"],
        ),
        // Stage 3c, sign-in.
        (
            "openseat.sign_in.attempts",
            "counter",
            "",
            &["openseat.provider", "outcome"],
        ),
        (
            "openseat.saml.refusals",
            "counter",
            "",
            &["openseat.provider", "reason"],
        ),
        // Stage 3c, host accounts.
        ("openseat.pam.wait.duration", "histogram", "s", &[]),
        (
            "openseat.sign_in.budget_exceeded",
            "counter",
            "",
            &["openseat.provider"],
        ),
        // Stage 4, backends.
        ("openseat.backend.unprotected", "gauge", "", &["backend"]),
    ];

    struct Seen {
        kind: &'static str,
        unit: String,
        attributes: BTreeSet<String>,
        points: usize,
    }

    fn record_everything(m: &Metrics) {
        m.request(Duration::from_millis(20), "GET", 200, Some("demo"));
        m.set_instances("demo", "running", 2);
        m.set_slots("demo", 3, 10, 1);
        m.slot_wait("demo", Duration::from_millis(5));
        m.instance_start("demo", "python-shiny", Duration::from_secs(4));
        m.instance_crash("demo", "instance.oom_killed");
        m.deployment("python-shiny", "failed", Some("restore.timeout"));
        m.build("python", "ok", Duration::from_secs(90));
        m.environment_reuse("python");
        m.dropped(Signal::Logs, 7);
        m.token_request("team", "github", "ok");
        m.connect_request("server_settings", 200);
        m.sign_in_attempt("corp", "succeeded");
        m.saml_refusal("corp", "signature");
        m.pam_wait(Duration::from_millis(3));
        m.budget_exceeded("host");
        m.set_backend_unprotected("testing", 6);
    }

    fn collect(exporter: &InMemoryMetricExporter) -> BTreeMap<String, Seen> {
        let mut seen = BTreeMap::new();
        for resource_metrics in exporter.get_finished_metrics().unwrap() {
            for scope in resource_metrics.scope_metrics() {
                for metric in scope.metrics() {
                    let mut attributes = BTreeSet::new();
                    let mut points = 0;
                    let mut note = |kvs: &mut dyn Iterator<Item = &KeyValue>| {
                        points += 1;
                        attributes.extend(kvs.map(|kv| kv.key.to_string()));
                    };
                    macro_rules! walk {
                        ($data:expr) => {
                            match $data {
                                MetricData::Gauge(g) => {
                                    g.data_points().for_each(|p| note(&mut p.attributes()));
                                    "gauge"
                                }
                                MetricData::Sum(s) => {
                                    s.data_points().for_each(|p| note(&mut p.attributes()));
                                    if s.is_monotonic() {
                                        "counter"
                                    } else {
                                        "updown"
                                    }
                                }
                                MetricData::Histogram(h) => {
                                    h.data_points().for_each(|p| note(&mut p.attributes()));
                                    "histogram"
                                }
                                MetricData::ExponentialHistogram(_) => "exponential",
                            }
                        };
                    }
                    let kind = match metric.data() {
                        AggregatedMetrics::F64(d) => walk!(d),
                        AggregatedMetrics::U64(d) => walk!(d),
                        AggregatedMetrics::I64(d) => walk!(d),
                    };
                    seen.insert(
                        metric.name().to_owned(),
                        Seen {
                            kind,
                            unit: metric.unit().to_owned(),
                            attributes,
                            points,
                        },
                    );
                }
            }
        }
        seen
    }

    #[test]
    fn the_instruments_have_the_names_kinds_units_and_attributes_of_the_specification() {
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build();
        let metrics = Metrics::new(&provider.meter("test"), Arc::new(DropCounts::default()));
        record_everything(&metrics);
        provider.force_flush().unwrap();

        let seen = collect(&exporter);
        let names: Vec<&str> = seen.keys().map(String::as_str).collect();
        let mut expected: Vec<&str> = SPECIFIED.iter().map(|s| s.0).collect();
        expected.sort_unstable();
        assert_eq!(names, expected);

        for (name, kind, unit, attributes) in SPECIFIED {
            let got = &seen[*name];
            assert_eq!(got.kind, *kind, "{name}");
            assert_eq!(got.unit, *unit, "{name}");
            let wanted: BTreeSet<String> = attributes.iter().map(|a| a.to_string()).collect();
            assert_eq!(got.attributes, wanted, "{name}");
            assert!(got.points >= 1, "{name}");
        }
    }

    #[test]
    fn the_list_of_names_is_the_list_of_the_specification() {
        let mut ours = names::ALL.to_vec();
        ours.sort_unstable();
        let mut theirs: Vec<&str> = SPECIFIED.iter().map(|s| s.0).collect();
        theirs.sort_unstable();
        assert_eq!(ours, theirs);
    }

    #[test]
    fn dropped_telemetry_is_reported_by_signal() {
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build();
        let drops = Arc::new(DropCounts::default());
        let metrics = Metrics::new(&provider.meter("test"), drops.clone());
        metrics.dropped(Signal::Traces, 3);
        drops.add(Signal::Logs, 5);
        drops.add(Signal::Logs, 1);
        provider.force_flush().unwrap();

        let mut by_signal = BTreeMap::new();
        for rm in exporter.get_finished_metrics().unwrap() {
            for scope in rm.scope_metrics() {
                for metric in scope.metrics() {
                    if metric.name() != names::TELEMETRY_DROPPED {
                        continue;
                    }
                    let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data() else {
                        panic!("not a sum of integers");
                    };
                    for point in sum.data_points() {
                        let signal = point
                            .attributes()
                            .find(|kv| kv.key.as_str() == "signal")
                            .unwrap()
                            .value
                            .to_string();
                        by_signal.insert(signal, point.value());
                    }
                }
            }
        }
        assert_eq!(by_signal["traces"], 3);
        assert_eq!(by_signal["logs"], 6);
        assert_eq!(by_signal["metrics"], 0);
        assert_eq!(drops.total(), 9);
    }

    #[test]
    fn a_method_that_is_not_a_known_one_is_recorded_as_other() {
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build();
        let metrics = Metrics::new(&provider.meter("test"), Arc::new(DropCounts::default()));
        for method in ["GET", "get", "FOO", "A\r\nB", ""] {
            metrics.request(Duration::from_millis(1), method, 200, None);
        }
        provider.force_flush().unwrap();

        let mut methods = BTreeSet::new();
        for rm in exporter.get_finished_metrics().unwrap() {
            for scope in rm.scope_metrics() {
                for metric in scope.metrics() {
                    if let AggregatedMetrics::F64(MetricData::Histogram(h)) = metric.data() {
                        for p in h.data_points() {
                            for kv in p.attributes() {
                                if kv.key.as_str() == attr::HTTP_REQUEST_METHOD {
                                    methods.insert(kv.value.to_string());
                                }
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(
            methods.into_iter().collect::<Vec<_>>(),
            ["GET".to_owned(), "_OTHER".to_owned()]
        );
    }

    #[test]
    fn recording_without_any_exporter_does_nothing_and_does_not_fail() {
        let provider = opentelemetry::metrics::noop::NoopMeterProvider::new();
        let drops = Arc::new(DropCounts::default());
        let metrics = Metrics::new(&provider.meter("test"), drops.clone());
        record_everything(&metrics);
        assert_eq!(drops.get(Signal::Logs), 7);
    }

    #[test]
    fn a_phase_span_is_named_after_its_phase() {
        assert_eq!(spans::deployment_phase("restore"), "deployment.restore");
    }
}
