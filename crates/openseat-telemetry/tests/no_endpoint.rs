//! Without a collector endpoint nothing is exported. This is a test binary
//! of its own, so that the threads of the process are only those of this
//! test.

use openseat_telemetry::{
    LineAttributes, LogTail, LogTailConfig, Signal, StartAt, TelemetryConfig,
};
use std::time::{Duration, Instant};

/// The names of the threads of this process.
fn thread_names() -> Vec<String> {
    std::fs::read_dir("/proc/self/task")
        .expect("the test needs /proc")
        .flatten()
        .filter_map(|task| std::fs::read_to_string(task.path().join("comm")).ok())
        .map(|name| name.trim().to_owned())
        .collect()
}

#[test]
fn without_an_endpoint_nothing_is_exported_and_no_export_thread_or_connection_exists() {
    let config = TelemetryConfig::new(None, "openseat-test", "0.0.0");
    let (telemetry, subscriber) = openseat_telemetry::build(&config).unwrap();
    assert!(!telemetry.exporting());
    assert!(telemetry.line_sink().is_none());

    let start = Instant::now();
    tracing::subscriber::with_default(subscriber, || {
        for i in 0..2000 {
            let span = tracing::info_span!("proxy.request", i);
            let _entered = span.enter();
            tracing::info!(i, "a record that goes to standard error only");
            telemetry
                .metrics()
                .request(Duration::from_millis(1), "GET", 200, Some("demo"));
        }
    });
    assert!(start.elapsed() < Duration::from_secs(5));

    // Log following works all the same: lines are counted and discarded.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("instance.log");
    std::fs::write(&path, "one\ntwo\n").unwrap();
    let tail = LogTail::start(
        LogTailConfig::default(),
        telemetry.line_sink(),
        telemetry.dropped().clone(),
    )
    .unwrap();
    tail.follow(
        &path,
        LineAttributes {
            space: "demo".into(),
            version: None,
            instance: Some("i1".into()),
            stream: "stdout".into(),
        },
        StartAt::Beginning,
    );
    assert!(tail.sync(Duration::from_secs(10)));
    assert_eq!(tail.stats().lines, 2);
    assert_eq!(tail.stats().discarded, 2);

    // No exporter exists: no export thread, no HTTP client, no metric
    // reader. So no connection can have been attempted.
    let names = thread_names();
    assert!(
        names.iter().any(|n| n.starts_with("openseat-logta")),
        "{names:?}"
    );
    for name in &names {
        let lower = name.to_lowercase();
        assert!(
            !lower.starts_with("openseat-otlp")
                && !lower.contains("reqwest")
                && !lower.contains("opentelemetry")
                && !lower.contains("tokio"),
            "{names:?}"
        );
    }

    tail.shutdown();
    let start = Instant::now();
    assert!(telemetry.shutdown(Duration::from_secs(5)));
    assert!(start.elapsed() < Duration::from_millis(500));
    for signal in Signal::ALL {
        assert_eq!(telemetry.dropped().get(signal), 0);
    }
}
