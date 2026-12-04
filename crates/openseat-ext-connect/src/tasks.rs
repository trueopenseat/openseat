//! `GET /v1/tasks/{id}?first=<n>&wait=<s>` (§2, "Tasks"): a deployment of
//! the Hub, as Connect's clients poll it for lines and an end.
//!
//! The task's output is the deployment log as lines. Line 0 names the
//! space; line `n` after it is the log's event with id `n` (the
//! conversion's lines, then each phase's start and end and the lines of
//! the build); when the deployment has ended, the lines after the last
//! event say where the content is or why it failed, and where its page is
//! (C21).
//!
//! A poll reads the deployment (`GET /deployments/{id}`) and its log only
//! after the last event the client has (`Last-Event-ID`), from a few events
//! before `first` so that it sees the `result` event the end lines are
//! counted from. It answers at most [`MAX_POLL_LINES`] lines or
//! [`MAX_POLL_BYTES`] of them; `last` tells the client where to go on, and
//! the task is finished only in the answer that holds its end.
//!
//! With `wait`, a poll that has no new line follows the log after its
//! last event until there is one or the deployment ends, for at most
//! `wait` seconds and never more than [`MAX_WAIT`]. When the log cannot be
//! followed (the user follows as many streams as the Hub allows) or its
//! stream ends with nothing new (a deployment that ended moments ago
//! without its `result`), the poll sleeps out its `wait`, so that a client
//! that asks again at once does not spin. One user polls at most
//! [`MAX_POLLS_PER_USER`] tasks at once; one more poll waits for a place
//! for [`MAX_SLOT_WAIT`], whatever its `wait`, and, when none is given
//! back, answers that nothing is new, since Connect's clients take any
//! error of a poll as the end of the deployment. It waits even with
//! `wait=0`, so that a client that asks again at once does not spin.

use crate::content::{self, invalid};
use crate::error::{CODE_OTHER, ConnectError};
use crate::inner::{self, Caller};
use crate::router::ServerInfo;
use crate::slots::PerUser;
use axum::body::Body;
use axum::http::header::HeaderName;
use axum::http::{HeaderValue, Method, StatusCode};
use futures_util::StreamExt;
use openseat_types::api::deployments::{
    Deployment, DeploymentLogEvent, DeploymentLogQuery, DeploymentState, PhaseStatus,
    deployment_path, log_path,
};
use openseat_types::api::spaces::{RoleFilter, SpaceListQuery, SpaceSummary};
use openseat_types::api::{ErrorBody, Phase, SseDecoder, SseFrame};
use openseat_types::id::DeploymentId;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

/// The longest a poll waits for a new line.
pub const MAX_WAIT: Duration = Duration::from_secs(20);

/// The most lines of the log one poll answers.
pub const MAX_POLL_LINES: usize = 1000;

/// The most bytes of lines of the log one poll answers.
pub const MAX_POLL_BYTES: usize = 1024 * 1024;

/// The most tasks one user polls at once.
pub const MAX_POLLS_PER_USER: usize = 8;

/// The longest a poll waits for a place among a user's polls.
pub const MAX_SLOT_WAIT: Duration = Duration::from_secs(3);

/// The most bytes of the Hub's answer one read of the log takes in.
const MAX_READ_BYTES: usize = 4 * MAX_POLL_BYTES;

/// The longest line of a task's output, in characters.
const MAX_LINE_CHARS: usize = 4096;

/// How long after a deployment ended its log is taken as complete even
/// without its `result` event (a log lost, or never written).
const RESULT_GRACE_MS: i64 = 10_000;

/// How many events before `first` a poll reads again: one more than the
/// end of a task has lines, so that the `result` event the end lines are
/// counted from is among them.
const LOOKBACK: u64 = 4;

/// What the failure of a converted bundle's start adds: its packages were
/// chosen at the conversion, and the newest releases do not always work
/// together.
pub const PIN_HINT: &str = "Where requirements.txt names a package without its version, the \
     newest release was installed, and the newest releases do not always work together: pin the \
     versions the application last ran with (name==version) and publish again.";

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

