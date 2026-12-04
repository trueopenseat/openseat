//! The program's log: one JSON object per line on standard error, which
//! the unit sends to the journal. Standard output is the socket; nothing
//! is ever printed there.
//!
//! A record never holds a password or a message of PAM: a refusal names
//! its reason from a fixed list, and a PAM result by the name of its code.
//! A user name is recorded only once it is known to be an account's, so
//! that a password typed into the name field is not kept.

use serde::Serialize;
use std::sync::{Arc, Mutex};

/// What a record is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Event {
    /// The program cannot serve: its configuration, the Hub's user.
    Startup,
    /// The connection was closed without an answer.
    Closed,
    /// The versions were answered.
    Versions,
    /// The attempt was refused.
    Refused,
    /// The attempt was accepted.
    Accepted,
    /// A refusal was written later than its fixed time.
    Late,
}

/// One line of the log.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Record {
    pub event: Event,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer_uid: Option<u32>,
    /// The address the Hub says the attempt came from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client: Option<String>,
    /// The account, once the name is known to be one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// The name of PAM's result code, never its messages.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pam: Option<String>,
    pub message: String,
}

impl Record {
    pub fn new(event: Event, message: impl Into<String>) -> Self {
        Self {
            event,
            peer_uid: None,
            client: None,
            user: None,
            pam: None,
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
                .unwrap_or_else(|_| "{\"event\":\"startup\",\"message\":\"unprintable\"}".into());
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
        let mut record = Record::new(Event::Refused, "PAM refused");
        record.client = Some("192.0.2.1".to_owned());
        record.pam = Some("AuthenticationError".to_owned());
        assert_eq!(
            serde_json::to_string(&record).unwrap(),
            r#"{"event":"refused","client":"192.0.2.1","pam":"AuthenticationError","message":"PAM refused"}"#
        );
    }
}
