//! The cluster of the remote kind's machine, on a real API: the client,
//! the pod builder, the comparison and the mapping, as one
//! [`Cluster`].

use super::client::{ApiClient, ApiError, PodWatch, selector};
use super::compare::{Difference, differences};
use super::mapping::{call_error, create_error, events_of, pod_of, waiting_of_events};
use super::pod::{Settings, build};
use crate::backend::BoxFuture;
use crate::remote::cluster::{
    Cluster, ClusterError, LABEL_BACKEND, LABEL_INSTALLATION, Pod, PodList, PodPlan,
};
use serde_json::Value;
use std::sync::Arc;

/// One backend's pods in its content namespace.
pub struct KubeCluster {
    client: Arc<ApiClient>,
    settings: Settings,
}

impl KubeCluster {
    pub fn new(client: Arc<ApiClient>, settings: Settings) -> KubeCluster {
        KubeCluster { client, settings }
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
            &selector(&[
                (LABEL_INSTALLATION, installation),
                (LABEL_BACKEND, backend),
            ]),
            self.settings.agent_port,
        )
    }

    /// C28, with each difference as it is: the field, both values, and
    /// the limit range's annotation where it applies.
    pub fn compare(&self, plan: &PodPlan, admitted: &Value) -> Result<Vec<Difference>, String> {
        let planned = build(&self.settings, plan).map_err(|e| e.to_string())?;
        Ok(differences(&planned, admitted))
    }

    /// What a pod that is not running waits for, from its events, when
    /// its own status does not say. A list of events that failed says
    /// nothing.
    async fn waiting_from_events(&self, pod: &mut Pod) {
        let Some(object) = pod.object.clone() else {
            return;
        };
        let pending = object.pointer("/status/phase").and_then(Value::as_str) == Some("Pending");
        if !pending || pod.waiting.is_some() || pod.failure.is_some() {
            return;
        }
        if let Ok(listed) = self.client.pod_events(&pod.name, &pod.uid).await {
            pod.waiting = waiting_of_events(&object, &events_of(&listed.items));
        }
    }
}

fn unreadable() -> ClusterError {
    ClusterError::Unavailable(
        ApiError::Transport("the answer is not a pod".into()).to_string(),
    )
}

impl Cluster for KubeCluster {
    fn create<'a>(&'a self, plan: &'a PodPlan) -> BoxFuture<'a, Result<Pod, ClusterError>> {
        Box::pin(async move {
            // A plan that cannot become a pod is refused here: nothing was
            // asked of the cluster.
            let pod = build(&self.settings, plan).map_err(|e| ClusterError::Refused(e.0))?;
            let admitted = self
                .client
                .create_pod(&pod, false)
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
            let labels = selector(&[
                (LABEL_INSTALLATION, installation),
                (LABEL_BACKEND, backend),
            ]);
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

    fn delete<'a>(
        &'a self,
        name: &'a str,
        uid: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), ClusterError>> {
        Box::pin(async move { self.client.delete_pod(name, uid).await.map_err(call_error) })
    }

    fn differences(&self, plan: &PodPlan, pod: &Pod) -> Vec<String> {
        let Some(object) = &pod.object else {
            return vec!["the cluster answered no object for the pod".to_owned()];
        };
        match self.compare(plan, object) {
            Ok(found) => found.iter().map(Difference::to_string).collect(),
            Err(why) => vec![why],
        }
    }
}
