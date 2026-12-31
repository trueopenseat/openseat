//! The host-pod kind: a test-only remote kind whose pods are processes of
//! the host (stage 6, piece 6.1-B).
//!
//! A "pod" is an `openseat-agent` and a launcher (`shim exec`) that are
//! processes of this host, on a loopback address; the cluster is
//! [`HostPodCluster`], which makes, finds and deletes them as a cluster
//! does, and which can fail as one does ([`Faults`]). [`HostPodBackend`]
//! is a `Backend` over the remote kind's machine
//! ([`crate::remote::machine::Remote`]), so that the neutral cases run on
//! the Hub's side of the agent exactly as they will on a real cluster.
//!
//! Test-only: the feature `host-pod` is on in tests only, and nothing here
//! isolates content from the host.

use crate::backend::{
    Backend, BoxFuture, BoxStream, Capabilities, Capacity, Check, EnvironmentRef, EnvironmentSpec,
    Environments, FileWork, FoundImage, HubSocketPlace, ImageUse, InstanceRef, LastEstablished,
    ListedInstance, ListenMode, Location, LogSink, ProbeResult, ReplaceCheck, RunRef, Status,
    Storage,
};
use crate::env::{BuildSettings, ResolveRequest, Resolved};
use crate::logs::LogStream;
use crate::process::ProcessBackend;
use crate::remote::authority::HubCredentials;
use crate::remote::cluster::{
    Cluster, ClusterError, LABEL_BACKEND, LABEL_INSTALLATION, Pod, PodList, PodPlan, PodShape,
    Terminated, Waiting,
};
use crate::remote::hub_socket::{HubSocketEntry, HubSocketRelays, relayed_units};
use crate::remote::machine::{Remote, RemoteConfig};
use crate::remote::records::{Holders, RemoteRecords};
use openseat_types::error::{Error, Result};
use openseat_types::helper_protocol::ProbeCheck;
use openseat_types::id::{BuildId, InstanceId, SpaceId};
use openseat_types::paths::Layout;
use openseat_types::plan::{EnvironmentPlan, PlanStep};
use openseat_types::spec::{InstanceSpec, RunFinished, RunSpec, RunStatus};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};

/// The kind's name in its declarations.
pub const KIND: &str = "host-pod";

/// What the fake cluster does wrong, on request.
#[derive(Clone, Debug, Default)]
pub struct Faults {
    /// Every create is refused with this text (admission, rights).
    pub refuse_creates: Option<String>,
    /// The next create makes the pod and then answers that the API did not
    /// answer, as a lost answer does.
    pub lose_next_create_answer: bool,
    /// Every call fails as an API that cannot be reached.
    pub unavailable: bool,
    /// Every call is answered `401 Unauthorized`, as for a token that
    /// ended or was revoked: each fails as the `kubernetes` kind's client
    /// maps that answer (C83).
    pub unauthorized: bool,
    /// Every `get` of a pod by its name fails as an API that cannot be
    /// reached, while the lists are answered.
    pub fail_get: bool,
    /// Lists are cut: `complete` is false.
    pub incomplete_lists: bool,
    /// The pod is admitted with a container the plan lacks.
    pub mutate_shape: bool,
    /// Pods stay pending with this reason and nothing runs.
    pub unschedulable: Option<String>,
    /// The pull of every pod's image hangs, with this message: the pod
    /// stays waiting for its image (`ContainerCreating`, then
    /// `ErrImagePull`) and nothing runs (C59).
    pub pull_hangs: Option<String>,
    /// The cluster ends every pod as a whole before anything runs in it,
    /// for this reason.
    pub fail_pods: Option<crate::remote::cluster::PodFailure>,
    /// Deletes fail as an API that cannot be reached.
    pub fail_delete: bool,
    /// The pod is admitted as planned, and a container is added to it
    /// right after: the create call's answer does not show it, every later
    /// look at the pod does.
    pub add_container_after_admission: bool,
    /// The cluster answers that it has no pod: `get` finds none and lists
    /// are empty, while the processes of the pods run on, as when a pod's
    /// object was removed from the API under a node that does not hear of
    /// it.
    pub hide_pods: bool,
    /// The status of a pod does not show the end of its application: the
    /// cluster has not seen it yet.
    pub hide_exits: bool,
    /// A delete is accepted and the pod is not gone: it is shown as being
    /// deleted, and its processes run on, for this long (a pod in its
    /// grace, or on a node that does not answer). `get` and the lists
    /// show it until then; [`HostPodCluster::vanish`] ends it sooner.
    pub linger_deleted: Option<Duration>,
    /// The image id every pod's status names for its application (C58):
    /// a host pod has no image, and names none unless told to.
    pub image_id: Option<String>,
    /// The tag a started pod's status names instead of an id, with the
    /// `imageID` beside it (a node that came to hold a tag of the image).
    pub image_tag: Option<String>,
    pub image_digest_ref: Option<String>,
}

