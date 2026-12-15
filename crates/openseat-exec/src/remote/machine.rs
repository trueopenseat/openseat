//! The record-first state machine of §6: what the Hub writes before it
//! acts, what it does when the answer is lost, and what it concludes when
//! it finds pods again (C24, C31, C32, C33, C35, C51, C52, C53).
//!
//! The machine knows a [`Cluster`], the [`RemoteRecords`] and the Hub's
//! credentials, and nothing of which kind it serves: the Kubernetes client
//! (6.1-C) and the host-pod cluster of the tests are two clusters.

use super::authority::{Authorities, HubCredentials};
use super::cluster::{
    Cluster, ClusterError, LABEL_BACKEND, LABEL_INSTALLATION, LABEL_INSTANCE, LABEL_OWNER, Pod,
    PodFailure, PodPlan, Waiting,
};
use super::link::{AgentLink, LinkError, LinkParams, Msg, backoff, error_code, error_message};
use super::records::{Holders, RemoteRecords};
use crate::backend::{BoxStream, Check, ExitReason, ListedInstance, ProbeResult, Status};
use crate::logs::LogStream;
use base64::Engine as _;
use openseat_agent::proto;
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::id::InstanceId;
use openseat_types::remote::{RemoteInstance, RemoteKind, RemoteState};
use openseat_types::spec::{InstanceMetadata, InstanceSpec};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::{Notify, OnceCell, watch};
use tokio_util::sync::{CancellationToken, DropGuard};

/// Why a pod did not start or was ended, in the words of §6.
pub mod reason {
    pub const NO_CAPACITY: &str = "backend.no_capacity";
    pub const IMAGE_MISSING: &str = "backend.image_missing";
    pub const FORBIDDEN: &str = "backend.forbidden";
    pub const POD_MUTATED: &str = "backend.pod_mutated";
    pub const IMAGE_WRONG_PLATFORM: &str = "backend.image_wrong_platform";
    pub const IMAGE_CHANGED: &str = "backend.image_changed";
    pub const VOLUME_MISMATCH: &str = "backend.volume_mismatch";
    pub const RUNTIME_UNAVAILABLE: &str = "backend.runtime_unavailable";
    pub const LISTENER_EXPOSED: &str = "backend.listener_exposed";
    pub const POD_EVICTED: &str = "backend.pod_evicted";
    /// Not in the table of §6: the pod is gone and nothing says why.
    pub const POD_GONE: &str = "backend.pod_gone";
    /// Not in the table of §6: the Hub that began the start did not live to
    /// hand over the environment.
    pub const START_INTERRUPTED: &str = "backend.start_interrupted";
    /// Not in the table of §6: the pod was replaced by an authority
    /// rotation's `--replace` (C51).
    pub const AUTHORITY_ROTATED: &str = "backend.authority_rotated";
    /// A stop that was asked and done.
    pub const STOPPED: &str = "stopped";

    /// Whether back-off counts the reason as a crash of the instance (§6).
    pub fn counts_as_crash(reason: &str) -> bool {
        reason == LISTENER_EXPOSED
    }
}

/// What the Hub does with an error code of the agent (§4 "Messages"; this
/// piece owns the list).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentFault {
    /// `agent.epoch_lower`: another Hub holds the instance with a higher
    /// epoch. This one stands down and never asks again (C32); callers
    /// get `instance.lost`.
    Superseded,
    /// The agent refuses for now, or refuses something this Hub may get
    /// right later: counted as a refusal, retried with the back-off of
    /// C52, and the instance is unreachable meanwhile.
    Refusal,
    /// The pod cannot do what it was made for: at a start, the pod is
    /// deleted and the row closed with this reason of §6.
    Ends(&'static str),
}

/// The list: each error code of the agent, and what follows from it.
///
/// | Code | When | The Hub |
/// | --- | --- | --- |
/// | `agent.epoch_lower` | `hello` | stands down for good |
/// | `agent.wrong_instance` | `hello` | a refusal; the address is another pod's, the cluster is asked again |
/// | `agent.version` | `hello` | a refusal; at a start `backend.runtime_unavailable` (the agent's image is of another release) |
/// | `agent.bad_message` | any | a refusal; for `env` at a start `backend.runtime_unavailable` |
/// | `agent.launcher_missing` | `env` | `backend.runtime_unavailable`: the launcher did not connect in the start timeout |
/// | `agent.not_ready` | `env`, `stop` | a refusal: asked again |
/// | `agent.finish_failed` | `finish` | the finishing's own failure, when it is built (§5) |
///
/// A code that is not in the list is a refusal.
pub fn agent_fault(code: &str) -> AgentFault {
    match code {
        proto::ERR_EPOCH_LOWER => AgentFault::Superseded,
        proto::ERR_LAUNCHER_MISSING | proto::ERR_VERSION => {
            AgentFault::Ends(reason::RUNTIME_UNAVAILABLE)
        }
        _ => AgentFault::Refusal,
    }
}

/// What the machine is configured with. The defaults are those of a real
/// cluster; tests shorten the waits.
#[derive(Clone, Debug)]
pub struct RemoteConfig {
    pub backend: String,
    pub installation: String,
    pub member_id: String,
    pub owner_name: String,
    /// From the create call to a pod that answers (the pull time-out).
    pub startup_timeout: Duration,
    /// How long a call waits for the connection to an agent.
    pub connect_wait: Duration,
    /// A row with no pod, older than this, is closed (§6).
    pub no_pod_grace: Duration,
    /// A pod with no row, older than this, is deleted (§6).
    pub orphan_age: Duration,
    /// Between the two complete lists that name a pod an orphan.
    pub orphan_gap: Duration,
    /// Added to a stop's grace before the pod is deleted (C53).
    pub stop_extra: Duration,
    /// How often a pod is asked about while it is waited for.
    pub poll: Duration,
    /// The wait after the first refusal, doubled after each, up to `max`
    /// (C52).
    pub backoff_base: Duration,
    pub backoff_max: Duration,
    /// How often each connection is looked at without a reason to.
    pub reconcile_every: Duration,
    /// Whether a listener the agent reports ends the instance (C62). Off
    /// for the host-pod kind, which shares its host's network.
    pub check_listeners: bool,
    /// How long a closed row is kept.
    pub keep_closed: Duration,
    /// The wait for the workload's first word after the environment.
    pub started_wait: Duration,
    /// How long a message to an agent that changes its trust waits.
    pub request_timeout: Duration,
}

impl RemoteConfig {
    pub fn new(backend: &str, installation: &str, member_id: &str, owner_name: &str) -> Self {
        RemoteConfig {
            backend: backend.to_owned(),
            installation: installation.to_owned(),
            member_id: member_id.to_owned(),
            owner_name: owner_name.to_owned(),
            startup_timeout: Duration::from_secs(120),
            connect_wait: Duration::from_secs(10),
            no_pod_grace: Duration::from_secs(60),
            orphan_age: Duration::from_secs(120),
            orphan_gap: Duration::from_secs(10),
            stop_extra: Duration::from_secs(10),
            poll: Duration::from_millis(100),
            backoff_base: Duration::from_secs(5),
            backoff_max: Duration::from_secs(300),
            reconcile_every: Duration::from_secs(30),
            check_listeners: true,
            keep_closed: Duration::from_secs(7 * 24 * 3600),
            started_wait: Duration::from_secs(10),
            request_timeout: Duration::from_secs(10),
        }
    }
}

/// A point of §6 at which a test makes the Hub stop, as a crash does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CrashPoint {
    /// The row is written (step 1).
    AfterInsert,
    /// `asked_at` is set; no pod yet (step 2).
    AfterAsked,
    /// The pod exists; nothing of it is recorded.
    AfterCreate,
    /// The pod's UID and address are recorded.
    AfterPodRecorded,
    /// The agent accepted a connection and its fingerprint is recorded.
    AfterConnect,
    /// The environment was handed over.
    AfterEnv,
    /// The row says `stopping` (step 5).
    AfterStopping,
    /// The agent answered the stop.
    AfterAgentStop,
    /// The exit is stored.
    AfterExitStored,
    /// The pod is deleted; the row is not closed.
    AfterDelete,
}

/// What a caller sees of one instance's connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkStatus {
    pub connected: bool,
    /// Connections made since the instance was taken.
    pub attempts: u32,
    /// Refusals in a row, as the back-off counts them.
    pub refusals: u32,
    /// How the last attempt failed, in words an operator reads.
    pub last_error: Option<String>,
    /// The wait before the next attempt, while there is one.
    pub retry_in: Option<Duration>,
    /// Another Hub holds a higher epoch; this one has stood down (C32).
    pub superseded: bool,
    /// The authority that issued the current connection's certificate.
    pub authority: Option<String>,
    /// Connections open now: the current one and those being retired.
    pub open_connections: usize,
    /// How many connections have been accepted since the instance was
    /// taken: a renewal makes one.
    pub generation: u32,
    /// The last signal the launcher could not send, as the agent passed it
    /// on (C49): the workload may outlive a stop.
    pub signal_refused: Option<String>,
}

