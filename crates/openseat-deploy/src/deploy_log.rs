//! The deployment log: what `openseat deploy` prints while it waits.
//!
//! Every deployment has one file of events under the layout's deployment
//! log directory, one JSON object per line. Each event has an id that
//! counts from 1, so a client that lost its connection asks for what
//! follows the last id it saw. While a deployment runs, its events are
//! also sent to whoever follows it.

use crate::util::io_error;
use openseat_types::api::deployments::{
    DeploymentLogEvent, DeploymentState, LineEvent, PhaseEvent, PhaseStatus, ResultEvent,
};
use openseat_types::api::{ErrorBody, LogStream, Phase, SseFrame};
use openseat_types::error::Result;
use openseat_types::id::DeploymentId;
use openseat_types::paths::Layout;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::sync::broadcast;

/// The longest line kept; a longer one is cut.
pub const MAX_LINE_BYTES: usize = 8 * 1024;
/// The most `line` events one deployment keeps. Phases and the result are
/// always written.
pub const MAX_LINES: u64 = 100_000;
/// How many of the latest lines an error carries as its `log_tail`.
pub const TAIL_LINES: usize = 20;

/// One event of a deployment log, with its id.
#[derive(Clone, Debug, PartialEq)]
pub struct LogRecord {
    /// Counts from 1 within one deployment.
    pub id: u64,
    pub event: DeploymentLogEvent,
}

impl LogRecord {
    /// The event as a server-sent event whose `id` is the record's, so
    /// that a browser or the CLI can resume with `Last-Event-ID`.
    pub fn to_frame(&self) -> SseFrame {
        let mut frame = self.event.to_frame();
        frame.id = Some(self.id.to_string());
        frame
    }
}

/// A record as one line of the file.
#[derive(Serialize, Deserialize)]
struct Stored {
    id: u64,
    event: String,
    data: serde_json::Value,
}

fn decode(line: &str) -> Option<LogRecord> {
    let stored: Stored = serde_json::from_str(line).ok()?;
    let frame = SseFrame {
        event: stored.event,
        data: stored.data.to_string(),
        id: None,
    };
    let event = DeploymentLogEvent::from_frame(&frame).ok()??;
    Some(LogRecord {
        id: stored.id,
        event,
    })
}

struct LiveState {
    file: File,
    next_id: u64,
    lines: u64,
    tail: VecDeque<String>,
    finished: bool,
}

struct Live {
    state: Mutex<LiveState>,
    tx: broadcast::Sender<LogRecord>,
}

/// The logs of all deployments.
pub struct DeployLogs {
    dir: PathBuf,
    live: Mutex<HashMap<DeploymentId, Arc<Live>>>,
}

impl DeployLogs {
    pub fn new(layout: &Layout) -> Self {
        Self {
            dir: layout.deployment_logs(),
            live: Mutex::new(HashMap::new()),
        }
    }

    /// The file of a deployment's log.
    pub fn path(&self, deployment: DeploymentId) -> PathBuf {
        self.dir.join(format!("{deployment}.log"))
    }

