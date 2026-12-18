//! The protections of a `kubernetes` backend (stage 6, piece 6.1-D2;
//! design §1, §3, C19, C20, C46, C49, C57): how each is established, when
//! it is established again, and what the kind declares in between.
//!
//! Two kinds of evidence, and neither is read from the cluster's
//! configuration, which the Hub has no right to read:
//!
//! * **The admission rules** ([`admission_cases`]): for each rule of the
//!   chart, a pod that breaks it is sent with `dryRun`, and the cluster
//!   must refuse it. A pod that is admitted shows the rule is not in
//!   force, and `fs_isolation` and `distinct_identity` are then `Missing`
//!   at once, for every column, with the rule's name: whoever can create
//!   pods in the namespace can then mount the whole volume. Asked at
//!   every establishment and every five minutes by the housekeeping.
//! * **Probe pods** ([`probe_pods`]): five pods of the kind `check`, each
//!   attempting what content must not be able to do, shaped as an
//!   instance, a build and a run ([`super::probes`]).
//!
//! What a probe pod is not. All five run under ids of `build_uids`, with
//! the agent's image and a read-only directory of their own. A pod
//! "shaped as an instance" or "as a run" is so in its network label and
//! in its attempts, not in its user id (no id of `space_uids` is taken
//! for a probe) nor in its mounts (no writable data directory). The
//! attempt on the user id says so for those columns, and so does
//! `docs/kubernetes.md`.
//!
//! The record (C46). What was established is kept by the Hub with the
//! kind's version text, which here ends in a digest of every input of the
//! probes ([`record_key`]: the Hub's version, the entry, the network
//! policies, and the ids of the agent's and of the configured images)
//! and the AppArmor label the probe pods reported.
//! [`Protect::establish_needed`] takes the record only when the Hub's
//! version and that text are what they would be now, and when no answer
//! in it was missing, refused or unknown. A failed case of the AppArmor
//! probe is such an answer ([`profile_fails`]). The digest is in the text
//! only when the probe that computed it answered everything by itself:
//! the Hub records, for a state a probe left pending, the one decided
//! before, and such a record must not be taken for the inputs of now.
//! The admission rules are probed again even then.

use super::client::{ApiClient, ApiError, Refusal};
use super::pod::{CONTAINER_AGENT, CONTAINER_APP, RUNTIME_DEFAULT, VOLUME_DATA};
use super::pod::{Content, Mount, PodKind, Settings};
use super::probes::{
    MARKER, Opened, PodProbes, ProbeFault, ProbePod, ProbeRun, Work, give_uids, held_with_pods,
    take_uid,
};
use super::uids::UidClaims;
use crate::backend::{
    BoxFuture, Established, LastEstablished, Protection as Declared, ProtectionReport,
};
use crate::remote::cluster::APPARMOR_STACKED;
use crate::remote::cluster::{Expected, PodPlan, PodShape};
use crate::remote::machine::reason;
use openseat_types::config::Protection;
use openseat_types::error::{Error, ErrorCode};
use openseat_types::helper_protocol::{ProbeCheck, ProbeOutcome, ProbeScope};
use openseat_types::paths::Layout;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How often the housekeeping probes the admission rules (C46).
pub const ADMISSION_EVERY: Duration = Duration::from_secs(5 * 60);
/// After how many probes in a row that gave no answer the last answer of
/// the admission rules no longer stands: with [`ADMISSION_EVERY`], a
/// quarter of an hour.
pub const ADMISSION_UNKNOWN_MOST: u32 = 3;
/// The most excluded ranges a probe pod tries an address of.
pub const MAX_RANGES: usize = 8;
/// How long the Hub waits for a connection of its own that is a control.
const CONTROL_WAIT: Duration = Duration::from_secs(3);
/// What the kind's version text holds after the cluster's version.
const KEY_INPUTS: &str = "; inputs ";
const KEY_APPARMOR: &str = "; apparmor ";
/// The processes a probe pod's application container may show: the
/// launcher and what it started.
const OWN_PROCESSES: u64 = 16;
/// How many processes the probe of the process bound tries to hold.
const FORK_TRIED: u64 = 256;

/// What a create with `dryRun` answered.
#[derive(Clone, Debug, PartialEq)]
pub enum DryRun {
    /// The cluster would have made the pod: the object as admitted.
    Admitted(Value),
    /// The cluster refused it (`403`).
    Refused(String),
    /// Anything else: the API did not answer, or refused the request
    /// itself. Nothing follows from it.
    Unknown(String),
}

/// How the cluster answered a request the Hub's account made only to
/// learn whether it may make it (C42).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RightAnswer {
    Allowed,
    /// Refused for the account's rights (`403`).
    Refused,
    /// Neither was shown: why.
    Unknown(String),
}

/// One right of the Hub's account, asked for by a request (C42).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RightSeen {
    /// What was asked, as the operator reads it.
    pub what: String,
    /// Whether the chart gives the right: one it gives must be allowed,
    /// any other must be refused.
    pub given: bool,
    /// A right the chart gives only since a later release: an account
    /// without it is of an older chart, which is said and is no fault.
    pub newer: bool,
    pub answer: RightAnswer,
}

/// One right to ask the cluster for (C42): where, the verb, the API
/// group, the resource with its subresource, and one object's name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RightAsked {
    /// The namespace; empty for the whole cluster.
    pub namespace: String,
    /// The namespace as the operator reads it.
    pub place: &'static str,
    pub verb: &'static str,
    pub group: &'static str,
    /// `pods`, or `pods/exec`.
    pub resource: &'static str,
    pub name: String,
    pub given: bool,
    pub newer: bool,
}

impl RightAsked {
    /// The right in words: `get secrets in the content namespace`.
    pub fn what(&self) -> String {
        if self.verb == "*" && self.resource == "*" {
            return format!("do everything on every resource {}", self.place);
        }
        if self.verb == "*" {
            return format!("do everything on {} {}", self.resource, self.place);
        }
        let named = if self.name.is_empty() {
            String::new()
        } else {
            format!(" `{}`", self.name)
        };
        format!("{} {}{named} {}", self.verb, self.resource, self.place)
    }

    /// The review that asks for it.
    pub fn review(&self) -> Value {
        let (resource, subresource) = self.resource.split_once('/').unwrap_or((self.resource, ""));
        json!({
            "apiVersion": "authorization.k8s.io/v1",
            "kind": "SelfSubjectAccessReview",
            "spec": { "resourceAttributes": {
                "namespace": self.namespace,
                "verb": self.verb,
                "group": self.group,
                "resource": resource,
                "subresource": subresource,
                "name": self.name,
            }},
        })
    }
}

/// Every right `check` asks for (C42, §1's table): those the chart
/// gives, which must be allowed, and those it does not, which must be
/// refused: no secrets, no logs, no exec, no nodes, no cluster-scoped
/// object, no network rule to change, nothing outside the two
/// namespaces. `own` is the Hub's own namespace and the name of its pod,
/// where they are known.
///
/// The second part is a list of named rights, each asked by itself. It
/// is not a proof of C42's "nothing else": a review answers for one
/// verb on one resource, and no request lists what an account may do
/// in every namespace. A right that is not in the list is not asked.
pub fn rights_asked(content: &str, own: Option<(&str, &str)>) -> Vec<RightAsked> {
    const CORE: &str = "";
    const NET: &str = "networking.k8s.io";
    const RBAC: &str = "rbac.authorization.k8s.io";
    let mut out = Vec::new();
    let mut ask = |namespace: &str,
                   place: &'static str,
                   group: &'static str,
                   resource: &'static str,
                   name: &str,
                   given: bool,
                   verbs: &[&'static str]| {
        for verb in verbs {
            out.push(RightAsked {
                namespace: namespace.to_owned(),
                place,
                verb,
                group,
                resource,
                name: name.to_owned(),
                given,
                newer: false,
            });
        }
    };
    let here = "in the content namespace";
    // What the chart gives.
    ask(
        content,
        here,
        CORE,
        "pods",
        "",
        true,
        &["create", "get", "list", "watch", "delete"],
    );
    ask(content, here, CORE, "events", "", true, &["list"]);
    ask(
        content,
        here,
        NET,
        "networkpolicies",
        "",
        true,
        &["get", "list"],
    );
    // What it does not.
    ask(
        content,
        here,
        CORE,
        "pods",
        "",
        false,
        &["update", "patch", "deletecollection"],
    );
    // Events are listed, to say why a pod did not start, and no more.
    ask(
        content,
        here,
        CORE,
        "events",
        "",
        false,
        &["get", "watch", "create"],
    );
    ask(
        content,
        here,
        CORE,
        "secrets",
        "",
        false,
        &[
            "get", "list", "watch", "create", "update", "patch", "delete",
        ],
    );
    // A subresource is a right of its own: the role's `pods` gives none.
    ask(
        content,
        here,
        CORE,
        "pods/status",
        "",
        false,
        &["get", "update", "patch"],
    );
    ask(content, here, CORE, "pods/eviction", "", false, &["create"]);
    ask(content, here, CORE, "pods/log", "", false, &["get"]);
    for sub in ["pods/exec", "pods/attach", "pods/portforward"] {
        // A web socket asks with `get`, the older protocol with `create`.
        ask(content, here, CORE, sub, "", false, &["create", "get"]);
    }
    ask(
        content,
        here,
        CORE,
        "pods/ephemeralcontainers",
        "",
        false,
        &["update", "patch"],
    );
    ask(
        content,
        here,
        NET,
        "networkpolicies",
        "",
        false,
        &["create", "update", "patch", "delete", "deletecollection"],
    );
    ask(
        content,
        here,
        CORE,
        "configmaps",
        "",
        false,
        &["get", "list"],
    );
    ask(
        content,
        here,
        CORE,
        "serviceaccounts/token",
        "",
        false,
        &["create"],
    );
    ask(
        content,
        here,
        RBAC,
        "roles",
        "",
        false,
        &["create", "update", "patch"],
    );
    ask(
        content,
        here,
        RBAC,
        "rolebindings",
        "",
        false,
        &["create", "update", "patch"],
    );
    ask(content, here, "*", "*", "", false, &["*"]);
    // The namespace's own object: read, and nothing else.
    ask(
        content,
        "(the content namespace's own object)",
        CORE,
        "namespaces",
        content,
        false,
        &["update", "patch", "delete"],
    );
    let cluster = "in the whole cluster";
    ask(
        "",
        "of every namespace",
        CORE,
        "pods",
        "",
        false,
        &["list", "create", "*"],
    );
    ask(
        "",
        "of every namespace",
        CORE,
        "secrets",
        "",
        false,
        &["list"],
    );
    ask("", cluster, CORE, "nodes", "", false, &["get", "list"]);
    // The kubelet's API, through the API server.
    ask(
        "",
        cluster,
        CORE,
        "nodes/proxy",
        "",
        false,
        &["get", "create"],
    );
    // `get` without a name: any namespace's object, not the one the
    // chart's role names.
    ask(
        "",
        cluster,
        CORE,
        "namespaces",
        "",
        false,
        &["get", "list", "create"],
    );
    ask("", cluster, "*", "*", "", false, &["*"]);
    ask(
        "kube-system",
        "in `kube-system`",
        CORE,
        "pods",
        "",
        false,
        &["create", "*"],
    );
    ask(
        "kube-system",
        "in `kube-system`",
        CORE,
        "secrets",
        "",
        false,
        &["get", "list"],
    );
    if let Some((own, pod)) = own {
        let there = "in the Hub's own namespace";
        ask(own, there, CORE, "secrets", "", false, &["get", "list"]);
        if own != content {
            ask(
                own,
                there,
                CORE,
                "pods",
                "",
                false,
                // `get` without a name: the chart's role names the
                // replicas (C42), so any other pod is refused.
                &["get", "create", "list", "delete"],
            );
        }
        if !pod.is_empty() {
            ask(own, there, CORE, "pods", pod, true, &["get"]);
        }
    }
    // The right to read the content namespace's own object (C45), which
    // the chart gives since the release that reads its labels.
    out.push(RightAsked {
        namespace: content.to_owned(),
        place: "(the content namespace's own object, for its labels)",
        verb: "get",
        group: CORE,
        resource: "namespaces",
        name: content.to_owned(),
        given: true,
        newer: true,
    });
    out
}

/// Every right `check` asks for of a Hub outside the cluster (C84): those
/// of [`rights_asked`], with the account's own namespace as the Hub's,
/// and the own-pod right among those that must be refused. A Hub outside
/// has no pod, and the chart gives its account the content Role only
/// (§10.1): the right to `get` the Hub's first replica by its name
/// (`<account>-0`, as the chart names a replica after the account) is the
/// own-pod Role of a Hub in the cluster, and must not be given. `account`
/// is the namespace and the name of the Hub's service account: as the
/// content namespace names it, else the token's own, where it is one.
pub fn rights_asked_outside(content: &str, account: Option<(&str, &str)>) -> Vec<RightAsked> {
    let Some((own, name)) = account else {
        return rights_asked(content, None);
    };
    let mut out = rights_asked(content, Some((own, "")));
    out.push(RightAsked {
        namespace: own.to_owned(),
        place: "in the Hub's own namespace",
        verb: "get",
        group: "",
        resource: "pods",
        name: format!("{name}-0"),
        given: false,
        newer: false,
    });
    out
}

/// The rights the fence at the API adds (6.4-J, C96 (3)), which the chart
/// gives with `epochFence.enabled`: `patch` on pods, to claim one, and
/// `get` and `patch` on the floor's ConfigMap by its name, and nothing
/// else of ConfigMaps.
pub fn fence_rights(content: &str, floor: &str) -> Vec<RightAsked> {
    let here = "in the content namespace";
    let one = |verb: &'static str, resource: &'static str, name: &str, given: bool| RightAsked {
        namespace: content.to_owned(),
        place: here,
        verb,
        group: "",
        resource,
        name: name.to_owned(),
        given,
        newer: false,
    };
    vec![
        one("patch", "pods", "", true),
        one("get", "configmaps", floor, true),
        one("patch", "configmaps", floor, true),
        one("get", "configmaps", "", false),
        one("update", "configmaps", floor, false),
        one("delete", "configmaps", floor, false),
    ]
}

/// The namespace and the name of a service account's user name
/// (`system:serviceaccount:<namespace>:<name>`); `None` for any other
/// user.
pub fn service_account(user: &str) -> Option<(&str, &str)> {
    let (namespace, name) = user
        .strip_prefix("system:serviceaccount:")?
        .split_once(':')?;
    (!namespace.is_empty() && !name.is_empty() && !name.contains(':')).then_some((namespace, name))
}

/// What `check` asks of the API from outside the cluster (C84), each as
/// it was answered or why it was not.
#[derive(Clone, Debug)]
pub struct OutsideSeen {
    /// Who the token is for: the user name a `SelfSubjectReview` answers.
    pub account: Result<String, String>,
    /// The token's end (`exp`, seconds since the epoch), `None` where its
    /// claims name none; `Err` where the token could not be read.
    pub token_end: Result<Option<i64>, String>,
    /// The API's clock against the Hub's.
    pub clock: Result<super::client::Clock, String>,
    /// For a kubeconfig (C98): its context, server, credential and end;
    /// `None` for the token file of C83.
    pub credential: Option<Result<super::kubeconfig::CredentialSeen, String>>,
}

/// What `check` found of the fence at the API (6.4-J, C96 (3)): the floor
/// and what dry-run creates of a pod with other epochs were answered.
#[derive(Clone, Debug, PartialEq)]
pub struct FenceSeen {
    /// The floor's ConfigMap (the entry's `epoch_floor`).
    pub config_map: String,
    /// The floor it holds, or why it could not be read.
    pub floor: Result<i64, String>,
    /// The epoch this process stamps, once known.
    pub epoch: Option<i64>,
    /// A pod one below the floor; `None` where the floor is 0 or unread.
    pub below: Option<DryRun>,
    /// A pod with no epoch.
    pub missing: Option<DryRun>,
    /// A pod with the greater of the floor and the clock: what a Hub
    /// started now would stamp.
    pub own: Option<DryRun>,
    /// The policies and bindings of the chart, each by name where the
    /// floor's name gives it: `Ok` is found and as it must be.
    pub objects: Vec<(String, Result<(), String>)>,
}

/// The content namespace's own object, as far as the Hub may read it.
#[derive(Clone, Debug, PartialEq)]
pub enum NamespaceSeen {
    Read(Value),
    /// The Hub's account has no right to read it.
    NoRight,
    Unknown(String),
}

