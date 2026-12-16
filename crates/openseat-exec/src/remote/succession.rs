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

/// How a Hub on SQLite in a pod is kept the only pod on its database
/// file (C33 (e), C81). The file's lock is the node's own and proves
/// nothing about a pod on another node, and `ReadWriteOnce` keeps a
/// second pod off the volume only on another node (C76 (6)): one pod's
/// access is a claim of `ReadWriteOncePod`, or a volume that is the pod's
/// own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StateAccess {
    /// Only this pod can mount it: what keeps it so.
    OnePod(String),
    /// Another pod could mount it: the volume, and how.
    Shared(String),
    /// Neither was shown: why.
    Unknown(String),
}

/// The access mode that lets one pod mount a claim.
pub const ONE_POD_ACCESS: &str = "ReadWriteOncePod";

/// What reads one object of the cluster by its path: `Ok(None)` when the
/// API answers that there is no such object.
pub trait HubObjects: Send + Sync + 'static {
    fn object<'a>(
        &'a self,
        target: &'a str,
    ) -> BoxFuture<'a, Result<Option<serde_json::Value>, String>>;
}

/// The volume of `pod` that holds `path`: the volume of the deepest mount
/// of a container at `path` or above it. `None` where no mount holds it
/// (the container's own file system).
fn volume_holding<'a>(pod: &'a serde_json::Value, path: &str) -> Option<&'a serde_json::Value> {
    use serde_json::Value;
    let mut best: Option<(usize, &str)> = None;
    for container in pod
        .pointer("/spec/containers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        for mount in container
            .get("volumeMounts")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let (Some(at), Some(name)) = (
                mount.get("mountPath").and_then(Value::as_str),
                mount.get("name").and_then(Value::as_str),
            ) else {
                continue;
            };
            let at = at.trim_end_matches('/');
            let below = path == at
                || path
                    .strip_prefix(at)
                    .is_some_and(|rest| rest.starts_with('/'));
            if below && best.is_none_or(|(len, _)| at.len() > len) {
                best = Some((at.len(), name));
            }
        }
    }
    let (_, name) = best?;
    pod.pointer("/spec/volumes")
        .and_then(Value::as_array)?
        .iter()
        .find(|v| v.get("name").and_then(Value::as_str) == Some(name))
}

/// The kinds of volume that are the pod's own: no other pod mounts them.
const OWN_VOLUMES: &[&str] = &["emptyDir"];

