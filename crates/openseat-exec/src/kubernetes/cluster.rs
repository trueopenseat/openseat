//! The cluster of the remote kind's machine, on a real API: the client,
//! the pod builder, the comparison and the mapping, as one
//! [`Cluster`].

use super::client::{ApiClient, ApiError, PodWatch, selector};
use super::compare::{Difference, differences};
use super::mapping::{call_error, create_error, events_of, pod_of, waiting_of_events};
use super::pod::{Settings, build};
use crate::backend::BoxFuture;
use crate::remote::cluster::{
    Cluster, ClusterError, LABEL_BACKEND, LABEL_INSTALLATION, Pod, PodList, PodPlan, Waiting,
};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long the events of one pod are asked for. They only explain a pod
/// that waits: a `get` is not held up by them for longer.
pub const EVENTS_TIMEOUT: Duration = Duration::from_secs(5);
/// How often at most the events of one pod are listed. A `get` of the
/// same pod within this time has the earlier answer.
pub const EVENTS_EVERY: Duration = Duration::from_secs(10);
/// The most pods whose last answer is kept; beyond it the oldest go.
const EVENTS_KEPT: usize = 1024;

/// What the events of one pod said, and when they were asked.
struct Explained {
    at: Instant,
    waiting: Option<Waiting>,
}

/// One backend's pods in its content namespace.
pub struct KubeCluster {
    client: Arc<ApiClient>,
    settings: Settings,
    /// By the pod's UID: the last answer of its events.
    explained: Mutex<BTreeMap<String, Explained>>,
    events_timeout: Duration,
}

impl KubeCluster {
    pub fn new(client: Arc<ApiClient>, settings: Settings) -> KubeCluster {
        KubeCluster {
            client,
            settings,
            explained: Mutex::new(BTreeMap::new()),
            events_timeout: EVENTS_TIMEOUT,
        }
    }

    /// The same cluster with another time for a pod's events than
    /// [`EVENTS_TIMEOUT`].
    #[must_use]
    pub fn with_events_timeout(mut self, timeout: Duration) -> KubeCluster {
        self.events_timeout = timeout;
        self
    }

    pub fn client(&self) -> &Arc<ApiClient> {
        &self.client
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// The pods of one installation and backend, followed (C60).
    pub fn watch(&self, installation: &str, backend: &str) -> PodWatch {
        PodWatch::new(
            self.client.clone(),
            &selector(&[(LABEL_INSTALLATION, installation), (LABEL_BACKEND, backend)]),
            self.settings.agent_port,
        )
    }

    /// What a pod that is not running waits for, from its events, when
    /// its own status does not say. The events are asked for at most once
    /// in [`EVENTS_EVERY`] for one pod and for at most [`EVENTS_TIMEOUT`]
    /// (or the time given instead);
    /// a list of events that failed, took longer or is not complete says
    /// nothing: it is "no information", never "nothing is wrong".
    async fn waiting_from_events(&self, pod: &mut Pod) {
        let Some(object) = pod.object.clone() else {
            return;
        };
        let pending = object.pointer("/status/phase").and_then(Value::as_str) == Some("Pending");
        if !pending || pod.waiting.is_some() || pod.failure.is_some() {
            return;
        }
        let now = Instant::now();
        {
            let explained = self.explained.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(last) = explained.get(&pod.uid)
                && now.duration_since(last.at) < EVENTS_EVERY
            {
                pod.waiting = last.waiting.clone();
                return;
            }
        }
        let asked = self.client.pod_events(&pod.name, &pod.uid);
        let waiting = match tokio::time::timeout(self.events_timeout, asked).await {
            Ok(Ok(listed)) if listed.complete => {
                waiting_of_events(&object, &events_of(&listed.items))
            }
            // No information. The time is kept all the same, so that an
            // API that does not answer is not asked at every poll.
            _ => None,
        };
        let mut explained = self.explained.lock().unwrap_or_else(|e| e.into_inner());
        explained.retain(|_, e| now.duration_since(e.at) < EVENTS_EVERY);
        while explained.len() >= EVENTS_KEPT {
            let Some(oldest) = explained
                .iter()
                .min_by_key(|(_, e)| e.at)
                .map(|(uid, _)| uid.clone())
            else {
                break;
            };
            explained.remove(&oldest);
        }
        explained.insert(
            pod.uid.clone(),
            Explained {
                at: now,
                waiting: waiting.clone(),
            },
        );
        pod.waiting = waiting;
    }
}

/// How many times a delete, a claim or a raise of the floor reads the
/// object again when it changed since it was read.
const DELETE_TRIES: usize = 3;

/// The object's `resourceVersion` as the API answered it.
fn version_of(object: &Value) -> Option<String> {
    object
        .pointer("/metadata/resourceVersion")
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
}

/// Whether the API refused because the object is not the one that was
/// read (`409 Conflict`).
fn conflict(error: &ApiError) -> bool {
    matches!(
        error,
        ApiError::Refused {
            refusal: super::client::Refusal::Conflict,
            ..
        }
    )
}

/// A value of `openseat.io/claim` that no other claim has: the epoch, the
/// time and a counter of this process.
fn claim_value(epoch: i64) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("{epoch}-{nanos}-{}", COUNT.fetch_add(1, Ordering::SeqCst))
}

