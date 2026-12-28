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

/// A `Placement` that gives every place, for the tests that need only that
/// the Hub asks for places among nodes (so that an instance of a space on
/// one node must have a deadline).
struct AlwaysYes;

impl openseat_types::ports::Placement for AlwaysYes {
    fn claim<'a>(
        &'a self,
        _space: SpaceId,
        _version: openseat_types::id::VersionId,
        _wanted: i64,
        _limits: openseat_types::ports::PlaceLimits,
        _reason: openseat_types::ports::ClaimReason,
        _user: Option<openseat_types::id::UserId>,
    ) -> openseat_types::ports::PortFuture<
        'a,
        openseat_types::error::Result<openseat_types::ports::Claimed>,
    > {
        Box::pin(async { Ok(openseat_types::ports::Claimed::Yes) })
    }

    fn give_back<'a>(
        &'a self,
        _space: SpaceId,
        _version: openseat_types::id::VersionId,
        _wanted: i64,
        _user: Option<openseat_types::id::UserId>,
    ) -> openseat_types::ports::PortFuture<'a, openseat_types::error::Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn shrink<'a>(
        &'a self,
        _space: SpaceId,
        _version: openseat_types::id::VersionId,
        _wanted: i64,
        _min: u32,
        _user: Option<openseat_types::id::UserId>,
    ) -> openseat_types::ports::PortFuture<'a, openseat_types::error::Result<bool>> {
        Box::pin(async { Ok(true) })
    }

    fn restamp<'a>(
        &'a self,
        _space: SpaceId,
        _version: openseat_types::id::VersionId,
        _from: i64,
        _to: i64,
        _max: u32,
    ) -> openseat_types::ports::PortFuture<
        'a,
        openseat_types::error::Result<openseat_types::ports::Restamped>,
    > {
        Box::pin(async { Ok(openseat_types::ports::Restamped::Stale) })
    }

    fn declare<'a>(
        &'a self,
        _space: SpaceId,
        _wanted: i64,
        _min: u32,
    ) -> openseat_types::ports::PortFuture<'a, openseat_types::error::Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn compare<'a>(
        &'a self,
        _running: &'a [openseat_types::ports::RunningPlaces],
        _: &'a openseat_types::ports::Unseen,
    ) -> openseat_types::ports::PortFuture<
        'a,
        openseat_types::error::Result<Vec<openseat_types::ports::Dropped>>,
    > {
        Box::pin(async { Ok(Vec::new()) })
    }
}

/// A one-node space that ran before the Hub asked for places among nodes,
/// on a backend that has no deadline to give: its instance is unarmed.
async fn unarmed_one_node_instance(moving: bool) -> (Hub, SpaceId, openseat_types::id::InstanceId) {
    let hub = hub_with_deadlines(moving).await;
    let space = deploy_space(&hub, "unarmed", Some("one")).await;
    let ran = hub.instances(space, InstanceState::Ready);
    assert_eq!(ran.len(), 1);
    assert!(calls_for(&hub, space).is_empty(), "never armed");
    hub.dispatcher.place_with(
        std::sync::Arc::new(AlwaysYes),
        std::sync::Arc::new(|_, _| {}),
    );
    (hub, space, ran[0].clone())
}

fn stops_of(hub: &Hub, instance: &openseat_types::id::InstanceId) -> Vec<Duration> {
    hub.fake
        .calls()
        .into_iter()
        .filter_map(|call| match call {
            Call::Stop {
                instance: id,
                grace,
            } if &id == instance => Some(grace),
            _ => None,
        })
        .collect()
}

/// [5.2d3, M-3] The round of extensions stops an instance of a space on
/// one node that was never armed on a backend that cannot arm one, with no
/// grace, and does so before it reads the runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_round_stops_an_unarmed_instance_on_a_backend_that_cannot_arm() {
    let (hub, space, instance) = unarmed_one_node_instance(false).await;
    let me = hub.deployer.node_id();
    hub.deployer
        .extend_deadlines(&me, SENT, GRACE)
        .await
        .unwrap();
    hub.until("the instance is stopped", || async {
        hub.instances(space, InstanceState::Ready).is_empty()
            && !stops_of(&hub, &instance).is_empty()
    })
    .await;
    assert_eq!(stops_of(&hub, &instance), vec![Duration::ZERO]);
    // Nothing is left to stop.
    assert_eq!(hub.deployer.stop_unarmable_instances(), 0);
}

/// [5.2d3, M-3] A backend that can arm but is refused the first deadline
/// of an instance that never had one: the instance is stopped, not left
/// to run without a deadline.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unarmed_instance_whose_arming_is_refused_in_a_round_is_stopped() {
    let (hub, space, instance) = unarmed_one_node_instance(false).await;
    let mut caps = Backend::capabilities(&hub.fake);
    caps.moving_deadline = true;
    hub.fake.set_capabilities(caps);
    hub.fake
        .fail_deadlines(Some(openseat_types::error::Error::new(
            openseat_types::error::ErrorCode::InstanceLost,
            "scripted fault",
        )));
    let me = hub.deployer.node_id();
    let round = hub
        .deployer
        .extend_deadlines(&me, SENT, GRACE)
        .await
        .unwrap();
    assert!(round.failed > 0, "{round:?}");
    hub.until("the instance is stopped", || async {
        hub.instances(space, InstanceState::Ready).is_empty()
            && !stops_of(&hub, &instance).is_empty()
    })
    .await;
    assert_eq!(stops_of(&hub, &instance), vec![Duration::ZERO]);
}

/// [5.2d3, M-3] One that was armed before keeps running when a later
/// extension is refused: only a never-armed instance is stopped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_armed_instance_whose_extension_is_refused_is_not_stopped() {
    let hub = hub_with_deadlines(true).await;
    let space = deploy_space(&hub, "armed", Some("one")).await;
    hub.dispatcher.place_with(
        std::sync::Arc::new(AlwaysYes),
        std::sync::Arc::new(|_, _| {}),
    );
    let ran = hub.instances(space, InstanceState::Ready);
    assert_eq!(ran.len(), 1);
    hub.fake
        .fail_deadlines(Some(openseat_types::error::Error::new(
            openseat_types::error::ErrorCode::InstanceLost,
            "scripted fault",
        )));
    let me = hub.deployer.node_id();
    let round = hub
        .deployer
        .extend_deadlines(&me, SENT, GRACE)
        .await
        .unwrap();
    assert!(round.failed > 0, "{round:?}");
    hub.breathe().await;
    assert_eq!(hub.instances(space, InstanceState::Ready), ran);
    assert!(stops_of(&hub, &ran[0]).is_empty());
}