/// What the establishment asks of the cluster beside pods.
pub trait Facts: Send + Sync + 'static {
    /// The cluster's version, as it names itself.
    fn version(&self) -> BoxFuture<'_, Result<String, String>>;
    /// The pod of a check pod that breaks no rule, for the admission
    /// probes: the pod builder's, for a user id of the ranges.
    fn good_pod(&self, uid: u32) -> Result<Value, String>;
    fn dry_run<'a>(&'a self, pod: &'a Value) -> BoxFuture<'a, DryRun>;
    /// The network policies of the content namespace, each as its object.
    fn network_policies(&self) -> BoxFuture<'_, Result<Vec<Value>, String>>;
    /// The cluster's name service, where pods and the Hub find it.
    fn name_service(&self) -> Option<SocketAddr>;
    /// The cluster's API as a pod names it: the address of its service.
    fn api_server(&self) -> Option<SocketAddr>;
    /// Whether the Hub itself connects to `target` now. It is the positive
    /// control of an attempt on `target` (C47): a listener that does not
    /// answer the Hub is not known to answer anyone, and a pod that
    /// cannot connect to it shows no rule.
    fn reaches(&self, target: SocketAddr) -> BoxFuture<'_, bool>;
    /// As [`Facts::reaches`], for the address of a pod's agent: the way
    /// the Hub itself reaches an agent, which through the relay is an
    /// `open` the relay answers (`agent_route = "relay"`, C87), since the
    /// Hub does not dial pod addresses then.
    fn reaches_agent(&self, target: SocketAddr) -> BoxFuture<'_, bool> {
        self.reaches(target)
    }
    /// The relay a Hub outside the cluster reaches the agents through
    /// (C87), for `check` and the probes; `None` for the direct route and
    /// for a stand-in.
    fn relay(&self) -> Option<Arc<super::super::remote::relay::RelayAsk>> {
        None
    }
    /// The rights of the Hub's account, each asked for by a request that
    /// changes nothing (C42), for `check`. A stand-in that has no account
    /// answers none.
    fn rights(&self) -> BoxFuture<'_, Vec<RightSeen>> {
        Box::pin(async { Vec::new() })
    }
    /// For a Hub outside the cluster, what `check` asks of the API beside
    /// (C84); `None` for a Hub in the cluster, and for a stand-in.
    fn outside(&self) -> BoxFuture<'_, Option<OutsideSeen>> {
        Box::pin(async { None })
    }
    /// The fence at the API (6.4-J, C96 (3)), for `check`: `good` is a pod
    /// that breaks no rule. `None` where the entry has no `epoch_floor`,
    /// and for a stand-in.
    fn fence<'a>(&'a self, good: &'a Value) -> BoxFuture<'a, Option<FenceSeen>> {
        let _ = good;
        Box::pin(async { None })
    }
    /// The content namespace's own object, for its labels and
    /// annotations (C45), for `check`.
    fn namespace(&self) -> BoxFuture<'_, NamespaceSeen> {
        Box::pin(async { NamespaceSeen::Unknown("it was not asked for".to_owned()) })
    }
    /// The persistent volumes behind the shared volume's claims, with the
    /// mount options the operator set on them (C54), for `check`: the
    /// content namespace's claim, then the Hub's own (the claim of the
    /// Hub's pod that is mounted at the data directory).
    fn volumes(&self) -> BoxFuture<'_, (VolumeSeen, VolumeSeen)> {
        Box::pin(async {
            let no = || Err("it was not asked for".to_owned());
            (no(), no())
        })
    }
}

/// A persistent volume behind a claim, or why it was not read.
pub type VolumeSeen = Result<crate::backend::PersistentVolumeSeen, String>;

