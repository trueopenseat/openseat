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

use super::client::Clock;
use super::pod::{NODE_PROFILE_LOADED, NODE_PROFILE_PREFIX, RUNTIME_DEFAULT, Settings};
use super::protect::{
    Admission, DryRun, Examiner, FenceSeen, NamespaceSeen, OutsideSeen, RightAnswer, Seen,
    not_askable, not_constrained, same_profile, service_account,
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

/// The annotation of the content namespace that names the Hub's account,
/// `system:serviceaccount:<namespace>:<name>`: what the chart's install
/// for a Hub outside sets (piece 6.4-F), and `check` compares the token's
/// account with (C84).
pub const HUB_ACCOUNT_ANNOTATION: &str = "openseat.io/hub-account";

/// The annotation Helm puts on what a release made: the release's
/// namespace, where the chart makes the Hub's account.
pub const RELEASE_NAMESPACE_ANNOTATION: &str = "meta.helm.sh/release-namespace";

/// Below this a token's remaining life is a warning (C83).
pub const TOKEN_WARN_SECS: i64 = 7 * 86_400;
/// Below this it is a problem.
pub const TOKEN_FAIL_SECS: i64 = 86_400;
/// What the clock of a Hub outside may differ from the API's beyond the
/// request's own time (C84): the `Date` header has a resolution of one
/// second.
pub const CLOCK_ALLOWANCE: std::time::Duration = std::time::Duration::from_secs(2);
/// A request that took longer says nothing of the clock (C84): the
/// comparison is not conclusive, rather than allowed the request's time.
pub const CLOCK_SLOW_REQUEST: std::time::Duration = std::time::Duration::from_secs(1);

fn annotation<'a>(namespace: &'a NamespaceSeen, key: &str) -> Option<&'a str> {
    match namespace {
        NamespaceSeen::Read(object) => object
            .pointer("/metadata/annotations")
            .and_then(|a| a.get(key))
            .and_then(Value::as_str),
        _ => None,
    }
}

/// Who the token of a Hub outside is for, against the chart's account
/// (C84): a service account, not in the content namespace, and the one
/// the content namespace names; where it names none, in the release's
/// namespace at least.
pub fn judge_account(
    s: &mut ReportSection,
    user: &str,
    content: &str,
    namespace: &NamespaceSeen,
    kubeconfig: bool,
) {
    let Some((own, _)) = service_account(user) else {
        let (what, put) = if kubeconfig {
            (
                "credential",
                "Use a context of `api_kubeconfig` whose user is the chart's account (its \
                 token, or a plug-in that gives one)",
            )
        } else {
            (
                "token",
                "Make a token of the chart's account (`kubectl create token ... --duration`) \
                 and put it in `api_token_file`",
            )
        };
        s.problem(format!(
            "the {what} is for `{user}`, which is not a service account: an administrator's \
             or a person's credential, not the chart's account for a Hub outside. {put}"
        ));
        return;
    };
    if own == content {
        s.problem(format!(
            "the token is for `{user}`, an account of the content namespace, not the chart's \
             account for the Hub, which is made in the release's namespace"
        ));
        return;
    }
    // An annotation that names no service account names no account of
    // the chart's: it is said, and the token's own account is taken, for
    // the own-pod right too.
    let mut said = false;
    let named = match annotation(namespace, HUB_ACCOUNT_ANNOTATION) {
        Some(named) if service_account(named).is_none() => {
            said = true;
            s.warning(format!(
                "the content namespace's annotation `{HUB_ACCOUNT_ANNOTATION}` names \
                 `{named}`, which is not a service account: the token is not compared with \
                 it, and the right to `get` the Hub's own pod is asked of the token's own \
                 account (`{user}`). The chart's install for a Hub outside names its account \
                 there"
            ));
            None
        }
        named => named,
    };
    match (named, annotation(namespace, RELEASE_NAMESPACE_ANNOTATION)) {
        (Some(expected), _) if expected == user => s.shown(format!(
            "the token is for `{user}`, the chart's account for a Hub outside, as the content \
             namespace names it (a `SelfSubjectReview`)"
        )),
        (Some(expected), _) => s.problem(format!(
            "the token is for `{user}`, and the chart's account for the Hub is `{expected}`, \
             as the content namespace names it: another account's token. Make a token of \
             `{expected}`"
        )),
        (None, Some(release)) if release != own => s.problem(format!(
            "the token is for `{user}`, an account of the namespace `{own}`, and the chart was \
             installed in `{release}`: another account's token"
        )),
        (None, _) if said => s.shown(format!(
            "the token is for `{user}` (a `SelfSubjectReview`), a service account outside \
             the content namespace"
        )),
        (None, _) => s.warning(format!(
            "the token is for `{user}` (a `SelfSubjectReview`); the content namespace does not \
             name the Hub's account (the annotation `{HUB_ACCOUNT_ANNOTATION}`, which the \
             chart's install for a Hub outside sets), so it was not compared with the chart's"
        )),
    }
}

