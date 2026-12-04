//! `GET /v1/tasks/{id}?first=<n>&wait=<s>` (§2, "Tasks"): a deployment of
//! the Hub, as Connect's clients poll it for lines and an end.
//!
//! Each poll reads the deployment (`GET /deployments/{id}`) and its log
//! from the start (`GET /deployments/{id}/log`), renders the log as lines
//! and drops those before `first`. The first line names the space; the
//! conversion's lines follow, then each phase's start and end and the
//! lines of the build; when the deployment has ended, the last lines say
//! where the content is or why it failed, and where its page is (C21).
//!
//! With `wait`, a poll that has no new line follows the log until there is
//! one or the deployment ends, for at most `wait` seconds and never more
//! than [`MAX_WAIT`]. A followed log counts towards the Hub's limit of
//! streams per user; past it the poll answers at once.

use crate::content::{self, invalid};
use crate::error::{CODE_OTHER, ConnectError};
use crate::inner::{self, Caller};
use crate::router::ServerInfo;
use axum::body::Body;
use axum::http::{Method, StatusCode};
use futures_util::StreamExt;
use openseat_types::api::deployments::{
    Deployment, DeploymentLogEvent, DeploymentLogQuery, DeploymentState, PhaseStatus,
    deployment_path, log_path,
};
use openseat_types::api::spaces::{RoleFilter, SpaceListQuery, SpaceSummary};
use openseat_types::api::{ErrorBody, SseDecoder};
use openseat_types::id::DeploymentId;
use serde_json::{Value, json};
use std::time::Duration;

/// The longest a poll waits for a new line.
pub const MAX_WAIT: Duration = Duration::from_secs(20);

/// The most bytes of a log read at one poll. A log is bounded by the
/// Hub's own limits; this bounds what one poll reads of it.
pub const MAX_LOG_BYTES: usize = 32 * 1024 * 1024;

/// The longest line of a task's output, in characters.
const MAX_LINE_CHARS: usize = 4096;

/// How long after a deployment ended its log is taken as complete even
/// without its `result` event (a log lost, or never written).
const RESULT_GRACE_MS: i64 = 10_000;

/// A number of the query.
fn number(query: Option<&str>, key: &str) -> Result<u64, ConnectError> {
    match crate::router::query_param(query, key)? {
        None => Ok(0),
        Some(v) if v.is_empty() => Ok(0),
        Some(v) if v.bytes().all(|b| b.is_ascii_digit()) && v.len() <= 18 => v
            .parse()
            .map_err(|_| invalid(&format!("`{key}` is too large."))),
        Some(_) => Err(invalid(&format!("`{key}` must be a whole number."))),
    }
}

/// A line as a task shows it: no control characters, bounded.
fn clean(text: &str) -> String {
    let mut out: String = text
        .chars()
        .map(|c| if c.is_control() && c != '\t' { '?' } else { c })
        .take(MAX_LINE_CHARS)
        .collect();
    if text.chars().count() > MAX_LINE_CHARS {
        out.push_str("...");
    }
    out
}

/// The events of a log, as far as they can be read.
async fn read_events(body: Body) -> Vec<DeploymentLogEvent> {
    let mut decoder = SseDecoder::new();
    let mut events = Vec::new();
    let mut read = 0;
    let mut data = body.into_data_stream();
    while let Some(Ok(chunk)) = data.next().await {
        read += chunk.len();
        let Ok(frames) = decoder.push(&chunk) else {
            break;
        };
        events.extend(
            frames
                .iter()
                .filter_map(|f| DeploymentLogEvent::from_frame(f).ok().flatten()),
        );
        if read > MAX_LOG_BYTES {
            break;
        }
    }
    events
}

/// What one poll knows of a deployment.
struct Snapshot {
    deployment: Deployment,
    space: SpaceSummary,
    events: Vec<DeploymentLogEvent>,
}

impl Snapshot {
    fn has_result(&self) -> bool {
        self.events
            .iter()
            .any(|e| matches!(e, DeploymentLogEvent::Result(_)))
    }