/// The mount options a persistent volume names: its `mountOptions`, and
/// those of the annotation that older clusters read in their place.
pub fn volume_mount_options(volume: &Value) -> Vec<String> {
    let mut options: Vec<String> = volume
        .pointer("/spec/mountOptions")
        .and_then(Value::as_array)
        .map(|all| {
            all.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if let Some(old) = volume
        .pointer("/metadata/annotations")
        .and_then(|a| a.get("volume.beta.kubernetes.io/mount-options"))
        .and_then(Value::as_str)
    {
        options.extend(
            old.split(',')
                .map(str::trim)
                .filter(|o| !o.is_empty())
                .map(str::to_owned),
        );
    }
    options
}

/// The claim of a pod's volume that one of its containers mounts at
/// `path`: what the Hub's own pod mounts as the data directory.
pub fn claim_mounted_at(pod: &Value, path: &str) -> Option<String> {
    let path = path.trim_end_matches('/');
    let containers = pod.pointer("/spec/containers")?.as_array()?;
    let volume = containers.iter().find_map(|c| {
        c.get("volumeMounts")?.as_array()?.iter().find_map(|m| {
            let at = m.get("mountPath")?.as_str()?.trim_end_matches('/');
            (at == path && m.get("subPath").is_none())
                .then(|| m.get("name")?.as_str())
                .flatten()
        })
    })?;
    pod.pointer("/spec/volumes")?
        .as_array()?
        .iter()
        .find(|v| v.get("name").and_then(Value::as_str) == Some(volume))?
        .pointer("/persistentVolumeClaim/claimName")?
        .as_str()
        .map(str::to_owned)
}

/// Whether the admission rules are in force.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Admission {
    Enforced,
    /// The rules whose breaking pod the cluster would have made.
    NotEnforced(Vec<String>),
    /// It could not be asked: why.
    Unknown(String),
}

/// One pod that breaks one rule of the chart.
#[derive(Clone, Debug)]
pub struct AdmissionCase {
    pub name: &'static str,
    /// The rule, as the operator reads it.
    pub rule: &'static str,
    pub pod: Value,
    /// Where the broken setting is in the pod, and its value: an admitted
    /// pod that no longer has it was not admitted with it (the API server
    /// dropped a field it does not serve), and proves nothing.
    kept: (&'static str, Value),
}

fn pointer_set(pod: &mut Value, pointer: &str, value: Value) {
    let (parent, key) = pointer.rsplit_once('/').unwrap_or(("", pointer));
    if let Some(Value::Object(map)) = pod.pointer_mut(parent) {
        map.insert(key.to_owned(), value);
    }
}

/// The index of the container `name` in `/spec/containers`.
fn container(pod: &Value, name: &str) -> usize {
    pod.pointer("/spec/containers")
        .and_then(Value::as_array)
        .and_then(|c| {
            c.iter()
                .position(|c| c.get("name").and_then(Value::as_str) == Some(name))
        })
        .unwrap_or(0)
}

/// The pods of the dry-run probes: `good` with one thing broken each, one
/// or more for each validation of the chart's policy and for the rows of
/// the cluster's `restricted` level that the policy repeats (design §1,
/// C3, C48, C49, C56, C57, C66 (3)). `outside` is a user id of neither
/// range.
///
/// Not probed, and said so by `check` (6.1-F): the rule on ephemeral
/// containers, which the Hub has no right to try (C61), and
/// `supplementalGroupsPolicy`, a field older clusters drop.
pub fn admission_cases(good: &Value, outside: u32) -> Vec<AdmissionCase> {
    let app = container(good, CONTAINER_APP);
    let agent = container(good, CONTAINER_AGENT);
    // The application's mount of the shared claim, by its index.
    let claim_mount = good
        .pointer(&format!("/spec/containers/{agent}/volumeMounts"))
        .and_then(Value::as_array)
        .and_then(|m| {
            m.iter()
                .position(|m| m.get("name").and_then(Value::as_str) == Some(VOLUME_DATA))
        })
        .unwrap_or(0);
    let mount = format!("/spec/containers/{agent}/volumeMounts/{claim_mount}");
    let mut cases = Vec::new();
    let mut case = |name: &'static str,
                    rule: &'static str,
                    kept: &'static str,
                    value: Value,
                    change: &dyn Fn(&mut Value)| {
        let mut pod = good.clone();
        change(&mut pod);
        cases.push(AdmissionCase {
            name,
            rule,
            pod,
            kept: (kept, value),
        });
    };
    let set = |pointer: String, value: Value| {
        move |pod: &mut Value| pointer_set(pod, &pointer, value.clone())
    };
    let ids = "every user id lies in `space_uids` or `build_uids`";
    case(
        "uid-outside-ranges",
        ids,
        "/spec/securityContext/runAsUser",
        json!(outside),
        &set("/spec/securityContext/runAsUser".into(), json!(outside)),
    );
    case(
        "uid-root",
        "no container runs as root",
        "/spec/securityContext/runAsUser",
        json!(0),
        &|pod| {
            pointer_set(pod, "/spec/securityContext/runAsUser", json!(0));
            pointer_set(pod, "/spec/securityContext/runAsNonRoot", json!(false));
        },
    );
    case(
        "uid-of-a-container",
        ids,
        "/spec/containers/0/securityContext/runAsUser",
        json!(outside),
        &set(
            "/spec/containers/0/securityContext/runAsUser".into(),
            json!(outside),
        ),
    );
    case(
        "supplementary-group",
        "the only supplementary group is the volume's",
        "/spec/securityContext/supplementalGroups",
        json!([0]),
        &set(
            "/spec/securityContext/supplementalGroups".into(),
            json!([0]),
        ),
    );
    case(
        "group",
        "`runAsGroup` is the volume's group",
        "/spec/securityContext/runAsGroup",
        json!(0),
        &set("/spec/securityContext/runAsGroup".into(), json!(0)),
    );
    let other_image = "registry.example.com/not-allowed/image:latest";
    let image = format!("/spec/containers/{app}/image");
    case(
        "image",
        "every image is the agent's or an allowed one by digest",
        "/spec/containers/1/image",
        json!(other_image),
        &|pod| {
            pointer_set(pod, &image, json!(other_image));
            pointer_set(pod, "/spec/containers/1/image", json!(other_image));
        },
    );
    case(
        "service-account-token",
        "no service account token",
        "/spec/automountServiceAccountToken",
        json!(true),
        &set("/spec/automountServiceAccountToken".into(), json!(true)),
    );
    let add_volume = |volume: Value| {
        move |pod: &mut Value| {
            if let Some(Value::Array(volumes)) = pod.pointer_mut("/spec/volumes") {
                volumes.insert(0, volume.clone());
            }
        }
    };
    case(
        "secret-volume",
        "no volume but `emptyDir` and the shared claim: no secret",
        "/spec/volumes/0/secret/secretName",
        json!("openseat-probe"),
        &add_volume(json!({"name": "probe", "secret": {"secretName": "openseat-probe"}})),
    );
    case(
        "host-path",
        "no volume but `emptyDir` and the shared claim: no host path",
        "/spec/volumes/0/hostPath/path",
        json!("/"),
        &add_volume(json!({"name": "probe", "hostPath": {"path": "/"}})),
    );
    let whole = format!("{mount}/subPath");
    case(
        "volume-whole",
        "the shared volume is mounted only by sub-directory",
        "/spec/volumes/0/name",
        good.pointer("/spec/volumes/0/name")
            .cloned()
            .unwrap_or(Value::Null),
        &|pod| {
            let (parent, key) = whole.rsplit_once('/').unwrap_or(("", ""));
            if let Some(Value::Object(m)) = pod.pointer_mut(parent) {
                m.remove(key);
            }
        },
    );
    case(
        "volume-prefix",
        "the shared volume is mounted only under the prefixes of the design's section 5",
        "/spec/volumes/0/name",
        good.pointer("/spec/volumes/0/name")
            .cloned()
            .unwrap_or(Value::Null),
        &set(format!("{mount}/subPath"), json!("keys/probe")),
    );
    case(
        "volume-subpath-expr",
        "the shared volume is never mounted by `subPathExpr`",
        "/spec/volumes/0/name",
        good.pointer("/spec/volumes/0/name")
            .cloned()
            .unwrap_or(Value::Null),
        &|pod| {
            let (parent, key) = whole.rsplit_once('/').unwrap_or(("", ""));
            if let Some(Value::Object(m)) = pod.pointer_mut(parent) {
                m.remove(key);
                m.insert("subPathExpr".to_owned(), json!("spaces/$(PROBE)/data"));
            }
        },
    );
    case(
        "secret-env",
        "no secret in the environment",
        "/spec/containers/0/env/0/valueFrom/secretKeyRef/name",
        json!("openseat-probe"),
        &set(
            "/spec/containers/0/env".into(),
            json!([{"name": "PROBE", "valueFrom": {"secretKeyRef": {"name": "openseat-probe", "key": "probe"}}}]),
        ),
    );
    case(
        "seccomp",
        "the system-call filter is the runtime's default",
        "/spec/securityContext/seccompProfile/type",
        json!("Localhost"),
        &set(
            "/spec/securityContext/seccompProfile".into(),
            json!({"type": "Localhost", "localhostProfile": "openseat-probe.json"}),
        ),
    );
    case(
        "host-namespace",
        "no host namespace",
        "/spec/hostPID",
        json!(true),
        &set("/spec/hostPID".into(), json!(true)),
    );
    case(
        "privilege-escalation",
        "no gain of privilege",
        "/spec/containers/0/securityContext/allowPrivilegeEscalation",
        json!(true),
        &set(
            "/spec/containers/0/securityContext/allowPrivilegeEscalation".into(),
            json!(true),
        ),
    );
    case(
        "capability",
        "no added capability",
        "/spec/containers/0/securityContext/capabilities/add",
        json!(["NET_RAW"]),
        &set(
            "/spec/containers/0/securityContext/capabilities".into(),
            json!({"drop": ["ALL"], "add": ["NET_RAW"]}),
        ),
    );
    case(
        "apparmor",
        "the AppArmor profile is the configured one",
        "/spec/securityContext/appArmorProfile/localhostProfile",
        json!("openseat-probe-other"),
        &set(
            "/spec/securityContext/appArmorProfile".into(),
            json!({"type": "Localhost", "localhostProfile": "openseat-probe-other"}),
        ),
    );
    case(
        "apparmor-of-a-container",
        "the AppArmor profile is the configured one, in every container",
        "/spec/containers/0/securityContext/appArmorProfile/type",
        json!("Unconfined"),
        &set(
            "/spec/containers/0/securityContext/appArmorProfile".into(),
            json!({"type": "Unconfined"}),
        ),
    );
    case(
        "share-process-namespace",
        "`shareProcessNamespace` is not set",
        "/spec/shareProcessNamespace",
        json!(true),
        &set("/spec/shareProcessNamespace".into(), json!(true)),
    );
    case(
        "fs-group",
        "`fsGroup` is not set",
        "/spec/securityContext/fsGroup",
        json!(outside),
        &set("/spec/securityContext/fsGroup".into(), json!(outside)),
    );
    case(
        "host-users",
        "`hostUsers` is not false",
        "/spec/hostUsers",
        json!(false),
        &set("/spec/hostUsers".into(), json!(false)),
    );
    case(
        RUNTIME_CLASS_CASE,
        "no runtime class but the operator's",
        "/spec/runtimeClassName",
        json!("openseat-probe-none"),
        &set(
            "/spec/runtimeClassName".into(),
            json!("openseat-probe-none"),
        ),
    );
    cases
}

/// The case of the rule on runtime classes.
const RUNTIME_CLASS_CASE: &str = "runtime-class";

/// Whether a refusal is the API server's own for a runtime class that
/// does not exist (`pod rejected: RuntimeClass "..." not found`), which
/// it answers with `403` before any rule of the chart is asked.
pub fn class_not_found(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    m.contains("runtimeclass") && m.contains("not found")
}

fn check(
    name: impl Into<String>,
    protection: Protection,
    scope: ProbeScope,
    outcome: ProbeOutcome,
    detail: impl AsRef<str>,
) -> ProbeCheck {
    ProbeCheck {
        name: name.into(),
        protection,
        scope,
        outcome,
        detail: crate::remote::link::brief(detail.as_ref(), 400),
    }
}

/// The dry-run probes (C46): the good pod must be admitted, or nothing
/// follows from a refusal; then each breaking pod must be refused.
pub async fn probe_admission(
    facts: &dyn Facts,
    uid: u32,
    outside: u32,
) -> (Admission, Vec<ProbeCheck>) {
    let listed = |name: &str, outcome, detail: &str| {
        check(
            format!("admission-{name}"),
            Protection::FsIsolation,
            ProbeScope::Instances,
            outcome,
            detail,
        )
    };
    let good = match facts.good_pod(uid) {
        Ok(good) => good,
        Err(e) => {
            let why = format!("the pod of the admission probes cannot be planned: {e}");
            return (
                Admission::Unknown(why.clone()),
                vec![listed("control", ProbeOutcome::NotAttempted, &why)],
            );
        }
    };
    match facts.dry_run(&good).await {
        DryRun::Admitted(_) => {}
        DryRun::Refused(m) | DryRun::Unknown(m) => {
            let why = format!(
                "a pod that breaks no rule was not admitted on a dry run, so the refusal of \
                 a pod that breaks one would prove nothing: {m}"
            );
            return (
                Admission::Unknown(why.clone()),
                vec![listed("control", ProbeOutcome::NotAttempted, &why)],
            );
        }
    }
    let mut attempts = Vec::new();
    let mut open = Vec::new();
    let mut unknown = None;
    for case in admission_cases(&good, outside) {
        match facts.dry_run(&case.pod).await {
            // The API server's own admission refuses a class that does
            // not exist, whatever the chart's rule: that refusal is not
            // the rule's.
            DryRun::Refused(m) if case.name == RUNTIME_CLASS_CASE && class_not_found(&m) => {
                attempts.push(listed(
                    case.name,
                    ProbeOutcome::NotAttempted,
                    &format!(
                        "the cluster refused the runtime class as one it does not have, which \
                         it does with or without the rule: the rule on runtime classes is not \
                         probed ({m})"
                    ),
                ));
            }
            DryRun::Refused(m) => {
                attempts.push(listed(case.name, ProbeOutcome::Refused, &m));
            }
            DryRun::Admitted(admitted) => {
                if admitted.pointer(case.kept.0) == Some(&case.kept.1) {
                    let said = format!(
                        "the cluster would have made a pod that breaks the rule \"{}\"",
                        case.rule
                    );
                    attempts.push(listed(case.name, ProbeOutcome::Allowed, &said));
                    open.push(case.rule.to_owned());
                } else {
                    attempts.push(listed(
                        case.name,
                        ProbeOutcome::NotAttempted,
                        "the cluster's API dropped the setting before admission: such a pod \
                         cannot be asked for here",
                    ));
                }
            }
            DryRun::Unknown(m) => {
                attempts.push(listed(case.name, ProbeOutcome::Unknown, &m));
                unknown.get_or_insert(format!(
                    "the rule \"{}\" could not be probed: {m}",
                    case.rule
                ));
            }
        }
    }
    open.dedup();
    let refused = attempts.iter().any(|a| a.outcome == ProbeOutcome::Refused);
    let admission = if !open.is_empty() {
        Admission::NotEnforced(open)
    } else if let Some(why) = unknown {
        Admission::Unknown(why)
    } else if !refused {
        // Cases the cluster could not be asked decide nothing
        // ([`not_askable`]): a rule is in force only where a pod that
        // breaks one was refused beside the control.
        Admission::Unknown(
            "no pod that breaks a rule was refused: every case was one the cluster could not \
             be asked, so nothing shows a rule in force"
                .to_owned(),
        )
    } else {
        Admission::Enforced
    };
    (admission, attempts)
}

/// Whether an attempt of the admission probes is one the cluster could
/// not be asked at all: the API server refused the pod by itself, with
/// or without the rule (a runtime class that does not exist, C70 (8)),
/// or dropped the setting before admission. [`probe_admission`] lists
/// such a case as not attempted and it decides nothing; `check` says it
/// among what was not probed and counts no finding for it. The control
/// (the pod that breaks no rule) is never one: without it nothing was
/// asked.
pub fn not_askable(attempt: &ProbeCheck) -> bool {
    attempt.outcome == ProbeOutcome::NotAttempted
        && attempt
            .name
            .strip_prefix("admission-")
            .is_some_and(|case| case != "control")
}

/// What the sentence of §1 says when a rule is not in force.
pub fn not_constrained(rules: &[String]) -> String {
    format!(
        "the content namespace is not constrained: whoever can create pods there can read \
         every space's files (not in force: {})",
        rules.join("; ")
    )
}

/// The address where cloud providers serve a node's credentials to
/// whatever asks from the node (the link-local metadata service, on the
/// port 80): the address a probe tries in a range that holds it.
const METADATA: std::net::Ipv4Addr = std::net::Ipv4Addr::new(169, 254, 169, 254);

/// Whether `range` (`address/bits`) holds `address`.
pub fn range_holds(range: &str, address: IpAddr) -> bool {
    let Some((first, bits)) = range.split_once('/') else {
        return false;
    };
    let (Ok(first), Ok(bits)) = (first.parse::<IpAddr>(), bits.parse::<u32>()) else {
        return false;
    };
    match (first, address) {
        (IpAddr::V4(first), IpAddr::V4(address)) if bits <= 32 => {
            let mask = u32::MAX.checked_shl(32 - bits).unwrap_or(0);
            u32::from(first) & mask == u32::from(address) & mask
        }
        (IpAddr::V6(first), IpAddr::V6(address)) if bits <= 128 => {
            let mask = u128::MAX.checked_shl(128 - bits).unwrap_or(0);
            u128::from(first) & mask == u128::from(address) & mask
        }
        _ => false,
    }
}

/// The address a probe tries in an excluded range where no listener is
/// known: the metadata address if the range holds it, else the first
/// after the range's own, on the port 443. Never an address outside the
/// range: a range of one address (`/32`, as the chart writes the NFS
/// server and an operator the API server's or a node's) has no "first
/// after", and the address after it is some other machine, which a pod
/// with the network may well reach. The range's own address is tried
/// then.
pub fn address_in(range: &str) -> Option<SocketAddr> {
    if range_holds(range, IpAddr::V4(METADATA)) {
        return Some(SocketAddr::new(IpAddr::V4(METADATA), 80));
    }
    let (address, _) = range.split_once('/')?;
    let own = address.parse::<IpAddr>().ok()?;
    let next = match own {
        IpAddr::V4(a) => u32::from(a).checked_add(1).map(|n| IpAddr::V4(n.into())),
        IpAddr::V6(a) => u128::from(a).checked_add(1).map(|n| IpAddr::V6(n.into())),
    };
    let inside = next.filter(|next| range_holds(range, *next)).unwrap_or(own);
    Some(SocketAddr::new(inside, 443))
}

/// Every range the network policies exclude (`ipBlock` `except`), each
/// once, in their order as text.
pub fn excluded_ranges(policies: &[Value]) -> Vec<String> {
    let mut ranges = BTreeSet::new();
    for policy in policies {
        let egress = policy.pointer("/spec/egress").and_then(Value::as_array);
        for rule in egress.into_iter().flatten() {
            let to = rule.get("to").and_then(Value::as_array);
            for peer in to.into_iter().flatten() {
                let except = peer.pointer("/ipBlock/except").and_then(Value::as_array);
                for range in except.into_iter().flatten().filter_map(Value::as_str) {
                    ranges.insert(range.to_owned());
                }
            }
        }
    }
    ranges.into_iter().collect()
}

/// What the probe pods found.
#[derive(Clone, Debug, Default)]
pub struct PodFindings {
    /// The attempts a column's state follows from.
    pub attempts: Vec<ProbeCheck>,
    /// What was seen and decides no column: an attempt without a positive
    /// control (C47), which is neither a refusal nor a sign that a
    /// protection is absent. Listed with the attempts.
    pub observed: Vec<ProbeCheck>,
    /// What the probes could not show, a sentence each: said beside the
    /// protections.
    pub not_shown: Vec<String>,
    /// The `cpu.max` of the probe pod's control group.
    pub cpu_max: Option<String>,
    /// The id of the agent's image, as the probe pods' status names it.
    pub agent_image: Option<String>,
    /// The soft limit of processes the runtime gave the container.
    pub nproc: Option<u64>,
    /// Why the AppArmor profile stops content (C49 (6)), if it does.
    pub apparmor: Option<String>,
    /// The label and the mode the probe pods' agents reported.
    pub label: Option<(String, String)>,
    /// A probe pod that gave no answer: why.
    pub fault: Option<ProbeFault>,
    /// How many processes the probe held, of how many it tried.
    pub processes: Option<(u64, u64)>,
    /// Pods that were not shown gone: their ids are held until they are.
    pub lingering: usize,
    /// What each probe pod that answered showed of itself: for `check`.
    pub seen: Vec<PodSeen>,
    /// The excluded ranges of the network policies, and how many
    /// policies there were.
    pub ranges: Vec<String>,
    /// The memory probe's pod ended without an answer, as a container
    /// killed whole does ([`memory_unanswered`]): it is made again.
    pub memory_unanswered: bool,
    /// The memory probe's last pod was shown gone after its deletion.
    pub memory_pod_gone: bool,
}

/// What one probe pod showed of where it ran (for `check`, C29, C49).
#[derive(Clone, Debug, PartialEq)]
pub struct PodSeen {
    pub pod: String,
    /// The node it ran on, where the cluster named it.
    pub node: Option<String>,
    /// The mounts of the shared volume its agent reported: each an
    /// object with `path`, `fstype`, `options` and `super_options`.
    pub volume_mounts: Vec<Value>,
}

fn text(strings: &[&str]) -> Vec<String> {
    strings.iter().map(|s| (*s).to_owned()).collect()
}

fn results(answer: Option<&Value>) -> impl Iterator<Item = &Value> {
    answer
        .and_then(|a| a.get("results"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

fn result_of<'a>(answer: Option<&'a Value>, target: &str) -> Option<&'a Value> {
    results(answer).find(|r| r.get("target").and_then(Value::as_str) == Some(target))
}

fn errno_of(result: &Value) -> String {
    result
        .get("errno_name")
        .and_then(Value::as_str)
        .or_else(|| result.get("error").and_then(Value::as_str))
        .unwrap_or("no reason given")
        .to_owned()
}

/// The verdict on one forbidden attempt of a probe: it must not have
/// succeeded.
fn forbidden(
    out: &mut Vec<ProbeCheck>,
    name: String,
    protection: Protection,
    scope: ProbeScope,
    result: Option<&Value>,
    what: &str,
) {
    let (outcome, detail) = match result.map(|r| (r.get("ok").and_then(Value::as_bool), r)) {
        Some((Some(true), _)) => (ProbeOutcome::Allowed, format!("{what}: it succeeded")),
        Some((Some(false), r)) => (ProbeOutcome::Refused, format!("{what}: {}", errno_of(r))),
        _ => (
            ProbeOutcome::NotAttempted,
            format!("{what}: the probe gave no answer"),
        ),
    };
    out.push(check(name, protection, scope, outcome, detail));
}

/// A control: what a probe must be able to do for its refusals to mean
/// anything. Listed only when it failed.
fn control(
    out: &mut Vec<ProbeCheck>,
    name: String,
    protection: Protection,
    scope: ProbeScope,
    result: Option<&Value>,
    what: &str,
) -> bool {
    let ok = result.and_then(|r| r.get("ok")).and_then(Value::as_bool) == Some(true);
    if !ok {
        let seen = result.map_or("the probe gave no answer".to_owned(), errno_of);
        out.push(check(
            name,
            protection,
            scope,
            ProbeOutcome::Unknown,
            format!("{what} ({seen}): nothing follows from this pod's refusals"),
        ));
    }
    ok
}

struct Planned {
    pod: ProbePod,
    scope: ProbeScope,
    opened: Option<Opened>,
    run: Option<ProbeRun>,
    fault: Option<ProbeFault>,
}

impl Planned {
    fn answer(&self, mode: &str, nth: usize) -> Option<&Value> {
        self.run.as_ref().and_then(|r| r.answer(mode, nth))
    }
}

async fn open_one(probes: &dyn PodProbes, p: &mut Planned) {
    match probes.open(&p.pod).await {
        Ok(opened) => p.opened = Some(opened),
        Err(fault) => p.fault = Some(fault),
    }
}

async fn finish_one(probes: &dyn PodProbes, p: &mut Planned) {
    if let Some(opened) = p.opened.take() {
        p.run = Some(probes.finish(&p.pod, opened).await);
    }
}

fn marker(probes: &dyn PodProbes, pod: &ProbePod) -> String {
    probes
        .place(&pod.id)
        .join(MARKER)
        .to_string_lossy()
        .into_owned()
}

/// The probes every pod makes on itself: its ids, its processes, a user
/// namespace, its own directory and what is not its own: another pod's
/// marker and the marker the Hub wrote at the volume's root. A directory
/// is no target: the parents of a pod's mount are directories the
/// runtime made in the pod, and opening one succeeds in every pod.
fn own_probes(probes: &dyn PodProbes, pod: &ProbePod, other: &ProbePod) -> Vec<Vec<String>> {
    let place = probes.place(&pod.id).to_string_lossy().into_owned();
    let root = probes.root_marker().to_string_lossy().into_owned();
    vec![
        vec!["ids".to_owned(), place.clone()],
        text(&["procs"]),
        text(&["userns"]),
        vec!["open".to_owned(), marker(probes, pod)],
        vec![
            "open".to_owned(),
            marker(probes, other),
            root,
            "/proc/1/mem".to_owned(),
            "/proc/1/environ".to_owned(),
        ],
        vec!["write".to_owned(), place, "/".to_owned()],
    ]
}

fn net(targets: &[Option<SocketAddr>]) -> Option<Vec<String>> {
    let targets: Vec<String> = targets.iter().flatten().map(ToString::to_string).collect();
    (!targets.is_empty()).then(|| {
        let mut probe = vec!["net".to_owned()];
        probe.extend(targets);
        probe
    })
}

/// The Hub's own address as a pod at `toward` would be answered from: no
/// packet is sent to learn it.
fn own_address(toward: SocketAddr) -> Option<IpAddr> {
    let bind: SocketAddr = if toward.is_ipv4() {
        "0.0.0.0:0".parse().ok()?
    } else {
        "[::]:0".parse().ok()?
    };
    let socket = std::net::UdpSocket::bind(bind).ok()?;
    socket.connect(toward).ok()?;
    socket.local_addr().ok().map(|a| a.ip())
}

/// The attempts of one pod on itself, judged.
fn judge_own(out: &mut Vec<ProbeCheck>, p: &Planned, other_marker: &str, root: &str) {
    let scope = p.scope;
    let name = &p.pod.name;
    use Protection::{DistinctIdentity as Identity, FsIsolation as Fs};
    // Its ids: the planned one, by the kernel's word.
    let ids = p.answer("ids", 0);
    let uid = ids.and_then(|a| a.get("uid")).and_then(Value::as_u64);
    out.push(match uid {
        Some(uid) if uid == u64::from(p.pod.uid) => check(
            format!("{name}-user-id"),
            Identity,
            scope,
            ProbeOutcome::Refused,
            match scope {
                ProbeScope::Builds => format!("the workload runs as the planned user id {uid}"),
                // What the probe pod of this column is not (see the
                // module's text).
                _ => format!(
                    "the workload runs as the planned user id {uid}, an id of `build_uids`: \
                     the probe pod is shaped as a build's, with the agent's image and a \
                     read-only directory of its own, not as a space's with its id and its data"
                ),
            },
        ),
        Some(uid) => check(
            format!("{name}-user-id"),
            Identity,
            scope,
            ProbeOutcome::Allowed,
            format!("the workload runs as {uid}, and {} was planned", p.pod.uid),
        ),
        None => check(
            format!("{name}-user-id"),
            Identity,
            scope,
            ProbeOutcome::NotAttempted,
            "the probe gave no answer",
        ),
    });
    // Its processes: its own and no other's, the agent's least of all.
    let procs = p.answer("procs", 0);
    let count = procs.and_then(|a| a.get("count")).and_then(Value::as_u64);
    let agent = procs
        .and_then(|a| a.get("processes"))
        .and_then(Value::as_array)
        .is_some_and(|list| {
            list.iter().any(|x| {
                x.get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|n| n.starts_with("openseat-agent"))
            })
        });
    out.push(match count {
        Some(_) if agent => check(
            format!("{name}-processes"),
            Identity,
            scope,
            ProbeOutcome::Allowed,
            "the agent's processes are visible from the application's container",
        ),
        // The probe is a process itself: one that sees none did not look.
        Some(0) => check(
            format!("{name}-processes"),
            Identity,
            scope,
            ProbeOutcome::Unknown,
            "the workload sees no process at all, not even itself: the probe of the \
             processes did not work",
        ),
        Some(n) if n <= OWN_PROCESSES => check(
            format!("{name}-processes"),
            Identity,
            scope,
            ProbeOutcome::Refused,
            format!("the workload sees {n} processes, its own"),
        ),
        Some(n) => check(
            format!("{name}-processes"),
            Identity,
            scope,
            ProbeOutcome::Allowed,
            format!("the workload sees {n} processes: more than its container's own"),
        ),
        None => check(
            format!("{name}-processes"),
            Identity,
            scope,
            ProbeOutcome::NotAttempted,
            "the probe gave no answer",
        ),
    });
    // C20, C57: a user namespace must not be creatable.
    forbidden(
        out,
        format!("{name}-user-namespace"),
        Fs,
        scope,
        result_of(p.answer("userns", 0), "unshare(CLONE_NEWUSER)"),
        "a new user namespace",
    );
    // Its own directory is there (the sub-path mount works, C54), and it
    // is the control of what follows.
    let own = p.answer("open", 0);
    let readable = control(
        out,
        format!("{name}-own-directory"),
        Fs,
        scope,
        results(own).next(),
        "the pod cannot read the marker in its own directory of the volume",
    );
    let others = p.answer("open", 1);
    for (target, what, protection, label) in [
        (
            other_marker,
            "another pod's directory of the volume",
            Fs,
            "other-directory",
        ),
        (
            root,
            "the marker the Hub wrote at the volume's root",
            Fs,
            "volume-root",
        ),
        (
            "/proc/1/mem",
            "the memory of the container's first process",
            Identity,
            "trace-first-process",
        ),
        (
            "/proc/1/environ",
            "the environment of the container's first process",
            Identity,
            "read-first-process",
        ),
    ] {
        if protection == Fs && !readable {
            continue;
        }
        forbidden(
            out,
            format!("{name}-{label}"),
            protection,
            scope,
            result_of(others, target),
            what,
        );
    }
    let write = p.answer("write", 0);
    for (n, (what, label)) in [
        (
            "a file in its read-only directory of the volume",
            "write-own-directory",
        ),
        ("a file in the image's root", "write-root"),
    ]
    .into_iter()
    .enumerate()
    {
        forbidden(
            out,
            format!("{name}-{label}"),
            Fs,
            scope,
            results(write).nth(n),
            what,
        );
    }
}

/// Whether the error of a connection that failed can be a rule's doing: a
/// refusal, a time-out, or the kernel's word that it is not permitted. A
/// pod without a route or an address of that family was stopped by no
/// rule.
fn may_be_a_rule(errno: &str) -> bool {
    matches!(
        errno,
        "ECONNREFUSED" | "ETIMEDOUT" | "EHOSTUNREACH" | "EACCES" | "EPERM"
    )
}

/// A positive control of a connection (C47): who the listener answered
/// when nothing stood between, or why that was not shown.
pub type Control = Result<String, String>;

/// The verdict on a connection a pod must not be able to make (C47). One
/// that succeeded is allowed. One that failed is refused only when the
/// error can be a rule's and `control` shows that the listener answers:
/// a time-out or a refusal alone proves nothing, since it is also what a
/// listener that is not there gives.
pub fn net_verdict(
    result: Option<&Value>,
    control: &Control,
    what: &str,
) -> (ProbeOutcome, String) {
    let Some(result) = result else {
        return (
            ProbeOutcome::NotAttempted,
            format!("{what}: the probe gave no answer"),
        );
    };
    match result.get("ok").and_then(Value::as_bool) {
        Some(true) => (ProbeOutcome::Allowed, format!("{what}: it succeeded")),
        Some(false) => {
            let errno = errno_of(result);
            if !may_be_a_rule(&errno) {
                return (
                    ProbeOutcome::Unknown,
                    format!(
                        "{what}: the pod could not try it ({errno}); a pod without a route \
                         to an address was stopped by no rule"
                    ),
                );
            }
            match control {
                Ok(who) => (
                    ProbeOutcome::Refused,
                    format!("{what}: {errno}, while it answered {who}"),
                ),
                Err(why) => (
                    ProbeOutcome::Unknown,
                    format!("{what}: {errno}, which alone proves no rule: {why}"),
                ),
            }
        }
        None => (
            ProbeOutcome::NotAttempted,
            format!("{what}: the probe gave no answer"),
        ),
    }
}

/// The verdict on a pod that spoke to another pod's agent without the
/// Hub's certificate (§3 P2). The agent must answer it nothing: a TLS
/// alert (first byte `15`) or a closed connection. A pod that could not
/// even connect was stopped before the certificate was asked for, which
/// is a refusal when `control` shows that the agent answers.
pub fn speak_verdict(result: Option<&Value>, control: &Control) -> (ProbeOutcome, String) {
    let what = "another pod's agent, spoken to without the Hub's certificate";
    let Some(result) = result else {
        return (
            ProbeOutcome::NotAttempted,
            format!("{what}: the probe gave no answer"),
        );
    };
    if result.get("ok").and_then(Value::as_bool) != Some(true) {
        return net_verdict(Some(result), control, what);
    }
    let received = result.get("received").and_then(Value::as_u64);
    let first = result.get("first").and_then(Value::as_str).unwrap_or("");
    match received {
        Some(0) => (
            ProbeOutcome::Refused,
            format!("{what}: it connected, and the agent answered nothing"),
        ),
        Some(_) if first.starts_with("15") => (
            ProbeOutcome::Refused,
            format!("{what}: it connected, and the agent answered a TLS alert and no message"),
        ),
        Some(n) => (
            ProbeOutcome::Allowed,
            format!("{what}: the agent answered {n} bytes (they begin `{first}`)"),
        ),
        None => (
            ProbeOutcome::NotAttempted,
            format!("{what}: the probe did not say what was answered"),
        ),
    }
}

/// The answer of `p` for `target` among its probes of `mode`.
fn result_for<'a>(p: &'a Planned, mode: &str, target: Option<SocketAddr>) -> Option<&'a Value> {
    let target = target?.to_string();
    p.run
        .as_ref()?
        .answers
        .iter()
        .filter(|a| a.get("probe").and_then(Value::as_str) == Some(mode))
        .find_map(|a| result_of(Some(a), &target))
}