/// How near its end a token is (C83), by [`TOKEN_WARN_SECS`] and
/// [`TOKEN_FAIL_SECS`]: what `check` and `admin status` both say.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenLife {
    Good,
    Warning,
    Problem,
}

/// The remaining life of the token of a Hub outside (C83), at `now`
/// (seconds since the epoch), with its text.
pub fn token_life(end: &Result<Option<i64>, String>, now: i64) -> (TokenLife, String) {
    life_of("token", end, now)
}

/// The same for a credential that is `what` (`token`, `client
/// certificate`).
fn life_of(what: &str, end: &Result<Option<i64>, String>, now: i64) -> (TokenLife, String) {
    match end {
        Err(why) => (
            TokenLife::Problem,
            format!("the {what} could not be read: {why}"),
        ),
        Ok(None) => (
            TokenLife::Warning,
            format!(
                "the {what}'s end cannot be read from it (it is no JWT, or names no `exp`): the \
                 documentation makes a bounded token and renews it at half its life"
            ),
        ),
        Ok(Some(end)) => {
            let left = end - now;
            let at = super::client::utc_text(*end);
            let said = if left <= 0 {
                format!("the {what} ends at {at}: it has ended, and the API refuses it")
            } else {
                format!(
                    "the {what} ends at {at}, in {} h ({} days)",
                    left / 3600,
                    left / 86_400
                )
            };
            if left < TOKEN_FAIL_SECS {
                (
                    TokenLife::Problem,
                    format!(
                        "{said}: below one day. Renew it now; the documentation's timer \
                         renews it at half its life"
                    ),
                )
            } else if left < TOKEN_WARN_SECS {
                (
                    TokenLife::Warning,
                    format!("{said}: below seven days. Is its renewal running?"),
                )
            } else {
                (TokenLife::Good, said)
            }
        }
    }
}

/// What `check` and `admin status` say of the credential of a kubeconfig
/// (C98) at `now`: its context, server and kind, and its life. A token
/// and a client certificate the operator renews are judged by the
/// thresholds of a token file (C83); a plug-in's credential is renewed by
/// the Hub, which runs the plug-in again before its end, so its end is
/// shown, and judged only where it is past or the plug-in's last run
/// failed.
pub fn credential_life(
    seen: &Result<super::kubeconfig::CredentialSeen, String>,
    now: i64,
) -> (TokenLife, String) {
    let seen = match seen {
        Ok(seen) => seen,
        Err(why) => return (TokenLife::Problem, format!("the kubeconfig: {why}")),
    };
    let head = format!(
        "the context `{}`, the server `{}`, {}",
        seen.context, seen.server, seen.kind
    );
    let (life, said) = match (seen.exec_ran, &seen.end) {
        (Some(_), _) if seen.exec_error.is_some() => (
            TokenLife::Problem,
            format!(
                "the plug-in's last run failed, and nothing is sent until it succeeds: {}",
                seen.exec_error.as_deref().unwrap_or_default()
            ),
        ),
        (Some(false), _) => (
            TokenLife::Good,
            "the plug-in has not run in this process yet: its credential's end is known once \
             it has"
                .to_owned(),
        ),
        (Some(true), Ok(None)) => (
            TokenLife::Good,
            "the plug-in named no end (`expirationTimestamp`): its credential is kept until \
             the API answers 401, and the plug-in is then run again"
                .to_owned(),
        ),
        (Some(true), Ok(Some(end))) if *end <= now => (
            TokenLife::Problem,
            format!(
                "the plug-in's last credential ended at {}: it is not used, and the plug-in is \
                 run again at the next request; if this stays, the plug-in gives credentials \
                 that have ended",
                super::client::utc_text(*end)
            ),
        ),
        (Some(true), Ok(Some(end))) => (
            TokenLife::Good,
            format!(
                "the plug-in's credential ends at {}; the plug-in is run again {} s before",
                super::client::utc_text(*end),
                super::kubeconfig::EXPIRY_MARGIN
            ),
        ),
        _ if seen.kind == "a client certificate" => life_of("client certificate", &seen.end, now),
        _ => life_of("token", &seen.end, now),
    };
    (life, format!("{head}: {said}"))
}

/// The credential of a Hub outside as a line of `check`: a kubeconfig's
/// (C98) by [`credential_life`], a token file's (C83) by its life. What
/// the credential gave for the request `check` made (`token_end`) is not
/// discarded where a kubeconfig is in use: its failure is a problem of its
/// own where the credential's line did not already say so.
pub fn judge_credential(s: &mut ReportSection, seen: &OutsideSeen, now: i64) {
    match &seen.credential {
        Some(credential) => {
            let (life, said) = credential_life(credential, now);
            match life {
                TokenLife::Good => s.shown(said),
                TokenLife::Warning => s.warning(said),
                TokenLife::Problem => s.problem(said),
            }
            if life != TokenLife::Problem
                && let Err(why) = &seen.token_end
            {
                s.problem(format!(
                    "the kubeconfig's credential could not be taken for the request: {why}"
                ));
            }
        }
        None => judge_token_life(s, &seen.token_end, now),
    }
}