/// How the file at `path` of the Hub's own pod `own` is kept to that pod
/// (C33 (e)): by a fresh `get` of the pod, and of the claim that holds
/// the file.
pub async fn state_access(
    objects: &dyn HubObjects,
    own: &PodPlace,
    path: &std::path::Path,
) -> StateAccess {
    use serde_json::Value;
    let namespace = &own.namespace;
    let pod_named = format!("`{namespace}/{}`", own.name);
    let pod = match objects
        .object(&format!("/api/v1/namespaces/{namespace}/pods/{}", own.name))
        .await
    {
        Ok(Some(pod)) => pod,
        Ok(None) => {
            return StateAccess::Unknown(format!(
                "the cluster's API shows no pod {pod_named}, which the Hub's variables name"
            ));
        }
        Err(e) => {
            return StateAccess::Unknown(format!("the Hub's pod {pod_named} was not read: {e}"));
        }
    };
    if pod.pointer("/metadata/uid").and_then(Value::as_str) != Some(own.uid.as_str()) {
        return StateAccess::Unknown(format!(
            "the pod {pod_named} that the cluster's API shows is not this Hub's (uid {})",
            own.uid
        ));
    }
    let path = path.to_string_lossy();
    let Some(volume) = volume_holding(&pod, path.trim_end_matches('/')) else {
        return StateAccess::OnePod(format!(
            "{path} is on the container's own file system, which no other pod mounts"
        ));
    };
    let name = volume.get("name").and_then(Value::as_str).unwrap_or("");
    let claim = if let Some(claim) = volume
        .pointer("/persistentVolumeClaim/claimName")
        .and_then(Value::as_str)
    {
        claim.to_owned()
    } else if volume.get("ephemeral").is_some() {
        // The claim of a generic ephemeral volume is named after its pod.
        format!("{}-{name}", own.name)
    } else {
        let kind = volume
            .as_object()
            .and_then(|o| o.keys().find(|k| k.as_str() != "name").cloned())
            .unwrap_or_else(|| "unknown".to_owned());
        if OWN_VOLUMES.contains(&kind.as_str()) {
            return StateAccess::OnePod(format!(
                "{path} is on the volume `{name}` (`{kind}`) of the pod, which no other pod mounts"
            ));
        }
        return StateAccess::Shared(format!(
            "{path} is on the volume `{name}` of kind `{kind}`, which is no claim: other pods \
             can mount what it names"
        ));
    };
    let named = format!("`{namespace}/{claim}`");
    let object = match objects
        .object(&format!(
            "/api/v1/namespaces/{namespace}/persistentvolumeclaims/{claim}"
        ))
        .await
    {
        Ok(Some(object)) => object,
        Ok(None) => {
            return StateAccess::Unknown(format!(
                "the cluster's API shows no claim {named}, which holds {path}"
            ));
        }
        Err(e) => {
            return StateAccess::Unknown(format!(
                "the claim {named}, which holds {path}, was not read: {e}"
            ));
        }
    };
    let modes: Vec<&str> = object
        .pointer("/spec/accessModes")
        .and_then(Value::as_array)
        .map(|all| all.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if modes.is_empty() {
        return StateAccess::Unknown(format!("the claim {named} names no access mode"));
    }
    if modes.contains(&ONE_POD_ACCESS) {
        return StateAccess::OnePod(format!(
            "{path} is on the claim {named}, of access `{ONE_POD_ACCESS}`: the cluster lets \
             one pod at a time mount it"
        ));
    }
    let modes = modes
        .iter()
        .map(|m| format!("`{m}`"))
        .collect::<Vec<_>>()
        .join(", ");
    StateAccess::Shared(format!(
        "{path} is on the claim {named}, of access {modes}, not `{ONE_POD_ACCESS}`: a second \
         pod can mount it (on the same node, with `ReadWriteOnce`)"
    ))
}

impl KubeHubPods {
    /// The objects of the Hub's namespace through the API as a pod
    /// reaches it; `None` outside a cluster.
    pub fn objects_in_cluster() -> Option<Arc<dyn HubObjects>> {
        let api = crate::kubernetes::ApiConfig::in_cluster("default").ok()?;
        Some(Arc::new(KubeHubPods::new(api)))
    }
}

impl HubObjects for KubeHubPods {
    fn object<'a>(
        &'a self,
        target: &'a str,
    ) -> BoxFuture<'a, Result<Option<serde_json::Value>, String>> {
        Box::pin(async move {
            use crate::kubernetes::client::{ApiError, Refusal};
            let client = crate::kubernetes::client::ApiClient::new(self.api.clone());
            match client.get_object(target).await {
                Ok(object) => Ok(Some(object)),
                Err(ApiError::Refused {
                    refusal: Refusal::NotFound,
                    ..
                }) => Ok(None),
                Err(ApiError::Refused {
                    refusal: Refusal::Forbidden,
                    ..
                }) => Err(format!(
                    "the Hub's account may not read `{target}`: the chart gives `get` on the \
                     Hub's pods and their claims of the state directory, by name"
                )),
                Err(e) => Err(e.to_string()),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::path::Path;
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

    /// The objects of a stand-in API, by their path.
    struct Objects(BTreeMap<String, Result<Option<Value>, String>>);

    impl HubObjects for Objects {
        fn object<'a>(&'a self, target: &'a str) -> BoxFuture<'a, Result<Option<Value>, String>> {
            let answer = self.0.get(target).cloned().unwrap_or(Ok(None));
            Box::pin(async move { answer })
        }
    }

    use serde_json::{Value, json};

    const POD: &str = "/api/v1/namespaces/hub/pods/openseat-0";
    const CLAIM: &str = "/api/v1/namespaces/hub/persistentvolumeclaims/state-openseat-0";

    fn place() -> PodPlace {
        PodPlace {
            namespace: "hub".into(),
            name: "openseat-0".into(),
            uid: "u1".into(),
        }
    }

    /// The Hub's pod as the chart makes it: the state directory on the
    /// claim of the StatefulSet, the runtime directory in memory.
    fn pod(state: Value) -> Value {
        json!({
            "metadata": { "uid": "u1" },
            "spec": {
                "containers": [{
                    "name": "hub",
                    "volumeMounts": [
                        { "name": "shared", "mountPath": "/var/lib/openseat" },
                        { "name": "state", "mountPath": "/var/lib/openseat-state" },
                        { "name": "run", "mountPath": "/run/openseat" },
                    ],
                }],
                "volumes": [
                    { "name": "shared", "persistentVolumeClaim": { "claimName": "openseat-shared" } },
                    state,
                    { "name": "run", "emptyDir": { "medium": "Memory" } },
                ],
            },
        })
    }

    fn claim(modes: &[&str]) -> Value {
        json!({ "spec": { "accessModes": modes } })
    }

    fn world(pod: Value, claim: Option<Value>) -> Objects {
        let mut objects = BTreeMap::new();
        objects.insert(POD.to_owned(), Ok(Some(pod)));
        if let Some(claim) = claim {
            objects.insert(CLAIM.to_owned(), Ok(Some(claim)));
        }
        Objects(objects)
    }

    const DATABASE: &str = "/var/lib/openseat-state/hub.db";

    fn on_claim() -> Value {
        json!({ "name": "state", "persistentVolumeClaim": { "claimName": "state-openseat-0" } })
    }

    #[tokio::test]
    async fn one_pod_access_is_a_claim_of_read_write_once_pod_only() {
        let access = |pod, claim| async move {
            state_access(&world(pod, claim), &place(), Path::new(DATABASE)).await
        };
        let one = access(on_claim_pod(), Some(claim(&["ReadWriteOncePod"]))).await;
        assert!(
            matches!(&one, StateAccess::OnePod(what) if what.contains("hub/state-openseat-0")),
            "{one:?}"
        );
        // `ReadWriteOnce` keeps a pod of another node off it, not a second
        // pod of the same node (C76 (6)).
        let shared = access(on_claim_pod(), Some(claim(&["ReadWriteOnce"]))).await;
        assert!(
            matches!(&shared, StateAccess::Shared(what)
                if what.contains("ReadWriteOnce") && what.contains("hub/state-openseat-0")),
            "{shared:?}"
        );
        let many = access(on_claim_pod(), Some(claim(&["ReadWriteMany"]))).await;
        assert!(matches!(many, StateAccess::Shared(_)), "{many:?}");
        // A claim without modes, or none at all, is not known.
        let modeless = access(on_claim_pod(), Some(json!({ "spec": {} }))).await;
        assert!(matches!(modeless, StateAccess::Unknown(_)), "{modeless:?}");
        let missing = access(on_claim_pod(), None).await;
        assert!(
            matches!(&missing, StateAccess::Unknown(why) if why.contains("state-openseat-0")),
            "{missing:?}"
        );
    }

    fn on_claim_pod() -> Value {
        pod(on_claim())
    }

    #[tokio::test]
    async fn a_volume_that_is_no_claim_is_one_pods_only_when_it_is_the_pods_own() {
        let access = |state: Value| async move {
            state_access(&world(pod(state), None), &place(), Path::new(DATABASE)).await
        };
        // An `emptyDir` is the pod's own.
        let own = access(json!({ "name": "state", "emptyDir": {} })).await;
        assert!(matches!(own, StateAccess::OnePod(_)), "{own:?}");
        // A directory of the node, or a share, is not.
        let node = access(json!({ "name": "state", "hostPath": { "path": "/srv/hub" } })).await;
        assert!(
            matches!(&node, StateAccess::Shared(what) if what.contains("hostPath")),
            "{node:?}"
        );
        let share = access(json!({ "name": "state", "nfs": { "server": "s", "path": "/" } })).await;
        assert!(matches!(share, StateAccess::Shared(_)), "{share:?}");
        // A generic ephemeral volume is a claim named after the pod.
        let objects = {
            let mut world = world(
                pod(json!({ "name": "state", "ephemeral": { "volumeClaimTemplate": {} } })),
                None,
            );
            world.0.insert(
                "/api/v1/namespaces/hub/persistentvolumeclaims/openseat-0-state".to_owned(),
                Ok(Some(claim(&["ReadWriteOncePod"]))),
            );
            world
        };
        let ephemeral = state_access(&objects, &place(), Path::new(DATABASE)).await;
        assert!(matches!(ephemeral, StateAccess::OnePod(_)), "{ephemeral:?}");
    }

    #[tokio::test]
    async fn the_mount_that_holds_the_file_is_the_deepest_one() {
        // The data directory's claim is a parent of nothing here; a file
        // below the state directory is on the state claim, whatever is
        // mounted above it.
        let mut deep = pod(on_claim());
        deep["spec"]["containers"][0]["volumeMounts"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "name": "shared", "mountPath": "/var/lib" }));
        let world = world(deep, Some(claim(&["ReadWriteOncePod"])));
        let one = state_access(&world, &place(), Path::new(DATABASE)).await;
        assert!(matches!(one, StateAccess::OnePod(_)), "{one:?}");
        // `/var/lib/openseat-statefile` is not below `/var/lib/openseat-state`.
        let mut objects = world;
        objects.0.insert(
            "/api/v1/namespaces/hub/persistentvolumeclaims/openseat-shared".to_owned(),
            Ok(Some(claim(&["ReadWriteMany"]))),
        );
        let beside = state_access(
            &objects,
            &place(),
            Path::new("/var/lib/openseat-statefile/hub.db"),
        )
        .await;
        assert!(
            matches!(&beside, StateAccess::Shared(what) if what.contains("openseat-shared")),
            "{beside:?}"
        );
    }

    #[tokio::test]
    async fn the_own_pod_must_be_found_with_its_uid() {
        let gone = Objects(BTreeMap::new());
        let why = state_access(&gone, &place(), Path::new(DATABASE)).await;
        assert!(matches!(why, StateAccess::Unknown(_)), "{why:?}");
        let mut other = pod(on_claim());
        other["metadata"]["uid"] = json!("u2");
        let other = state_access(
            &world(other, Some(claim(&["ReadWriteOncePod"]))),
            &place(),
            Path::new(DATABASE),
        )
        .await;
        assert!(matches!(other, StateAccess::Unknown(_)), "{other:?}");
        let mut refused = BTreeMap::new();
        refused.insert(POD.to_owned(), Err("forbidden".to_owned()));
        let refused = state_access(&Objects(refused), &place(), Path::new(DATABASE)).await;
        assert!(
            matches!(&refused, StateAccess::Unknown(why) if why.contains("forbidden")),
            "{refused:?}"
        );
    }
}