/// Whether every thread of the process `pid` is stopped (the state `T`
/// in its `stat`), or the process is gone.
fn all_threads_stopped(pid: u32) -> bool {
    let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return true;
    };
    tasks.flatten().all(|task| {
        match std::fs::read_to_string(task.path().join("stat")) {
            // The state follows the command's name, which is in
            // parentheses and may hold any character.
            Ok(stat) => stat
                .rsplit_once(')')
                .is_some_and(|(_, rest)| rest.trim_start().starts_with('T')),
            // A thread that ended meanwhile.
            Err(_) => true,
        }
    })
}

struct Entry {
    pod: Pod,
    run_dir: PathBuf,
    agent_pid: Option<u32>,
    launcher_pid: Option<u32>,
}

#[derive(Default)]
struct State {
    pods: BTreeMap<String, Entry>,
    faults: Faults,
}

/// A cluster whose pods are processes of this host.
pub struct HostPodCluster {
    agent: PathBuf,
    shim: PathBuf,
    state: Arc<Mutex<State>>,
    next: AtomicU64,
}

impl std::fmt::Debug for HostPodCluster {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostPodCluster").finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// The binaries a host pod runs: named by `OPENSEAT_AGENT_BINARY` and
/// `OPENSEAT_SHIM_BINARY`, or found beside the test's own executable (the
/// target directory), where `cargo build -p openseat-agent -p
/// openseat-shim` puts them.
pub fn find_binary(env: &str, name: &str) -> Option<PathBuf> {
    if let Some(p) = std::env::var_os(env) {
        return Some(PathBuf::from(p));
    }
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(cli) = std::env::var_os("OPENSEAT_CLI_BINARY")
        && let Some(d) = Path::new(&cli).parent()
    {
        dirs.push(d.to_path_buf());
    }
    if let Ok(exe) = std::env::current_exe() {
        let mut d = exe.parent();
        for _ in 0..3 {
            if let Some(x) = d {
                dirs.push(x.to_path_buf());
                d = x.parent();
            }
        }
    }
    dirs.into_iter().map(|d| d.join(name)).find(|p| p.is_file())
}

impl HostPodCluster {
    pub fn new(agent: PathBuf, shim: PathBuf) -> HostPodCluster {
        HostPodCluster {
            agent,
            shim,
            state: Arc::new(Mutex::new(State::default())),
            next: AtomicU64::new(1),
        }
    }

    /// The launcher's program: what a pod's workload is started by.
    pub fn shim(&self) -> &Path {
        &self.shim
    }

    /// The cluster with the binaries found as [`find_binary`] does.
    pub fn from_env() -> Option<HostPodCluster> {
        Some(HostPodCluster::new(
            find_binary("OPENSEAT_AGENT_BINARY", "openseat-agent")?,
            find_binary("OPENSEAT_SHIM_BINARY", "shim")?,
        ))
    }

    /// The agent's program: what a maintenance pod runs as its command.
    pub fn agent_program(&self) -> &std::path::Path {
        &self.agent
    }

    pub fn set_faults(&self, f: Faults) {
        lock(&self.state).faults = f;
    }

    pub fn faults(&self) -> Faults {
        lock(&self.state).faults.clone()
    }

    /// The pods now, as the cluster has them.
    pub fn pods(&self) -> Vec<Pod> {
        lock(&self.state)
            .pods
            .values()
            .map(|e| e.pod.clone())
            .collect()
    }

    /// Kills a pod's agent, as a node's failure would, and leaves the pod
    /// as the cluster has it.
    pub fn kill_agent(&self, name: &str) {
        let pid = lock(&self.state).pods.get(name).and_then(|e| e.agent_pid);
        if let Some(pid) = pid {
            kill_tree(pid);
        }
    }