/// The line of an event; the `result` has none.
fn line_of(event: &DeploymentLogEvent) -> Option<String> {
    match event {
        DeploymentLogEvent::Phase(p) => Some(phase_line(p.name.as_str(), p.status, p.duration_ms)),
        DeploymentLogEvent::Line(l) => Some(clean(&l.text)),
        DeploymentLogEvent::Result(_) => None,
    }
}

/// What one read of the log found.
#[derive(Debug, Default, PartialEq)]
struct Read {
    /// The lines at index `first` and after, with their index.
    lines: Vec<(u64, String)>,
    /// Their bytes.
    bytes: usize,
    /// The highest id of an event read, if any was.
    last_id: Option<u64>,
    /// The id of the `result` event, when it was read.
    result: Option<u64>,
    /// Whether the read ended where the Hub's answer did, or at the
    /// `result`, and not at a bound of the poll.
    complete: bool,
}

impl Read {
    /// Takes one frame in. `false` when the read is over: at the `result`,
    /// or at the bound of a poll.
    fn take(&mut self, frame: &SseFrame, first: u64) -> bool {
        let Some(id) = frame.id.as_deref().and_then(|id| id.parse::<u64>().ok()) else {
            return true;
        };
        let Ok(Some(event)) = DeploymentLogEvent::from_frame(frame) else {
            return true;
        };
        self.last_id = Some(self.last_id.map_or(id, |last| last.max(id)));
        let Some(line) = line_of(&event) else {
            self.result = Some(id);
            self.complete = true;
            return false;
        };
        if id >= first {
            self.bytes += line.len();
            self.lines.push((id, line));
            if self.lines.len() >= MAX_POLL_LINES || self.bytes >= MAX_POLL_BYTES {
                return false;
            }
        }
        true
    }
}

fn unreadable() -> ConnectError {
    ConnectError::new(
        StatusCode::INTERNAL_SERVER_ERROR,
        CODE_OTHER,
        "hub.error: The Hub's answer about the deployment could not be read. Try again.",
    )
}

fn last_event_id(after: u64) -> Vec<(HeaderName, HeaderValue)> {
    if after == 0 {
        return Vec::new();
    }
    vec![(
        HeaderName::from_static("last-event-id"),
        HeaderValue::from(after),
    )]
}

/// Reads the log's events with an id above `after`, as far as the bounds
/// of a poll go, keeping the lines from index `first` on.
async fn read_log(
    caller: &Caller<'_>,
    id: DeploymentId,
    after: u64,
    first: u64,
) -> Result<Read, ConnectError> {
    let response = caller
        .raw(
            Method::GET,
            &log_path(id),
            last_event_id(after),
            Body::empty(),
        )
        .await?;
    if !response.status().is_success() {
        return Err(inner::answer(response)
            .await
            .err()
            .unwrap_or_else(unreadable));
    }
    let mut read = Read::default();
    let mut decoder = SseDecoder::new();
    let mut data = response.into_body().into_data_stream();
    let mut taken = 0usize;
    while let Some(chunk) = data.next().await {
        let Ok(chunk) = chunk else {
            return Ok(read);
        };
        taken += chunk.len();
        let Ok(frames) = decoder.push(&chunk) else {
            return Ok(read);
        };
        for frame in &frames {
            if !read.take(frame, first) {
                return Ok(read);
            }
        }
        if taken > MAX_READ_BYTES {
            return Ok(read);
        }
    }
    read.complete = true;
    Ok(read)
}

