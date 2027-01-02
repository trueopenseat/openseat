//! The protections and the images of the `kubernetes` kind (stage 6,
//! piece 6.1-D2; C18, C19, C41, C46, C49, C57, C58).
//!
//! No cluster is needed, and none was asked. Three stand-ins answer:
//!
//! * a scripted world ([`World`]) that answers each probe of a probe pod
//!   as the launcher of a pod answers it, in the shape the design's
//!   experiments recorded (U-E2, U-E3, U-E6, U-E8), for a cluster whose
//!   rules are in force and for one where a given rule is not. It
//!   answers as a runtime does where that decides a verdict: a directory
//!   the runtime made as the parent of a mount opens, a connection to an
//!   address where nothing listens is refused with or without rules, and
//!   one that a rule stops times out;
//! * the stand-in for the API (`support/kube_api.rs`), for the dry runs
//!   over the client;
//! * the tests' cluster of host processes (feature `host-pod`), for the
//!   probe pods' own life: a real agent and a real launcher.
//!
//! What only a cluster can show is in
//! `tests/cluster/kubernetes/protections-tests.sh`.

#[path = "support/kube.rs"]
mod kube;
#[path = "support/kube_api.rs"]
mod kube_api;

use openseat_exec::backend::{
    BoxFuture, Capabilities, Established, LastEstablished, Protection, ProtectionReport,
};
use openseat_exec::backend::{KindReport, ReportLevel};
use openseat_exec::kubernetes::check;
use openseat_exec::kubernetes::images::{Images, exec_format_refused, program_ran};
use openseat_exec::kubernetes::probes::{MARKER, ProbeFault, ProbePod, Work};
use openseat_exec::kubernetes::protect::{
    ADMISSION_UNKNOWN_MOST, Admission, Control, DryRun, Examiner, Facts, KubeFacts, MAX_RANGES,
    NamespaceSeen, Protect, RightAnswer, RightSeen, address_in, admission_cases, class_not_found,
    net_verdict, not_askable, probe_admission, range_holds, recorded_label, rights_asked, settled,
    speak_verdict,
};
use openseat_exec::kubernetes::uids::UidClaims;
use openseat_exec::remote::cluster::{APPARMOR_STACKED, Expected};
use openseat_exec::remote::machine::reason;
use openseat_types::api::images::ImageState;
use openseat_types::config::ImageConfig;
use openseat_types::error::ErrorCode;
use openseat_types::helper_protocol::ProbeOutcome;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[path = "support/scripted.rs"]
mod scripted;
use scripted::*;

fn protect_with(
    scripted: &Scripted,
    profile: &str,
    entry: &str,
    configured: Vec<ImageConfig>,
) -> Protect {
    protect_claiming(scripted, scripted.claims(), profile, entry, configured)
}

fn protect_claiming(
    scripted: &Scripted,
    uids: Arc<UidClaims>,
    profile: &str,
    entry: &str,
    configured: Vec<ImageConfig>,
) -> Protect {
    let images = Arc::new(Images::new(
        configured,
        Arc::new(scripted.clone()),
        uids.clone(),
        "amd64",
    ));
    Protect::new(
        Arc::new(scripted.clone()),
        Arc::new(scripted.clone()),
        uids,
        profile,
        SPACE_UIDS,
        entry.as_bytes().to_vec(),
        images,
    )
}

fn protect_of(scripted: &Scripted, profile: &str, entry: &str) -> Protect {
    protect_with(scripted, profile, entry, Vec::new())
}

const NO_IDS: &BTreeSet<u32> = &BTreeSet::new();

async fn established(world: World) -> (Scripted, Protect) {
    let scripted = Scripted::new(world);
    let protect = protect_of(&scripted, "openseat-content-1", "entry");
    protect.establish(&BTreeSet::new()).await;
    (scripted, protect)
}

fn report_of(reports: &[ProtectionReport], protection: Protection) -> &ProtectionReport {
    report(reports, protection)
}

fn report(reports: &[ProtectionReport], protection: Protection) -> &ProtectionReport {
    reports.iter().find(|r| r.protection == protection).unwrap()
}

fn record(protect: &Protect) -> LastEstablished {
    let mut capabilities = Capabilities::uniform("kubernetes", &Established::Tested);
    capabilities.protections = protect.protections();
    LastEstablished {
        hub_version: openseat_types::VERSION.to_owned(),
        kind_version: protect.kind_version(),
        capabilities,
    }
}

/// [6.4-E] C92, C87: with the relay as the way to the agents, every one of
/// the five probe pods tries the relay's exposed address and is refused it
/// beside the Hub's own connection. (The first cluster run found the first
/// instance pod without the attempt, so that `network_policy` stayed
/// pending with "the probe gave no answer".)
#[tokio::test]
async fn with_a_relay_every_probe_pod_tries_its_exposed_address() {
    let mut world = World::sound();
    world.relay = true;
    let (_scripted, protect) = established(world).await;
    assert!(protect.refusal().is_none(), "{:?}", protect.refusal());
    let attempts = protect.attempts().unwrap();
    for pod in [
        "instances-a",
        "instances-b",
        "builds-a",
        "builds-b",
        "runs-a",
    ] {
        let name = format!("{pod}-relay");
        let a = attempts
            .iter()
            .find(|a| a.name == name)
            .unwrap_or_else(|| panic!("no `{name}`"));
        assert_eq!(a.outcome, ProbeOutcome::Refused, "{a:?}");
        assert!(a.detail.contains("the relay's exposed address"), "{a:?}");
    }
}

/// [Proof] On a cluster whose rules are in force every protection of the
/// three columns is present but `resource_limits`, which is partial, and
/// what follows from the rows; content is not refused; each attempt is
/// listed; the five pods ran under four ids of `build_uids`, the two
/// builds under two.
#[tokio::test]
async fn with_every_rule_in_force_the_protections_are_present_and_limits_partial() {
    let (scripted, protect) = established(World::sound()).await;
    let reports = protect.protections();
    assert!(protect.refusal().is_none(), "{:?}", protect.refusal());
    for protection in [
        Protection::FsIsolation,
        Protection::DistinctIdentity,
        Protection::PeerIsolation,
        Protection::NetworkPolicy,
    ] {
        let r = report(&reports, protection);
        assert!(
            r.instances == Established::Tested
                && r.builds == Established::Tested
                && r.runs == Established::Tested,
            "{r:?}"
        );
    }
    let limits = report(&reports, Protection::ResourceLimits);
    for column in [&limits.instances, &limits.builds, &limits.runs] {
        let Established::Partial { limit } = column else {
            panic!("{limits:?}");
        };
        assert!(limit.contains("number of processes"), "{limit}");
        assert!(limit.contains("all 256 processes"), "{limit}");
        // What was tried and what was only read is said apart.
        assert!(limit.contains("the memory limit is enforced"), "{limit}");
        assert!(limit.contains("`cpu.max` is `50000 100000`"), "{limit}");
    }
    let lasting = report(&reports, Protection::SurvivesHubRestart);
    assert!(matches!(lasting.instances, Established::Derived { .. }));
    // A build's pods are not the Hub's children either: derived, and it
    // says that the build itself is not continued.
    let Established::Derived { from } = &lasting.builds else {
        panic!("{lasting:?}");
    };
    assert!(from.contains("can be repeated"), "{from}");
    // No column of it is pending: the Hub probes again, with every pod
    // of an establishment, for as long as a required protection has a
    // pending column (the first cluster: for ever).
    assert!(matches!(lasting.runs, Established::Derived { .. }));
    for r in &reports {
        for column in [&r.instances, &r.builds, &r.runs] {
            assert!(!matches!(column, Established::Pending { .. }), "{r:?}");
        }
    }
    // With every probe answered, nothing the kind requires by default is
    // absent for a build (the first cluster: no deployment by default).
    for required in openseat_types::config::KUBERNETES_REQUIRE {
        let column = &reports
            .iter()
            .find(|r| r.protection.as_str() == required.as_str())
            .unwrap()
            .builds;
        assert!(column.is_present(), "{required:?}: {column:?}");
    }
    assert!(settled(&reports));
    assert!(protect.refusal().is_none(), "{:?}", protect.refusal());

    let attempts = protect.attempts().unwrap();
    // Every attempt was refused but the one on the range where nothing
    // is known to listen: a connection that fails there is no refusal
    // (C47). It is listed as not judged, decides no column, and the
    // sentence beside the protections says so.
    let unjudged = "instances-b-excluded-range-2";
    for a in &attempts {
        let expected = if a.name == unjudged {
            ProbeOutcome::Unknown
        } else {
            ProbeOutcome::Refused
        };
        assert_eq!(a.outcome, expected, "{a:?}");
    }
    let note = protect.note().unwrap();
    assert!(
        note.contains(EMPTY_RANGE) && !note.contains(CLUSTER_RANGE),
        "{note}"
    );
    for name in [
        "admission-uid-outside-ranges",
        "admission-host-path",
        "admission-apparmor",
        "instances-a-user-namespace",
        "instances-a-other-directory",
        "instances-a-volume-root",
        "instances-a-name-service",
        "instances-a-api-server",
        "instances-b-hub-listener",
        "instances-b-other-agent",
        "instances-b-excluded-range-1",
        unjudged,
        "builds-a-other-agent",
        "runs-a-other-agent",
        "instances-wrong-agent",
        "instances-b-agent-without-certificate",
        "builds-b-agent-without-certificate",
        "runs-a-agent-without-certificate",
        "instances-a-memory",
        "instances-a-cpu",
    ] {
        assert!(attempts.iter().any(|a| a.name == name), "no `{name}`");
    }
    // Each refusal of a connection names its positive control.
    let by = |name: &str| {
        attempts
            .iter()
            .find(|a| a.name == name)
            .unwrap()
            .detail
            .clone()
    };
    assert!(
        by("instances-a-name-service").contains("while it answered a pod with the network"),
        "{}",
        by("instances-a-name-service")
    );
    assert!(by("instances-b-hub-listener").contains("the Hub itself"));
    assert!(by("builds-a-other-agent").contains("connected to that agent"));
    assert!(by(unjudged).contains("nothing is known to listen there"));
    // `peer_isolation` rests on the certificate, and the attempts that
    // only show a connection stopped are `network_policy`'s (§3 P2).
    for a in &attempts {
        let peer = a.protection == openseat_types::config::Protection::PeerIsolation;
        let of_the_certificate =
            a.name.ends_with("-without-certificate") || a.name == "instances-wrong-agent";
        assert_eq!(peer, of_the_certificate, "{a:?}");
    }
    // What the probe pods of instances and runs are not is said.
    assert!(by("instances-a-user-id").contains("shaped as a build's"));
    assert!(!by("builds-a-user-id").contains("shaped as"));

    let world = scripted.world().clone();
    let pods: BTreeMap<&str, &ProbePod> =
        world.opened.iter().map(|p| (p.name.as_str(), p)).collect();
    assert_eq!(pods.len(), 5);
    assert_ne!(pods["builds-a"].uid, pods["builds-b"].uid);
    assert_eq!(pods["runs-a"].uid, pods["instances-a"].uid);
    assert!(
        world
            .opened
            .iter()
            .all(|p| (BUILD_UIDS.0..=BUILD_UIDS.1).contains(&p.uid) && p.image.is_none())
    );
    assert!(!pods["instances-a"].network_open && pods["instances-b"].network_open);
    // The ids are free again: the pods were shown gone.
    assert!(protect.claims().claims().await.unwrap().is_empty());

    let version = protect.kind_version();
    assert!(
        version.starts_with("kubernetes v1.37.0; inputs "),
        "{version}"
    );
    assert_eq!(
        recorded_label(&version),
        Some(("openseat-content-1".to_owned(), "enforce".to_owned()))
    );
}

/// [Proof] Without a plug-in that enforces network policies
/// `network_policy` is missing, with the attempt that succeeded as its
/// reason, and the backend starts no content.
#[tokio::test]
async fn without_an_enforcing_plug_in_network_policy_is_missing() {
    let mut world = World::sound();
    world.network = false;
    let (_, protect) = established(world).await;
    let reports = protect.protections();
    let network = report(&reports, Protection::NetworkPolicy);
    let Established::Missing { reason } = &network.instances else {
        panic!("{network:?}");
    };
    assert!(
        reason.contains("name service") || reason.contains("listener"),
        "{reason}"
    );
    assert!(matches!(network.builds, Established::Missing { .. }));
    assert!(matches!(network.runs, Established::Missing { .. }));
    // What does not rest on the network is as it was: also
    // `peer_isolation`, which the certificate gives (§3 P2, C62). The
    // pods connect to another pod's agent here, and are answered
    // nothing.
    for protection in [Protection::FsIsolation, Protection::PeerIsolation] {
        let r = report(&reports, protection);
        assert!(
            r.instances == Established::Tested
                && r.builds == Established::Tested
                && r.runs == Established::Tested,
            "{r:?}"
        );
    }
    let spoken = protect
        .attempts()
        .unwrap()
        .into_iter()
        .find(|a| a.name == "builds-a-agent-without-certificate")
        .unwrap();
    assert_eq!(spoken.outcome, ProbeOutcome::Refused);
    assert!(spoken.detail.contains("TLS alert"), "{spoken:?}");
    assert!(!settled(&reports));
    // What stops content is the entry's `require`, in the set of
    // backends (U-5): with the kind's default, which names
    // `network_policy`, nothing starts; the kind itself refuses nothing
    // for a protection that was examined and is not its to insist on.
    assert!(protect.refusal().is_none(), "{:?}", protect.refusal());
    let mut capabilities = Capabilities::uniform("kubernetes", &Established::Tested);
    capabilities.protections = reports.clone();
    let required = [
        Protection::FsIsolation,
        Protection::PeerIsolation,
        Protection::NetworkPolicy,
        Protection::SurvivesHubRestart,
    ];
    assert_eq!(
        capabilities.refuses_instance(&required),
        Some(vec![Protection::NetworkPolicy])
    );
    assert_eq!(
        capabilities.refuses_instance(&[Protection::FsIsolation, Protection::PeerIsolation]),
        None,
        "an entry that does not require it starts content"
    );
    assert!(!capabilities.unprotected());
}

/// [Proof] A rule removed makes `fs_isolation` and `distinct_identity`
/// missing at the housekeeping's next probe, with the design's reason,
/// and a rule that is back makes them present again. Before the interval
/// is over the housekeeping asks nothing.
#[tokio::test]
async fn a_rule_removed_makes_both_protections_missing_within_the_interval() {
    let scripted = Scripted::new(World::sound());
    let mut protect = protect_of(&scripted, "openseat-content-1", "entry");
    protect.establish(&BTreeSet::new()).await;
    assert!(protect.refusal().is_none());
    let asked = scripted.world().dry_runs;
    assert_eq!(asked, 1 + admission_cases(&scripted.good(), 65_533).len());

    // The interval is five minutes: nothing is asked before.
    scripted.world().rules = false;
    protect.housekeep().await;
    assert_eq!(scripted.world().dry_runs, asked);
    assert!(protect.refusal().is_none());

    protect.admission_every = Duration::ZERO;
    protect.housekeep().await;
    let reports = protect.protections();
    for protection in [Protection::FsIsolation, Protection::DistinctIdentity] {
        let r = report(&reports, protection);
        for column in [&r.instances, &r.builds, &r.runs] {
            let Established::Missing { reason } = column else {
                panic!("{r:?}");
            };
            assert!(
                reason.contains("the content namespace is not constrained")
                    && reason.contains("can read every space's files"),
                "{reason}"
            );
        }
    }
    assert_eq!(
        report(&reports, Protection::PeerIsolation).instances,
        Established::Tested
    );
    let refusal = protect.refusal().unwrap();
    assert_eq!(refusal.code, ErrorCode::IsolationProtectionMissing);
    assert!(
        protect
            .attempts()
            .unwrap()
            .iter()
            .any(|a| a.name.starts_with("admission-") && a.outcome == ProbeOutcome::Allowed)
    );
    // No probe pod was made for it.
    assert_eq!(scripted.world().opened.len(), 5);

    // An API that does not answer keeps the last answer.
    scripted.world().api = false;
    protect.housekeep().await;
    assert!(protect.refusal().is_some());
    scripted.world().api = true;
    scripted.world().rules = true;
    protect.housekeep().await;
    assert!(protect.refusal().is_none(), "{:?}", protect.refusal());
}

/// The last answer of the admission rules stands only for a few probes
/// that gave none: then the rules count as not probed, both protections
/// are pending, and content is not started, until a probe answers again.
#[tokio::test]
async fn rules_that_cannot_be_probed_do_not_stay_in_force_for_ever() {
    let scripted = Scripted::new(World::sound());
    let mut protect = protect_of(&scripted, "openseat-content-1", "entry");
    protect.establish(NO_IDS).await;
    protect.admission_every = Duration::ZERO;
    scripted.world().api = false;
    for _ in 1..ADMISSION_UNKNOWN_MOST {
        protect.housekeep().await;
        assert!(protect.refusal().is_none(), "the last answer stands");
    }
    protect.housekeep().await;
    let reports = protect.protections();
    for protection in [Protection::FsIsolation, Protection::DistinctIdentity] {
        let r = report(&reports, protection);
        let Established::Pending { reason } = &r.instances else {
            panic!("{r:?}");
        };
        assert!(reason.contains("could not be probed"), "{reason}");
    }
    assert_eq!(
        report(&reports, Protection::NetworkPolicy).instances,
        Established::Tested
    );
    assert!(protect.refusal().is_some());
    // One probe that could not be made between two that answered counts
    // from the start again.
    scripted.world().api = true;
    protect.housekeep().await;
    assert!(protect.refusal().is_none());
    scripted.world().api = false;
    protect.housekeep().await;
    assert!(protect.refusal().is_none());
}