    /// Stops a pod's agent without ending it, as a frozen node does: it
    /// answers nothing until [`HostPodCluster::resume_agent`].
    /// Stops a pod's agent, and returns when it has stopped. The signal
    /// is taken by one thread of the agent when that thread next runs;
    /// until every thread has stopped, another may still answer a
    /// request, so whoever goes on at once would find an agent that
    /// answers once more.
    pub fn pause_agent(&self, name: &str) {
        let Some(pid) = self.signal_agent(name, rustix::process::Signal::STOP) else {
            return;
        };
        let until = std::time::Instant::now() + Duration::from_secs(10);
        while !all_threads_stopped(pid) && std::time::Instant::now() < until {
            std::thread::yield_now();
        }
    }

    pub fn resume_agent(&self, name: &str) {
        self.signal_agent(name, rustix::process::Signal::CONT);
    }

    /// Sends a signal to a pod's agent. The agent's process id, if it
    /// has one.
    fn signal_agent(&self, name: &str, signal: rustix::process::Signal) -> Option<u32> {
        let pid = lock(&self.state).pods.get(name).and_then(|e| e.agent_pid)?;
        if let Some(p) = rustix::process::Pid::from_raw(pid as i32) {
            let _ = rustix::process::kill_process(p, signal);
        }
        Some(pid)
    }

    /// Adds a container to a pod that runs, as an ephemeral container
    /// would be: the pod then differs from its plan (C28).
    pub fn inject_container(&self, name: &str, container: &str) {
        if let Some(e) = lock(&self.state).pods.get_mut(name) {
            e.pod.shape.containers.push(container.to_owned());
        }
    }

    /// Writes the end of a pod's application into its status, as the
    /// cluster says it: with the cluster's own reason (`OOMKilled`).
    pub fn set_terminated(&self, name: &str, code: i64, reason: &str) {
        if let Some(e) = lock(&self.state).pods.get_mut(name) {
            e.pod.terminated = Some(Terminated {
                code,
                reason: reason.to_owned(),
                finished_ms: now_ms(),
            });
        }
    }

    /// Shows a pod as one the cluster ended as a whole, for `failure`
    /// (its deadline, an eviction), whatever its application did; its
    /// processes are left as they are.
    pub fn set_failure(&self, name: &str, failure: crate::remote::cluster::PodFailure) {
        if let Some(e) = lock(&self.state).pods.get_mut(name) {
            e.pod.failure = Some(failure);
        }
    }

    /// Removes a pod as the cluster does when its node is lost: nothing is
    /// asked of it.
    pub fn vanish(&self, name: &str) {
        let entry = lock(&self.state).pods.remove(name);
        if let Some(e) = entry {
            destroy(&e);
        }
    }

    /// Shows a pod as one the cluster is deleting: its object is still
    /// listed and its processes still run, as during a pod's grace.
    pub fn ending(&self, name: &str) {
        if let Some(e) = lock(&self.state).pods.get_mut(name) {
            e.pod.deleting = true;
        }
    }

    /// Makes a pod that no row names, as one left by a Hub that is gone.
    pub async fn stray(&self, plan: &PodPlan) -> std::result::Result<Pod, ClusterError> {
        self.make(plan).await
    }

