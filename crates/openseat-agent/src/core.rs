//! The agent's shared state: the epoch, the live connections, what the
//! launcher said, and what is reported to the Hub.

use crate::config::AgentConfig;
use crate::launcher::LauncherState;
use crate::listeners::Listener;
use crate::logs::LogSink;
use crate::mux::Control;
use crate::pki::{AgentIdentity, Trust};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::sync::atomic::AtomicU16;
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

/// A connection that answered its first message.
pub struct ConnEntry {
    pub epoch: u64,
    /// The fingerprint of the authority that issued its Hub certificate.
    pub authority: String,
    pub cancel: CancellationToken,
    /// For the agent's own streams (a build's proxy); present once the
    /// agent has answered `hello`.
    pub control: Control,
}

#[derive(Default)]
pub struct Registry {
    pub highest_epoch: u64,
    pub conns: HashMap<u64, ConnEntry>,
}

/// What a new connection learns that it did not see happen.
#[derive(Default)]
pub struct Status {
    /// The last `started`, `exec_failed` and `ended` messages.
    pub last: HashMap<&'static str, Map<String, Value>>,
    pub listeners: Vec<Listener>,
}

pub struct Core {
    pub cfg: AgentConfig,
    pub identity: AgentIdentity,
    pub trust: Arc<Trust>,
    pub reg: Mutex<Registry>,
    pub status: Mutex<Status>,
    /// Messages from the agent that every live connection passes on.
    pub bus: broadcast::Sender<(&'static str, Map<String, Value>)>,
    pub launcher: LauncherState,
    pub log: Option<LogSink>,
    pub own_port: AtomicU16,
    pub shutdown: CancellationToken,
}

impl Core {
    /// Passes a message from the agent to the Hub (`started`,
    /// `exec_failed`, `ended`, `signal_refused`, `listener`).
    pub fn publish(&self, kind: &'static str, fields: Value) {
        let m = match fields {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        if matches!(kind, "started" | "exec_failed" | "ended") {
            self.status
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .last
                .insert(kind, m.clone());
        }
        let _ = self.bus.send((kind, m));
    }

    pub fn highest_epoch(&self) -> u64 {
        self.reg
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .highest_epoch
    }

    /// Whether a connection of this epoch may still act: no higher epoch
    /// has been accepted (C32).
    pub fn is_current(&self, epoch: u64) -> bool {
        epoch >= self.highest_epoch()
    }

    /// Accepts a `hello`'s epoch for connection `id`: refused when it is
    /// lower than the highest seen; otherwise recorded, and every
    /// connection of a lower epoch is cancelled at once (C32).
    pub fn admit(&self, id: u64, entry: ConnEntry) -> Result<(), u64> {
        let mut r = self.reg.lock().unwrap_or_else(|e| e.into_inner());
        if entry.epoch < r.highest_epoch {
            return Err(r.highest_epoch);
        }
        if entry.epoch > r.highest_epoch {
            r.highest_epoch = entry.epoch;
            let epoch = entry.epoch;
            r.conns.retain(|_, c| {
                if c.epoch < epoch {
                    c.cancel.cancel();
                    false
                } else {
                    true
                }
            });
        }
        r.conns.insert(id, entry);
        Ok(())
    }

    pub fn forget(&self, id: u64) {
        self.reg
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .conns
            .remove(&id);
    }

    /// Closes every connection that an authority's certificate opened
    /// (C51). Returns how many.
    pub fn close_authority(&self, fp: &str) -> usize {
        let mut r = self.reg.lock().unwrap_or_else(|e| e.into_inner());
        let mut n = 0;
        r.conns.retain(|_, c| {
            if c.authority == fp {
                c.cancel.cancel();
                n += 1;
                false
            } else {
                true
            }
        });
        n
    }

    /// The control of the newest connection of the highest epoch, for a
    /// stream the agent opens.
    pub fn newest_control(&self) -> Option<(Control, CancellationToken)> {
        let r = self.reg.lock().unwrap_or_else(|e| e.into_inner());
        r.conns
            .iter()
            .filter(|(_, c)| c.epoch == r.highest_epoch && !c.cancel.is_cancelled())
            .max_by_key(|(id, _)| **id)
            .map(|(_, c)| (c.control.clone(), c.cancel.clone()))
    }
}