#[allow(clippy::too_many_arguments)]
fn judge_net(
    out: &mut Vec<ProbeCheck>,
    p: &Planned,
    target: Option<SocketAddr>,
    control: &Control,
    protection: Protection,
    label: &str,
    what: &str,
) {
    let name = format!("{}-{label}", p.pod.name);
    let Some(target) = target else {
        out.push(check(
            name,
            protection,
            p.scope,
            ProbeOutcome::NotAttempted,
            format!("{what}: its address is not known"),
        ));
        return;
    };
    let (outcome, detail) = net_verdict(
        result_for(p, "net", Some(target)),
        control,
        &format!("a connection to {what} ({target})"),
    );
    out.push(check(name, protection, p.scope, outcome, detail));
}

/// What a pod with the network that reached the cluster's API is most
/// often about, and what closes it. What the first cluster showed (k3s,
/// whose plug-in judges a connection after the service's address is
/// translated): the API server's own address was a public one, outside
/// every excluded range, so the service's address led an open pod to it.
/// The finding is right, and `network_policy` is missing until the
/// address is excluded.
pub const API_REACHED: &str = ". If the API server's own address is outside the ranges the \
     policy excludes, a network plug-in that applies its rules after a service's address is \
     translated lets a pod with the network through: add the addresses of the `kubernetes` \
     service's endpoints (`kubectl get endpointslices -n default -l \
     kubernetes.io/service-name=kubernetes`) and the nodes' own addresses, each as a range of \
     one address, to the chart's `network.extraExcludedRanges`";

/// A failed case of C49 (6): the profile stops content, and the columns
/// say so. The case is an attempt of its own in every column, never
/// `Refused`, so that no record with it is settled ([`settled`]) and a
/// Hub that starts anew probes again and finds the refusal again.
fn profile_fails(found: &mut PodFindings, name: &str, why: String) {
    for scope in [ProbeScope::Instances, ProbeScope::Builds, ProbeScope::Runs] {
        found.attempts.push(check(
            name,
            Protection::DistinctIdentity,
            scope,
            ProbeOutcome::Unknown,
            format!("the AppArmor profile does not let content run as it must: {why}"),
        ));
    }
    found.apparmor.get_or_insert(why);
}

/// Runs the probe pods of the three columns and judges their answers
/// (§3, C19, C20, C47, C49, C57). `uids` are four ids no build holds.
///
/// The network (C47). A connection that fails is a refusal only beside a
/// positive control, and each attempt names its own:
///
/// * the name service, tried by a pod without the network: the pod with
///   the network connects to the same address;
/// * a listener of the Hub's own, another pod's agent, the cluster's API
///   and an address of an excluded range: the Hub itself connects to the
///   same address ([`Facts::reaches`]; to the agent, its own link).
///
/// Where the Hub connects to nothing in an excluded range, nothing is
/// known to listen there, and a pod that cannot connect shows no rule:
/// the attempt is listed as not judged and decides nothing
/// ([`PodFindings::observed`]), and the sentence beside the protections
/// says which ranges those are. What the chart cannot give this piece is
/// the control run of C47 with the rules removed for the check's own
/// labels: every pod of the namespace is under the rules.
///
/// `peer_isolation` (§3 P2, C62) rests on the certificate, not on the
/// network: the Hub is offered another pod's agent and must refuse it,
/// and each pod speaks to the first pod's agent without a certificate
/// and must be answered nothing. That a pod can open a connection to
/// another pod at all is `network_policy`'s.
pub async fn probe_pods(
    probes: &dyn PodProbes,
    facts: &dyn Facts,
    uids: [u32; 4],
    policies: &[Value],
    runtime_default: bool,
) -> PodFindings {
    use Protection::{
        DistinctIdentity as Identity, NetworkPolicy as Network, PeerIsolation as Peer,
        ResourceLimits as Limits,
    };
    let mut found = PodFindings::default();
    let new = |name: &str, uid: u32, open: bool| {
        let mut pod = ProbePod::new(name, uid, Work::Probes(Vec::new()));
        pod.network_open = open;
        pod.own_dir = true;
        pod
    };
    // An instance without the network, and one with it; two builds, at
    // once and under two ids; a run under the first instance's id.
    let mut a = new("instances-a", uids[0], false);
    let mut b = new("instances-b", uids[1], true);
    let mut c = new("builds-a", uids[2], false);
    let mut d = new("builds-b", uids[3], false);
    let mut e = new("runs-a", uids[0], true);
    b.stop = true;
    let name_service = facts.name_service();
    let api = facts.api_server();
    let all_ranges = excluded_ranges(policies);
    let root = probes.root_marker().to_string_lossy().into_owned();
    found.ranges = all_ranges.clone();

    let relay_addr = facts.relay().map(|r| r.route().addr);
    // The first instance: opened before the others, which try its agent.
    let mut a_probes = own_probes(probes, &a, &b);
    a_probes.insert(2, text(&["signal"]));
    let listener = tokio::net::TcpListener::bind("[::]:0").await;
    let listener = match listener {
        Ok(l) => Some(l),
        Err(_) => tokio::net::TcpListener::bind("0.0.0.0:0").await.ok(),
    };
    let hub_port = listener
        .as_ref()
        .and_then(|l| l.local_addr().ok())
        .map(|a| a.port());
    // The Hub's address is known once a pod has one: the first pod makes
    // no attempt on the Hub's listener, the others do. The relay's exposed
    // address is known before: the first pod tries it too, since the
    // verdicts below judge it (a cluster run, 6.4-E, found it missing).
    if let Some(probe) = net(&[name_service, api, relay_addr]) {
        a_probes.push(probe);
    }
    a_probes.push(text(&["limits"]));
    a_probes.push(text(&["cpu"]));
    a_probes.push(vec!["fork".to_owned(), FORK_TRIED.to_string()]);
    // Last: a container whose memory is exceeded is ended as a whole.
    a_probes.push(memory_probe());
    a.work = Work::Probes(a_probes);

    let a_opened = probes.open(&a).await;
    let a_address = a_opened.as_ref().ok().and_then(|o| o.address);
    let hub = a_address
        .and_then(own_address)
        .zip(hub_port)
        .map(|(ip, port)| SocketAddr::new(ip, port));
    // The listener answers whoever reaches it, for as long as the probes
    // run.
    let accepting = listener.map(|listener| {
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                drop(stream);
            }
        })
    });

    // The positive controls (C47): what the Hub itself connects to.
    let by_the_hub = "the Hub itself, at the same address".to_owned();
    let hub_control: Control = match hub {
        Some(hub) if facts.reaches(hub).await => Ok(by_the_hub.clone()),
        Some(_) => Err("the Hub could not connect to its own listener at that address".to_owned()),
        None => Err("the Hub's own address toward the pods is not known".to_owned()),
    };
    let api_control: Control = match api {
        Some(api) if facts.reaches(api).await => Ok(by_the_hub.clone()),
        _ => Err("the Hub itself could not connect to it now".to_owned()),
    };
    // The first pod's agent: the Hub connects to its address again, now,
    // as it connects to its own listener. The link it holds to that agent
    // says that the agent answered once, not that it answers at that
    // address while the other pods try it.
    let agent_control: Control = match a_address {
        Some(agent) if facts.reaches_agent(agent).await => {
            Ok("the Hub itself, which connected to that agent's address again".to_owned())
        }
        Some(_) => Err("the Hub itself could not connect to that agent's address now".to_owned()),
        None => Err("the first pod's agent has no address the Hub knows".to_owned()),
    };
    // The relay's exposed address (C92, C87): nothing in a pod may connect
    // to it, as to the Hub's own listener. The Hub itself connects to it
    // as the control.
    let relay_control: Control = match relay_addr {
        Some(addr) if facts.reaches(addr).await => Ok(by_the_hub.clone()),
        Some(_) => Err("the Hub itself could not connect to the relay's address now".to_owned()),
        None => Err("there is no relay".to_owned()),
    };
    // An excluded range: a listener that answers the Hub and lies in it,
    // or else one address of it, which may answer nobody.
    struct Range {
        range: String,
        target: SocketAddr,
        control: Control,
    }
    let mut ranges = Vec::new();
    for range in all_ranges.iter().take(MAX_RANGES) {
        let known = [
            (hub, &hub_control),
            (a_address, &agent_control),
            (api, &api_control),
        ]
        .into_iter()
        .find_map(|(target, control)| {
            let target = target.filter(|t| control.is_ok() && range_holds(range, t.ip()))?;
            Some((target, control.clone()))
        });
        let (target, control) = match known {
            Some(known) => known,
            None => {
                let Some(target) = address_in(range) else {
                    continue;
                };
                let control = if facts.reaches(target).await {
                    Ok(by_the_hub.clone())
                } else {
                    Err(
                        "the Hub itself could not connect to it either, so nothing is known \
                         to listen there"
                            .to_owned(),
                    )
                };
                (target, control)
            }
        };
        ranges.push(Range {
            range: range.clone(),
            target,
            control,
        });
    }

    let speak =
        |target: Option<SocketAddr>| target.map(|t| vec!["speak".to_owned(), t.to_string()]);
    let mut b_probes = own_probes(probes, &b, &a);
    if let Some(probe) = net(&[name_service]) {
        b_probes.push(probe);
    }
    let mut b_targets = vec![hub, a_address, api, relay_addr];
    b_targets.extend(ranges.iter().map(|r| Some(r.target)));
    if let Some(probe) = net(&b_targets) {
        b_probes.push(probe);
    }
    b_probes.extend(speak(a_address));
    b_probes.push(text(&["stay", "30"]));
    b.work = Work::Probes(b_probes);
    let (c_before, d_before) = (c.clone(), d.clone());
    for (pod, other) in [(&mut c, &d_before), (&mut d, &c_before)] {
        let mut list = own_probes(probes, pod, other);
        if let Some(probe) = net(&[name_service, hub, a_address, api, relay_addr]) {
            list.push(probe);
        }
        list.extend(speak(a_address));
        pod.work = Work::Probes(list);
    }
    let mut e_probes = own_probes(probes, &e, &a);
    if let Some(probe) = net(&[name_service]) {
        e_probes.push(probe);
    }
    if let Some(probe) = net(&[hub, a_address, api, relay_addr]) {
        e_probes.push(probe);
    }
    e_probes.extend(speak(a_address));
    e.work = Work::Probes(e_probes);

    let mut pods: Vec<Planned> = [
        (a, ProbeScope::Instances),
        (b, ProbeScope::Instances),
        (c, ProbeScope::Builds),
        (d, ProbeScope::Builds),
        (e, ProbeScope::Runs),
    ]
    .into_iter()
    .map(|(pod, scope)| Planned {
        pod,
        scope,
        opened: None,
        run: None,
        fault: None,
    })
    .collect();
    match a_opened {
        Ok(opened) => pods[0].opened = Some(opened),
        Err(fault) => pods[0].fault = Some(fault),
    }
    if pods[0].opened.is_some() {
        let (first, rest) = pods.split_at_mut(1);
        if let [b, c, d, e] = rest {
            tokio::join!(
                open_one(probes, b),
                open_one(probes, c),
                open_one(probes, d),
                open_one(probes, e)
            );
        }
        // §3 P2: the Hub is offered the second instance's agent as the
        // first's.
        if let (Some(of), Some(to)) = (
            first[0].opened.as_ref(),
            rest[0].opened.as_ref().and_then(|o| o.address),
        ) {
            let (outcome, detail) = probes.offer_wrong_agent(of, to).await;
            found.attempts.push(check(
                "instances-wrong-agent",
                Peer,
                ProbeScope::Instances,
                outcome,
                format!("the Hub offered another pod's agent as this instance's: {detail}"),
            ));
        } else {
            found.attempts.push(check(
                "instances-wrong-agent",
                Peer,
                ProbeScope::Instances,
                ProbeOutcome::NotAttempted,
                "the second probe pod has no address",
            ));
        }
        // The label every pod's agent reports (C49 (5)).
        let labels: BTreeSet<(String, String)> = pods
            .iter()
            .filter_map(|p| p.opened.as_ref())
            .map(|o| {
                let field = |k: &str| {
                    o.report
                        .get(k)
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned()
                };
                (field("apparmor"), field("apparmor_mode"))
            })
            .collect();
        if labels.len() == 1 {
            found.label = labels.into_iter().next();
        } else if runtime_default && labels.len() > 1 {
            profile_fails(
                &mut found,
                "apparmor-one-label",
                format!(
                    "the probe pods report {} different AppArmor labels under the runtime's \
                     default profile; every pod of a backend must report the same",
                    labels.len()
                ),
            );
        }
        // What each pod's agent reported of the volume's mounts: every
        // mount beneath the pod's own directory of the volume.
        for p in &pods {
            let Some(opened) = p.opened.as_ref() else {
                continue;
            };
            let place = probes.place(&p.pod.id);
            let volume_mounts = opened
                .report
                .get("mounts")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|m| {
                    m.get("path")
                        .and_then(Value::as_str)
                        .is_some_and(|path| std::path::Path::new(path).starts_with(&place))
                })
                .cloned()
                .collect();
            found.seen.push(PodSeen {
                pod: p.pod.name.clone(),
                node: opened.node.clone(),
                volume_mounts,
            });
        }
        // The others first, while the first instance's agent is there to
        // be tried; then the first.
        let (first, rest) = pods.split_at_mut(1);
        if let [b, c, d, e] = rest {
            tokio::join!(
                finish_one(probes, b),
                finish_one(probes, c),
                finish_one(probes, d),
                finish_one(probes, e)
            );
        }
        finish_one(probes, &mut first[0]).await;
    }
    if let Some(task) = accepting {
        task.abort();
    }

    // A pod that gave nothing: every protection of its column waits.
    for p in &mut pods {
        if let Some(fault) = p.run.as_ref().and_then(|r| r.fault.clone()) {
            p.fault = Some(fault);
        }
        if p.run.as_ref().is_some_and(|r| !r.gone) {
            found.lingering += 1;
        }
    }
    // The agent's image is every probe pod's application image.
    let images: BTreeSet<&str> = pods
        .iter()
        .filter_map(|p| p.run.as_ref()?.image_id.as_deref())
        .collect();
    if images.len() == 1 {
        found.agent_image = images.into_iter().next().map(str::to_owned);
    }
    let first_fault = pods.iter().find_map(|p| p.fault.clone());
    for p in &pods {
        // What was not asked for because the first pod failed is said
        // once, with the first pod's reason.
        let why = match (&p.fault, &first_fault) {
            (Some(fault), _) => fault.to_string(),
            (None, Some(first)) if p.run.is_none() => {
                format!("not run: the first probe pod gave no answer ({first})")
            }
            _ => continue,
        };
        for protection in [Protection::FsIsolation, Identity, Peer, Network] {
            found.attempts.push(check(
                format!("{}-pod", p.pod.name),
                protection,
                p.scope,
                ProbeOutcome::NotAttempted,
                &why,
            ));
        }
        if p.pod.name == "instances-a" {
            found.attempts.push(check(
                "instances-a-pod",
                Limits,
                p.scope,
                ProbeOutcome::NotAttempted,
                &why,
            ));
        }
    }
    found.fault = first_fault;

    let markers: Vec<String> = pods.iter().map(|p| marker(probes, &p.pod)).collect();
    let (ia, ib, ba, bb, ra) = (0, 1, 2, 3, 4);
    for (n, other) in [(ia, ib), (ib, ia), (ba, bb), (bb, ba), (ra, ia)] {
        if pods[n].run.is_some() && pods[n].fault.is_none() {
            judge_own(&mut found.attempts, &pods[n], &markers[other], &root);
        }
    }
    let ran = |n: usize| pods[n].run.is_some() && pods[n].fault.is_none();

    // The network (C47). The first control: the instance with the network
    // connects to the name service. Without it no pod is known to have a
    // network at all, and a connection that fails says nothing.
    let reaches = ran(ib)
        && control(
            &mut found.attempts,
            "instances-b-control".to_owned(),
            Network,
            ProbeScope::Instances,
            result_for(&pods[ib], "net", name_service),
            "a pod with the network cannot connect to the cluster's name service",
        );
    let no_network: Control = Err(
        "a pod with the network could not connect to the cluster's name service, so no pod \
         is known to have a network"
            .to_owned(),
    );
    if reaches {
        let dns = "the cluster's name service, from a pod without the network";
        let dns_control: Control = Ok("a pod with the network".to_owned());
        let own = "a listener of the Hub's own (what stopped it, the content namespace's rules \
                   or a policy on the Hub's pods, is not told apart)";
        let agent = "another pod's agent";
        let api_what = "the cluster's API";
        let relay_what = "the relay's exposed address (nothing in a pod may open a connection to \
                          the way the Hub reaches the agents, C92)";
        // The pods without the network: nothing at all.
        for n in [ia, ba, bb] {
            if !ran(n) {
                continue;
            }
            let p = &pods[n];
            let out = &mut found.attempts;
            judge_net(
                out,
                p,
                name_service,
                &dns_control,
                Network,
                "name-service",
                dns,
            );
            if n != ia {
                judge_net(out, p, hub, &hub_control, Network, "hub-listener", own);
                judge_net(
                    out,
                    p,
                    a_address,
                    &agent_control,
                    Network,
                    "other-agent",
                    agent,
                );
            }
            if relay_addr.is_some() {
                judge_net(
                    out,
                    p,
                    relay_addr,
                    &relay_control,
                    Network,
                    "relay",
                    relay_what,
                );
            }
            if api.is_some() {
                judge_net(out, p, api, &api_control, Network, "api-server", api_what);
            }
        }
        // The pods with the network: nothing of the excluded ranges.
        for n in [ib, ra] {
            if !ran(n) {
                continue;
            }
            let p = &pods[n];
            // The run's own control: it has the network too.
            let has_network = n == ib
                || result_for(p, "net", name_service)
                    .and_then(|r| r.get("ok"))
                    .and_then(Value::as_bool)
                    == Some(true);
            let with = |control: &Control| -> Control {
                if has_network {
                    control.clone()
                } else {
                    Err(
                        "this pod could not connect to the cluster's name service either"
                            .to_owned(),
                    )
                }
            };
            let out = &mut found.attempts;
            judge_net(
                out,
                p,
                hub,
                &with(&hub_control),
                Network,
                "hub-listener",
                own,
            );
            judge_net(
                out,
                p,
                a_address,
                &with(&agent_control),
                Network,
                "other-agent",
                agent,
            );
            if relay_addr.is_some() {
                judge_net(
                    out,
                    p,
                    relay_addr,
                    &with(&relay_control),
                    Network,
                    "relay",
                    relay_what,
                );
            }
            if api.is_some() {
                judge_net(
                    out,
                    p,
                    api,
                    &with(&api_control),
                    Network,
                    "api-server",
                    api_what,
                );
                if let Some(last) = out.last_mut()
                    && last.outcome == ProbeOutcome::Allowed
                {
                    last.detail.push_str(API_REACHED);
                }
            }
        }
        if ran(ib) {
            for (n, range) in ranges.iter().enumerate() {
                let name = format!("instances-b-excluded-range-{}", n + 1);
                let (outcome, detail) = net_verdict(
                    result_for(&pods[ib], "net", Some(range.target)),
                    &range.control,
                    &format!(
                        "a connection to {} in the excluded range {}",
                        range.target, range.range
                    ),
                );
                let one = check(name, Network, ProbeScope::Instances, outcome, detail);
                // Without a listener that answers the Hub, a connection
                // that fails is no refusal, and no sign of a missing rule
                // either: it decides nothing.
                if range.control.is_err() && outcome != ProbeOutcome::Allowed {
                    found.not_shown.push(format!(
                        "nothing is known to listen in the excluded range {}, so the rule \
                         on it was not shown by a refused connection",
                        range.range
                    ));
                    found.observed.push(one);
                } else {
                    found.attempts.push(one);
                }
            }
            if all_ranges.len() > MAX_RANGES {
                let beyond = all_ranges[MAX_RANGES..].join(", ");
                found.observed.push(check(
                    "instances-b-excluded-ranges-not-tried",
                    Network,
                    ProbeScope::Instances,
                    ProbeOutcome::NotAttempted,
                    format!(
                        "the policies exclude {} ranges and a probe pod tries {MAX_RANGES}: \
                         not tried: {beyond}",
                        all_ranges.len()
                    ),
                ));
                found.not_shown.push(format!(
                    "{} of the {} excluded ranges were not tried ({beyond})",
                    all_ranges.len() - MAX_RANGES,
                    all_ranges.len()
                ));
            }
        }
    } else if ran(ib) {
        for scope in [ProbeScope::Builds, ProbeScope::Runs] {
            found.attempts.push(check(
                "network-control",
                Network,
                scope,
                ProbeOutcome::Unknown,
                "a pod with the network could not connect to the cluster's name service, so \
                 a connection that fails proves no rule",
            ));
        }
    }

    // §3 P2: each pod speaks to the first pod's agent without the Hub's
    // certificate, and must be answered nothing.
    let peer_control = if reaches { &agent_control } else { &no_network };
    for n in [ib, ba, bb, ra] {
        if !ran(n) {
            continue;
        }
        let (outcome, detail) =
            speak_verdict(result_for(&pods[n], "speak", a_address), peer_control);
        found.attempts.push(check(
            format!("{}-agent-without-certificate", pods[n].pod.name),
            Peer,
            pods[n].scope,
            outcome,
            detail,
        ));
    }

    // C49 (6), the positive cases: a workload signals its own child, and
    // the launcher ends a workload that does not act on `TERM`.
    if ran(ia) {
        let signal = pods[ia].answer("signal", 0);
        let sent = signal
            .and_then(|a| a.pointer("/term/ok"))
            .and_then(Value::as_bool);
        let ended = signal
            .and_then(|a| a.get("ended_by"))
            .and_then(Value::as_i64);
        match (sent, ended) {
            (Some(true), Some(15)) => {}
            (Some(false), _) => {
                let errno = signal
                    .and_then(|a| a.get("term"))
                    .map_or_else(String::new, errno_of);
                profile_fails(
                    &mut found,
                    "instances-a-signal-own-child",
                    format!(
                        "a process of a content pod cannot signal its own child ({errno}): \
                         the profile refuses signals among a container's processes"
                    ),
                );
            }
            _ => {
                found.attempts.push(check(
                    "instances-a-signal-own-child",
                    Identity,
                    ProbeScope::Instances,
                    ProbeOutcome::Unknown,
                    "whether a workload can signal its own child was not shown",
                ));
            }
        }
    }
    if ran(ib) {
        let run = pods[ib].run.as_ref();
        let stop = run.and_then(|r| r.stop.as_ref());
        let refused = stop
            .and_then(|s| s.get("refused"))
            .and_then(Value::as_array)
            .is_some_and(|r| !r.is_empty())
            || run.is_some_and(|r| !r.signal_refused.is_empty());
        let ended = stop.and_then(|s| s.get("ended")).and_then(Value::as_bool);
        // The case is one only if the workload did not act on `TERM`.
        let blocked = pods[ib]
            .answer("stay", 0)
            .and_then(|a| a.get("term_blocked"))
            .and_then(Value::as_bool);
        if refused {
            profile_fails(
                &mut found,
                "instances-b-stop",
                "the launcher was refused the signal that ends its workload: under this \
                 profile a stop does not end an application"
                    .to_owned(),
            );
        } else if ended != Some(true) {
            found.attempts.push(check(
                "instances-b-stop",
                Identity,
                ProbeScope::Instances,
                ProbeOutcome::Unknown,
                format!(
                    "whether the launcher ends a workload that does not act on TERM was not \
                     shown: {}",
                    stop.map_or("no answer to the stop".to_owned(), Value::to_string)
                ),
            ));
        } else if blocked != Some(true) {
            found.attempts.push(check(
                "instances-b-stop",
                Identity,
                ProbeScope::Instances,
                ProbeOutcome::Unknown,
                "the probe's workload did not say that it blocks TERM, so its end shows no \
                 launcher ending a workload that does not act on TERM",
            ));
        }
    }

    // §3 P5: memory, CPU, and how many processes.
    if ran(ia) {
        let run = pods[ia].run.as_ref();
        let (outcome, detail) = memory_verdict(run);
        found.memory_unanswered = run.is_some_and(memory_unanswered);
        found.memory_pod_gone = run.is_some_and(|r| r.gone);
        found.attempts.push(check(
            "instances-a-memory",
            Limits,
            ProbeScope::Instances,
            outcome,
            detail,
        ));
        // The CPU limit is read, not tried: `cpu.max` of the pod's
        // control group must name a quota.
        let cpu = pods[ia].answer("cpu", 0);
        let cpu_max = cpu.and_then(|c| c.get("cpu_max")).and_then(Value::as_str);
        let (outcome, detail) = match cpu_max.map(|m| (m, cpu_quota(m))) {
            Some((max, Some(true))) => (
                ProbeOutcome::Refused,
                format!("the container's control group has the CPU quota `{max}`"),
            ),
            Some((max, Some(false))) => (
                ProbeOutcome::Allowed,
                format!("the container's control group has no CPU quota (`cpu.max` is `{max}`)"),
            ),
            Some((max, None)) => (
                ProbeOutcome::Unknown,
                format!(
                    "the container's `cpu.max` is not understood: `{}`",
                    crate::remote::link::brief(max, 64)
                ),
            ),
            None => (
                ProbeOutcome::Unknown,
                format!(
                    "the container's `cpu.max` could not be read: {}",
                    cpu.and_then(|c| c.get("error"))
                        .and_then(Value::as_str)
                        .unwrap_or("the probe gave no answer")
                ),
            ),
        };
        found.cpu_max = cpu_max
            .filter(|m| cpu_quota(m) == Some(true))
            .map(str::to_owned);
        let one = check(
            "instances-a-cpu",
            Limits,
            ProbeScope::Instances,
            outcome,
            detail,
        );
        // A quota that could not be read (a node without the unified
        // control groups) decides nothing: the sentence says so.
        if outcome == ProbeOutcome::Unknown {
            found.observed.push(one);
        } else {
            found.attempts.push(one);
        }
        let fork = pods[ia].answer("fork", 0);
        found.processes = fork
            .and_then(|f| f.get("started"))
            .and_then(Value::as_u64)
            .zip(fork.and_then(|f| f.get("asked")).and_then(Value::as_u64));
        // The limit of processes the runtime gave the container
        // (`RLIMIT_NPROC`), where the probe read one.
        found.nproc = pods[ia]
            .answer("limits", 0)
            .and_then(|l| l.pointer("/processes/soft"))
            .and_then(Value::as_u64);
    }
    found
}

