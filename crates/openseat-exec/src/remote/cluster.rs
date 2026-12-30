//! The cluster, as the remote kind sees it: the pods it makes, finds and
//! deletes (§6). The Kubernetes client (6.1-C) and the host-pod kind of the
//! tests implement it; the state machine does not know which it has.

use crate::backend::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

/// The label with the installation's id.
pub const LABEL_INSTALLATION: &str = "openseat.io/installation";
/// The label with the backend's name.
pub const LABEL_BACKEND: &str = "openseat.io/backend";
/// The label with the instance's id.
pub const LABEL_INSTANCE: &str = "openseat.io/instance";
/// The label with the holder's lasting name (a hint, never a proof, C32).
pub const LABEL_OWNER: &str = "openseat.io/owner";

/// The parts of a pod the Hub plans and compares after admission (C28).
/// The cluster's own additions (annotations, defaulted fields) are not here.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PodShape {
    /// Names of the containers, init and ephemeral ones too: an added one
    /// is a difference.
    pub containers: Vec<String>,
    pub volumes: Vec<String>,
    /// The user id the containers run as.
    pub uid: u32,
    /// Anything else the plan fixes (images by digest, the security
    /// context, the mounts), as names and values.
    pub fixed: BTreeMap<String, String>,
}

/// What the report of the agent must say (C28, C55): the pod's own account
/// of what it runs as and what it mounts, compared before anything secret
/// is sent.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Expected {
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub architecture: Option<String>,
    pub readonly_root: Option<bool>,
    pub no_new_privs: Option<bool>,
    pub cap_eff: Option<String>,
    /// The AppArmor label the agent must report (C49 (5)). For a
    /// `Localhost` profile, its name; for the runtime's default, the label
    /// the establish probe recorded on the backend.
    pub apparmor: Option<String>,
    /// Whether the label stacked with `unconfined`
    /// (`<label>//&unconfined`) is the same profile: so it is for a
    /// `Localhost` profile, and never for a recorded label, which every
    /// later pod must report exactly.
    pub apparmor_stacked: bool,
    /// The mode the agent must report beside the label (`enforce`).
    pub apparmor_mode: Option<String>,
    /// The application image's id, as the image's check pod recorded it
    /// (C58): the pod's status must name the same, or the image changed.
    pub image_id: Option<String>,
    /// The digests that name that image (`sha256:` and 64 hexadecimal
    /// digits): the listed reference's own, an index's or a platform
    /// manifest's, and the one the check pod's `imageID` named beside the
    /// id. A started pod whose status names the image by a tag is the
    /// examined image when its `imageID` names one of them (C58, the
    /// recorded `container-status-image-cases-recorded.json`).
    pub image_digests: Vec<String>,
    /// The mounts the report must list, each with its owner, group and
    /// mode; `None` leaves the mounts unchecked.
    pub mounts: Option<Vec<ExpectedMount>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpectedMount {
    pub path: String,
    pub owner_uid: u32,
    pub owner_gid: u32,
    pub mode: u32,
}

/// What is kept of a pod from before it is made (C28, §6): the pod as it
/// is sent to the cluster, and what its agent must report. It is written
/// in the instance's row with the row itself, and every answer of the
/// cluster for the pod, and every report of its agent, is compared with
/// it for as long as the pod lives: at the create call, while the pod is
/// waited for, before the environment, and at every later connection, by
/// the Hub that made the pod and by any that finds it again. Settings
/// that change later (the agent's image, a size, the AppArmor profile,
/// the base definition) apply to pods made from then on and make no pod
/// that runs differ. The agent's `--authority` arguments in it are those
/// of the pod's creation; what the agent trusts now is in its `report`
/// and is compared with the Hub's set apart from this (C51).
///
/// Nothing in it is secret: the environment is never part of a pod.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sent {
    /// The pod as [`Cluster::planned`] gave it and [`Cluster::create`]
    /// sent it.
    pub pod: Value,
    #[serde(default)]
    pub expected: Expected,
    /// Whether the pod's agent must bind its one-time value to its key at
    /// first contact (C86). Every pod a Hub of 6.4-C or later makes is
    /// recorded with it; the record of a pod made before has none, and
    /// only such a pod's agent, built before 6.4-C, is accepted without a
    /// binding, and only by a Hub inside the cluster
    /// ([`crate::remote::machine::accepts_unbound`]).
    #[serde(default)]
    pub binds: bool,
}

/// The most text a row keeps of what was sent: the largest pod the Hub
/// asks for (§2 "Sizes") and, beside it, what its agent must report.
pub const SENT_MAX_BYTES: usize = crate::kubernetes::pod::POD_MAX_BYTES + 64 * 1024;

