//! The proof that a former Hub pod is gone (stage 6, piece 6.1-G; C33
//! (b) and (c), C71 (1)).
//!
//! A Hub container restarted in the same pod keeps its runtime directory
//! (an `emptyDir`), and stage 5's lock proves that the earlier process
//! ended (S5 C93). A Hub pod that is replaced has a new runtime directory
//! and a new pod UID: nothing local proves anything. What proves it is the
//! cluster: `member_pods` records where each member runs, and a successor
//! asks for the pod of that name. The pod recorded is **gone** when the API
//! answers that no pod has that name, or that the pod of that name has
//! another UID (a StatefulSet's replacement has the same name). An answer
//! of the same UID is **present**, also a pod that is being deleted. An
//! error, a time-out or an answer without a UID is **unknown**, never gone:
//! the successor then takes the slow path (S5 C106).
//!
//! What this does not prove: that the earlier process has ended. A pod
//! deleted by force, or a pod on a node the cluster cannot reach, may still
//! run once its object is gone (U-E9). What makes such a Hub harmless is
//! the epoch at every agent (C32) and the fence of its member's database
//! writes (S5 C96, C108), not this proof.

use crate::backend::BoxFuture;
use std::sync::Arc;

pub use openseat_types::remote::MemberPod;

/// What a fresh `get` of a recorded Hub pod showed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PodSeen {
    /// No pod of that name, or a pod of that name with another UID.
    Gone,
    /// A pod of that name with the recorded UID.
    Present,
    /// No answer that shows either: never gone.
    Unknown(String),
}

/// Where this Hub runs: its own pod, from the downward API.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PodPlace {
    pub namespace: String,
    pub name: String,
    pub uid: String,
}

/// The variables the chart sets from the downward API.
pub const POD_NAME_VARIABLE: &str = "OPENSEAT_POD_NAME";
pub const POD_NAMESPACE_VARIABLE: &str = "OPENSEAT_POD_NAMESPACE";
pub const POD_UID_VARIABLE: &str = "OPENSEAT_POD_UID";

impl PodPlace {
    /// The place `get` reads: all three variables, or none. `Ok(None)`
    /// when none is set (the Hub is not a pod); an error when only some
    /// are, or one is empty.
    pub fn from(get: impl Fn(&str) -> Option<String>) -> Result<Option<PodPlace>, String> {
        let names = [POD_NAMESPACE_VARIABLE, POD_NAME_VARIABLE, POD_UID_VARIABLE];
        let values: Vec<Option<String>> = names
            .iter()
            .map(|name| get(name).map(|v| v.trim().to_owned()))
            .collect();
        if values.iter().all(Option::is_none) {
            return Ok(None);
        }
        let missing: Vec<&str> = names
            .iter()
            .zip(&values)
            .filter(|(_, v)| v.as_deref().is_none_or(str::is_empty))
            .map(|(name, _)| *name)
            .collect();
        if !missing.is_empty() {
            return Err(format!(
                "{} not set while the other variables of the Hub's pod are: the pod is \
                 recorded for no successor",
                missing.join(", ")
            ));
        }
        let value = |i: usize| values[i].clone().unwrap_or_default();
        Ok(Some(PodPlace {
            namespace: value(0),
            name: value(1),
            uid: value(2),
        }))
    }

    /// The place the process's environment says.
    pub fn from_environment() -> Result<Option<PodPlace>, String> {
        PodPlace::from(|name| std::env::var(name).ok())
    }

    /// The row of `member_pods` for `member_id`.
    pub fn row(&self, member_id: &str) -> MemberPod {
        MemberPod {
            member_id: member_id.to_owned(),
            namespace: self.namespace.clone(),
            pod_name: self.name.clone(),
            pod_uid: self.uid.clone(),
        }
    }
}

/// What reads the Hub's pods: the cluster's API, or a stand-in.
pub trait HubPods: Send + Sync + 'static {
    /// The UID of the pod `name` in `namespace` now, by a fresh `get`;
    /// `Ok(None)` only when the API answers that there is no such pod.
    fn uid_of<'a>(
        &'a self,
        namespace: &'a str,
        name: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, String>>;
}

