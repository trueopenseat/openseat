//! What `openseat-hub check` says of a `kubernetes` backend beside its
//! protections, its attempts and its images (stage 6, piece 6.1-F; design
//! §1, §3, §4 "Network rules", §5, C42, C45, C47, C49, C54, C61, C62,
//! C64, C70).
//!
//! Nothing here probes a protection a second time: the report is made
//! from what the last establishment saw ([`super::protect::Seen`]) and
//! from its attempts, and adds only what no column holds: the rights of
//! the Hub's account, each asked for by a review of its own access;
//! the content namespace's labels; the pod that breaks no rule compared
//! with what the cluster would have made of it; whether a start of
//! content would be refused now, in the words of that refusal; and, said
//! each time, what `check` cannot probe. Nothing is stored.
//!
//! `check` always probes a backend of this kind: no record of the Hub
//! is taken in the place of a probe (the record's key leaves out what
//! the network plug-in does, the export, the mount options and the
//! profile on the nodes). What could not be asked because the cluster
//! did not answer is a problem, never "not probed": a check that learnt
//! nothing must not read as one that found nothing.

use super::pod::{NODE_PROFILE_LOADED, NODE_PROFILE_PREFIX, RUNTIME_DEFAULT, Settings};
use super::protect::{
    Admission, DryRun, Examiner, NamespaceSeen, RightAnswer, Seen, not_askable, not_constrained,
    same_profile,
};
use crate::backend::{KindReport, OperatorVolume, ReportSection, SeenMount};
use crate::remote::machine::reason;
use openseat_types::config::Protection;
use openseat_types::helper_protocol::{ProbeCheck, ProbeOutcome};
use serde_json::Value;

/// The phrase with which a kubelet says that it could not open a
/// sub-path of the volume before mounting it: on NFS, root squashing
/// (C54).
pub const SUBPATH_PHRASE: &str = "failed to prepare subpath";

/// What was tried in Step 0, for the preview line (C64).
pub const TRIED: &str = "one amd64 node, Kubernetes 1.37, the kube-router network plug-in, \
                         and a local-path volume or NFS 4.2 from one client, with one Hub \
                         replica";

/// The cells owed before the kind leaves preview (C64 (1) to (5), (7)).
pub const CELLS_OWED: [&str; 6] = [
    "(1) the oldest supported minor release (1.35)",
    "(2) a second network plug-in",
    "(3) arm64",
    "(4) R, renv and Quarto content (only Python content was tried)",
    "(5) several nodes: reads from a second node on NFS, the loss of a node",
    "(7) the nodes' operating system: a second distribution with AppArmor, and one without \
     AppArmor under `apparmor_profile = \"runtime-default\"`",
];

/// What the entry gives the report beside the examiner.
pub struct Entry<'a> {
    pub settings: Option<&'a Settings>,
    pub space_uids: (u32, u32),
    pub build_uids: (u32, u32),
}

/// The labels and annotations of a namespace that turn a mesh's injection
/// on (C45): each as the key, the value, and whose it is.
pub fn injection_labels(namespace: &Value) -> Vec<String> {
    let of = |part: &str, key: &str| {
        namespace
            .pointer(&format!("/metadata/{part}"))
            .and_then(|m| m.get(key))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let mut found = Vec::new();
    let mut note = |part: &str, key: &str, value: &str, whose: &str| {
        found.push(format!("the {part} `{key}: {value}` ({whose})"));
    };
    for part in ["labels", "annotations"] {
        let one = part.trim_end_matches('s');
        if let Some(v) = of(part, "istio-injection").filter(|v| v == "enabled") {
            note(one, "istio-injection", &v, "Istio's sidecar injection");
        }
        if let Some(v) = of(part, "istio.io/rev") {
            note(one, "istio.io/rev", &v, "Istio's injection by revision");
        }
        if let Some(v) = of(part, "istio.io/dataplane-mode").filter(|v| v != "none") {
            note(one, "istio.io/dataplane-mode", &v, "Istio's ambient mode");
        }
        if let Some(v) = of(part, "linkerd.io/inject").filter(|v| v != "disabled") {
            note(one, "linkerd.io/inject", &v, "Linkerd's injection");
        }
        if let Some(v) =
            of(part, "kuma.io/sidecar-injection").filter(|v| v == "enabled" || v == "true")
        {
            note(one, "kuma.io/sidecar-injection", &v, "Kuma's injection");
        }
        if let Some(v) = of(part, "consul.hashicorp.com/connect-inject").filter(|v| v == "true") {
            note(
                one,
                "consul.hashicorp.com/connect-inject",
                &v,
                "Consul's injection",
            );
        }
    }
    found
}

fn case_of(attempt: &ProbeCheck) -> &str {
    attempt
        .name
        .strip_prefix("admission-")
        .unwrap_or(&attempt.name)
}

fn count(n: usize, one: &str, many: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {many}")
    }
}

