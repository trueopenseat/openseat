//! What the cluster's answers mean (design §6): a pod object as the
//! [`Pod`] the machine reads, why a pod waits or was ended, the events of
//! a pod, and each refusal of the API as its reason.
//!
//! The reasons themselves are the machine's
//! ([`reason`](crate::remote::machine::reason)); this piece owns which
//! answer of the API gives which.

use super::client::{ApiError, Refusal};
use crate::remote::cluster::{
    ClusterError, Pod, PodFailure, PodList, PodShape, Terminated, Waiting,
};
use crate::remote::machine::reason;
use serde_json::Value;
use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use super::pod::{CONTAINER_AGENT, CONTAINER_APP};

/// Milliseconds since 1970 of a time as the API writes it
/// (`2026-01-02T03:04:05Z`, with or without a fraction of a second).
pub fn time_ms(text: &str) -> Option<i64> {
    let text = text.strip_suffix('Z')?;
    let (date, clock) = text.split_once('T')?;
    let mut d = date.splitn(3, '-');
    let year: i64 = d.next()?.parse().ok()?;
    let month: i64 = d.next()?.parse().ok()?;
    let day: i64 = d.next()?.parse().ok()?;
    let (clock, fraction) = clock.split_once('.').unwrap_or((clock, ""));
    let mut c = clock.splitn(3, ':');
    let hour: i64 = c.next()?.parse().ok()?;
    let minute: i64 = c.next()?.parse().ok()?;
    let second: i64 = c.next()?.parse().ok()?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..24).contains(&hour)
        || !(0..60).contains(&minute)
        || !(0..=60).contains(&second)
        || !(1970..=9999).contains(&year)
        || !fraction.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let millis: i64 = format!("{fraction:0<3}").get(..3)?.parse().ok()?;
    // Days since 1970-01-01 of a date of the Gregorian calendar.
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let year_of_era = y.rem_euclid(400);
    let shifted = (month + 9) % 12;
    let day_of_year = (153 * shifted + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    Some(((days * 24 + hour) * 60 + minute) * 60_000 + second * 1000 + millis)
}

fn text<'a>(value: &'a Value, pointer: &str) -> Option<&'a str> {
    value.pointer(pointer).and_then(Value::as_str)
}

fn members<'a>(value: &'a Value, pointer: &str) -> impl Iterator<Item = &'a Value> {
    value
        .pointer(pointer)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

fn names(value: &Value, pointer: &str) -> Vec<String> {
    members(value, pointer)
        .map(|m| text(m, "/name").unwrap_or("").to_owned())
        .collect()
}

/// The phrases with which a kubelet or a runtime refuses an AppArmor
/// profile, in lower case:
///
/// * the kubelet's admission: `Cannot enforce AppArmor: profile "x" is not
///   loaded`;
/// * containerd: `failed to generate apparmor spec opts: apparmor profile
///   not found x`;
/// * CRI-O and the OCI runtimes: `apparmor profile x ...`, `apparmor
///   failed to apply profile`, `AppArmor is not enabled on this host`.
///
/// The bare word is not enough: an image may be named `apparmor-tools`,
/// and the text of its failed pull then holds the word. Every phrase here
/// has a space in it, which an image's reference cannot have.
const APPARMOR_PHRASES: [&str; 5] = [
    "cannot enforce apparmor",
    "apparmor profile",
    "apparmor spec",
    "apparmor failed",
    "apparmor is not",
];

fn mentions_apparmor(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    APPARMOR_PHRASES.iter().any(|p| lower.contains(p))
}

/// Whether an event's message is about an image that was not pulled, in
/// the kubelet's words (U-E8): `Failed to pull image "x": ...`, `Error:
/// ErrImagePull`, `Error: ImagePullBackOff`, `Back-off pulling image "x"`.
fn mentions_pull(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("failed to pull image")
        || lower.contains("pulling image")
        || lower.contains("errimagepull")
        || lower.contains("imagepullbackoff")
        || lower.contains("errimageneverpull")
        || lower.contains("invalidimagename")
}

