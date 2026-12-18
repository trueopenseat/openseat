//! The pod that was admitted against the pod that was meant (C28).
//!
//! The create call answers the admitted object, and so does every later
//! `get`. It is compared with the object the Hub sent, field by field.
//! Allowed to differ, where the Hub set nothing, are the fields the API
//! server fills in by defaulting, as Step 0 listed them on Kubernetes 1.37
//! (U-E6):
//!
//! * `metadata.creationTimestamp`, `generation` and `uid`, and the
//!   server's own book-keeping beside them (`resourceVersion`,
//!   `managedFields`, `selfLink`, and the two deletion fields of a pod
//!   that is being deleted);
//! * annotations and labels others add, but none under `openseat.io/`:
//!   those are the Hub's own, and one the plan does not have is a
//!   difference;
//! * `spec.dnsPolicy`, `preemptionPolicy`, `priority`, `schedulerName`,
//!   `terminationGracePeriodSeconds`; `serviceAccount` and
//!   `serviceAccountName` when they are `default`; the `not-ready` and
//!   `unreachable` tolerations; `nodeName`, which the scheduler sets;
//! * per container `terminationMessagePath` and `terminationMessagePolicy`;
//! * `status`.
//!
//! Anything else is a [`Difference`] that names its field: a field the Hub
//! set that is gone or changed, and a field it did not set that is there.
//! An added container, init container, ephemeral container or volume is
//! always one. Quantities are compared by their worth, since the server
//! answers `1000m` as `1`.
//!
//! A RuntimeClass that has an `overhead` or a `scheduling` part makes the
//! API server add `spec.overhead`, node selectors and tolerations to every
//! pod that names it. None of them is in the list above, so each is a
//! difference: such a class is not supported with this kind, and the
//! difference at `spec.overhead` says so.

use super::quantity;
use serde_json::Value;

/// The annotation the API server adds when a limit range changed a pod
/// (C50, U-E6).
pub const ANNOTATION_LIMIT_RANGER: &str = "kubernetes.io/limit-ranger";

/// The field the API server sets from a RuntimeClass's `overhead`.
pub const FIELD_OVERHEAD: &str = "spec.overhead";

/// One field in which the admitted pod is not the planned one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Difference {
    /// The field, as a path: `spec.containers[agent].resources.limits.cpu`.
    pub field: String,
    /// What the plan has there, if anything.
    pub planned: Option<String>,
    /// What the admitted pod has there, if anything.
    pub found: Option<String>,
    /// Who the cluster says changed it, where it says: the text of the
    /// limit range's annotation for a difference in a container's
    /// resources (C50).
    pub by: Option<String>,
}

impl std::fmt::Display for Difference {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (&self.planned, &self.found) {
            (Some(p), Some(a)) => write!(f, "{} is {a}, planned {p}", self.field)?,
            (None, Some(a)) => write!(f, "{} is {a}, and the plan does not set it", self.field)?,
            (Some(p), None) => write!(f, "{} is not set, planned {p}", self.field)?,
            (None, None) => write!(f, "{} differs", self.field)?,
        }
        if let Some(by) = &self.by {
            write!(f, " (a limit range: {by})")?;
        }
        if self.field == FIELD_OVERHEAD || self.field.starts_with("spec.overhead.") {
            write!(
                f,
                " (the pod's RuntimeClass has an overhead; a class with `overhead` or \
                 `scheduling` is not supported)"
            )?;
        }
        Ok(())
    }
}

/// How a list's members are told apart.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Keyed {
    /// By the field of that name.
    By(&'static str),
    /// Tolerations: as a set, with the two the server adds allowed.
    Tolerations,
    /// As one value.
    Whole,
}

fn list_kind(path: &str) -> Keyed {
    let last = path.rsplit('.').next().unwrap_or(path);
    match last {
        "containers"
        | "initContainers"
        | "ephemeralContainers"
        | "volumes"
        | "env"
        | "imagePullSecrets"
        | "volumeDevices"
        | "resourceClaims" => Keyed::By("name"),
        "volumeMounts" => Keyed::By("mountPath"),
        "ports" => Keyed::By("containerPort"),
        "tolerations" if path == "spec.tolerations" => Keyed::Tolerations,
        _ => Keyed::Whole,
    }
}

/// Whether nothing is there: a field that is absent, null, or an empty
/// object or list. `false` and `0` are values.
fn nothing(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => true,
        Some(Value::Object(m)) => m.is_empty(),
        Some(Value::Array(a)) => a.is_empty(),
        Some(_) => false,
    }
}

/// What a difference shows in place of the agent's one-time value.
pub const VALUE_NOT_SHOWN: &str = "<one-time value, not shown>";