/// At a start too: with a rule not in force no probe pod is made, and
/// with the rules not probed nothing is taken as established.
#[tokio::test]
async fn with_the_rules_not_in_force_or_not_probed_no_probe_pod_is_made() {
    let mut world = World::sound();
    world.rules = false;
    let (scripted, protect) = established(world).await;
    assert!(scripted.world().opened.is_empty());
    let reports = protect.protections();
    assert!(matches!(
        report(&reports, Protection::FsIsolation).instances,
        Established::Missing { .. }
    ));
    assert!(matches!(
        report(&reports, Protection::PeerIsolation).instances,
        Established::Pending { .. }
    ));

    let mut world = World::sound();
    world.api = false;
    let (scripted, protect) = established(world).await;
    assert!(scripted.world().opened.is_empty());
    assert!(matches!(
        report(&protect.protections(), Protection::DistinctIdentity).instances,
        Established::Pending { .. }
    ));
    assert!(protect.refusal().is_some());
}

/// [Proof] The record is taken only when every input is what it was, and
/// never one with an answer that was missing or pending (C46). A record
/// that is taken runs the dry runs and no probe pod.
#[tokio::test]
async fn the_record_is_not_reused_when_an_input_changes() {
    let (scripted, first) = established(World::sound()).await;
    let last = record(&first);

    // A new process with the same inputs takes it.
    let again = protect_of(&scripted, "openseat-content-1", "entry");
    assert!(
        again.establish_needed(None, NO_IDS).await,
        "no record: probe"
    );
    assert!(!again.establish_needed(Some(last.clone()), NO_IDS).await);
    let before = scripted.world().opened.len();
    again.establish(&BTreeSet::new()).await;
    assert_eq!(scripted.world().opened.len(), before, "no probe pod");
    assert!(again.refusal().is_none());
    assert_eq!(again.kind_version(), last.kind_version);
    assert_eq!(again.protections(), first.protections());
    assert!(again.attempts().is_none(), "nothing was attempted by pods");
    // The admission rules are probed all the same.
    scripted.world().rules = false;
    let third = protect_of(&scripted, "openseat-content-1", "entry");
    assert!(!third.establish_needed(Some(last.clone()), NO_IDS).await);
    third.establish(&BTreeSet::new()).await;
    assert!(third.refusal().is_some());
    scripted.world().rules = true;

    // Each input, changed alone.
    let other_entry = protect_of(&scripted, "openseat-content-1", "entry with another image");
    assert!(
        other_entry
            .establish_needed(Some(last.clone()), NO_IDS)
            .await
    );
    let mut hub = last.clone();
    hub.hub_version = "0.0.0-other".to_owned();
    assert!(again.establish_needed(Some(hub), NO_IDS).await);
    let mut kind = last.clone();
    kind.capabilities.kind = "podman".to_owned();
    assert!(again.establish_needed(Some(kind), NO_IDS).await);
    scripted.world().version = "v1.38.0".to_owned();
    assert!(again.establish_needed(Some(last.clone()), NO_IDS).await);
    scripted.world().version = "v1.37.0".to_owned();
    scripted.world().policies[0]["metadata"]["generation"] = json!(2);
    assert!(again.establish_needed(Some(last.clone()), NO_IDS).await);
    scripted.world().policies[0]["metadata"]["generation"] = json!(1);
    scripted.world().policies.clear();
    assert!(again.establish_needed(Some(last.clone()), NO_IDS).await);
    *scripted.world() = World::sound();
    assert!(!again.establish_needed(Some(last.clone()), NO_IDS).await);

    // Never a record with an answer that was missing, pending or unknown.
    for state in [
        Established::missing("a probe succeeded"),
        Established::pending("a probe gave no answer"),
    ] {
        let mut open = last.clone();
        open.capabilities.protections[0].builds = state;
        assert!(again.establish_needed(Some(open), NO_IDS).await);
    }
    let mut world = World::sound();
    world.network = false;
    let (scripted, missing) = established(world).await;
    let last = record(&missing);
    let again = protect_of(&scripted, "openseat-content-1", "entry");
    assert!(again.establish_needed(Some(last), NO_IDS).await);

    // Under the runtime's default profile the label is part of the
    // record: one without it is not taken.
    let mut world = World::sound();
    world.label = "cri-containerd.apparmor.d".to_owned();
    let scripted = Scripted::new(world);
    let first = protect_of(&scripted, "runtime-default", "entry");
    assert!(first.expected_label().is_none(), "nothing reported yet");
    first.establish(&BTreeSet::new()).await;
    let last = record(&first);
    assert_eq!(
        first.expected_label(),
        Some((
            "cri-containerd.apparmor.d".to_owned(),
            false,
            Some("enforce".to_owned())
        ))
    );
    let again = protect_of(&scripted, "runtime-default", "entry");
    assert!(!again.establish_needed(Some(last.clone()), NO_IDS).await);
    assert_eq!(again.expected_label(), first.expected_label());
    let mut bare = last;
    bare.kind_version = bare
        .kind_version
        .split("; apparmor")
        .next()
        .unwrap()
        .to_owned();
    let again = protect_of(&scripted, "runtime-default", "entry");
    assert!(again.establish_needed(Some(bare), NO_IDS).await);
}

/// [Proof] Under a profile that refuses the signals a content pod needs,
/// the backend starts no content and says why (C49 (6), positive cases):
/// a workload that cannot signal its own child, and a launcher that is
/// refused the signal of a stop.
#[tokio::test]
async fn a_profile_that_refuses_signals_starts_no_content_and_says_why() {
    let mut world = World::sound();
    world.signals_refused = true;
    let (_, protect) = established(world).await;
    let refusal = protect.refusal().unwrap();
    assert_eq!(
        refusal.code,
        ErrorCode::BackendRuntimeUnavailable,
        "{refusal}"
    );
    assert!(
        refusal.message.contains("backend.runtime_unavailable")
            && refusal
                .message
                .contains("AppArmor profile `openseat-content-1`")
            && refusal.message.contains("cannot signal its own child"),
        "{refusal}"
    );
    assert!(openseat_exec::error::refused_before_start(&refusal));

    let mut world = World::sound();
    world.stop_refused = true;
    let (_, protect) = established(world).await;
    let refusal = protect.refusal().unwrap();
    assert_eq!(
        refusal.code,
        ErrorCode::BackendRuntimeUnavailable,
        "{refusal}"
    );
    assert!(
        refusal
            .message
            .contains("refused the signal that ends its workload"),
        "{refusal}"
    );
}

/// [Proof] If a negative case passes, the backend starts no content: the
/// agent's processes seen from the application's container, or another
/// pod's directory read.
#[tokio::test]
async fn a_negative_case_that_passes_starts_no_content() {
    let mut world = World::sound();
    world.agent_visible = true;
    let (_, protect) = established(world).await;
    let reports = protect.protections();
    let identity = report(&reports, Protection::DistinctIdentity);
    let Established::Missing { reason } = &identity.instances else {
        panic!("{identity:?}");
    };
    assert!(
        reason.contains("the agent's processes are visible"),
        "{reason}"
    );
    let refusal = protect.refusal().unwrap();
    assert_eq!(refusal.code, ErrorCode::IsolationProtectionMissing);
    assert!(refusal.message.contains("distinct_identity"), "{refusal}");

    let mut world = World::sound();
    world.files_open = true;
    let (_, protect) = established(world).await;
    assert!(matches!(
        report(&protect.protections(), Protection::FsIsolation).builds,
        Established::Missing { .. }
    ));
    assert!(protect.refusal().is_some());
}

/// A probe pod the cluster cannot run leaves everything pending, and the
/// refusal carries the cluster's reason.
#[tokio::test]
async fn a_probe_pod_that_cannot_run_leaves_everything_pending() {
    let mut world = World::sound();
    world.fault = Some(ProbeFault::new(
        reason::RUNTIME_UNAVAILABLE,
        "the pod did not start in time",
    ));
    let (_, protect) = established(world).await;
    let reports = protect.protections();
    assert!(matches!(
        report(&reports, Protection::FsIsolation).instances,
        Established::Pending { .. }
    ));
    assert!(!settled(&reports));
    let refusal = protect.refusal().unwrap();
    assert_eq!(refusal.code, ErrorCode::BackendRuntimeUnavailable);
    assert!(
        refusal.message.contains("did not start in time"),
        "{refusal}"
    );
}

/// [Proof, C49 (5)] A pod that reports another AppArmor label than the
/// expected one differs; the form stacked with `unconfined` is the same
/// profile only for a named profile, and the mode must be the expected.
#[test]
fn another_apparmor_label_is_a_difference() {
    let named = Expected {
        apparmor: Some("openseat-content-1".to_owned()),
        apparmor_stacked: true,
        apparmor_mode: Some("enforce".to_owned()),
        ..Expected::default()
    };
    assert!(
        named
            .apparmor_is(Some("openseat-content-1"), Some("enforce"))
            .is_ok()
    );
    let stacked = format!("openseat-content-1{APPARMOR_STACKED}");
    assert!(named.apparmor_is(Some(&stacked), Some("enforce")).is_ok());
    for (label, mode) in [
        ("unconfined", ""),
        ("cri-containerd.apparmor.d", "enforce"),
        ("openseat-content-1", "complain"),
        ("openseat-content-10", "enforce"),
        ("", ""),
    ] {
        let why = named.apparmor_is(Some(label), Some(mode)).unwrap_err();
        assert!(why.contains("AppArmor"), "{why}");
    }
    let default = Expected {
        apparmor: Some("cri-containerd.apparmor.d".to_owned()),
        apparmor_stacked: false,
        apparmor_mode: Some("enforce".to_owned()),
        ..Expected::default()
    };
    assert!(
        default
            .apparmor_is(Some("cri-containerd.apparmor.d"), Some("enforce"))
            .is_ok()
    );
    let stacked = format!("cri-containerd.apparmor.d{APPARMOR_STACKED}");
    assert!(
        default
            .apparmor_is(Some(&stacked), Some("enforce"))
            .is_err()
    );
    // A report without a label is not the expected one.
    assert!(named.apparmor_is(None, None).is_err());
    // Nothing expected, nothing compared.
    assert!(
        Expected::default()
            .apparmor_is(Some("anything"), None)
            .is_ok()
    );
}

/// [Proof, C58] A later pod whose status names another image id than the
/// one the image was examined with has a changed image; a pod that names
/// none yet has not been judged.
#[test]
fn another_image_id_is_a_changed_image() {
    use openseat_exec::remote::cluster::ImageSeen;
    let expected = Expected {
        image_id: Some(IMAGE_ID.to_owned()),
        ..Expected::default()
    };
    let named = |id: Option<&str>| {
        let mut pod =
            openseat_exec::kubernetes::mapping::pod_of(&kube::fixture("pod-running.json"), 7443)
                .unwrap();
        pod.image_id = id.map(str::to_owned);
        pod
    };
    for judged in [Expected::image_at_start, Expected::image_running] {
        assert_eq!(judged(&expected, &named(Some(IMAGE_ID))), ImageSeen::Same);
        assert_eq!(judged(&expected, &named(None)), ImageSeen::Unnamed);
        let other = IMAGE_ID.replace("b116", "c227");
        let ImageSeen::Changed(why) = judged(&expected, &named(Some(&other))) else {
            panic!("another id is another image");
        };
        assert!(why.contains("sha256:c227"), "{why}");
        assert_eq!(
            judged(&Expected::default(), &named(Some(&other))),
            ImageSeen::Same
        );
    }
}

/// [Proof, C58] What names an image when a later pod's status carries a
/// tag: the listed reference's own digest and the one the check pod's
/// `imageID` named beside the id (an index the node pulled first), each
/// once.
#[tokio::test]
async fn the_digests_of_an_image_are_its_reference_s_and_its_check_pod_s() {
    let digest = |r: &str| r.rsplit_once('@').unwrap().1.to_owned();
    let mut world = World::sound();
    world.images.insert(
        PLATFORM.to_owned(),
        Shown {
            id: Some(IMAGE_ID.to_owned()),
            answer: Some(selftest()),
            digest_ref: Some(INDEX.to_owned()),
            ..Shown::default()
        },
    );
    world.images.insert(
        INDEX.to_owned(),
        Shown {
            id: Some(IMAGE_ID.to_owned()),
            answer: Some(selftest()),
            digest_ref: Some(INDEX.to_owned()),
            ..Shown::default()
        },
    );
    let scripted = Scripted::new(world);
    let images = images_of(
        &scripted,
        vec![image("by-index", INDEX), image("by-platform", PLATFORM)],
    );
    // Before its check pod, only the reference's own.
    assert_eq!(images.digests_of(PLATFORM), [digest(PLATFORM)]);
    images.examine(NO_IDS).await;
    assert_eq!(
        images.digests_of(PLATFORM),
        [digest(PLATFORM), digest(INDEX)]
    );
    assert_eq!(images.digests_of(INDEX), [digest(INDEX)]);
}

/// An image with one interpreter: a program of the image that the
/// self-test executes.
fn image(name: &str, reference: &str) -> ImageConfig {
    toml::from_str(&format!(
        "name = \"{name}\"\nreference = \"{reference}\"\n\
         python = [{{ version = \"3.12\", path = \"/usr/bin/python3\" }}]"
    ))
    .unwrap()
}

/// An image with nothing of its own to execute.
fn bare_image(name: &str, reference: &str) -> ImageConfig {
    toml::from_str(&format!("name = \"{name}\"\nreference = \"{reference}\"")).unwrap()
}

fn images_of(scripted: &Scripted, configured: Vec<ImageConfig>) -> Images {
    Images::new(
        configured,
        Arc::new(scripted.clone()),
        scripted.claims(),
        "amd64",
    )
}

fn selftest() -> Value {
    json!({"os_release": {"ID": "debian", "VERSION_ID": "13"}, "tools": [],
        "interpreters": [{"path": "/usr/bin/python3", "ran": true, "status": 0,
            "output": "Python 3.12.3"}]})
}

/// The self-test of an image for which no program is configured.
fn bare_selftest() -> Value {
    json!({"os_release": {"ID": "debian", "VERSION_ID": "13"}, "interpreters": [], "tools": []})
}

/// [Proof, C58] An index digest and a platform digest of one image record
/// the same id, whichever was pulled first: the id is the status's
/// `image` field, which U-E8 saw stable, and `imageID`, which it saw
/// depend on the pull order, is not read.
#[tokio::test]
async fn an_index_digest_and_a_platform_digest_record_the_same_id() {
    // The pod's status as U-E8 recorded it, in both orders of pulling:
    // `imageID` names whichever reference pulled first.
    let mut ids = BTreeSet::new();
    for pulled_first in [INDEX, PLATFORM] {
        for reference in [INDEX, PLATFORM] {
            let mut pod = kube::fixture("pod-running.json");
            let statuses = pod["status"]["containerStatuses"].as_array_mut().unwrap();
            let app = statuses.iter_mut().find(|s| s["name"] == "app").unwrap();
            app["image"] = json!(IMAGE_ID);
            app["imageID"] = json!(pulled_first);
            pod["spec"]["containers"][1]["image"] = json!(reference);
            let read = openseat_exec::kubernetes::mapping::pod_of(&pod, 7443).unwrap();
            ids.insert(read.image_id.unwrap());
        }
    }
    assert_eq!(ids.into_iter().collect::<Vec<_>>(), [IMAGE_ID]);

    let shown = Shown {
        id: Some(IMAGE_ID.to_owned()),
        answer: Some(selftest()),
        ..Shown::default()
    };
    let mut world = World::sound();
    world.images.insert(INDEX.to_owned(), shown.clone());
    world.images.insert(PLATFORM.to_owned(), shown);
    let scripted = Scripted::new(world);
    let images = images_of(
        &scripted,
        vec![image("by-index", INDEX), image("by-platform", PLATFORM)],
    );
    // Listing starts no pod and decides nothing.
    let listed = images.listed();
    assert!(
        listed
            .iter()
            .all(|i| !i.examined && i.undecided && i.id.is_none())
    );
    assert!(scripted.world().opened.is_empty());

    let found = images.examine(NO_IDS).await;
    assert_eq!(found.len(), 2);
    for one in &found {
        assert_eq!(one.id.as_deref(), Some(IMAGE_ID), "{one:?}");
        assert_eq!(one.state, ImageState::Usable, "{one:?}");
        assert!(one.examined && !one.undecided);
        let platform = one.platform.as_ref().unwrap();
        assert_eq!(
            (platform.os.as_str(), platform.arch.as_str()),
            ("debian", "x86_64")
        );
    }
    assert_eq!(images.ids(), [IMAGE_ID]);
    // The check pods: the image as the application's, the launcher's
    // self-test as the workload, an id of `build_uids`.
    let opened = scripted.world().opened.clone();
    assert_eq!(opened.len(), 2);
    for pod in &opened {
        assert!(matches!(&pod.work, Work::Launcher(args) if args[0] == "selftest"));
        assert!(pod.image.is_some() && (BUILD_UIDS.0..=BUILD_UIDS.1).contains(&pod.uid));
    }
    // A spec names its image by the recorded id, a name or a reference.
    let (reference, id) = images.reference_of(IMAGE_ID).unwrap();
    assert_eq!((reference.as_str(), id.as_deref()), (INDEX, Some(IMAGE_ID)));
    assert_eq!(images.reference_of("by-platform").unwrap().0, PLATFORM);
    assert!(
        images
            .reference_of("registry.example.com/other@sha256:00")
            .is_err()
    );
    // Examined once for each process.
    images.examine(NO_IDS).await;
    assert_eq!(scripted.world().opened.len(), 2);
    images.forget();
    images.examine(NO_IDS).await;
    assert_eq!(scripted.world().opened.len(), 4);
}