/// The kubelet's or the runtime's refusal of the pod's AppArmor profile,
/// as the text the instance fails with (C49): it names the node and the
/// profile.
fn apparmor_refusal(object: &Value, message: &str) -> String {
    let node = text(object, "/spec/nodeName").unwrap_or("unknown");
    let profile = text(
        object,
        "/spec/securityContext/appArmorProfile/localhostProfile",
    )
    .unwrap_or("the runtime's default");
    format!("node {node} cannot run the pod under the AppArmor profile {profile}: {message}")
}

/// Image pulls that failed, as a container's waiting reason names them
/// (U-E8).
const PULL_REASONS: [&str; 6] = [
    "ErrImagePull",
    "ImagePullBackOff",
    "InvalidImageName",
    "ErrImageNeverPull",
    "ImageInspectError",
    "RegistryUnavailable",
];

/// A container the runtime could not make or start.
const CREATE_REASONS: [&str; 3] = [
    "CreateContainerError",
    "CreateContainerConfigError",
    "RunContainerError",
];

/// Why a pod that is not running waits, from its own status.
pub fn waiting_of(object: &Value) -> Option<Waiting> {
    for condition in members(object, "/status/conditions") {
        if text(condition, "/type") == Some("PodScheduled")
            && text(condition, "/status") == Some("False")
            && text(condition, "/reason") == Some("Unschedulable")
        {
            return Some(Waiting::Unschedulable(
                text(condition, "/message")
                    .unwrap_or("no node can take the pod")
                    .to_owned(),
            ));
        }
    }
    for list in ["/status/initContainerStatuses", "/status/containerStatuses"] {
        for status in members(object, list) {
            let name = text(status, "/name").unwrap_or("");
            let Some(why) = text(status, "/state/waiting/reason") else {
                continue;
            };
            let message = text(status, "/state/waiting/message").unwrap_or(why);
            if PULL_REASONS.contains(&why) {
                return Some(Waiting::ImagePull(format!("container {name}: {message}")));
            }
            if CREATE_REASONS.contains(&why) {
                return Some(waiting_of_message(object, message));
            }
        }
    }
    None
}

/// A runtime's or a kubelet's message about a container it cannot make.
fn waiting_of_message(object: &Value, message: &str) -> Waiting {
    if mentions_apparmor(message) {
        Waiting::Runtime(apparmor_refusal(object, message))
    } else if message.contains("subPath") || message.contains("MountVolume") {
        Waiting::Volume(message.to_owned())
    } else {
        let node = text(object, "/spec/nodeName").unwrap_or("unknown");
        Waiting::Runtime(format!("node {node}: {message}"))
    }
}

/// Why the cluster ended the pod as a whole, or will never run it.
pub fn failure_of(object: &Value) -> Option<PodFailure> {
    let why = text(object, "/status/reason").unwrap_or("");
    let message = text(object, "/status/message").unwrap_or("");
    let say = || {
        if message.is_empty() {
            why.to_owned()
        } else {
            format!("{why}: {message}")
        }
    };
    if why == "AppArmor"
        || (text(object, "/status/phase") == Some("Failed") && mentions_apparmor(message))
    {
        return Some(PodFailure::Runtime(apparmor_refusal(object, message)));
    }
    if why == "Evicted" {
        // The kubelet evicts for the node's sake ("The node was low on
        // resource: ...") and for the pod's own excess ("... exceeds the
        // limit", "exceeded its local ephemeral storage limit"). The
        // node's case is looked for first: its text goes on to name a
        // container and what it used, and may say that this "exceeds its
        // request", which is no excess over a limit.
        return Some(
            if message.contains("The node was low on resource")
                || message.contains("The node had condition")
            {
                PodFailure::Evicted(say())
            } else if message.contains("exceed") {
                PodFailure::OverOwnLimit(say())
            } else {
                PodFailure::Evicted(say())
            },
        );
    }
    if matches!(
        why,
        "Preempting" | "Shutdown" | "Terminated" | "NodeLost" | "NodeAffinity"
    ) || why.starts_with("OutOf")
    {
        return Some(PodFailure::Evicted(say()));
    }
    for condition in members(object, "/status/conditions") {
        if text(condition, "/type") == Some("DisruptionTarget")
            && text(condition, "/status") == Some("True")
        {
            let reason = text(condition, "/reason").unwrap_or("DisruptionTarget");
            let message = text(condition, "/message").unwrap_or("");
            return Some(PodFailure::Evicted(format!("{reason}: {message}")));
        }
    }
    if !why.is_empty() && text(object, "/status/phase") == Some("Failed") {
        return Some(PodFailure::Other(say()));
    }
    // The first container did not finish: nothing else of the pod starts.
    for status in members(object, "/status/initContainerStatuses") {
        let Some(code) = status
            .pointer("/state/terminated/exitCode")
            .and_then(Value::as_i64)
        else {
            continue;
        };
        if code != 0 {
            let name = text(status, "/name").unwrap_or("");
            let why = text(status, "/state/terminated/reason").unwrap_or("");
            let message = text(status, "/state/terminated/message").unwrap_or("");
            if mentions_apparmor(message) {
                return Some(PodFailure::Runtime(apparmor_refusal(object, message)));
            }
            return Some(PodFailure::Other(format!(
                "the first container ({name}) ended with {code}: {why} {message}"
            )));
        }
    }
    // A container the runtime could not start is reported as terminated.
    for status in members(object, "/status/containerStatuses") {
        let why = text(status, "/state/terminated/reason").unwrap_or("");
        let message = text(status, "/state/terminated/message").unwrap_or("");
        if matches!(why, "StartError" | "ContainerCannotRun") && mentions_apparmor(message) {
            return Some(PodFailure::Runtime(apparmor_refusal(object, message)));
        }
    }
    None
}