    fn lives(&self) -> MutexGuard<'_, HashMap<DeploymentId, Arc<Live>>> {
        self.live.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Opens the log of a deployment that is about to run. If the file
    /// exists, as after a Hub restart, new events follow those in it.
    pub fn open(&self, deployment: DeploymentId) -> Result<DeployLog> {
        if let Some(live) = self.lives().get(&deployment) {
            return Ok(DeployLog {
                live: Arc::clone(live),
            });
        }
        std::fs::create_dir_all(&self.dir)
            .map_err(|e| io_error("cannot create the deployment log directory", &e))?;
        let path = self.path(deployment);
        let earlier = read_file(&path, 0);
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| io_error("cannot open the deployment log", &e))?;
        let (tx, _) = broadcast::channel(1024);
        let live = Arc::new(Live {
            state: Mutex::new(LiveState {
                file,
                next_id: earlier.last().map_or(1, |r| r.id + 1),
                lines: earlier
                    .iter()
                    .filter(|r| matches!(r.event, DeploymentLogEvent::Line(_)))
                    .count() as u64,
                tail: VecDeque::new(),
                finished: false,
            }),
            tx,
        });
        self.lives().insert(deployment, Arc::clone(&live));
        Ok(DeployLog { live })
    }

    /// Forgets a finished deployment's writer. Its file stays.
    pub fn close(&self, deployment: DeploymentId) {
        self.lives().remove(&deployment);
    }

    /// The events with an id greater than `after` that exist now.
    pub fn read(&self, deployment: DeploymentId, after: u64) -> Vec<LogRecord> {
        read_file(&self.path(deployment), after)
    }

    /// As [`DeployLogs::read`], up to the event at which the events read
    /// reach `max_bytes` as the file stores them. A reader that wants the
    /// rest asks again after the last id it got; an empty answer is the
    /// end of what exists now.
    pub fn read_bounded(
        &self,
        deployment: DeploymentId,
        after: u64,
        max_bytes: usize,
    ) -> Vec<LogRecord> {
        read_file_bounded(&self.path(deployment), after, max_bytes)
    }

    /// At most the last `n` events, read from the end of the file, so that
    /// a long log is not read whole.
    pub fn tail(&self, deployment: DeploymentId, n: usize) -> Vec<LogRecord> {
        read_tail(&self.path(deployment), n)
    }

    /// The error of a deployment that has ended, as its log records it:
    /// its last event, since nothing is written after the result. Only the
    /// end of the file is read.
    pub fn result(&self, deployment: DeploymentId) -> Option<ResultEvent> {
        self.tail(deployment, 1)
            .into_iter()
            .find_map(|record| match record.event {
                DeploymentLogEvent::Result(result) => Some(result),
                _ => None,
            })
    }

    /// The events with an id greater than `after`, then, while the
    /// deployment runs, each new event as it is written. The stream ends
    /// after the `result` event, or at the end of what exists when the
    /// deployment is not running in this process.
    pub fn follow(&self, deployment: DeploymentId, after: u64) -> LogFollower {
        // Subscribe first, so that nothing written while the file is read
        // is missed; what arrives twice is told apart by its id.
        let rx = self
            .lives()
            .get(&deployment)
            .map(|live| live.tx.subscribe());
        let backlog: VecDeque<LogRecord> = self.read(deployment, after).into();
        LogFollower {
            path: self.path(deployment),
            last: after,
            backlog,
            rx,
            done: false,
        }
    }

    /// Removes a deployment's log file.
    pub fn remove(&self, deployment: DeploymentId) {
        let _ = std::fs::remove_file(self.path(deployment));
    }
}

fn read_file(path: &Path, after: u64) -> Vec<LogRecord> {
    read_file_bounded(path, after, usize::MAX)
}

fn read_file_bounded(path: &Path, after: u64, max_bytes: usize) -> Vec<LogRecord> {
    let Ok(file) = File::open(path) else {
        return Vec::new();
    };
    let mut read = 0usize;
    let mut records = Vec::new();
    for line in BufReader::new(file).lines().map_while(|line| line.ok()) {
        if read >= max_bytes {
            break;
        }
        let Some(record) = decode(&line) else {
            continue;
        };
        if record.id > after {
            read = read.saturating_add(line.len() + 1);
            records.push(record);
        }
    }
    records
}

/// The last `n` records of the file: it is read backwards a block at a
/// time until `n` whole lines are found, then forwards from there.
fn read_tail(path: &Path, n: usize) -> Vec<LogRecord> {
    const BLOCK: u64 = 64 * 1024;
    let Ok(mut file) = File::open(path) else {
        return Vec::new();
    };
    let Ok(len) = file.seek(SeekFrom::End(0)) else {
        return Vec::new();
    };
    let mut start = len;
    let mut newlines = 0usize;
    let mut block = vec![0u8; BLOCK as usize];
    // The file ends with a newline; the one before the first line wanted
    // is number `n + 1` counted from the end.
    'search: while start > 0 {
        let from = start.saturating_sub(BLOCK);
        let size = usize::try_from(start - from).unwrap_or(0);
        if file.seek(SeekFrom::Start(from)).is_err() || file.read_exact(&mut block[..size]).is_err()
        {
            return Vec::new();
        }
        for (i, byte) in block[..size].iter().enumerate().rev() {
            if *byte == b'\n' {
                newlines += 1;
                if newlines > n {
                    start = from + i as u64 + 1;
                    break 'search;
                }
            }
        }
        start = from;
    }
    if file.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let records: Vec<LogRecord> = BufReader::new(file)
        .lines()
        .map_while(|line| line.ok())
        .filter_map(|line| decode(&line))
        .collect();
    let skip = records.len().saturating_sub(n);
    records.into_iter().skip(skip).collect()
}