fn unreadable() -> ClusterError {
    ClusterError::Unavailable(ApiError::Transport("the answer is not a pod".into()).to_string())
}

impl KubeCluster {
    /// With the fence at the API on, a call that changes a pod waits until
    /// this process's epoch is known: a pod without it would be refused
    /// by the policy, and a delete without the claim is no delete of the
    /// fence's.
    fn epoch_needed(&self, what: &str) -> Result<(), ClusterError> {
        if self.fence_on() && self.client.epoch_cell().get().is_none() {
            return Err(ClusterError::Unavailable(format!(
                "this Hub's epoch is not computed yet, so it does not {what}: the fence at the \
                 API needs it. Tried again later"
            )));
        }
        Ok(())
    }
}

impl Cluster for KubeCluster {
    /// The pod of §2 for the plan, with the settings as they are now. A
    /// plan that cannot become a pod is refused here: nothing was asked
    /// of the cluster.
    fn planned(&self, plan: &PodPlan) -> Result<Value, ClusterError> {
        build(&self.settings, plan).map_err(|e| ClusterError::Refused(e.0))
    }

    fn create<'a>(
        &'a self,
        _plan: &'a PodPlan,
        sent: &'a Value,
    ) -> BoxFuture<'a, Result<Pod, ClusterError>> {
        Box::pin(async move {
            // The fence at the API is on: a pod is never sent without the
            // epoch (the policy would refuse it, and a refusal for it is
            // no stand-down). Until the epoch is computed, try later.
            self.epoch_needed("make a pod")?;
            // The object the row holds is the one that is sent: nothing
            // is built again between the record and the call.
            let admitted = self
                .client
                .create_pod(sent, false)
                .await
                .map_err(create_error)?;
            pod_of(&admitted, self.settings.agent_port).ok_or_else(unreadable)
        })
    }

    fn get<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<Option<Pod>, ClusterError>> {
        Box::pin(async move {
            let Some(object) = self.client.get_pod(name).await.map_err(call_error)? else {
                return Ok(None);
            };
            let mut pod = pod_of(&object, self.settings.agent_port).ok_or_else(unreadable)?;
            self.waiting_from_events(&mut pod).await;
            Ok(Some(pod))
        })
    }

    fn list<'a>(
        &'a self,
        installation: &'a str,
        backend: &'a str,
    ) -> BoxFuture<'a, Result<PodList, ClusterError>> {
        Box::pin(async move {
            let labels = selector(&[(LABEL_INSTALLATION, installation), (LABEL_BACKEND, backend)]);
            let listed = self.client.list_pods(&labels).await.map_err(call_error)?;
            let mut complete = listed.complete;
            let mut pods = Vec::with_capacity(listed.items.len());
            for object in &listed.items {
                match pod_of(object, self.settings.agent_port) {
                    Some(pod) => pods.push(pod),
                    // An item that is no pod is not left out in silence:
                    // the list is then not what the cluster holds.
                    None => complete = false,
                }
            }
            Ok(PodList { pods, complete })
        })
    }

    /// Deletes the pod if it is `uid` and has not changed since it was
    /// read: its `resourceVersion` is the delete's condition. With the
    /// fence at the API configured, the pod is claimed first, and the
    /// version the claim answers is the condition: a Hub that is behind
    /// the floor cannot make the claim, so it holds no version to delete
    /// with (C96 (3)). A pod that changed meanwhile is read again, up to
    /// three times.
    fn delete<'a>(
        &'a self,
        name: &'a str,
        uid: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), ClusterError>> {
        Box::pin(async move {
            if !self.fence_on() {
                // The fence is not configured: the delete is the UID's
                // alone, as it was before 6.4-J.
                return self.client.delete_pod(name, uid).await.map_err(call_error);
            }
            self.epoch_needed("delete a pod")?;
            let epoch = self.client.epoch_cell().get().unwrap_or_default();
            for _ in 0..DELETE_TRIES {
                let Some(object) = self.client.get_pod(name).await.map_err(call_error)? else {
                    return Ok(());
                };
                let found = object.pointer("/metadata/uid").and_then(Value::as_str);
                if uid.is_some_and(|wanted| found != Some(wanted)) {
                    return Err(ClusterError::Changed);
                }
                let Some(version) = version_of(&object) else {
                    return Err(unreadable());
                };
                let claimed = match self
                    .client
                    .claim_pod(name, epoch, &claim_value(epoch), &version)
                    .await
                {
                    Ok(claimed) => claimed,
                    Err(e) if conflict(&e) => continue,
                    Err(e) => return Err(call_error(e)),
                };
                let Some(version) = version_of(&claimed) else {
                    return Err(unreadable());
                };
                match self.client.delete_pod_at(name, uid, Some(&version)).await {
                    Ok(()) => return Ok(()),
                    Err(e) if conflict(&e) => {}
                    Err(e) => return Err(call_error(e)),
                }
            }
            // The pod kept changing: not deleted, and not a pod that is
            // another's. Asked again later.
            Err(ClusterError::Unavailable(format!(
                "the pod {name} changed under the claim {DELETE_TRIES} times; it was not deleted"
            )))
        })
    }

    fn starting(&self, starting: bool) {
        self.client.starting(starting);
    }

    fn epoch_known(&self, epoch: i64) {
        self.client.epoch_cell().set(epoch);
    }

    fn fence_on(&self) -> bool {
        self.settings.epoch_floor.is_some()
    }

    fn floor(&self) -> BoxFuture<'_, Result<Option<i64>, ClusterError>> {
        Box::pin(async move {
            let Some(name) = &self.settings.epoch_floor else {
                return Ok(None);
            };
            let map = self.client.get_floor(name).await.map_err(call_error)?;
            super::fence::floor_of(&map)
                .map(Some)
                .map_err(|why| ClusterError::Unavailable(format!("the floor `{name}`: {why}")))
        })
    }

    fn raise_floor(&self, epoch: i64) -> BoxFuture<'_, Result<Option<i64>, ClusterError>> {
        Box::pin(async move {
            let Some(name) = &self.settings.epoch_floor else {
                return Ok(None);
            };
            for _ in 0..DELETE_TRIES {
                let map = self.client.get_floor(name).await.map_err(call_error)?;
                let floor = super::fence::floor_of(&map).map_err(|why| {
                    ClusterError::Unavailable(format!("the floor `{name}`: {why}"))
                })?;
                if floor >= epoch {
                    return Ok(Some(floor));
                }
                let Some(version) = version_of(&map) else {
                    return Err(unreadable());
                };
                match self.client.raise_floor(name, epoch, &version).await {
                    Ok(()) => return Ok(Some(epoch)),
                    Err(e) if conflict(&e) => {}
                    Err(e) => return Err(call_error(e)),
                }
            }
            Err(ClusterError::Changed)
        })
    }

    fn claim<'a>(
        &'a self,
        name: &'a str,
        uid: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), ClusterError>> {
        Box::pin(async move {
            if !self.fence_on() {
                return Ok(());
            }
            self.epoch_needed("claim a pod")?;
            let epoch = self.client.epoch_cell().get().unwrap_or_default();
            for _ in 0..DELETE_TRIES {
                let Some(object) = self.client.get_pod(name).await.map_err(call_error)? else {
                    return Ok(());
                };
                if uid.is_some_and(|wanted| {
                    object.pointer("/metadata/uid").and_then(Value::as_str) != Some(wanted)
                }) {
                    return Ok(());
                }
                let Some(version) = version_of(&object) else {
                    return Err(unreadable());
                };
                match self
                    .client
                    .claim_pod(name, epoch, &claim_value(epoch), &version)
                    .await
                {
                    Ok(_) => return Ok(()),
                    Err(e) if conflict(&e) => {}
                    Err(e) => return Err(call_error(e)),
                }
            }
            Err(ClusterError::Changed)
        })
    }

    /// Against the object that was sent, whatever the settings are now:
    /// a pod made before they changed is as it was meant then.
    fn differences(&self, sent: &Value, pod: &Pod) -> Vec<String> {
        let Some(object) = &pod.object else {
            return vec!["the cluster answered no object for the pod".to_owned()];
        };
        differences(sent, object)
            .iter()
            .map(Difference::to_string)
            .collect()
    }
}