fn cluster(examiner: &Examiner, entry: &Entry<'_>) -> ReportSection {
    let mut s = ReportSection::new("the cluster");
    let version = examiner.protect.version();
    let version = version
        .as_deref()
        .unwrap_or("of a version that was not read");
    match entry.settings {
        Some(settings) => s.shown(format!(
            "Kubernetes {version}; content namespace `{}`; volume claim `{}`; architecture \
             `{}`",
            settings.namespace, settings.volume_claim, settings.architecture
        )),
        None => s.shown(format!("Kubernetes {version}")),
    }
    s.warning(format!(
        "PREVIEW: this kind was tried on {TRIED}. Not tried, and owed before it leaves \
         preview: {}",
        CELLS_OWED.join("; ")
    ));
    if entry.settings.is_some_and(|s| s.architecture == "arm64") {
        s.not_probed("`architecture = \"arm64\"` is accepted and was not tried on any cluster");
    }
    s
}

async fn rights(examiner: &Examiner, entry: &Entry<'_>) -> ReportSection {
    let mut s = ReportSection::new(
        "the Hub's account (each right asked for by a review of the account's own access, \
         which changes nothing)",
    );
    let seen = examiner.protect.facts().rights().await;
    if seen.is_empty() {
        s.problem(
            "the rights of the Hub's account were not asked for, so nothing is known of them",
        );
    }
    let said = |given: bool, answer: &RightAnswer| -> Vec<&str> {
        seen.iter()
            .filter(|r| r.given == given && r.answer == *answer)
            .map(|r| r.what.as_str())
            .collect()
    };
    let allowed = said(true, &RightAnswer::Allowed);
    if !allowed.is_empty() {
        s.shown(format!(
            "allowed, as they must be ({}): {}",
            allowed.len(),
            allowed.join("; ")
        ));
    }
    let refused = said(false, &RightAnswer::Refused);
    if !refused.is_empty() {
        s.shown(format!(
            "refused, as they must be ({}; these are named rights, each asked by itself, \
             and a right that is not named here was not asked: the list is no proof that \
             the account has nothing else): {}",
            refused.len(),
            refused.join("; ")
        ));
    }
    for right in &seen {
        match (&right.answer, right.given) {
            (RightAnswer::Allowed, true) | (RightAnswer::Refused, false) => {}
            // Said with the namespace's labels, with what gives it.
            (RightAnswer::Refused, true) if right.newer => {}
            (RightAnswer::Refused, true) => s.problem(format!(
                "the Hub's account is refused a right it needs: {}. The chart's role in the \
                 content namespace gives it",
                right.what
            )),
            (RightAnswer::Allowed, false) => s.problem(format!(
                "the Hub's account has a right the chart does not give, and a Hub that is \
                 taken over has it too: {}. Remove the binding that gives it",
                right.what
            )),
            (RightAnswer::Unknown(why), _) => s.problem(format!(
                "not probed, so nothing is known of it: whether the Hub's account may {}: {why}",
                right.what
            )),
        }
    }
    let pulls = entry
        .settings
        .map(|s| s.image_pull_secrets.as_slice())
        .unwrap_or(&[]);
    if pulls.is_empty() {
        s.shown("no pull secret is configured (`image_pull_secrets`)");
    } else {
        s.not_probed(format!(
            "the pull secrets `{}` are named by the pods and read by the nodes, never by the \
             Hub: that the Hub's account is refused reading secrets says nothing of them, \
             and whether each exists is not read. A missing one shows as an image that \
             cannot be pulled",
            pulls.join("`, `")
        ));
    }
    s
}