/// The writer of one deployment's log. Cheap to clone.
#[derive(Clone)]
pub struct DeployLog {
    live: Arc<Live>,
}

impl DeployLog {
    fn state(&self) -> MutexGuard<'_, LiveState> {
        self.live.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self, state: &mut LiveState, event: DeploymentLogEvent) {
        let frame = event.to_frame();
        let stored = Stored {
            id: state.next_id,
            event: frame.event,
            data: serde_json::from_str(&frame.data).unwrap_or(serde_json::Value::Null),
        };
        // A log that cannot be written must not stop the deployment.
        if let Ok(mut line) = serde_json::to_vec(&stored) {
            line.push(b'\n');
            let _ = state.file.write_all(&line);
        }
        let record = LogRecord {
            id: state.next_id,
            event,
        };
        state.next_id += 1;
        let _ = self.live.tx.send(record);
    }

    /// A phase began, succeeded or failed.
    pub fn phase(&self, name: Phase, status: PhaseStatus, duration_ms: Option<u64>) {
        let mut state = self.state();
        if state.finished {
            return;
        }
        self.write(
            &mut state,
            DeploymentLogEvent::Phase(PhaseEvent {
                name,
                status,
                duration_ms,
            }),
        );
    }

    /// One line of output. A line break ends the line; a long line is cut.
    pub fn line(&self, stream: LogStream, text: &str) {
        let mut state = self.state();
        if state.finished {
            return;
        }
        let text = text.strip_suffix('\n').unwrap_or(text);
        for text in text.split('\n') {
            let text = text.trim_end_matches('\r');
            if state.lines >= MAX_LINES {
                if state.lines == MAX_LINES {
                    state.lines += 1;
                    self.write(
                        &mut state,
                        DeploymentLogEvent::Line(LineEvent {
                            stream: LogStream::Hub,
                            text: "the log is full; further lines are left out".to_owned(),
                        }),
                    );
                }
                return;
            }
            let mut end = text.len().min(MAX_LINE_BYTES);
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            let text = &text[..end];
            state.lines += 1;
            if stream != LogStream::Hub {
                if state.tail.len() == TAIL_LINES {
                    state.tail.pop_front();
                }
                state.tail.push_back(text.to_owned());
            }
            self.write(
                &mut state,
                DeploymentLogEvent::Line(LineEvent {
                    stream,
                    text: text.to_owned(),
                }),
            );
        }
    }

    /// A line the Hub writes itself.
    pub fn hub(&self, text: &str) {
        self.line(LogStream::Hub, text);
    }

    /// The latest lines of output that are not the Hub's own, and forgets
    /// them: each phase's error carries the output of that phase.
    pub fn take_tail(&self) -> Vec<String> {
        self.state().tail.drain(..).collect()
    }

    /// The last event. Nothing is written after it.
    pub fn result(&self, state: DeploymentState, error: Option<ErrorBody>) {
        let mut live = self.state();
        if live.finished {
            return;
        }
        live.finished = true;
        self.write(
            &mut live,
            DeploymentLogEvent::Result(ResultEvent { state, error }),
        );
        let _ = live.file.sync_all();
    }
}

/// Reads a deployment's log from an id onwards. See [`DeployLogs::follow`].
pub struct LogFollower {
    path: PathBuf,
    last: u64,
    backlog: VecDeque<LogRecord>,
    rx: Option<broadcast::Receiver<LogRecord>>,
    done: bool,
}

