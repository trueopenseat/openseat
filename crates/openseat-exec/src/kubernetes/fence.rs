//! The fence at the API (stage 6, piece 6.4-J; design C96 (3), C98).
//!
//! `hub.lock` fences copies of the Hub's state only while the lock holds
//! (C89, C97), and epochs cannot choose between two Hubs that both think
//! they are the present (C96). So the cluster's API itself refuses a Hub
//! that is behind:
//!
//! * **The epoch annotation** `openseat.io/epoch` is on every pod this Hub
//!   makes (stamped by the client at the create call, so that the pod
//!   that was sent and recorded is the pod that was planned, C28) and on
//!   every pod it adopts: a take of a row, and every delete, first
//!   *claims* the pod, a merge patch of this annotation (and of
//!   `openseat.io/claim`, a value that is new each time, so that the
//!   patch always writes and the API always judges it) with the pod's
//!   `resourceVersion` as read as its condition.
//! * **Every delete is conditioned** on the pod's UID and on the
//!   `resourceVersion` the claim returned: a pod that anything changed
//!   since is not deleted ([`Refusal::Conflict`](super::client::Refusal)),
//!   and a Hub that did not make the claim holds no such version. A Hub
//!   behind its floor cannot make the claim.
//! * **The floor** is the `floor` of a ConfigMap in the content namespace
//!   (`epoch_floor` of the entry, made by the chart). Only the Hub's
//!   account may change it, and only upward (the chart's policy
//!   `*-epoch-floor-guard`); a Hub raises it to its own epoch when it
//!   starts alone in its copy of the state ([`crate::remote::machine`]).
//! * **The chart's policy** `*-epoch-fence` refuses, for the Hub's
//!   account only, a pod create or update whose epoch is below the floor
//!   ([`FLOOR_MARK`]), one with no epoch ([`NO_EPOCH_MARK`]), one while
//!   the floor cannot be read ([`UNREADABLE_MARK`]) and an update that
//!   changes anything but the two annotations. Other users and the
//!   kubelet are not touched by it. It does not choose between members of
//!   one database: they have different epochs, and the database fences
//!   them; the floor fences copies.
//!
//! A refusal is the fence's only when it is a 403 whose message is the
//! API's own report of the policy `*-epoch-fence` ([`fenced`]): a 422 that
//! echoes the words, or another policy's refusal (the floor's guard), is
//! not. A Hub that is refused for [`FLOOR_MARK`] stands down, as it does
//! on `agent.epoch_lower` (C96 (2), `Halting`): it makes and deletes no
//! pod until it is restarted. The other two refusals mean "not yet": the
//! call is `Unavailable` and is tried again, and nothing stands down.

use super::client::{ApiError, Refusal};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicI64, Ordering};

/// The annotation with the epoch of the Hub that made or last claimed the
/// pod.
pub const ANNOTATION_EPOCH: &str = "openseat.io/epoch";
/// The annotation a claim sets to a value that is new each time.
pub const ANNOTATION_CLAIM: &str = "openseat.io/claim";
/// The key of the floor in its ConfigMap's data.
pub const FLOOR_KEY: &str = "floor";
/// What the policy's message says when the epoch is below the floor.
pub const FLOOR_MARK: &str = "below the openseat epoch floor";
/// What the policy's message says of a pod with no epoch annotation.
pub const NO_EPOCH_MARK: &str = "carries no valid openseat epoch annotation";
/// What the policy's message says while the floor cannot be read.
pub const UNREADABLE_MARK: &str = "holds no floor the policy can read";
/// The end of the name of the chart's policy (`<fullname>-epoch-fence`),
/// as the API names it in a refusal.
pub const POLICY_SUFFIX: &str = "-epoch-fence";

/// The epoch of this process, shared by the client that stamps it and the
/// machine that computes it (C32). `0` until it is known: nothing is
/// stamped then.
#[derive(Debug, Default)]
pub struct EpochCell(AtomicI64);

impl EpochCell {
    /// Records `epoch`; an epoch is never lowered.
    pub fn set(&self, epoch: i64) {
        self.0.fetch_max(epoch, Ordering::SeqCst);
    }

    pub fn get(&self) -> Option<i64> {
        let epoch = self.0.load(Ordering::SeqCst);
        (epoch > 0).then_some(epoch)
    }
}

/// The epoch a pod's object carries, if it carries one that reads.
pub fn pod_epoch(object: &Value) -> Option<i64> {
    object
        .pointer("/metadata/annotations")?
        .get(ANNOTATION_EPOCH)?
        .as_str()?
        .parse()
        .ok()
        .filter(|epoch: &i64| *epoch > 0)
}