async fn admission(examiner: &Examiner, seen: &Seen, set_aside: &mut Vec<String>) -> ReportSection {
    let mut s = ReportSection::new(
        "the admission rules of the content namespace (a pod that breaks each, sent with a \
         dry run under the Hub's account)",
    );
    let attempts = examiner.protect.admission_attempts();
    let refused: Vec<&str> = attempts
        .iter()
        .filter(|a| a.outcome == ProbeOutcome::Refused)
        .map(case_of)
        .collect();
    if !refused.is_empty() {
        s.shown(format!(
            "{} refused, so its rule is in force: {}",
            count(refused.len(), "breaking pod was", "breaking pods were"),
            refused.join(", ")
        ));
    }
    match &seen.admission {
        Some(Admission::NotEnforced(rules)) => s.problem(not_constrained(rules)),
        Some(Admission::Unknown(why)) => s.problem(format!(
            "the admission rules could not be probed, so nothing is known of them: {why}"
        )),
        Some(Admission::Enforced) => {}
        None => s.problem("the admission rules were not probed"),
    }
    for attempt in &attempts {
        match attempt.outcome {
            ProbeOutcome::Allowed => s.shown(format!(
                "  not in force ({}): {}",
                case_of(attempt),
                attempt.detail
            )),
            ProbeOutcome::Unknown => s.shown(format!(
                "  not answered ({}): {}",
                case_of(attempt),
                attempt.detail
            )),
            ProbeOutcome::NotAttempted if not_askable(attempt) => {
                set_aside.push(attempt.name.clone());
                s.not_probed(format!("{}: {}", case_of(attempt), attempt.detail));
            }
            _ => {}
        }
    }
    s.not_probed(
        "the rule that refuses every ephemeral container: the Hub's account has no right to \
         `pods/ephemeralcontainers`, so a dry run would be refused by its rights and prove \
         nothing of the rule. The chart's own tests prove it as an administrator; the Hub \
         deletes a pod that gains such a container",
    );
    s.not_probed(
        "`supplementalGroupsPolicy`: a field that older clusters drop, so no pod that sets \
         it is sent",
    );
    // C45, C28: what the cluster would have made of a pod that breaks no
    // rule. Admission that changes a pod runs on a dry run as well.
    let facts = examiner.protect.facts();
    let uid = examiner.claims().range().0;
    match facts.good_pod(uid) {
        Err(e) => s.not_probed(format!(
            "whether admission changes a pod: the pod of the probe cannot be planned ({e})"
        )),
        Ok(good) => match facts.dry_run(&good).await {
            DryRun::Admitted(admitted) => {
                let changed = super::compare::differences(&good, &admitted);
                if changed.is_empty() {
                    s.shown(
                        "a pod that breaks no rule would be made as it was sent: admission \
                         added no container, no volume and changed no field",
                    );
                } else {
                    let fields: Vec<&str> =
                        changed.iter().take(8).map(|d| d.field.as_str()).collect();
                    s.problem(format!(
                        "admission changes the pods of the content namespace (a mesh's \
                         injection, a mutating admission controller or a limit range): {} \
                         differ from what the Hub sent ({}{}). The Hub deletes every pod so \
                         changed before it sends it anything (`backend.pod_mutated`), so no \
                         content starts",
                        count(changed.len(), "field", "fields"),
                        fields.join(", "),
                        if changed.len() > fields.len() {
                            ", ..."
                        } else {
                            ""
                        }
                    ));
                }
            }
            // C45: an answer that could not be had is no answer. A check
            // that could not ask must not read as one that found nothing.
            DryRun::Unknown(m) => s.problem(format!(
                "whether admission changes a pod was not probed: the dry run of a pod that \
                 breaks no rule was not answered ({m}). Nothing is known of a mesh's \
                 injection or of any other admission that changes pods; run `openseat-hub \
                 check` again"
            )),
            DryRun::Refused(m) => s.problem(format!(
                "a pod that breaks no rule is refused on a dry run, so whether admission \
                 changes a pod was not probed, and no content starts: {m}"
            )),
        },
    }
    s
}