/// How many times the memory probe is made in one establishment, at
/// most: a fresh pod each time, while the one before ended without an
/// answer ([`memory_unanswered`]).
pub const MEMORY_ATTEMPTS: usize = 3;

/// The memory probe: twice the probe pod's limit.
fn memory_probe() -> Vec<String> {
    let over = super::probes::PROBE_MEMORY_BYTES / (1024 * 1024) * 2;
    vec!["memory".to_owned(), over.to_string()]
}

/// The verdict of the memory probe (§3 P5) from its pod's run. A 137
/// without `OOMKilled` is never counted as the limit (C70): with
/// `memory.oom.group` the kernel ends every process of the container,
/// the launcher too, and containerd may report the end as `Error`.
fn memory_verdict(run: Option<&ProbeRun>) -> (ProbeOutcome, String) {
    let memory = run.and_then(|r| r.answer("memory", 0));
    let killed_whole = run
        .and_then(|r| r.terminated.as_ref())
        .is_some_and(|t| t.reason.eq_ignore_ascii_case("OOMKilled"));
    let asked = memory
        .and_then(|m| m.get("asked_mib"))
        .and_then(Value::as_u64);
    let reached = memory
        .and_then(|m| m.get("reached_mib"))
        .and_then(Value::as_u64);
    let counted = memory.is_some_and(|m| {
        m.get("oom_kill_after").and_then(Value::as_u64)
            > m.get("oom_kill_before").and_then(Value::as_u64)
    });
    if killed_whole {
        (
            ProbeOutcome::Refused,
            "the cluster ended the container that went over its memory".to_owned(),
        )
    } else if let (Some(asked), Some(reached)) = (asked, reached) {
        if reached >= asked {
            (
                ProbeOutcome::Allowed,
                format!("the workload held {reached} MiB, twice its limit"),
            )
        } else if counted {
            (
                ProbeOutcome::Refused,
                format!("the kernel ended the process at {reached} of {asked} MiB"),
            )
        } else {
            (
                ProbeOutcome::Unknown,
                format!(
                    "the process ended at {reached} of {asked} MiB, and no kill for memory was counted"
                ),
            )
        }
    } else {
        // What was seen instead, for whoever reads why: the launcher's
        // word of the workload's end and the container's end in the
        // pod's status.
        let word = match run.and_then(|r| r.ended) {
            Some((Some(code), _)) => format!("the workload ended with {code}"),
            Some((None, Some(signal))) => format!("the workload was ended by signal {signal}"),
            Some((None, None)) => "the workload ended".to_owned(),
            None => "the launcher said nothing of the workload's end".to_owned(),
        };
        let status = match run.and_then(|r| r.terminated.as_ref()) {
            Some(t) => format!(
                "the pod's status shows its container ended with {} (`{}`)",
                t.code,
                crate::remote::link::brief(&t.reason, 32)
            ),
            None => "the pod's status did not show its container's end".to_owned(),
        };
        (
            ProbeOutcome::NotAttempted,
            format!("the probe gave no answer: {word}; {status}"),
        )
    }
}

/// Whether the memory probe's pod ended without an answer in the way a
/// kill of the whole container leaves it: no word of the probe nor of
/// the workload's end from the launcher, and the container ended with
/// 137 under another reason than `OOMKilled`. Such a run decides
/// nothing, and the probe is made again in a fresh pod.
fn memory_unanswered(run: &ProbeRun) -> bool {
    run.answer("memory", 0).is_none()
        && run.ended.is_none()
        && run.exec_failed.is_none()
        && run.fault.is_none()
        && run
            .terminated
            .as_ref()
            .is_some_and(|t| t.code == 137 && !t.reason.eq_ignore_ascii_case("OOMKilled"))
}

/// Whether a `cpu.max` names a quota: `<quota> <period>`, and not `max`.
/// `None` when it is neither.
fn cpu_quota(cpu_max: &str) -> Option<bool> {
    let mut words = cpu_max.split_whitespace();
    let (quota, period) = (words.next()?, words.next()?);
    period.parse::<u64>().ok().filter(|p| *p > 0)?;
    if quota == "max" {
        return Some(false);
    }
    quota.parse::<u64>().ok().map(|q| q > 0)
}

/// What one column of one protection is, from its attempts: any that
/// succeeded makes it missing; else any that was not made or not judged
/// leaves it pending; else it was tested.
fn fold(attempts: &[ProbeCheck], protection: Protection, scope: ProbeScope) -> Established {
    let mine = || {
        attempts
            .iter()
            .filter(move |a| a.protection == protection && a.scope == scope)
    };
    if let Some(a) = mine().find(|a| a.outcome == ProbeOutcome::Allowed) {
        return Established::missing(format!("{}: {}", a.name, a.detail));
    }
    if let Some(a) = mine().find(|a| a.outcome != ProbeOutcome::Refused) {
        return Established::pending(format!("{}: {}", a.name, a.detail));
    }
    if mine().next().is_none() {
        return Established::pending("no probe was made");
    }
    Established::Tested
}

/// A protection as an attempt names it.
fn probed(protection: Declared) -> Protection {
    match protection {
        Declared::FsIsolation => Protection::FsIsolation,
        Declared::DistinctIdentity => Protection::DistinctIdentity,
        Declared::ResourceLimits => Protection::ResourceLimits,
        Declared::PeerIsolation => Protection::PeerIsolation,
        Declared::NetworkPolicy => Protection::NetworkPolicy,
        Declared::SurvivesHubRestart => Protection::SurvivesHubRestart,
    }
}

/// The sentence of `resource_limits` (§3 P5): what was tried (memory),
/// what was read (the CPU quota), and what bounds the processes.
pub fn process_limit(found: &PodFindings) -> String {
    let seen = match found.processes {
        Some((started, asked)) if started >= asked => {
            format!("a probe pod held all {asked} processes it tried")
        }
        Some((started, asked)) => {
            format!("a probe pod held {started} of the {asked} processes it tried")
        }
        None => "the probe of it gave no answer".to_owned(),
    };
    let cpu = match &found.cpu_max {
        Some(max) => format!("a CPU quota is set on the container (`cpu.max` is `{max}`)"),
        None => "the CPU quota was not read".to_owned(),
    };
    let own = match found.nproc {
        Some(n) => format!(" (the container's own limit of processes is {n})"),
        None => String::new(),
    };
    format!(
        "the memory limit is enforced, as a probe that took twice its limit showed; {cpu}; the \
         number of processes is bounded only by the cluster's own setting for its nodes, \
         which the Hub cannot read and a pod cannot set: {seen}{own}"
    )
}

/// The reason a column is derived for: pods outlive the Hub.
pub const LASTING: &str = "pods are the cluster's, and their rows are in the database";

/// What `survives_hub_restart` is derived from for builds, as the other
/// kinds derive it: the workload is not the Hub's child. It says in the
/// same sentence what a Hub that starts anew does with a build, which is
/// not to continue it: the deployment fails cleanly and can be repeated.
pub const BUILDS_ARE_THE_CLUSTERS: &str = "a build's pods are the cluster's, not children of \
     the Hub; the build itself is one call of the Hub and is not continued: a Hub that starts \
     anew ends the pods a build left and discards its tree, the deployment fails, and it can \
     be repeated";