/// Follows the log after event `known` until it has a new event or the
/// time is up. `true` when an event came.
async fn follow_until_new(
    caller: &Caller<'_>,
    id: DeploymentId,
    known: u64,
    deadline: tokio::time::Instant,
) -> bool {
    let path = format!(
        "{}{}",
        log_path(id),
        DeploymentLogQuery { follow: Some(true) }.to_query()
    );
    let followed = tokio::time::timeout_at(
        deadline,
        caller.raw(Method::GET, &path, last_event_id(known), Body::empty()),
    )
    .await;
    let Ok(Ok(response)) = followed else {
        return false;
    };
    if !response.status().is_success() {
        return false;
    }
    let mut data = response.into_body().into_data_stream();
    let mut decoder = SseDecoder::new();
    loop {
        let Ok(Some(Ok(chunk))) = tokio::time::timeout_at(deadline, data.next()).await else {
            return false;
        };
        let Ok(frames) = decoder.push(&chunk) else {
            return false;
        };
        if frames
            .iter()
            .any(|f| matches!(DeploymentLogEvent::from_frame(f), Ok(Some(_))))
        {
            return true;
        }
    }
}

/// Waits for an event after `known`, for at most `wait`. When none can
/// come, the rest of `wait` is slept.
async fn wait_for_more(caller: &Caller<'_>, id: DeploymentId, known: u64, wait: Duration) {
    let deadline = tokio::time::Instant::now() + wait;
    if !follow_until_new(caller, id, known, deadline).await {
        tokio::time::sleep_until(deadline).await;
    }
}

async fn fetch_deployment(
    caller: &Caller<'_>,
    id: DeploymentId,
) -> Result<Deployment, ConnectError> {
    serde_json::from_value(caller.get(&deployment_path(id)).await?).map_err(|_| unreadable())
}

/// The space of a deployment, if it is a content item the caller may
/// deploy to: an extension-made space where the caller is owner or
/// collaborator (C8, C27). Found by its exact name.
async fn space_of(
    caller: &Caller<'_>,
    deployment: &Deployment,
) -> Result<SpaceSummary, ConnectError> {
    let query = SpaceListQuery {
        name: Some(deployment.space.as_str().to_owned()),
        role: Some(RoleFilter::Collaborator),
        ..SpaceListQuery::default()
    };
    content::list_spaces(caller, query)
        .await?
        .into_iter()
        .find(|s| s.name == deployment.space)
        .ok_or_else(ConnectError::not_found)
}

/// Whether the task has ended, as far as this read shows: the deployment
/// has ended and the read holds the end of its log.
async fn finished(
    caller: &Caller<'_>,
    id: DeploymentId,
    deployment: &Deployment,
    read: &Read,
    first: u64,
) -> Result<bool, ConnectError> {
    if !deployment.state.is_terminal() {
        return Ok(false);
    }
    if read.result.is_some() {
        return Ok(true);
    }
    if !read.complete {
        return Ok(false);
    }
    // Nothing at or after a few events before `first`: the client is past
    // every line the log has, or the log is gone.
    if read.last_id.is_none() && first > 0 {
        return Ok(true);
    }
    // The store says it ended a moment before the log does; a log without
    // its `result` is taken as complete after a while, when nothing
    // follows what was read.
    let now = crate::bundles::now_ms();
    let waited = deployment
        .finished_at
        .is_none_or(|t| now.saturating_sub(t.as_millis()) > RESULT_GRACE_MS);
    if !waited {
        return Ok(false);
    }
    match read.last_id {
        None => Ok(true),
        Some(last) => Ok(read_log(caller, id, last, u64::MAX)
            .await?
            .last_id
            .is_none()),
    }
}

/// The error of an ended deployment, as `"<hub code>: <message>"`.
fn error_text(deployment: &Deployment) -> String {
    let text = match (&deployment.error, deployment.state) {
        (Some(ErrorBody { code, message, .. }), _) => format!("{}: {}", code.as_str(), message),
        (None, DeploymentState::Cancelled) => {
            "deploy.cancelled: The deployment was cancelled.".to_owned()
        }
        (None, _) => "deploy.failed: The deployment failed.".to_owned(),
    };
    let start_failed = deployment.state == DeploymentState::Failed
        && deployment.phase == Some(Phase::Start)
        && deployment.foreign_bundle_id.is_some();
    if start_failed {
        let text = text.trim_end();
        let stop = if text.ends_with('.') { "" } else { "." };
        format!("{text}{stop} {PIN_HINT}")
    } else {
        text
    }
}