impl Sent {
    /// The text a row holds: JSON, with every object's names in order.
    /// `Err` when it cannot be written or is larger than
    /// [`SENT_MAX_BYTES`]: such a pod is not made, since its row could
    /// not say what was sent.
    pub fn to_text(&self) -> Result<String, String> {
        let text = serde_json::to_string(self)
            .map_err(|e| format!("the pod that would be sent cannot be recorded: {e}"))?;
        if text.len() > SENT_MAX_BYTES {
            return Err(format!(
                "the pod that would be sent is {} bytes with what its agent must report; a \
                 row keeps at most {SENT_MAX_BYTES}",
                text.len()
            ));
        }
        Ok(text)
    }

    /// The record of a row. `Err` says why there is none to compare
    /// with: such a pod is not accepted.
    pub fn of_row(text: Option<&str>) -> Result<Sent, String> {
        let text = text.ok_or("its row holds no record of the pod that was sent")?;
        serde_json::from_str(text)
            .map_err(|e| format!("its row's record of the pod that was sent cannot be read: {e}"))
    }
}

/// Everything the Hub asks of the cluster for one pod.
#[derive(Clone, Debug)]
pub struct PodPlan {
    /// The pod's name, which follows from the instance's id.
    pub name: String,
    pub instance_id: String,
    pub labels: BTreeMap<String, String>,
    /// The agent's start arguments (§2, §4): none is secret.
    pub nonce: String,
    pub installation: String,
    pub authorities: Vec<String>,
    pub uid: u32,
    /// What the application runs, as the launcher is given it.
    pub command: Vec<String>,
    pub workdir: PathBuf,
    /// The application's Unix socket, the agent's socket for the launcher,
    /// the pod's runtime directory and the log's directory, where the pod
    /// has them.
    pub app_socket: PathBuf,
    /// The Hub socket the agent offers the application, in the shared
    /// directory (C22, piece 6.2-B): an instance's whose unit was given a
    /// relayed place; `None` for every other pod.
    pub hub_socket: Option<PathBuf>,
    pub run_dir: PathBuf,
    pub log_dir: PathBuf,
    pub shape: PodShape,
    pub expected: Expected,
    /// What a cluster of real pods must know beside the above (6.1-C): the
    /// image, the sizes and the directories of the volume. The host-pod
    /// kind of the tests has none.
    pub content: Option<Arc<crate::kubernetes::Content>>,
}

/// What a container ended with, from the pod's status (C31).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Terminated {
    pub code: i64,
    /// The cluster's reason (`Completed`, `Error`, `OOMKilled`, ...).
    pub reason: String,
    pub finished_ms: i64,
}

/// A pod as the cluster answers for it.
#[derive(Clone, Debug)]
pub struct Pod {
    pub name: String,
    pub uid: String,
    pub labels: BTreeMap<String, String>,
    pub created_ms: i64,
    /// The pod's own address, once the cluster reports one.
    pub address: Option<SocketAddr>,
    /// Whether the agent's container runs.
    pub agent_running: bool,
    /// The application container's end, once it has ended.
    pub terminated: Option<Terminated>,
    /// When the application's container started, as the cluster reports
    /// it (`startedAt` of its running or terminated state): a run's time
    /// limit is counted from it on the Hub's clock (C31).
    pub app_started_ms: Option<i64>,
    /// The pod as admitted.
    pub shape: PodShape,
    /// Why the cluster has not started it, if it says (a pending pod).
    pub waiting: Option<Waiting>,
    /// The node it was placed on, once it is.
    pub node: Option<String>,
    /// The application image's id as the node reports it (C58): the
    /// `image` field of the container's status, never `imageID`.
    pub image_id: Option<String>,
    /// The same field when a started container's status carries a tag
    /// and no id: the node holds the image under that tag as well. No id
    /// follows from it ([`named_otherwise`]); it is kept to say why.
    pub image_tag: Option<String>,
    /// The `imageID` field of a started application container's status
    /// (`<repository>@sha256:<digest>`): a manifest's or an index's digest,
    /// never the id. Compared only with the digests of
    /// [`Expected::image_digests`], when the status names a tag.
    pub image_digest_ref: Option<String>,
    /// Why the cluster ended the pod as a whole, or will never run it.
    pub failure: Option<PodFailure>,
    /// Whether the cluster is deleting it.
    pub deleting: bool,
    /// The object as the cluster answered it, where the cluster has
    /// objects: what [`Cluster::differences`] compares (C28).
    pub object: Option<Arc<serde_json::Value>>,
}