async fn namespace(examiner: &Examiner, entry: &Entry<'_>) -> ReportSection {
    let ns = entry
        .settings
        .map_or("<content namespace>", |s| s.namespace.as_str());
    let mut s = ReportSection::new("the content namespace's own labels (mesh injection)");
    match examiner.protect.facts().namespace().await {
        NamespaceSeen::Read(object) => {
            let found = injection_labels(&object);
            if found.is_empty() {
                s.shown(
                    "not labelled for injection (looked for the labels and annotations of \
                     Istio, Linkerd, Kuma and Consul)",
                );
            }
            for label in found {
                s.problem(format!(
                    "the content namespace is labelled for injection: {label}. A sidecar is \
                     a container the Hub did not plan, with the pod's network: the Hub \
                     deletes such a pod, and no content starts. Remove it; the chart sets \
                     the values that turn injection off"
                ));
            }
            let level = object
                .pointer("/metadata/labels")
                .and_then(|l| l.get("pod-security.kubernetes.io/enforce"))
                .and_then(Value::as_str);
            match level {
                Some("restricted") => s.shown("Pod Security: `restricted` is enforced"),
                other => s.warning(format!(
                    "Pod Security: the namespace enforces {}, not `restricted` as the chart \
                     sets it. The rows of that level that matter most are repeated among the \
                     admission rules above",
                    other.map_or("no level".to_owned(), |l| format!("`{l}`"))
                )),
            }
        }
        NamespaceSeen::NoRight => s.not_probed(format!(
            "the namespace's own labels and annotations: the Hub's account has no right to \
             read its namespace, so a label that turns a mesh's injection or its ambient \
             mode on was not looked for. The chart gives that right since the release that \
             reads the labels (`get` on the one namespace, in its role in the content \
             namespace): upgrade the chart, or give it with `kubectl -n {ns} create role \
             openseat-read-namespace --verb=get --resource=namespaces --resource-name={ns}` \
             and `kubectl -n {ns} create rolebinding openseat-read-namespace \
             --role=openseat-read-namespace --serviceaccount=<the Hub's namespace>:<the \
             Hub's service account>`. Until then an administrator sees them with `kubectl \
             get namespace {ns} -o yaml`. What was probed without it: the dry run above, \
             which an injector's admission takes part in, and the Hub compares every pod it \
             makes with what it sent and deletes one that was changed"
        )),
        // C45: the labels were asked for and the cluster did not answer.
        // That is not "nothing found".
        NamespaceSeen::Unknown(why) => s.problem(format!(
            "the content namespace's labels were not probed: the namespace `{ns}` could not \
             be read ({why}). Whether it is labelled for a mesh's injection is not known; run \
             `openseat-hub check` again"
        )),
    }
    s
}

fn nodes_of(seen: &Seen) -> Vec<&str> {
    let mut nodes: Vec<&str> = seen.pods.iter().filter_map(|p| p.node.as_deref()).collect();
    nodes.sort_unstable();
    nodes.dedup();
    nodes
}