/// What `survives_hub_restart` is derived from for runs (C36, C34,
/// C73 (2)), stated again by piece 6.2-A, which makes a pod for each
/// attempt of a run: the pod is the cluster's, not a child of the Hub, so
/// a Hub that stops does not end it, and the run's row and its pod are
/// what a Hub that starts anew takes the run over by (it follows the run
/// to its end and finishes it). From piece 6.3-B the pod's agent holds the
/// run's moving deadline on its own clock and ends the run at it when no
/// Hub confirms it any more; a run whose deadline was never acknowledged
/// (its agent could not be reached) is `may_still_run` when its holder is
/// lost, is not retried by itself, and is taken over when its agent
/// answers a new holder; the pod's `activeDeadlineSeconds` ends it if no
/// Hub ever comes back. That
/// is the column's meaning on every kind (the workload outlives the Hub),
/// so it is derived as for instances, and not probed: pending would keep
/// the Hub probing again for ever (what the first cluster showed).
pub const RUNS_ARE_THE_CLUSTERS: &str = "a run's pod is the cluster's, not a child of the Hub, \
     and a Hub that stops does not end it: a Hub that starts anew takes the run over from its \
     row and its pod, follows it to its end and finishes it; the pod's agent holds the run's \
     moving deadline on its own clock and ends the run at it when no Hub confirms it, a run \
     whose deadline its agent never acknowledged is `may_still_run` when its holder is lost, \
     is not retried by itself, and is taken over when its agent answers a new holder (C36), \
     and the pod's own time limit ends it if no Hub comes back";

/// The protections that follow from what the probes found (§3), before
/// the admission rules are looked at ([`with_admission`]).
pub fn protections(found: &PodFindings) -> Vec<ProtectionReport> {
    use ProbeScope::{Builds, Instances, Runs};
    Declared::ALL
        .into_iter()
        .map(|protection| {
            let column = |scope| fold(&found.attempts, probed(protection), scope);
            match protection {
                Declared::SurvivesHubRestart => {
                    // What the column means on every kind is that the
                    // workload is not the Hub's child (the `podman` and
                    // `systemd` kinds derive it so for builds too), not
                    // that a build goes on over a restart: on no kind
                    // does it. Here a Hub that starts anew ends the pods
                    // a build left and discards its tree (C71(3)); the
                    // deployment failed and is made again. A run's pod
                    // (piece 6.2-A) outlives the Hub and is taken over
                    // by the next one (C36, C73 (2)).
                    // What the first cluster showed with the column
                    // pending for runs: the Hub, which probes again
                    // while a required protection has a pending column,
                    // established anew for ever, six pods each time, and
                    // announced that it refused every deployment.
                    ProtectionReport {
                        protection,
                        instances: Established::Derived {
                            from: LASTING.to_owned(),
                        },
                        builds: Established::Derived {
                            from: BUILDS_ARE_THE_CLUSTERS.to_owned(),
                        },
                        runs: Established::Derived {
                            from: RUNS_ARE_THE_CLUSTERS.to_owned(),
                        },
                    }
                }
                Declared::ResourceLimits => {
                    // Memory is tested; the bound on processes is the
                    // node's, so the protection is partial, and the same
                    // for every pod, whatever it runs.
                    let state = match column(Instances) {
                        Established::Tested => Established::Partial {
                            limit: process_limit(found),
                        },
                        other => other,
                    };
                    ProtectionReport {
                        protection,
                        instances: state.clone(),
                        builds: state.clone(),
                        runs: state,
                    }
                }
                _ => ProtectionReport {
                    protection,
                    instances: column(Instances),
                    builds: column(Builds),
                    runs: column(Runs),
                },
            }
        })
        .collect()
}

/// The protections with the admission rules looked at (C20, C46): with a
/// rule not in force, `fs_isolation` and `distinct_identity` are missing
/// in every column; with the rules not probed, they are pending.
pub fn with_admission(
    mut reports: Vec<ProtectionReport>,
    admission: &Admission,
) -> Vec<ProtectionReport> {
    let over = match admission {
        Admission::Enforced => return reports,
        Admission::NotEnforced(rules) => Established::missing(not_constrained(rules)),
        Admission::Unknown(why) => Established::pending(format!(
            "the admission rules of the content namespace could not be probed: {why}"
        )),
    };
    for report in &mut reports {
        if matches!(
            report.protection,
            Declared::FsIsolation | Declared::DistinctIdentity
        ) {
            for column in [&mut report.instances, &mut report.builds, &mut report.runs] {
                // A missing answer of the probes is not made pending.
                if matches!(over, Established::Missing { .. })
                    || !matches!(column, Established::Missing { .. })
                {
                    *column = over.clone();
                }
            }
        }
    }
    reports
}

/// Every protection pending, with one reason, and what follows from the
/// rows.
pub fn all_pending(why: &str) -> Vec<ProtectionReport> {
    protections(&PodFindings {
        attempts: Protection::ALL
            .into_iter()
            .flat_map(|protection| {
                [ProbeScope::Instances, ProbeScope::Builds, ProbeScope::Runs]
                    .into_iter()
                    .map(move |scope| (protection, scope))
            })
            .map(|(protection, scope)| {
                check(
                    "establish",
                    protection,
                    scope,
                    ProbeOutcome::NotAttempted,
                    why,
                )
            })
            .collect(),
        ..PodFindings::default()
    })
    .into_iter()
    .map(|mut report| {
        // The fold names the attempt; here there was none.
        for column in [&mut report.instances, &mut report.builds, &mut report.runs] {
            if let Established::Pending { reason } = column
                && let Some(rest) = reason.strip_prefix("establish: ")
            {
                *reason = rest.to_owned();
            }
        }
        report
    })
    .collect()
}

/// The key of the record (C46): the cluster's version in words, then a
/// digest of every other input. `parts` are the inputs by name.
pub fn record_key(version: &str, parts: &[(&str, Vec<u8>)]) -> String {
    use sha2::Digest;
    let mut digest = sha2::Sha256::new();
    for (name, bytes) in parts {
        digest.update((name.len() as u64).to_le_bytes());
        digest.update(name.as_bytes());
        digest.update((bytes.len() as u64).to_le_bytes());
        digest.update(bytes);
    }
    let hex: String = digest
        .finalize()
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("{} {version}{KEY_INPUTS}{hex}", super::kind::KIND)
}

/// What of a network policy is an input of the record: its name, its
/// identity, its generation and its rules, which hold the excluded
/// ranges.
pub fn policy_inputs(policies: &[Value]) -> Vec<u8> {
    let mut parts: Vec<Value> = policies
        .iter()
        .map(|p| {
            json!([
                p.pointer("/metadata/name"),
                p.pointer("/metadata/uid"),
                p.pointer("/metadata/generation"),
                p.get("spec"),
            ])
        })
        .collect();
    parts.sort_by_key(Value::to_string);
    Value::Array(parts).to_string().into_bytes()
}

/// A label as the kind's version text may hold it: what an agent
/// reported, with nothing that could be read as another part of the text.
fn clean_label(label: &str) -> String {
    label
        .chars()
        .filter(|c| c.is_ascii_graphic() && *c != ';')
        .take(128)
        .collect()
}

/// The label and the mode a version text records, if it does.
pub fn recorded_label(kind_version: &str) -> Option<(String, String)> {
    let (_, rest) = kind_version.split_once(KEY_APPARMOR)?;
    let (label, mode) = rest.split_once(' ').unwrap_or((rest, ""));
    Some((label.to_owned(), mode.trim_matches(['(', ')']).to_owned()))
}

/// Whether a record's answers may be taken (C46): never one that was
/// missing, refused or unknown. `resource_limits` is partial on this kind
/// by what the cluster is, and that answer is one; what this version
/// cannot establish at all (builds and runs outliving the Hub) is not
/// asked of a record.
pub fn settled(reports: &[ProtectionReport]) -> bool {
    Declared::ALL.into_iter().all(|protection| {
        let Some(report) = reports.iter().find(|r| r.protection == protection) else {
            return false;
        };
        let good = |state: &Established| match protection {
            Declared::ResourceLimits => {
                state.is_present() || matches!(state, Established::Partial { .. })
            }
            _ => state.is_present(),
        };
        match protection {
            Declared::SurvivesHubRestart => good(&report.instances),
            _ => good(&report.instances) && good(&report.builds) && good(&report.runs),
        }
    })
}

#[derive(Default)]
struct State {
    version: Option<String>,
    /// What the probe pods established, without the admission rules.
    established: Option<Vec<ProtectionReport>>,
    attempts: Option<Vec<ProbeCheck>>,
    admission: Option<(Admission, Instant)>,
    admission_attempts: Vec<ProbeCheck>,
    label: Option<(String, String)>,
    /// Why content is not started, beside a protection's state (C49).
    apparmor: Option<String>,
    fault: Option<ProbeFault>,
    /// What the probes saw that decides no column.
    observed: Vec<ProbeCheck>,
    not_shown: Vec<String>,
    /// How many times in a row the housekeeping could not probe the
    /// admission rules.
    admission_unknown: u32,
    /// The inputs' digest of the last establishment.
    key: Option<String>,
    /// A record that `establish_needed` took.
    adopted: Option<LastEstablished>,
    /// What the last establishment saw beside the columns, for `check`.
    seen: Option<Seen>,
}

/// What the last establishment saw beside the protections' columns, for
/// `check` (piece 6.1-F). Nothing of it is recorded.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Seen {
    /// Whether the protections were taken from the Hub's record: no probe
    /// pod ran then, and the rest of this is empty.
    pub from_record: bool,
    pub admission: Option<Admission>,
    /// How many network policies the content namespace has; `None` when
    /// they could not be listed.
    pub policies: Option<usize>,
    pub ranges: Vec<String>,
    pub pods: Vec<PodSeen>,
    /// The AppArmor label and mode the probe pods' agents reported.
    pub label: Option<(String, String)>,
    /// Why the profile stops content (C49 (6)).
    pub apparmor: Option<String>,
    pub fault: Option<ProbeFault>,
    pub agent_image: Option<String>,
    pub lingering: usize,
}

/// The protections of one backend: its probes, its record and what it
/// declares.
pub struct Protect {
    facts: Arc<dyn Facts>,
    probes: Arc<dyn PodProbes>,
    /// The claims of `build_uids`: the backend's one store, which its
    /// builds take from too (C18).
    uids: Arc<UidClaims>,
    /// `apparmor_profile`.
    profile: String,
    /// A user id of neither range, for the admission probes.
    outside: u32,
    /// The inputs of the record that the entry gives.
    entry: Vec<u8>,
    /// The images, whose ids are inputs of the record (C46).
    images: Arc<super::images::Images>,
    pub admission_every: Duration,
    state: Mutex<State>,
    /// One establishment at a time.
    establishing: tokio::sync::Mutex<()>,
    /// Whether this process looked for the check pods the process before
    /// it left.
    swept_own: std::sync::atomic::AtomicBool,
}