/// `value` with every one-time value left out (C86): the argument after
/// `--nonce` in a list of arguments, and the part after `--nonce=`, at any
/// depth. A difference's text goes to the instance's row and to the log,
/// where the value never is.
fn without_value(value: &Value) -> Value {
    match value {
        Value::Array(items) => {
            let mut after_flag = false;
            Value::Array(
                items
                    .iter()
                    .map(|item| {
                        let shown = match item {
                            _ if after_flag => Value::String(VALUE_NOT_SHOWN.to_owned()),
                            Value::String(s) if s.starts_with("--nonce=") => {
                                Value::String(format!("--nonce={VALUE_NOT_SHOWN}"))
                            }
                            other => without_value(other),
                        };
                        after_flag = item.as_str() == Some("--nonce");
                        shown
                    })
                    .collect(),
            )
        }
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), without_value(v)))
                .collect(),
        ),
        Value::String(s) if s.starts_with("--nonce=") => {
            Value::String(format!("--nonce={VALUE_NOT_SHOWN}"))
        }
        other => other.clone(),
    }
}

fn show(value: &Value) -> String {
    let text = match without_value(value) {
        Value::String(s) => s,
        other => other.to_string(),
    };
    if text.chars().count() > 120 {
        let cut: String = text.chars().take(117).collect();
        format!("{cut}...")
    } else {
        text
    }
}

/// Whether a field the plan does not set may be there all the same.
fn may_be_added(path: &str, found: &Value) -> bool {
    // A container's two fields, in any of the three lists.
    if path.ends_with("].terminationMessagePath") || path.ends_with("].terminationMessagePolicy") {
        let container = path.rsplit_once('.').map_or("", |(c, _)| c);
        return container.rsplit_once('[').is_some_and(|(list, _)| {
            matches!(
                list,
                "spec.containers" | "spec.initContainers" | "spec.ephemeralContainers"
            )
        });
    }
    if let Some(key) = path.strip_prefix("metadata.annotations.") {
        // An annotation of the earlier way to name an AppArmor profile is
        // never another's to add (C49), and none of the Hub's own is.
        // The fence's two annotations are set after the create call, by
        // claims (6.4-J, C96 (3)): never a difference.
        if key == super::fence::ANNOTATION_EPOCH || key == super::fence::ANNOTATION_CLAIM {
            return true;
        }
        return !key.starts_with("container.apparmor.security.beta.kubernetes.io/")
            && !hub_key(key);
    }
    if let Some(key) = path.strip_prefix("metadata.labels.") {
        return !hub_key(key);
    }
    match path {
        "status"
        | "metadata.creationTimestamp"
        | "metadata.generation"
        | "metadata.uid"
        | "metadata.resourceVersion"
        | "metadata.managedFields"
        | "metadata.selfLink"
        | "metadata.deletionTimestamp"
        | "metadata.deletionGracePeriodSeconds"
        | "spec.dnsPolicy"
        | "spec.preemptionPolicy"
        | "spec.priority"
        | "spec.schedulerName"
        | "spec.terminationGracePeriodSeconds"
        | "spec.nodeName" => true,
        "spec.serviceAccount" | "spec.serviceAccountName" => found == "default",
        _ => false,
    }
}

/// Whether a label's or an annotation's key is the Hub's own: under
/// `openseat.io/` or a name beneath it (`apparmor.openseat.io/`). The
/// pod's rows, the sweeps and the network rules read these, so one that
/// the plan does not have is never another's to add.
fn hub_key(key: &str) -> bool {
    key.starts_with("openseat.io/") || key.contains(".openseat.io/")
}

/// Whether a field is a quantity, compared by its worth.
fn is_quantity(path: &str) -> bool {
    path.ends_with(".sizeLimit")
        || path.contains(".resources.limits.")
        || path.contains(".resources.requests.")
}

/// One of the two tolerations the API server adds to every pod (U-E6):
/// `not-ready` and `unreachable`, `Exists`, `NoExecute`, with a time.
fn default_toleration(t: &Value) -> bool {
    let key = t.get("key").and_then(Value::as_str);
    matches!(
        key,
        Some("node.kubernetes.io/not-ready" | "node.kubernetes.io/unreachable")
    ) && t.get("operator").and_then(Value::as_str) == Some("Exists")
        && t.get("effect").and_then(Value::as_str) == Some("NoExecute")
        && t.get("tolerationSeconds").is_some_and(Value::is_u64)
        && t.as_object().is_some_and(|m| m.len() == 4)
}