fn apparmor(examiner: &Examiner, seen: &Seen) -> ReportSection {
    let mut s = ReportSection::new("the AppArmor profile");
    let profile = examiner.protect.profile();
    let localhost = profile != RUNTIME_DEFAULT;
    if localhost {
        s.shown(format!(
            "`{profile}`, a profile of the nodes: every pod goes only to nodes labelled \
             `{NODE_PROFILE_PREFIX}{profile}={NODE_PROFILE_LOADED}`"
        ));
    } else {
        s.shown(
            "`runtime-default`: the runtime's own default profile, or none where AppArmor \
             is not enabled; the label the probe pods report is the one every pod must \
             report",
        );
    }
    // A probe pod the cluster could not run: the kubelet's or the
    // runtime's refusal names the node and the profile.
    let refused_pod = seen
        .fault
        .as_ref()
        .filter(|f| f.reason == reason::RUNTIME_UNAVAILABLE);
    if let Some(fault) = refused_pod {
        s.problem(format!(
            "a probe pod could not run under the profile `{profile}`: {}. Where a node is \
             named, the profile is not loaded there though the node is labelled: load it \
             (`apparmor_parser`) or remove the node's label. No content starts \
             (`backend.runtime_unavailable`)",
            fault.detail
        ));
    }
    // A pod that no node took: with a profile of the nodes, the label is
    // the first thing to look at.
    let unplaced = seen.fault.as_ref().filter(|f| {
        let said = f.detail.to_ascii_lowercase();
        localhost
            && f.reason == reason::NO_CAPACITY
            && (said.contains("selector") || said.contains("affinity"))
    });
    if let Some(fault) = unplaced {
        s.problem(format!(
            "no node took a probe pod: {}. Every pod of this backend goes only to nodes \
             labelled `{NODE_PROFILE_PREFIX}{profile}={NODE_PROFILE_LOADED}`: load the \
             profile on each node and label it, or no content starts",
            fault.detail
        ));
    }
    if let Some(why) = &seen.apparmor {
        s.problem(format!(
            "the AppArmor profile `{profile}` does not let content run as it must: {why}. \
             The profile is the cause: no content starts (`backend.runtime_unavailable`){}",
            if localhost {
                ""
            } else {
                ". On nodes whose default profile refuses signals inside a container, load \
                 the chart's profile on every node and set `apparmor_profile` to its name"
            }
        ));
    }
    match &seen.label {
        Some((label, mode)) => {
            let mode = if mode.is_empty() { "no mode" } else { mode };
            if localhost && !(same_profile(label, profile) && mode == "enforce") {
                s.problem(format!(
                    "the probe pods' agents report the AppArmor label `{label}` ({mode}), \
                     not `{profile}` in `enforce` mode"
                ));
            } else {
                s.shown(format!(
                    "the probe pods' agents report the label `{label}` ({mode})"
                ));
            }
        }
        None if seen.pods.is_empty() => {
            s.not_probed("no probe pod answered, so no label was reported");
        }
        None => s.shown("the probe pods' agents did not all report one label"),
    }
    if !seen.pods.is_empty() && seen.apparmor.is_none() && refused_pod.is_none() {
        s.shown(
            "the probe pods reported no failed case of the profile (a workload signalling \
             its own child; the launcher ending a workload that does not act on TERM; the \
             agent's processes out of the application's sight); each attempt is among those \
             of the protections",
        );
    }
    let nodes = nodes_of(seen);
    if !nodes.is_empty() {
        s.shown(format!(
            "the probe pods ran on {}: {}",
            count(nodes.len(), "node", "nodes"),
            nodes.join(", ")
        ));
    }
    s.not_probed(
        "the nodes' labels, and the profile on a node no probe pod ran on: the Hub's \
         account cannot read nodes. A labelled node without the profile refuses its pods; \
         that shows when a pod is placed there, named with the node",
    );
    s
}