    /// Whether the deployment has ended and its log is complete.
    fn finished(&self, now_ms: i64) -> bool {
        if !self.deployment.state.is_terminal() {
            return false;
        }
        // The store says it ended a moment before the log does.
        self.has_result()
            || self
                .deployment
                .finished_at
                .is_none_or(|t| now_ms.saturating_sub(t.as_millis()) > RESULT_GRACE_MS)
    }
}

fn unreadable() -> ConnectError {
    ConnectError::new(
        StatusCode::INTERNAL_SERVER_ERROR,
        CODE_OTHER,
        "hub.error: The Hub's answer about the deployment could not be read. Try again.",
    )
}

/// The space of a deployment, if it is a content item the caller may
/// deploy to: an extension-made space where the caller is owner or
/// collaborator (C8, C27).
async fn space_of(
    caller: &Caller<'_>,
    deployment: &Deployment,
) -> Result<SpaceSummary, ConnectError> {
    let query = SpaceListQuery {
        q: Some(deployment.space.as_str().to_owned()),
        role: Some(RoleFilter::Collaborator),
        ..SpaceListQuery::default()
    };
    content::list_spaces(caller, query)
        .await?
        .into_iter()
        .find(|s| s.name == deployment.space)
        .ok_or_else(ConnectError::not_found)
}

async fn snapshot(caller: &Caller<'_>, id: DeploymentId) -> Result<Snapshot, ConnectError> {
    let deployment: Deployment = serde_json::from_value(caller.get(&deployment_path(id)).await?)
        .map_err(|_| unreadable())?;
    let space = space_of(caller, &deployment).await?;
    let response = caller
        .raw(Method::GET, &log_path(id), Vec::new(), Body::empty())
        .await?;
    if !response.status().is_success() {
        return Err(inner::answer(response)
            .await
            .err()
            .unwrap_or_else(unreadable));
    }
    let events = read_events(response.into_body()).await;
    Ok(Snapshot {
        deployment,
        space,
        events,
    })
}

/// Follows the log until it has more than `known` events, or its result,
/// or the time is up. Nothing is waited for when the log cannot be
/// followed.
async fn wait_for_more(caller: &Caller<'_>, id: DeploymentId, known: usize, wait: Duration) {
    let deadline = tokio::time::Instant::now() + wait;
    let path = format!(
        "{}{}",
        log_path(id),
        DeploymentLogQuery { follow: Some(true) }.to_query()
    );
    let followed = tokio::time::timeout_at(
        deadline,
        caller.raw(Method::GET, &path, Vec::new(), Body::empty()),
    )
    .await;
    let Ok(Ok(response)) = followed else {
        return;
    };
    if !response.status().is_success() {
        return;
    }
    let mut data = response.into_body().into_data_stream();
    let mut decoder = SseDecoder::new();
    let mut seen = 0;
    loop {
        let Ok(Some(Ok(chunk))) = tokio::time::timeout_at(deadline, data.next()).await else {
            return;
        };
        let Ok(frames) = decoder.push(&chunk) else {
            return;
        };
        for frame in &frames {
            match DeploymentLogEvent::from_frame(frame) {
                Ok(Some(DeploymentLogEvent::Result(_))) => return,
                Ok(Some(_)) => seen += 1,
                _ => {}
            }
        }
        if seen > known {
            return;
        }
    }
}

fn phase_line(name: &str, status: PhaseStatus, duration_ms: Option<u64>) -> String {
    match status {
        PhaseStatus::Started => format!("[{name}] started"),
        PhaseStatus::Succeeded => match duration_ms {
            Some(ms) => format!("[{name}] done in {:.1} s", ms as f64 / 1000.0),
            None => format!("[{name}] done"),
        },
        PhaseStatus::Failed => format!("[{name}] failed"),
    }
}

/// The error of an ended deployment, as `"<hub code>: <message>"`.
fn error_text(deployment: &Deployment) -> String {
    match (&deployment.error, deployment.state) {
        (Some(ErrorBody { code, message, .. }), _) => format!("{}: {}", code.as_str(), message),
        (None, DeploymentState::Cancelled) => {
            "deploy.cancelled: The deployment was cancelled.".to_owned()
        }
        (None, _) => "deploy.failed: The deployment failed.".to_owned(),
    }
}