/// The remaining life of the token of a Hub outside (C83), at `now`
/// (seconds since the epoch), as a line of `check`.
pub fn judge_token_life(s: &mut ReportSection, end: &Result<Option<i64>, String>, now: i64) {
    match token_life(end, now) {
        (TokenLife::Good, said) => s.shown(said),
        (TokenLife::Warning, said) => s.warning(said),
        (TokenLife::Problem, said) => s.problem(said),
    }
}

/// What the comparison of the clocks says (C84), with its text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClockVerdict {
    /// Within the allowance.
    Within(String),
    /// Beyond it, or no `Date` to compare: a problem.
    Off(String),
    /// The request took too long for the comparison to say anything.
    NotConclusive(String),
}

/// How far the API's `Date` is from the Hub's clock when the request was
/// sent, and whether that is within the request's own time plus
/// [`CLOCK_ALLOWANCE`] (C84); a request slower than
/// [`CLOCK_SLOW_REQUEST`] is not conclusive.
pub fn judge_clock(clock: &Clock) -> ClockVerdict {
    let Some(date) = clock.date else {
        return ClockVerdict::Off("the API's answer had no `Date` that could be read".to_owned());
    };
    let took = clock
        .received
        .duration_since(clock.sent)
        .unwrap_or_default();
    if took > CLOCK_SLOW_REQUEST {
        return ClockVerdict::NotConclusive(format!(
            "the request for the API's clock took {:.1} s, more than {:.0} s: the comparison \
             of the clocks is not conclusive. Run `check` again; the Hub's times of pods and \
             certificates are its own clock's (C32)",
            took.as_secs_f64(),
            CLOCK_SLOW_REQUEST.as_secs_f64()
        ));
    }
    let allowed = took + CLOCK_ALLOWANCE;
    let (off, way) = match date.duration_since(clock.sent) {
        Ok(ahead) => (ahead, "ahead of"),
        Err(behind) => (behind.duration(), "behind"),
    };
    let said = format!(
        "the API's clock is {:.1} s {way} the Hub's (its `Date`, to the second, against the \
         time the request was sent; the request took {:.1} s)",
        off.as_secs_f64(),
        took.as_secs_f64()
    );
    if off > allowed {
        ClockVerdict::Off(format!(
            "{said}: more than the {:.1} s allowed (the request's time and 2 s). The Hub's \
             times of pods and certificates are its own clock's (C32): keep the host's \
             clock synchronised",
            allowed.as_secs_f64()
        ))
    } else {
        ClockVerdict::Within(format!(
            "{said}: within the {:.1} s allowed",
            allowed.as_secs_f64()
        ))
    }
}

/// What `check` says of a Hub outside the cluster beside what it says
/// inside (C84): the account, the token's life and the clock. `None` for
/// a Hub in the cluster.
async fn outside(
    examiner: &Examiner,
    entry: &Entry<'_>,
    seen_pods: &Seen,
) -> Option<ReportSection> {
    let facts = examiner.protect.facts();
    let seen: OutsideSeen = facts.outside().await?;
    let mut s = ReportSection::new(
        "the Hub outside the cluster (its account, its token and its clock, as the API \
         answers them)",
    );
    let content = entry.settings.map_or("", |s| s.namespace.as_str());
    match &seen.account {
        Ok(user) => judge_account(
            &mut s,
            user,
            content,
            &facts.namespace().await,
            seen.credential.is_some(),
        ),
        Err(why) => s.problem(format!(
            "who the token is for could not be asked (a `SelfSubjectReview`), so it is not \
             known to be the chart's account: {why}"
        )),
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
    judge_credential(&mut s, &seen, now);
    match &seen.clock {
        Ok(clock) => match judge_clock(clock) {
            ClockVerdict::Within(said) => s.shown(said),
            ClockVerdict::Off(why) => s.problem(why),
            ClockVerdict::NotConclusive(why) => s.warning(why),
        },
        Err(why) => s.problem(format!(
            "the API's clock could not be compared with the Hub's: {why}"
        )),
    }
    match entry.settings.and_then(|s| s.name_service) {
        Some(address) => s.shown(format!(
            "the cluster's name service as the pods use it is the entry's `name_service`, {address}: \
             the probe pods' control connects to it (a Hub outside has the host's `resolv.conf`, \
             not the pods')"
        )),
        None => s.problem(
            "the entry has no `name_service`: a Hub outside the cluster cannot read the pods' \
             `resolv.conf`, so the probes' control (a pod with the network connects to the \
             cluster's name service) cannot be made, and `network_policy` and `peer_isolation` \
             stay pending, which refuses every deployment. Set `name_service` to the address of \
             the cluster's name service (`kubectl -n kube-system get service kube-dns`)",
        ),
    }
    route(&mut s, examiner, entry, seen_pods).await;
    s.not_probed("the operator's fencing of an earlier Hub host cannot be checked (C97)");
    Some(s)
}

/// How many of the relay's asks `check` makes of what it must refuse.
const RELAY_REFUSALS: [&str; 3] = [
    "loopback",
    "the cluster's API",
    "the cluster's name service",
];

/// The codes of the relay's own target checks (C87): the refusals `check`
/// accepts for an address the relay must never open. Any other refusal
/// (`relay.unreachable`, `relay.busy`) says the relay did not judge the
/// address at all.
pub const RELAY_MUST_REFUSE: [&str; 4] = [
    "relay.address_class",
    "relay.service_or_node",
    "relay.outside_pod_ranges",
    "relay.port",
];

/// What `check` makes of the relay's answer to an address it must refuse.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    Shown(String),
    Problem(String),
}