#[derive(Default)]
struct ConnState {
    attempts: u32,
    generation: u32,
    refusals: u32,
    last_error: Option<String>,
    retry_at: Option<Instant>,
    superseded: bool,
    retiring: Vec<Arc<AgentLink>>,
    signal_refused: Option<String>,
}

struct Conn {
    token: CancellationToken,
    link: watch::Sender<Option<Arc<AgentLink>>>,
    state: Mutex<ConnState>,
}

static LAST_EPOCH: AtomicI64 = AtomicI64::new(0);

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn unavailable(message: impl Into<String>) -> Error {
    Error::new(ErrorCode::BackendRuntimeUnavailable, message.into())
}

fn lost(id: &InstanceId) -> Error {
    Error::new(
        ErrorCode::InstanceLost,
        format!("instance {id} is not held"),
    )
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The error a failed start or a lost instance is given: the code of the
/// reason's nearest, and the reason first in the message.
fn reason_error(why: &str, detail: &str) -> Error {
    let code = match why {
        reason::IMAGE_MISSING => ErrorCode::BackendImageMissing,
        reason::IMAGE_WRONG_PLATFORM | reason::IMAGE_CHANGED => ErrorCode::BackendImageUnusable,
        _ => ErrorCode::BackendRuntimeUnavailable,
    };
    Error::new(code, format!("{why}: {detail}"))
}

struct Shared {
    cfg: RemoteConfig,
    cluster: Arc<dyn Cluster>,
    records: Arc<dyn RemoteRecords>,
    holders: Arc<dyn Holders>,
    creds: HubCredentials,
    epoch: OnceCell<i64>,
    conns: Mutex<HashMap<String, Arc<Conn>>>,
    root: CancellationToken,
    nudge: Notify,
    orphans: Mutex<HashMap<String, (String, Instant)>>,
    /// Instances whose start is in this process's hands: only for these
    /// may the environment still be on its way.
    starting: Mutex<std::collections::HashSet<String>>,
    /// The plan of each instance this process knows the plan of: the pod
    /// and the agent's report are compared with it at every connection
    /// (C28).
    plans: Mutex<HashMap<String, Arc<PodPlan>>>,
    #[cfg_attr(not(feature = "host-pod"), allow(dead_code))]
    crash: Mutex<Option<CrashPoint>>,
    log_file: Box<dyn Fn(&InstanceId) -> PathBuf + Send + Sync>,
}

/// The remote kind's machine.
pub struct Remote {
    sh: Arc<Shared>,
    _stop: DropGuard,
}

impl std::fmt::Debug for Remote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Remote")
            .field("backend", &self.sh.cfg.backend)
            .field("member", &self.sh.cfg.member_id)
            .finish_non_exhaustive()
    }
}

impl Remote {
    pub fn new(
        cfg: RemoteConfig,
        cluster: Arc<dyn Cluster>,
        records: Arc<dyn RemoteRecords>,
        holders: Arc<dyn Holders>,
        creds: HubCredentials,
        log_file: impl Fn(&InstanceId) -> PathBuf + Send + Sync + 'static,
    ) -> Remote {
        let root = CancellationToken::new();
        Remote {
            sh: Arc::new(Shared {
                cfg,
                cluster,
                records,
                holders,
                creds,
                epoch: OnceCell::new(),
                conns: Mutex::new(HashMap::new()),
                root: root.clone(),
                nudge: Notify::new(),
                orphans: Mutex::new(HashMap::new()),
                starting: Mutex::new(std::collections::HashSet::new()),
                plans: Mutex::new(HashMap::new()),
                crash: Mutex::new(None),
                log_file: Box::new(log_file),
            }),
            _stop: root.drop_guard(),
        }
    }

    pub fn config(&self) -> &RemoteConfig {
        &self.sh.cfg
    }

    pub fn authorities(&self) -> &Authorities {
        self.sh.creds.authorities()
    }

    pub fn records(&self) -> &Arc<dyn RemoteRecords> {
        &self.sh.records
    }

    pub fn cluster(&self) -> &Arc<dyn Cluster> {
        &self.sh.cluster
    }

    /// Makes the Hub stop at `point` of the next operation that reaches
    /// it, as a crash would: the call returns an error and nothing after
    /// the point is done.
    #[cfg(feature = "host-pod")]
    pub fn crash_at(&self, point: Option<CrashPoint>) {
        *lock(&self.sh.crash) = point;
    }

    /// This process's epoch (C32): above every epoch stored and above the
    /// wall clock, so that a database restored from an older copy still
    /// gives an epoch above the agents'.
    pub async fn epoch(&self) -> Result<i64> {
        self.sh.epoch().await
    }

    /// Asks every connection to look at the authorities again, now.
    pub fn nudge(&self) {
        self.sh.nudge.notify_waiters();
    }

    /// What is known of an instance's connection.
    pub fn link_status(&self, id: &InstanceId) -> Option<LinkStatus> {
        let conn = lock(&self.sh.conns).get(id.as_str()).cloned()?;
        let cur = conn.link.borrow().clone();
        let st = lock(&conn.state);
        let alive = cur.as_ref().filter(|l| !l.is_closed());
        Some(LinkStatus {
            connected: alive.is_some(),
            attempts: st.attempts,
            refusals: st.refusals,
            last_error: st.last_error.clone(),
            retry_in: st
                .retry_at
                .map(|t| t.saturating_duration_since(Instant::now())),
            superseded: st.superseded,
            authority: alive.map(|l| l.authority().to_owned()),
            open_connections: usize::from(alive.is_some())
                + st.retiring.iter().filter(|l| !l.is_closed()).count(),
            generation: st.generation,
            signal_refused: st.signal_refused.clone(),
        })
    }

    /// Exchanges open on connections of `authority` (a fingerprint),
    /// across the instances this Hub holds (C51).
    pub fn open_exchanges_on(&self, authority: &str) -> usize {
        let conns: Vec<_> = lock(&self.sh.conns).values().cloned().collect();
        let mut n = 0;
        for c in conns {
            let cur = c.link.borrow().clone();
            n += cur
                .iter()
                .filter(|l| l.authority() == authority)
                .map(|l| l.open_streams())
                .sum::<usize>();
            n += lock(&c.state)
                .retiring
                .iter()
                .filter(|l| l.authority() == authority)
                .map(|l| l.open_streams())
                .sum::<usize>();
        }
        n
    }

    /// Gives the plan of an instance this Hub did not start itself (one it
    /// found again, §6): the kind makes it from the stored specification.
    /// Every later connection compares the pod and the agent's report with
    /// it (C28). An instance this Hub started has its plan already.
    pub fn set_plan(&self, id: &InstanceId, plan: PodPlan) {
        lock(&self.sh.plans).insert(id.to_string(), Arc::new(plan));
    }

    /// Opens the connection of an instance this Hub holds at once, whether
    /// or not one is open (C32: the higher epoch drops the earlier
    /// holder's).
    pub async fn hold(&self, id: &InstanceId) -> Result<RemoteInstance> {
        self.sh.held(id).await
    }

    /// Writes rows and sends what the authorities need to every agent that
    /// answers: the keys' reconciliation (C27). Returns the instances that
    /// did not answer.
    pub async fn sync_authorities(&self) -> Result<Vec<InstanceId>> {
        self.sh.sync_all().await
    }

    /// Step 3's replacement (C51): deletes the pod of an instance and closes
    /// its row, as a redeployment does.
    pub async fn replace(&self, id: &InstanceId, why: &str) -> Result<()> {
        let Some(row) = self.sh.records.get(id).await? else {
            return Ok(());
        };
        self.sh.end_pod(&row, why, None).await
    }
}

fn parse_addr(text: &str) -> Option<SocketAddr> {
    text.parse().ok()
}

impl Shared {
    #[cfg(feature = "host-pod")]
    fn crash_check(&self, point: CrashPoint) -> Result<()> {
        let mut c = lock(&self.crash);
        if *c == Some(point) {
            *c = None;
            return Err(unavailable(format!("the Hub stopped at {point:?}")));
        }
        Ok(())
    }

    #[cfg(not(feature = "host-pod"))]
    fn crash_check(&self, _point: CrashPoint) -> Result<()> {
        Ok(())
    }