/// A pod object as the machine reads it. `None` for an object without a
/// name or a UID: not a pod the cluster holds.
pub fn pod_of(object: &Value, agent_port: u16) -> Option<Pod> {
    let name = text(object, "/metadata/name")?.to_owned();
    let uid = text(object, "/metadata/uid")?.to_owned();
    if name.is_empty() || uid.is_empty() {
        return None;
    }
    let labels: BTreeMap<String, String> = object
        .pointer("/metadata/labels")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
                .collect()
        })
        .unwrap_or_default();
    let status_of = |container: &str| {
        members(object, "/status/containerStatuses").find(|s| text(s, "/name") == Some(container))
    };
    let app = status_of(CONTAINER_APP);
    let terminated = app
        .and_then(|s| s.pointer("/state/terminated"))
        .filter(|t| t.is_object())
        .map(|t| Terminated {
            code: t.get("exitCode").and_then(Value::as_i64).unwrap_or(-1),
            reason: text(t, "/reason").unwrap_or("").to_owned(),
            finished_ms: text(t, "/finishedAt").and_then(time_ms).unwrap_or(0),
        });
    let app_started_ms = app
        .and_then(|s| {
            text(s, "/state/running/startedAt").or_else(|| text(s, "/state/terminated/startedAt"))
        })
        .and_then(time_ms);
    let image_id = app
        .and_then(|s| text(s, "/image"))
        .filter(|id| {
            id.strip_prefix("sha256:")
                .is_some_and(|hex| hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
        })
        .map(str::to_owned);
    // A container that has not started carries the reference the pod
    // named; one that has, what the runtime calls the image.
    let started = app.is_some_and(|s| {
        s.pointer("/state/running").is_some_and(Value::is_object)
            || s.pointer("/state/terminated").is_some_and(Value::is_object)
    });
    let image_tag = app
        .and_then(|s| text(s, "/image"))
        .filter(|field| started && image_id.is_none() && !field.is_empty() && !field.contains('@'))
        .map(|field| {
            field
                .chars()
                .filter(|c| !c.is_control())
                .take(200)
                .collect()
        });
    let image_digest_ref = app
        .and_then(|s| text(s, "/imageID"))
        .filter(|field| started && field.contains('@'))
        .map(|field| {
            field
                .chars()
                .filter(|c| !c.is_control())
                .take(300)
                .collect()
        });
    let mut containers = names(object, "/spec/initContainers");
    containers.extend(names(object, "/spec/containers"));
    containers.extend(names(object, "/spec/ephemeralContainers"));
    let uid_number = object
        .pointer("/spec/securityContext/runAsUser")
        .and_then(Value::as_u64)
        .and_then(|u| u32::try_from(u).ok())
        .unwrap_or(0);
    Some(Pod {
        name,
        uid,
        labels,
        created_ms: text(object, "/metadata/creationTimestamp")
            .and_then(time_ms)
            .unwrap_or(0),
        address: text(object, "/status/podIP")
            .and_then(|ip| ip.parse::<IpAddr>().ok())
            .map(|ip| SocketAddr::new(ip, agent_port)),
        agent_running: status_of(CONTAINER_AGENT)
            .is_some_and(|s| s.pointer("/state/running").is_some_and(Value::is_object)),
        terminated,
        app_started_ms,
        shape: PodShape {
            containers,
            volumes: names(object, "/spec/volumes"),
            uid: uid_number,
            fixed: BTreeMap::new(),
        },
        waiting: waiting_of(object),
        node: text(object, "/spec/nodeName").map(str::to_owned),
        image_id,
        image_tag,
        image_digest_ref,
        failure: failure_of(object),
        deleting: object
            .pointer("/metadata/deletionTimestamp")
            .is_some_and(|v| !v.is_null()),
        object: Some(Arc::new(object.clone())),
    })
}