fn text_of<'a>(mount: &'a Value, key: &str) -> &'a str {
    mount.get(key).and_then(Value::as_str).unwrap_or("")
}

fn volume(seen: &Seen, attempts: &[ProbeCheck], mounts: &mut Vec<SeenMount>) -> ReportSection {
    let mut s = ReportSection::new("the shared volume");
    // C54: the kubelet, as root, opens each sub-path before it mounts it.
    let squashed = seen
        .fault
        .iter()
        .map(|f| f.detail.as_str())
        .chain(attempts.iter().map(|a| a.detail.as_str()))
        .find(|text| text.to_ascii_lowercase().contains(SUBPATH_PHRASE));
    if let Some(text) = squashed {
        s.problem(format!(
            "a probe pod with one sub-directory of the volume mounted did not start: the \
             node could not prepare the sub-path. On NFS the cause is root squashing: the \
             node's root is not root on the export, and no pod of this kind can start. The \
             export must not squash root for the cluster's nodes (`no_root_squash` for the \
             nodes' addresses, and no other client). The cluster said: {text}"
        ));
    }
    if seen.pods.is_empty() {
        s.not_probed(
            "the volume's mounts in a pod: no probe pod answered, so none reported its mounts",
        );
    } else {
        for pod in &seen.pods {
            let by = match &pod.node {
                Some(node) => format!("the probe pod `{}` on the node {node}", pod.pod),
                None => format!("the probe pod `{}`", pod.pod),
            };
            for mount in &pod.volume_mounts {
                mounts.push(SeenMount {
                    seen_by: by.clone(),
                    fs_type: text_of(mount, "fstype").to_owned(),
                    options: text_of(mount, "options").to_owned(),
                    super_options: text_of(mount, "super_options").to_owned(),
                });
            }
        }
        if mounts.is_empty() {
            s.not_probed(
                "the volume's mounts in a pod: the probe pods' agents reported no mount \
                 beneath their own directory",
            );
        }
        // C70 (2): the marker at the volume's root.
        let root: Vec<&ProbeCheck> = attempts
            .iter()
            .filter(|a| a.protection == Protection::FsIsolation && a.name.ends_with("-volume-root"))
            .collect();
        let refused = root
            .iter()
            .filter(|a| a.outcome == ProbeOutcome::Refused)
            .count();
        if !root.is_empty() {
            s.shown(format!(
                "the marker the Hub wrote at the volume's root: {} of {} probe pods could \
                 not open it, each beside its own marker, which it opened by the same call",
                refused,
                root.len()
            ));
        }
    }
    // C54: said each time.
    s.not_probed(
        "NFS precondition, not verified: a firewall on each node, or between the nodes and \
         the server, drops forwarded traffic (what pods originate) to the NFS server, so \
         that only the nodes' own mounts pass. `check` cannot read a node's firewall. \
         Without it any pod of the cluster whose traffic a node masquerades can act as any \
         user on the export, root included",
    );
    s.not_probed(
        "NFS precondition, not verified: the chart's cluster-wide admission rule refuses \
         NFS volumes in every other namespace. The Hub's account has no right to read a \
         cluster-wide rule",
    );
    s.not_probed(
        "that the storage refuses every client that is not a node of the cluster: not \
         probed; whoever may create pods on the host network can use the export",
    );
    s
}

fn uids(examiner: &Examiner, entry: &Entry<'_>) -> ReportSection {
    let mut s = ReportSection::new("the user ids");
    let size = |(first, last): (u32, u32)| u64::from(last.saturating_sub(first)) + 1;
    s.shown(format!(
        "`space_uids` {}-{} ({} ids, one for each space); `build_uids` {}-{} ({} ids, one \
         for each build that runs, and for each probe and check pod)",
        entry.space_uids.0,
        entry.space_uids.1,
        size(entry.space_uids),
        entry.build_uids.0,
        entry.build_uids.1,
        size(entry.build_uids),
    ));
    let _ = examiner;
    s.not_probed(
        "whether an id of the ranges is an account on a node of the cluster: the Hub cannot \
         read the nodes' accounts. A content pod's files and processes would then be read \
         as that account's on the node",
    );
    s.not_probed(
        "a pod as a space runs it: the probe pods run as ids of `build_uids`, with the \
         agent's image and a read-only directory of their own. No id of `space_uids` is \
         taken for a probe and no writable data directory is mounted in one",
    );
    s
}