/// Whether the pod `recorded` is gone, by one fresh `get` (C71 (1)).
pub async fn seen(pods: &dyn HubPods, recorded: &MemberPod) -> PodSeen {
    if recorded.namespace.is_empty() || recorded.pod_name.is_empty() || recorded.pod_uid.is_empty()
    {
        return PodSeen::Unknown("the row of `member_pods` is not complete".to_owned());
    }
    match pods.uid_of(&recorded.namespace, &recorded.pod_name).await {
        Ok(None) => PodSeen::Gone,
        Ok(Some(uid)) if uid.is_empty() => {
            PodSeen::Unknown("the API answered a pod without a UID".to_owned())
        }
        Ok(Some(uid)) if uid == recorded.pod_uid => PodSeen::Present,
        Ok(Some(_)) => PodSeen::Gone,
        Err(e) => PodSeen::Unknown(e),
    }
}

/// The Hub's pods through the cluster's API, as its own pod reaches it
/// (the chart's Role lets it `get` the Hub's named replicas in the Hub's
/// namespace and nothing else there).
pub struct KubeHubPods {
    /// The API, whatever namespace it names: each `get` is for the
    /// namespace of the row.
    api: crate::kubernetes::ApiConfig,
}

/// How long one `get` of the proof may take: a start waits for it.
pub const GET_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

impl KubeHubPods {
    pub fn new(mut api: crate::kubernetes::ApiConfig) -> KubeHubPods {
        api.request_timeout = api.request_timeout.min(GET_TIMEOUT);
        KubeHubPods { api }
    }

    /// The API as a pod reaches it; `None` outside a cluster.
    pub fn in_cluster() -> Option<Arc<dyn HubPods>> {
        let api = crate::kubernetes::ApiConfig::in_cluster("default").ok()?;
        Some(Arc::new(KubeHubPods::new(api)))
    }
}

impl HubPods for KubeHubPods {
    fn uid_of<'a>(
        &'a self,
        namespace: &'a str,
        name: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, String>> {
        Box::pin(async move {
            let mut cfg = self.api.clone();
            cfg.namespace = namespace.to_owned();
            let client = crate::kubernetes::client::ApiClient::new(cfg);
            match client.get_pod(name).await {
                Ok(None) => Ok(None),
                Ok(Some(pod)) => match pod["metadata"]["uid"].as_str() {
                    Some(uid) => Ok(Some(uid.to_owned())),
                    None => Err(format!(
                        "the pod `{namespace}/{name}` was answered without a UID"
                    )),
                },
                Err(e) => Err(format!(
                    "the pod `{namespace}/{name}` could not be read: {e}"
                )),
            }
        })
    }
}

/// What reads the address of a recorded Hub pod: for the value of
/// Traefik's sticky cookie of that replica (stage 6, piece 6.3-C; C63).
pub trait HubPodAddresses: Send + Sync + 'static {
    /// The address of the pod `recorded` now, by a fresh `get`: `Ok(None)`
    /// when no pod of the name has the recorded UID (it was replaced or is
    /// gone) or the pod has no address yet.
    fn address_of<'a>(
        &'a self,
        recorded: &'a MemberPod,
    ) -> BoxFuture<'a, Result<Option<std::net::IpAddr>, String>>;
}

impl KubeHubPods {
    /// The addresses of the Hub's pods through the API as a pod reaches
    /// it; `None` outside a cluster.
    pub fn addresses_in_cluster() -> Option<Arc<dyn HubPodAddresses>> {
        let api = crate::kubernetes::ApiConfig::in_cluster("default").ok()?;
        Some(Arc::new(KubeHubPods::new(api)))
    }
}

