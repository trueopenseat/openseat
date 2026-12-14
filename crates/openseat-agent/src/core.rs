//! The agent's shared state: the epoch, the live connections, what the
//! launcher said, and what is reported to the Hub.

use crate::config::AgentConfig;
use crate::launcher::LauncherState;
use crate::listeners::Listener;
use crate::logs::LogSink;
use crate::mux::Control;
use crate::pki::{AgentIdentity, DropOutcome, Trust};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, watch};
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
    /// The last `started`, `exec_failed`, `signal_refused` and `ended`
    /// messages.
    pub last: HashMap<&'static str, Map<String, Value>>,
    pub listeners: Vec<Listener>,
}

/// The small pool of handshakes that have not yet shown a certificate
/// (M1): at most `max` at once, and at most `per_key` from one source
/// (an IPv4 address, or an IPv6 /64). A newcomer is never refused: when the
/// pool or its source's share is full, the oldest pending handshake (of
/// that source, or overall) is cancelled to make room, so that silent
/// connections from any number of sources cannot keep the Hub out.
pub struct Preauth {
    max: usize,
    per_key: usize,
    inner: Mutex<PreState>,
}

#[derive(Default)]
struct PreState {
    next: u64,
    /// Oldest first.
    q: std::collections::VecDeque<(u64, IpAddr, CancellationToken)>,
}

/// A slot of the pre-authentication pool; given back on drop.
pub struct PreauthGuard {
    pool: Arc<Preauth>,
    seq: u64,
    token: CancellationToken,
}

/// The source a handshake is counted under: an IPv4 address, or the /64 of
/// an IPv6 one.
fn source_key(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(v6) => {
            let mut o = v6.octets();
            o[8..].fill(0);
            IpAddr::V6(o.into())
        }
        v4 => v4,
    }
}

impl Preauth {
    pub fn new(max: usize, per_key: usize) -> Arc<Preauth> {
        Arc::new(Preauth {
            max: max.max(1),
            per_key: per_key.max(1),
            inner: Mutex::new(PreState::default()),
        })
    }

    /// A slot for a peer at `ip`.
    pub fn enter(self: &Arc<Self>, ip: IpAddr) -> PreauthGuard {
        let key = source_key(ip);
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        while g.q.iter().filter(|e| e.1 == key).count() >= self.per_key {
            if let Some(e) =
                g.q.iter()
                    .position(|e| e.1 == key)
                    .and_then(|i| g.q.remove(i))
            {
                e.2.cancel();
            }
        }
        while g.q.len() >= self.max {
            if let Some(e) = g.q.pop_front() {
                e.2.cancel();
            }
        }
        let seq = g.next;
        g.next += 1;
        let token = CancellationToken::new();
        g.q.push_back((seq, key, token.clone()));
        PreauthGuard {
            pool: self.clone(),
            seq,
            token,
        }
    }
}

impl PreauthGuard {
    /// Cancelled when a newer connection took this slot.
    pub fn evicted(&self) -> CancellationToken {
        self.token.clone()
    }
}

impl Drop for PreauthGuard {
    fn drop(&mut self) {
        let mut g = self.pool.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = g.q.iter().position(|e| e.0 == self.seq) {
            g.q.remove(i);
        }
    }
}

/// Why `admit` refused.
#[derive(Debug, PartialEq, Eq)]
pub enum AdmitError {
    /// A higher epoch has been seen.
    Lower(u64),
    /// The authority that vouched for the connection is gone.
    Authority,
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
    /// The inode of the agent's own listening socket, which `/proc/net`
    /// shows and the listener report leaves out (C62).
    pub own_inode: Option<u64>,
    /// Raised each time a connection is admitted; a build's proxy
    /// connection waits on it for a Hub.
    pub hub_gen: watch::Sender<u64>,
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
        if matches!(kind, "started" | "exec_failed" | "ended" | "signal_refused") {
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

    /// Runs `f` under the registry's lock if a connection of this epoch,
    /// with this token, may still act: it is open and no higher epoch has
    /// been admitted. `admit` takes the same lock, so an action committed
    /// here and the admission of a higher epoch are in one order or the
    /// other, never both (C32). `f` is short and does not wait. Lock order:
    /// the registry's, then the launcher's.
    pub fn if_current<R>(
        &self,
        epoch: u64,
        token: &CancellationToken,
        f: impl FnOnce() -> R,
    ) -> Option<R> {
        let r = self.reg.lock().unwrap_or_else(|e| e.into_inner());
        if token.is_cancelled() || epoch < r.highest_epoch {
            return None;
        }
        Some(f())
    }

    /// Accepts a `hello`'s epoch for connection `id`: refused when it is
    /// lower than the highest seen, or when the authority that vouched for
    /// the connection has been dropped since (checked before anything is
    /// raised or cancelled); otherwise recorded, and every connection of a
    /// lower epoch is cancelled at once (C32).
    pub fn admit(&self, id: u64, entry: ConnEntry) -> Result<(), AdmitError> {
        let mut r = self.reg.lock().unwrap_or_else(|e| e.into_inner());
        if entry.epoch < r.highest_epoch {
            return Err(AdmitError::Lower(r.highest_epoch));
        }
        if !self.trust.holds(&entry.authority) {
            return Err(AdmitError::Authority);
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
        drop(r);
        self.hub_gen.send_modify(|g| *g += 1);
        Ok(())
    }

    /// Drops an authority and closes its connections in one step (C51).
    /// `own` is the authority of the connection that asks: it cannot drop
    /// that one.
    pub fn drop_authority(&self, fp: &str, own: &str) -> Result<DropOutcome, ()> {
        if fp == own {
            return Err(());
        }
        let mut r = self.reg.lock().unwrap_or_else(|e| e.into_inner());
        let out = self.trust.drop_authority(fp);
        if out == DropOutcome::Dropped {
            r.conns.retain(|_, c| {
                if c.authority == fp {
                    c.cancel.cancel();
                    false
                } else {
                    true
                }
            });
        }
        Ok(out)
    }

    pub fn forget(&self, id: u64) {
        self.reg
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .conns
            .remove(&id);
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