    async fn make(&self, plan: &PodPlan) -> std::result::Result<Pod, ClusterError> {
        let uid = format!("host-{}", self.next.fetch_add(1, Ordering::Relaxed));
        let mut shape = plan.shape.clone();
        let faults = self.faults();
        if faults.mutate_shape {
            shape.containers.push("injected".to_owned());
        }
        let mut pod = Pod {
            name: plan.name.clone(),
            uid,
            labels: plan.labels.clone(),
            created_ms: now_ms(),
            address: None,
            agent_running: false,
            terminated: None,
            app_started_ms: None,
            shape,
            waiting: None,
            node: None,
            image_id: None,
            image_tag: None,
            image_digest_ref: None,
            failure: None,
            deleting: false,
            object: None,
        };
        if faults.unschedulable.is_some()
            || faults.fail_pods.is_some()
            || faults.pull_hangs.is_some()
        {
            pod.waiting = faults
                .unschedulable
                .map(Waiting::Unschedulable)
                .or_else(|| faults.pull_hangs.map(Waiting::ImagePull));
            pod.failure = faults.fail_pods;
            lock(&self.state).pods.insert(
                plan.name.clone(),
                Entry {
                    pod: pod.clone(),
                    run_dir: plan.run_dir.clone(),
                    agent_pid: None,
                    launcher_pid: None,
                },
            );
            return Ok(pod);
        }
        let io = |e: std::io::Error| ClusterError::Unavailable(e.to_string());
        std::fs::create_dir_all(&plan.run_dir).map_err(io)?;
        std::fs::create_dir_all(&plan.log_dir).map_err(io)?;
        let mut agent = Command::new(&self.agent);
        agent
            .env_clear()
            .arg("--instance")
            .arg(&plan.instance_id)
            .arg("--nonce")
            .arg(&plan.nonce)
            .arg("--installation")
            .arg(&plan.installation);
        for pem in &plan.authorities {
            agent.arg("--authority").arg(pem);
        }
        agent
            .arg("--listen")
            .arg("127.0.0.1:0")
            .arg("--app-socket")
            .arg(&plan.app_socket)
            .arg("--launcher-socket")
            .arg(plan.run_dir.join("agent.sock"))
            .arg("--log-dir")
            .arg(&plan.log_dir)
            .arg("--launcher-timeout")
            .arg("30");
        agent
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut agent = agent.spawn().map_err(io)?;
        let agent_pid = agent.id();
        let stderr = agent
            .stderr
            .take()
            .ok_or_else(|| ClusterError::Unavailable("no stderr".into()))?;
        let mut lines = BufReader::new(stderr).lines();
        let address = tokio::time::timeout(Duration::from_secs(20), async {
            while let Ok(Some(line)) = lines.next_line().await {
                if let Some(rest) = line.strip_prefix("openseat-agent: listening on ") {
                    let addr = rest.split_whitespace().next()?;
                    return addr.parse::<SocketAddr>().ok();
                }
            }
            None
        })
        .await
        .ok()
        .flatten();
        let Some(address) = address else {
            if let Some(pid) = agent_pid {
                kill_tree(pid);
            }
            return Err(ClusterError::Unavailable("the agent did not start".into()));
        };
        // The rest of the agent's output is read and dropped, so that its
        // pipe never fills.
        tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
        let state = self.state.clone();
        let name = plan.name.clone();
        tokio::spawn(async move {
            let _ = agent.wait().await;
            if let Some(e) = lock(&state).pods.get_mut(&name) {
                e.pod.agent_running = false;
            }
        });

        let mut launcher = Command::new(&self.shim);
        launcher
            .env_clear()
            .arg("exec")
            .arg("--socket")
            .arg(plan.run_dir.join("agent.sock"))
            .arg("--agent-wait")
            .arg("30")
            .arg("--")
            .args(&plan.command)
            .current_dir(&plan.workdir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut launcher: Child = launcher.spawn().map_err(io)?;
        let launcher_pid = launcher.id();
        let state = self.state.clone();
        let name = plan.name.clone();
        tokio::spawn(async move {
            let status = launcher.wait().await;
            let code = match &status {
                Ok(s) => {
                    use std::os::unix::process::ExitStatusExt;
                    s.code()
                        .map(i64::from)
                        .or_else(|| s.signal().map(|n| 128 + i64::from(n)))
                        .unwrap_or(1)
                }
                Err(_) => 1,
            };
            let mut state = lock(&state);
            if state.faults.hide_exits {
                return;
            }
            if let Some(e) = state.pods.get_mut(&name) {
                e.pod.terminated = Some(Terminated {
                    code,
                    reason: if code == 0 { "Completed" } else { "Error" }.to_owned(),
                    finished_ms: now_ms(),
                });
            }
        });
        pod.address = Some(address);
        pod.agent_running = true;
        pod.app_started_ms = Some(now_ms());
        lock(&self.state).pods.insert(
            plan.name.clone(),
            Entry {
                pod: pod.clone(),
                run_dir: plan.run_dir.clone(),
                agent_pid,
                launcher_pid,
            },
        );
        Ok(pod)
    }
}

/// The processes below a process, and the process.
fn tree(root: u32) -> Vec<u32> {
    let mut parents: Vec<(u32, u32)> = Vec::new();
    if let Ok(dir) = std::fs::read_dir("/proc") {
        for e in dir.flatten() {
            let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
                continue;
            };
            let Ok(text) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
                continue;
            };
            let Some(rest) = text.rfind(')').map(|i| &text[i + 1..]) else {
                continue;
            };
            if let Some(ppid) = rest
                .split_ascii_whitespace()
                .nth(1)
                .and_then(|s| s.parse::<u32>().ok())
            {
                parents.push((pid, ppid));
            }
        }
    }
    let mut out = vec![root];
    let mut i = 0;
    while i < out.len() {
        let p = out[i];
        for (pid, ppid) in &parents {
            if *ppid == p && !out.contains(pid) {
                out.push(*pid);
            }
        }
        i += 1;
    }
    out
}