/// One event of a pod: why it did not start, in the cluster's words.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PodEvent {
    /// `Normal` or `Warning`.
    pub class: String,
    pub reason: String,
    pub message: String,
    pub count: i64,
    pub last_ms: i64,
}

/// Whether the pod's object states the user id its containers run as,
/// at the level of the pod. One that does not is read with the id 0 in
/// its shape, which says nothing of the id it runs as. A pod with no
/// object (the tests' host processes) is as it was planned.
pub fn states_uid(pod: &Pod) -> bool {
    pod.object.as_deref().is_none_or(|object| {
        object
            .pointer("/spec/securityContext/runAsUser")
            .and_then(Value::as_u64)
            .is_some_and(|uid| u32::try_from(uid).is_ok())
    })
}

/// C18: whether a list of the backend's pods shows that no pod runs as
/// `uid`. A list that is not complete, or that holds a pod that does
/// not state its user id, does not answer the question: the error says
/// why.
pub fn uid_shown_unused(listed: &PodList, uid: u32) -> Result<bool, &'static str> {
    if !listed.complete {
        return Err("the cluster's list of pods is not complete: no user id is shown unused by it");
    }
    if !listed.pods.iter().all(states_uid) {
        return Err(
            "the cluster has a pod of this backend that does not state its user id: no user \
             id is shown unused while it is there",
        );
    }
    Ok(!listed.pods.iter().any(|pod| pod.shape.uid == uid))
}

/// The events of a list, the latest first.
pub fn events_of(items: &[Value]) -> Vec<PodEvent> {
    let mut events: Vec<PodEvent> = items
        .iter()
        .map(|e| PodEvent {
            class: text(e, "/type").unwrap_or("").to_owned(),
            reason: text(e, "/reason").unwrap_or("").to_owned(),
            message: text(e, "/message").unwrap_or("").to_owned(),
            count: e.get("count").and_then(Value::as_i64).unwrap_or(1),
            last_ms: ["/lastTimestamp", "/eventTime", "/firstTimestamp"]
                .iter()
                .find_map(|p| text(e, p).and_then(time_ms))
                .unwrap_or(0),
        })
        .collect();
    events.sort_by_key(|e| std::cmp::Reverse(e.last_ms));
    events
}

/// Why a pod that is not running waits, from its events, the latest that
/// says anything first. `object` is the pod, for the node and the profile.
pub fn waiting_of_events(object: &Value, events: &[PodEvent]) -> Option<Waiting> {
    for event in events.iter().filter(|e| e.class == "Warning") {
        let message = &event.message;
        match event.reason.as_str() {
            "FailedScheduling" => return Some(Waiting::Unschedulable(message.clone())),
            "FailedMount" | "FailedAttachVolume" | "FailedMapVolume" => {
                return Some(Waiting::Volume(message.clone()));
            }
            // A pull that failed is tested first: its text holds the
            // image's name, which may hold any word.
            "ErrImagePull" | "ErrImageNeverPull" | "InspectFailed" => {
                return Some(Waiting::ImagePull(message.clone()));
            }
            "Failed" | "BackOff" => {
                if mentions_pull(message) {
                    return Some(Waiting::ImagePull(message.clone()));
                }
                if mentions_apparmor(message) {
                    return Some(Waiting::Runtime(apparmor_refusal(object, message)));
                }
                if message.contains("subPath") {
                    return Some(Waiting::Volume(message.clone()));
                }
                if message.to_ascii_lowercase().contains("image") {
                    return Some(Waiting::ImagePull(message.clone()));
                }
            }
            "FailedCreatePodSandBox" | "AppArmor" if mentions_apparmor(message) => {
                return Some(Waiting::Runtime(apparmor_refusal(object, message)));
            }
            _ => {}
        }
    }
    None
}

