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
    /// The last `started`, `exec_failed` and `ended` messages.
    pub last: HashMap<&'static str, Map<String, Value>>,
    pub listeners: Vec<Listener>,
}

/// The small pool of handshakes that have not yet shown a certificate
/// (M1): at most `max` at once, and at most `per_ip` from one source
/// address. A slot is held until the TLS handshake ends or times out.
pub struct Preauth {
    max: usize,
    per_ip: usize,
    inner: Mutex<(usize, HashMap<IpAddr, usize>)>,
}

/// A slot of the pre-authentication pool; given back on drop.
pub struct PreauthGuard {
    pool: Arc<Preauth>,
    ip: IpAddr,
}

impl Preauth {
    pub fn new(max: usize, per_ip: usize) -> Arc<Preauth> {
        Arc::new(Preauth {
            max,
            per_ip,
            inner: Mutex::new((0, HashMap::new())),
        })
    }

    /// A slot for a peer at `ip`, or `None` when the pool or the address's
    /// share is full.
    pub fn enter(self: &Arc<Self>, ip: IpAddr) -> Option<PreauthGuard> {
        let ip = ip.to_canonical();
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.0 >= self.max || g.1.get(&ip).copied().unwrap_or(0) >= self.per_ip {
            return None;
        }
        g.0 += 1;
        *g.1.entry(ip).or_insert(0) += 1;
        Some(PreauthGuard {
            pool: self.clone(),
            ip,
        })
    }
}

impl Drop for PreauthGuard {
    fn drop(&mut self) {
        let mut g = self.pool.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.0 = g.0.saturating_sub(1);
        if let Some(n) = g.1.get_mut(&self.ip) {
            *n -= 1;
            if *n == 0 {
                g.1.remove(&self.ip);
            }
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