fn kill_tree(root: u32) {
    for pid in tree(root).into_iter().rev() {
        if pid > 1
            && let Some(p) = rustix::process::Pid::from_raw(pid as i32)
        {
            let _ = rustix::process::kill_process(p, rustix::process::Signal::KILL);
        }
    }
}

fn destroy(e: &Entry) {
    // The launcher first: with it gone nothing restarts the workload.
    if let Some(pid) = e.launcher_pid {
        kill_tree(pid);
    }
    if let Some(pid) = e.agent_pid {
        kill_tree(pid);
    }
    for _ in 0..20 {
        if std::fs::remove_dir_all(&e.run_dir).is_ok() || !e.run_dir.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// The API's answer to a token it does not accept, as the client reads it.
fn unauthorized() -> crate::kubernetes::client::ApiError {
    crate::kubernetes::client::ApiError::Refused {
        refusal: crate::kubernetes::client::Refusal::Unauthorized,
        status: 401,
        reason: "Unauthorized".to_owned(),
        message: "Unauthorized".to_owned(),
    }
}

impl Cluster for HostPodCluster {
    fn create<'a>(
        &'a self,
        plan: &'a PodPlan,
        _sent: &'a serde_json::Value,
    ) -> BoxFuture<'a, std::result::Result<Pod, ClusterError>> {
        Box::pin(async move {
            let faults = self.faults();
            if faults.unavailable {
                return Err(ClusterError::Unavailable("the API does not answer".into()));
            }
            if faults.unauthorized {
                return Err(crate::kubernetes::mapping::create_error(unauthorized()));
            }
            if let Some(m) = faults.refuse_creates {
                return Err(ClusterError::Refused(m));
            }
            if lock(&self.state).pods.contains_key(&plan.name) {
                return Err(ClusterError::Exists);
            }
            let pod = self.make(plan).await?;
            if faults.add_container_after_admission {
                self.inject_container(&plan.name, "added-later");
            }
            if faults.lose_next_create_answer {
                lock(&self.state).faults.lose_next_create_answer = false;
                return Err(ClusterError::Unavailable("the answer was lost".into()));
            }
            Ok(pod)
        })
    }

    fn get<'a>(
        &'a self,
        name: &'a str,
    ) -> BoxFuture<'a, std::result::Result<Option<Pod>, ClusterError>> {
        Box::pin(async move {
            let s = lock(&self.state);
            if s.faults.unavailable || s.faults.fail_get {
                return Err(ClusterError::Unavailable("the API does not answer".into()));
            }
            if s.faults.unauthorized {
                return Err(crate::kubernetes::mapping::call_error(unauthorized()));
            }
            if s.faults.hide_pods {
                return Ok(None);
            }
            Ok(s.pods.get(name).map(|e| {
                let mut pod = e.pod.clone();
                pod.image_id = s.faults.image_id.clone();
                pod.image_tag = s.faults.image_tag.clone();
                pod.image_digest_ref = s.faults.image_digest_ref.clone();
                pod
            }))
        })
    }

    fn list<'a>(
        &'a self,
        installation: &'a str,
        backend: &'a str,
    ) -> BoxFuture<'a, std::result::Result<PodList, ClusterError>> {
        Box::pin(async move {
            let s = lock(&self.state);
            if s.faults.unavailable {
                return Err(ClusterError::Unavailable("the API does not answer".into()));
            }
            if s.faults.unauthorized {
                return Err(crate::kubernetes::mapping::call_error(unauthorized()));
            }
            let pods = s
                .pods
                .values()
                .filter(|_| !s.faults.hide_pods)
                .filter(|e| {
                    e.pod.labels.get(LABEL_INSTALLATION).map(String::as_str) == Some(installation)
                        && e.pod.labels.get(LABEL_BACKEND).map(String::as_str) == Some(backend)
                })
                .map(|e| e.pod.clone())
                .collect();
            Ok(PodList {
                pods,
                complete: !s.faults.incomplete_lists,
            })
        })
    }

    fn delete<'a>(
        &'a self,
        name: &'a str,
        uid: Option<&'a str>,
    ) -> BoxFuture<'a, std::result::Result<(), ClusterError>> {
        Box::pin(async move {
            let entry = {
                let mut s = lock(&self.state);
                if s.faults.unavailable || s.faults.fail_delete {
                    return Err(ClusterError::Unavailable("the API does not answer".into()));
                }
                if s.faults.unauthorized {
                    return Err(crate::kubernetes::mapping::call_error(unauthorized()));
                }
                match s.pods.get(name) {
                    None => return Ok(()),
                    Some(e) if uid.is_some_and(|u| u != e.pod.uid) => {
                        return Err(ClusterError::Changed);
                    }
                    Some(_) => {}
                }
                if let Some(linger) = s.faults.linger_deleted {
                    // Accepted, and not gone: the pod is shown as being
                    // deleted until its time is over.
                    let Some(e) = s.pods.get_mut(name) else {
                        return Ok(());
                    };
                    if !e.pod.deleting {
                        e.pod.deleting = true;
                        let (state, name, uid) =
                            (self.state.clone(), name.to_owned(), e.pod.uid.clone());
                        tokio::spawn(async move {
                            tokio::time::sleep(linger).await;
                            let entry = {
                                let mut s = lock(&state);
                                match s.pods.get(&name) {
                                    Some(e) if e.pod.uid == uid => s.pods.remove(&name),
                                    _ => None,
                                }
                            };
                            if let Some(e) = entry {
                                let _ = tokio::task::spawn_blocking(move || destroy(&e)).await;
                            }
                        });
                    }
                    return Ok(());
                }
                s.pods.remove(name)
            };
            if let Some(e) = entry {
                tokio::task::spawn_blocking(move || destroy(&e))
                    .await
                    .map_err(|e| ClusterError::Unavailable(e.to_string()))?;
            }
            Ok(())
        })
    }
}