/// Why the cluster ended a pod as a whole, or will never run it (§6).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PodFailure {
    /// To free a node or for the node's sake: `backend.pod_evicted`.
    Evicted(String),
    /// For exceeding its own memory or storage: the instance's own fault,
    /// as on other backends.
    OverOwnLimit(String),
    /// The node cannot run it as planned (the AppArmor profile is not
    /// loaded there): `backend.runtime_unavailable`. The text names the
    /// node.
    Runtime(String),
    /// Anything else the cluster says.
    Other(String),
}

impl PodFailure {
    pub fn detail(&self) -> &str {
        match self {
            PodFailure::Evicted(m)
            | PodFailure::OverOwnLimit(m)
            | PodFailure::Runtime(m)
            | PodFailure::Other(m) => m,
        }
    }
}

/// Why a pod waits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Waiting {
    /// It cannot be placed.
    Unschedulable(String),
    /// Its image cannot be pulled.
    ImagePull(String),
    /// Its AppArmor profile is not on the node.
    Runtime(String),
    /// A directory of the volume cannot be mounted.
    Volume(String),
}

/// The pods that carry the Hub's labels. `complete` is false for a list
/// that was cut or failed: nothing is concluded from it (C35).
#[derive(Clone, Debug)]
pub struct PodList {
    pub pods: Vec<Pod>,
    pub complete: bool,
}

/// What the cluster answers when it does not give a pod.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClusterError {
    /// It refused the pod (admission, rights).
    Refused(String),
    /// A pod of that name exists.
    Exists,
    /// The API does not answer, or answered in a way that settles nothing.
    Unavailable(String),
    /// A pod's UID was not the one asked for.
    Changed,
    /// The namespace's quota has no room for the pod.
    Quota(String),
    /// The cluster's API refused this Hub for an epoch below the floor
    /// (6.4-J, C96 (3)): another Hub has started since, and this one is
    /// behind. The machine stands down.
    Fenced(String),
}

impl std::fmt::Display for ClusterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClusterError::Refused(m) => write!(f, "the cluster refused: {m}"),
            ClusterError::Exists => f.write_str("a pod of that name exists"),
            ClusterError::Unavailable(m) => write!(f, "the cluster does not answer: {m}"),
            ClusterError::Changed => f.write_str("the pod is not the one asked for"),
            ClusterError::Quota(m) => write!(f, "the cluster's quota has no room: {m}"),
            ClusterError::Fenced(m) => write!(f, "the cluster's fence refused this Hub: {m}"),
        }
    }
}

impl std::error::Error for ClusterError {}

/// The operations the kind needs. A pod is looked for by its name; a delete
/// carries the UID it expects (a precondition).
pub trait Cluster: Send + Sync + 'static {
    /// The pod as it will be sent for a plan: what the instance's row
    /// keeps ([`Sent`]) before anything is asked of the cluster. A plan
    /// that cannot become a pod is `Refused`. A cluster that keeps
    /// objects gives the object; the others give the shape.
    fn planned(&self, plan: &PodPlan) -> Result<Value, ClusterError> {
        serde_json::to_value(&plan.shape).map_err(|e| ClusterError::Refused(e.to_string()))
    }
    /// Makes the pod and answers it as admitted. `sent` is what
    /// [`Cluster::planned`] gave for the plan, and is what is sent.
    fn create<'a>(
        &'a self,
        plan: &'a PodPlan,
        sent: &'a Value,
    ) -> BoxFuture<'a, Result<Pod, ClusterError>>;
    fn get<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<Option<Pod>, ClusterError>>;
    /// The pods with the labels of this installation and backend.
    fn list<'a>(
        &'a self,
        installation: &'a str,
        backend: &'a str,
    ) -> BoxFuture<'a, Result<PodList, ClusterError>>;
    /// Deletes the pod when its UID is `uid`; a pod that is not there is
    /// deleted already.
    fn delete<'a>(
        &'a self,
        name: &'a str,
        uid: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), ClusterError>>;
    /// The Hub starts, or its start is over: a cluster that is asked over
    /// a network does not wait for each request of a start once one could
    /// not reach it.
    fn starting(&self, _starting: bool) {}
    /// The epoch this process has computed (C32): a cluster that stamps
    /// its pods with it (6.4-J, C96 (3)) takes it here.
    fn epoch_known(&self, _epoch: i64) {}
    /// Whether the cluster has the fence at its API configured for this
    /// backend.
    fn fence_on(&self) -> bool {
        false
    }
    /// The floor of the fence at the API (C96 (3)): `None` where there is
    /// none.
    fn floor(&self) -> BoxFuture<'_, Result<Option<i64>, ClusterError>> {
        Box::pin(async { Ok(None) })
    }
    /// Raises the floor to `epoch` where the cluster has one, never
    /// lowers it; answers the floor as it is.
    fn raise_floor(&self, epoch: i64) -> BoxFuture<'_, Result<Option<i64>, ClusterError>> {
        let _ = epoch;
        Box::pin(async { Ok(None) })
    }
    /// Claims the pod for this Hub's epoch (C96 (3)): the epoch annotation
    /// and a new `resourceVersion`, which the API judges against the
    /// floor. A pod that is not there or not `uid` is not claimed and is
    /// no error. A cluster without the fence claims nothing.
    fn claim<'a>(
        &'a self,
        name: &'a str,
        uid: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), ClusterError>> {
        let _ = (name, uid);
        Box::pin(async { Ok(()) })
    }
    /// C28: every field in which the pod differs from the one that was
    /// sent, by name; none when it is as sent. `sent` is what
    /// [`Cluster::planned`] gave when the pod was made, from the
    /// instance's row. A cluster that keeps objects compares the object;
    /// the others compare the shape.
    fn differences(&self, sent: &Value, pod: &Pod) -> Vec<String> {
        match PodShape::deserialize(sent) {
            Ok(shape) if shape == pod.shape => Vec::new(),
            Ok(_) => vec!["the pod's containers, volumes or user".to_owned()],
            Err(e) => vec![format!("the pod that was sent cannot be read: {e}")],
        }
    }
}