    async fn epoch(&self) -> Result<i64> {
        self.epoch
            .get_or_try_init(|| async {
                let highest = self.records.highest_epoch().await?;
                let mut want = (highest + 1).max(now_ms());
                loop {
                    let last = LAST_EPOCH.load(Ordering::SeqCst);
                    want = want.max(last + 1);
                    if LAST_EPOCH
                        .compare_exchange(last, want, Ordering::SeqCst, Ordering::SeqCst)
                        .is_ok()
                    {
                        return Ok::<i64, Error>(want);
                    }
                }
            })
            .await
            .copied()
    }

    fn labels(&self, id: &InstanceId) -> std::collections::BTreeMap<String, String> {
        [
            (LABEL_INSTALLATION, self.cfg.installation.clone()),
            (LABEL_BACKEND, self.cfg.backend.clone()),
            (LABEL_INSTANCE, id.to_string()),
            (LABEL_OWNER, self.cfg.owner_name.clone()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect()
    }

    /// The row of an instance this Hub holds. A row of a holder that is
    /// gone is taken (C32); one another live member holds is not mine.
    async fn held(self: &Arc<Self>, id: &InstanceId) -> Result<RemoteInstance> {
        let Some(row) = self.records.get(id).await? else {
            return Err(lost(id));
        };
        if row.backend != self.cfg.backend || row.state == RemoteState::Closed {
            return Err(lost(id));
        }
        let epoch = self.epoch().await?;
        if row.member_id == self.cfg.member_id && row.owner_epoch == epoch {
            self.ensure_conn(&row);
            return Ok(row);
        }
        if row.member_id == self.cfg.member_id || self.holders.is_gone(&row.member_id).await {
            return match self
                .records
                .take(id, &self.cfg.member_id, &self.cfg.owner_name, epoch)
                .await?
            {
                Some(taken) => {
                    self.ensure_conn(&taken);
                    Ok(taken)
                }
                None => Err(lost(id)),
            };
        }
        Err(lost(id))
    }

    fn conn(&self, id: &InstanceId) -> Option<Arc<Conn>> {
        lock(&self.conns).get(id.as_str()).cloned()
    }

    /// Starts the task that keeps a connection to the instance, once.
    fn ensure_conn(self: &Arc<Self>, row: &RemoteInstance) {
        self.spawn_conn(row, None);
    }

    fn spawn_conn(self: &Arc<Self>, row: &RemoteInstance, first: Option<Arc<AgentLink>>) {
        let mut conns = lock(&self.conns);
        if let Some(c) = conns.get(row.id.as_str())
            && !c.token.is_cancelled()
        {
            return;
        }
        let conn = Arc::new(Conn {
            token: self.root.child_token(),
            link: watch::channel(first).0,
            state: Mutex::new(ConnState::default()),
        });
        conns.insert(row.id.to_string(), conn.clone());
        drop(conns);
        let sh = self.clone();
        let id = row.id.clone();
        tokio::spawn(async move { sh.manage(id, conn).await });
    }

    fn drop_conn(&self, id: &InstanceId) {
        if let Some(c) = lock(&self.conns).remove(id.as_str()) {
            c.token.cancel();
        }
        lock(&self.plans).remove(id.as_str());
    }

    /// The connection of an instance, waiting for the manager to make one.
    async fn link_for(self: &Arc<Self>, row: &RemoteInstance) -> Result<Arc<AgentLink>> {
        self.ensure_conn(row);
        let Some(conn) = self.conn(&row.id) else {
            return Err(unavailable("no connection to the agent"));
        };
        let mut rx = conn.link.subscribe();
        let deadline = tokio::time::Instant::now() + self.cfg.connect_wait;
        loop {
            if let Some(l) = rx.borrow().clone().filter(|l| !l.is_closed()) {
                return Ok(l);
            }
            {
                let st = lock(&conn.state);
                if st.superseded {
                    return Err(Error::new(
                        ErrorCode::InstanceLost,
                        "another Hub holds this instance with a higher epoch",
                    ));
                }
            }
            if conn.token.is_cancelled() {
                return Err(unavailable("the connection to the agent was given up"));
            }
            match tokio::time::timeout_at(deadline, rx.changed()).await {
                Ok(Ok(())) => {}
                _ => {
                    let why = lock(&conn.state)
                        .last_error
                        .clone()
                        .unwrap_or_else(|| "no answer".to_owned());
                    return Err(unavailable(format!("the agent is unreachable: {why}")));
                }
            }
        }
    }

    // ----- the connection's task -----------------------------------------

    async fn manage(self: Arc<Self>, id: InstanceId, conn: Arc<Conn>) {
        loop {
            if conn.token.is_cancelled() {
                break;
            }
            let row = match self.records.get(&id).await {
                Ok(Some(r)) => r,
                Ok(None) => break,
                Err(_) => {
                    self.sleep(&conn, self.cfg.poll * 10).await;
                    continue;
                }
            };
            let epoch = match self.epoch().await {
                Ok(e) => e,
                Err(_) => {
                    self.sleep(&conn, self.cfg.poll * 10).await;
                    continue;
                }
            };
            if row.state == RemoteState::Closed {
                break;
            }
            if row.member_id != self.cfg.member_id || row.owner_epoch != epoch {
                // Taken by another holder: stand down.
                lock(&conn.state).superseded = true;
                conn.link.send_replace(None);
                break;
            }
            let cur = conn.link.borrow().clone().filter(|l| !l.is_closed());
            let signing = self
                .creds
                .authorities()
                .get()
                .signing()
                .fingerprint()
                .to_owned();
            match cur {
                Some(link) => {
                    let due = link.renew_at() <= SystemTime::now() || link.authority() != signing;
                    if due {
                        match self.renew(&row, &conn, &link).await {
                            Ok(()) => continue,
                            Err(Stop::Fatal) => break,
                            Err(Stop::Retry) => {
                                let wait = self.wait_after_failure(&conn);
                                self.sleep(&conn, wait).await;
                                continue;
                            }
                        }
                    }
                    {
                        // Nothing is wanted that was refused: the wait starts over.
                        let mut st = lock(&conn.state);
                        st.refusals = 0;
                        st.last_error = None;
                        st.retry_at = None;
                    }
                    let _ = self.sync_trust(&link, &row).await;
                    let until = link
                        .renew_at()
                        .duration_since(SystemTime::now())
                        .unwrap_or(Duration::ZERO)
                        .min(self.cfg.reconcile_every);
                    tokio::select! {
                        _ = conn.token.cancelled() => break,
                        _ = link.closed() => {
                            conn.link.send_replace(None);
                        }
                        _ = tokio::time::sleep(until) => {}
                        _ = self.nudge.notified() => {}
                    }
                }
                None => match self.connect_for(&row, &conn).await {
                    Ok(link) => {
                        conn.link.send_replace(Some(link));
                    }
                    Err(Stop::Fatal) => break,
                    Err(Stop::Retry) => {
                        let wait = self.wait_after_failure(&conn);
                        self.sleep(&conn, wait).await;
                    }
                },
            }
        }
        conn.link.send_replace(None);
        let mut st = lock(&conn.state);
        for l in st.retiring.drain(..) {
            l.close();
        }
    }

    async fn sleep(&self, conn: &Conn, d: Duration) {
        tokio::select! {
            _ = conn.token.cancelled() => {}
            _ = tokio::time::sleep(d) => {}
            _ = self.nudge.notified() => {}
        }
    }

    fn wait_after_failure(&self, conn: &Conn) -> Duration {
        let mut st = lock(&conn.state);
        let wait = backoff(
            self.cfg.backoff_base,
            self.cfg.backoff_max,
            st.refusals.max(1),
        );
        st.retry_at = Some(Instant::now() + wait);
        wait
    }

    fn params(&self, row: &RemoteInstance) -> std::result::Result<LinkParams, LinkError> {
        let addr = row
            .address
            .as_deref()
            .and_then(parse_addr)
            .ok_or_else(|| LinkError::Unreachable("the pod has no address yet".into()))?;
        let identity = self
            .creds
            .issue()
            .map_err(|e| LinkError::Protocol(e.to_string()))?;
        let mut p = LinkParams::new(addr, identity, row.id.as_str(), row.owner_epoch as u64);
        match &row.cert_fingerprint {
            Some(fp) => p.pin = Some(fp.clone()),
            None => p.nonce = Some(row.nonce.clone()),
        }
        Ok(p)
    }

    /// One attempt to connect, with what follows an accepted connection.
    async fn attempt(
        self: &Arc<Self>,
        row: &RemoteInstance,
        conn: &Conn,
    ) -> std::result::Result<Arc<AgentLink>, Stop> {
        {
            let mut st = lock(&conn.state);
            st.attempts += 1;
            st.retry_at = None;
        }
        let params = match self.params(row) {
            Ok(p) => p,
            Err(e) => {
                lock(&conn.state).last_error = Some(e.to_string());
                return Err(Stop::Retry);
            }
        };
        match AgentLink::connect(params).await {
            Ok(link) => {
                let link = Arc::new(link);
                // An agent that was never handed the environment, found by
                // a Hub that is not starting it: the Hub that was is gone
                // and the environment with it, so the pod can never run
                // its workload (C65 (5): `report.env_handed`).
                let interrupted = link.report().get("env_handed").and_then(Value::as_bool)
                    == Some(false)
                    && !lock(&self.starting).contains(row.id.as_str());
                let accepted = if interrupted {
                    Err(AcceptFailure::Reason(format!(
                        "{}: the Hub that began the start did not live to hand over the environment",
                        reason::START_INTERRUPTED
                    )))
                } else if let Some(why) = self.compare_again(row, &link).await {
                    Err(AcceptFailure::Reason(why))
                } else {
                    self.accept(row, &link).await
                };
                match accepted {
                    Ok(()) => {
                        let mut st = lock(&conn.state);
                        st.generation += 1;
                        st.refusals = 0;
                        st.last_error = None;
                        Ok(link)
                    }
                    Err(AcceptFailure::Reason(why)) => {
                        link.close();
                        self.fail(row, &why).await;
                        Err(Stop::Fatal)
                    }
                    Err(AcceptFailure::Record(e)) => {
                        link.close();
                        lock(&conn.state).last_error = Some(e.to_string());
                        Err(Stop::Retry)
                    }
                }
            }
            Err(e) => match &e {
                LinkError::Identity(_) if row.cert_fingerprint.is_some() => {
                    // The pinned fingerprint is not the one shown: the pod
                    // is not the one the Hub began with (C65 (9)).
                    self.fail(row, &format!("{}: {e}", reason::POD_MUTATED))
                        .await;
                    Err(Stop::Fatal)
                }
                LinkError::Agent { code, .. } if agent_fault(code) == AgentFault::Superseded => {
                    let mut st = lock(&conn.state);
                    st.superseded = true;
                    st.last_error = Some(e.to_string());
                    Err(Stop::Fatal)
                }
                LinkError::Refused(_) | LinkError::Agent { .. } | LinkError::Identity(_) => {
                    // Counted and given its wait in one step: whoever
                    // sees the refusal sees when it is retried.
                    let mut st = lock(&conn.state);
                    st.refusals += 1;
                    st.last_error = Some(e.to_string());
                    st.retry_at = Some(
                        Instant::now()
                            + backoff(self.cfg.backoff_base, self.cfg.backoff_max, st.refusals),
                    );
                    Err(Stop::Retry)
                }
                _ => {
                    lock(&conn.state).last_error = Some(e.to_string());
                    // The pod may be gone.
                    if matches!(
                        self.cluster
                            .get(&super::cluster::pod_name(row.id.as_str()))
                            .await,
                        Ok(None)
                    ) {
                        let fresh = self.records.get(&row.id).await.ok().flatten();
                        if let Some(r) = fresh
                            && r.state != RemoteState::Closed
                            && r.asked_at.is_some()
                            && now_ms() - r.asked_at.unwrap_or(0)
                                > self.cfg.no_pod_grace.as_millis() as i64
                        {
                            self.close_row(&r, reason::POD_GONE, None, None).await;
                            return Err(Stop::Fatal);
                        }
                    }
                    Err(Stop::Retry)
                }
            },
        }
    }

    async fn connect_for(
        self: &Arc<Self>,
        row: &RemoteInstance,
        conn: &Conn,
    ) -> std::result::Result<Arc<AgentLink>, Stop> {
        self.attempt(row, conn).await
    }

    /// A new connection under a new certificate: new exchanges go to it,
    /// the old one closes when its last ends or it expires (C51).
    async fn renew(
        self: &Arc<Self>,
        row: &RemoteInstance,
        conn: &Arc<Conn>,
        old: &Arc<AgentLink>,
    ) -> std::result::Result<(), Stop> {
        let link = self.attempt(row, conn).await?;
        conn.link.send_replace(Some(link));
        lock(&conn.state).retiring.push(old.clone());
        let old = old.clone();
        let token = conn.token.clone();
        let conn = conn.clone();
        tokio::spawn(async move {
            loop {
                if old.is_closed() || old.open_streams() == 0 {
                    break;
                }
                let left = old
                    .not_after()
                    .duration_since(SystemTime::now())
                    .unwrap_or(Duration::ZERO);
                if left.is_zero() {
                    break;
                }
                tokio::select! {
                    _ = token.cancelled() => break,
                    _ = old.closed() => break,
                    _ = tokio::time::sleep(Duration::from_millis(50).min(left)) => {}
                }
            }
            old.close();
            lock(&conn.state).retiring.retain(|l| !Arc::ptr_eq(l, &old));
        });
        Ok(())
    }

    /// What follows an accepted connection: the fingerprint and the
    /// authority are recorded (C52: only now), the report is compared with
    /// the plan, and the authorities the agent lacks are pushed.
    async fn accept(
        self: &Arc<Self>,
        row: &RemoteInstance,
        link: &Arc<AgentLink>,
    ) -> std::result::Result<(), AcceptFailure> {
        if let Some(why) = self.check_report(link.report()) {
            return Err(AcceptFailure::Reason(why));
        }
        let mut fresh = row.clone();
        // The row as stored: other fields may have moved.
        if let Some(stored) = self
            .records
            .get(&row.id)
            .await
            .map_err(AcceptFailure::Record)?
        {
            fresh = stored;
        }
        if fresh.state == RemoteState::Closed {
            return Err(AcceptFailure::Reason(String::new()));
        }
        fresh
            .cert_fingerprint
            .get_or_insert_with(|| link.fingerprint().to_owned());
        fresh.authority = Some(link.authority().to_owned());
        fresh.address = Some(link.addr().to_string());
        if fresh.state == RemoteState::Creating {
            fresh.state = RemoteState::Starting;
        }
        if !self
            .records
            .update(&fresh)
            .await
            .map_err(AcceptFailure::Record)?
        {
            return Err(AcceptFailure::Record(unavailable(
                "the row is no longer ours",
            )));
        }
        self.crash_check(CrashPoint::AfterConnect)
            .map_err(AcceptFailure::Record)?;
        let _ = self.sync_trust(link, &fresh).await;
        self.watch_events(&fresh, link);
        Ok(())
    }

    /// C28 at a later connection: the pod as the cluster has it now, and
    /// what the agent reports now, against the plan. Without a plan (an
    /// instance found again whose kind has not given one) and without an
    /// answer of the cluster nothing is concluded.
    async fn compare_again(&self, row: &RemoteInstance, link: &AgentLink) -> Option<String> {
        let plan = lock(&self.plans).get(row.id.as_str()).cloned()?;
        if let Some(why) = self.compare_report(link.report(), &plan) {
            return Some(why);
        }
        match self.cluster.get(&plan.name).await {
            Ok(Some(pod)) => {
                let differs = self.cluster.differences(&plan, &pod);
                (!differs.is_empty()).then(|| {
                    format!(
                        "{}: the pod differs from the plan: {}",
                        reason::POD_MUTATED,
                        differs.join("; ")
                    )
                })
            }
            _ => None,
        }
    }

    fn check_report(&self, report: &Msg) -> Option<String> {
        if self.cfg.check_listeners
            && report
                .get("listeners")
                .and_then(Value::as_array)
                .is_some_and(|l| !l.is_empty())
        {
            let first = report["listeners"][0].to_string();
            return Some(format!("{}: {first}", reason::LISTENER_EXPOSED));
        }
        None
    }

    /// Compares what the agent reports with what the plan expects (C28,
    /// C55), before anything secret is sent.
    fn compare_report(&self, report: &Msg, plan: &PodPlan) -> Option<String> {
        use super::cluster::Expected;
        let e: &Expected = &plan.expected;
        let num = |k: &str| report.get(k).and_then(Value::as_u64);
        let text = |k: &str| report.get(k).and_then(Value::as_str);
        let flag = |k: &str| report.get(k).and_then(Value::as_bool);
        let wrong = |what: &str| Some(format!("{}: the agent reports {what}", reason::POD_MUTATED));
        if let Some(u) = e.uid
            && num("uid") != Some(u64::from(u))
        {
            return wrong("another user id");
        }
        if let Some(g) = e.gid
            && num("gid") != Some(u64::from(g))
        {
            return wrong("another group id");
        }
        if let Some(a) = &e.architecture
            && text("architecture") != Some(a.as_str())
        {
            return Some(format!(
                "{}: the agent runs on another architecture",
                reason::IMAGE_WRONG_PLATFORM
            ));
        }
        if let Some(r) = e.readonly_root
            && flag("readonly_root") != Some(r)
        {
            return wrong("another root file system mode");
        }
        if let Some(n) = e.no_new_privs
            && flag("no_new_privs") != Some(n)
        {
            return wrong("another no-new-privileges setting");
        }
        if let Some(c) = &e.cap_eff
            && text("cap_eff") != Some(c.as_str())
        {
            return wrong("other capabilities");
        }
        if let Some(a) = &e.apparmor
            && text("apparmor") != Some(a.as_str())
        {
            return wrong("another AppArmor label");
        }
        if let Some(want) = &e.mounts {
            let got = report.get("mounts").and_then(Value::as_array);
            for m in want {
                let found = got.and_then(|g| {
                    g.iter()
                        .find(|x| x.get("path").and_then(Value::as_str) == Some(m.path.as_str()))
                });
                let ok = found.is_some_and(|x| {
                    x.get("owner_uid").and_then(Value::as_u64) == Some(u64::from(m.owner_uid))
                        && x.get("owner_gid").and_then(Value::as_u64)
                            == Some(u64::from(m.owner_gid))
                        && x.get("mode").and_then(Value::as_str)
                            == Some(format!("{:04o}", m.mode).as_str())
                });
                if !ok {
                    return Some(format!(
                        "{}: the directory {} is not as the Hub made it",
                        reason::VOLUME_MISMATCH,
                        m.path
                    ));
                }
            }
        }
        None
    }

    /// What the agent says by itself on a connection (§4 "Messages"):
    /// `ended` is a hint to look at the pod now (C31), `listener` ends the
    /// instance (C62), `signal_refused` is kept for the operator (C49).
    fn watch_events(self: &Arc<Self>, row: &RemoteInstance, link: &Arc<AgentLink>) {
        let mut rx = link.events();
        let sh = self.clone();
        let id = row.id.clone();
        let link = link.clone();
        tokio::spawn(async move {
            loop {
                let m = tokio::select! {
                    _ = link.closed() => break,
                    m = rx.recv() => match m {
                        Ok(m) => m,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(_) => break,
                    },
                };
                match m.get("type").and_then(Value::as_str) {
                    Some("listener") if sh.cfg.check_listeners => {
                        if let Ok(Some(row)) = sh.records.get(&id).await
                            && row.state != RemoteState::Closed
                        {
                            let why = format!("{}: {}", reason::LISTENER_EXPOSED, Value::Object(m));
                            sh.fail(&row, &why).await;
                            break;
                        }
                    }
                    Some("ended") => sh.note_end(&id).await,
                    Some("signal_refused") => {
                        let text = Value::Object(m).to_string();
                        tracing::warn!(
                            instance = %id,
                            refused = %text,
                            "the launcher could not send a signal to its workload"
                        );
                        if let Some(c) = sh.conn(&id) {
                            lock(&c.state).signal_refused = Some(text);
                        }
                    }
                    _ => {}
                }
            }
        });
    }

    /// The agent's `ended` is a claim (C31): the pod's status is read, and
    /// what the cluster says of the application's end is stored in the row
    /// before anything deletes the pod.
    async fn note_end(&self, id: &InstanceId) {
        let name = super::cluster::pod_name(id.as_str());
        for _ in 0..50 {
            let Ok(Some(pod)) = self.cluster.get(&name).await else {
                return;
            };
            if let Some(t) = pod.terminated {
                if let Ok(Some(mut row)) = self.records.get(id).await
                    && row.state != RemoteState::Closed
                    && row.member_id == self.cfg.member_id
                    && row.exit_code.is_none()
                {
                    row.exit_code = Some(t.code);
                    row.exit_reason = Some(t.reason);
                    let _ = self.records.update(&row).await;
                }
                return;
            }
            // The cluster sees the container's end a moment after the
            // agent says it.
            tokio::time::sleep(self.cfg.poll).await;
        }
    }

    /// Brings the agent's trusted authorities to the Hub's set (C27): adds
    /// the ones it lacks, drops the ones the set no longer has.
    async fn sync_trust(
        &self,
        link: &Arc<AgentLink>,
        row: &RemoteInstance,
    ) -> std::result::Result<(), LinkError> {
        let set = self.creds.authorities().get();
        let mut row = match self.records.get(&row.id).await {
            Ok(Some(r)) if r.state != RemoteState::Closed => r,
            _ => return Ok(()),
        };
        let mut changed = false;
        let t = self.cfg.request_timeout;
        for key in set.entries() {
            if row.trusted.iter().any(|f| f == key.fingerprint()) {
                continue;
            }
            let a = link
                .request(json!({"type": "trust_add", "certificate": key.pem()}), t)
                .await?;
            if error_code(&a).is_none() {
                row.trusted.push(key.fingerprint().to_owned());
                changed = true;
            } else {
                return Err(LinkError::Protocol(error_message(&a).to_owned()));
            }
        }
        // Authorities that are in the row and not in the set. A connection
        // under the one to drop cannot drop it: it is renewed first.
        let drop_these: Vec<String> = row
            .trusted
            .iter()
            .filter(|f| !set.fingerprints().contains(f))
            .cloned()
            .collect();
        for fp in drop_these {
            if link.authority() == fp {
                continue;
            }
            let a = link
                .request(json!({"type": "trust_drop", "fingerprint": fp}), t)
                .await?;
            if error_code(&a).is_none() {
                row.trusted.retain(|f| *f != fp);
                changed = true;
            }
        }
        if changed {
            let _ = self.records.update(&row).await;
        }
        Ok(())
    }

    async fn sync_all(self: &Arc<Self>) -> Result<Vec<InstanceId>> {
        let rows = self.mine(true).await?;
        let mut unanswered = Vec::new();
        for row in rows {
            match self.link_for(&row).await {
                Ok(link) => {
                    if self.sync_trust(&link, &row).await.is_err() {
                        unanswered.push(row.id.clone());
                    }
                }
                Err(_) => unanswered.push(row.id.clone()),
            }
        }
        Ok(unanswered)
    }

    /// The open rows of this backend that this Hub holds.
    async fn mine(&self, open_only: bool) -> Result<Vec<RemoteInstance>> {
        Ok(self
            .records
            .list(Some(&self.cfg.backend), open_only)
            .await?
            .into_iter()
            .filter(|r| r.member_id == self.cfg.member_id)
            .collect())
    }

    // ----- ending ---------------------------------------------------------

    /// Closes a row with its reason. The exit is stored when known.
    async fn close_row(
        &self,
        row: &RemoteInstance,
        why: &str,
        code: Option<i64>,
        exit_reason: Option<String>,
    ) {
        for _ in 0..3 {
            let Ok(Some(mut r)) = self.records.get(&row.id).await else {
                break;
            };
            if r.state == RemoteState::Closed {
                break;
            }
            r.state = RemoteState::Closed;
            r.reason = Some(why.to_owned());
            r.ended_at = Some(now_ms());
            if code.is_some() {
                r.exit_code = code;
            }
            if exit_reason.is_some() {
                r.exit_reason.clone_from(&exit_reason);
            }
            if matches!(self.records.update(&r).await, Ok(true)) {
                break;
            }
        }
        self.drop_conn(&row.id);
    }

    /// Ends an instance because of a reason: the pod is deleted, with its
    /// UID as the condition, and the row is closed.
    async fn fail(&self, row: &RemoteInstance, why: &str) {
        let _ = self.end_pod(row, why, None).await;
    }

    async fn end_pod(
        &self,
        row: &RemoteInstance,
        why: &str,
        exit: Option<(Option<i64>, Option<String>)>,
    ) -> Result<()> {
        let name = super::cluster::pod_name(row.id.as_str());
        let pod = match self.cluster.get(&name).await {
            Ok(p) => p,
            Err(e) => return Err(unavailable(e.to_string())),
        };
        let mut code = None;
        let mut exit_reason = None;
        if let Some(p) = &pod {
            if let Some(t) = &p.terminated {
                code = Some(t.code);
                exit_reason = Some(t.reason.clone());
            }
            let uid = row.pod_uid.clone().or_else(|| Some(p.uid.clone()));
            match self.cluster.delete(&name, uid.as_deref()).await {
                Ok(()) | Err(ClusterError::Changed) => {}
                Err(e) => return Err(unavailable(e.to_string())),
            }
        }
        if let Some((c, r)) = exit {
            code = code.or(c);
            exit_reason = exit_reason.or(r);
        }
        self.crash_check(CrashPoint::AfterDelete)?;
        self.close_row(row, why, code, exit_reason).await;
        Ok(())
    }
}

enum Stop {
    /// Try again after the back-off.
    Retry,
    /// Nothing more is done for this instance.
    Fatal,
}

enum AcceptFailure {
    /// The instance is to be ended for this reason.
    Reason(String),
    /// The record could not be written; the connection is not used.
    Record(Error),
}

/// Marks an instance as being started by this process, for as long as the
/// start runs.
struct Starting {
    sh: Arc<Shared>,
    id: String,
}

impl Starting {
    fn new(sh: &Arc<Shared>, id: &InstanceId) -> Starting {
        lock(&sh.starting).insert(id.to_string());
        Starting {
            sh: sh.clone(),
            id: id.to_string(),
        }
    }
}

impl Drop for Starting {
    fn drop(&mut self) {
        lock(&self.sh.starting).remove(&self.id);
    }
}

/// The reason of §6 for an `exec_failed` of the launcher, by its errno
/// (C58, C65): an exec format error is the wrong platform's image, and
/// `ESTART` and `ESTARTTIMEOUT` are the launcher's own start faults, not
/// the image's. Any other errno is the command's: the instance exited at
/// its start, as on every kind.
pub fn exec_failure(errno: &str) -> Option<&'static str> {
    match errno {
        "ENOEXEC" => Some(reason::IMAGE_WRONG_PLATFORM),
        "ESTART" | "ESTARTTIMEOUT" => Some(reason::RUNTIME_UNAVAILABLE),
        _ => None,
    }
}

fn random_hex() -> String {
    let mut b = [0u8; 16];
    let _ = rustix::rand::getrandom(&mut b, rustix::rand::GetRandomFlags::empty());
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn exit_status(t: &super::cluster::Terminated, stopping: bool) -> Status {
    let code = i32::try_from(t.code).ok();
    let reason = if t.reason.eq_ignore_ascii_case("OOMKilled") {
        ExitReason::OomKilled
    } else if t.code > 128 && t.code < 160 {
        ExitReason::Signalled((t.code - 128) as i32)
    } else if stopping {
        ExitReason::Stopped
    } else {
        ExitReason::Exited
    };
    Status::Exited { code, reason }
}

impl Remote {
    /// Step 1 to 3 of §6 for a new instance, up to the workload's first
    /// word. On any failure the pod is deleted and the row closed with the
    /// reason, and the call returns it.
    pub async fn start(&self, spec: &InstanceSpec, mut plan: PodPlan) -> Result<()> {
        let sh = &self.sh;
        if spec.command.is_empty() {
            return Err(Error::new(
                ErrorCode::InstanceExitedAtStart,
                "the command is empty",
            ));
        }
        let mut entries = Vec::with_capacity(spec.env.len());
        let mut total = 0usize;
        for (k, v) in &spec.env {
            total += v.len();
            entries.push(json!({
                "name": k,
                "value": base64::engine::general_purpose::STANDARD.encode(v.as_bytes()),
            }));
        }
        if total as u64 > openseat_shim::envfile::MAX_SIZE {
            return Err(Error::new(
                ErrorCode::InstanceExitedAtStart,
                "the environment is larger than the limit of 1 MiB",
            ));
        }
        let epoch = sh.epoch().await?;
        let id = spec.instance_id.clone();
        let name = super::cluster::pod_name(id.as_str());
        let nonce = random_hex();
        plan.name.clone_from(&name);
        plan.instance_id = id.to_string();
        plan.labels = sh.labels(&id);
        plan.nonce.clone_from(&nonce);
        plan.installation.clone_from(&sh.cfg.installation);
        plan.authorities = sh.creds.authorities().get().pems();

        let mut row = RemoteInstance {
            id: id.clone(),
            backend: sh.cfg.backend.clone(),
            member_id: sh.cfg.member_id.clone(),
            owner_name: sh.cfg.owner_name.clone(),
            owner_epoch: epoch,
            kind: RemoteKind::Instance,
            space_id: spec.space_id,
            version_id: spec.version_id,
            spec_hash: spec.metadata.spec_hash.clone(),
            run_id: None,
            bound_user_id: spec.metadata.user_id,
            uid: i64::from(plan.uid),
            nonce,
            state: RemoteState::Creating,
            started_at: spec.metadata.started_at,
            asked_at: None,
            pod_uid: None,
            address: None,
            cert_fingerprint: None,
            image_id: None,
            trusted: sh.creds.authorities().get().fingerprints(),
            authority: None,
            exit_code: None,
            exit_reason: None,
            ended_at: None,
            finish: None,
            reason: None,
        };
        // The agent starts with the authorities of the plan, so it trusts
        // them already.
        row.trusted = plan
            .authorities
            .iter()
            .filter_map(|p| sh.creds.authorities().get().fingerprint_of_pem(p))
            .collect();
        if !sh.records.insert(&row).await? {
            return Err(Error::new(
                ErrorCode::InstanceExitedAtStart,
                format!("instance {id} exists: an id is used once"),
            ));
        }
        let _starting = Starting::new(sh, &id);
        sh.crash_check(CrashPoint::AfterInsert)?;
        row.asked_at = Some(now_ms());
        if !sh.records.update(&row).await? {
            return Err(unavailable("the row is no longer ours"));
        }
        sh.crash_check(CrashPoint::AfterAsked)?;

        // Step 2: the pod; an answer that is lost is looked for by name.
        let created = match sh.cluster.create(&plan).await {
            Ok(p) => Ok(p),
            Err(ClusterError::Refused(m)) => {
                return Err(sh.abort(&row, reason::FORBIDDEN, &m).await);
            }
            Err(ClusterError::Quota(m)) => {
                return Err(sh.abort(&row, reason::NO_CAPACITY, &m).await);
            }
            Err(e @ (ClusterError::Exists | ClusterError::Unavailable(_))) => {
                match sh.cluster.get(&name).await {
                    Ok(Some(p))
                        if p.labels.get(LABEL_INSTANCE).map(String::as_str)
                            == Some(id.as_str()) =>
                    {
                        Ok(p)
                    }
                    Ok(Some(_)) => {
                        return Err(sh
                            .abort(&row, reason::POD_MUTATED, "a pod of that name is not ours")
                            .await);
                    }
                    _ => Err(e),
                }
            }
            Err(e) => Err(e),
        };
        let pod = match created {
            Ok(p) => p,
            // Nothing is known: the row stays `creating`, and finding pods
            // again decides.
            Err(e) => return Err(unavailable(e.to_string())),
        };
        sh.crash_check(CrashPoint::AfterCreate)?;
        // C28: the pod as admitted against the plan, before anything secret.
        let differs = sh.cluster.differences(&plan, &pod);
        if !differs.is_empty() {
            let why = format!(
                "the admitted pod differs from the plan: {}",
                differs.join("; ")
            );
            return Err(sh.abort(&row, reason::POD_MUTATED, &why).await);
        }
        row.pod_uid = Some(pod.uid.clone());
        row.address = pod.address.map(|a| a.to_string());
        if !sh.records.update(&row).await? {
            return Err(unavailable("the row is no longer ours"));
        }
        sh.crash_check(CrashPoint::AfterPodRecorded)?;

        // Step 3: wait for an address and a running agent.
        let deadline = tokio::time::Instant::now() + sh.cfg.startup_timeout;
        let mut last = pod;
        loop {
            if last.address.is_some() && last.agent_running {
                break;
            }
            if let Some(f) = &last.failure {
                let why = match f {
                    PodFailure::Evicted(_) => reason::POD_EVICTED,
                    _ => reason::RUNTIME_UNAVAILABLE,
                };
                return Err(sh.abort(&row, why, f.detail()).await);
            }
            if let Some(t) = &last.terminated {
                let why = format!("the pod ended with {} before it answered", t.code);
                return Err(sh.abort(&row, reason::RUNTIME_UNAVAILABLE, &why).await);
            }
            if tokio::time::Instant::now() >= deadline {
                let (why, detail) = match &last.waiting {
                    Some(Waiting::Unschedulable(m)) => (reason::NO_CAPACITY, m.clone()),
                    Some(Waiting::ImagePull(m)) => (reason::IMAGE_MISSING, m.clone()),
                    Some(Waiting::Runtime(m)) => (reason::RUNTIME_UNAVAILABLE, m.clone()),
                    Some(Waiting::Volume(m)) => (reason::VOLUME_MISMATCH, m.clone()),
                    None => (
                        reason::RUNTIME_UNAVAILABLE,
                        "the pod did not start in time".to_owned(),
                    ),
                };
                return Err(sh.abort(&row, why, &detail).await);
            }
            tokio::time::sleep(sh.cfg.poll).await;
            match sh.cluster.get(&name).await {
                Ok(Some(p)) => last = p,
                Ok(None) => {
                    return Err(sh
                        .abort(&row, reason::POD_GONE, "the pod disappeared")
                        .await);
                }
                Err(_) => {}
            }
        }
        if let Some(a) = last.address {
            row.address = Some(a.to_string());
            let _ = sh.records.update(&row).await;
        }

        // The first connection: the one-time value in the certificate.
        let link = loop {
            let mut p = sh.params(&row).map_err(|e| unavailable(e.to_string()))?;
            p.hello_timeout = p.hello_timeout.min(sh.cfg.startup_timeout);
            match AgentLink::connect(p).await {
                Ok(l) => break Arc::new(l),
                Err(LinkError::Identity(m)) => {
                    return Err(sh
                        .abort(&row, reason::POD_MUTATED, &format!("the agent: {m}"))
                        .await);
                }
                Err(LinkError::Agent { code, message }) => {
                    let detail = format!("the agent answered {code}: {message}");
                    return Err(match agent_fault(&code) {
                        // Not ours to delete: a higher epoch holds it.
                        AgentFault::Superseded => Error::new(ErrorCode::InstanceLost, detail),
                        AgentFault::Ends(why) => sh.abort(&row, why, &detail).await,
                        AgentFault::Refusal => {
                            sh.abort(&row, reason::RUNTIME_UNAVAILABLE, &detail).await
                        }
                    });
                }
                Err(e) => {
                    if tokio::time::Instant::now() >= deadline {
                        return Err(sh
                            .abort(&row, reason::RUNTIME_UNAVAILABLE, &e.to_string())
                            .await);
                    }
                    tokio::time::sleep(sh.cfg.poll * 3).await;
                }
            }
        };
        match sh.accept(&row, &link).await {
            Ok(()) => {}
            Err(AcceptFailure::Reason(why)) => {
                link.close();
                return Err(sh.abort(&row, &why, "the first contact").await);
            }
            Err(AcceptFailure::Record(e)) => {
                link.close();
                return Err(e);
            }
        }
        if let Some(why) = sh.compare_report(link.report(), &plan) {
            link.close();
            return Err(sh.abort(&row, &why, "the agent's report").await);
        }
        lock(&sh.plans).insert(id.to_string(), Arc::new(plan.clone()));
        let mut events = link.events();
        let fresh = sh.records.get(&id).await?.unwrap_or(row);
        sh.spawn_conn(&fresh, Some(link.clone()));
        if let Some(c) = sh.conn(&id) {
            lock(&c.state).generation = 1;
        }

        let answer = link
            .request(
                json!({"type": "env", "entries": entries}),
                Duration::from_secs(30),
            )
            .await;
        match answer {
            Ok(m) if error_code(&m).is_none() => {}
            Ok(m) => {
                let code = error_code(&m).unwrap_or("");
                let detail = format!("the agent answered {code}: {}", error_message(&m));
                return Err(match agent_fault(code) {
                    AgentFault::Superseded => Error::new(ErrorCode::InstanceLost, detail),
                    AgentFault::Ends(why) => sh.abort(&fresh, why, &detail).await,
                    AgentFault::Refusal => {
                        sh.abort(&fresh, reason::RUNTIME_UNAVAILABLE, &detail).await
                    }
                });
            }
            Err(e) => {
                return Err(sh
                    .abort(&fresh, reason::RUNTIME_UNAVAILABLE, &e.to_string())
                    .await);
            }
        }
        sh.crash_check(CrashPoint::AfterEnv)?;

        // The workload's first word: `started`, or why it did not.
        let until = tokio::time::Instant::now() + sh.cfg.started_wait;
        loop {
            match tokio::time::timeout_at(until, events.recv()).await {
                Ok(Ok(m)) => match m.get("type").and_then(Value::as_str) {
                    Some("started") | Some("ended") => break,
                    Some("exec_failed") => {
                        let errno = m.get("errno").and_then(Value::as_str).unwrap_or("");
                        let detail = format!("exec failed: {}", Value::Object(m.clone()));
                        return Err(match exec_failure(errno) {
                            Some(why) => sh.abort(&fresh, why, &detail).await,
                            None => {
                                sh.end_pod(&fresh, reason::STOPPED, None).await.ok();
                                Error::new(ErrorCode::InstanceExitedAtStart, detail)
                            }
                        });
                    }
                    _ => {}
                },
                Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {}
                _ => break,
            }
        }
        Ok(())
    }

    /// Step 5: stop, with the agent's help and the pod's deletion at the
    /// end. An instance that is not held, or is closed, is stopped already.
    pub async fn stop(&self, id: &InstanceId, grace: Duration) -> Result<()> {
        let sh = &self.sh;
        let row = match sh.held(id).await {
            Ok(r) => r,
            Err(e) if e.code == ErrorCode::InstanceLost => return Ok(()),
            Err(e) => return Err(e),
        };
        sh.stop_row(row, Some(grace)).await
    }

    pub async fn status(&self, id: &InstanceId) -> Result<Status> {
        let row = self.sh.held(id).await?;
        self.sh.status_of(&row, None).await
    }

    pub async fn list(&self) -> Result<Vec<ListedInstance>> {
        let sh = &self.sh;
        let rows = sh.records.list(Some(&sh.cfg.backend), true).await?;
        let pods = match sh.cluster.list(&sh.cfg.installation, &sh.cfg.backend).await {
            Ok(l) if l.complete => Some(
                l.pods
                    .into_iter()
                    .map(|p| (p.name.clone(), p))
                    .collect::<HashMap<_, _>>(),
            ),
            _ => None,
        };
        let mut out = Vec::new();
        for row in rows {
            let Ok(row) = sh.held(&row.id).await else {
                continue;
            };
            let status = sh.status_of(&row, pods.as_ref()).await?;
            out.push(ListedInstance {
                instance: crate::backend::InstanceRef::new(row.id.clone()),
                metadata: Some(InstanceMetadata {
                    instance_id: row.id.clone(),
                    space_id: row.space_id,
                    version_id: row.version_id,
                    spec_hash: row.spec_hash.clone(),
                    started_at: row.started_at,
                    user_id: row.bound_user_id,
                }),
                status,
            });
        }
        Ok(out)
    }

    pub async fn probe(&self, id: &InstanceId, check: &Check) -> ProbeResult {
        let sh = &self.sh;
        let row = match sh.held(id).await {
            Ok(r) => r,
            Err(e) => return ProbeResult::Failed(e.to_string()),
        };
        let link = match sh.link_for(&row).await {
            Ok(l) => l,
            Err(e) => return ProbeResult::Failed(e.to_string()),
        };
        let stream = match link.open_relay().await {
            Ok(s) => s,
            Err(e) => return ProbeResult::Failed(e.to_string()),
        };
        let result = crate::probe::probe_connection(stream, check).await;
        if result.passed()
            && let Ok(Some(mut r)) = sh.records.get(id).await
            && r.state == RemoteState::Starting
        {
            r.state = RemoteState::Ready;
            let _ = sh.records.update(&r).await;
        }
        result
    }

    pub async fn connect(&self, id: &InstanceId) -> Result<BoxStream> {
        let sh = &self.sh;
        let row = sh.held(id).await?;
        let link = sh.link_for(&row).await?;
        link.open_relay()
            .await
            .map_err(|e| unavailable(format!("a stream to the agent: {e}")))
    }

    pub async fn logs(&self, id: &InstanceId, from: u64, follow: bool) -> Result<LogStream> {
        let sh = &self.sh;
        match sh.records.get(id).await? {
            Some(r) if r.backend == sh.cfg.backend => {
                Ok(crate::logs::read((sh.log_file)(id), from, follow))
            }
            _ => Err(lost(id)),
        }
    }

    /// Finding pods again (§6, C33, C35). Called at start and every
    /// minute; also by tests, which shorten the waits.
    pub async fn settle(&self) -> Result<()> {
        self.sh.settle().await
    }
}

impl Shared {
    async fn abort(&self, row: &RemoteInstance, why: &str, detail: &str) -> Error {
        let _ = self.end_pod(row, why, None).await;
        reason_error(why, detail)
    }

    async fn status_of(
        &self,
        row: &RemoteInstance,
        pods: Option<&HashMap<String, Pod>>,
    ) -> Result<Status> {
        let name = super::cluster::pod_name(row.id.as_str());
        let pod = match pods {
            Some(map) => map.get(&name).cloned(),
            None => self
                .cluster
                .get(&name)
                .await
                .map_err(|e| unavailable(e.to_string()))?,
        };
        let stopping = row.state == RemoteState::Stopping;
        Ok(match pod {
            None => Status::Exited {
                code: None,
                reason: ExitReason::Lost,
            },
            Some(p) => match &p.terminated {
                Some(t) => exit_status(t, stopping),
                None if row.state == RemoteState::Ready => Status::Running,
                None => Status::Starting,
            },
        })
    }

    async fn stop_row(
        self: &Arc<Self>,
        mut row: RemoteInstance,
        grace: Option<Duration>,
    ) -> Result<()> {
        if row.state != RemoteState::Stopping {
            row.state = RemoteState::Stopping;
            if !self.records.update(&row).await? {
                return Err(unavailable("the row is no longer ours"));
            }
        }
        self.crash_check(CrashPoint::AfterStopping)?;
        let name = super::cluster::pod_name(row.id.as_str());
        let mut acked = false;
        if let Some(grace) = grace {
            let link = self.current_link(&row).await;
            if let Some(link) = link {
                let wait = grace + self.cfg.stop_extra;
                let msg = json!({"type": "stop", "grace_ms": grace.as_millis() as u64});
                if let Ok(m) = link.request(msg, wait).await
                    && m.get("type").and_then(Value::as_str) == Some("stop_result")
                {
                    acked = true;
                }
            }
        }
        self.crash_check(CrashPoint::AfterAgentStop)?;
        // The exit from the cluster's status (C31); the launcher's end is
        // seen a moment after its answer.
        let mut terminated = None;
        let until = Instant::now()
            + if acked {
                Duration::from_secs(5)
            } else {
                Duration::ZERO
            };
        loop {
            match self.cluster.get(&name).await {
                Ok(Some(p)) => {
                    if let Some(t) = p.terminated {
                        terminated = Some(t);
                        break;
                    }
                }
                Ok(None) => break,
                Err(e) => return Err(unavailable(e.to_string())),
            }
            if Instant::now() >= until {
                break;
            }
            tokio::time::sleep(self.cfg.poll).await;
        }
        if let Some(t) = &terminated {
            row.exit_code = Some(t.code);
            row.exit_reason = Some(t.reason.clone());
            let _ = self.records.update(&row).await;
        }
        self.crash_check(CrashPoint::AfterExitStored)?;
        self.end_pod(&row, reason::STOPPED, None).await
    }

    /// The instance's open connection, if one is made within a short wait.
    async fn current_link(self: &Arc<Self>, row: &RemoteInstance) -> Option<Arc<AgentLink>> {
        self.ensure_conn(row);
        let conn = self.conn(&row.id)?;
        let mut rx = conn.link.subscribe();
        let wait = (self.cfg.connect_wait).min(Duration::from_secs(3));
        let _ = tokio::time::timeout(wait, async {
            loop {
                if rx.borrow().as_ref().is_some_and(|l| !l.is_closed()) {
                    return;
                }
                if rx.changed().await.is_err() {
                    return;
                }
            }
        })
        .await;
        let current = conn.link.borrow().clone();
        current.filter(|l| !l.is_closed())
    }

    async fn settle(self: &Arc<Self>) -> Result<()> {
        let list = match self
            .cluster
            .list(&self.cfg.installation, &self.cfg.backend)
            .await
        {
            Ok(l) if l.complete => l,
            // Unknown: nothing is closed, replaced or deleted.
            _ => return Ok(()),
        };
        let pods: HashMap<String, Pod> =
            list.pods.into_iter().map(|p| (p.name.clone(), p)).collect();
        let all = self.records.list(Some(&self.cfg.backend), false).await?;
        let epoch = self.epoch().await?;
        for row in all.iter().filter(|r| r.state != RemoteState::Closed) {
            let Ok(row) = self.held(&row.id).await else {
                continue;
            };
            debug_assert!(row.owner_epoch == epoch);
            let name = super::cluster::pod_name(row.id.as_str());
            match pods.get(&name) {
                Some(pod) => {
                    if row.pod_uid.as_deref().is_some_and(|u| u != pod.uid) {
                        let _ = self.cluster.delete(&name, Some(&pod.uid)).await;
                        self.close_row(&row, reason::POD_GONE, None, None).await;
                        continue;
                    }
                    let mut r = row.clone();
                    if r.pod_uid.is_none() || (r.address.is_none() && pod.address.is_some()) {
                        r.pod_uid.get_or_insert_with(|| pod.uid.clone());
                        if r.address.is_none() {
                            r.address = pod.address.map(|a| a.to_string());
                        }
                        let _ = self.records.update(&r).await;
                    }
                    if r.state == RemoteState::Stopping {
                        let _ = self.stop_row(r, None).await;
                    }
                }
                None => {
                    // By `get` too, not only by the list (§6).
                    match self.cluster.get(&name).await {
                        Ok(None) => {}
                        _ => continue,
                    }
                    let since = row.asked_at.unwrap_or(row.started_at);
                    let old = now_ms() - since > self.cfg.no_pod_grace.as_millis() as i64;
                    let stopping = row.state == RemoteState::Stopping;
                    if old || stopping {
                        let why = if stopping {
                            reason::STOPPED
                        } else {
                            reason::POD_GONE
                        };
                        self.close_row(&row, why, None, None).await;
                    }
                }
            }
        }
        // Pods with no row, by two complete lists apart.
        let mut seen: HashMap<String, (String, Instant)> = HashMap::new();
        let known: std::collections::HashSet<String> = all
            .iter()
            .filter(|r| r.state != RemoteState::Closed)
            .map(|r| super::cluster::pod_name(r.id.as_str()))
            .collect();
        for pod in pods.values() {
            if known.contains(&pod.name) {
                continue;
            }
            // A row of another state of ours is not an orphan's.
            let old = now_ms() - pod.created_ms > self.cfg.orphan_age.as_millis() as i64;
            if !old {
                continue;
            }
            let first = lock(&self.orphans)
                .get(&pod.name)
                .filter(|(uid, _)| *uid == pod.uid)
                .map(|(_, t)| *t);
            match first {
                Some(t) if t.elapsed() >= self.cfg.orphan_gap => {
                    let _ = self.cluster.delete(&pod.name, Some(&pod.uid)).await;
                }
                Some(t) => {
                    seen.insert(pod.name.clone(), (pod.uid.clone(), t));
                }
                None => {
                    seen.insert(pod.name.clone(), (pod.uid.clone(), Instant::now()));
                }
            }
        }
        *lock(&self.orphans) = seen;
        let _ = self
            .records
            .delete_ended(now_ms() - self.cfg.keep_closed.as_millis() as i64)
            .await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_error_code_of_the_agent_has_its_consequence() {
        assert_eq!(agent_fault(proto::ERR_EPOCH_LOWER), AgentFault::Superseded);
        assert_eq!(
            agent_fault(proto::ERR_LAUNCHER_MISSING),
            AgentFault::Ends(reason::RUNTIME_UNAVAILABLE)
        );
        assert_eq!(
            agent_fault(proto::ERR_VERSION),
            AgentFault::Ends(reason::RUNTIME_UNAVAILABLE)
        );
        for code in [
            proto::ERR_WRONG_INSTANCE,
            proto::ERR_BAD_MESSAGE,
            proto::ERR_NOT_READY,
            proto::ERR_FINISH_FAILED,
            "agent.something_new",
        ] {
            assert_eq!(agent_fault(code), AgentFault::Refusal, "{code}");
        }
    }

    #[test]
    fn an_exec_format_error_is_the_wrong_platform_and_a_start_fault_is_the_runtimes() {
        assert_eq!(exec_failure("ENOEXEC"), Some(reason::IMAGE_WRONG_PLATFORM));
        assert_eq!(exec_failure("ESTART"), Some(reason::RUNTIME_UNAVAILABLE));
        assert_eq!(
            exec_failure("ESTARTTIMEOUT"),
            Some(reason::RUNTIME_UNAVAILABLE)
        );
        assert_eq!(exec_failure("ENOENT"), None);
        assert_eq!(exec_failure("EACCES"), None);
    }

    #[test]
    fn only_an_exposed_listener_counts_as_a_crash() {
        assert!(reason::counts_as_crash(reason::LISTENER_EXPOSED));
        for r in [
            reason::NO_CAPACITY,
            reason::IMAGE_MISSING,
            reason::FORBIDDEN,
            reason::POD_MUTATED,
            reason::IMAGE_WRONG_PLATFORM,
            reason::VOLUME_MISMATCH,
            reason::RUNTIME_UNAVAILABLE,
            reason::POD_EVICTED,
            reason::START_INTERRUPTED,
        ] {
            assert!(!reason::counts_as_crash(r), "{r}");
        }
    }
}