/// The lines after the log of an ended deployment.
fn end_lines(deployment: &Deployment, space: &SpaceSummary, info: &ServerInfo) -> Vec<String> {
    let page = content::dashboard_url(info, space.id);
    if deployment.state == DeploymentState::Succeeded {
        let mut lines = vec![match deployment.version {
            Some(v) => format!("Deployed version {v} of space `{}`.", space.name),
            None => format!("Deployed space `{}`.", space.name),
        }];
        lines.push(format!("Its address: {}", space.url));
        lines.push(format!("Its page on the Hub: {page}"));
        lines
    } else {
        vec![
            format!("The deployment failed: {}", clean(&error_text(deployment))),
            format!("Its log on the Hub: {page}/logs"),
        ]
    }
}

/// The index of the first end line: after the `result` event's line, or
/// after the last event read. Without a read event: where the client is
/// when the log is gone (`gone`), so that none of the end lines is lost;
/// otherwise the client is past the end of the log, whose end lines were
/// before `from`, the first line read.
fn end_start(read: &Read, first: u64, from: u64, gone: bool) -> u64 {
    read.result
        .or(read.last_id.map(|last| last + 1))
        .unwrap_or(if gone { first.max(1) } else { from })
}

/// Whether the log has no event at all: it is gone, or was never written.
/// Only the start of the Hub's answer is read. An answer that breaks off
/// before its end is an error, as a failed read of the Hub is, and not an
/// empty log.
async fn log_is_empty(caller: &Caller<'_>, id: DeploymentId) -> Result<bool, ConnectError> {
    let response = caller
        .raw(Method::GET, &log_path(id), Vec::new(), Body::empty())
        .await?;
    if !response.status().is_success() {
        return Err(inner::answer(response)
            .await
            .err()
            .unwrap_or_else(unreadable));
    }
    has_no_event(response.into_body()).await
}