fn member_key(member: &Value, key: &str) -> Option<String> {
    match member.get(key)? {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

struct Walk {
    out: Vec<Difference>,
}

impl Walk {
    fn differs(&mut self, field: &str, planned: Option<&Value>, found: Option<&Value>) {
        self.out.push(Difference {
            field: field.to_owned(),
            planned: planned.filter(|v| !nothing(Some(v))).map(show),
            found: found.filter(|v| !nothing(Some(v))).map(show),
            by: None,
        });
    }

    fn value(&mut self, path: &str, planned: Option<&Value>, found: Option<&Value>) {
        match (nothing(planned), nothing(found)) {
            (true, true) => return,
            (true, false) => {
                // The server's two tolerations, where the plan has none.
                if path == "spec.tolerations"
                    && let Some(Value::Array(found)) = found
                {
                    self.list(path, &[], found);
                    return;
                }
                if let Some(found) = found
                    && !may_be_added(path, found)
                {
                    self.differs(path, None, Some(found));
                }
                return;
            }
            (false, true) => {
                self.differs(path, planned, None);
                return;
            }
            (false, false) => {}
        }
        let (Some(planned), Some(found)) = (planned, found) else {
            return;
        };
        match (planned, found) {
            (Value::Object(p), Value::Object(f)) => {
                for (key, value) in p {
                    self.value(&format!("{path}.{key}"), Some(value), f.get(key));
                }
                for (key, value) in f {
                    if !p.contains_key(key) {
                        self.value(&format!("{path}.{key}"), None, Some(value));
                    }
                }
            }
            (Value::Array(p), Value::Array(f)) => self.list(path, p, f),
            (Value::String(p), Value::String(f)) if is_quantity(path) => {
                if !quantity::same(p, f) {
                    self.differs(path, Some(planned), Some(found));
                }
            }
            _ => {
                if planned != found {
                    self.differs(path, Some(planned), Some(found));
                }
            }
        }
    }

    fn list(&mut self, path: &str, planned: &[Value], found: &[Value]) {
        match list_kind(path) {
            Keyed::Whole => {
                if planned != found {
                    self.differs(
                        path,
                        Some(&Value::Array(planned.to_vec())),
                        Some(&Value::Array(found.to_vec())),
                    );
                }
            }
            Keyed::Tolerations => {
                for t in planned {
                    if !found.contains(t) {
                        self.differs(path, Some(t), None);
                    }
                }
                for t in found {
                    if !planned.contains(t) && !default_toleration(t) {
                        self.differs(path, None, Some(t));
                    }
                }
            }
            Keyed::By(key) => {
                let keys = |list: &[Value]| -> Option<Vec<String>> {
                    let keys: Vec<String> = list
                        .iter()
                        .map(|m| member_key(m, key))
                        .collect::<Option<_>>()?;
                    let mut sorted = keys.clone();
                    sorted.sort();
                    sorted.dedup();
                    (sorted.len() == keys.len()).then_some(keys)
                };
                let (Some(planned_keys), Some(found_keys)) = (keys(planned), keys(found)) else {
                    // A member without its key, or two with one key: the
                    // list is compared as one value.
                    if planned != found {
                        self.differs(
                            path,
                            Some(&Value::Array(planned.to_vec())),
                            Some(&Value::Array(found.to_vec())),
                        );
                    }
                    return;
                };
                for (name, member) in planned_keys.iter().zip(planned) {
                    let other = found_keys
                        .iter()
                        .position(|k| k == name)
                        .and_then(|i| found.get(i));
                    self.value(&format!("{path}[{name}]"), Some(member), other);
                }
                for (name, member) in found_keys.iter().zip(found) {
                    if !planned_keys.contains(name) {
                        // An added member is never accepted, whatever it
                        // holds.
                        self.differs(&format!("{path}[{name}]"), None, Some(member));
                    }
                }
                // The order of containers is the order they start in.
                if matches!(path, "spec.initContainers" | "spec.containers")
                    && planned_keys.len() == found_keys.len()
                    && planned_keys != found_keys
                    && planned_keys.iter().all(|k| found_keys.contains(k))
                {
                    self.out.push(Difference {
                        field: path.to_owned(),
                        planned: Some(planned_keys.join(", ")),
                        found: Some(found_keys.join(", ")),
                        by: None,
                    });
                }
            }
        }
    }
}

/// Every field in which `admitted` is not `planned`; none when the pod is
/// as it was meant. `planned` is the object the Hub sent
/// ([`super::pod::build`]), as the instance's row has kept it since
/// before the create call: never one built again later, which would
/// follow settings the pod was not made with. `admitted` is what the
/// cluster answered, from a create, a `get` or a list. Nothing is left
/// out of the comparison for a pod that is found again: the agent's
/// `--authority` arguments are compared like every other argument.
pub fn differences(planned: &Value, admitted: &Value) -> Vec<Difference> {
    let mut walk = Walk { out: Vec::new() };
    // A list's members carry no `apiVersion` and `kind`; a pod is a pod.
    for part in ["metadata", "spec"] {
        walk.value(part, planned.get(part), admitted.get(part));
    }
    if let Some(object) = admitted.as_object() {
        for (key, value) in object {
            if !matches!(
                key.as_str(),
                "apiVersion" | "kind" | "metadata" | "spec" | "status"
            ) {
                walk.value(key, None, Some(value));
            }
        }
    }
    // Who changed a container's resources, where the cluster says (C50).
    let ranger = admitted
        .pointer("/metadata/annotations")
        .and_then(|a| a.get(ANNOTATION_LIMIT_RANGER))
        .and_then(Value::as_str);
    if let Some(ranger) = ranger {
        for d in &mut walk.out {
            if d.field.contains("].resources") {
                d.by = Some(ranger.to_owned());
            }
        }
    }
    walk.out
}