/// The host-pod kind as a backend: instances through the remote machine,
/// everything else as the `process` kind does it, as `fake_remote` does.
pub struct HostPodBackend {
    inner: ProcessBackend,
    remote: Remote,
    layout: Layout,
    relays: HubSocketRelays,
}

impl std::fmt::Debug for HostPodBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostPodBackend").finish_non_exhaustive()
    }
}

/// Where a host pod's log is: outside the runtime directory, which is
/// removed with the pod.
pub fn log_dir(layout: &Layout, id: &InstanceId) -> PathBuf {
    layout.instance_logs().join(format!("{id}.pod"))
}

impl HostPodBackend {
    pub fn new(
        layout: Layout,
        builds: BuildSettings,
        cluster: Arc<HostPodCluster>,
        records: Arc<dyn RemoteRecords>,
        holders: Arc<dyn Holders>,
        creds: HubCredentials,
        cfg: RemoteConfig,
    ) -> Self {
        let for_logs = layout.clone();
        let remote = Remote::new(cfg, cluster, records, holders, creds, move |id| {
            log_dir(&for_logs, id).join(openseat_agent::logs::LOG_NAME)
        });
        Self {
            inner: ProcessBackend::new(layout.clone(), builds),
            relays: HubSocketRelays::new(remote.streams()),
            remote,
            layout,
        }
    }

    pub fn remote(&self) -> &Remote {
        &self.remote
    }

    /// The same backend, whose units' Hub sockets are served by `entry`
    /// (piece 6.2-B), as the Hub's are.
    #[must_use]
    pub fn with_hub_sockets(mut self, entry: HubSocketEntry) -> Self {
        self.relays.serve_with(entry);
        self
    }

    /// The pod this kind plans for an instance: what `start` gives the
    /// machine. Tests change it to plan what the pod will not be.
    pub fn pod_plan(&self, spec: &InstanceSpec) -> PodPlan {
        pod_plan(&self.layout, spec)
    }
}

/// The pod of an instance where pods are processes of this host.
pub fn pod_plan(layout: &Layout, spec: &InstanceSpec) -> PodPlan {
    let uid = rustix::process::getuid().as_raw();
    let id = &spec.instance_id;
    PodPlan {
        name: String::new(),
        instance_id: id.to_string(),
        labels: BTreeMap::new(),
        nonce: String::new(),
        installation: String::new(),
        authorities: Vec::new(),
        uid,
        command: spec.command.clone(),
        workdir: spec.workdir.clone(),
        app_socket: layout.instance_socket(id),
        hub_socket: None,
        run_dir: layout.instance_run_dir(id),
        log_dir: log_dir(layout, id),
        shape: PodShape {
            containers: vec!["agent".to_owned(), "app".to_owned()],
            volumes: Vec::new(),
            uid,
            fixed: BTreeMap::new(),
        },
        expected: crate::remote::cluster::Expected {
            uid: Some(uid),
            ..Default::default()
        },
        content: None,
    }
}