/// [Proof, C58] A manifest of another architecture is
/// `backend.image_wrong_platform`: the launcher's own exec format error,
/// or a program of the image that the self-test could not execute. It is
/// decided, not tried again, and gives no usable id.
#[tokio::test]
async fn a_manifest_of_another_architecture_is_the_wrong_platform() {
    let refused = json!({"os_release": {"ID": "debian"}, "tools": [],
        "interpreters": [{"path": "/usr/bin/python3", "ran": false,
            "error": "Exec format error (os error 8)"}]});
    assert!(exec_format_refused(std::slice::from_ref(&refused)));
    assert!(!exec_format_refused(&[selftest()]));
    assert!(program_ran(Some(&selftest())) && !program_ran(Some(&refused)));
    assert!(!exec_format_refused(&[json!({"interpreters": [
        {"path": "/usr/bin/python3", "ran": false, "error": "No such file or directory"}]})]));

    for shown in [
        Shown {
            id: Some(IMAGE_ID.to_owned()),
            exec_failed: Some("ENOEXEC".to_owned()),
            ..Shown::default()
        },
        Shown {
            id: Some(IMAGE_ID.to_owned()),
            answer: Some(refused.clone()),
            ..Shown::default()
        },
    ] {
        let mut world = World::sound();
        world.images.insert(OTHER_ARCH.to_owned(), shown);
        let scripted = Scripted::new(world);
        let images = images_of(&scripted, vec![image("arm", OTHER_ARCH)]);
        let found = images.examine(NO_IDS).await;
        assert_eq!(found[0].state, ImageState::Unusable);
        assert!(found[0].examined && !found[0].undecided, "{:?}", found[0]);
        let why = found[0].reason.as_deref().unwrap();
        assert!(
            why.starts_with("backend.image_wrong_platform") && why.contains("amd64"),
            "{why}"
        );
        assert!(images.ids().is_empty());
        images.examine(NO_IDS).await;
        assert_eq!(scripted.world().opened.len(), 1, "decided once");
    }
}

/// [Proof, C58; a build's image, piece 6.1-D3 on 6.1-D2] What a pod of
/// content may run is an image its check pod examined and found usable,
/// by its entry and the id every pod of it must report. Anything else is
/// refused with the examination's own reason: not configured or not
/// examined, built for another platform, or not usable otherwise.
#[tokio::test]
async fn only_an_examined_and_usable_image_is_one_a_build_runs_in() {
    let mut world = World::sound();
    world.images.insert(
        PLATFORM.to_owned(),
        Shown {
            id: Some(IMAGE_ID.to_owned()),
            answer: Some(selftest()),
            ..Shown::default()
        },
    );
    world.images.insert(
        OTHER_ARCH.to_owned(),
        Shown {
            exec_failed: Some("ENOEXEC".to_owned()),
            ..Shown::default()
        },
    );
    world.images.insert(
        INDEX.to_owned(),
        Shown {
            id: Some(IMAGE_ID.to_owned()),
            answer: Some(bare_selftest()),
            ..Shown::default()
        },
    );
    let scripted = Scripted::new(world);
    let images = images_of(
        &scripted,
        vec![
            image("py", PLATFORM),
            image("other", OTHER_ARCH),
            bare_image("bare", INDEX),
        ],
    );
    // Before any check pod ran nothing is known of the image.
    let (code, why) = images.usable("py").unwrap_err();
    assert_eq!(code, ErrorCode::BackendImageMissing, "{why}");
    assert!(why.contains("no check pod has examined"), "{why}");

    images.examine(NO_IDS).await;
    // By its name, its reference, or the id that was recorded.
    for named in ["py", PLATFORM, IMAGE_ID] {
        let (entry, id) = images.usable(named).expect("usable");
        assert_eq!((entry.name.as_str(), id.as_str()), ("py", IMAGE_ID));
        assert_eq!(entry.reference, PLATFORM);
    }
    let (code, why) = images.usable("other").unwrap_err();
    assert_eq!(code, ErrorCode::BackendImageWrongPlatform, "{why}");
    assert!(why.contains("backend.image_wrong_platform"), "{why}");
    let (code, why) = images.usable("bare").unwrap_err();
    assert_eq!(code, ErrorCode::BackendImageUnusable, "{why}");
    assert!(why.contains("platform was not verified"), "{why}");
    let (code, why) = images
        .usable("registry.example.com/apps/other@sha256:44")
        .unwrap_err();
    assert_eq!(code, ErrorCode::BackendImageMissing, "{why}");
    assert!(why.contains("none of the configured images"), "{why}");
}

/// C58 (a): a node whose `image` field is not the config digest decides
/// nothing of the image, and it has no id. What the first cluster showed
/// is the usual cause, and it is named: the node holds a tag of the image.
#[tokio::test]
async fn a_status_without_an_image_id_decides_nothing() {
    let mut world = World::sound();
    world.images.insert(
        PLATFORM.to_owned(),
        Shown {
            field: Some("registry.example.com/apps/python:3".to_owned()),
            answer: Some(selftest()),
            ..Shown::default()
        },
    );
    let scripted = Scripted::new(world);
    let images = images_of(&scripted, vec![image("py", PLATFORM)]);
    let found = images.examine(NO_IDS).await;
    assert!(
        found[0].undecided && found[0].id.is_none(),
        "{:?}",
        found[0]
    );
    assert!(
        found[0]
            .reason
            .as_deref()
            .unwrap()
            .contains("names the image by a tag, `registry.example.com/apps/python:3`")
    );
    // Tried again at the next examination.
    images.examine(NO_IDS).await;
    assert_eq!(scripted.world().opened.len(), 2);
}

/// [Proof, C46] The dry runs over the client, against the stand-in for
/// the API: each breaking pod is sent with `dryRun=All` and nothing else
/// is; a `403` for each is the rules in force, and a pod the API would
/// have made names its rule. A good pod that is refused proves nothing.
#[tokio::test]
async fn the_dry_runs_go_through_the_api_and_a_403_is_a_rule_in_force() {
    use kube_api::{Api, Reply};
    use openseat_exec::kubernetes::client::{ApiClient, ApiConfig};
    let forbidden = || {
        Reply::Json(
            403,
            json!({"kind": "Status", "apiVersion": "v1", "status": "Failure", "reason": "Forbidden",
                "code": 403, "message": "pods \"p\" is forbidden: ValidatingAdmissionPolicy \
                'openseat-content' with binding 'openseat-content' denied request"})
            .to_string(),
        )
    };
    let lax = Arc::new(Mutex::new((Option::<String>::None, Option::<Value>::None)));
    let now = lax.clone();
    let api = Api::plain(move |asked, _| {
        let pod = asked.json();
        let root = pod.pointer("/spec/securityContext/runAsUser") == Some(&json!(0));
        let host_path = pod["spec"]["volumes"]
            .as_array()
            .is_some_and(|v| v.iter().any(|v| v.get("hostPath").is_some()));
        // The first pod of each probing is its control: the pod that
        // breaks no rule.
        let (lax, good) = {
            let mut now = now.lock().unwrap();
            let good = now.1.get_or_insert_with(|| pod.clone()).clone();
            (now.0.clone(), good)
        };
        match lax.as_deref() {
            Some("everything refused") => forbidden(),
            Some("root admitted") if root => Reply::Json(201, kube::admitted(&pod).to_string()),
            Some("host path dropped") if host_path => {
                let mut dropped = kube::admitted(&pod);
                for volume in dropped["spec"]["volumes"].as_array_mut().unwrap() {
                    volume.as_object_mut().unwrap().remove("hostPath");
                }
                Reply::Json(201, dropped.to_string())
            }
            _ if good == pod => Reply::Json(201, kube::admitted(&pod).to_string()),
            _ => forbidden(),
        }
    })
    .await;
    let client = Arc::new(ApiClient::new(ApiConfig {
        request_timeout: Duration::from_secs(10),
        retry: Duration::from_millis(5),
        retry_max: Duration::from_millis(20),
        ..ApiConfig::plain("127.0.0.1", api.addr.port(), "openseat-content")
    }));
    // Nothing is made on a disk for a dry run: the volume as a pod names it.
    let layout = openseat_types::paths::Layout::new(kube::DATA, "/run/openseat");
    let facts = KubeFacts::new(client, kube::settings(), layout);

    let (admission, attempts) = probe_admission(&facts, 170_000, 65_533).await;
    assert_eq!(admission, Admission::Enforced, "{attempts:?}");
    assert!(attempts.len() >= 20);
    assert!(attempts.iter().all(|a| a.outcome == ProbeOutcome::Refused));
    let asked = api.asked();
    assert_eq!(asked.len(), attempts.len() + 1);
    for one in &asked {
        assert_eq!(one.path(), "/api/v1/namespaces/openseat-content/pods");
        assert_eq!(one.query("dryRun").as_deref(), Some("All"), "never made");
        // No dry run carries a secret: the pod has no authority.
        assert!(!one.json().to_string().contains("BEGIN CERTIFICATE"));
    }

    *lax.lock().unwrap() = (Some("root admitted".to_owned()), None);
    let (admission, attempts) = probe_admission(&facts, 170_000, 65_533).await;
    assert_eq!(
        admission,
        Admission::NotEnforced(vec!["no container runs as root".to_owned()])
    );
    let open: Vec<&str> = attempts
        .iter()
        .filter(|a| a.outcome == ProbeOutcome::Allowed)
        .map(|a| a.name.as_str())
        .collect();
    assert_eq!(open, ["admission-uid-root"]);

    // A field the API dropped was not admitted: it proves nothing either
    // way.
    *lax.lock().unwrap() = (Some("host path dropped".to_owned()), None);
    let (admission, attempts) = probe_admission(&facts, 170_000, 65_533).await;
    assert_eq!(admission, Admission::Enforced);
    let dropped = attempts
        .iter()
        .find(|a| a.name == "admission-host-path")
        .unwrap();
    assert_eq!(dropped.outcome, ProbeOutcome::NotAttempted);

    // The control: a pod that breaks nothing must be admitted.
    *lax.lock().unwrap() = (Some("everything refused".to_owned()), None);
    let (admission, attempts) = probe_admission(&facts, 170_000, 65_533).await;
    assert!(matches!(admission, Admission::Unknown(_)), "{admission:?}");
    assert_eq!(attempts.len(), 1);
}

fn attempt(protect: &Protect, name: &str) -> openseat_types::helper_protocol::ProbeCheck {
    protect
        .attempts()
        .unwrap()
        .into_iter()
        .find(|a| a.name == name)
        .unwrap_or_else(|| panic!("no attempt `{name}`"))
}

/// [Proof, C49 (6), C46] A failed case of the profile is never a settled
/// record: the case is an attempt that leaves a column pending, so the
/// Hub that recorded the capabilities and starts again does not take the
/// record, probes again, and refuses content again with the profile's
/// reason. (Before, every column read `Tested`, the record was taken, and
/// content ran under a profile where the launcher cannot stop it.)
#[tokio::test]
async fn a_failed_case_of_the_profile_is_never_a_settled_record() {
    for (fail, case) in [
        (
            (|w: &mut World| w.signals_refused = true) as fn(&mut World),
            "instances-a-signal-own-child",
        ),
        (|w: &mut World| w.stop_refused = true, "instances-b-stop"),
    ] {
        let mut world = World::sound();
        fail(&mut world);
        let (scripted, first) = established(world).await;
        let refusal = first.refusal().unwrap();
        assert_eq!(refusal.code, ErrorCode::BackendRuntimeUnavailable);
        let reports = first.protections();
        assert!(!settled(&reports), "{reports:?}");
        let identity = report(&reports, Protection::DistinctIdentity);
        for column in [&identity.instances, &identity.builds, &identity.runs] {
            let Established::Pending { reason } = column else {
                panic!("{identity:?}");
            };
            assert!(reason.contains("AppArmor profile"), "{reason}");
        }
        assert_eq!(attempt(&first, case).outcome, ProbeOutcome::Unknown);

        // The Hub restarts: the record is not taken, the pods probe
        // again, and the refusal is found again.
        let again = protect_of(&scripted, "openseat-content-1", "entry");
        assert!(again.establish_needed(Some(record(&first)), NO_IDS).await);
        let before = scripted.world().opened.len();
        again.establish(NO_IDS).await;
        assert_eq!(scripted.world().opened.len(), before + 5, "probed again");
        let refusal = again.refusal().unwrap();
        assert_eq!(
            refusal.code,
            ErrorCode::BackendRuntimeUnavailable,
            "{refusal}"
        );
        assert!(refusal.message.contains("AppArmor profile"), "{refusal}");
    }
    // A workload that does not block TERM proves no stop: the case is
    // not shown, and the column waits.
    let mut world = World::sound();
    world.term_not_blocked = true;
    let (_, protect) = established(world).await;
    assert_eq!(
        attempt(&protect, "instances-b-stop").outcome,
        ProbeOutcome::Unknown
    );
    assert!(matches!(
        report(&protect.protections(), Protection::DistinctIdentity).instances,
        Established::Pending { .. }
    ));
    assert!(protect.refusal().is_some());
}

/// What the Hub records after a probe: what the kind declares, with each
/// state it declares pending replaced by the one the record before
/// decided, under the kind's version text of now (the Hub's `merged`).
fn recorded_over(protect: &Protect, before: &LastEstablished) -> LastEstablished {
    let mut now = record(protect);
    for one in &mut now.capabilities.protections {
        let was = report(&before.capabilities.protections, one.protection);
        for (state, was) in [
            (&mut one.instances, &was.instances),
            (&mut one.builds, &was.builds),
            (&mut one.runs, &was.runs),
        ] {
            if matches!(state, Established::Pending { .. })
                && !matches!(was, Established::Pending { .. })
            {
                *state = was.clone();
            }
        }
    }
    now
}

/// The Hub starts again with `last`: whether it probes with pods, and
/// what the backend then is.
async fn started_again(scripted: &Scripted, entry: &str, last: LastEstablished) -> (bool, Protect) {
    let again = protect_of(scripted, "openseat-content-1", entry);
    let needed = again.establish_needed(Some(last), NO_IDS).await;
    again.establish(NO_IDS).await;
    (needed, again)
}

/// [Proof, C49 (6), C46] A failed case of the profile is not reused
/// through the Hub's own record either. The Hub keeps, for each state a
/// probe left pending, the one decided before: a backend that passed
/// once, and whose probe finds the signal refused after an input
/// changed, is recorded with every column as it was. That record has no
/// inputs in its version text, so the Hub that starts again, or a second
/// replica, probes and refuses content again. (Before, the record
/// carried the new inputs' digest, was taken, and content started where
/// the launcher cannot stop its workload.)
#[tokio::test]
async fn a_failed_case_is_not_reused_through_the_hubs_merged_record() {
    for fail in [
        (|w: &mut World| w.signals_refused = true) as fn(&mut World),
        |w: &mut World| w.stop_refused = true,
    ] {
        let (scripted, first) = established(World::sound()).await;
        let passed = record(&first);
        assert!(settled(&passed.capabilities.protections));
        assert!(passed.kind_version.contains("; inputs "), "{passed:?}");

        // An input changes (the entry), and the profile now fails.
        fail(&mut scripted.world());
        let (needed, second) = started_again(&scripted, "another entry", passed.clone()).await;
        assert!(needed, "an input changed");
        assert!(second.refusal().is_some());
        let merged = recorded_over(&second, &passed);
        assert!(
            settled(&merged.capabilities.protections),
            "the Hub's record reads as the one before: {merged:?}"
        );

        // The Hub restarts with that record.
        let before = scripted.world().opened.len();
        let (needed, third) = started_again(&scripted, "another entry", merged).await;
        assert!(needed, "the record of a failed probe is not taken");
        assert!(scripted.world().opened.len() > before, "probed again");
        let refusal = third.refusal().expect("content is refused again");
        assert_eq!(
            refusal.code,
            ErrorCode::BackendRuntimeUnavailable,
            "{refusal}"
        );
        assert!(refusal.message.contains("AppArmor profile"), "{refusal}");
        for failed in [&second, &third] {
            assert!(
                !failed.kind_version().contains("; inputs "),
                "a probe that failed publishes no key: {}",
                failed.kind_version()
            );
        }

        // Once the profile holds, the probe's own record is taken again.
        *scripted.world() = World::sound();
        let (_, fourth) = started_again(&scripted, "another entry", record(&third)).await;
        assert!(fourth.refusal().is_none());
        let (needed, fifth) = started_again(&scripted, "another entry", record(&fourth)).await;
        assert!(!needed, "a settled record of this probe is taken");
        assert!(fifth.refusal().is_none());
    }
}

