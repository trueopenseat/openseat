//! OpenTelemetry set-up, metric names, request ids and log following.
//!
//! [`init`] is called once by the Hub. It returns a [`Telemetry`] that holds
//! the instruments of the specification ([`Metrics`]) and is shut down
//! before the process ends. Without a collector endpoint nothing is
//! exported; with one that cannot be reached, records are dropped and
//! counted, and no caller ever waits.

mod export;
pub mod logtail;
pub mod metrics;
pub mod request_id;
mod setup;

pub use logtail::{
    Guard as LogTailGuard, LineAttributes, LineSink, LogLine, LogTail, LogTailConfig, StartAt,
    TailStats,
};
pub use metrics::{DropCounts, Metrics, Signal};
pub use setup::{SetupError, Telemetry, TelemetryConfig, build, init};