impl LogFollower {
    fn deliver(&mut self, record: LogRecord) -> LogRecord {
        self.last = record.id;
        if matches!(record.event, DeploymentLogEvent::Result(_)) {
            self.done = true;
        }
        record
    }

    /// The next event, or `None` when the stream has ended.
    pub async fn next(&mut self) -> Option<LogRecord> {
        loop {
            if self.done {
                return None;
            }
            if let Some(record) = self.backlog.pop_front() {
                if record.id > self.last {
                    return Some(self.deliver(record));
                }
                continue;
            }
            let rx = self.rx.as_mut()?;
            match rx.recv().await {
                Ok(record) if record.id > self.last => return Some(self.deliver(record)),
                Ok(_) => {}
                // This reader was too slow for the channel: the file has
                // what it missed.
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    self.backlog = read_file(&self.path, self.last).into();
                }
                Err(broadcast::error::RecvError::Closed) => {
                    self.rx = None;
                    self.backlog = read_file(&self.path, self.last).into();
                    if self.backlog.is_empty() {
                        return None;
                    }
                }
            }
        }
    }

    /// Every remaining event, for callers that do not stream.
    pub async fn collect(mut self) -> Vec<LogRecord> {
        let mut all = Vec::new();
        while let Some(record) = self.next().await {
            all.push(record);
        }
        all
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openseat_types::error::{Error, ErrorCode};

    fn logs() -> (tempfile::TempDir, DeployLogs) {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
        let logs = DeployLogs::new(&layout);
        (dir, logs)
    }

    fn texts(records: &[LogRecord]) -> Vec<String> {
        records
            .iter()
            .filter_map(|r| match &r.event {
                DeploymentLogEvent::Line(line) => Some(line.text.clone()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn events_get_rising_ids_and_are_read_back_from_the_file() {
        let (_dir, logs) = logs();
        let id = DeploymentId::new();
        let log = logs.open(id).unwrap();
        log.phase(Phase::Plan, PhaseStatus::Started, None);
        log.line(LogStream::Stdout, "first\nsecond\r\n");
        log.result(DeploymentState::Succeeded, None);
        let all = logs.read(id, 0);
        assert_eq!(
            all.iter().map(|r| r.id).collect::<Vec<_>>(),
            vec![1, 2, 3, 4]
        );
        assert_eq!(texts(&all), vec!["first", "second"]);
        assert!(matches!(all[3].event, DeploymentLogEvent::Result(_)));
        assert_eq!(all[1].to_frame().id.as_deref(), Some("2"));
    }

    #[tokio::test]
    async fn a_client_resumes_after_the_last_id_it_saw() {
        let (_dir, logs) = logs();
        let id = DeploymentId::new();
        let log = logs.open(id).unwrap();
        for n in 0..5 {
            log.hub(&format!("line {n}"));
        }
        let mut first = logs.follow(id, 0);
        let mut seen = 0;
        for _ in 0..3 {
            seen = first.next().await.unwrap().id;
        }
        drop(first);
        log.hub("line 5");
        log.result(DeploymentState::Succeeded, None);
        let rest = logs.follow(id, seen).collect().await;
        assert_eq!(texts(&rest), vec!["line 3", "line 4", "line 5"]);
        assert_eq!(rest.first().unwrap().id, seen + 1);
        assert!(matches!(
            rest.last().unwrap().event,
            DeploymentLogEvent::Result(_)
        ));
    }

    #[tokio::test]
    async fn a_follower_sees_events_written_after_it_began_and_ends_at_the_result() {
        let (_dir, logs) = logs();
        let id = DeploymentId::new();
        let log = logs.open(id).unwrap();
        log.hub("before");
        let follower = logs.follow(id, 0);
        let reading = tokio::spawn(follower.collect());
        tokio::task::yield_now().await;
        log.line(LogStream::Stderr, "during");
        let error = ErrorBody::from(Error::new(ErrorCode::RestoreTimeout, "too slow"))
            .phase(Phase::Restore)
            .log_tail(log.take_tail());
        log.result(DeploymentState::Failed, Some(error));
        log.hub("after the result is not written");
        let all = reading.await.unwrap();
        assert_eq!(texts(&all), vec!["before", "during"]);
        let DeploymentLogEvent::Result(result) = &all.last().unwrap().event else {
            panic!("the stream ends with the result");
        };
        let error = result.error.as_ref().unwrap();
        assert_eq!(error.code, ErrorCode::RestoreTimeout);
        assert_eq!(error.phase, Some(Phase::Restore));
        assert_eq!(error.log_tail, vec!["during"]);
        assert_eq!(logs.result(id).unwrap().state, DeploymentState::Failed);
    }

    #[tokio::test]
    async fn a_finished_log_is_followed_to_its_end_without_a_writer() {
        let (_dir, logs) = logs();
        let id = DeploymentId::new();
        let log = logs.open(id).unwrap();
        log.hub("only");
        log.result(DeploymentState::Cancelled, None);
        logs.close(id);
        drop(log);
        let all = logs.follow(id, 0).collect().await;
        assert_eq!(all.len(), 2);
        // A log that does not exist is an empty stream, not an error.
        assert!(
            logs.follow(DeploymentId::new(), 0)
                .collect()
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn long_lines_are_cut_and_the_tail_keeps_the_latest_output() {
        let (_dir, logs) = logs();
        let id = DeploymentId::new();
        let log = logs.open(id).unwrap();
        log.line(LogStream::Stdout, &"é".repeat(MAX_LINE_BYTES));
        for n in 0..30 {
            log.line(LogStream::Stdout, &format!("out {n}"));
        }
        log.hub("not part of the tail");
        let all = logs.read(id, 0);
        assert!(texts(&all)[0].len() <= MAX_LINE_BYTES);
        let tail = log.take_tail();
        assert_eq!(tail.len(), TAIL_LINES);
        assert_eq!(tail.last().unwrap(), "out 29");
        assert!(log.take_tail().is_empty());
    }

    #[tokio::test]
    async fn the_tail_is_the_end_of_what_a_whole_read_gives() {
        let (_dir, logs) = logs();
        let id = DeploymentId::new();
        assert!(logs.tail(id, 5).is_empty(), "no file, no records");
        let log = logs.open(id).unwrap();
        // Several blocks, with lines longer than a block's remainder.
        for n in 0..3000 {
            let long = if n % 7 == 0 {
                "x".repeat(5000)
            } else {
                String::new()
            };
            log.line(LogStream::Stdout, &format!("out {n} {long}"));
        }
        let all = logs.read(id, 0);
        for n in [0, 1, 7, 200, 2999, 3000, 5000] {
            let tail = logs.tail(id, n);
            assert_eq!(tail, all[all.len().saturating_sub(n)..], "{n}");
        }
    }

    #[tokio::test]
    async fn a_bounded_read_stops_near_its_bound_and_goes_on_after_its_last_id() {
        let (_dir, logs) = logs();
        let id = DeploymentId::new();
        let log = logs.open(id).unwrap();
        for n in 0..1000 {
            log.hub(&format!("line {n} {}", "x".repeat(100)));
        }
        log.result(DeploymentState::Succeeded, None);
        let all = logs.read(id, 0);
        let mut got = Vec::new();
        let mut after = 0;
        loop {
            let page = logs.read_bounded(id, after, 10_000);
            let Some(last) = page.last() else { break };
            assert!(page.len() < 100, "{}", page.len());
            after = last.id;
            got.extend(page);
        }
        assert_eq!(got, all);
        assert!(logs.read_bounded(DeploymentId::new(), 0, 10).is_empty());
    }

    #[tokio::test]
    async fn a_reopened_log_continues_its_ids() {
        let (_dir, logs) = logs();
        let id = DeploymentId::new();
        let log = logs.open(id).unwrap();
        log.hub("one");
        logs.close(id);
        drop(log);
        let log = logs.open(id).unwrap();
        log.hub("two");
        assert_eq!(
            logs.read(id, 0).iter().map(|r| r.id).collect::<Vec<_>>(),
            vec![1, 2]
        );
    }
}