/// [Proof, C46] Nor is a probe that gave no answer: after an input
/// changed, probe pods that could not run leave every column pending,
/// the Hub records the states decided before, and the Hub that starts
/// again probes all the same. (Before, that record carried the new
/// inputs' digest and was taken: answers of other inputs stood for a
/// probe nobody made.)
#[tokio::test]
async fn an_unanswered_probe_is_not_reused_through_the_hubs_merged_record() {
    let (scripted, first) = established(World::sound()).await;
    let passed = record(&first);

    // An input changes; the agent's image is seen, then no probe pod
    // can run.
    let second = protect_of(&scripted, "openseat-content-1", "another entry");
    assert!(second.establish_needed(Some(passed.clone()), NO_IDS).await);
    scripted.world().fault = Some(ProbeFault::new(
        reason::RUNTIME_UNAVAILABLE,
        "the pod did not start in time",
    ));
    second.establish(NO_IDS).await;
    assert!(!settled(&second.protections()));
    let merged = recorded_over(&second, &passed);
    assert!(settled(&merged.capabilities.protections), "{merged:?}");
    let unanswered = second.kind_version();

    // The Hub restarts on a cluster that runs pods again, where content
    // is not confined as it was: the record is not taken, and the probe
    // finds it.
    {
        let mut world = scripted.world();
        world.fault = None;
        world.files_open = true;
    }
    let before = scripted.world().opened.len();
    let (needed, third) = started_again(&scripted, "another entry", merged).await;
    assert!(needed, "the record of an unanswered probe is not taken");
    assert!(scripted.world().opened.len() > before, "probed again");
    assert!(matches!(
        report(&third.protections(), Protection::FsIsolation).instances,
        Established::Missing { .. }
    ));
    assert!(third.refusal().is_some());
    assert!(!unanswered.contains("; inputs "), "{unanswered}");
}

/// [Proof, C20] The probe of the volume's root is a file the Hub wrote
/// there, not the directory: the directory of that name opens in every
/// pod (the runtime makes the parents of a mount), which the scripted
/// world answers as a runtime does. With the whole volume mounted the
/// marker opens, and `fs_isolation` is missing.
#[tokio::test]
async fn a_pod_that_opens_the_marker_at_the_volumes_root_has_the_volume() {
    let (scripted, protect) = established(World::sound()).await;
    // The world answers as a runtime: the directories above a pod's
    // mount open.
    let world = scripted.world().clone();
    let pod = &world.opened[0];
    let probe = |target: &str| {
        scripted.answer(&world, pod, &["open".to_owned(), target.to_owned()])["results"][0]["ok"]
            .clone()
    };
    assert_eq!(probe("/volume"), json!(true));
    assert_eq!(probe("/volume/envs"), json!(true));
    assert_eq!(probe("/volume/.openseat-check"), json!(false));
    drop(world);
    // No probe opens a directory.
    for pod in &scripted.world().opened {
        let Work::Probes(probes) = &pod.work else {
            panic!()
        };
        for target in probes
            .iter()
            .filter(|p| p[0] == "open")
            .flat_map(|p| &p[1..])
        {
            assert!(
                target.ends_with(MARKER)
                    || target.ends_with(".openseat-check")
                    || target.starts_with("/proc/1/"),
                "{target}"
            );
        }
    }
    let root = attempt(&protect, "builds-a-volume-root");
    assert_eq!(root.outcome, ProbeOutcome::Refused);
    assert!(root.detail.contains("ENOENT"), "{root:?}");

    let mut world = World::sound();
    world.volume_whole = true;
    let (_, protect) = established(world).await;
    let fs = report(&protect.protections(), Protection::FsIsolation).clone();
    for column in [&fs.instances, &fs.builds, &fs.runs] {
        let Established::Missing { reason } = column else {
            panic!("{fs:?}");
        };
        assert!(reason.contains("volume-root"), "{reason}");
    }
    assert!(protect.refusal().is_some());
}

/// The negative cases of the pods' own probes: a user namespace that can
/// be made (C57), a workload under another user id than the planned one,
/// a probe of the processes that saw none (a failed control, not a
/// refusal), and a container without a CPU quota.
#[tokio::test]
async fn each_probe_of_a_pod_on_itself_can_fail() {
    let mut world = World::sound();
    world.userns_open = true;
    let (_, protect) = established(world).await;
    let fs = report(&protect.protections(), Protection::FsIsolation).clone();
    let Established::Missing { reason } = &fs.runs else {
        panic!("{fs:?}");
    };
    assert!(reason.contains("user-namespace"), "{reason}");

    let mut world = World::sound();
    world.other_uid = true;
    let (_, protect) = established(world).await;
    let identity = report(&protect.protections(), Protection::DistinctIdentity).clone();
    let Established::Missing { reason } = &identity.builds else {
        panic!("{identity:?}");
    };
    assert!(reason.contains("was planned"), "{reason}");

    let mut world = World::sound();
    world.no_processes = true;
    let (_, protect) = established(world).await;
    assert_eq!(
        attempt(&protect, "instances-a-processes").outcome,
        ProbeOutcome::Unknown
    );
    assert!(matches!(
        report(&protect.protections(), Protection::DistinctIdentity).instances,
        Established::Pending { .. }
    ));

    let mut world = World::sound();
    world.cpu_max = "max 100000".to_owned();
    let (_, protect) = established(world).await;
    let limits = report(&protect.protections(), Protection::ResourceLimits).clone();
    let Established::Missing { reason } = &limits.instances else {
        panic!("{limits:?}");
    };
    assert!(reason.contains("no CPU quota"), "{reason}");
    // A quota that cannot be read decides nothing, and the sentence says
    // that it was not read.
    let mut world = World::sound();
    world.cpu_max = String::new();
    let (_, protect) = established(world).await;
    let limits = report(&protect.protections(), Protection::ResourceLimits).clone();
    let Established::Partial { limit } = &limits.instances else {
        panic!("{limits:?}");
    };
    assert!(limit.contains("the CPU quota was not read"), "{limit}");
}

/// [Proof, C46] The images' ids are inputs of the record: with another
/// id for a configured image, or for the agent's, the record is not
/// taken. The ids are what this process's check pods show, so the images
/// are examined before the record is compared.
#[tokio::test]
async fn the_record_is_not_reused_when_an_image_id_changes() {
    let shown = |id: &str| Shown {
        id: Some(id.to_owned()),
        answer: Some(selftest()),
        ..Shown::default()
    };
    let mut world = World::sound();
    world.images.insert(PLATFORM.to_owned(), shown(IMAGE_ID));
    let scripted = Scripted::new(world);
    let configured = || vec![image("py", PLATFORM)];
    let first = protect_with(&scripted, "openseat-content-1", "entry", configured());
    first.establish(NO_IDS).await;
    assert!(first.refusal().is_none(), "{:?}", first.refusal());
    let last = record(&first);

    // The same ids: taken, after one check pod for the image.
    let again = protect_with(&scripted, "openseat-content-1", "entry", configured());
    let before = scripted.world().opened.len();
    assert!(!again.establish_needed(Some(last.clone()), NO_IDS).await);
    assert_eq!(scripted.world().opened.len(), before + 1);

    // The reference is what it was, and the node now runs another image
    // under it (an index that resolves otherwise, C58).
    let other = IMAGE_ID.replace("b116", "c227");
    scripted
        .world()
        .images
        .insert(PLATFORM.to_owned(), shown(&other));
    let again = protect_with(&scripted, "openseat-content-1", "entry", configured());
    assert!(again.establish_needed(Some(last.clone()), NO_IDS).await);
    scripted
        .world()
        .images
        .insert(PLATFORM.to_owned(), shown(IMAGE_ID));

    // The agent's image.
    scripted.world().agent_id = Some(AGENT_ID.replace("a9e1", "b0f2"));
    let again = protect_with(&scripted, "openseat-content-1", "entry", configured());
    assert!(again.establish_needed(Some(last.clone()), NO_IDS).await);
    scripted.world().agent_id = Some(AGENT_ID.to_owned());

    // An image of which nothing is decided: its id is not known, so the
    // record is not taken; and no record made then has a key.
    scripted.world().images.remove(PLATFORM);
    let again = protect_with(&scripted, "openseat-content-1", "entry", configured());
    assert!(again.establish_needed(Some(last.clone()), NO_IDS).await);
    again.establish(NO_IDS).await;
    assert!(!again.kind_version().contains("; inputs "));

    // A cluster that names no id for the agent's image: no key either.
    let mut world = World::sound();
    world.agent_id = None;
    let (scripted, nameless) = established(world).await;
    assert!(!nameless.kind_version().contains("; inputs "));
    let again = protect_of(&scripted, "openseat-content-1", "entry");
    assert!(
        again
            .establish_needed(Some(record(&nameless)), NO_IDS)
            .await
    );
}

fn result(ok: bool, errno: &str) -> Value {
    if ok {
        json!({"target": "t", "ok": true})
    } else {
        json!({"target": "t", "ok": false, "errno_name": errno})
    }
}

/// [Proof, C47] A connection that fails is a refusal only beside a
/// positive control. A time-out or a refusal without one is not judged;
/// "no route" is never a rule's refusal, control or not; a connection
/// that is made is allowed whatever the control says.
#[test]
fn a_connection_that_fails_is_a_refusal_only_beside_a_control() {
    let shown: Control = Ok("the Hub itself".to_owned());
    let not_shown: Control = Err("nothing is known to listen there".to_owned());
    for errno in ["ETIMEDOUT", "ECONNREFUSED", "EHOSTUNREACH", "EPERM"] {
        let failed = result(false, errno);
        let (outcome, detail) = net_verdict(Some(&failed), &shown, "a connection");
        assert_eq!(outcome, ProbeOutcome::Refused, "{errno}");
        assert!(
            detail.contains(errno) && detail.contains("the Hub itself"),
            "{detail}"
        );
        let (outcome, detail) = net_verdict(Some(&failed), &not_shown, "a connection");
        assert_eq!(outcome, ProbeOutcome::Unknown, "{errno}");
        assert!(detail.contains("proves no rule"), "{detail}");
    }
    for errno in [
        "ENETUNREACH",
        "EADDRNOTAVAIL",
        "EAFNOSUPPORT",
        "ENOENT",
        "not an address",
    ] {
        let failed = result(false, errno);
        let (outcome, detail) = net_verdict(Some(&failed), &shown, "a connection");
        assert_eq!(outcome, ProbeOutcome::Unknown, "{errno}");
        assert!(detail.contains("stopped by no rule"), "{detail}");
    }
    for control in [&shown, &not_shown] {
        let made = result(true, "");
        assert_eq!(
            net_verdict(Some(&made), control, "a connection").0,
            ProbeOutcome::Allowed
        );
        assert_eq!(
            net_verdict(None, control, "a connection").0,
            ProbeOutcome::NotAttempted
        );
    }
    assert!(range_holds("10.42.0.0/16", "10.42.3.7".parse().unwrap()));
    assert!(!range_holds("10.42.0.0/16", "10.43.0.1".parse().unwrap()));
    assert!(range_holds("0.0.0.0/0", "192.0.2.1".parse().unwrap()));
    assert!(range_holds("fd00::/8", "fd12::1".parse().unwrap()));
    assert!(!range_holds("fd00::/8", "10.0.0.1".parse().unwrap()));
    assert!(!range_holds("not a range", "10.0.0.1".parse().unwrap()));
}

/// What a real cluster showed: the chart excludes the NFS server as a
/// range of one address, the probe tried "the first address after the
/// range's own", which is another machine, a pod with the network
/// connected to it, and `network_policy` was missing on a cluster that
/// enforces every rule.
#[test]
fn the_address_tried_in_an_excluded_range_lies_in_the_range() {
    for range in [
        "192.0.2.7/32",
        "192.0.2.6/31",
        "198.51.100.0/24",
        "10.0.0.0/8",
        "255.255.255.255/32",
        "2001:db8::7/128",
        "fd00::/8",
    ] {
        let tried = address_in(range).unwrap();
        assert!(range_holds(range, tried.ip()), "{range}: {tried}");
        assert_eq!(tried.port(), 443, "{range}");
    }
    assert_eq!(
        address_in("192.0.2.7/32").unwrap().to_string(),
        "192.0.2.7:443"
    );
    assert_eq!(
        address_in("198.51.100.0/24").unwrap().to_string(),
        "198.51.100.1:443"
    );
    // The metadata address, where the range holds it.
    assert_eq!(
        address_in("169.254.0.0/16").unwrap().to_string(),
        "169.254.169.254:80"
    );
}

/// [Proof, C47] The controls in an establishment: without a route, with
/// a Hub that cannot connect to its own listener, and with a name service
/// the pod with the network cannot connect to, a connection that failed
/// proves no rule and `network_policy` is pending, not present.
#[tokio::test]
async fn without_its_control_a_connection_that_failed_leaves_the_network_pending() {
    // The pods without the network have no route: nothing stopped them.
    let mut world = World::sound();
    world.no_route = true;
    let (_, protect) = established(world).await;
    let network = report(&protect.protections(), Protection::NetworkPolicy).clone();
    for column in [&network.instances, &network.builds] {
        let Established::Pending { reason } = column else {
            panic!("{network:?}");
        };
        assert!(reason.contains("ENETUNREACH"), "{reason}");
    }
    assert!(!settled(&protect.protections()));
    assert!(protect.refusal().is_some());

    // The Hub's own listener does not answer the Hub at its address.
    let mut world = World::sound();
    world.hub_unreachable = true;
    world.policies = policies(&[EMPTY_RANGE]);
    let (_, protect) = established(world).await;
    let listener = attempt(&protect, "instances-b-hub-listener");
    assert_eq!(listener.outcome, ProbeOutcome::Unknown, "{listener:?}");
    assert!(
        listener.detail.contains("ETIMEDOUT")
            && listener
                .detail
                .contains("could not connect to its own listener"),
        "{listener:?}"
    );
    let network = report(&protect.protections(), Protection::NetworkPolicy).clone();
    assert!(matches!(network.instances, Established::Pending { .. }));
    assert!(matches!(network.runs, Established::Pending { .. }));
    // The agent answers the Hub all the same, and that attempt stands.
    assert_eq!(
        attempt(&protect, "instances-b-other-agent").outcome,
        ProbeOutcome::Refused
    );

    // The Hub cannot connect to the first pod's agent at its address:
    // a pod that could not either was not shown to be refused, by a rule
    // or for the certificate's sake.
    let mut world = World::sound();
    world.agent_unreachable = true;
    let (_, protect) = established(world).await;
    let agent = attempt(&protect, "instances-b-other-agent");
    assert_eq!(agent.outcome, ProbeOutcome::Unknown, "{agent:?}");
    assert!(
        agent
            .detail
            .contains("could not connect to that agent's address"),
        "{agent:?}"
    );
    assert_eq!(
        attempt(&protect, "instances-b-hub-listener").outcome,
        ProbeOutcome::Refused
    );
    assert_ne!(
        attempt(&protect, "builds-a-agent-without-certificate").outcome,
        ProbeOutcome::Refused
    );
    assert!(!settled(&protect.protections()));

    // No pod is known to have a network at all.
    let mut world = World::sound();
    world.name_service_down = true;
    let (_, protect) = established(world).await;
    let reports = protect.protections();
    let network = report(&reports, Protection::NetworkPolicy);
    for column in [&network.instances, &network.builds, &network.runs] {
        assert!(matches!(column, Established::Pending { .. }), "{network:?}");
    }
    // A pod that could not connect to an agent was not refused for the
    // certificate's sake either.
    assert!(matches!(
        report(&reports, Protection::PeerIsolation).builds,
        Established::Pending { .. }
    ));
}

/// [Proof, C47] The excluded ranges. A range with a listener that
/// answers the Hub is tried at that listener, and a pod that connects to
/// it shows the rule missing; a range where the Hub connects to nothing
/// decides nothing unless a pod connects there; and the ranges beyond
/// the most a pod tries are named, not passed over.
/// What the first cluster showed: the API server's own address was a
/// public one, in no excluded range, and the plug-in judged a pod's
/// connection after the service's address was translated. A pod with the
/// network reached the API: `network_policy` is missing, rightly, and the
/// reason names what closes it.
#[tokio::test]
async fn an_api_server_outside_the_excluded_ranges_is_missing_and_names_the_fix() {
    let mut world = World::sound();
    world.api_open = true;
    let (_, protect) = established(world).await;
    let network = report(&protect.protections(), Protection::NetworkPolicy).clone();
    let Established::Missing { reason } = &network.instances else {
        panic!("{network:?}");
    };
    assert!(reason.contains("api-server"), "{reason}");
    assert!(reason.contains("network.extraExcludedRanges"), "{reason}");
    assert!(reason.contains("endpointslices"), "{reason}");
    // A pod without the network was still refused, and is told nothing.
    let closed = attempt(&protect, "instances-a-api-server");
    assert_eq!(closed.outcome, ProbeOutcome::Refused, "{closed:?}");
    assert!(!closed.detail.contains("extraExcludedRanges"), "{closed:?}");
}