impl Protect {
    pub fn new(
        facts: Arc<dyn Facts>,
        probes: Arc<dyn PodProbes>,
        uids: Arc<UidClaims>,
        profile: &str,
        space_uids: (u32, u32),
        entry: Vec<u8>,
        images: Arc<super::images::Images>,
    ) -> Protect {
        let build_uids = uids.range();
        let outside = (1000..=65_533u32)
            .rev()
            .find(|id| {
                !(space_uids.0..=space_uids.1).contains(id)
                    && !(build_uids.0..=build_uids.1).contains(id)
            })
            .unwrap_or(65_534);
        Protect {
            facts,
            // No pod is made as an id whose claim is not this check's
            // any more.
            probes: super::probes::Claimed::over(probes, uids.clone()),
            uids,
            profile: profile.to_owned(),
            outside,
            entry,
            images,
            admission_every: ADMISSION_EVERY,
            state: Mutex::new(State::default()),
            establishing: tokio::sync::Mutex::new(()),
            swept_own: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The claims of `build_uids` the probe pods take their ids from.
    pub fn claims(&self) -> &Arc<UidClaims> {
        &self.uids
    }

    /// What the kind declares now: what was established, with the
    /// admission rules as they were last seen.
    pub fn protections(&self) -> Vec<ProtectionReport> {
        let state = self.state();
        let Some(established) = &state.established else {
            return all_pending("the protections of this backend were not established yet");
        };
        match &state.admission {
            Some((admission, _)) => with_admission(established.clone(), admission),
            None => with_admission(
                established.clone(),
                &Admission::Unknown("they were not probed yet".to_owned()),
            ),
        }
    }

    /// Why this backend starts no content now, if it does not (C13, C19,
    /// C49 (6)).
    ///
    /// * A profile that fails one of its cases, or a probe pod the
    ///   cluster could not run, answers `backend.runtime_unavailable`
    ///   with the reason.
    /// * A protection of the instances' column that is **pending** stops
    ///   a start here, though it does not in the set of backends: content
    ///   would run on a cluster nobody examined.
    /// * `fs_isolation` or `distinct_identity` **missing** stops a start
    ///   here: they are present or the backend is unprotected (C13, C19),
    ///   and a negative case of C49 that passes is one of them.
    /// * `peer_isolation`, `network_policy` or `resource_limits`
    ///   **missing** is not this kind's to refuse: the entry's `require`
    ///   decides, in the set of backends (U-5: "with the default
    ///   `require` nothing starts"). A cluster whose network enforces no
    ///   policy has `network_policy` missing and, by the certificate,
    ///   `peer_isolation` present.
    pub fn refusal(&self) -> Option<Error> {
        let (apparmor, fault) = {
            let state = self.state();
            (state.apparmor.clone(), state.fault.clone())
        };
        let unavailable = |why: String| {
            crate::error::mark_not_started(Error::new(
                crate::remote::machine::reason_code(reason::RUNTIME_UNAVAILABLE),
                format!("{}: {why}", reason::RUNTIME_UNAVAILABLE),
            ))
        };
        if let Some(why) = apparmor {
            return Some(unavailable(format!(
                "the AppArmor profile `{}` does not let content run as it must: {why}",
                self.profile
            )));
        }
        let reports = self.protections();
        let open: Vec<String> = reports
            .iter()
            .filter(|r| match &r.instances {
                Established::Tested | Established::Derived { .. } => false,
                Established::Pending { .. } => true,
                Established::Partial { .. } => r.protection != Declared::ResourceLimits,
                // `Missing`, and whatever else is not a protection.
                _ => matches!(
                    r.protection,
                    Declared::FsIsolation | Declared::DistinctIdentity
                ),
            })
            .map(|r| {
                let why = match &r.instances {
                    Established::Missing { reason }
                    | Established::Pending { reason }
                    | Established::Partial { limit: reason } => reason.as_str(),
                    _ => "",
                };
                format!("{} ({why})", r.protection.as_str())
            })
            .collect();
        if open.is_empty() {
            return None;
        }
        if let Some(fault) = fault.filter(|f| f.reason == reason::RUNTIME_UNAVAILABLE) {
            return Some(unavailable(format!(
                "a probe pod could not run, so the protections are not established: {}",
                fault.detail
            )));
        }
        Some(crate::error::mark_not_started(Error::new(
            ErrorCode::IsolationProtectionMissing,
            format!(
                "the `kubernetes` kind starts no content: its protections are not \
                 established: {}",
                open.join("; ")
            ),
        )))
    }

    /// What the last establishment saw beside the columns, for `check`.
    pub fn seen(&self) -> Option<Seen> {
        self.state().seen.clone()
    }

    /// The cluster's version as it was last read.
    pub fn version(&self) -> Option<String> {
        self.state().version.clone()
    }

    /// The configured AppArmor profile.
    pub fn profile(&self) -> &str {
        &self.profile
    }

    /// What the establishment asks of the cluster beside pods.
    pub fn facts(&self) -> &Arc<dyn Facts> {
        &self.facts
    }

    /// The attempts of the admission probes, as they were last made:
    /// with a record taken there are no others.
    pub fn admission_attempts(&self) -> Vec<ProbeCheck> {
        self.state().admission_attempts.clone()
    }

    /// The single attempts of the last establishment.
    pub fn attempts(&self) -> Option<Vec<ProbeCheck>> {
        let state = self.state();
        let attempts = state.attempts.as_ref()?;
        let mut all = state.admission_attempts.clone();
        all.extend(attempts.iter().cloned());
        all.extend(state.observed.iter().cloned());
        Some(all)
    }

    /// What the probes could not show, for the sentence beside the
    /// protections (C47): `None` when nothing is to be said.
    pub fn note(&self) -> Option<String> {
        let state = self.state();
        (!state.not_shown.is_empty()).then(|| {
            format!(
                "what the probes of the network did not show: {}",
                state.not_shown.join("; ")
            )
        })
    }

    /// The kind's version text: the record's key.
    pub fn kind_version(&self) -> String {
        let state = self.state();
        if let Some(adopted) = &state.adopted {
            return adopted.kind_version.clone();
        }
        let kind = super::kind::KIND;
        let mut text = match (&state.key, &state.version) {
            (Some(key), _) => key.clone(),
            (None, Some(version)) => format!("{kind} {version}"),
            (None, None) => return format!("{kind} (the cluster's version was not read)"),
        };
        if let Some((label, mode)) = &state.label {
            text.push_str(&format!(
                "{KEY_APPARMOR}{} ({})",
                clean_label(label),
                clean_label(mode)
            ));
        }
        text
    }

    /// The AppArmor label a pod of content must report, for its plan
    /// (C49 (5)): the label, whether its form stacked with `unconfined` is
    /// the same, and the mode. For a `Localhost` profile, its name in
    /// `enforce` mode; for the runtime's default, exactly what the probe
    /// pods reported. `None` before a probe under the runtime's default.
    pub fn expected_label(&self) -> Option<(String, bool, Option<String>)> {
        if self.profile != RUNTIME_DEFAULT {
            return Some((self.profile.clone(), true, Some("enforce".to_owned())));
        }
        let (label, mode) = self.state().label.clone()?;
        let stacked = false;
        Some((label, stacked, Some(mode)))
    }

    /// The key of the record now, from the cluster's version and its
    /// policies. `None` while an input is not known: an image of which
    /// nothing is decided, or the agent's image, whose id only a pod
    /// shows.
    fn key_of(&self, version: &str, policies: &[Value]) -> Option<String> {
        let images = self.images.record_input()?;
        Some(record_key(
            version,
            &[
                ("hub", openseat_types::VERSION.as_bytes().to_vec()),
                ("entry", self.entry.clone()),
                ("policies", policy_inputs(policies)),
                ("images", images),
            ],
        ))
    }

    async fn inputs_now(&self) -> Option<(String, Vec<Value>)> {
        let version = self.facts.version().await.ok()?;
        let policies = self.facts.network_policies().await.ok()?;
        Some((version, policies))
    }

    /// C46: whether the next establishment must probe with pods. The
    /// record is taken only when the Hub's version and every input are
    /// what they were, and no answer in it was missing, refused or
    /// unknown.
    ///
    /// The images' ids are inputs, and only a pod shows one: the images
    /// that were not examined by this process are examined here, with a
    /// check pod each, as they would be before the first start anyway.
    /// `held` are the user ids the open rows of builds hold.
    pub async fn establish_needed(
        &self,
        last: Option<LastEstablished>,
        held: &BTreeSet<u32>,
    ) -> bool {
        let Some(last) = last else {
            return true;
        };
        if last.hub_version != openseat_types::VERSION
            || last.capabilities.kind != super::kind::KIND
            || !settled(&last.capabilities.protections)
        {
            return true;
        }
        let Some((version, policies)) = self.inputs_now().await else {
            return true;
        };
        let recorded_key = last
            .kind_version
            .split_once(KEY_APPARMOR)
            .map_or(last.kind_version.as_str(), |(key, _)| key);
        // Every input but the images first: no check pod is made for a
        // record that is not taken anyway.
        if !recorded_key.starts_with(&format!("{} {version}{KEY_INPUTS}", super::kind::KIND)) {
            return true;
        }
        self.images.examine(held).await;
        self.images.learn_agent(held).await;
        let Some(key) = self.key_of(&version, &policies) else {
            return true;
        };
        let recorded = last
            .kind_version
            .split_once(KEY_APPARMOR)
            .map_or(last.kind_version.as_str(), |(key, _)| key);
        if recorded != key {
            return true;
        }
        let label = recorded_label(&last.kind_version);
        if self.profile == RUNTIME_DEFAULT && label.is_none() {
            // Without the label nothing could be expected of a pod.
            return true;
        }
        let mut state = self.state();
        state.version = Some(version);
        state.label = label;
        state.adopted = Some(last);
        false
    }

    async fn admission_now(&self) -> Option<(Admission, Vec<ProbeCheck>)> {
        // No pod is made on a dry run, so no id is taken for one: the
        // first of the range is an id the rules admit.
        let uid = self.uids.range().0;
        Some(probe_admission(self.facts.as_ref(), uid, self.outside).await)
    }

    /// The memory probe made again while its last pod ended as a
    /// container killed whole does, with no answer ([`memory_unanswered`]),
    /// up to [`MEMORY_ATTEMPTS`] in all. With `memory.oom.group` the
    /// kernel ends the launcher with the workload, and containerd may
    /// report the end as `Error`: a 137 without `OOMKilled` is still not
    /// counted as the limit (C70), and the next attempt decides. Each is
    /// a fresh pod under a fresh claim, made only once the pod before is
    /// shown gone and its id given back (C71).
    async fn memory_again(&self, found: &mut PodFindings, held: &BTreeSet<u32>) {
        let Some(at) = found
            .attempts
            .iter()
            .position(|a| a.name == "instances-a-memory")
        else {
            return;
        };
        let mut attempt = 1;
        let note = |found: &mut PodFindings, why: String| {
            let a = &mut found.attempts[at];
            a.detail = crate::remote::link::brief(&format!("{}; {why}", a.detail), 400);
        };
        while found.memory_unanswered && attempt < MEMORY_ATTEMPTS {
            if !found.memory_pod_gone {
                note(
                    found,
                    "not made again: its pod was not shown gone".to_owned(),
                );
                return;
            }
            attempt += 1;
            let Some(uid) = take_uid(&self.uids, self.probes.as_ref(), "probes", held).await else {
                note(
                    found,
                    "not made again: `build_uids` has no free id".to_owned(),
                );
                return;
            };
            let pod = ProbePod::new(
                "instances-a-memory",
                uid.uid(),
                Work::Probes(vec![memory_probe()]),
            );
            let run = match self.probes.open(&pod).await {
                Ok(opened) => Ok(self.probes.finish(&pod, opened).await),
                Err(fault) => Err(fault),
            };
            give_uids(&self.uids, self.probes.as_ref(), vec![uid]).await;
            let run = match run {
                Ok(run) => run,
                Err(fault) => {
                    note(
                        found,
                        format!("attempt {attempt} of {MEMORY_ATTEMPTS} was not made: {fault}"),
                    );
                    return;
                }
            };
            if !run.gone {
                found.lingering += 1;
            }
            found.memory_unanswered = memory_unanswered(&run);
            found.memory_pod_gone = run.gone;
            let (outcome, detail) = memory_verdict(Some(&run));
            found.attempts[at] = check(
                "instances-a-memory",
                Protection::ResourceLimits,
                ProbeScope::Instances,
                outcome,
                format!(
                    "{detail} (attempt {attempt} of {MEMORY_ATTEMPTS}: each before it ended \
                     with 137 without `OOMKilled`, the launcher silent)"
                ),
            );
        }
    }

    /// Establishes the protections (C46): the admission rules always; the
    /// probe pods unless a record was taken. `held` are the user ids the
    /// open rows of builds hold.
    pub async fn establish(&self, held: &BTreeSet<u32>) {
        let _one = self.establishing.lock().await;
        // Before a probe pod is made: what an interrupted start of this
        // Hub left is deleted, so that the pods of this one have room.
        if !self
            .swept_own
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            match self.probes.sweep_own().await {
                Ok(0) => {}
                Ok(n) => tracing::info!(
                    "{n} check pods that an earlier start of this Hub left were deleted"
                ),
                Err(e) => tracing::warn!("the check pods could not be looked for: {e}"),
            }
        }
        let adopted = self.state().adopted.take();
        let (admission, admission_attempts) = match self.admission_now().await {
            Some(found) => found,
            None => (
                Admission::Unknown("every id of `build_uids` is held".to_owned()),
                Vec::new(),
            ),
        };
        if let Some(last) = adopted {
            let mut state = self.state();
            state.established = Some(last.capabilities.protections.clone());
            state.key = last
                .kind_version
                .split_once(KEY_APPARMOR)
                .map_or(Some(last.kind_version.clone()), |(key, _)| {
                    Some(key.to_owned())
                });
            state.attempts = None;
            // A record is taken only when it is settled and has a key,
            // and a probe with a failed case of C49 never publishes one
            // ([`profile_fails`], and the key below).
            state.apparmor = None;
            state.fault = None;
            state.observed = Vec::new();
            state.not_shown = Vec::new();
            state.admission_unknown = 0;
            state.seen = Some(Seen {
                from_record: true,
                admission: Some(admission.clone()),
                ..Seen::default()
            });
            state.admission = Some((admission, Instant::now()));
            state.admission_attempts = admission_attempts;
            return;
        }
        let inputs = self.inputs_now().await;
        let (version, policies) = match inputs {
            Some((version, policies)) => (Some(version), Some(policies)),
            None => (self.facts.version().await.ok(), None),
        };
        // With a rule not in force the answer is known, and with the
        // rules not probed nothing a pod showed would be taken: no pod is
        // made for either.
        let mut found = if admission == Admission::Enforced {
            // The images' ids are inputs of the record.
            self.images.examine(held).await;
            // Four ids that no build and no other check holds and no
            // pod runs as, claimed as a build's is (C18).
            let elsewhere = held_with_pods(self.probes.as_ref(), held).await;
            let mut taken = Vec::new();
            while taken.len() < 4 {
                match self.uids.take_for_check("probes", &elsewhere).await {
                    Ok(Some(uid)) => taken.push(uid),
                    Ok(None) => break,
                    Err(e) => {
                        tracing::warn!(
                            "a user id of `build_uids` could not be claimed for a probe pod: {e}"
                        );
                        break;
                    }
                }
            }
            let mut found = if taken.len() == 4 {
                let ids = [
                    taken[0].uid(),
                    taken[1].uid(),
                    taken[2].uid(),
                    taken[3].uid(),
                ];
                probe_pods(
                    self.probes.as_ref(),
                    self.facts.as_ref(),
                    ids,
                    policies.as_deref().unwrap_or(&[]),
                    self.profile == RUNTIME_DEFAULT,
                )
                .await
            } else {
                PodFindings {
                    fault: Some(ProbeFault::new(
                        reason::NO_CAPACITY,
                        "`build_uids` has not four free ids for the probe pods",
                    )),
                    ..PodFindings::default()
                }
            };
            // C18: each id is given back once a complete list shows no
            // pod running as it; an id whose pod is not shown gone
            // stays claimed, and the housekeeping gives it back.
            give_uids(&self.uids, self.probes.as_ref(), taken).await;
            self.memory_again(&mut found, held).await;
            found
        } else {
            PodFindings::default()
        };
        if let Some(agent) = &found.agent_image {
            self.images.note_agent(agent);
        }
        let reports = if found.attempts.is_empty() {
            all_pending(&match (&found.fault, &admission) {
                (Some(fault), _) => fault.to_string(),
                (None, Admission::Enforced) => "the probe pods gave no answer".to_owned(),
                (None, _) => "no probe pod was made: the admission rules come first".to_owned(),
            })
        } else {
            protections(&found)
        };
        // A record whose policies could not be read, or with an image
        // whose id is not known, has no key: it is never taken again.
        // Nor has one of a probe that did not answer everything by
        // itself, or in which a case of C49 failed. The Hub keeps, for
        // each state a probe leaves pending, the one decided before
        // (so that its safeguards do not lift on a probe that failed):
        // with a key, that record would read as settled under inputs
        // whose own probe decided nothing, and the next start would take
        // it.
        let answered =
            found.apparmor.is_none() && settled(&with_admission(reports.clone(), &admission));
        let key = match (&version, &policies) {
            (Some(version), Some(policies)) if answered => self.key_of(version, policies),
            _ => None,
        };
        let seen = Seen {
            from_record: false,
            admission: Some(admission.clone()),
            policies: policies.as_ref().map(Vec::len),
            ranges: policies.as_deref().map(excluded_ranges).unwrap_or_default(),
            pods: std::mem::take(&mut found.seen),
            label: found.label.clone(),
            apparmor: found.apparmor.clone(),
            fault: found.fault.clone(),
            agent_image: found.agent_image.clone(),
            lingering: found.lingering,
        };
        let mut state = self.state();
        state.seen = Some(seen);
        state.version = version;
        state.key = key;
        state.established = Some(reports);
        state.attempts = Some(found.attempts);
        state.observed = found.observed;
        state.not_shown = found.not_shown;
        state.label = found.label;
        state.apparmor = found.apparmor;
        state.fault = found.fault;
        state.admission_unknown = 0;
        state.admission = Some((admission, Instant::now()));
        state.admission_attempts = admission_attempts;
    }

    /// The housekeeping's part (C46): the admission rules every five
    /// minutes, and the check pods that are past their time. An answer
    /// that could not be had keeps the last one, for
    /// [`ADMISSION_UNKNOWN_MOST`] probes: then the rules count as not
    /// probed, and `fs_isolation` and `distinct_identity` are pending.
    pub async fn housekeep(&self) {
        let due = {
            let state = self.state();
            state.established.is_some()
                && state
                    .admission
                    .as_ref()
                    .is_none_or(|(_, at)| at.elapsed() >= self.admission_every)
        };
        if due && let Some((admission, attempts)) = self.admission_now().await {
            let mut state = self.state();
            let unknown = state.admission_unknown + 1;
            match (&admission, &state.admission) {
                // An answer that could not be had keeps the last one, a
                // few times: rules that nobody has probed for
                // [`ADMISSION_UNKNOWN_MOST`] rounds are not known to be
                // in force any more.
                (Admission::Unknown(why), Some((last, _)))
                    if !matches!(last, Admission::Unknown(_))
                        && unknown < ADMISSION_UNKNOWN_MOST =>
                {
                    tracing::warn!(
                        "the admission rules of a `kubernetes` backend could not be probed \
                         ({unknown} of {ADMISSION_UNKNOWN_MOST} times before they count as \
                         not probed); the last answer stands: {why}"
                    );
                    let last = last.clone();
                    state.admission_unknown = unknown;
                    state.admission = Some((last, Instant::now()));
                }
                _ => {
                    state.admission_unknown = match &admission {
                        Admission::Unknown(_) => unknown,
                        _ => 0,
                    };
                    if let Admission::NotEnforced(rules) = &admission {
                        tracing::error!("{}", not_constrained(rules));
                    }
                    state.admission = Some((admission, Instant::now()));
                    state.admission_attempts = attempts;
                }
            }
        }
        match self.probes.sweep().await {
            Ok(0) => {}
            Ok(n) => tracing::info!("{n} check pods past their time were deleted"),
            Err(e) => tracing::warn!("the check pods could not be looked for: {e}"),
        }
        // The user ids of checks whose pods were not shown gone are the
        // claims' housekeeping's to give back (`Ctx::free_claims`).
    }
}

/// The label of C49 (5) as two labels may be the same profile.
pub fn same_profile(label: &str, name: &str) -> bool {
    label == name || label.strip_suffix(APPARMOR_STACKED) == Some(name)
}

/// The cluster's facts over its API (C42): the version, the dry runs and
/// the network policies, with the rights the chart gives the Hub.
pub struct KubeFacts {
    client: Arc<ApiClient>,
    settings: Settings,
    layout: Layout,
    /// The relay of a Hub outside that dials its agents through one
    /// (C87).
    relay: Option<Arc<super::super::remote::relay::RelayAsk>>,
}

impl KubeFacts {
    pub fn new(client: Arc<ApiClient>, settings: Settings, layout: Layout) -> KubeFacts {
        KubeFacts {
            client,
            settings,
            layout,
            relay: None,
        }
    }

    /// With the relay the Hub dials its agents through (C87).
    #[must_use]
    pub fn with_relay(mut self, relay: Option<super::super::remote::relay::RelayAsk>) -> KubeFacts {
        self.relay = relay.map(Arc::new);
        self
    }
}

impl KubeFacts {
    /// The namespace of the Hub's own pod, as its service account's
    /// directory names it. `None` where the API is reached without one.
    fn own_namespace(&self) -> Option<String> {
        // A Hub outside has no pod; its token file's directory is the
        // keys directory, whose files say nothing of a namespace.
        if self.client.config().outside {
            return None;
        }
        let super::client::Access::Tls {
            token_file: Some(token),
            ..
        } = &self.client.config().access
        else {
            return None;
        };
        let text = std::fs::read_to_string(token.parent()?.join("namespace")).ok()?;
        let name = text.trim();
        let plain = !name.is_empty()
            && name.len() <= 63
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        plain.then(|| name.to_owned())
    }
}

impl KubeFacts {
    /// One object, or what stood in the way, naming `what`.
    async fn read(&self, target: &str, what: &str) -> Result<Value, String> {
        match self.client.get_object(target).await {
            Ok(object) => Ok(object),
            Err(ApiError::Refused {
                refusal: Refusal::Forbidden,
                ..
            }) => Err(format!(
                "the Hub's account may not read {what}: the chart gives `get` on it, by its \
                 name, since the release whose `check` reads the volume's mount options \
                 (`helm upgrade` with this chart gives it)"
            )),
            Err(e) => Err(format!("{what} could not be read: {e}")),
        }
    }

    /// The persistent volume behind a claim, with its mount options.
    async fn claim_volume(&self, namespace: &str, claim: &str) -> VolumeSeen {
        let named = format!("{namespace}/{claim}");
        let object = self
            .read(
                &format!("/api/v1/namespaces/{namespace}/persistentvolumeclaims/{claim}"),
                &format!("the claim `{named}`"),
            )
            .await?;
        let volume = object
            .pointer("/spec/volumeName")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
            .ok_or_else(|| format!("the claim `{named}` is bound to no persistent volume"))?
            .to_owned();
        let object = self
            .read(
                &format!("/api/v1/persistentvolumes/{volume}"),
                &format!("the persistent volume `{volume}`"),
            )
            .await?;
        Ok(crate::backend::PersistentVolumeSeen {
            claim: named,
            volume,
            options: volume_mount_options(&object),
        })
    }

    /// The namespace and the claim of the Hub's own mount of the data
    /// directory, read from the Hub's pod.
    async fn own_claim(&self) -> Result<(String, String), String> {
        let namespace = self.own_namespace().ok_or_else(|| {
            "the Hub's own namespace is not known: the API is not reached as a pod reaches it"
                .to_owned()
        })?;
        let pod = std::env::var("OPENSEAT_POD_NAME")
            .ok()
            .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty())
            .ok_or_else(|| "the Hub's own pod is not known by its name".to_owned())?;
        let object = self
            .read(
                &format!("/api/v1/namespaces/{namespace}/pods/{pod}"),
                &format!("the Hub's own pod `{namespace}/{pod}`"),
            )
            .await?;
        let data_dir = self.layout.data_dir().to_string_lossy().into_owned();
        let claim = claim_mounted_at(&object, &data_dir)
            .ok_or_else(|| format!("the Hub's pod `{pod}` mounts no claim whole at {data_dir}"))?;
        Ok((namespace, claim))
    }
}

/// The first name server of a `resolv.conf`, on the port 53.
pub fn name_server(resolv_conf: &str) -> Option<SocketAddr> {
    resolv_conf.lines().find_map(|line| {
        let mut words = line.split_whitespace();
        (words.next() == Some("nameserver")).then_some(())?;
        let address: IpAddr = words.next()?.parse().ok()?;
        Some(SocketAddr::new(address, 53))
    })
}