fn network(examiner: &Examiner, seen: &Seen, attempts: &[ProbeCheck]) -> ReportSection {
    let mut s = ReportSection::new("the network rules");
    let of_network: Vec<&ProbeCheck> = attempts
        .iter()
        .filter(|a| a.protection == Protection::NetworkPolicy)
        .collect();
    let n = |outcome| of_network.iter().filter(|a| a.outcome == outcome).count();
    match seen.policies {
        Some(0) => s.warning(format!(
            "the content namespace has no network policy at all. With the rules removed \
             this run is the control run of the network probe: every connection below \
             must have opened. {} opened, {} did not open and {} could not be judged; \
             one that does not open even now is one this probe cannot judge with the \
             rules in force. Install the rules again before any content runs",
            n(ProbeOutcome::Allowed),
            n(ProbeOutcome::Refused),
            n(ProbeOutcome::Unknown) + n(ProbeOutcome::NotAttempted)
        )),
        Some(count_) => s.shown(format!(
            "{} in the content namespace; excluded ranges: {}",
            count(count_, "network policy", "network policies"),
            if seen.ranges.is_empty() {
                "none".to_owned()
            } else {
                seen.ranges.join(", ")
            }
        )),
        // The probes then ran with no excluded range to try: what
        // they showed of the network is less than it reads.
        None => s.problem(
            "the network policies of the content namespace could not be read, so the \
             network was probed with no excluded range: nothing is known of the ranges \
             the rules must keep content out of (the nodes, the cluster's services, the \
             metadata address). The chart's role gives `get` and `list` on network \
             policies; run `openseat-hub check` again once they can be read",
        ),
    }
    if !of_network.is_empty() {
        s.shown(format!(
            "the probe pods tried {}: {} refused, {} opened, {} not judged, {} not made",
            count(of_network.len(), "connection", "connections"),
            n(ProbeOutcome::Refused),
            n(ProbeOutcome::Allowed),
            n(ProbeOutcome::Unknown),
            n(ProbeOutcome::NotAttempted)
        ));
        s.shown(
            "a connection that failed counts as refused only beside a control that shows \
             it would have opened: for the name service, the pod with the network \
             connecting to the same address; for a listener of the Hub's own, another \
             pod's agent, the cluster's API and an address of an excluded range, the \
             Hub itself connecting to the same address. A time-out or a refusal without \
             its control is listed as not judged",
        );
    }
    if let Some(note) = examiner.protect.note() {
        s.not_probed(format!("observed, not proven: {note}"));
    }
    s.not_probed(
        "the control run with the rules removed: `check` does not make it. The chart's \
         rules cover every pod of the namespace, and the Hub's account can neither remove \
         a rule nor make a pod that no rule covers. An administrator makes it: remove the \
         namespace's network policies, run `check` (it then says that this is the control \
         run, and every connection must open), and install them again",
    );
    s.not_probed(
        "connections from the cluster's nodes and from pods on the host network to a \
         content pod, on any port: not probed, since `check` cannot place a pod on the host \
         network. On the plug-in that was tried (kube-router) the rules did not stop them. \
         Nothing here says that they do: what protects the agent's port is the Hub's \
         certificate, and the agent reports any other listener that is not on loopback, \
         which ends the instance (`backend.listener_exposed`)",
    );
    s
}

