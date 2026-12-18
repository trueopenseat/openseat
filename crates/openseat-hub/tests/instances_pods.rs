//! The pod of an instance in `GET /spaces/{name}/instances` (dashboard,
//! Kubernetes views): what the Hub gives from the last complete list of
//! the cluster's pods it read, for whom, and when it is stale. No cluster
//! runs here: the list a backend's `settle` leaves is given to the Hub's
//! gates directly (`SweepGates::record_pods`), as the Hub's own start
//! never does with the backends of this harness.
//!
//! The decision of who is shown the node is proven on the principals in
//! `api/mod.rs` (`the_node_of_a_pod_is_for_an_administrator...`); here is
//! what `attach_pods` does with it.

mod common;
#[path = "common/plain_hub.rs"]
mod plain_hub;

use openseat_exec::remote::machine::{PodSeen, PodsSeen};
use openseat_hub::api::instances::{STALE_AFTER_MS, attach_pods};
use openseat_types::api::Timestamp;
use openseat_types::api::instances::{Instance, InstanceState};
use plain_hub::PlainHub;

fn instance(id: &str) -> Instance {
    Instance {
        id: id.parse().unwrap(),
        version: 1,
        state: InstanceState::Ready,
        slots_in_use: 0,
        slots: 1,
        started_at: Timestamp::from_millis(1_000),
        spec_current: true,
        pod: None,
    }
}

fn pod(id: &str, phase: Option<&str>, node: Option<&str>) -> (String, PodSeen) {
    let name = format!("openseat-pod-{id}");
    (
        name.clone(),
        PodSeen {
            name,
            phase: phase.map(str::to_owned),
            restarts: phase.map(|_| 4),
            created_ms: 5_000,
            node: node.map(str::to_owned),
        },
    )
}

#[test]
fn a_pod_is_given_to_its_instance_from_any_backends_list_with_its_node_for_an_administrator_only() {
    let hub = PlainHub::start("");
    // The space's own backend lists nothing of this instance; another
    // backend, which the space moved from, lists its pod.
    hub.app.sweep_gates.record_pods(
        "previous",
        PodsSeen {
            at_ms: Some(10_000),
            pods: [
                pod("k3v7abcd2345", Some("Running"), Some("worker-1")),
                pod("k3v7abcd2346", None, None),
            ]
            .into(),
        },
    );
    hub.app.sweep_gates.record_pods(
        "testing",
        PodsSeen {
            at_ms: Some(10_000),
            pods: Default::default(),
        },
    );
    let ids = ["k3v7abcd2345", "k3v7abcd2346", "k3v7abcd2347"];
    for (with_node, now) in [(true, 10_000), (false, 10_000)] {
        let mut items: Vec<Instance> = ids.iter().map(|id| instance(id)).collect();
        attach_pods(&hub.app, &mut items, with_node, now);
        let first = items[0].pod.as_ref().expect("found on the other backend");
        assert_eq!(first.phase.as_deref(), Some("Running"));
        assert_eq!(first.restarts, Some(4));
        assert_eq!(first.node.is_some(), with_node, "{first:?}");
        assert!(!first.stale);
        // What the cluster gave nothing of is not made up.
        let second = items[1].pod.as_ref().unwrap();
        assert_eq!((second.phase.as_deref(), second.restarts), (None, None));
        let text = serde_json::to_string(second).unwrap();
        assert!(
            !text.contains("phase") && !text.contains("restarts"),
            "{text}"
        );
        // An instance no list names has no pod.
        assert!(items[2].pod.is_none());
    }
}

#[test]
fn a_list_older_than_three_rounds_marks_its_pods_stale_and_keeps_the_time_it_was_read() {
    let hub = PlainHub::start("");
    hub.app.sweep_gates.record_pods(
        "previous",
        PodsSeen {
            at_ms: Some(10_000),
            pods: [pod("k3v7abcd2345", Some("Running"), None)].into(),
        },
    );
    let mut items = vec![instance("k3v7abcd2345")];
    attach_pods(&hub.app, &mut items, false, 10_000 + STALE_AFTER_MS);
    assert!(!items[0].pod.as_ref().unwrap().stale);
    attach_pods(&hub.app, &mut items, false, 10_001 + STALE_AFTER_MS);
    let pod = items[0].pod.as_ref().unwrap();
    assert!(pod.stale);
    assert_eq!(pod.seen_at, Timestamp::from_millis(10_000));
}

#[test]
fn a_backend_that_has_read_no_list_gives_no_pod() {
    let hub = PlainHub::start("");
    hub.app
        .sweep_gates
        .record_pods("previous", PodsSeen::default());
    let mut items = vec![instance("k3v7abcd2345")];
    attach_pods(&hub.app, &mut items, true, 10_000);
    assert!(items[0].pod.is_none());
}