impl Backend for HostPodBackend {
    fn capabilities(&self) -> Capabilities {
        let mut caps = self.inner.capabilities();
        KIND.clone_into(&mut caps.kind);
        caps.location = Location::Remote;
        caps.listen_modes = vec![ListenMode::Tcp];
        caps.storage = Storage::Volume;
        caps.capacity = Capacity::Own;
        caps.file_work = FileWork::Workload;
        caps.moving_deadline = false;
        caps
    }
    async fn prepare(&self, spec: EnvironmentSpec, log: LogSink) -> Result<EnvironmentRef> {
        self.inner.prepare(spec, log).await
    }
    async fn start(&self, mut spec: InstanceSpec) -> Result<InstanceRef> {
        crate::error::refuse_volumes(&spec.volumes, "host-pod")?;
        let mut plan = self.pod_plan(&spec);
        self.relays.give(&mut spec, &mut plan);
        let id = spec.instance_id.clone();
        self.remote.start(&spec, plan).await?;
        self.relays.begin(&id);
        Ok(InstanceRef::new(id))
    }
    async fn stop(&self, instance: &InstanceRef, grace: Duration) -> Result<()> {
        self.remote.stop(&instance.instance_id, grace).await
    }
    async fn list(&self) -> Result<Vec<ListedInstance>> {
        self.remote.list().await
    }
    async fn status(&self, instance: &InstanceRef) -> Result<Status> {
        self.remote.status(&instance.instance_id).await
    }
    async fn probe(&self, instance: &InstanceRef, check: &Check) -> ProbeResult {
        self.remote.probe(&instance.instance_id, check).await
    }
    async fn connect(&self, instance: &InstanceRef) -> Result<BoxStream> {
        self.remote.connect(&instance.instance_id).await
    }
    async fn logs(&self, instance: &InstanceRef, from: u64, follow: bool) -> Result<LogStream> {
        self.remote.logs(&instance.instance_id, from, follow).await
    }
    async fn prepare_space(&self, space: SpaceId) -> Result<PathBuf> {
        self.inner.prepare_space(space).await
    }
    async fn remove_space(&self, space: SpaceId) -> Result<()> {
        self.inner.remove_space(space).await
    }
    async fn start_run(&self, spec: RunSpec) -> Result<RunRef> {
        crate::error::refuse_volumes(&spec.volumes, "host-pod")?;
        self.inner.start_run(spec).await
    }
    async fn run_status(&self, run: &RunRef) -> Result<RunStatus> {
        self.inner.run_status(run).await
    }
    async fn run_was_started(&self, run: &RunRef) -> Option<bool> {
        self.inner.run_was_started(run).await
    }
    fn start_record_lasts(&self) -> bool {
        self.inner.start_record_lasts()
    }
    fn runtime_refusal(&self) -> Option<String> {
        self.inner.runtime_refusal()
    }
    async fn retry_runtime(&self) -> Result<()> {
        self.inner.retry_runtime().await
    }
    fn runtime_test(&self) -> bool {
        self.inner.runtime_test()
    }
    async fn stop_run(&self, run: &RunRef, grace: Duration) -> Result<()> {
        self.inner.stop_run(run, grace).await
    }
    async fn finish_run(&self, run: &RunRef, keep_output: bool) -> Result<RunFinished> {
        self.inner.finish_run(run, keep_output).await
    }
    async fn remove_run(&self, run: &RunRef) -> Result<()> {
        self.relays.close(&run.instance_id);
        self.inner.remove_run(run).await
    }
    async fn hub_socket_dir(
        &self,
        _space: SpaceId,
        instance: &InstanceId,
    ) -> Result<HubSocketPlace> {
        self.relays.open(instance);
        // An adopted instance's row is held already (the listing took it),
        // and its streams are served from now on; a run's are once what
        // takes the run up took its row; a start's once the start
        // returned.
        if self.remote.holds(instance).await? {
            self.relays.begin(instance);
        }
        Ok(HubSocketPlace::Relayed)
    }
    async fn remove_hub_socket_dir(&self, instance: &InstanceId) -> Result<()> {
        self.relays.close(instance);
        Ok(())
    }
    async fn hub_socket_dirs(&self) -> Result<Vec<InstanceId>> {
        relayed_units(&self.relays, &self.remote).await
    }
    async fn space_data_empty(&self, space: SpaceId) -> Result<bool> {
        self.inner.space_data_empty(space).await
    }
    async fn hand_over_space(&self, space: SpaceId) -> Result<()> {
        self.inner.hand_over_space(space).await
    }
    async fn take_space(&self, space: SpaceId) -> Result<PathBuf> {
        self.inner.take_space(space).await
    }
    async fn space_data_size(&self, space: SpaceId) -> Result<Option<u64>> {
        self.inner.space_data_size(space).await
    }
    async fn room_for_move(&self, bytes: u64) -> Result<()> {
        self.inner.room_for_move(bytes).await
    }
    fn move_refusal(&self, asked: &str, space: SpaceId, error: Error) -> Error {
        self.inner.move_refusal(asked, space, error)
    }
    async fn establish(&self) -> Result<Capabilities> {
        Ok(self.capabilities())
    }
    async fn housekeeping(&self) -> Result<()> {
        self.remote.settle().await?;
        self.inner.housekeeping().await
    }
    fn kind_version(&self) -> String {
        format!("{KIND} {}", self.inner.kind_version())
    }
    async fn establish_needed(&self, last: Option<LastEstablished>) -> bool {
        self.inner.establish_needed(last).await
    }
    fn attempts(&self) -> Option<Vec<ProbeCheck>> {
        self.inner.attempts()
    }
    async fn images(&self) -> Result<Vec<FoundImage>> {
        self.inner.images().await
    }
    async fn unreadable_notes(&self) -> Vec<String> {
        self.inner.unreadable_notes().await
    }
    async fn check_report(&self) -> crate::backend::KindReport {
        self.inner.check_report().await
    }
}