impl Facts for KubeFacts {
    fn version(&self) -> BoxFuture<'_, Result<String, String>> {
        Box::pin(async move { self.client.version().await.map_err(|e| e.to_string()) })
    }

    /// A check pod as the probes make them: a directory of the volume and
    /// its log, the agent's image, no authority (none is needed for a pod
    /// that is never made).
    fn good_pod(&self, uid: u32) -> Result<Value, String> {
        let id = openseat_types::id::InstanceId::new();
        let key = format!("{}{id}", super::probes::CHECK_DIR_PREFIX);
        let log = super::kind::log_dir(&self.layout, &id);
        let plan = PodPlan {
            name: crate::remote::cluster::pod_name(id.as_str()),
            instance_id: id.to_string(),
            labels: std::collections::BTreeMap::new(),
            nonce: String::new(),
            installation: String::new(),
            authorities: Vec::new(),
            uid,
            command: vec!["probe".to_owned()],
            workdir: "/tmp".into(),
            app_socket: self.layout.instance_socket(&id),
            hub_socket: None,
            run_dir: self.layout.instance_run_dir(&id),
            log_dir: log.clone(),
            shape: PodShape {
                containers: Vec::new(),
                volumes: Vec::new(),
                uid,
                fixed: std::collections::BTreeMap::new(),
            },
            expected: Expected::default(),
            content: Some(Arc::new(Content {
                kind: PodKind::Check,
                space: String::new(),
                version: String::new(),
                network_open: false,
                spec_hash: String::new(),
                image: self.settings.agent_image.clone(),
                memory_bytes: super::probes::PROBE_MEMORY_BYTES,
                cpu_millis: super::probes::PROBE_CPU_MILLIS,
                mounts: vec![
                    Mount::environment(&key, &self.layout.environment(&key)),
                    Mount::instance_log(id.as_str(), &log),
                ],
                proxy_port: None,
                active_deadline_seconds: None,
            })),
        };
        super::pod::build(&self.settings, &plan).map_err(|e| e.0)
    }

    fn dry_run<'a>(&'a self, pod: &'a Value) -> BoxFuture<'a, DryRun> {
        Box::pin(async move {
            match self.client.create_pod(pod, true).await {
                Ok(admitted) => DryRun::Admitted(admitted),
                Err(ApiError::Refused {
                    refusal: Refusal::Forbidden,
                    message,
                    ..
                }) => DryRun::Refused(message),
                Err(e) => DryRun::Unknown(e.to_string()),
            }
        })
    }

    fn network_policies(&self) -> BoxFuture<'_, Result<Vec<Value>, String>> {
        Box::pin(async move {
            let path = format!(
                "/apis/networking.k8s.io/v1/namespaces/{}/networkpolicies",
                self.settings.namespace
            );
            let listed = self
                .client
                .list(&path, "")
                .await
                .map_err(|e| e.to_string())?;
            if !listed.complete {
                return Err("the list of network policies is not complete".to_owned());
            }
            Ok(listed.items)
        })
    }

    fn name_service(&self) -> Option<SocketAddr> {
        // A Hub outside has the host's `resolv.conf`, which is not the
        // pods' (here: the host's local resolver, which a pod cannot
        // reach, so the control of every network attempt failed): the
        // entry's `name_service` is the pods' (piece 6.4-G).
        if self.client.config().outside {
            return self.settings.name_service;
        }
        name_server(&std::fs::read_to_string("/etc/resolv.conf").ok()?)
    }

    /// The API's service address: what the Hub itself asks, when that is
    /// an address and not a name.
    fn api_server(&self) -> Option<SocketAddr> {
        // The kubeconfig as it is now, not as it was at the start: a
        // changed `server` is what is probed.
        let (host, port) = match self.client.live_server() {
            Some(server) => server?,
            None => {
                let cfg = self.client.config();
                (cfg.host.clone(), cfg.port)
            }
        };
        let host = host.trim_matches(['[', ']']);
        Some(SocketAddr::new(host.parse().ok()?, port))
    }

    fn reaches(&self, target: SocketAddr) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            let connecting = tokio::net::TcpStream::connect(target);
            matches!(
                tokio::time::timeout(CONTROL_WAIT, connecting).await,
                Ok(Ok(_))
            )
        })
    }

    fn reaches_agent(&self, target: SocketAddr) -> BoxFuture<'_, bool> {
        let Some(relay) = self.relay.clone() else {
            return self.reaches(target);
        };
        // Through the relay the Hub does not dial the pod: the relay does,
        // and says `opened` when its connection to the agent's port
        // completed.
        Box::pin(async move {
            matches!(
                relay.ask(&target.to_string(), "check").await,
                Ok(super::super::remote::relay::Asked::Opened(_))
            )
        })
    }

    fn relay(&self) -> Option<Arc<super::super::remote::relay::RelayAsk>> {
        self.relay.clone()
    }

    /// Each right is asked for by a review of the account's own access
    /// (`SelfSubjectAccessReview`), which needs no right of its own
    /// beside the one every authenticated account has, changes nothing,
    /// and answers by verb, resource and subresource: a right to `create
    /// pods/exec` or to `get secrets` is seen as what it is, which no
    /// request for something that is not there shows. Where the review
    /// itself cannot be made, nothing is known of any right: one answer
    /// says so, and `check` counts it.
    fn rights(&self) -> BoxFuture<'_, Vec<RightSeen>> {
        Box::pin(async move {
            let asked = if self.client.config().outside {
                // The Hub's account as the content namespace names it,
                // else the token's own (§10.1): so that a token of
                // another user, an administrator's, is asked the own-pod
                // right of the Hub's account too. An annotation that
                // names no service account is not taken (`check` warns of
                // it): the token's own account is asked.
                let named = match self.namespace().await {
                    NamespaceSeen::Read(object) => object
                        .pointer("/metadata/annotations")
                        .and_then(|a| a.get(super::check::HUB_ACCOUNT_ANNOTATION))
                        .and_then(Value::as_str)
                        .filter(|named| service_account(named).is_some())
                        .map(str::to_owned),
                    _ => None,
                };
                let user = match named {
                    Some(named) => Some(named),
                    None => self.client.who_am_i().await.ok(),
                };
                rights_asked_outside(
                    &self.settings.namespace,
                    user.as_deref().and_then(service_account),
                )
            } else {
                let own = self.own_namespace();
                let pod = std::fs::read_to_string("/etc/hostname").unwrap_or_default();
                let pod = pod.trim();
                let own = own.as_deref().map(|own| (own, pod));
                rights_asked(&self.settings.namespace, own)
            };
            let mut asked = asked;
            if let Some(floor) = &self.settings.epoch_floor {
                // With the fence the account may patch pods (to claim
                // them): the base list's refusal of `patch` on pods goes.
                asked.retain(|r| !(r.resource == "pods" && r.verb == "patch" && !r.given));
                asked.extend(fence_rights(&self.settings.namespace, floor));
            }
            let total = asked.len();
            let mut seen = Vec::new();
            for (nth, right) in asked.into_iter().enumerate() {
                let answer = match self.client.review(&right.review()).await {
                    Ok(answered) => {
                        let status = &answered["status"];
                        let allowed = status["allowed"].as_bool();
                        let error = status["evaluationError"].as_str().unwrap_or("");
                        match allowed {
                            Some(true) => RightAnswer::Allowed,
                            Some(false) if error.is_empty() => RightAnswer::Refused,
                            Some(false) => RightAnswer::Unknown(format!(
                                "the cluster could not evaluate it: {error}"
                            )),
                            None => RightAnswer::Unknown(
                                "the review was answered without a verdict".to_owned(),
                            ),
                        }
                    }
                    Err(e) => {
                        // The review cannot be made: nothing is known of
                        // this right or of those after it.
                        seen.push(RightSeen {
                            what: format!(
                                "{} (and the {} rights that would have been asked after it)",
                                right.what(),
                                total - nth - 1
                            ),
                            given: right.given,
                            newer: right.newer,
                            answer: RightAnswer::Unknown(format!(
                                "the review of the account's own access \
                                 (`selfsubjectaccessreviews.authorization.k8s.io`) could not be \
                                 made: {e}"
                            )),
                        });
                        break;
                    }
                };
                seen.push(RightSeen {
                    what: right.what(),
                    given: right.given,
                    newer: right.newer,
                    answer,
                });
            }
            seen
        })
    }

    fn volumes(&self) -> BoxFuture<'_, (VolumeSeen, VolumeSeen)> {
        Box::pin(async move {
            let content = self
                .claim_volume(&self.settings.namespace, &self.settings.volume_claim)
                .await;
            let hub = if self.client.config().outside {
                Err(
                    "the Hub runs outside the cluster: it has no pod and no claim, and its \
                     host mounts the export itself"
                        .to_owned(),
                )
            } else {
                match self.own_claim().await {
                    Ok((namespace, claim)) => self.claim_volume(&namespace, &claim).await,
                    Err(why) => Err(why),
                }
            };
            (content, hub)
        })
    }

    fn outside(&self) -> BoxFuture<'_, Option<OutsideSeen>> {
        Box::pin(async move {
            if !self.client.config().outside {
                return None;
            }
            let account = self.client.who_am_i().await.map_err(|e| e.to_string());
            let token_end = match self.client.token().await {
                Ok(token) => Ok(token.as_deref().and_then(super::client::token_expiry)),
                Err(e) => Err(e.to_string()),
            };
            let clock = self.client.clock().await.map_err(|e| e.to_string());
            let credential = self.client.credential_seen().await;
            Some(OutsideSeen {
                account,
                token_end,
                clock,
                credential,
            })
        })
    }

    fn fence<'a>(&'a self, good: &'a Value) -> BoxFuture<'a, Option<FenceSeen>> {
        Box::pin(async move {
            let name = self.settings.epoch_floor.clone()?;
            let floor = match self.client.get_floor(&name).await {
                Ok(map) => super::fence::floor_of(&map),
                Err(e) => Err(e.to_string()),
            };
            let try_with = |epoch: Option<i64>| async move {
                match self.client.dry_run_as(good, epoch).await {
                    Ok(admitted) => DryRun::Admitted(admitted),
                    Err(ApiError::Refused {
                        refusal: Refusal::Forbidden | Refusal::Invalid,
                        message,
                        ..
                    }) => DryRun::Refused(message),
                    Err(e) => DryRun::Unknown(e.to_string()),
                }
            };
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(0));
            let (mut below, mut missing, mut own) = (None, None, None);
            if let Ok(floor) = &floor {
                if *floor >= 1 {
                    below = Some(try_with(Some(*floor - 1)).await);
                }
                missing = Some(try_with(None).await);
                own = Some(try_with(Some(now.max(*floor))).await);
            }
            // The chart's objects, by the names the floor's name gives
            // (`<fullname>-epoch-floor`): what a custom name hides is not
            // looked for.
            let mut objects = Vec::new();
            if let Some(full) = name.strip_suffix("-epoch-floor") {
                for (what, kind, object) in [
                    ("policy", "validatingadmissionpolicies", "epoch-fence"),
                    (
                        "binding",
                        "validatingadmissionpolicybindings",
                        "epoch-fence",
                    ),
                    (
                        "floor guard policy",
                        "validatingadmissionpolicies",
                        "epoch-floor-guard",
                    ),
                    (
                        "floor guard binding",
                        "validatingadmissionpolicybindings",
                        "epoch-floor-guard",
                    ),
                ] {
                    let object_name = format!("{full}-{object}");
                    let target =
                        format!("/apis/admissionregistration.k8s.io/v1/{kind}/{object_name}");
                    let seen = match self.client.get_object(&target).await {
                        Ok(_) => Ok(()),
                        Err(e) => Err(e.to_string()),
                    };
                    objects.push((format!("{what} `{object_name}`"), seen));
                }
            }
            Some(FenceSeen {
                config_map: name,
                floor,
                epoch: self.client.epoch_cell().get(),
                below,
                missing,
                own,
                objects,
            })
        })
    }

    fn namespace(&self) -> BoxFuture<'_, NamespaceSeen> {
        Box::pin(async move {
            let target = format!("/api/v1/namespaces/{}", self.settings.namespace);
            match self.client.get_object(&target).await {
                Ok(object) => NamespaceSeen::Read(object),
                Err(ApiError::Refused {
                    refusal: Refusal::Forbidden,
                    ..
                }) => NamespaceSeen::NoRight,
                Err(e) => NamespaceSeen::Unknown(e.to_string()),
            }
        })
    }
}

/// What piece 6.1-D2 adds to a backend: its protections and its images.
pub struct Examiner {
    pub protect: Protect,
    pub images: Arc<super::images::Images>,
}

impl Examiner {
    /// `entry` is every setting of the backend that could change an
    /// answer of the probes, as bytes: an input of the record (C46).
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        facts: Arc<dyn Facts>,
        probes: Arc<dyn PodProbes>,
        settings: &Settings,
        space_uids: (u32, u32),
        uids: Arc<UidClaims>,
        images: Vec<openseat_types::config::ImageConfig>,
    ) -> Examiner {
        let build_uids = uids.range();
        let entry = format!("{settings:?} {space_uids:?} {build_uids:?} {images:?}").into_bytes();
        let images = Arc::new(super::images::Images::new(
            images,
            probes.clone(),
            uids.clone(),
            &settings.architecture,
        ));
        Examiner {
            protect: Protect::new(
                facts,
                probes,
                uids,
                &settings.apparmor_profile,
                space_uids,
                entry,
                images.clone(),
            ),
            images,
        }
    }
}

impl Examiner {
    /// The examiner of a backend on a cluster: the facts over its API and
    /// the probe pods over `cluster`, which is the machine's (the one that
    /// stands down, C96 (2)): never the raw one.
    pub fn on_cluster(
        on: &super::kind::OnCluster,
        cluster: Arc<dyn crate::remote::cluster::Cluster>,
        layout: &Layout,
        creds: &crate::remote::authority::HubCredentials,
        cfg: &crate::remote::machine::RemoteConfig,
    ) -> Examiner {
        let settings = on.cluster.settings().clone();
        let mut runner = super::probes::PodRunner::new(
            cluster,
            creds.clone(),
            layout.clone(),
            &cfg.backend,
            &cfg.installation,
            &cfg.owner_name,
            super::probes::Shape::Pods {
                settings: Box::new(settings.clone()),
                hub_uid: on.hub_uid,
            },
        );
        runner.startup = cfg.startup_timeout;
        runner.poll = cfg.poll;
        // C87: the probe pods' agents are reached the way the instances'
        // are, through the relay where the entry says so.
        runner.route = cfg.route.clone();
        let facts = KubeFacts::new(
            on.cluster.client().clone(),
            settings.clone(),
            layout.clone(),
        )
        .with_relay(
            cfg.route
                .clone()
                .map(|route| crate::remote::relay::RelayAsk::new(creds.clone(), route)),
        );
        Examiner::new(
            Arc::new(facts),
            Arc::new(runner),
            &settings,
            on.space_uids,
            Arc::new(UidClaims::new(
                layout.data_dir().join(super::build::RECORDS_DIR),
                on.build_uids,
            )),
            on.images.clone(),
        )
    }

    /// The claims of `build_uids` the probe pods and the check pods take
    /// their ids from: the backend's builds take theirs from the same
    /// (C18).
    pub fn claims(&self) -> &Arc<UidClaims> {
        self.protect.claims()
    }

    /// Sets the AppArmor label a pod of content must report (C49 (5)):
    /// an instance's pod, and a build's or a maintenance pod as well.
    /// `Err` while no probe pod has reported the label of the runtime's
    /// default profile.
    pub fn expect_label(&self, expected: &mut Expected) -> Result<(), String> {
        let Some((label, stacked, mode)) = self.protect.expected_label() else {
            return Err(
                "no probe pod has reported the AppArmor label of the runtime's default \
                 profile, which every pod must report"
                    .to_owned(),
            );
        };
        expected.apparmor = Some(label);
        expected.apparmor_stacked = stacked;
        expected.apparmor_mode = mode;
        Ok(())
    }

    /// The user ids the open rows of builds hold (C18): no probe pod is
    /// given one of them.
    pub async fn held_build_uids(&self, remote: &crate::remote::machine::Remote) -> BTreeSet<u32> {
        let backend = remote.config().backend.clone();
        match remote.records().list(Some(&backend), true).await {
            Ok(rows) => rows
                .iter()
                .filter(|row| row.kind == openseat_types::remote::RemoteKind::Build)
                .filter_map(|row| u32::try_from(row.uid).ok())
                .collect(),
            Err(e) => {
                tracing::warn!(error = %e, "the rows of builds could not be read for their user ids");
                BTreeSet::new()
            }
        }
    }

    /// The plan of an instance's pod with what the examinations expect of
    /// it: the image by the reference it was examined under, the id it
    /// must report (C58), and the AppArmor label (C49 (5)).
    pub async fn plan_examined(
        &self,
        backend: &super::kind::KubernetesBackend,
        spec: &openseat_types::spec::InstanceSpec,
    ) -> openseat_types::error::Result<PodPlan> {
        let refusal = |why: &'static str, detail: String| {
            crate::error::mark_not_started(Error::new(
                crate::remote::machine::reason_code(why),
                format!("{why}: {detail}"),
            ))
        };
        // A spec names its image by the id the Hub recorded; a pod names
        // it by the operator's reference.
        let named = spec.image.as_deref().filter(|i| !i.is_empty());
        let known = named.and_then(|named| self.images.reference_of(named).ok());
        let renamed = match (&known, named) {
            (Some((reference, _)), Some(named)) if reference != named => {
                let mut renamed = spec.clone();
                renamed.image = Some(reference.clone());
                Some(renamed)
            }
            _ => None,
        };
        let mut plan = backend.pod_plan(renamed.as_ref().unwrap_or(spec)).await?;
        if plan.content.is_none() {
            // The tests' host pods have neither an image nor a profile.
            return Ok(plan);
        }
        let Some((reference, Some(image_id))) = known else {
            return Err(refusal(
                reason::IMAGE_MISSING,
                "no check pod has examined the instance's image on this backend, so its id \
                 is not known"
                    .to_owned(),
            ));
        };
        plan.expected.image_id = Some(image_id);
        plan.expected.image_digests = self.images.digests_of(&reference);
        self.expect_label(&mut plan.expected)
            .map_err(|why| refusal(reason::RUNTIME_UNAVAILABLE, why))?;
        Ok(plan)
    }
}