/// `pod` with the epoch annotation set.
pub fn stamped(pod: &Value, epoch: i64) -> Value {
    let mut pod = pod.clone();
    if let Some(metadata) = pod.get_mut("metadata").and_then(Value::as_object_mut) {
        let annotations = metadata.entry("annotations").or_insert_with(|| json!({}));
        if let Some(annotations) = annotations.as_object_mut() {
            annotations.insert(ANNOTATION_EPOCH.to_owned(), json!(epoch.to_string()));
        }
    }
    pod
}

/// The merge patch of a claim: the epoch and a new claim value, on the
/// pod as it was read (`version`: a patch with a version in it is made
/// only if the object still has it).
pub fn claim_patch(epoch: i64, claim: &str, version: &str) -> Value {
    json!({
        "metadata": {
            "resourceVersion": version,
            "annotations": {
                ANNOTATION_EPOCH: epoch.to_string(),
                ANNOTATION_CLAIM: claim,
            },
        }
    })
}

/// The floor a ConfigMap holds. A ConfigMap without it, or with a value
/// that is not a non-negative number, is no floor: `Err`.
pub fn floor_of(config_map: &Value) -> Result<i64, String> {
    let text = config_map
        .pointer("/data")
        .and_then(|data| data.get(FLOOR_KEY))
        .and_then(Value::as_str)
        .ok_or_else(|| format!("the ConfigMap has no `{FLOOR_KEY}` in its data"))?;
    text.parse::<i64>()
        .ok()
        .filter(|floor| *floor >= 0)
        .ok_or_else(|| format!("the floor `{text}` is not a non-negative whole number"))
}

/// The merge patch that raises a floor, on the ConfigMap as it was read.
pub fn floor_patch(to: i64, version: &str) -> Value {
    json!({
        "metadata": { "resourceVersion": version },
        "data": { FLOOR_KEY: to.to_string() },
    })
}

/// How the API's policy refused a pod, when it was the epoch fence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fenced {
    /// This Hub's epoch is below the floor: it is behind, and stands down.
    BelowFloor(String),
    /// The pod had no epoch, or the floor cannot be read: not yet, and no
    /// stand-down.
    NotYet(String),
}

/// Whether `error` is the epoch fence's refusal: a 403 whose message is
/// the API's own report of a denial by the policy `*-epoch-fence`
/// (`pods "<name>" is forbidden: ValidatingAdmissionPolicy '<name>' with
/// binding '<name>' denied request: <the policy's message>`), the policy's words after it. A
/// refusal of another status, of another policy (the floor's guard, the
/// content policy) or that merely says the words is not.
pub fn fenced(error: &ApiError) -> Option<Fenced> {
    let ApiError::Refused {
        refusal: Refusal::Forbidden,
        status: 403,
        message,
        ..
    } = error
    else {
        return None;
    };
    // The API's text is `pods "<name>" is forbidden: ValidatingAdmissionPolicy
    // '<policy>' with binding '<binding>' denied request: <message>`.
    const REPORT: &str = " is forbidden: ValidatingAdmissionPolicy '";
    let at = message.find(REPORT)?;
    let rest = &message[at + REPORT.len()..];
    let (policy, rest) = rest.split_once('\'')?;
    if !policy.ends_with(POLICY_SUFFIX) {
        return None;
    }
    let (_, said) = rest.split_once("denied request: ")?;
    if said.contains(FLOOR_MARK) {
        Some(Fenced::BelowFloor(message.clone()))
    } else if said.contains(NO_EPOCH_MARK) || said.contains(UNREADABLE_MARK) {
        Some(Fenced::NotYet(message.clone()))
    } else {
        None
    }
}