/// The reason of §6 for a pod that waits past its time.
pub fn waiting_reason(waiting: &Waiting) -> &'static str {
    match waiting {
        Waiting::Unschedulable(_) => reason::NO_CAPACITY,
        Waiting::ImagePull(_) => reason::IMAGE_MISSING,
        Waiting::Runtime(_) => reason::RUNTIME_UNAVAILABLE,
        Waiting::Volume(_) => reason::VOLUME_MISMATCH,
    }
}

/// The reason of §6 for a pod the cluster ended, where the table has one.
/// A pod that exceeded its own memory or storage has none: it is the
/// instance's own end, as on other backends, and counts as a crash.
pub fn failure_reason(failure: &PodFailure) -> Option<&'static str> {
    match failure {
        PodFailure::Evicted(_) => Some(reason::POD_EVICTED),
        PodFailure::Runtime(_) => Some(reason::RUNTIME_UNAVAILABLE),
        PodFailure::OverOwnLimit(_) | PodFailure::Other(_) => None,
    }
}

impl Refusal {
    /// The reason of §6 an instance fails with when the API refuses its
    /// pod in this way. Piece 6.1-C owns this list.
    pub fn code(self) -> &'static str {
        match self {
            // The cluster refused the pod: its rules, the Hub's rights, or
            // the API's own validation.
            Refusal::Forbidden | Refusal::Invalid | Refusal::TooLarge | Refusal::BadRequest => {
                reason::FORBIDDEN
            }
            // The namespace's quota has no room.
            Refusal::Quota => reason::NO_CAPACITY,
            // A pod of that name, or of another UID, is not the Hub's.
            Refusal::Exists | Refusal::Conflict => reason::POD_MUTATED,
            // Nothing is settled: the API cannot be used now.
            Refusal::Unauthorized
            | Refusal::NotFound
            | Refusal::Expired
            | Refusal::Throttled
            | Refusal::Server
            | Refusal::Other => reason::RUNTIME_UNAVAILABLE,
        }
    }
}

/// The reason of §6 for any failure of a call: an API that cannot be
/// reached is `backend.runtime_unavailable`.
pub fn api_reason(error: &ApiError) -> &'static str {
    match error {
        ApiError::Refused { refusal, .. } => refusal.code(),
        ApiError::Transport(_) => reason::RUNTIME_UNAVAILABLE,
    }
}

/// A failed create, as the machine reads it.
pub fn create_error(error: ApiError) -> ClusterError {
    match super::fence::fenced(&error) {
        Some(super::fence::Fenced::BelowFloor(why)) => return ClusterError::Fenced(why),
        // No epoch yet, or the floor unreadable: try again later; the pod
        // was refused for nothing it is.
        Some(super::fence::Fenced::NotYet(why)) => return ClusterError::Unavailable(why),
        None => {}
    }
    match &error {
        ApiError::Refused {
            refusal, message, ..
        } => match refusal {
            Refusal::Forbidden | Refusal::Invalid | Refusal::TooLarge | Refusal::BadRequest => {
                ClusterError::Refused(message.clone())
            }
            Refusal::Quota => ClusterError::Quota(message.clone()),
            Refusal::Exists => ClusterError::Exists,
            _ => ClusterError::Unavailable(error.to_string()),
        },
        ApiError::Transport(_) => ClusterError::Unavailable(error.to_string()),
    }
}

/// A failed get, list or delete, as the machine reads it.
pub fn call_error(error: ApiError) -> ClusterError {
    match super::fence::fenced(&error) {
        Some(super::fence::Fenced::BelowFloor(why)) => return ClusterError::Fenced(why),
        Some(super::fence::Fenced::NotYet(why)) => return ClusterError::Unavailable(why),
        None => {}
    }
    match &error {
        ApiError::Refused {
            refusal: Refusal::Conflict,
            ..
        } => ClusterError::Changed,
        _ => ClusterError::Unavailable(error.to_string()),
    }
}