impl Environments for HostPodBackend {
    fn plan(
        &self,
        plan: &EnvironmentPlan,
        bundle_dir: &Path,
        space: SpaceId,
    ) -> Result<EnvironmentSpec> {
        self.inner.plan(plan, bundle_dir, space)
    }
    fn plan_with_steps(
        &self,
        plan: &EnvironmentPlan,
        bundle_dir: &Path,
        space: SpaceId,
        steps: &[PlanStep],
        bundle: &str,
    ) -> Result<EnvironmentSpec> {
        self.inner
            .plan_with_steps(plan, bundle_dir, space, steps, bundle)
    }
    fn plan_on_image(
        &self,
        plan: &EnvironmentPlan,
        bundle_dir: &Path,
        space: SpaceId,
        steps: &[PlanStep],
        bundle: &str,
        image: &ImageUse,
    ) -> Result<EnvironmentSpec> {
        self.inner
            .plan_on_image(plan, bundle_dir, space, steps, bundle, image)
    }
    fn refused_on_image(&self, plan: &EnvironmentPlan, steps: &[PlanStep]) -> Result<()> {
        self.inner.refused_on_image(plan, steps)
    }

    fn able_to_build(&self, plan: &EnvironmentPlan) -> BoxFuture<'_, Result<()>> {
        self.inner.able_to_build(plan)
    }

    fn check_binary(
        &self,
        bundle_dir: &Path,
        path: &str,
        max: u64,
    ) -> Result<openseat_types::plan::CheckedBinary> {
        self.inner.check_binary(bundle_dir, path, max)
    }
    fn platform_changed(&self, key: &str) -> Option<bool> {
        self.inner.platform_changed(key)
    }
    fn remove(&self, key: &str, still_unused: Option<ReplaceCheck>) -> BoxFuture<'_, Result<()>> {
        self.inner.remove(key, still_unused)
    }
    fn heal(&self, key: &str) -> BoxFuture<'_, Result<()>> {
        self.inner.heal(key)
    }
    fn heal_bare(&self) -> BoxFuture<'_, Vec<(String, Error)>> {
        self.inner.heal_bare()
    }
    fn resolve(&self, request: ResolveRequest, log: LogSink) -> BoxFuture<'_, Result<Resolved>> {
        Environments::resolve(&self.inner, request, log)
    }
    fn discard_resolution(&self, id: BuildId) -> BoxFuture<'_, Result<()>> {
        Environments::discard_resolution(&self.inner, id)
    }
    fn environment_missing(&self, path: &Path) -> BoxFuture<'_, std::io::Result<bool>> {
        Environments::environment_missing(&self.inner, path)
    }
}
