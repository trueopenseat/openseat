//! The agent's shared state: the epoch, the live connections, what the
//! launcher said, and what is reported to the Hub.

use crate::config::AgentConfig;
use crate::deadline::DeadlineState;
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

/// Why a change of the authorities was refused.
#[derive(Debug, PartialEq, Eq)]
pub enum TrustError {
    /// The connection may no longer act: it is closed, replaced by a
    /// higher epoch, or its own authority has been dropped.
    Gone,
    /// A connection cannot drop the authority that vouches for it.
    Own,
    /// The certificate is not an authority's.
    Bad(String),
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
    /// The moving deadline of the workload (C36).
    pub deadline: DeadlineState,
    pub log: Option<LogSink>,
    /// The inode of the agent's own listening socket, which `/proc/net`
    /// shows and the listener report leaves out (C62).
    pub own_inode: Option<u64>,
    /// Raised each time a connection is admitted; a build's proxy
    /// connection waits on it for a Hub.
    pub hub_gen: watch::Sender<u64>,
    /// Whether the application's Hub socket is bound and served: from the
    /// start (`--hub-socket`), or once the Hub asked for it with the
    /// environment.
    pub hub_socket: Mutex<bool>,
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

    /// Whether a connection may still change the authorities: it is open,
    /// no higher epoch has been admitted, and the authority that vouched
    /// for it is still held. Called under the registry's lock.
    fn may_change_trust(
        &self,
        r: &Registry,
        epoch: u64,
        token: &CancellationToken,
        own: &str,
    ) -> bool {
        !token.is_cancelled() && epoch >= r.highest_epoch && self.trust.holds(own)
    }

    /// Adds an authority for a connection that may still act, and gives
    /// the authorities held after it (C51). The check, the change and the
    /// answer are under the registry's lock, which `drop_authority` takes
    /// too: an add by a connection whose authority has been dropped never
    /// lands after the drop, and an answer never leaves out what was
    /// added before it.
    pub fn add_authority(
        &self,
        pem: &str,
        own: &str,
        epoch: u64,
        token: &CancellationToken,
    ) -> Result<Vec<String>, TrustError> {
        let r = self.reg.lock().unwrap_or_else(|e| e.into_inner());
        if !self.may_change_trust(&r, epoch, token, own) {
            return Err(TrustError::Gone);
        }
        self.trust.add_pem(pem).map_err(TrustError::Bad)?;
        Ok(self.trust.fingerprints())
    }

    /// Drops an authority and closes its connections in one step, and
    /// gives the authorities held after it (C51). `own` is the authority
    /// of the connection that asks: it cannot drop that one, and it
    /// cannot drop any once its own has been dropped.
    pub fn drop_authority(
        &self,
        fp: &str,
        own: &str,
        epoch: u64,
        token: &CancellationToken,
    ) -> Result<(DropOutcome, Vec<String>), TrustError> {
        if fp == own {
            return Err(TrustError::Own);
        }
        let mut r = self.reg.lock().unwrap_or_else(|e| e.into_inner());
        if !self.may_change_trust(&r, epoch, token, own) {
            return Err(TrustError::Gone);
        }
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
        Ok((out, self.trust.fingerprints()))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pki::provider;
    use crate::testkit::TestAuthority;

    fn core_with(auths: &[&TestAuthority]) -> Core {
        let trust = Arc::new(Trust::new(provider()));
        for a in auths {
            trust.add_pem(&a.pem()).unwrap();
        }
        let cfg = AgentConfig::new(
            "11111111-1111-4111-8111-111111111111",
            "nonce",
            "installation",
            Vec::new(),
        );
        Core {
            identity: AgentIdentity::generate(&cfg.instance, &cfg.nonce).unwrap(),
            cfg,
            trust,
            reg: Mutex::new(Registry::default()),
            status: Mutex::new(Status::default()),
            bus: broadcast::channel(2).0,
            launcher: LauncherState::default(),
            deadline: DeadlineState::default(),
            log: None,
            own_inode: None,
            hub_gen: watch::channel(0).0,
            hub_socket: Mutex::new(false),
            shutdown: CancellationToken::new(),
        }
    }

    /// The race of the rotation after a theft (C51): a handler of a
    /// connection under the old authority has passed its first check, the
    /// Hub's drop of that authority runs, and only then does the handler
    /// reach the change. Its token here is one the drop did not cancel,
    /// which is the worst the race can give: the add is still refused,
    /// because the connection's own authority is no longer held.
    #[test]
    fn an_add_by_a_connection_whose_authority_was_dropped_is_refused() {
        let (old, new, thief) = (
            TestAuthority::new("old"),
            TestAuthority::new("new"),
            TestAuthority::new("thief"),
        );
        let core = core_with(&[&old, &new]);
        let (on_old, on_new) = (CancellationToken::new(), CancellationToken::new());

        let (out, held) = core
            .drop_authority(&old.fingerprint(), &new.fingerprint(), 1, &on_new)
            .unwrap();
        assert_eq!(out, DropOutcome::Dropped);
        assert_eq!(held, vec![new.fingerprint()]);

        assert_eq!(
            core.add_authority(&thief.pem(), &old.fingerprint(), 1, &on_old),
            Err(TrustError::Gone)
        );
        assert_eq!(core.trust.fingerprints(), vec![new.fingerprint()]);
        // Nor does it drop what replaced it.
        let third = TestAuthority::new("third");
        core.add_authority(&third.pem(), &new.fingerprint(), 1, &on_new)
            .unwrap();
        assert_eq!(
            core.drop_authority(&new.fingerprint(), &old.fingerprint(), 1, &on_old),
            Err(TrustError::Gone)
        );
        assert!(core.trust.holds(&new.fingerprint()));
    }

    /// A cancelled connection, and one a higher epoch replaced, change
    /// nothing; the answer to a change names what is held under the lock.
    #[test]
    fn a_change_of_the_authorities_needs_a_connection_that_may_act() {
        let (a, b) = (TestAuthority::new("a"), TestAuthority::new("b"));
        let core = core_with(&[&a]);
        let token = CancellationToken::new();
        core.reg.lock().unwrap().highest_epoch = 2;
        assert_eq!(
            core.add_authority(&b.pem(), &a.fingerprint(), 1, &token),
            Err(TrustError::Gone)
        );
        let mut both = vec![a.fingerprint(), b.fingerprint()];
        both.sort();
        assert_eq!(
            core.add_authority(&b.pem(), &a.fingerprint(), 2, &token),
            Ok(both)
        );
        token.cancel();
        assert_eq!(
            core.drop_authority(&b.fingerprint(), &a.fingerprint(), 2, &token),
            Err(TrustError::Gone)
        );
        assert_eq!(core.trust.len(), 2);
    }
}