/// The text `admin status` and every refused create or delete give once
/// the API's fence refused this Hub.
pub fn behind_text(backend: &str, why: &str) -> String {
    format!(
        "the cluster's API refused this Hub for an epoch below the floor (the backend \
         `{backend}`: {why}). Another Hub has started with a copy of the state since this one \
         did, so this Hub is behind: it makes and deletes no pod on this backend. Stop the Hub \
         that should not run, or fence its host, then restart this one (C96, C97)"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(status: u16, reason: Refusal, message: &str) -> ApiError {
        ApiError::Refused {
            refusal: reason,
            status,
            reason: String::new(),
            message: message.to_owned(),
        }
    }

    #[test]
    fn the_epoch_is_read_from_the_annotation_and_nowhere_else() {
        let pod = stamped(&json!({"metadata": {"name": "a"}}), 1_700_000_000_000);
        assert_eq!(pod_epoch(&pod), Some(1_700_000_000_000));
        assert_eq!(
            pod["metadata"]["annotations"][ANNOTATION_EPOCH],
            "1700000000000"
        );
        for text in ["", "0", "-5", "12x", " 5", "1.5"] {
            let pod = json!({"metadata": {"annotations": {ANNOTATION_EPOCH: text}}});
            assert_eq!(pod_epoch(&pod), None, "{text:?}");
        }
        assert_eq!(pod_epoch(&json!({"metadata": {}})), None);
        // The label of the same name is not the epoch.
        assert_eq!(
            pod_epoch(&json!({"metadata": {"labels": {ANNOTATION_EPOCH: "5"}}})),
            None
        );
    }

    #[test]
    fn stamping_keeps_what_the_pod_has_and_does_not_change_the_original() {
        let pod = json!({"metadata": {"name": "a", "annotations": {"x": "y"}}});
        let stamped = stamped(&pod, 7);
        assert_eq!(stamped["metadata"]["annotations"]["x"], "y");
        assert_eq!(stamped["metadata"]["annotations"][ANNOTATION_EPOCH], "7");
        assert!(
            pod["metadata"]["annotations"]
                .get(ANNOTATION_EPOCH)
                .is_none()
        );
    }

    #[test]
    fn a_claim_is_a_patch_of_two_annotations_on_the_version_as_read() {
        let patch = claim_patch(9, "c-1", "412");
        assert_eq!(patch["metadata"]["resourceVersion"], "412");
        assert_eq!(patch["metadata"]["annotations"][ANNOTATION_EPOCH], "9");
        assert_eq!(patch["metadata"]["annotations"][ANNOTATION_CLAIM], "c-1");
        assert_eq!(
            patch["metadata"]["annotations"].as_object().unwrap().len(),
            2
        );
        assert!(patch.get("spec").is_none());
    }

    #[test]
    fn a_floor_is_a_non_negative_whole_number_in_the_data_and_nothing_else() {
        let map = |data: Value| json!({"kind": "ConfigMap", "data": data});
        assert_eq!(floor_of(&map(json!({FLOOR_KEY: "0"}))), Ok(0));
        assert_eq!(
            floor_of(&map(json!({FLOOR_KEY: "1700000000000"}))),
            Ok(1_700_000_000_000)
        );
        for bad in [
            json!({}),
            json!({FLOOR_KEY: "-1"}),
            json!({FLOOR_KEY: "x"}),
            json!({FLOOR_KEY: 5}),
        ] {
            assert!(floor_of(&map(bad.clone())).is_err(), "{bad}");
        }
        assert!(floor_of(&json!({"kind": "ConfigMap"})).is_err());
        let patch = floor_patch(12, "3");
        assert_eq!(patch["data"][FLOOR_KEY], "12");
        assert_eq!(patch["metadata"]["resourceVersion"], "3");
    }

    fn said(policy: &str, words: &str) -> String {
        format!(
            "pods \"p\" is forbidden: ValidatingAdmissionPolicy '{policy}' with binding \
             '{policy}' denied request: {words}"
        )
    }

    #[test]
    fn only_the_policys_own_report_is_the_fence() {
        let floor = said(
            "rel-epoch-fence",
            &format!("the pod's epoch is {FLOOR_MARK} of c"),
        );
        assert_eq!(
            fenced(&refused(403, Refusal::Forbidden, &floor)),
            Some(Fenced::BelowFloor(floor.clone()))
        );
        for words in [NO_EPOCH_MARK, UNREADABLE_MARK] {
            let m = floor.replace(FLOOR_MARK, words);
            assert_eq!(
                fenced(&refused(403, Refusal::Forbidden, &m)),
                Some(Fenced::NotYet(m.clone())),
                "{words}"
            );
        }
        // The same words from another policy (the floor's guard, the content
        // policy), without the API's report, or at another status, are not it.
        let other = floor.replace("rel-epoch-fence", "rel-epoch-floor-guard");
        assert_eq!(fenced(&refused(403, Refusal::Forbidden, &other)), None);
        let content = floor.replace("rel-epoch-fence", "rel-content");
        assert_eq!(fenced(&refused(403, Refusal::Forbidden, &content)), None);
        let echoed = format!("spec.containers: Invalid value: \"{FLOOR_MARK}\"");
        assert_eq!(fenced(&refused(422, Refusal::Invalid, &echoed)), None);
        assert_eq!(fenced(&refused(422, Refusal::Invalid, &floor)), None);
        assert_eq!(fenced(&refused(403, Refusal::Forbidden, &echoed)), None);
        assert_eq!(
            fenced(&refused(
                403,
                Refusal::Forbidden,
                "ValidatingAdmissionPolicy 'rel-epoch-fence' with binding 'b' denied request: another rule"
            )),
            None
        );
        assert_eq!(fenced(&refused(409, Refusal::Conflict, &floor)), None);
        assert_eq!(fenced(&ApiError::Transport(floor)), None);
    }

    #[test]
    fn an_epoch_is_set_once_and_never_lowered() {
        let cell = EpochCell::default();
        assert_eq!(cell.get(), None);
        cell.set(5);
        cell.set(3);
        assert_eq!(cell.get(), Some(5));
        cell.set(8);
        assert_eq!(cell.get(), Some(8));
    }
}