/// Whether a log's answer holds no event, read to its end or to its first
/// event.
async fn has_no_event(body: Body) -> Result<bool, ConnectError> {
    let mut decoder = SseDecoder::new();
    let mut data = body.into_data_stream();
    while let Some(chunk) = data.next().await {
        let chunk = chunk.map_err(|_| unreadable())?;
        let Ok(frames) = decoder.push(&chunk) else {
            return Ok(false);
        };
        if frames.iter().any(|f| f.id.is_some()) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// A place among the user's polls, waiting [`MAX_SLOT_WAIT`] for one from
/// `asked` on. The wait does not depend on the poll's own `wait`: a poll
/// with `wait=0` that finds no place still waits, so that a client that
/// asks again at once does not spin.
async fn poll_slot(
    polls: &Arc<PerUser>,
    user: &str,
    asked: tokio::time::Instant,
) -> Option<crate::slots::Slot> {
    polls.open_by(user, asked + MAX_SLOT_WAIT).await
}

/// The answer of a poll that has nothing new: the task goes on from
/// `first`.
fn nothing_new(id: DeploymentId, first: u64) -> Value {
    json!({
        "id": id.to_string(),
        "output": [],
        "last": first,
        "finished": false,
        "code": 0,
        "error": "",
        "result": null,
    })
}

/// `GET /v1/tasks/{id}`.
pub async fn get(
    caller: &Caller<'_>,
    polls: &Arc<PerUser>,
    info: &ServerInfo,
    id: &str,
    query: Option<&str>,
) -> Result<Value, ConnectError> {
    let id: DeploymentId = id.parse().map_err(|_| ConnectError::not_found())?;
    let first = number(query, "first")?;
    let wait = Duration::from_secs(number(query, "wait")?).min(MAX_WAIT);
    let mut deployment = fetch_deployment(caller, id).await?;
    let space = space_of(caller, &deployment).await?;
    let user = crate::users::id(caller).await?;
    let asked = tokio::time::Instant::now();
    let Some(_slot) = poll_slot(polls, &user, asked).await else {
        return Ok(nothing_new(id, first));
    };
    let wait = wait.saturating_sub(asked.elapsed());

    let from = first.saturating_sub(LOOKBACK).max(1);
    let mut read = read_log(caller, id, from - 1, first).await?;
    let mut done = finished(caller, id, &deployment, &read, first).await?;
    if !done && read.lines.is_empty() && !wait.is_zero() {
        let known = read.last_id.unwrap_or(from - 1);
        wait_for_more(caller, id, known, wait).await;
        deployment = fetch_deployment(caller, id).await?;
        read = read_log(caller, id, from - 1, first).await?;
        done = finished(caller, id, &deployment, &read, first).await?;
    }

    let mut lines: Vec<(u64, String)> = Vec::new();
    if first == 0 {
        lines.push((
            0,
            format!("Deploying to space `{}` of True Open Seat Hub.", space.name),
        ));
    }
    // Told apart only when it matters: an ended task, nothing read.
    let gone = done && read.last_id.is_none() && first > 0 && log_is_empty(caller, id).await?;
    let end_start = end_start(&read, first, from, gone);
    lines.append(&mut read.lines);
    let mut last = lines.last().map_or(first, |(index, _)| index + 1);
    if done {
        let end = end_lines(&deployment, &space, info);
        last = end_start + end.len() as u64;
        lines.extend((end_start..).zip(end).filter(|(index, _)| *index >= first));
    }
    let output: Vec<String> = lines.into_iter().map(|(_, line)| line).collect();
    let error = if done && deployment.state != DeploymentState::Succeeded {
        error_text(&deployment)
    } else {
        String::new()
    };
    Ok(json!({
        "id": id.to_string(),
        "output": output,
        "last": last.max(first),
        "finished": done,
        "code": i32::from(!error.is_empty()),
        "error": error,
        "result": null,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use openseat_types::api::deployments::{LineEvent, PhaseEvent, ResultEvent};
    use openseat_types::api::{LogStream, Timestamp};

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

    fn frame(id: u64, event: DeploymentLogEvent) -> SseFrame {
        let mut frame = event.to_frame();
        frame.id = Some(id.to_string());
        frame
    }

    fn line(text: &str) -> DeploymentLogEvent {
        DeploymentLogEvent::Line(LineEvent {
            stream: LogStream::Stdout,
            text: text.to_owned(),
        })
    }

    #[test]
    fn a_read_keeps_the_lines_from_first_and_stops_at_the_result() {
        let mut read = Read::default();
        let phase = DeploymentLogEvent::Phase(PhaseEvent {
            name: Phase::Plan,
            status: PhaseStatus::Started,
            duration_ms: None,
        });
        assert!(read.take(&frame(3, phase), 4));
        assert!(read.take(&frame(4, line("four")), 4));
        // A frame without an id, or of an unknown event, is passed over.
        let mut unnamed = line("x").to_frame();
        unnamed.id = None;
        assert!(read.take(&unnamed, 4));
        let result = DeploymentLogEvent::Result(ResultEvent {
            state: DeploymentState::Succeeded,
            error: None,
        });
        assert!(!read.take(&frame(5, result), 4));
        assert_eq!(read.lines, vec![(4, "four".to_owned())]);
        assert_eq!(
            (read.last_id, read.result, read.complete),
            (Some(5), Some(5), true)
        );
    }

    #[test]
    fn a_read_stops_at_the_bound_of_a_poll() {
        let mut read = Read::default();
        let mut id = 0;
        while read.take(&frame(id + 1, line("a line")), 0) {
            id += 1;
        }
        assert_eq!(read.lines.len(), MAX_POLL_LINES);
        assert!(!read.complete && read.result.is_none());
        let mut read = Read::default();
        let long = "x".repeat(MAX_LINE_CHARS);
        let mut taken = 0;
        while read.take(&frame(taken + 1, line(&long)), 0) {
            taken += 1;
        }
        assert!(read.bytes >= MAX_POLL_BYTES && read.bytes < MAX_POLL_BYTES + 5000);
    }

    #[test]
    fn the_end_lines_begin_after_the_log_or_where_the_client_is() {
        let mut read = Read::default();
        // The log is gone: the first end line is the one the client asks
        // for, not one of those before it, which it never got.
        assert_eq!(end_start(&read, 12, 8, true), 12);
        assert_eq!(end_start(&read, 0, 1, true), 1);
        // Past the end of a log that is there: its end lines were before.
        assert_eq!(end_start(&read, 12, 8, false), 8);
        read.last_id = Some(9);
        assert_eq!(end_start(&read, 12, 8, false), 10);
        read.result = Some(7);
        assert_eq!(end_start(&read, 12, 3, true), 7);
        let empty = nothing_new(DeploymentId::new(), 5);
        assert_eq!(empty["output"], json!([]));
        assert_eq!(
            (empty["last"].as_u64(), empty["finished"].as_bool()),
            (Some(5), Some(false))
        );
    }

    #[tokio::test]
    async fn a_broken_answer_is_not_an_empty_log() {
        let empty = Body::from(": a comment\n\n");
        assert!(has_no_event(empty).await.unwrap());
        let one = Body::from("id: 1\nevent: line\ndata: {}\n\n");
        assert!(!has_no_event(one).await.unwrap());
        let pieces = [
            Ok(axum::body::Bytes::from_static(b": a comment\n\n")),
            Err(std::io::Error::other("cut")),
        ];
        let broken = Body::from_stream(futures_util::stream::iter(pieces));
        assert!(has_no_event(broken).await.is_err());
    }

    #[tokio::test]
    async fn a_poll_without_a_place_waits_even_with_no_wait() {
        let polls = Arc::new(PerUser::new(1));
        let _held = polls.open("u").unwrap();
        let asked = tokio::time::Instant::now();
        assert!(poll_slot(&polls, "u", asked).await.is_none());
        assert!(asked.elapsed() >= MAX_SLOT_WAIT, "{:?}", asked.elapsed());
        // A place that is free is taken at once.
        let asked = tokio::time::Instant::now();
        assert!(poll_slot(&polls, "v", asked).await.is_some());
        assert!(asked.elapsed() < Duration::from_secs(1));
    }

    fn deployment(state: DeploymentState, phase: Option<Phase>, foreign: bool) -> Deployment {
        serde_json::from_value(json!({
            "id": DeploymentId::new().to_string(),
            "space": "s",
            "bundle_id": null,
            "foreign_bundle_id": foreign.then(|| openseat_types::id::ForeignBundleId::new().to_string()),
            "state": state,
            "phase": phase,
            "version": null,
            "error": null,
            "user": "u",
            "created_at": Timestamp::from_millis(0),
            "finished_at": null,
        }))
        .unwrap()
    }

    #[test]
    fn the_error_names_a_cancellation_and_a_converted_start_suggests_pins() {
        let cancelled = deployment(DeploymentState::Cancelled, None, true);
        assert_eq!(
            error_text(&cancelled),
            "deploy.cancelled: The deployment was cancelled."
        );
        let started = deployment(DeploymentState::Failed, Some(Phase::Start), true);
        assert!(error_text(&started).ends_with(PIN_HINT));
        let own = deployment(DeploymentState::Failed, Some(Phase::Start), false);
        assert!(!error_text(&own).contains("pin"));
        let restore = deployment(DeploymentState::Failed, Some(Phase::Restore), true);
        assert!(!error_text(&restore).contains("pin"));
    }
}