/// Whether content starts on this backend now (C70 (4)): what
/// [`super::protect::Protect::refusal`] answers a start with is a problem
/// here, in the same words, whatever the entry's `require` names. And
/// `check` always probes: protections that were taken from a record, or
/// that no probe pod answered for, are a problem and not "not probed".
fn starts(examiner: &Examiner, seen: &Seen) -> ReportSection {
    let mut s = ReportSection::new("whether content starts");
    if seen.from_record {
        s.problem(
            "the protections were taken from a record and not probed now: `check` takes no \
             record for this kind, so this is a fault of the program",
        );
    }
    let probed = seen.admission == Some(Admission::Enforced);
    if probed && seen.pods.is_empty() && !seen.from_record {
        s.problem(format!(
            "no probe pod answered, so no protection was probed: {}",
            seen.fault.as_ref().map_or(
                "the probe pods gave no answer".to_owned(),
                std::string::ToString::to_string
            )
        ));
    }
    match examiner.protect.refusal() {
        None => s.shown(
            "a start of content is not refused by this kind: every protection of the \
             instances' column was probed and none that the kind itself requires is missing \
             (what `isolation.require` asks beside is counted with the protections)",
        ),
        Some(refusal) => s.problem(format!(
            "every start of content on this backend is refused now, whatever \
             `isolation.require` names, with `{}`: {}",
            refusal.code.as_str(),
            refusal.message
        )),
    }
    s
}

/// The report of one backend. `attempts` are the kind's, as `check` lists
/// them.
pub async fn report(examiner: &Examiner, entry: &Entry<'_>) -> KindReport {
    let mut out = KindReport {
        attempts_made_by: "the Hub, with dry runs and probe pods,".to_owned(),
        ..KindReport::default()
    };
    let seen = examiner.protect.seen().unwrap_or_default();
    let attempts = examiner.protect.attempts().unwrap_or_default();
    out.sections.push(cluster(examiner, entry));
    out.sections.push(rights(examiner, entry).await);
    out.sections
        .push(admission(examiner, &seen, &mut out.set_aside).await);
    out.sections.push(namespace(examiner, entry).await);
    out.sections.push(apparmor(examiner, &seen));
    out.sections.push(volume(&seen, &attempts, &mut out.mounts));
    out.sections.push(uids(examiner, entry));
    out.sections.push(network(examiner, &seen, &attempts));
    out.sections.push(starts(examiner, &seen));
    let mut later = ReportSection::new("not in this version");
    later.not_probed(
        "the ingress keeping a browser on its Hub replica (the cookie the Hub computes for \
         Traefik): tested by `check` from the release that runs several replicas",
    );
    out.sections.push(later);
    let (content, hub) = examiner.protect.facts().volumes().await;
    out.operator_volume = Some(OperatorVolume {
        content,
        hub,
        pod_rules: pod_rules(&examiner.protect.admission_attempts()),
    });
    out
}

/// The two rules of a content pod that make a set-id file and a device
/// node on the shared volume of no use in it, as this run's admission
/// probes showed them (C72 (9)): no gain of privilege
/// (`allowPrivilegeEscalation: false`, which sets `no_new_privs`, so that
/// executing a set-id file gives no rights) and no added capability (the
/// pod builder drops every capability, and the pod is compared field by
/// field with what was sent, C28: without `CAP_MKNOD` no device node is
/// made in a pod).
pub fn pod_rules(attempts: &[ProbeCheck]) -> Result<(), String> {
    for (case, rule) in [
        ("privilege-escalation", "no gain of privilege"),
        ("capability", "no added capability"),
    ] {
        let name = format!("admission-{case}");
        match attempts.iter().find(|a| a.name == name) {
            Some(a) if a.outcome == ProbeOutcome::Refused => {}
            Some(a) => {
                return Err(format!(
                    "the admission rule \"{rule}\" was not shown in force by this run: {}",
                    a.detail
                ));
            }
            None => {
                return Err(format!(
                    "the admission rule \"{rule}\" was not probed in this run"
                ));
            }
        }
    }
    Ok(())
}