/// Judges the relay's answer to a request to open `what` at `to`: only a
/// refusal by one of the relay's own target checks is as it must be.
pub fn judge_refusal(
    what: &str,
    to: &str,
    answer: Result<super::super::remote::relay::Asked, super::super::remote::relay::RelayFault>,
) -> Verdict {
    use super::super::remote::relay::Asked;
    match answer {
        Ok(Asked::Refused { code, .. }) if RELAY_MUST_REFUSE.contains(&code.as_str()) => {
            Verdict::Shown(format!(
                "asked to open {what} ({to}), the relay refused with `{code}`, as it must"
            ))
        }
        Ok(Asked::Refused { code, .. }) => Verdict::Problem(format!(
            "asked to open {what} ({to}), the relay refused with `{code}`, which is not one of \
             its own target checks (the address, the ranges or the port): it did not judge the \
             address, so it is not shown that it would refuse it"
        )),
        Ok(Asked::Opened(_)) => Verdict::Problem(format!(
            "asked to open {what} ({to}), the relay OPENED it: it is a door into the \
             cluster's network. Its pod ranges, service ranges or node ranges are wrong \
             (`outside.podRanges`, `outside.serviceRanges`, `outside.nodeRanges`), or it \
             is not the relay of this release"
        )),
        Err(e) => Verdict::Problem(format!(
            "the relay could not be asked to open {what} ({to}): {e}"
        )),
    }
}

/// What `check` says of the way to the agents (C85, C87): the direct
/// route's words, or the relay: it is asked to open addresses it must
/// refuse and must refuse each, and the probe pods' agents are reached
/// through it.
async fn route(s: &mut ReportSection, examiner: &Examiner, entry: &Entry<'_>, seen: &Seen) {
    let facts = examiner.protect.facts();
    let Some(relay) = facts.relay() else {
        s.shown(
            "the way to the agents is the direct route (`agent_route = \"direct\"`, set on \
             this entry; the relay is the default of a Hub outside, `agent_route = \"relay\"` \
             with `relay_address`): the Hub dials the pods' addresses, which the operator's \
             network routes to its host. The \
             chart's base rule admits `outside.hubAddresses` on the agent's port by `ipBlock`; \
             where a node masquerades the route the rule does not select the Hub, and the \
             agent's certificate is what protects the port (C62, C85)",
        );
        return;
    };
    let port = entry.settings.map_or(7443, |s| s.agent_port);
    s.shown(format!(
        "the way to the agents is the relay (`agent_route = \"relay\"`, the default of a Hub \
         outside) at {}: the Hub dials \
         the relay and never a pod's address; the TLS to each agent, its certificate bound to \
         the one-time value, its pin and its epoch are judged by the Hub and the agent \
         end to end, over the bytes the relay copies (C85, C87)",
        relay.route().addr
    ));
    // What the relay must refuse (C87): the way a service or node address,
    // loopback and the like are kept out of its reach does not depend on
    // its network rule, which may be absent or not enforced.
    let mut asked: Vec<(&str, String)> = vec![(RELAY_REFUSALS[0], format!("127.0.0.1:{port}"))];
    if let Some(api) = facts.api_server() {
        asked.push((RELAY_REFUSALS[1], format!("{}:{port}", ip_text(api))));
    } else {
        s.not_probed(
            "the relay was not asked to open the cluster's API: the entry names it by a name, \
             and the relay opens no name",
        );
    }
    if let Some(dns) = facts.name_service() {
        asked.push((RELAY_REFUSALS[2], format!("{}:{port}", ip_text(dns))));
    }
    for (what, to) in asked {
        match judge_refusal(what, &to, relay.ask(&to, "check").await) {
            Verdict::Shown(t) => s.shown(t),
            Verdict::Problem(t) => s.problem(t),
        }
    }
    if seen.from_record {
        s.not_probed(
            "that the relay opens a probe pod's agent: the protections were taken from the \
             Hub's record, and no probe pod ran",
        );
    } else if seen.pods.is_empty() {
        s.problem(
            "no probe pod's agent was reached through the relay, so what it opens is not \
             shown: either the relay does not carry the Hub's connections or the probe pods \
             did not start (the sections below say which)",
        );
    } else {
        s.shown(format!(
            "the relay opened the connections to the agents of {}",
            count(seen.pods.len(), "probe pod", "probe pods")
        ));
    }
    s.not_probed(
        "that the Hub's own address reaches the relay's pod unchanged (`externalTrafficPolicy: \
         Local`): the relay's network rule admits `outside.hubAddresses` only then. A load \
         balancer in proxy mode opens its own connection to the node and breaks the rule; the \
         rule is widened to the balancer's addresses there, and the client certificate is the \
         only guard",
    );
}