impl Expected {
    /// C49 (5): whether a reported label and mode are the expected ones.
    /// `Err` says what was reported instead.
    pub fn apparmor_is(&self, label: Option<&str>, mode: Option<&str>) -> Result<(), String> {
        let Some(want) = &self.apparmor else {
            return Ok(());
        };
        let label = label.unwrap_or("");
        let same = label == want
            || (self.apparmor_stacked
                && label
                    .strip_suffix(APPARMOR_STACKED)
                    .is_some_and(|l| l == want));
        if !same {
            return Err(format!(
                "the AppArmor label `{}` and not `{want}`",
                brief_label(label)
            ));
        }
        match &self.apparmor_mode {
            Some(m) if mode.unwrap_or("") != m => Err(format!(
                "the AppArmor mode `{}` and not `{m}`",
                brief_label(mode.unwrap_or(""))
            )),
            _ => Ok(()),
        }
    }

    /// C58, at a start, before the environment is sent: what the pod's
    /// status says of the image its application runs. The id in `image`
    /// is the examined one or another; a tag in `image` is the examined
    /// image when `imageID` names one of [`Self::image_digests`], and is
    /// refused, with the tag named as the cause, when it does not.
    pub fn image_at_start(&self, pod: &Pod) -> ImageSeen {
        let Some(want) = &self.image_id else {
            return ImageSeen::Same;
        };
        if let Some(seen) = by_id(want, pod) {
            return seen;
        }
        let Some(tag) = &pod.image_tag else {
            return ImageSeen::Unnamed;
        };
        let named = pod.image_digest_ref.as_deref().and_then(digest_of);
        if named.is_some_and(|d| self.image_digests.iter().any(|k| k == d)) {
            return ImageSeen::ByTag(by_tag_warning(tag, want));
        }
        // The cause first: a reason's detail is cut at 300 characters.
        ImageSeen::Changed(format!(
            "the node names the image by a tag, `{}`, and the status's `imageID` names none of \
             the digests the image was examined by ({}): `{}`. {}",
            brief_label(tag),
            if self.image_digests.is_empty() {
                "none recorded".to_owned()
            } else {
                self.image_digests.join(", ")
            },
            pod.image_digest_ref
                .as_deref()
                .map_or_else(|| "none".to_owned(), brief_label),
            named_otherwise(tag).unwrap_or_default()
        ))
    }

    /// C58, at a reconnection and every later look at a running pod whose
    /// spec still names the image it was sent with by digest (the caller
    /// compared it, C28): an id in `image` is the examined one or another;
    /// a tag there is no other image. The node came to hold a tag of the
    /// image since (another pod pulled it), and a container that runs does
    /// not change its image: it is kept, with a warning to show.
    pub fn image_running(&self, pod: &Pod) -> ImageSeen {
        let Some(want) = &self.image_id else {
            return ImageSeen::Same;
        };
        if let Some(seen) = by_id(want, pod) {
            return seen;
        }
        match &pod.image_tag {
            Some(tag) => ImageSeen::ByTag(by_tag_warning(tag, want)),
            None => ImageSeen::Unnamed,
        }
    }
}

