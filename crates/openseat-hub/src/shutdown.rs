//! Stopping: stop accepting, let requests finish within a limit, write
//! what is queued, and leave the instances running for the next Hub.

use std::time::Duration;
use tokio::signal::unix::{SignalKind, signal};

/// How long open requests get to finish once the Hub was asked to stop.
/// Event streams and WebSockets do not end by themselves; they are cut
/// when it has passed, and their clients connect again.
pub const REQUEST_LIMIT: Duration = Duration::from_secs(10);

/// How long telemetry gets to send what it has queued.
pub const TELEMETRY_LIMIT: Duration = Duration::from_secs(5);

/// Completes when the process is asked to stop: `SIGTERM` or `SIGINT`.
pub async fn requested() -> &'static str {
    let (Ok(mut term), Ok(mut int)) = (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
    ) else {
        // Without handlers the default action of the signal ends the
        // process; there is nothing to wait for here.
        return std::future::pending().await;
    };
    tokio::select! {
        _ = term.recv() => "SIGTERM",
        _ = int.recv() => "SIGINT",
    }
}