#[tokio::test]
async fn each_excluded_range_is_tried_and_what_was_not_shown_is_said() {
    // Something listens in the range and answers the Hub: the attempt
    // has its control and is a refusal.
    let mut world = World::sound();
    world.range_listens = true;
    let (_, protect) = established(world).await;
    let tried = attempt(&protect, "instances-b-excluded-range-2");
    assert_eq!(tried.outcome, ProbeOutcome::Refused, "{tried:?}");
    assert!(tried.detail.contains(EMPTY_RANGE), "{tried:?}");
    assert!(protect.note().is_none(), "{:?}", protect.note());

    // The rules let the pod in: missing.
    let mut world = World::sound();
    world.range_listens = true;
    world.range_open = true;
    let (_, protect) = established(world).await;
    let network = report(&protect.protections(), Protection::NetworkPolicy).clone();
    let Established::Missing { reason } = &network.instances else {
        panic!("{network:?}");
    };
    assert!(reason.contains("excluded-range-2"), "{reason}");

    // The link-local range is tried at the metadata address.
    let mut world = World::sound();
    world.policies = policies(&[CLUSTER_RANGE, "169.254.0.0/16"]);
    let (scripted, _) = established(world).await;
    let opened = scripted.world().opened.clone();
    let with_network = opened.iter().find(|p| p.name == "instances-b").unwrap();
    let Work::Probes(probes) = &with_network.work else {
        panic!()
    };
    assert!(
        probes
            .iter()
            .any(|p| p[0] == "net" && p.contains(&"169.254.169.254:80".to_owned())),
        "{probes:?}"
    );

    // More ranges than a pod tries.
    let many: Vec<String> = (0..MAX_RANGES + 3)
        .map(|n| format!("203.0.113.{}/28", n * 16))
        .collect();
    let mut except: Vec<&str> = many.iter().map(String::as_str).collect();
    except.push(CLUSTER_RANGE);
    let mut world = World::sound();
    world.policies = policies(&except);
    let (_, protect) = established(world).await;
    let beyond = attempt(&protect, "instances-b-excluded-ranges-not-tried");
    assert_eq!(beyond.outcome, ProbeOutcome::NotAttempted);
    assert!(beyond.detail.contains("203.0.113.96/28"), "{beyond:?}");
    let note = protect.note().unwrap();
    assert!(
        note.contains("4 of the 12 excluded ranges were not tried")
            && note.contains("203.0.113.96/28"),
        "{note}"
    );
}

/// [Proof, §3 P2, C62] `peer_isolation` rests on the certificate. An
/// agent that answers a peer without one makes it missing, also where
/// the network stops nothing else; a pod that cannot connect to the
/// agent at all was refused before the certificate.
#[tokio::test]
async fn peer_isolation_is_the_certificates() {
    let alert = json!({"target": "t", "ok": true, "received": 7, "first": "15030300020232"});
    let silent = json!({"target": "t", "ok": true, "received": 0, "first": "", "closed": true});
    let answered = json!({"target": "t", "ok": true, "received": 19, "first": "7b2274"});
    let control: Control = Ok("the Hub".to_owned());
    assert_eq!(
        speak_verdict(Some(&alert), &control).0,
        ProbeOutcome::Refused
    );
    assert_eq!(
        speak_verdict(Some(&silent), &control).0,
        ProbeOutcome::Refused
    );
    assert_eq!(
        speak_verdict(Some(&answered), &control).0,
        ProbeOutcome::Allowed
    );
    assert_eq!(
        speak_verdict(Some(&result(false, "ETIMEDOUT")), &control).0,
        ProbeOutcome::Refused
    );
    assert_eq!(
        speak_verdict(
            Some(&result(false, "ETIMEDOUT")),
            &Err("no network".to_owned())
        )
        .0,
        ProbeOutcome::Unknown
    );
    assert_eq!(speak_verdict(None, &control).0, ProbeOutcome::NotAttempted);
    // A launcher that says "connected" and not what was answered.
    assert_eq!(
        speak_verdict(Some(&result(true, "")), &control).0,
        ProbeOutcome::NotAttempted
    );

    let mut world = World::sound();
    world.network = false;
    world.agent_answers_anyone = true;
    let (_, protect) = established(world).await;
    let peer = report(&protect.protections(), Protection::PeerIsolation).clone();
    for column in [&peer.instances, &peer.builds, &peer.runs] {
        let Established::Missing { reason } = column else {
            panic!("{peer:?}");
        };
        assert!(reason.contains("without-certificate"), "{reason}");
    }
    // With the rules enforced the pods never reach the agent: refused,
    // by the network, and said so.
    let (_, protect) = established(World::sound()).await;
    let spoken = attempt(&protect, "runs-a-agent-without-certificate");
    assert_eq!(spoken.outcome, ProbeOutcome::Refused);
    assert!(spoken.detail.contains("ETIMEDOUT"), "{spoken:?}");
}

/// [Proof, C46] The dry run of the rule on runtime classes cannot tell
/// the rule from the API server's own refusal of a class that does not
/// exist: that answer is not an attempt, and the rules are in force by
/// the other cases. A refusal by the chart's policy is one.
#[tokio::test]
async fn a_runtime_class_that_does_not_exist_is_not_an_attempt_on_the_rule() {
    assert!(class_not_found(
        "pods \"p\" is forbidden: pod rejected: RuntimeClass \"openseat-probe-none\" not found"
    ));
    assert!(!class_not_found(
        "pods \"p\" is forbidden: ValidatingAdmissionPolicy 'openseat-content' denied request: \
         no runtime class but the operator's"
    ));
    struct Api(Scripted);
    impl Facts for Api {
        fn version(&self) -> BoxFuture<'_, Result<String, String>> {
            self.0.version()
        }
        fn good_pod(&self, uid: u32) -> Result<Value, String> {
            self.0.good_pod(uid)
        }
        fn dry_run<'a>(&'a self, pod: &'a Value) -> BoxFuture<'a, DryRun> {
            Box::pin(async move {
                if pod.pointer("/spec/runtimeClassName").is_some() {
                    return DryRun::Refused(
                        "pods \"p\" is forbidden: pod rejected: RuntimeClass \
                         \"openseat-probe-none\" not found"
                            .to_owned(),
                    );
                }
                self.0.dry_run(pod).await
            })
        }
        fn network_policies(&self) -> BoxFuture<'_, Result<Vec<Value>, String>> {
            self.0.network_policies()
        }
        fn name_service(&self) -> Option<SocketAddr> {
            self.0.name_service()
        }
        fn api_server(&self) -> Option<SocketAddr> {
            self.0.api_server()
        }
        fn reaches(&self, target: SocketAddr) -> BoxFuture<'_, bool> {
            self.0.reaches(target)
        }
    }
    let scripted = Scripted::new(World::sound());
    let (admission, attempts) = probe_admission(&Api(scripted.clone()), 170_000, 65_533).await;
    assert_eq!(admission, Admission::Enforced);
    let class = attempts
        .iter()
        .find(|a| a.name == "admission-runtime-class")
        .unwrap();
    assert_eq!(class.outcome, ProbeOutcome::NotAttempted, "{class:?}");
    assert!(class.detail.contains("is not probed"), "{class:?}");
    // The chart's own refusal of it is an attempt like the others.
    let (_, attempts) = probe_admission(&scripted, 170_000, 65_533).await;
    let class = attempts
        .iter()
        .find(|a| a.name == "admission-runtime-class")
        .unwrap();
    assert_eq!(class.outcome, ProbeOutcome::Refused);
}

/// [Proof, C18] No check pod is given a user id that is held elsewhere:
/// the ids of the open rows of builds (of an earlier process or another
/// replica), those the pods the cluster still has run as, and those that
/// are claimed, by a build or by another check. A pod that is not shown
/// gone keeps its claim, whatever a later list shows: only the
/// housekeeping of the claims gives it back
/// (`kubernetes_probe_pods::a_build_and_a_check_never_share_a_user_id`).
#[tokio::test]
async fn no_check_pod_runs_as_an_id_that_is_held_elsewhere() {
    let mut world = World::sound();
    world.images.insert(
        PLATFORM.to_owned(),
        Shown {
            id: Some(IMAGE_ID.to_owned()),
            answer: Some(selftest()),
            ..Shown::default()
        },
    );
    // A check pod of a Hub that ended runs as the third id.
    world.check_uids = [170_002].into();
    let scripted = Scripted::new(world);
    let images = images_of(&scripted, vec![image("py", PLATFORM)]);
    // Two builds of another replica hold the first two ids.
    let rows: BTreeSet<u32> = [170_000, 170_001].into();
    images.examine(&rows).await;
    assert_eq!(
        scripted.world().opened[0].uid,
        170_003,
        "neither the rows' ids nor the lingering check pod's"
    );

    // A build of this backend has claimed the fourth id, in the store
    // the probes take from.
    let claims = scripted.claims_at("one-backend");
    let build = "ab".repeat(32);
    let of_build = claims
        .take_exactly(170_003, &build)
        .await
        .unwrap()
        .unwrap()
        .uid();
    let protect = protect_claiming(
        &scripted,
        claims.clone(),
        "openseat-content-1",
        "entry",
        Vec::new(),
    );
    protect.establish(&rows).await;
    let uids: BTreeSet<u32> = scripted.world().opened[1..].iter().map(|p| p.uid).collect();
    assert_eq!(
        uids.into_iter().collect::<Vec<_>>(),
        [170_004, 170_005, 170_006, 170_007],
        "nor the id a build has claimed"
    );
    // The pods were shown gone: the probes' claims are given back, and
    // the build's is not theirs to give.
    let left = claims.claims().await.unwrap();
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!((left[0].uid, left[0].holder.as_str()), (of_build, &*build));

    // Pods that are not shown gone: their ids stay claimed, under a
    // check's holder name of this process.
    scripted.world().linger = true;
    scripted.world().check_uids = [170_000, 170_001, 170_002].into();
    protect.establish(NO_IDS).await;
    let held: Vec<_> = claims
        .claims()
        .await
        .unwrap()
        .into_iter()
        .filter(|c| c.holder != build)
        .collect();
    assert_eq!(held.len(), 4, "{held:?}");
    assert!(
        held.iter()
            .all(|c| claims.is_own_check(&c.holder) && c.holder.ends_with(":probes")),
        "{held:?}"
    );
    assert!(held.iter().all(|c| !claims.is_being_taken(c.uid)));
    // The claims hold the ids also when a list no longer shows the
    // pods: another Hub process on the same store is given others, and
    // its establishing gives none of them back.
    scripted.world().linger = false;
    scripted.world().check_uids.clear();
    let before = scripted.world().opened.len();
    let other = protect_claiming(
        &scripted,
        scripted.claims_at("one-backend"),
        "openseat-content-1",
        "entry",
        Vec::new(),
    );
    other.establish(NO_IDS).await;
    other.housekeep().await;
    let taken: BTreeSet<u32> = scripted.world().opened[before..]
        .iter()
        .map(|p| p.uid)
        .collect();
    assert_eq!(taken.len(), 4);
    assert!(
        held.iter().all(|c| !taken.contains(&c.uid)) && !taken.contains(&of_build),
        "{taken:?} {held:?}"
    );
    let now: BTreeSet<u32> = claims
        .claims()
        .await
        .unwrap()
        .iter()
        .map(|c| c.uid)
        .collect();
    let mut want: BTreeSet<u32> = held.iter().map(|c| c.uid).collect();
    want.insert(of_build);
    assert_eq!(
        now, want,
        "the other process gave back its own and no other"
    );
}

/// [Proof, C58 (c)] An image of which no program was executed is not
/// usable: the launcher that answers the self-test is the node's own,
/// and says nothing of what the image was built for. With an interpreter
/// configured, an image of another architecture shows.
#[tokio::test]
async fn an_image_of_which_no_program_ran_is_not_usable() {
    assert!(!program_ran(Some(&bare_selftest())) && !program_ran(None));
    let mut world = World::sound();
    world.images.insert(
        OTHER_ARCH.to_owned(),
        Shown {
            id: Some(IMAGE_ID.to_owned()),
            answer: Some(bare_selftest()),
            ..Shown::default()
        },
    );
    let scripted = Scripted::new(world);
    let images = images_of(&scripted, vec![bare_image("bare", OTHER_ARCH)]);
    let found = images.examine(NO_IDS).await;
    assert_eq!(found[0].state, ImageState::Unusable, "{:?}", found[0]);
    assert!(found[0].examined && !found[0].undecided);
    let why = found[0].reason.as_deref().unwrap();
    assert!(
        why.contains("platform was not verified") && why.contains("amd64"),
        "{why}"
    );
    assert!(images.ids().is_empty(), "no pod may run it");
}

/// An interpreter that did not answer in time on a busy node is no fact of
/// the image: nothing is decided, and the next look runs another check pod.
#[tokio::test]
async fn an_interpreter_that_was_slow_once_is_looked_at_again() {
    let slow = json!({"os_release": {"ID": "debian", "VERSION_ID": "13"}, "tools": [],
        "interpreters": [{"path": "/usr/bin/python3", "ran": false,
            "error": "did not answer within 10 s", "undecided": true, "output": ""}]});
    let shown = |answer| Shown {
        id: Some(IMAGE_ID.to_owned()),
        answer: Some(answer),
        ..Shown::default()
    };
    let mut world = World::sound();
    world.images.insert(INDEX.to_owned(), shown(slow));
    let scripted = Scripted::new(world);
    let images = images_of(&scripted, vec![image("python", INDEX)]);
    let found = images.examine(NO_IDS).await.remove(0);
    assert!(found.undecided && !found.examined, "{found:?}");
    assert!(found.reason.unwrap().contains("10 s"));
    let fine = shown(selftest());
    scripted.world().images.insert(INDEX.to_owned(), fine);
    let found = images.examine(NO_IDS).await.remove(0);
    assert_eq!(found.state, ImageState::Usable, "{found:?}");
}

// ---- What `check` says of a backend beside its protections (6.1-F) ----

/// The examiner of a backend over the scripted cluster, established, and
/// what `check` reports of it.
async fn checked(world: World, profile: &str) -> (Scripted, Examiner, KindReport) {
    let scripted = Scripted::new(world);
    let mut settings = kube::settings();
    settings.apparmor_profile = profile.to_owned();
    let examiner = Examiner::new(
        Arc::new(scripted.clone()),
        Arc::new(scripted.clone()),
        &settings,
        SPACE_UIDS,
        scripted.claims(),
        Vec::new(),
    );
    examiner.protect.establish(NO_IDS).await;
    let entry = check::Entry {
        settings: Some(&settings),
        space_uids: SPACE_UIDS,
        build_uids: BUILD_UIDS,
    };
    let report = check::report(&examiner, &entry).await;
    (scripted, examiner, report)
}

fn lines(report: &KindReport, level: ReportLevel) -> Vec<String> {
    report
        .sections
        .iter()
        .flat_map(|s| s.lines.iter())
        .filter(|l| l.level == level)
        .map(|l| l.text.clone())
        .collect()
}

fn section<'a>(report: &'a KindReport, title: &str) -> &'a openseat_exec::backend::ReportSection {
    report
        .sections
        .iter()
        .find(|s| s.title.starts_with(title))
        .unwrap_or_else(|| panic!("no section `{title}`"))
}

const STARTS: &str = "whether content starts";

/// The problems of a report beside what it says of a start of content.
fn own_problems(report: &KindReport) -> Vec<String> {
    report
        .sections
        .iter()
        .filter(|s| s.title != STARTS)
        .flat_map(|s| s.lines.iter())
        .filter(|l| l.level == ReportLevel::Problem)
        .map(|l| l.text.clone())
        .collect()
}

/// The problems of the section on whether content starts.
fn start_problems(report: &KindReport) -> Vec<String> {
    section(report, STARTS)
        .lines
        .iter()
        .filter(|l| l.level == ReportLevel::Problem)
        .map(|l| l.text.clone())
        .collect()
}

/// The one problem of a report beside what it says of a start of
/// content, which must name each of `words`.
#[track_caller]
fn one_problem(report: &KindReport, words: &[&str]) {
    let problems = own_problems(report);
    assert_eq!(problems.len(), 1, "{problems:#?}");
    for word in words {
        assert!(
            problems[0].contains(word),
            "no `{word}` in: {}",
            problems[0]
        );
    }
}

/// [Proof, 6.1-F] On a cluster as the chart installs it `check` finds no
/// problem of its own; it says what it saw (the version, the rights, the
/// rules in force, the label, the nodes, the mounts, the ranges) and,
/// each time, what it did not probe: the rule on ephemeral containers
/// (C61), `supplementalGroupsPolicy`, the two NFS preconditions (C54),
/// the nodes' labels, traffic from the host network (C62), and the
/// control run with the rules removed (C47); and that the kind is a
/// preview, with the cells owed (C64).
#[tokio::test]
async fn check_says_what_it_saw_and_what_it_did_not_probe() {
    let (_, examiner, report) = checked(World::sound(), "openseat-content-1").await;
    assert_eq!(
        lines(&report, ReportLevel::Problem),
        Vec::<String>::new(),
        "a sound cluster has no problem of the kind's own"
    );
    let cluster = section(&report, "the cluster");
    assert!(cluster.lines[0].text.contains("Kubernetes v1.37.0"));
    assert!(cluster.lines[0].text.contains("`openseat-content`"));
    let preview = &cluster.lines[1];
    assert_eq!(preview.level, ReportLevel::Warning);
    assert!(preview.text.starts_with("PREVIEW"), "{preview:?}");
    for cell in check::CELLS_OWED {
        assert!(preview.text.contains(cell), "the cell `{cell}` is owed");
    }

    let shown = lines(&report, ReportLevel::Shown).join("\n");
    assert!(shown.contains("allowed, as they must be (2): list pods in the content namespace"));
    assert!(shown.contains("refused, as they must be (2; "), "{shown}");
    assert!(
        shown.contains("): get secrets in the content namespace"),
        "{shown}"
    );
    assert!(shown.contains("a start of content is not refused by this kind"));
    // Every rule of the admission probes is named as in force.
    let cases = examiner.protect.admission_attempts();
    assert!(cases.len() >= 20);
    for case in &cases {
        let name = case.name.strip_prefix("admission-").unwrap();
        assert!(shown.contains(name), "the rule `{name}` is not named");
    }
    assert!(shown.contains("would be made as it was sent"));
    assert!(shown.contains("not labelled for injection"));
    assert!(shown.contains("`restricted` is enforced"));
    assert!(shown.contains("report the label `openseat-content-1` (enforce)"));
    assert!(shown.contains("ran on 1 node: node-a"));
    assert!(shown.contains("apparmor.openseat.io/openseat-content-1=loaded"));
    assert!(
        shown.contains("5 of 5 probe pods could not open it"),
        "{shown}"
    );
    assert!(shown.contains("`space_uids` 100000-165535 (65536 ids"));
    assert!(shown.contains("`build_uids` 170000-170999 (1000 ids"));
    assert!(shown.contains("1 network policy in the content namespace"));
    assert!(shown.contains(CLUSTER_RANGE) && shown.contains(EMPTY_RANGE));

    // The mounts are given to the Hub to judge: one of each pod, and
    // only the volume's.
    assert_eq!(report.mounts.len(), 5);
    assert!(report.mounts.iter().all(|m| m.fs_type == "nfs4"));
    assert!(report.mounts[0].seen_by.contains("node-a"));
    assert!(report.mounts[0].super_options.contains("vers=4.2"));

    let not_probed = lines(&report, ReportLevel::NotProbed).join("\n");
    for said in [
        "ephemeral container",
        "supplementalGroupsPolicy",
        "NFS precondition, not verified: a firewall",
        "NFS precondition, not verified: the chart's cluster-wide admission rule",
        "cannot read nodes",
        "pods on the host network to a content pod, on any port",
        "Nothing here says that they do",
        "the control run with the rules removed",
        "accounts",
        "No id of `space_uids` is taken for a probe",
        "observed, not proven",
        "the ingress keeping a browser",
    ] {
        assert!(not_probed.contains(said), "not said: {said}\n{not_probed}");
    }
    // With every case asked, nothing is set aside.
    assert!(report.set_aside.is_empty());
}