impl HubPodAddresses for KubeHubPods {
    fn address_of<'a>(
        &'a self,
        recorded: &'a MemberPod,
    ) -> BoxFuture<'a, Result<Option<std::net::IpAddr>, String>> {
        Box::pin(async move {
            let (namespace, name) = (&recorded.namespace, &recorded.pod_name);
            let mut cfg = self.api.clone();
            cfg.namespace.clone_from(namespace);
            let client = crate::kubernetes::client::ApiClient::new(cfg);
            match client.get_pod(name).await {
                Ok(None) => Ok(None),
                Ok(Some(pod)) => crate::kubernetes::traefik::pod_address(&pod, &recorded.pod_uid)
                    .map_err(|e| format!("the pod `{namespace}/{name}`: {e}")),
                Err(e) => Err(format!(
                    "the pod `{namespace}/{name}` could not be read: {e}"
                )),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    struct Pods(Mutex<BTreeMap<String, Result<Option<String>, String>>>);

    impl HubPods for Pods {
        fn uid_of<'a>(
            &'a self,
            namespace: &'a str,
            name: &'a str,
        ) -> BoxFuture<'a, Result<Option<String>, String>> {
            let answer = self
                .0
                .lock()
                .unwrap()
                .get(&format!("{namespace}/{name}"))
                .cloned()
                .unwrap_or(Ok(None));
            Box::pin(async move { answer })
        }
    }

    fn row(uid: &str) -> MemberPod {
        MemberPod {
            member_id: "m".into(),
            namespace: "hub".into(),
            pod_name: "openseat-0".into(),
            pod_uid: uid.into(),
        }
    }

    fn answering(answer: Result<Option<String>, String>) -> Pods {
        Pods(Mutex::new(
            [("hub/openseat-0".to_owned(), answer)]
                .into_iter()
                .collect(),
        ))
    }

    #[tokio::test]
    async fn a_pod_is_gone_only_when_the_api_shows_no_pod_of_its_uid() {
        // No pod of the name.
        assert_eq!(seen(&answering(Ok(None)), &row("u1")).await, PodSeen::Gone);
        // The name is another pod's: a StatefulSet's replacement.
        assert_eq!(
            seen(&answering(Ok(Some("u2".into()))), &row("u1")).await,
            PodSeen::Gone
        );
        // The same pod, whatever its state.
        assert_eq!(
            seen(&answering(Ok(Some("u1".into()))), &row("u1")).await,
            PodSeen::Present
        );
        // An error is never gone.
        assert!(matches!(
            seen(&answering(Err("timed out".into())), &row("u1")).await,
            PodSeen::Unknown(_)
        ));
        // Nor is an answer without a UID, or a row without one.
        assert!(matches!(
            seen(&answering(Ok(Some(String::new()))), &row("u1")).await,
            PodSeen::Unknown(_)
        ));
        assert!(matches!(
            seen(&answering(Ok(None)), &row("")).await,
            PodSeen::Unknown(_)
        ));
    }

    #[test]
    fn the_place_is_all_three_variables_or_none() {
        let of = |pairs: &[(&str, &str)]| {
            let map: BTreeMap<String, String> = pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect();
            PodPlace::from(move |name| map.get(name).cloned())
        };
        assert_eq!(of(&[]), Ok(None));
        assert_eq!(
            of(&[
                (POD_NAMESPACE_VARIABLE, "hub"),
                (POD_NAME_VARIABLE, "openseat-0"),
                (POD_UID_VARIABLE, "u1"),
            ]),
            Ok(Some(PodPlace {
                namespace: "hub".into(),
                name: "openseat-0".into(),
                uid: "u1".into(),
            }))
        );
        let partial = of(&[(POD_NAME_VARIABLE, "openseat-0")]).unwrap_err();
        assert!(partial.contains(POD_UID_VARIABLE), "{partial}");
        let empty = of(&[
            (POD_NAMESPACE_VARIABLE, "hub"),
            (POD_NAME_VARIABLE, "openseat-0"),
            (POD_UID_VARIABLE, " "),
        ])
        .unwrap_err();
        assert!(empty.contains(POD_UID_VARIABLE), "{empty}");
    }
}