/// The address of a socket address as the relay is asked for it.
fn ip_text(a: std::net::SocketAddr) -> String {
    match a.ip() {
        std::net::IpAddr::V4(v4) => v4.to_string(),
        std::net::IpAddr::V6(v6) => format!("[{v6}]"),
    }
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

/// The fence at the API (6.4-J, C96 (3)): the floor, this Hub's epoch,
/// what the cluster answered to a pod below the floor, to one with no epoch
/// and to one at the epoch a Hub started now would stamp, and the chart's
/// policies. `now` is the Hub's clock in milliseconds.
pub fn judge_fence(s: &mut ReportSection, seen: &FenceSeen, now: i64) {
    use super::fence::{FLOOR_MARK, NO_EPOCH_MARK};
    let name = &seen.config_map;
    let floor = match &seen.floor {
        Ok(floor) => {
            s.shown(format!(
                "the epoch floor is {floor}, in the ConfigMap `{name}`: only the Hub's account \
                 may raise it, and a Hub raises it only when it starts alone in its copy of the \
                 state; a Hub whose epoch is below it stands down"
            ));
            Some(*floor)
        }
        Err(why) => {
            s.problem(format!(
                "the epoch floor cannot be read from the ConfigMap `{name}` ({why}): the Hub \
                 cannot compute its epoch, so no instance starts, and the policy refuses every \
                 change to a pod by the Hub's account while the floor is unreadable"
            ));
            None
        }
    };
    match (seen.epoch, floor) {
        (Some(epoch), Some(floor)) if epoch < floor => s.problem(format!(
            "this process's epoch {epoch} is below the floor {floor}: it would stand down"
        )),
        (Some(epoch), _) => s.shown(format!("this process stamps the epoch {epoch}")),
        (None, Some(floor)) if floor > now => s.problem(format!(
            "the floor {floor} is above this host's clock ({now}): a Hub that started here now \
             would take an epoch below it and stand down. The clock of this host is behind the \
             clock of the host of the Hub that raised the floor"
        )),
        (None, _) => s.shown(format!(
            "a Hub started now takes an epoch of at least {now}, its host's clock in \
             milliseconds (and at least the floor when it joins other members); `check` makes \
             none"
        )),
    }
    // The policy's own words, in the API's report of a denial by the
    // policy `*-epoch-fence` and not in any other refusal's.
    let by_policy = |answer: &DryRun, mark: &str| match answer {
        DryRun::Refused(m)
            if m.contains("ValidatingAdmissionPolicy '")
                && m.contains(super::fence::POLICY_SUFFIX)
                && m.contains(mark) =>
        {
            Some(true)
        }
        DryRun::Refused(_) => Some(false),
        _ => None,
    };
    for (what, answer, mark) in [
        (
            format!(
                "a pod with the epoch {}",
                floor.map_or(0, |f| f.saturating_sub(1))
            ),
            &seen.below,
            Some(FLOOR_MARK),
        ),
        (
            "a pod with no epoch".to_owned(),
            &seen.missing,
            Some(NO_EPOCH_MARK),
        ),
        ("a pod with this host's epoch".to_owned(), &seen.own, None),
    ] {
        let must_refuse = mark.is_some();
        let Some(answer) = answer else {
            if must_refuse && what.starts_with("a pod with the epoch") {
                s.not_probed(
                    "a pod below the floor: the floor is 0 or unread, so none is below it",
                );
            }
            continue;
        };
        match (must_refuse, answer) {
            (true, answer) if by_policy(answer, mark.unwrap_or_default()) == Some(true) => {
                s.shown(format!(
                    "a dry run of {what} was refused by the policy, as it must be: the policy is \
                 there and binds the Hub's account"
                ))
            }
            (true, DryRun::Refused(m)) => s.problem(format!(
                "a dry run of {what} was refused, but not by the epoch fence (its message is not \
                 the policy `*-epoch-fence`'s report of its own words): {m}"
            )),
            (true, DryRun::Admitted(_)) => s.problem(format!(
                "a dry run of {what} was admitted: the policy `epoch-fence` is missing, not \
                 bound to the content namespace, or does not match the Hub's account, so a Hub \
                 on a stale copy of the state is not refused by the cluster"
            )),
            (false, DryRun::Admitted(_)) => s.shown(format!("a dry run of {what} was admitted")),
            (false, DryRun::Refused(m)) => s.problem(format!(
                "a dry run of {what} was refused: {m}. A Hub started here would not make pods"
            )),
            (_, DryRun::Unknown(m)) => s.problem(format!(
                "a dry run of {what} was not answered ({m}): the fence was not probed"
            )),
        }
    }
    for (what, found) in &seen.objects {
        match found {
            Ok(()) => s.shown(format!("the {what} is there")),
            Err(why) if why.to_ascii_lowercase().contains("forbidden") => s.not_probed(format!(
                "the {what}: the Hub's account may not read it (the chart's `-fence` role gives \
                 that right); the dry runs above show it at work"
            )),
            Err(why) => s.problem(format!("the {what} cannot be read: {why}")),
        }
    }
    if seen.objects.is_empty() {
        s.not_probed(format!(
            "the policies by name: the ConfigMap `{name}` is not named `<release>-openseat-hub-epoch-floor`, \
             so the chart's names are not known; the dry runs above show them at work"
        ));
    }
    s.not_probed(
        "that no other Hub of this installation runs with a copy of the state and an epoch \
         above this one's: nothing here can see it; `hub.lock` and the host's fencing do (C97)",
    );
}

async fn fence(examiner: &Examiner, entry: &Entry<'_>) -> Option<ReportSection> {
    let facts = examiner.protect.facts();
    let uid = examiner.claims().range().0;
    let good = facts.good_pod(uid).ok()?;
    let seen = facts.fence(&good).await?;
    let _ = entry;
    let mut s =
        ReportSection::new("the fence at the API (several Hubs, a stale copy of the state)");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(0));
    judge_fence(&mut s, &seen, now);
    Some(s)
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
             nodes' addresses, and no other client). With root not squashed, a mount with \
             the client's default attribute caching has refused root on the volume's root \
             all the same: `actimeo=1` in `storage.nfs.mountOptions` let it in. The cluster \
             said: {text}"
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
    if let Some(section) = outside(examiner, entry, &seen).await {
        out.sections.push(section);
    }
    out.sections
        .push(admission(examiner, &seen, &mut out.set_aside).await);
    out.sections.push(namespace(examiner, entry).await);
    if let Some(section) = fence(examiner, entry).await {
        out.sections.push(section);
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::ReportLevel;
    use std::time::{Duration, SystemTime};

    fn clock(sent: u64, took_ms: u64, date: Option<u64>) -> Clock {
        let at = |s: u64| SystemTime::UNIX_EPOCH + Duration::from_millis(s);
        Clock {
            sent: at(sent),
            received: at(sent + took_ms),
            date: date.map(at),
        }
    }

    /// [6.4-B] The clock of a Hub outside (C84): the request's own time
    /// and two seconds are allowed, either way; the `Date` is to the
    /// second, so one second off is within it and five is not.
    #[test]
    fn the_clock_is_allowed_the_request_s_time_and_two_seconds() {
        let sent = 1_000_000_500;
        let within = |c: &Clock| matches!(judge_clock(c), ClockVerdict::Within(_));
        // The API's clock one second ahead, the `Date` cut to the second.
        assert!(within(&clock(sent, 40, Some(1_000_001_000))));
        // One second behind: the `Date` is up to two seconds before.
        assert!(within(&clock(sent, 40, Some(999_999_000))));
        assert!(within(&clock(1_000_000_999, 40, Some(999_999_000))));
        // Five seconds either way.
        for date in [1_000_005_000, 999_995_000] {
            let ClockVerdict::Off(why) = judge_clock(&clock(sent, 40, Some(date))) else {
                panic!("{date}");
            };
            assert!(why.contains("more than the 2.0 s allowed"), "{why}");
        }
        assert!(matches!(
            judge_clock(&clock(sent, 40, None)),
            ClockVerdict::Off(_)
        ));
    }

    /// [6.4-B] A request that took more than a second says nothing of the
    /// clock (C84): the allowance is not widened by its time, and the
    /// comparison is not conclusive, whether the `Date` is near or far.
    #[test]
    fn a_slow_request_is_not_conclusive() {
        let sent = 1_000_000_500;
        for (took, date) in [
            (4000, 1_000_005_000),
            (4000, 1_000_060_000),
            (1500, 1_000_001_000),
        ] {
            let ClockVerdict::NotConclusive(why) = judge_clock(&clock(sent, took, Some(date)))
            else {
                panic!("{took} {date}");
            };
            assert!(why.contains("not conclusive"), "{why}");
        }
        assert!(matches!(
            judge_clock(&clock(sent, 900, Some(1_000_001_000))),
            ClockVerdict::Within(_)
        ));
    }

    fn levels(s: &ReportSection) -> Vec<ReportLevel> {
        s.lines.iter().map(|l| l.level).collect()
    }

    /// [6.4-B] The token's life (C83): below seven days a warning, below
    /// one a problem; no end that can be read is a warning.
    #[test]
    fn a_token_near_its_end_is_a_warning_and_then_a_problem() {
        let now = 1_800_000_000;
        for (left, level) in [
            (30 * 86_400, ReportLevel::Shown),
            (6 * 86_400, ReportLevel::Warning),
            (12 * 3600, ReportLevel::Problem),
            (-60, ReportLevel::Problem),
        ] {
            let mut s = ReportSection::new("t");
            judge_token_life(&mut s, &Ok(Some(now + left)), now);
            assert_eq!(levels(&s), [level], "{left}");
        }
        let mut s = ReportSection::new("t");
        judge_token_life(&mut s, &Ok(None), now);
        assert_eq!(levels(&s), [ReportLevel::Warning]);
        assert_eq!(
            super::super::client::utc_text(1_800_000_000),
            "2027-01-15 08:00:00 UTC"
        );
    }

    /// [6.4-I] A kubeconfig's credential (C98): its context, server and
    /// kind are named; a token or a client certificate the operator
    /// renews is judged by the thresholds of C83; a plug-in's credential,
    /// which the Hub renews by running the plug-in, has its end shown and
    /// not judged; a kubeconfig that cannot be used is a problem.
    #[test]
    fn a_kubeconfig_credential_names_its_context_and_is_judged_by_its_kind() {
        use super::super::kubeconfig::CredentialSeen;
        let now = 1_800_000_000;
        let seen = |kind: &str, end, exec_ran| {
            Ok(CredentialSeen {
                context: "hub-outside".into(),
                server: "https://192.0.2.20:6443".into(),
                kind: kind.into(),
                end: Ok(end),
                exec_ran,
                exec_error: None,
            })
        };
        for (left, level) in [
            (30 * 86_400, TokenLife::Good),
            (6 * 86_400, TokenLife::Warning),
            (12 * 3600, TokenLife::Problem),
        ] {
            let (life, said) =
                credential_life(&seen("a client certificate", Some(now + left), None), now);
            assert_eq!(life, level, "{said}");
            assert!(
                said.starts_with("the context `hub-outside`, the server `https://192.0.2.20:6443`, a client certificate: the client certificate ends at"),
                "{said}"
            );
            let (life, _) = credential_life(
                &seen("a token in the kubeconfig", Some(now + left), None),
                now,
            );
            assert_eq!(life, level);
        }
        let plugin = "a credential plug-in (`exec`: `get-token`, client.authentication.k8s.io/v1)";
        let (life, said) = credential_life(&seen(plugin, Some(now + 600), Some(true)), now);
        assert_eq!(life, TokenLife::Good);
        assert!(
            said.contains("2027-01-15 08:10:00 UTC") && said.contains(plugin),
            "{said}"
        );
        let (life, said) = credential_life(&seen(plugin, None, Some(true)), now);
        assert_eq!(life, TokenLife::Good);
        assert!(said.contains("401"), "{said}");
        let (life, said) = credential_life(&seen(plugin, None, Some(false)), now);
        assert_eq!(life, TokenLife::Good);
        assert!(said.contains("not run"), "{said}");
        let (life, said) = credential_life(&Err("the kubeconfig k is not used".into()), now);
        assert_eq!(life, TokenLife::Problem);
        assert!(said.contains("not used"), "{said}");
    }

    /// [6.4-I] A plug-in's last failure, and a credential of it that is
    /// past its end, are problems; what the request of `check` found
    /// wrong with the credential is not discarded; and the account's
    /// message names `api_kubeconfig` where a kubeconfig is in use.
    #[test]
    fn a_plugin_that_failed_or_ended_is_a_problem_and_the_account_names_its_form() {
        use super::super::kubeconfig::CredentialSeen;
        let now = 1_800_000_000;
        let plugin = "a credential plug-in (`exec`: `get-token`, client.authentication.k8s.io/v1)";
        let seen = |end, exec_ran, exec_error: Option<&str>| CredentialSeen {
            context: "c".into(),
            server: "https://192.0.2.20:6443".into(),
            kind: plugin.into(),
            end: Ok(end),
            exec_ran,
            exec_error: exec_error.map(str::to_owned),
        };
        let (life, said) = credential_life(
            &Ok(seen(None, Some(false), Some("it failed (exit status: 3)"))),
            now,
        );
        assert_eq!(life, TokenLife::Problem);
        assert!(said.contains("exit status: 3"), "{said}");
        let (life, said) = credential_life(&Ok(seen(Some(now - 5), Some(true), None)), now);
        assert_eq!(life, TokenLife::Problem);
        assert!(said.contains("ended at"), "{said}");
        let (life, _) = credential_life(&Ok(seen(Some(now + 5), Some(true), None)), now);
        assert_eq!(life, TokenLife::Good);

        let outside = |credential, token_end| OutsideSeen {
            account: Ok("u".into()),
            token_end,
            clock: Err("n/a".into()),
            credential,
        };
        let judged = |seen: &OutsideSeen| {
            let mut s = ReportSection::new("t");
            judge_credential(&mut s, seen, now);
            levels(&s)
        };
        // The request's failure is a problem beside a good line.
        let good = Some(Ok(seen(Some(now + 600), Some(true), None)));
        assert_eq!(
            judged(&outside(good.clone(), Err("nothing is sent".into()))),
            [ReportLevel::Shown, ReportLevel::Problem]
        );
        assert_eq!(
            judged(&outside(good, Ok(Some(now + 600)))),
            [ReportLevel::Shown]
        );
        // Said once where the credential's own line says it.
        let failed = Some(Ok(seen(None, Some(false), Some("failed"))));
        assert_eq!(
            judged(&outside(failed, Err("nothing is sent".into()))),
            [ReportLevel::Problem]
        );

        let named = NamespaceSeen::Read(serde_json::json!({"metadata": {"annotations": {}}}));
        for (kubeconfig, said, not) in [
            (true, "api_kubeconfig", "api_token_file"),
            (false, "api_token_file", "api_kubeconfig"),
        ] {
            let mut s = ReportSection::new("t");
            judge_account(&mut s, "kubernetes-admin", "content", &named, kubeconfig);
            let text = s.lines[0].text.clone();
            assert!(text.contains(said) && !text.contains(not), "{text}");
        }
    }

    /// [6.4-B] The account (C84): the chart's, as the content namespace
    /// names it; another, a person or an administrator, or an account of
    /// the content namespace, is a problem.
    #[test]
    fn only_the_chart_s_account_passes() {
        let named = NamespaceSeen::Read(serde_json::json!({"metadata": {"annotations": {
            HUB_ACCOUNT_ANNOTATION: "system:serviceaccount:openseat:openseat-hub",
            RELEASE_NAMESPACE_ANNOTATION: "openseat"}}}));
        let released = NamespaceSeen::Read(serde_json::json!({"metadata": {"annotations": {
            RELEASE_NAMESPACE_ANNOTATION: "openseat"}}}));
        let judged = |user: &str, namespace: &NamespaceSeen| {
            let mut s = ReportSection::new("t");
            judge_account(&mut s, user, "content", namespace, false);
            levels(&s)
        };
        let hub = "system:serviceaccount:openseat:openseat-hub";
        assert_eq!(judged(hub, &named), [ReportLevel::Shown]);
        for user in [
            "system:serviceaccount:openseat:other",
            "system:serviceaccount:content:openseat-hub",
            "kubernetes-admin",
            "system:admin",
        ] {
            assert_eq!(judged(user, &named), [ReportLevel::Problem], "{user}");
        }
        assert_eq!(judged(hub, &released), [ReportLevel::Warning]);
        assert_eq!(
            judged("system:serviceaccount:elsewhere:openseat-hub", &released),
            [ReportLevel::Problem]
        );
        assert_eq!(judged(hub, &NamespaceSeen::NoRight), [ReportLevel::Warning]);
    }

    /// [6.4-B] An annotation `openseat.io/hub-account` that names no
    /// service account is said with a warning (C84): it is not compared,
    /// and the own-pod right is asked of the token's own account, not left
    /// unasked in silence.
    #[test]
    fn an_annotation_that_names_no_service_account_is_a_warning() {
        let hub = "system:serviceaccount:openseat:openseat-hub";
        for named in ["kubernetes-admin", "system:serviceaccount:openseat", ""] {
            let namespace = NamespaceSeen::Read(serde_json::json!({"metadata": {"annotations": {
                HUB_ACCOUNT_ANNOTATION: named,
                RELEASE_NAMESPACE_ANNOTATION: "openseat"}}}));
            let mut s = ReportSection::new("t");
            judge_account(&mut s, hub, "content", &namespace, false);
            assert_eq!(
                levels(&s),
                [ReportLevel::Warning, ReportLevel::Shown],
                "{named}"
            );
            let text = &s.lines[0].text;
            assert!(
                text.contains("not a service account") && text.contains("own pod"),
                "{text}"
            );
        }
    }
}