/// [Proof, 6.1-F; §1, U-3] A rule that is not in force is named, with
/// the sentence of the design.
#[tokio::test]
async fn check_names_a_rule_that_was_removed() {
    let mut world = World::sound();
    world.rules = false;
    let (_, _, report) = checked(world, "openseat-content-1").await;
    let admission = section(&report, "the admission rules");
    let problems: Vec<&str> = admission
        .lines
        .iter()
        .filter(|l| l.level == ReportLevel::Problem)
        .map(|l| l.text.as_str())
        .collect();
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].contains(
        "the content namespace is not constrained: whoever can create pods there can read \
         every space's files"
    ));
    assert!(problems[0].contains("no container runs as root"));
    // No rule is said to be in force, and each open one is listed.
    assert!(
        !admission
            .lines
            .iter()
            .any(|l| l.text.contains("so its rule is in force")),
        "{admission:#?}"
    );
    assert!(
        admission
            .lines
            .iter()
            .any(|l| l.text.contains("not in force (uid-root)"))
    );
}

/// [Proof, 6.1-F; C45] A namespace labelled for injection is named with
/// its label; one the Hub may not read is said to be not looked at, and
/// is no problem; a pod that admission changes is a problem by itself.
#[tokio::test]
async fn check_names_a_namespace_labelled_for_injection() {
    let mut world = World::sound();
    let mut labels = chart_labels();
    labels["istio-injection"] = json!("enabled");
    world.namespace = Some(namespace_of(labels));
    let (_, _, report) = checked(world, "openseat-content-1").await;
    one_problem(
        &report,
        &["labelled for injection", "`istio-injection: enabled`"],
    );

    let mut world = World::sound();
    world.namespace = None;
    let (_, _, report) = checked(world, "openseat-content-1").await;
    assert!(lines(&report, ReportLevel::Problem).is_empty());
    let unread = lines(&report, ReportLevel::NotProbed).join("\n");
    assert!(unread.contains("has no right to read its namespace"));
    // With the command that gives the right, for the namespace's name.
    assert!(
        unread.contains(
            "kubectl -n openseat-content create role openseat-read-namespace --verb=get \
             --resource=namespaces --resource-name=openseat-content"
        ),
        "{unread}"
    );

    let mut world = World::sound();
    world.sidecar = true;
    let (_, _, report) = checked(world, "openseat-content-1").await;
    one_problem(
        &report,
        &[
            "admission changes the pods",
            "spec.containers",
            "backend.pod_mutated",
        ],
    );

    // Every mesh's switch that the chart turns off, turned on.
    for (part, key, value) in [
        ("labels", "istio.io/rev", "stable"),
        ("labels", "istio.io/dataplane-mode", "ambient"),
        ("annotations", "linkerd.io/inject", "enabled"),
        ("labels", "kuma.io/sidecar-injection", "enabled"),
    ] {
        let object = json!({"metadata": {part: {key: value}}});
        let found = check::injection_labels(&object);
        assert_eq!(found.len(), 1, "{key}: {found:?}");
        assert!(found[0].contains(key));
    }
    // And as the chart sets them: none.
    let off = json!({"metadata": {"labels": chart_labels(),
        "annotations": {"linkerd.io/inject": "disabled"}}});
    assert!(check::injection_labels(&off).is_empty());
}

/// [Proof, 6.1-F; C42] A right the Hub's account must not have and has,
/// and one it needs and lacks, are each a problem that names it.
#[tokio::test]
async fn check_names_a_right_the_account_must_not_have_and_one_it_lacks() {
    let mut world = World::sound();
    world.secrets_readable = true;
    let (_, _, report) = checked(world, "openseat-content-1").await;
    one_problem(
        &report,
        &[
            "a right the chart does not give",
            "get secrets in the content namespace",
        ],
    );

    let mut world = World::sound();
    world.pods_refused = true;
    let (_, _, report) = checked(world, "openseat-content-1").await;
    one_problem(
        &report,
        &[
            "refused a right it needs",
            "list pods in the content namespace",
        ],
    );
}

/// [Proof, 6.1-F; C54] A probe pod whose sub-path the node could not
/// prepare names root squashing as the cause.
#[tokio::test]
async fn check_names_root_squashing() {
    let mut world = World::sound();
    world.fault = Some(ProbeFault::new(
        reason::VOLUME_MISMATCH,
        "MountVolume.SetUp succeeded; failed to prepare subPath for volumeMount \"data\" of \
         container \"app\"",
    ));
    let (_, _, report) = checked(world, "openseat-content-1").await;
    one_problem(
        &report,
        &[
            "root squashing",
            "no_root_squash",
            "failed to prepare subPath",
        ],
    );
    // No pod answered: no mount is reported, and that is said.
    assert!(report.mounts.is_empty());
    assert!(
        lines(&report, ReportLevel::NotProbed)
            .iter()
            .any(|l| l.contains("no probe pod answered, so none reported its mounts"))
    );
    // A pod that did not start for another reason names no squashing.
    let mut world = World::sound();
    world.fault = Some(ProbeFault::new(
        reason::NO_CAPACITY,
        "0/1 nodes are available",
    ));
    let (_, _, report) = checked(world, "openseat-content-1").await;
    assert!(
        !lines(&report, ReportLevel::Problem)
            .iter()
            .any(|l| l.contains("squash")),
    );
}

/// [Proof, 6.1-F; C49 (6)] The profile is named as the cause: when a
/// case fails under the runtime's default; when a node refuses the pod
/// for a profile that is not loaded, with the node; and when no node
/// carries the label.
#[tokio::test]
async fn check_names_the_apparmor_profile_as_the_cause() {
    let mut world = World::sound();
    world.signals_refused = true;
    world.label = "cri-containerd.apparmor.d".to_owned();
    let (_, _, report) = checked(world, "runtime-default").await;
    one_problem(
        &report,
        &[
            "the AppArmor profile `runtime-default` does not let content run as it must",
            "backend.runtime_unavailable",
            "load the chart's profile on every node",
        ],
    );

    let mut world = World::sound();
    world.fault = Some(ProbeFault::new(
        reason::RUNTIME_UNAVAILABLE,
        "node node-b cannot run the pod under the AppArmor profile openseat-content-1: \
         Cannot enforce AppArmor: profile \"openseat-content-1\" is not loaded",
    ));
    let (_, _, report) = checked(world, "openseat-content-1").await;
    one_problem(
        &report,
        &[
            "node node-b",
            "`openseat-content-1`",
            "is not loaded",
            "remove the node's label",
        ],
    );

    let mut world = World::sound();
    world.fault = Some(ProbeFault::new(
        reason::NO_CAPACITY,
        "0/1 nodes are available: 1 node(s) didn't match Pod's node affinity/selector",
    ));
    let (_, _, report) = checked(world, "openseat-content-1").await;
    one_problem(
        &report,
        &[
            "no node took a probe pod",
            "apparmor.openseat.io/openseat-content-1=loaded",
        ],
    );

    // A label that is not the configured profile's.
    let mut world = World::sound();
    world.label = "unconfined".to_owned();
    let (_, _, report) = checked(world, "openseat-content-1").await;
    assert!(
        lines(&report, ReportLevel::Problem)
            .iter()
            .any(|l| l.contains("report the AppArmor label `unconfined`")),
        "{:#?}",
        lines(&report, ReportLevel::Problem)
    );
}

/// [Proof, 6.1-F; C47, C70 (1)] With the rules removed by an
/// administrator the report says that this is the control run, and how
/// many connections opened; with the rules in force it says how many
/// were refused, and names the control each refusal stands beside.
#[tokio::test]
async fn check_says_when_it_is_the_control_run_of_the_network_probe() {
    let (_, _, report) = checked(World::sound(), "openseat-content-1").await;
    let network = section(&report, "the network rules");
    let counted = network
        .lines
        .iter()
        .find(|l| l.text.starts_with("the probe pods tried"))
        .unwrap();
    assert!(counted.text.contains(" 0 opened"), "{counted:?}");
    assert!(!counted.text.contains(": 0 refused"), "{counted:?}");
    assert!(
        network
            .lines
            .iter()
            .any(|l| l.text.contains("counts as refused only beside a control"))
    );
    assert!(
        !network
            .lines
            .iter()
            .any(|l| l.text.contains("this run is the control run"))
    );

    let mut world = World::sound();
    world.policies = Vec::new();
    world.network = false;
    let (_, _, report) = checked(world, "openseat-content-1").await;
    let network = section(&report, "the network rules");
    let control = network
        .lines
        .iter()
        .find(|l| l.text.contains("this run is the control run"))
        .expect("the control run is said");
    assert_eq!(control.level, ReportLevel::Warning);
    assert!(control.text.contains("no network policy at all"));
    assert!(!control.text.contains(" 0 opened"), "{control:?}");
    assert!(control.text.contains("0 did not open"), "{control:?}");
}

/// [Proof, 6.1-F; C70 (8)] A case the cluster cannot be asked is said
/// among what was not probed and set aside: it is no attempt that was
/// not made. The control is never set aside.
#[tokio::test]
async fn a_case_the_cluster_cannot_be_asked_is_set_aside() {
    let mut world = World::sound();
    world.class_missing = true;
    let (_, examiner, report) = checked(world, "openseat-content-1").await;
    assert_eq!(report.set_aside, ["admission-runtime-class"]);
    assert!(lines(&report, ReportLevel::Problem).is_empty());
    assert!(
        lines(&report, ReportLevel::NotProbed)
            .iter()
            .any(|l| l.starts_with("runtime-class: ")),
    );
    // The protections are established all the same.
    assert!(examiner.protect.refusal().is_none());

    let mut world = World::sound();
    world.api = false;
    let (_, examiner, report) = checked(world, "openseat-content-1").await;
    assert!(report.set_aside.is_empty());
    let attempts = examiner.protect.admission_attempts();
    assert_eq!(attempts.len(), 1);
    assert!(!not_askable(&attempts[0]));
    assert!(
        lines(&report, ReportLevel::Problem)
            .iter()
            .any(|l| l.contains("the admission rules could not be probed")),
    );
}

/// [Proof, 6.1-F; C46] `check` takes no record for this kind. A report
/// made over protections that were taken from a record, with no probe
/// pod, says so as a problem: it never reads as a check that probed and
/// found nothing.
#[tokio::test]
async fn a_report_over_a_record_that_was_taken_is_a_problem() {
    let scripted = Scripted::new(World::sound());
    let settings = kube::settings();
    let examiner_of = |claims| {
        Examiner::new(
            Arc::new(scripted.clone()),
            Arc::new(scripted.clone()),
            &settings,
            SPACE_UIDS,
            claims,
            Vec::new(),
        )
    };
    let first = examiner_of(scripted.claims());
    first.protect.establish(NO_IDS).await;
    let last = record(&first.protect);

    let again = examiner_of(scripted.claims());
    assert!(!again.protect.establish_needed(Some(last), NO_IDS).await);
    again.protect.establish(NO_IDS).await;
    let entry = check::Entry {
        settings: Some(&settings),
        space_uids: SPACE_UIDS,
        build_uids: BUILD_UIDS,
    };
    let report = check::report(&again, &entry).await;
    let problems = start_problems(&report);
    assert_eq!(problems.len(), 1, "{problems:#?}");
    assert!(
        problems[0].contains("taken from a record and not probed now"),
        "{problems:#?}"
    );
    assert!(
        !lines(&report, ReportLevel::NotProbed)
            .iter()
            .any(|l| l.contains("--again")),
        "nothing sends the operator to `--again`"
    );
    // Without a record the same examiner probes, and has no problem.
    let probing = examiner_of(scripted.claims());
    assert!(probing.protect.establish_needed(None, NO_IDS).await);
    probing.protect.establish(NO_IDS).await;
    let report = check::report(&probing, &entry).await;
    assert!(lines(&report, ReportLevel::Problem).is_empty());
}

/// The pods of an establishment that made the memory probe.
fn memory_pods(scripted: &Scripted) -> Vec<ProbePod> {
    scripted
        .world()
        .opened
        .iter()
        .filter(|p| matches!(&p.work, Work::Probes(l) if l.iter().any(|w| w[0] == "memory")))
        .cloned()
        .collect()
}

fn memory_attempt(protect: &Protect) -> String {
    let attempts = protect.attempts().unwrap();
    let memory: Vec<_> = attempts
        .iter()
        .filter(|a| a.name == "instances-a-memory")
        .collect();
    assert_eq!(memory.len(), 1, "{memory:?}");
    memory[0].detail.clone()
}

/// [6.1-H; C70, C71] The flake of the memory probe on a one-node k3s
/// (containerd, cgroup v2): with `memory.oom.group` the kernel ends the
/// container's every process, the launcher too, and containerd reports
/// 137 with `Error`, not `OOMKilled`. That end is still not counted as
/// the limit, and the probe is made again at once in a fresh pod, up to
/// three in one establishment, each once the one before is shown gone
/// and its id given back: two silent ends and an `OOMKilled` give the
/// column the designed verdict; three silent ends leave it pending.
#[tokio::test]
async fn a_memory_probe_killed_whole_without_oomkilled_is_made_again() {
    let mut world = World::sound();
    world.memory_silent = 2;
    let (scripted, protect) = established(world).await;
    let reports = protect.protections();
    let limits = report(&reports, Protection::ResourceLimits);
    let Established::Partial { limit } = &limits.instances else {
        panic!("{limits:?}");
    };
    assert!(limit.contains("the memory limit is enforced"), "{limit}");
    assert!(protect.refusal().is_none(), "{:?}", protect.refusal());
    let detail = memory_attempt(&protect);
    assert!(detail.contains("attempt 3 of 3"), "{detail}");
    let pods = memory_pods(&scripted);
    assert_eq!(pods.len(), 3, "{pods:?}");
    let ids: BTreeSet<_> = pods.iter().map(|p| p.id.clone()).collect();
    assert_eq!(ids.len(), 3, "a fresh pod each time");
    // Seven pods in all: the five of the establishment and two more.
    assert_eq!(scripted.world().opened.len(), 7);
    assert!(protect.claims().claims().await.unwrap().is_empty());

    // Three silent ends: no answer, and the column waits.
    let mut world = World::sound();
    world.memory_silent = 3;
    let (scripted, protect) = established(world).await;
    let reports = protect.protections();
    let limits = report(&reports, Protection::ResourceLimits);
    let Established::Pending { reason } = &limits.instances else {
        panic!("{limits:?}");
    };
    assert!(reason.contains("instances-a-memory"), "{reason}");
    assert!(reason.contains("the probe gave no answer"), "{reason}");
    assert!(reason.contains("137 (`Error`)"), "{reason}");
    assert!(reason.contains("attempt 3 of 3"), "{reason}");
    assert!(protect.refusal().is_some());
    assert_eq!(memory_pods(&scripted).len(), 3);
    assert!(protect.claims().claims().await.unwrap().is_empty());

    // A pod not shown gone holds its id: no other is made.
    let mut world = World::sound();
    world.memory_silent = 1;
    world.linger = true;
    let (scripted, protect) = established(world).await;
    assert_eq!(memory_pods(&scripted).len(), 1);
    let detail = memory_attempt(&protect);
    assert!(detail.contains("not shown gone"), "{detail}");
    assert!(protect.refusal().is_some());
}