/// Every line of the task's output.
fn render(snapshot: &Snapshot, info: &ServerInfo, finished: bool) -> Vec<String> {
    let space = &snapshot.space;
    let mut lines = vec![format!(
        "Deploying to space `{}` of True Open Seat Hub.",
        space.name
    )];
    for event in &snapshot.events {
        match event {
            DeploymentLogEvent::Phase(p) => {
                lines.push(phase_line(p.name.as_str(), p.status, p.duration_ms));
            }
            DeploymentLogEvent::Line(l) => lines.push(clean(&l.text)),
            DeploymentLogEvent::Result(_) => {}
        }
    }
    if finished {
        let page = content::dashboard_url(info, space.id);
        let deployment = &snapshot.deployment;
        if deployment.state == DeploymentState::Succeeded {
            match deployment.version {
                Some(v) => lines.push(format!("Deployed version {v} of space `{}`.", space.name)),
                None => lines.push(format!("Deployed space `{}`.", space.name)),
            }
            lines.push(format!("Its address: {}", space.url));
            lines.push(format!("Its page on the Hub: {page}"));
        } else {
            lines.push(format!(
                "The deployment failed: {}",
                clean(&error_text(deployment))
            ));
            lines.push(format!("Its log on the Hub: {page}/logs"));
        }
    }
    lines
}

/// `GET /v1/tasks/{id}`.
pub async fn get(
    caller: &Caller<'_>,
    info: &ServerInfo,
    id: &str,
    query: Option<&str>,
) -> Result<Value, ConnectError> {
    let id: DeploymentId = id.parse().map_err(|_| ConnectError::not_found())?;
    let first = number(query, "first")?;
    let wait = Duration::from_secs(number(query, "wait")?).min(MAX_WAIT);
    let mut snap = snapshot(caller, id).await?;
    let mut finished = snap.finished(crate::bundles::now_ms());
    let first_index = usize::try_from(first).unwrap_or(usize::MAX);
    if !finished && !wait.is_zero() {
        let shown = render(&snap, info, false).len();
        if shown <= first_index {
            wait_for_more(caller, id, snap.events.len(), wait).await;
            snap = snapshot(caller, id).await?;
            finished = snap.finished(crate::bundles::now_ms());
        }
    }
    let lines = render(&snap, info, finished);
    let total = lines.len();
    let output: Vec<String> = lines.into_iter().skip(first_index).collect();
    let error = if finished && snap.deployment.state != DeploymentState::Succeeded {
        error_text(&snap.deployment)
    } else {
        String::new()
    };
    Ok(json!({
        "id": id.to_string(),
        "output": output,
        "last": total.max(first_index),
        "finished": finished,
        "code": i32::from(!error.is_empty()),
        "error": error,
        "result": null,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_of_the_query_are_whole_and_bounded() {
        assert_eq!(number(Some("first=3&wait=1"), "first").unwrap(), 3);
        assert_eq!(number(Some("wait=1"), "first").unwrap(), 0);
        assert_eq!(number(Some("first="), "first").unwrap(), 0);
        for bad in [
            "first=-1",
            "first=x",
            "first=1e3",
            "first=9999999999999999999",
        ] {
            assert!(number(Some(bad), "first").is_err(), "{bad}");
        }
    }

    #[test]
    fn lines_are_cleaned_and_bounded() {
        assert_eq!(clean("a\u{1b}[31mb\tc"), "a?[31mb\tc");
        assert_eq!(clean(&"x".repeat(5000)).chars().count(), MAX_LINE_CHARS + 3);
    }

    #[test]
    fn phases_become_lines() {
        assert_eq!(
            phase_line("convert", PhaseStatus::Started, None),
            "[convert] started"
        );
        assert_eq!(
            phase_line("plan", PhaseStatus::Succeeded, Some(1234)),
            "[plan] done in 1.2 s"
        );
        assert_eq!(
            phase_line("restore", PhaseStatus::Failed, None),
            "[restore] failed"
        );
    }
}
