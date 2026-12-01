//! The helper's log: one JSON object per line on standard error, which
//! journald keeps. Every request and every refusal is written.
//!
//! A record never holds an environment value, a command line or the
//! content of a file.

use serde::Serialize;
use std::sync::{Arc, Mutex};

/// What a record is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Event {
    /// The helper started or cannot start.
    Startup,
    /// A request was done.
    Done,
    /// A request, a caller or a frame was refused.
    Refused,
    /// A request was valid and the system did not do it.
    Failed,
    /// Something was found that a well-behaved program does not leave.
    Suspicious,
}

/// One line of the log.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Record {
    pub event: Event,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer_uid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer_pid: Option<i32>,
    /// The request's id, chosen by the caller.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation: Option<&'static str>,
    /// The unit, space or build the request is about.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    pub message: String,
}

impl Record {
    pub fn new(event: Event, message: impl Into<String>) -> Self {
        Self {
            event,
            peer_uid: None,
            peer_pid: None,
            request: None,
            operation: None,
            subject: None,
            message: message.into(),
        }
    }
}

type Sink = dyn Fn(&Record) + Send + Sync;

/// Where records go.
#[derive(Clone)]
pub struct Log(Arc<Sink>);

impl Log {
    /// Standard error, one JSON object per line.
    pub fn stderr() -> Self {
        Self(Arc::new(|record| {
            let line = serde_json::to_string(record)
                .unwrap_or_else(|_| "{\"event\":\"failed\",\"message\":\"unprintable\"}".into());
            eprintln!("{line}");
        }))
    }

    /// A log kept in memory, for tests.
    pub fn memory() -> (Self, Arc<Mutex<Vec<Record>>>) {
        let records = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&records);
        let log = Self(Arc::new(move |record: &Record| {
            sink.lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(record.clone());
        }));
        (log, records)
    }

    pub fn write(&self, record: &Record) {
        (self.0)(record);
    }
}

impl std::fmt::Debug for Log {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Log")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_is_one_json_object_without_empty_fields() {
        let mut record = Record::new(Event::Refused, "the unit is not one of the Hub's");
        record.peer_uid = Some(997);
        record.operation = Some("stop");
        assert_eq!(
            serde_json::to_string(&record).unwrap(),
            r#"{"event":"refused","peer_uid":997,"operation":"stop","message":"the unit is not one of the Hub's"}"#
        );
        let (log, records) = Log::memory();
        log.write(&record);
        assert_eq!(*records.lock().unwrap(), [record]);
    }
}