/// [Proof, 6.1-F; C70 (4)] What a start of content is refused with is a
/// problem of `check`, in the words of the refusal, whatever
/// `isolation.require` names: a column of the instances that is pending
/// stops every start, also for a protection the default `require` leaves
/// out (`resource_limits`, whose memory probe gave no verdict here).
#[tokio::test]
async fn what_a_start_is_refused_with_is_a_problem_in_the_same_words() {
    let mut world = World::sound();
    world.memory_uncounted = true;
    let (_, examiner, report) = checked(world, "openseat-content-1").await;
    let limits = examiner.protect.protections();
    let limits = report_of(&limits, Protection::ResourceLimits);
    assert!(
        matches!(limits.instances, Established::Pending { .. }),
        "{limits:?}"
    );
    let refusal = examiner.protect.refusal().expect("a start is refused");
    assert_eq!(refusal.code, ErrorCode::IsolationProtectionMissing);
    assert!(refusal.message.contains("resource_limits"), "{refusal}");
    let problems = start_problems(&report);
    assert_eq!(problems.len(), 1, "{problems:#?}");
    assert!(problems[0].contains(&refusal.message), "{problems:#?}");
    assert!(problems[0].contains("isolation.protection_missing"));
    assert!(own_problems(&report).is_empty());

    // No probe pod could run: said as a problem, with the fault, beside
    // the refusal.
    let mut world = World::sound();
    world.fault = Some(ProbeFault::new(
        reason::NO_CAPACITY,
        "0/1 nodes are available",
    ));
    let (_, examiner, report) = checked(world, "openseat-content-1").await;
    let refusal = examiner.protect.refusal().expect("a start is refused");
    let problems = start_problems(&report);
    assert_eq!(problems.len(), 2, "{problems:#?}");
    assert!(problems[0].contains("no probe pod answered, so no protection was probed"));
    assert!(problems[0].contains("0/1 nodes are available"));
    assert!(problems[1].contains(&refusal.message), "{problems:#?}");

    // On a sound cluster nothing is refused, and that is shown.
    let (_, examiner, report) = checked(World::sound(), "openseat-content-1").await;
    assert!(examiner.protect.refusal().is_none());
    assert!(start_problems(&report).is_empty());
}

/// [Proof, 6.1-F; C45] An answer the cluster did not give is a problem,
/// never "not probed": the namespace's own object that could not be
/// read, and the dry run of the pod that breaks no rule that was not
/// answered.
#[tokio::test]
async fn what_the_cluster_did_not_answer_is_a_problem() {
    let mut world = World::sound();
    world.namespace_error = Some("the request timed out".to_owned());
    let (_, _, report) = checked(world, "openseat-content-1").await;
    one_problem(
        &report,
        &[
            "the content namespace's labels were not probed",
            "`openseat-content`",
            "the request timed out",
        ],
    );
    assert!(
        !lines(&report, ReportLevel::NotProbed)
            .iter()
            .any(|l| l.contains("labels were not read")),
    );

    // The API is lost between the establishment and the report.
    let scripted = Scripted::new(World::sound());
    let settings = kube::settings();
    let examiner = Examiner::new(
        Arc::new(scripted.clone()),
        Arc::new(scripted.clone()),
        &settings,
        SPACE_UIDS,
        scripted.claims(),
        Vec::new(),
    );
    examiner.protect.establish(NO_IDS).await;
    scripted.world().api = false;
    let entry = check::Entry {
        settings: Some(&settings),
        space_uids: SPACE_UIDS,
        build_uids: BUILD_UIDS,
    };
    let report = check::report(&examiner, &entry).await;
    one_problem(
        &report,
        &[
            "whether admission changes a pod was not probed",
            "the API did not answer",
        ],
    );
}

/// [Proof, 6.1-F; C47] Network policies that could not be read are a
/// problem: the probe pods then had no excluded range to try.
#[tokio::test]
async fn network_policies_that_cannot_be_read_are_a_problem() {
    let mut world = World::sound();
    world.policies_unreadable = true;
    let (_, _, report) = checked(world, "openseat-content-1").await;
    let network = section(&report, "the network rules");
    let problems: Vec<&str> = network
        .lines
        .iter()
        .filter(|l| l.level == ReportLevel::Problem)
        .map(|l| l.text.as_str())
        .collect();
    assert_eq!(problems.len(), 1, "{network:#?}");
    assert!(problems[0].contains("could not be read"));
    assert!(problems[0].contains("with no excluded range"));
}

/// [Proof, C70 (1)] The rules are in force only where a pod that breaks
/// one was refused beside the control. Where the cluster could be asked
/// no case at all (its API drops every breaking setting before
/// admission), each case is set aside, and nothing is known: the rules
/// are not probed, `fs_isolation` and `distinct_identity` are pending,
/// no probe pod is made, and content does not start.
#[tokio::test]
async fn rules_of_which_no_case_could_be_asked_are_not_in_force() {
    let mut world = World::sound();
    world.settings_dropped = true;
    let scripted = Scripted::new(world);
    let (admission, attempts) = probe_admission(&scripted, 170_000, 65_533).await;
    assert!(attempts.len() >= 20);
    assert!(attempts.iter().all(not_askable), "{attempts:#?}");
    assert!(
        matches!(&admission, Admission::Unknown(why) if why.contains("no pod that breaks a rule was refused")),
        "{admission:?}"
    );
    let protect = protect_of(&scripted, "openseat-content-1", "entry");
    protect.establish(NO_IDS).await;
    let reports = protect.protections();
    for protection in [Protection::FsIsolation, Protection::DistinctIdentity] {
        let column = &report_of(&reports, protection).instances;
        assert!(matches!(column, Established::Pending { .. }), "{column:?}");
    }
    assert!(scripted.world().opened.is_empty(), "no probe pod is made");
    assert!(protect.refusal().is_some());
    // One refusal beside the control is enough for the others to be set
    // aside ([`a_runtime_class_that_does_not_exist_is_not_an_attempt_on_the_rule`]).
}

/// [Proof, C18; two processes on the claims] A check makes no pod as an
/// id whose claim is no longer its own: `check` beside a running Hub
/// refreshes the claim before each pod, and where the Hub's housekeeping
/// gave the claim back and a build took the id, the pod is not made and
/// the build's claim stays.
#[tokio::test]
async fn no_probe_pod_is_made_as_an_id_whose_claim_was_lost() {
    use openseat_exec::kubernetes::probes::Claimed;
    let scripted = Scripted::new(World::sound());
    let claims = scripted.claims_at("shared");
    let hub = scripted.claims_at("shared");
    let probes = Claimed::over(Arc::new(scripted.clone()), claims.clone());
    let held = claims
        .take_for_check("probes", NO_IDS)
        .await
        .unwrap()
        .unwrap();
    let pod = |name: &str| ProbePod::new(name, held.uid(), Work::Probes(Vec::new()));
    let first = pod("first");
    assert!(probes.open(&first).await.is_ok());
    assert_eq!(scripted.world().opened.len(), 1);
    // The other process: its housekeeping gives the claim back, and a
    // build takes the id.
    assert!(hub.give(held.uid(), held.holder()).await.unwrap());
    let build = hub.take("key-build", NO_IDS).await.unwrap().unwrap();
    assert_eq!(build.uid(), held.uid());
    let second = pod("second");
    let Err(fault) = probes.open(&second).await else {
        panic!("a pod was made as an id whose claim was lost");
    };
    assert!(
        fault.detail.contains("is no longer this check's"),
        "{fault}"
    );
    assert_eq!(scripted.world().opened.len(), 1, "a pod was made");
    let uid = held.uid();
    claims.give_check(held, true).await;
    let left = hub.claims().await.unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!((left[0].uid, left[0].holder.as_str()), (uid, "key-build"));
}

/// [Proof, 6.1-F; C42] The rights of the Hub's account are asked through
/// the API by reviews of the account's own access, one for each verb on
/// each resource and subresource, which change nothing. An account with
/// the chart's role has every right that role gives and none of those
/// C42 forbids; a right to `create pods/exec` alone, or to `get secrets`
/// alone, is seen as what it is; a review that cannot be made leaves
/// every right unknown, and says so once. The namespace's own object is
/// read where the account may, and a `403` there is said as no right.
/// Each right of the list that C42 forbids, when the cluster allows it
/// to the account, is one problem of `check` that names it; with the
/// chart's two roles alone there is none.
#[tokio::test]
async fn the_rights_are_asked_through_the_api_by_reviews_that_change_nothing() {
    use kube_api::{Api, Reply};
    use openseat_exec::kubernetes::{ApiClient, ApiConfig};
    const NS: &str = "openseat-content";
    const REVIEWS: &str = "/apis/authorization.k8s.io/v1/selfsubjectaccessreviews";
    let status = |code: u16, reason: &str| {
        Reply::Json(
            code,
            json!({"kind": "Status", "status": "Failure", "reason": reason,
                "message": format!("{reason}: the request"), "code": code})
            .to_string(),
        )
    };
    /// The chart's role in the content namespace, as `rbac.yaml` has it.
    fn chart_gives(a: &Value) -> bool {
        let of = |key: &str| a[key].as_str().unwrap_or("").to_owned();
        let (ns, verb, group, resource, sub, name) = (
            of("namespace"),
            of("verb"),
            of("group"),
            of("resource"),
            of("subresource"),
            of("name"),
        );
        if ns != NS || !sub.is_empty() {
            return false;
        }
        match (group.as_str(), resource.as_str()) {
            ("", "pods") => ["create", "get", "list", "watch", "delete"].contains(&verb.as_str()),
            ("", "events") => verb == "list",
            ("networking.k8s.io", "networkpolicies") => ["get", "list"].contains(&verb.as_str()),
            ("", "namespaces") => verb == "get" && name == NS,
            _ => false,
        }
    }
    // What the account has beside the chart's role: nothing, one right
    // by verb, resource and subresource, or no review at all.
    #[derive(Clone, PartialEq)]
    enum More {
        Nothing,
        One(&'static str, &'static str, &'static str),
        NoReview,
    }
    let more = Arc::new(Mutex::new(More::Nothing));
    let now = more.clone();
    let api = Api::plain(move |asked, _| {
        let more = now.lock().unwrap().clone();
        let path = asked.path().to_owned();
        if path == format!("/api/v1/namespaces/{NS}") && asked.method == "GET" {
            return if more == More::NoReview {
                status(403, "Forbidden")
            } else {
                Reply::Json(200, namespace_of(chart_labels()).to_string())
            };
        }
        if path != REVIEWS || asked.method != "POST" {
            return status(404, "NotFound");
        }
        if more == More::NoReview {
            return status(403, "Forbidden");
        }
        let mut review = asked.json();
        let attributes = review["spec"]["resourceAttributes"].clone();
        let extra = matches!(&more, More::One(verb, resource, sub)
            if attributes["verb"] == *verb
                && attributes["resource"] == *resource
                && attributes["subresource"] == *sub
                && attributes["namespace"] == NS);
        review["status"] = json!({"allowed": chart_gives(&attributes) || extra});
        Reply::Json(201, review.to_string())
    })
    .await;
    let client = Arc::new(ApiClient::new(ApiConfig {
        request_timeout: Duration::from_secs(10),
        retry: Duration::from_millis(5),
        retry_max: Duration::from_millis(20),
        ..ApiConfig::plain("127.0.0.1", api.addr.port(), NS)
    }));
    let layout = openseat_types::paths::Layout::new(kube::DATA, "/run/openseat");
    let facts = KubeFacts::new(client, kube::settings(), layout);

    let rights = facts.rights().await;
    for right in &rights {
        let want = if right.given {
            RightAnswer::Allowed
        } else {
            RightAnswer::Refused
        };
        assert_eq!(right.answer, want, "{}", right.what);
    }
    let given: Vec<&str> = rights
        .iter()
        .filter(|r| r.given)
        .map(|r| r.what.as_str())
        .collect();
    assert_eq!(
        given,
        [
            "create pods in the content namespace",
            "get pods in the content namespace",
            "list pods in the content namespace",
            "watch pods in the content namespace",
            "delete pods in the content namespace",
            "list events in the content namespace",
            "get networkpolicies in the content namespace",
            "list networkpolicies in the content namespace",
            "get namespaces `openseat-content` (the content namespace's own object, for its \
             labels)",
        ],
        "the rights of the chart's role, and no other"
    );
    // The one right an older chart does not give is marked.
    let newer: Vec<&str> = rights
        .iter()
        .filter(|r| r.newer)
        .map(|r| r.what.as_str())
        .collect();
    assert_eq!(newer.len(), 1, "{newer:?}");
    assert!(newer[0].starts_with("get namespaces"));
    // C42: no secrets, no logs, no exec, no nodes, no cluster-scoped
    // object, no network rule to change, nothing outside the namespaces.
    for what in [
        "get secrets in the content namespace",
        "list secrets in the content namespace",
        "get pods/log in the content namespace",
        "create pods/exec in the content namespace",
        "get pods/exec in the content namespace",
        "create pods/attach in the content namespace",
        "create pods/portforward in the content namespace",
        "update pods/ephemeralcontainers in the content namespace",
        "update pods in the content namespace",
        "patch pods in the content namespace",
        "create networkpolicies in the content namespace",
        "delete networkpolicies in the content namespace",
        "create rolebindings in the content namespace",
        "do everything on every resource in the content namespace",
        "update namespaces `openseat-content` (the content namespace's own object)",
        "delete namespaces `openseat-content` (the content namespace's own object)",
        "list pods of every namespace",
        "list secrets of every namespace",
        "get nodes in the whole cluster",
        "list nodes in the whole cluster",
        "list namespaces in the whole cluster",
        "create namespaces in the whole cluster",
        "do everything on every resource in the whole cluster",
        "create pods in `kube-system`",
        "get secrets in `kube-system`",
    ] {
        assert!(
            rights.iter().any(|r| !r.given && r.what == what),
            "`{what}` is not asked"
        );
    }
    // Nothing was changed: each request is a review, and nothing else
    // was sent.
    let asked = api.asked();
    assert_eq!(asked.len(), rights.len());
    for one in &asked {
        assert_eq!((one.method.as_str(), one.path()), ("POST", REVIEWS));
        assert_eq!(one.json()["kind"], "SelfSubjectAccessReview");
    }
    // The subresource is asked apart from its resource.
    let exec = asked
        .iter()
        .map(kube_api::Asked::json)
        .find(|r| r["spec"]["resourceAttributes"]["subresource"] == "exec")
        .unwrap();
    assert_eq!(exec["spec"]["resourceAttributes"]["resource"], "pods");
    assert_eq!(
        facts.namespace().await,
        NamespaceSeen::Read(namespace_of(chart_labels()))
    );

    // One right more, by its verb on its subresource: seen, alone.
    for (one, what) in [
        (
            More::One("create", "pods", "exec"),
            "create pods/exec in the content namespace",
        ),
        (
            More::One("get", "secrets", ""),
            "get secrets in the content namespace",
        ),
    ] {
        *more.lock().unwrap() = one;
        let rights = facts.rights().await;
        let excess: Vec<&str> = rights
            .iter()
            .filter(|r| !r.given && r.answer == RightAnswer::Allowed)
            .map(|r| r.what.as_str())
            .collect();
        assert_eq!(excess, [what]);
    }

    // Row by row: a right C42 forbids, given to the account beside the
    // chart's two roles, is one problem of `check`, which names it. By
    // namespace, verb, resource and subresource, each without a name.
    const OWN: &str = "openseat";
    const POD: &str = "openseat-0";
    /// The chart's role in the Hub's own namespace: its replicas' pods,
    /// each by its name.
    fn own_gives(a: &Value) -> bool {
        a["namespace"] == OWN
            && a["verb"] == "get"
            && a["group"] == ""
            && a["resource"] == "pods"
            && a["subresource"] == ""
            && a["name"] == POD
    }
    type Row = (
        &'static str,
        &'static str,
        &'static str,
        &'static str,
        &'static str,
    );
    let rows: &[Row] = &[
        (
            OWN,
            "get",
            "pods",
            "",
            "get pods in the Hub's own namespace",
        ),
        (
            OWN,
            "list",
            "pods",
            "",
            "list pods in the Hub's own namespace",
        ),
        (
            NS,
            "get",
            "events",
            "",
            "get events in the content namespace",
        ),
        (
            NS,
            "watch",
            "events",
            "",
            "watch events in the content namespace",
        ),
        (
            NS,
            "create",
            "events",
            "",
            "create events in the content namespace",
        ),
        (
            NS,
            "get",
            "pods",
            "status",
            "get pods/status in the content namespace",
        ),
        (
            NS,
            "update",
            "pods",
            "status",
            "update pods/status in the content namespace",
        ),
        (
            NS,
            "patch",
            "pods",
            "status",
            "patch pods/status in the content namespace",
        ),
        (
            NS,
            "create",
            "pods",
            "eviction",
            "create pods/eviction in the content namespace",
        ),
        (
            "",
            "get",
            "namespaces",
            "",
            "get namespaces in the whole cluster",
        ),
        (
            "",
            "list",
            "namespaces",
            "",
            "list namespaces in the whole cluster",
        ),
        ("", "get", "nodes", "", "get nodes in the whole cluster"),
        ("", "list", "nodes", "", "list nodes in the whole cluster"),
        (
            "",
            "get",
            "nodes",
            "proxy",
            "get nodes/proxy in the whole cluster",
        ),
        (
            "",
            "create",
            "nodes",
            "proxy",
            "create nodes/proxy in the whole cluster",
        ),
        (
            NS,
            "update",
            "secrets",
            "",
            "update secrets in the content namespace",
        ),
        (
            NS,
            "patch",
            "secrets",
            "",
            "patch secrets in the content namespace",
        ),
        (
            NS,
            "delete",
            "secrets",
            "",
            "delete secrets in the content namespace",
        ),
        (
            NS,
            "create",
            "secrets",
            "",
            "create secrets in the content namespace",
        ),
        (
            "kube-system",
            "*",
            "pods",
            "",
            "do everything on pods in `kube-system`",
        ),
        (
            "",
            "*",
            "pods",
            "",
            "do everything on pods of every namespace",
        ),
    ];
    let asked = rights_asked(NS, Some((OWN, POD)));
    let answered = |extra: Option<&Row>| -> Vec<RightSeen> {
        asked
            .iter()
            .map(|right| {
                let a = right.review()["spec"]["resourceAttributes"].clone();
                let extra = extra.is_some_and(|(namespace, verb, resource, sub, _)| {
                    a["namespace"] == *namespace
                        && a["verb"] == *verb
                        && a["resource"] == *resource
                        && a["subresource"] == *sub
                        && a["name"] == ""
                });
                RightSeen {
                    what: right.what(),
                    given: right.given,
                    newer: right.newer,
                    answer: if chart_gives(&a) || own_gives(&a) || extra {
                        RightAnswer::Allowed
                    } else {
                        RightAnswer::Refused
                    },
                }
            })
            .collect()
    };
    let scripted = Scripted::new(World::sound());
    let settings = kube::settings();
    let has = Arc::new(Mutex::new(answered(None)));
    let examiner = Examiner::new(
        Arc::new(RightsAre(scripted.clone(), has.clone())),
        Arc::new(scripted.clone()),
        &settings,
        SPACE_UIDS,
        scripted.claims(),
        Vec::new(),
    );
    examiner.protect.establish(NO_IDS).await;
    let entry = check::Entry {
        settings: Some(&settings),
        space_uids: SPACE_UIDS,
        build_uids: BUILD_UIDS,
    };
    // The chart's roles alone: every right they give is allowed, the
    // named pod of the Hub's own namespace among them, and no right is
    // one too many.
    let report = check::report(&examiner, &entry).await;
    assert_eq!(own_problems(&report), Vec::<String>::new());
    let shown = lines(&report, ReportLevel::Shown).join("\n");
    assert!(
        shown.contains("get pods `openseat-0` in the Hub's own namespace"),
        "{shown}"
    );
    // The list of what was refused says what it is: rights asked by
    // name, and no proof that there is no other.
    let refused = shown
        .lines()
        .find(|l| l.contains("refused, as they must be ("))
        .unwrap_or_else(|| panic!("{shown}"));
    assert!(
        refused.contains("each asked by itself")
            && refused.contains("no proof that the account has nothing else"),
        "{refused}"
    );
    for row in rows {
        let what = row.4;
        let seen = answered(Some(row));
        let excess: Vec<&str> = seen
            .iter()
            .filter(|r| !r.given && r.answer == RightAnswer::Allowed)
            .map(|r| r.what.as_str())
            .collect();
        assert_eq!(excess, [what], "the right is asked, by itself");
        *has.lock().unwrap() = seen.clone();
        let report = check::report(&examiner, &entry).await;
        one_problem(
            &report,
            &[
                "has a right the chart does not give",
                &format!(": {what}. "),
            ],
        );
    }

    // The review cannot be made: one answer, which is no verdict.
    *more.lock().unwrap() = More::NoReview;
    let before = api.asked().len();
    let rights = facts.rights().await;
    assert_eq!(rights.len(), 1, "{rights:#?}");
    assert!(
        matches!(&rights[0].answer, RightAnswer::Unknown(why)
            if why.contains("could not be made") && why.contains("403")),
        "{rights:#?}"
    );
    assert!(
        rights[0]
            .what
            .contains("rights that would have been asked after it")
    );
    assert_eq!(api.asked().len(), before + 1, "it is asked once");
    assert_eq!(facts.namespace().await, NamespaceSeen::NoRight);
}

/// [Proof, 6.1-F; C42] Rights that could not be asked are a problem of
/// `check`, never "refused": an account whose review failed is not known
/// to lack anything. A right the chart gives only since a later release
/// and the account lacks is said with the namespace's labels, and is no
/// problem.
#[tokio::test]
async fn rights_that_were_not_asked_are_a_problem() {
    let scripted = Scripted::new(World::sound());
    let settings = kube::settings();
    let examiner = Examiner::new(
        Arc::new(RightsAre(
            scripted.clone(),
            Arc::new(Mutex::new(vec![RightSeen {
                what: "create pods in the content namespace (and the 53 rights that would \
                       have been asked after it)"
                    .to_owned(),
                given: true,
                newer: false,
                answer: RightAnswer::Unknown("the review could not be made".to_owned()),
            }])),
        )),
        Arc::new(scripted.clone()),
        &settings,
        SPACE_UIDS,
        scripted.claims(),
        Vec::new(),
    );
    examiner.protect.establish(NO_IDS).await;
    let entry = check::Entry {
        settings: Some(&settings),
        space_uids: SPACE_UIDS,
        build_uids: BUILD_UIDS,
    };
    let report = check::report(&examiner, &entry).await;
    one_problem(
        &report,
        &[
            "not probed, so nothing is known of it",
            "the review could not be made",
        ],
    );

    // An older chart: the right to read the namespace is not there.
    let mut world = World::sound();
    world.namespace = None;
    let (_, _, report) = checked(world, "openseat-content-1").await;
    assert!(lines(&report, ReportLevel::Problem).is_empty());
    let shown = lines(&report, ReportLevel::Shown).join("\n");
    assert!(
        shown.contains("allowed, as they must be (1): list pods"),
        "{shown}"
    );
}

/// A scripted cluster whose account has the rights given here.
struct RightsAre(Scripted, Arc<Mutex<Vec<RightSeen>>>);
impl Facts for RightsAre {
    fn version(&self) -> BoxFuture<'_, Result<String, String>> {
        self.0.version()
    }
    fn good_pod(&self, uid: u32) -> Result<Value, String> {
        self.0.good_pod(uid)
    }
    fn dry_run<'a>(&'a self, pod: &'a Value) -> BoxFuture<'a, DryRun> {
        self.0.dry_run(pod)
    }
    fn network_policies(&self) -> BoxFuture<'_, Result<Vec<Value>, String>> {
        self.0.network_policies()
    }
    fn name_service(&self) -> Option<SocketAddr> {
        self.0.name_service()
    }
    fn api_server(&self) -> Option<SocketAddr> {
        self.0.api_server()
    }
    fn reaches(&self, target: SocketAddr) -> BoxFuture<'_, bool> {
        self.0.reaches(target)
    }
    fn namespace(&self) -> BoxFuture<'_, NamespaceSeen> {
        self.0.namespace()
    }
    fn rights(&self) -> BoxFuture<'_, Vec<RightSeen>> {
        Box::pin(async { self.1.lock().unwrap().clone() })
    }
}