/// What a pod's status says of its application's image, against the
/// image that was examined (C58).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImageSeen {
    /// The examined image, by its id.
    Same,
    /// The examined image, which the node names by a tag: the pod is kept
    /// and this warning is shown.
    ByTag(String),
    /// Another image, or one that cannot be shown to be the examined one:
    /// `backend.image_changed`, with this detail.
    Changed(String),
    /// The status names no image yet.
    Unnamed,
}

fn by_id(want: &str, pod: &Pod) -> Option<ImageSeen> {
    let id = pod.image_id.as_deref()?;
    Some(if id == want {
        ImageSeen::Same
    } else {
        ImageSeen::Changed(format!(
            "the node reports the image `{}`, and the image that was examined is `{want}`",
            brief_label(id)
        ))
    })
}

fn by_tag_warning(tag: &str, want: &str) -> String {
    format!(
        "the node names the image by a tag, `{}`; the pod still runs the image sent by digest \
         (examined as `{want}`). Another pod pulled that tag, or it was imported with it (C58)",
        brief_label(tag)
    )
}

/// The digest of a reference by digest (`<repository>@sha256:<64 hex>`),
/// `sha256:` included; `None` for any other form.
pub fn digest_of(reference: &str) -> Option<&str> {
    let (_, digest) = reference.rsplit_once('@')?;
    is_image_id(digest).then_some(digest)
}

/// Whether a status's `image` field is an image's id (C58): `sha256:`
/// and 64 hexadecimal digits.
pub fn is_image_id(field: &str) -> bool {
    field
        .strip_prefix("sha256:")
        .is_some_and(|hex| hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Why a status's `image` field is not an image's id, with what to do
/// about it; `None` for an id.
///
/// What a cluster showed (k3s 1.37, containerd 2.3; the recorded
/// `container-status-image-cases-recorded.json`): the field is the
/// image's config digest whenever the node holds no tag of the image,
/// whatever digest the pod named, and a tag whenever the node holds one,
/// also one that another pod pulled. `imageID` beside it is a manifest's
/// or an index's digest and depends on what the node pulled first, so no
/// id is derived from it: the image is refused, and the cause is named.
pub fn named_otherwise(field: &str) -> Option<String> {
    if is_image_id(field) {
        return None;
    }
    let shown = brief_label(field);
    Some(if field.contains('@') || !field.contains([':', '/']) {
        format!(
            "the node reports the image as `{shown}`, which is not an image id (`sha256:` and \
             64 hexadecimal digits): this container runtime is not supported"
        )
    } else {
        format!(
            "the node names the image by a tag, `{shown}`, and not by its id: it holds the \
             image under that tag as well as by the digest the pod named, and a pod's status \
             then carries the tag. An image is examined only as it is listed and run, by its \
             digest (C58): list it in `[[images]]` by its digest, have no pod of the cluster \
             pull it by a tag, and import it into a node untagged (`build-images.sh \
             --import-k3s` and `tests/cluster/kubernetes/import-image.sh` do), or remove the \
             tag from the node (`ctr --namespace k8s.io images rm {shown}` with containerd)"
        )
    })
}

/// What AppArmor appends to a label that is stacked with `unconfined`.
pub const APPARMOR_STACKED: &str = "//&unconfined";

/// A label as the agent reported it, for a reason's detail: at most 128
/// characters, none of them a control character.
fn brief_label(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).take(128).collect()
}

/// The pod's name for an instance.
pub fn pod_name(instance_id: &str) -> String {
    format!("openseat-pod-{instance_id}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_was_sent_is_kept_as_text_up_to_a_size_and_read_back_the_same() {
        let sent = Sent {
            pod: serde_json::json!({"metadata": {"name": "openseat-pod-x"}}),
            expected: Expected {
                uid: Some(100_000),
                ..Expected::default()
            },
            binds: true,
        };
        let text = sent.to_text().unwrap();
        assert_eq!(Sent::of_row(Some(&text)).unwrap(), sent);
        // [6.4-C] The record of a pod made before the binding has no
        // `binds`, and reads as made before it (C86).
        let older = serde_json::json!({"pod": {}, "expected": {}}).to_string();
        assert!(!Sent::of_row(Some(&older)).unwrap().binds);
        // One byte more than a row keeps is refused, and says both sizes.
        let large = Sent {
            pod: serde_json::json!({"spec": "x".repeat(SENT_MAX_BYTES)}),
            expected: Expected::default(),
            binds: true,
        };
        let why = large.to_text().unwrap_err();
        assert!(why.contains(&SENT_MAX_BYTES.to_string()), "{why}");
        assert!(Sent::of_row(None).is_err());
        assert!(Sent::of_row(Some("not JSON")).is_err());
    }
}
