//! The deadline of an instance of a space that one node holds (stage 5,
//! piece 5.2d3): a node that is gone or frozen must not leave the space's
//! instances running past the wait.

mod common;

use common::*;
use openseat_dispatch::{Gate, InstanceState};
use openseat_exec::backend::Backend;
use openseat_exec::fake::Call;
use openseat_types::id::SpaceId;
use openseat_types::settings::Nodes;
use std::time::Duration;

const GRACE: Duration = Duration::from_secs(120);
const SENT: Duration = Duration::from_secs(1_000);

async fn hub_with_deadlines(moving: bool) -> Hub {
    let hub = Hub::new().await;
    let mut caps = Backend::capabilities(&hub.fake);
    caps.moving_deadline = moving;
    hub.fake.set_capabilities(caps);
    hub.deployer
        .set_deadline_source(std::sync::Arc::new(|| SENT), GRACE);
    hub
}

async fn deploy_space(hub: &Hub, name: &str, nodes: Option<&str>) -> SpaceId {
    let space = hub.space(name).await;
    let more = nodes
        .map(|n| format!("[capacity]\nnodes = \"{n}\"\n"))
        .unwrap_or_default();
    let project = project(name, &more);
    hub.deploy(space.id, &fastapi_files(&project, MAIN_PY))
        .await;
    space.id
}

fn calls_for(hub: &Hub, space: SpaceId) -> Vec<(Duration, Duration)> {
    let ids: Vec<_> = hub
        .instances(space, InstanceState::Ready)
        .into_iter()
        .collect();
    hub.fake
        .calls()
        .into_iter()
        .filter_map(|call| match call {
            Call::MoveInstanceDeadline {
                instance,
                deadline,
                grace,
            } if ids.contains(&instance) => Some((deadline, grace)),
            _ => None,
        })
        .collect()
}

/// [5.2d3] An instance of a space whose spec says one node has a deadline
/// from its start, and an instance of another space has none.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_instance_of_a_one_node_space_has_a_deadline_and_another_has_none() {
    let hub = hub_with_deadlines(true).await;
    let one = deploy_space(&hub, "single", Some("one")).await;
    let any = deploy_space(&hub, "plain", None).await;
    assert_eq!(hub.instances(one, InstanceState::Ready).len(), 1);
    assert_eq!(hub.instances(any, InstanceState::Ready).len(), 1);
    assert_eq!(
        calls_for(&hub, one),
        vec![(Duration::from_secs(1_120), GRACE)]
    );
    assert!(calls_for(&hub, any).is_empty());
    // A round of extensions moves the one's and leaves the other's.
    let me = hub.deployer.node_id();
    let round = hub
        .deployer
        .extend_deadlines(&me, SENT, GRACE)
        .await
        .unwrap();
    assert_eq!(round.failed, 0, "{round:?}");
    assert_eq!(calls_for(&hub, one).len(), 2);
    assert!(calls_for(&hub, any).is_empty());
}

async fn set_nodes(hub: &Hub, space: SpaceId, nodes: Nodes) {
    let mut spec = hub.deployer.wanted_spec(space).await.unwrap().unwrap();
    spec.settings.nodes = nodes;
    hub.dispatcher
        .set_spec(space, spec, Gate::Force)
        .wait()
        .await
        .unwrap();
}

/// [5.2d3] An instance that ran before its space was set to one node gets
/// a deadline within a round of extensions, and keeps being extended when
/// the space is set back to any node, so that it is not stopped under it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_instance_that_ran_before_the_space_was_set_to_one_node_gets_a_deadline() {
    let hub = hub_with_deadlines(true).await;
    let space = deploy_space(&hub, "late", None).await;
    let ran = hub.instances(space, InstanceState::Ready);
    assert!(calls_for(&hub, space).is_empty());
    set_nodes(&hub, space, Nodes::One).await;
    assert_eq!(hub.instances(space, InstanceState::Ready), ran, "kept");
    assert!(calls_for(&hub, space).is_empty(), "nothing before a round");
    let me = hub.deployer.node_id();
    hub.deployer
        .extend_deadlines(&me, SENT, GRACE)
        .await
        .unwrap();
    assert_eq!(
        calls_for(&hub, space),
        vec![(Duration::from_secs(1_120), GRACE)]
    );
    // Set back to any node, it is extended still.
    set_nodes(&hub, space, Nodes::Any).await;
    hub.deployer
        .extend_deadlines(&me, SENT, GRACE)
        .await
        .unwrap();
    assert_eq!(calls_for(&hub, space).len(), 2);
}

/// [5.2d3] A backend that stops at no deadline is asked for none.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backend_without_a_moving_deadline_is_asked_for_none() {
    let hub = hub_with_deadlines(false).await;
    let space = deploy_space(&hub, "plainb", Some("one")).await;
    let me = hub.deployer.node_id();
    hub.deployer
        .extend_deadlines(&me, SENT, GRACE)
        .await
        .unwrap();
    assert!(calls_for(&hub, space).is_empty());
}

/// [5.2d3] A deadline the backend refused is asked for again in the next
/// round.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_deadline_is_asked_for_again_in_the_next_round() {
    let hub = hub_with_deadlines(true).await;
    hub.fake
        .fail_deadlines(Some(openseat_types::error::Error::new(
            openseat_types::error::ErrorCode::InstanceLost,
            "scripted fault",
        )));
    let space = deploy_space(&hub, "refused", Some("one")).await;
    let me = hub.deployer.node_id();
    let round = hub
        .deployer
        .extend_deadlines(&me, SENT, GRACE)
        .await
        .unwrap();
    assert!(round.failed > 0, "{round:?}");
    hub.fake.fail_deadlines(None);
    let round = hub
        .deployer
        .extend_deadlines(&me, SENT, GRACE)
        .await
        .unwrap();
    assert_eq!(round.failed, 0, "{round:?}");
    assert!(!calls_for(&hub, space).is_empty());
}