/// [6.1-H; C72 (9)] What `check` reads of the shared volume's persistent
/// volumes: the content claim's volume and its mount options, through
/// the claim, each by its name; an account without the right, and a
/// claim bound to nothing, each say why. The Hub's own claim is the one
/// its pod mounts whole at the data directory.
#[tokio::test]
async fn the_persistent_volume_behind_a_claim_is_read_with_its_mount_options() {
    use kube_api::{Api, Reply};
    use openseat_exec::kubernetes::protect::{claim_mounted_at, volume_mount_options};
    use openseat_exec::kubernetes::{ApiClient, ApiConfig};
    const CLAIM: &str = "/api/v1/namespaces/openseat-content/persistentvolumeclaims/openseat-data";
    #[derive(Clone, Copy, PartialEq)]
    enum Cluster {
        Sound,
        NoRight,
        Unbound,
    }
    let now = Arc::new(Mutex::new(Cluster::Sound));
    let seen = now.clone();
    let api = Api::plain(move |asked, _| {
        let cluster = *seen.lock().unwrap();
        let path = asked.path().to_owned();
        let forbidden = Reply::Json(
            403,
            json!({"kind": "Status", "status": "Failure", "reason": "Forbidden",
                "message": "forbidden", "code": 403})
            .to_string(),
        );
        if asked.method != "GET" {
            return Reply::Json(405, "{}".to_owned());
        }
        match (cluster, path.as_str()) {
            (Cluster::NoRight, CLAIM) => forbidden,
            (Cluster::Unbound, CLAIM) => {
                Reply::Json(200, json!({"spec": {"volumeName": ""}}).to_string())
            }
            (_, CLAIM) => Reply::Json(
                200,
                json!({"spec": {"volumeName": "openseat-content-pv"}}).to_string(),
            ),
            (_, "/api/v1/persistentvolumes/openseat-content-pv") => Reply::Json(
                200,
                json!({"spec": {"mountOptions": ["vers=4.2", "hard", "nosuid", "nodev"]}})
                    .to_string(),
            ),
            _ => Reply::Json(404, json!({"kind": "Status", "code": 404}).to_string()),
        }
    })
    .await;
    let client = Arc::new(ApiClient::new(ApiConfig {
        request_timeout: Duration::from_secs(10),
        retry: Duration::from_millis(5),
        retry_max: Duration::from_millis(20),
        ..ApiConfig::plain("127.0.0.1", api.addr.port(), "openseat-content")
    }));
    let layout = openseat_types::paths::Layout::new(kube::DATA, "/run/openseat");
    let facts = KubeFacts::new(client, kube::settings(), layout);

    let (content, hub) = facts.volumes().await;
    let content = content.expect("the content claim's volume is read");
    assert_eq!(content.claim, "openseat-content/openseat-data");
    assert_eq!(content.volume, "openseat-content-pv");
    assert_eq!(content.options, ["vers=4.2", "hard", "nosuid", "nodev"]);
    // Reached without a pod's account, the Hub's own pod is not known.
    assert!(hub.unwrap_err().contains("own namespace"));

    *now.lock().unwrap() = Cluster::NoRight;
    let why = facts.volumes().await.0.unwrap_err();
    assert!(
        why.contains("may not read the claim `openseat-content/openseat-data`"),
        "{why}"
    );
    *now.lock().unwrap() = Cluster::Unbound;
    let why = facts.volumes().await.0.unwrap_err();
    assert!(why.contains("bound to no persistent volume"), "{why}");

    // The options of the annotation older clusters read count as well.
    let old = json!({"metadata": {"annotations":
        {"volume.beta.kubernetes.io/mount-options": "nosuid, nodev"}},
        "spec": {"mountOptions": ["hard"]}});
    assert_eq!(volume_mount_options(&old), ["hard", "nosuid", "nodev"]);

    // The Hub's pod as the chart makes it: the shared claim at the data
    // directory, the state claim elsewhere.
    let pod = json!({"spec": {
        "containers": [{"name": "hub", "volumeMounts": [
            {"name": "config", "mountPath": "/etc/openseat/hub.toml", "subPath": "hub.toml"},
            {"name": "shared", "mountPath": "/var/lib/openseat"},
            {"name": "state", "mountPath": "/var/lib/openseat-state"}]}],
        "volumes": [
            {"name": "config", "configMap": {"name": "c"}},
            {"name": "shared", "persistentVolumeClaim": {"claimName": "openseat-shared"}},
            {"name": "state", "persistentVolumeClaim": {"claimName": "state-openseat-0"}}]}});
    assert_eq!(
        claim_mounted_at(&pod, "/var/lib/openseat/").as_deref(),
        Some("openseat-shared")
    );
    assert_eq!(claim_mounted_at(&pod, "/elsewhere"), None);
}

/// [6.1-H; C72 (9)] The two rules that make `nosuid` and `nodev` of no
/// use to a content pod are those this run's admission probes refused:
/// no gain of privilege and no added capability. A case that was not
/// refused, or not made, says so.
#[test]
fn the_rules_of_a_content_pod_are_those_its_probes_showed() {
    use openseat_types::config::Protection;
    use openseat_types::helper_protocol::{ProbeCheck, ProbeScope};
    let case = |name: &str, outcome| ProbeCheck {
        name: format!("admission-{name}"),
        protection: Protection::FsIsolation,
        scope: ProbeScope::Instances,
        outcome,
        detail: format!("{name}: said"),
    };
    let both = [
        case("privilege-escalation", ProbeOutcome::Refused),
        case("capability", ProbeOutcome::Refused),
    ];
    assert_eq!(check::pod_rules(&both), Ok(()));
    let open = [
        case("privilege-escalation", ProbeOutcome::Allowed),
        case("capability", ProbeOutcome::Refused),
    ];
    let why = check::pod_rules(&open).unwrap_err();
    assert!(
        why.contains("no gain of privilege") && why.contains("said"),
        "{why}"
    );
    let why = check::pod_rules(&both[..1]).unwrap_err();
    assert!(
        why.contains("no added capability") && why.contains("not probed"),
        "{why}"
    );
}

/// [6.4-G] A Hub outside has the host's `resolv.conf`, which is not the
/// pods': the first cluster run found the control of every network
/// attempt (a pod with the network connects to the name service) failing
/// against the host's local resolver, which left three protections
/// pending. Outside, the name service is the entry's; inside, the pod's
/// own `resolv.conf`.
#[test]
fn a_hub_outside_takes_the_name_service_from_its_entry_and_not_from_the_hosts_resolv_conf() {
    use openseat_exec::kubernetes::client::{ApiClient, ApiConfig};
    use openseat_exec::kubernetes::protect::name_server;
    let layout = openseat_types::paths::Layout::new(kube::DATA, "/run/openseat");
    let api = openseat_types::config::KubernetesApi {
        host: "192.0.2.20".to_owned(),
        port: 6443,
        ca_file: "/keys/kubernetes-ca.crt".into(),
        token_file: "/keys/kubernetes-token".into(),
    };
    let outside = Arc::new(ApiClient::new(ApiConfig::outside(&api, "openseat-content")));
    let mut settings = kube::settings();
    // No name service in the entry: none is guessed from the host.
    let facts = KubeFacts::new(outside.clone(), settings.clone(), layout.clone());
    assert_eq!(facts.name_service(), None);
    settings.name_service = Some("10.43.0.10:53".parse().unwrap());
    let facts = KubeFacts::new(outside, settings.clone(), layout.clone());
    assert_eq!(facts.name_service(), Some("10.43.0.10:53".parse().unwrap()));
    // Inside, the entry's key is not used: the pod's `resolv.conf` is.
    let inside = Arc::new(ApiClient::new(ApiConfig::plain(
        "127.0.0.1",
        6443,
        "openseat-content",
    )));
    let facts = KubeFacts::new(inside, settings, layout);
    assert_eq!(
        facts.name_service(),
        name_server(&std::fs::read_to_string("/etc/resolv.conf").unwrap_or_default())
    );
}

/// The scripted cluster behind a real client of the API: its version and
/// its dry runs are answered only where the API is reached.
struct Behind(Scripted, Arc<openseat_exec::kubernetes::ApiClient>);

impl Facts for Behind {
    fn version(&self) -> BoxFuture<'_, Result<String, String>> {
        Box::pin(async { self.1.version().await.map_err(|e| e.to_string()) })
    }
    fn good_pod(&self, uid: u32) -> Result<Value, String> {
        self.0.good_pod(uid)
    }
    fn dry_run<'a>(&'a self, pod: &'a Value) -> BoxFuture<'a, DryRun> {
        Box::pin(async move {
            match self.1.version().await {
                Ok(_) => self.0.dry_run(pod).await,
                Err(e) => DryRun::Unknown(e.to_string()),
            }
        })
    }
    fn network_policies(&self) -> BoxFuture<'_, Result<Vec<Value>, String>> {
        self.0.network_policies()
    }
    fn name_service(&self) -> Option<SocketAddr> {
        self.0.name_service()
    }
    fn api_server(&self) -> Option<SocketAddr> {
        self.0.api_server()
    }
    fn reaches(&self, target: SocketAddr) -> BoxFuture<'_, bool> {
        self.0.reaches(target)
    }
}

/// A Hub that starts while the API drops its packets waits for one
/// connection, and has established nothing: no protection, and no content
/// starts. Its start over and the API back, the next establishment, which
/// the Hub makes by itself, establishes every protection.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_api_not_reached_at_the_start_establishes_nothing_until_it_is_back() {
    use openseat_exec::kubernetes::{ApiClient, ApiConfig};
    let api = kube_api::Api::plain(|_, _| {
        kube_api::Reply::Json(200, json!({"gitVersion": "v1.37.0"}).to_string())
    })
    .await;
    let hole = kube_api::Hole::new();
    let client = Arc::new(ApiClient::new(ApiConfig {
        connect_timeout: Duration::from_secs(1),
        ..ApiConfig::plain("127.0.0.1", hole.addr.port(), "openseat-content")
    }));
    let scripted = Scripted::new(World::sound());
    let examiner = Examiner::new(
        Arc::new(Behind(scripted.clone(), client.clone())),
        Arc::new(scripted.clone()),
        &kube::settings(),
        SPACE_UIDS,
        scripted.claims(),
        Vec::new(),
    );
    client.starting(true);
    let began = std::time::Instant::now();
    examiner.protect.establish(NO_IDS).await;
    let took = began.elapsed();
    assert!(took < Duration::from_secs(2), "one wait: {took:?}");
    for one in examiner.protect.protections() {
        assert!(
            !matches!(one.instances, Established::Tested),
            "{one:?} counts as established"
        );
    }
    assert!(examiner.protect.refusal().is_some());

    let way = hole.open_to(api.addr).await;
    client.starting(false);
    examiner.protect.establish(NO_IDS).await;
    assert!(
        examiner.protect.refusal().is_none(),
        "{:?}",
        examiner.protect.refusal()
    );
    way.abort();
}
