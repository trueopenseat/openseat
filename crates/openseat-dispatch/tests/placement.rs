//! Places among the nodes of a cluster (stage 5, piece 5.2c1): the
//! dispatcher asks for a place before it starts an instance, gives it
//! back when the instance ends, asks before it stops an idle one, and
//! compares what it holds with what it runs. The places are kept in
//! memory here, with the rules the store has.

mod common;

use common::{Answers, App, Asked, Claims, Hub, NodePlaces, Places, secs};
use openseat_dispatch::{
    Acquired, DispatchOptions, Gate, InstanceState, Noted, Request, SpaceState,
};
use openseat_exec::InstanceRef;
use openseat_exec::fake::Behaviour;
use openseat_types::error::{Error, ErrorCode};
use openseat_types::id::{ContentSessionId, InstanceId, UserId};
use openseat_types::ports::{ClaimReason, Claimed, PlaceLimits, Placement};
use openseat_types::settings::Identity;
use openseat_types::units;
use std::collections::HashSet;
use std::time::Duration;
use tokio::task::JoinHandle;

/// A service whose instances take one request each, at most `max`.
fn service(max: u32) -> App {
    App::request().tune(|s| {
        s.capacity.slots_per_instance = Some(1);
        s.capacity.max_instances = Some(max);
        s.capacity.wait_timeout = Some(units::Duration::from_secs(2));
    })
}

async fn wanted(h: &Hub, app: &App, hash: &str) {
    h.d.set_spec(app.space, app.spec(hash), Gate::ReadyFirst)
        .wait()
        .await
        .unwrap();
    h.settle().await;
}

async fn deployed(h: &Hub, app: &App, hash: &str) -> InstanceId {
    let change = h.d.set_spec(app.space, app.spec(hash), Gate::Deploy);
    h.settle().await;
    change.wait().await.expect("the deployment succeeds");
    let ready = h.in_state(app.space, InstanceState::Ready);
    assert_eq!(ready.len(), 1, "one instance is ready after a deployment");
    ready[0].clone()
}

/// A request that waits for a slot, in a task.
fn asking(h: &Hub, app: &App) -> JoinHandle<Acquired> {
    let (d, space) = (h.d.clone(), app.space);
    tokio::spawn(async move { d.acquire(space, Request::held()).await })
}

fn claims(places: &Places) -> Vec<(ClaimReason, Claimed)> {
    places
        .asked()
        .into_iter()
        .filter_map(|asked| match asked {
            Asked::Claim { reason, answer, .. } => Some((reason, answer)),
            _ => None,
        })
        .collect()
}

fn count(places: &Places, what: impl Fn(&Asked) -> bool) -> usize {
    places.asked().iter().filter(|asked| what(asked)).count()
}

fn given_back(places: &Places) -> usize {
    count(places, |asked| matches!(asked, Asked::GiveBack { .. }))
}

fn limits(max: u32, min: u32) -> PlaceLimits {
    PlaceLimits {
        max,
        min,
        one: false,
    }
}

/// With no `Placement` the dispatcher decides alone: nothing is asked.
#[tokio::test]
async fn without_a_placement_no_place_is_asked_for() {
    let places = Places::default();
    let h = Hub::new();
    let app = service(4);
    let instance = deployed(&h, &app, "h1").await;
    let lease = h.lease(app.space, Request::held()).await;
    drop(lease);
    h.d.stop_instance(app.space, &instance).unwrap();
    h.settle().await;
    assert_eq!(h.d.compare_places().await.unwrap().stopped, Vec::new());
    assert_eq!(h.d.below_minimum(app.space, 0, 1), Noted::Waits);
    h.run(secs(3)).await;
    // The Hub's own places: no instance holds or asks for one. (The
    // store's double is joined to no Hub here, so it could not have been
    // asked either way.)
    assert_eq!(h.d.places_held(app.space), 0);
    assert_eq!(places.asked(), Vec::new());
    assert_eq!(h.starts(), 1);
}

/// A start asks for its place first: the backend is asked only for an
/// instance that has one.
#[tokio::test]
async fn a_start_asks_for_its_place_before_the_backend_is_asked() {
    let places = Places::default();
    let h = Hub::new();
    let node = h.join(&places, None);
    let app = service(4);
    deployed(&h, &app, "h1").await;
    // A change's instance is a candidate (C126(2)).
    assert_eq!(
        claims(&places),
        vec![(ClaimReason::Candidate, Claimed::Yes)]
    );
    assert_eq!(*node.seen.lock().unwrap(), vec![0]);
    assert_eq!(h.starts(), 1);
    assert_eq!(places.of(&node.id, app.space), 1);
    assert_eq!(h.events.count("instance.starting"), 1);
    // Demand beyond the one instance asks as demand.
    let first = h.lease(app.space, Request::held()).await;
    let second = asking(&h, &app);
    h.run(secs(2)).await;
    assert!(matches!(second.await.unwrap(), Acquired::Granted(_)));
    assert_eq!(
        claims(&places),
        vec![
            (ClaimReason::Candidate, Claimed::Yes),
            (ClaimReason::Demand, Claimed::Yes)
        ]
    );
    assert_eq!(*node.seen.lock().unwrap(), vec![0, 1]);
    assert_eq!(places.of(&node.id, app.space), 2);
    drop(first);
}

/// `Full` starts nothing, gives the budget's room back and counts no
/// crash; those who wait get the "at capacity" answer.
#[tokio::test]
async fn a_full_space_starts_nothing_and_counts_no_crash() {
    let places = Places::default();
    let h = Hub::new();
    let node = h.join(&places, None);
    let app = service(2);
    // Another node has the two instances the space may have.
    let other = places.node(std::sync::Arc::new(|| 0));
    for _ in 0..2 {
        let answer = other
            .claim(
                app.space,
                app.version,
                0,
                limits(2, 0),
                ClaimReason::Demand,
                None,
            )
            .await
            .unwrap();
        assert_eq!(answer, Claimed::Yes);
    }
    wanted(&h, &app, "h1").await;
    let waiting = asking(&h, &app);
    h.run(secs(10)).await;
    let Acquired::AtCapacity(refusal) = waiting.await.unwrap() else {
        panic!("the request was not refused");
    };
    assert_eq!(refusal.code, ErrorCode::NodeAtCapacity);
    assert_eq!(h.starts(), 0, "the backend was asked");
    assert_eq!(h.d.host_instances(), 0, "the budget's room is kept");
    assert_eq!(h.events.count("instance.starting"), 0);
    assert_eq!(h.events.count("instance.crashed"), 0);
    assert_eq!(h.events.count("space.crash_loop"), 0);
    assert_eq!(h.live(app.space), Vec::new());
    assert_ne!(h.d.status(app.space).unwrap().state, SpaceState::CrashLoop);
    assert_eq!(places.of(&node.id, app.space), 0);
    assert!(
        claims(&places)
            .iter()
            .skip(2)
            .all(|claim| *claim == (ClaimReason::Demand, Claimed::Full))
    );
    // It is asked again while someone waits, and not at every pass.
    let asked = claims(&places).len() - 2;
    assert!((1..=3).contains(&asked), "{asked} claims in two seconds");

    // A place comes free: the next request gets its instance.
    other
        .give_back(app.space, app.version, 0, None)
        .await
        .unwrap();
    let waiting = asking(&h, &app);
    h.run(secs(4)).await;
    assert!(matches!(waiting.await.unwrap(), Acquired::Granted(_)));
    assert_eq!(h.starts(), 1);
    assert_eq!(places.of(&node.id, app.space), 1);
    assert_eq!(places.peak(app.space), 2);
}

/// A start that fails, a stop, a crash and a lost instance each give
/// the place back once.
#[tokio::test]
async fn an_instance_that_ends_gives_its_place_back_once() {
    for end in ["start_fails", "stopped", "crashed", "lost"] {
        let places = Places::default();
        let h = Hub::new();
        let node = h.join(&places, None);
        let app = service(4);
        if end == "start_fails" {
            h.fake.push_behaviour(Behaviour::StartFails(Error::new(
                ErrorCode::StorageNoSpace,
                "the backend could not start it",
            )));
            let change = h.d.set_spec(app.space, app.spec("h1"), Gate::Deploy);
            h.run(secs(3)).await;
            assert!(change.wait().await.is_err());
        } else {
            let instance = deployed(&h, &app, "h1").await;
            assert_eq!(places.of(&node.id, app.space), 1);
            assert_eq!(given_back(&places), 0);
            let iref = InstanceRef::new(instance.clone());
            match end {
                "stopped" => h.d.stop_instance(app.space, &instance).unwrap(),
                "crashed" => assert!(h.fake.kill(&iref, 1)),
                _ => {
                    use openseat_exec::Backend;
                    h.fake.stop(&iref, Duration::ZERO).await.unwrap();
                }
            }
            h.run(secs(3)).await;
        }
        assert_eq!(h.live(app.space), Vec::new(), "{end}");
        assert_eq!(places.of(&node.id, app.space), 0, "{end}");
        assert_eq!(given_back(&places), 1, "{end}");
        assert_eq!(claims(&places).len(), 1, "{end}");
        h.run(secs(120)).await;
        assert_eq!(given_back(&places), 1, "{end}");
    }
}

/// Fifty requests at once at two dispatchers that share the places of a
/// space with `max_instances = 4`: never more than four instances.
/// `hashes` are the spec hashes of the two nodes.
async fn fifty_requests(hashes: [&'static str; 2]) {
    let places = Places::default();
    let app = service(4);
    let hubs = [Hub::new(), Hub::new()];
    let nodes = [
        hubs[0].join(&places, Some((&app, hashes[0]))),
        hubs[1].join(&places, Some((&app, hashes[1]))),
    ];
    for (h, hash) in hubs.iter().zip(hashes) {
        wanted(h, &app, hash).await;
    }
    let mut asked = Vec::new();
    for n in 0..50 {
        asked.push(asking(&hubs[n % 2], &app));
    }
    for _ in 0..8 {
        for h in &hubs {
            h.run(secs(1)).await;
            assert!(places.current(app.space) <= 4);
        }
    }
    let mut granted = Vec::new();
    for answer in asked {
        match answer.await.unwrap() {
            Acquired::Granted(lease) => granted.push(lease),
            Acquired::AtCapacity(_) => {}
            Acquired::Wait(_) => panic!("a held request does not get the page"),
        }
    }
    // Checked after every claim, by the places themselves.
    assert_eq!(places.peak(app.space), 4);
    assert_eq!(places.all(app.space), 4);
    assert_eq!(granted.len(), 4);
    let started: usize = hubs.iter().map(Hub::starts).sum();
    assert_eq!(started, 4);
    let held: u32 = nodes.iter().map(|n| places.of(&n.id, app.space)).sum();
    assert_eq!(held, 4);
    for h in &hubs {
        // No instance was taken for one of an earlier spec.
        assert_eq!(h.events.count("instance.draining"), 0);
        assert_eq!(h.events.count("instance.crashed"), 0);
        h.check(app.space);
    }
}

#[tokio::test]
async fn fifty_requests_at_two_nodes_never_pass_the_maximum_of_four() {
    fifty_requests(["h1", "h1"]).await;
}

/// The two nodes' specs hash differently, as with two releases or two
/// interpreter paths: what is current is the number, the same question
/// on every node.
#[tokio::test]
async fn two_specs_that_hash_differently_share_one_maximum() {
    fifty_requests(["h-of-one-node", "h-of-the-other"]).await;
}

/// A claim with a number behind the row's is refused as stale: the spec
/// is built again and the claim made with the new number. A spec with
/// the same hash and a new number moves the places and restarts nothing.
#[tokio::test]
async fn a_stale_number_is_asked_again_and_a_new_number_restarts_nothing() {
    let places = Places::default();
    let h = Hub::new();
    let app = service(4);
    let node = h.join(&places, Some((&app, "h1")));
    // The space's number moved on before this node asked.
    assert_eq!(places.raise(app.space), 1);
    wanted(&h, &app, "h1").await;
    let waiting = asking(&h, &app);
    h.run(secs(1)).await;
    let Acquired::Granted(lease) = waiting.await.unwrap() else {
        panic!("the request got no instance");
    };
    assert_eq!(
        claims(&places),
        vec![
            (ClaimReason::Demand, Claimed::Stale { wanted: 1 }),
            (ClaimReason::Demand, Claimed::Yes)
        ]
    );
    assert_eq!(h.starts(), 1);
    assert_eq!(places.current(app.space), 1);
    let instance = lease.instance_id().clone();
    drop(lease);

    // The number moves on again; the spec is the same.
    assert_eq!(places.raise(app.space), 2);
    assert_eq!(places.current(app.space), 0);
    let mut spec = app.spec("h1");
    spec.wanted = 2;
    h.d.set_spec(app.space, spec, Gate::ReadyFirst)
        .wait()
        .await
        .unwrap();
    h.run(secs(2)).await;
    assert_eq!(
        count(&places, |asked| *asked
            == Asked::Restamp {
                from: 1,
                to: 2,
                answer: true,
                left: 0
            }),
        1
    );
    assert_eq!(places.current(app.space), 1);
    assert_eq!(h.starts(), 1, "an instance was replaced");
    assert_eq!(
        h.in_state(app.space, InstanceState::Ready),
        vec![instance.clone()]
    );
    assert_eq!(h.events.count("instance.draining"), 0);
    // The instance gives back the place of the new number.
    h.d.stop_instance(app.space, &instance).unwrap();
    h.run(secs(2)).await;
    assert_eq!(places.all(app.space), 0);
    assert_eq!(places.of(&node.id, app.space), 0);
}

/// A number that could not be moved when the spec came is moved by the
/// next comparison, and nothing restarts.
#[tokio::test]
async fn a_number_that_could_not_be_moved_is_moved_by_the_comparison() {
    let places = Places::default();
    let h = Hub::new();
    let app = service(4);
    let node = h.join(&places, Some((&app, "h1")));
    wanted(&h, &app, "h1").await;
    let waiting = asking(&h, &app);
    h.run(secs(1)).await;
    let Acquired::Granted(lease) = waiting.await.unwrap() else {
        panic!("the request got no instance");
    };
    assert_eq!(places.current(app.space), 1);

    assert_eq!(places.raise(app.space), 1);
    places.answer(Answers::Fails);
    let mut spec = app.spec("h1");
    spec.wanted = 1;
    h.d.set_spec(app.space, spec, Gate::ReadyFirst)
        .wait()
        .await
        .unwrap();
    h.run(secs(2)).await;
    let moved = |places: &Places| {
        count(places, |asked| {
            matches!(asked, Asked::Restamp { from: 0, to: 1, .. })
        })
    };
    assert_eq!(moved(&places), 0);
    assert_eq!(places.current(app.space), 0);
    assert_eq!(places.all(app.space), 1);

    places.answer(Answers::Yes);
    let compared = h.d.compare_places().await.unwrap();
    assert_eq!(
        (compared.claimed, compared.stopped),
        (Vec::new(), Vec::new())
    );
    h.run(secs(2)).await;
    assert_eq!(moved(&places), 1);
    assert_eq!(places.current(app.space), 1);
    assert_eq!(places.of(&node.id, app.space), 1);
    assert_eq!(h.starts(), 1, "an instance was replaced");
    assert_eq!(h.events.count("instance.draining"), 0);
    drop(lease);
}

/// An idle instance drains only after the question was answered yes; a
/// refusal keeps it and is not asked again at every pass.
#[tokio::test]
async fn an_idle_instance_is_stopped_only_when_the_minimum_allows() {
    let places = Places::default();
    let h = Hub::new();
    let node = h.join(&places, None);
    let app = service(4).tune(|s| {
        s.capacity.min_instances = Some(1);
        s.capacity.idle_timeout = Some(units::Duration::from_secs(10));
    });
    let instance = deployed(&h, &app, "h1").await;
    assert_eq!(places.minimum(app.space), 1);
    let shrinks = |answer: bool| {
        count(
            &places,
            |asked| matches!(asked, Asked::Shrink { answer: a, .. } if *a == answer),
        )
    };
    h.run(secs(9)).await;
    assert_eq!(
        shrinks(false) + shrinks(true),
        0,
        "asked before it was idle"
    );
    h.run(secs(3)).await;
    // The one instance is the space's minimum: it stays.
    assert_eq!(shrinks(false), 1);
    assert_eq!(
        h.in_state(app.space, InstanceState::Ready),
        vec![instance.clone()]
    );
    h.run(secs(50)).await;
    assert_eq!(shrinks(false), 1, "asked again within a minute");
    assert_eq!(
        h.in_state(app.space, InstanceState::Ready),
        vec![instance.clone()]
    );
    assert_eq!(h.events.count("instance.draining"), 0);
    h.run(secs(15)).await;
    assert_eq!(shrinks(false), 2);

    // Another node has an instance of the space now: this one may go.
    let other = places.node(std::sync::Arc::new(|| 0));
    let answer = other
        .claim(
            app.space,
            app.version,
            0,
            limits(4, 1),
            ClaimReason::Demand,
            None,
        )
        .await
        .unwrap();
    assert_eq!(answer, Claimed::Yes);
    h.run(secs(70)).await;
    assert_eq!(shrinks(true), 1);
    assert_eq!(
        h.events.last_cause("instance.draining").as_deref(),
        Some("idle")
    );
    assert_eq!(h.live(app.space), Vec::new());
    assert_eq!(places.of(&node.id, app.space), 0);
    assert_eq!(places.current(app.space), 1);
    assert_eq!(
        given_back(&places),
        0,
        "the place was given up by the answer"
    );
}

/// Told that a space is one short of its minimum, the dispatcher waits
/// and then asks; at its host limit it does not ask; a second dispatcher
/// told the same finds the place taken.
#[tokio::test]
async fn a_space_below_its_minimum_gets_an_instance_after_the_wait() {
    let places = Places::default();
    let app = service(4).tune(|s| s.capacity.min_instances = Some(1));
    let other_app = service(4);
    let minimum = |places: &Places| {
        claims(places)
            .into_iter()
            .filter(|(reason, _)| *reason == ClaimReason::Minimum)
            .collect::<Vec<_>>()
    };

    // A node at its host limit.
    let limited = DispatchOptions {
        host_instances: 1,
        ..DispatchOptions::default()
    };
    let full = Hub::with(limited);
    full.join(&places, None);
    deployed(&full, &other_app, "h1").await;
    wanted(&full, &app, "h1").await;
    assert_eq!(places.minimum(app.space), 1, "the minimum was declared");
    assert_eq!(full.d.below_minimum(app.space, 0, 1), Noted::Waits);
    full.run(secs(5)).await;
    assert_eq!(minimum(&places), Vec::new(), "a node without room asked");
    assert_eq!(full.starts(), 1);

    // A node with one instance of another space, and room.
    let h = Hub::new();
    let node = h.join(&places, None);
    assert_eq!(h.d.below_minimum(app.space, 0, 1), Noted::NoSpec);
    deployed(&h, &other_app, "h2").await;
    wanted(&h, &app, "h1").await;
    assert_eq!(h.d.below_minimum(app.space, 7, 1), Noted::Stale);
    assert_eq!(h.d.below_minimum(app.space, 0, 1), Noted::Waits);
    h.settle().await;
    // The instance it has is of another space and costs no wait (C131(4));
    // there is up to half a second of random wait.
    assert_eq!(minimum(&places), Vec::new(), "asked before the wait");
    // Told again meanwhile: the wait is not begun anew.
    assert_eq!(h.d.below_minimum(app.space, 0, 1), Noted::Waits);
    h.advance(Duration::from_millis(600)).await;
    assert_eq!(minimum(&places), vec![(ClaimReason::Minimum, Claimed::Yes)]);
    h.run(secs(2)).await;
    assert_eq!(h.in_state(app.space, InstanceState::Ready).len(), 1);
    assert_eq!(places.of(&node.id, app.space), 1);

    // A second node was told the same, and comes later.
    let late = Hub::new();
    let late_node = late.join(&places, None);
    wanted(&late, &app, "h1").await;
    assert_eq!(late.d.below_minimum(app.space, 0, 1), Noted::Waits);
    late.run(secs(3)).await;
    assert_eq!(
        minimum(&places),
        vec![
            (ClaimReason::Minimum, Claimed::Yes),
            (ClaimReason::Minimum, Claimed::Full)
        ]
    );
    assert_eq!(late.starts(), 0);
    assert_eq!(places.of(&late_node.id, app.space), 0);
    assert_eq!(late.events.count("instance.crashed"), 0);
    // The refusal is no host without room: demand is served at once.
    let waiting = asking(&late, &app);
    late.run(secs(1)).await;
    assert!(matches!(waiting.await.unwrap(), Acquired::Granted(_)));
}

/// [C166] The nodes' polls are not aligned, and a space below its
/// minimum is spread one place per node: the node that was told first
/// does not take a second while another that has the spec holds none,
/// until the space has been short for 30 seconds.
#[tokio::test]
async fn a_minimum_is_spread_over_nodes_whose_polls_are_not_aligned() {
    let places = Places::default();
    let app = service(4).tune(|s| s.capacity.min_instances = Some(3));
    let first = Hub::new();
    let second = Hub::new();
    let third = Hub::new();
    let nodes = [
        first.join(&places, None),
        second.join(&places, None),
        third.join(&places, None),
    ];
    for hub in [&first, &second, &third] {
        wanted(hub, &app, "h1").await;
    }
    assert_eq!(places.minimum(app.space), 3);
    // One poll of a node: told, and its wait is over.
    let poll = |hub: &Hub| {
        let missing = 3_u32.saturating_sub(places.current(app.space)).max(1);
        assert_eq!(hub.d.below_minimum(app.space, 0, missing), Noted::Waits);
    };
    let minimum = |places: &Places| {
        claims(places)
            .into_iter()
            .filter(|(reason, _)| *reason == ClaimReason::Minimum)
            .map(|(_, answer)| answer)
            .collect::<Vec<_>>()
    };

    // The first node's poll comes, it takes a place; its next poll, five
    // seconds later, finds two missing and the others not yet asked.
    poll(&first);
    first.advance(Duration::from_millis(600)).await;
    assert_eq!(minimum(&places), vec![Claimed::Yes]);
    first.run(secs(5)).await;
    poll(&first);
    first.advance(Duration::from_millis(1200)).await;
    assert_eq!(minimum(&places), vec![Claimed::Yes, Claimed::Full]);
    assert_eq!(places.of(&nodes[0].id, app.space), 1);
    // The others' polls come a little later: each takes one.
    poll(&second);
    second.advance(Duration::from_millis(600)).await;
    poll(&third);
    third.advance(Duration::from_millis(600)).await;
    assert_eq!(
        minimum(&places),
        vec![Claimed::Yes, Claimed::Full, Claimed::Yes, Claimed::Yes]
    );
    for node in &nodes {
        assert_eq!(places.of(&node.id, app.space), 1);
    }
    assert_eq!(places.current(app.space), 3);
}

/// [C166] A node that cannot get the others to take their places
/// waits for them at most 30 seconds of the space being short; a break of
/// the polls longer than two of them starts the 30 seconds again.
#[tokio::test]
async fn a_node_that_holds_more_waits_thirty_seconds_for_the_others() {
    let places = Places::default();
    let app = service(4).tune(|s| s.capacity.min_instances = Some(3));
    let hub = Hub::new();
    let node = hub.join(&places, None);
    // Two more nodes of the cluster that never take a place.
    places.node(std::sync::Arc::new(|| 0));
    places.node(std::sync::Arc::new(|| 0));
    wanted(&hub, &app, "h1").await;
    let minimum = |places: &Places| {
        claims(places)
            .into_iter()
            .filter(|(reason, _)| *reason == ClaimReason::Minimum)
            .map(|(_, answer)| answer)
            .collect::<Vec<_>>()
    };
    // One poll, then five seconds on its clock.
    let poll = |missing: u32| {
        assert_eq!(hub.d.below_minimum(app.space, 0, missing), Noted::Waits);
    };
    let five = async {
        hub.advance(Duration::from_millis(1200)).await;
        hub.run(Duration::from_millis(3800)).await;
    };
    poll(3);
    five.await;
    assert_eq!(minimum(&places), vec![Claimed::Yes]);
    // Polls at 5, 10, ... 25 seconds: refused each time.
    for round in 1..=5 {
        poll(2);
        hub.advance(Duration::from_millis(1200)).await;
        hub.run(Duration::from_millis(3800)).await;
        assert_eq!(minimum(&places).len(), 1 + round, "round {round}");
        assert_eq!(places.of(&node.id, app.space), 1);
    }
    // No poll for 15 seconds: the node's count of the time starts again.
    hub.run(secs(15)).await;
    for round in 1..=6 {
        poll(2);
        hub.advance(Duration::from_millis(1200)).await;
        hub.run(Duration::from_millis(3800)).await;
        assert_eq!(
            places.of(&node.id, app.space),
            1,
            "after the break, {round}"
        );
    }
    // The poll 30 seconds after the first one since the break: any node
    // may claim.
    poll(2);
    hub.advance(Duration::from_millis(1200)).await;
    assert_eq!(places.of(&node.id, app.space), 2);
    assert_eq!(minimum(&places).last(), Some(&Claimed::Yes));
}

/// [C166] A space that is below its minimum again, a few seconds
/// after the minimum was met, is spread anew: the node's count of how
/// long it has been short is forgotten when its poll finds the minimum
/// met, and does not run on from the earlier shortage.
#[tokio::test]
async fn a_minimum_met_and_lost_again_is_spread_anew() {
    let places = Places::default();
    let app = service(4).tune(|s| s.capacity.min_instances = Some(3));
    let hub = Hub::new();
    let node = hub.join(&places, None);
    let second = places.node(std::sync::Arc::new(|| 0));
    let third = places.node(std::sync::Arc::new(|| 0));
    wanted(&hub, &app, "h1").await;
    let poll = |missing: u32| {
        assert_eq!(hub.d.below_minimum(app.space, 0, missing), Noted::Waits);
    };
    // The first poll takes a place; the next five are refused, as the
    // others hold none.
    poll(3);
    hub.advance(Duration::from_millis(1200)).await;
    hub.run(Duration::from_millis(3800)).await;
    assert_eq!(places.of(&node.id, app.space), 1);
    for _ in 0..5 {
        poll(2);
        hub.advance(Duration::from_millis(1200)).await;
        hub.run(Duration::from_millis(3800)).await;
    }
    assert_eq!(places.of(&node.id, app.space), 1);
    // The others take theirs: the minimum is met, and the next poll of
    // this node does not find the space short.
    for other in [&second, &third] {
        let answer = other
            .claim_after(
                app.space,
                app.version,
                0,
                limits(4, 3),
                ClaimReason::Minimum,
                None,
                0,
            )
            .await
            .unwrap();
        assert_eq!(answer, Claimed::Yes);
    }
    hub.d.minimum_met_except(&[]);
    hub.run(secs(3)).await;
    // One of them is lost, a few seconds later: the node holds more than
    // the member that lost its place, and waits again.
    places.clean(&second.id);
    poll(1);
    hub.advance(Duration::from_millis(1200)).await;
    assert_eq!(places.of(&node.id, app.space), 1);
    assert_eq!(
        claims(&places)
            .into_iter()
            .rfind(|(reason, _)| *reason == ClaimReason::Minimum)
            .map(|(_, answer)| answer),
        Some(Claimed::Full)
    );
}

/// The comparison subtracts what the node holds and does not run, and
/// adds nothing.
#[tokio::test]
async fn the_comparison_subtracts_what_does_not_run() {
    let places = Places::default();
    let h = Hub::new();
    let node = h.join(&places, None);
    let app = service(4);
    let instance = deployed(&h, &app, "h1").await;
    // A place that was given after the dispatcher stopped waiting for
    // the answer: nothing runs for it.
    let answer = node
        .claim(
            app.space,
            app.version,
            0,
            limits(4, 0),
            ClaimReason::Demand,
            None,
        )
        .await
        .unwrap();
    assert_eq!(answer, Claimed::Yes);
    assert_eq!(places.of(&node.id, app.space), 2);
    let compared = h.d.compare_places().await.unwrap();
    assert_eq!(
        (compared.claimed, compared.stopped),
        (Vec::new(), Vec::new())
    );
    assert_eq!(places.of(&node.id, app.space), 1);
    assert_eq!(
        h.in_state(app.space, InstanceState::Ready),
        vec![instance.clone()]
    );

    // An instance killed behind the dispatcher: its place is gone at the
    // next comparison at the latest.
    assert!(h.fake.kill(&InstanceRef::new(instance), 1));
    h.run(secs(2)).await;
    h.d.compare_places().await.unwrap();
    assert_eq!(places.of(&node.id, app.space), 0);
    assert_eq!(places.all(app.space), 0);

    // While the places do not answer, the comparison says so and
    // changes nothing.
    places.answer(Answers::Fails);
    assert!(h.d.compare_places().await.is_err());
}

/// A node that was declared gone and joins again asks for a place for
/// each instance it runs, the oldest first. With room for two of three,
/// the newest is stopped, and `space.over_limit` is recorded.
#[tokio::test]
async fn a_rejoin_keeps_what_has_room_and_stops_the_newest() {
    let places = Places::default();
    let h = Hub::new();
    let node = h.join(&places, None);
    let app = service(4);
    wanted(&h, &app, "h1").await;
    let mut leases = Vec::new();
    let mut order = Vec::new();
    for _ in 0..3 {
        let waiting = asking(&h, &app);
        h.run(secs(2)).await;
        let Acquired::Granted(lease) = waiting.await.unwrap() else {
            panic!("the request got no instance");
        };
        order.push(lease.instance_id().clone());
        leases.push(lease);
    }
    assert_eq!(places.of(&node.id, app.space), 3);
    // Declared gone and cleaned while it was cut off; another node
    // started two instances meanwhile.
    places.clean(&node.id);
    let other = places.node(std::sync::Arc::new(|| 0));
    for _ in 0..2 {
        other
            .claim(
                app.space,
                app.version,
                0,
                limits(4, 0),
                ClaimReason::Demand,
                None,
            )
            .await
            .unwrap();
    }
    let compared = h.d.compare_places().await.unwrap();
    h.settle().await;
    assert_eq!(compared.claimed, order[..2].to_vec());
    assert_eq!(compared.stopped, order[2..].to_vec());
    assert_eq!(places.of(&node.id, app.space), 2);
    assert_eq!(places.current(app.space), 4);
    let over = h.events.of("space.over_limit");
    assert_eq!(over.len(), 1);
    assert_eq!(over[0].detail["instances"][0], order[2].as_str());
    assert_eq!(
        h.events.last_cause("instance.stopping").as_deref(),
        Some("over_limit")
    );
    h.run(secs(3)).await;
    assert_eq!(h.in_state(app.space, InstanceState::Ready).len(), 2);
    assert_eq!(h.live(app.space).len(), 2);
    // The stopped one had no place to give back.
    assert_eq!(places.of(&node.id, app.space), 2);
    assert_eq!(places.current(app.space), 4);
    // The next comparison finds nothing to do.
    let again = h.d.compare_places().await.unwrap();
    assert_eq!((again.claimed, again.stopped), (Vec::new(), Vec::new()));
    drop(leases);
}

/// An instance another member started, as this node's backend lists it
/// once the cleaning of that member gave its row to this node (6.3-A).
fn given(h: &Hub, app: &App, hash: &str, started_at: i64) -> InstanceId {
    let instance = InstanceRef::new(InstanceId::new());
    h.fake.insert_existing(
        &instance,
        Some(openseat_types::spec::InstanceMetadata {
            instance_id: instance.instance_id.clone(),
            space_id: app.space,
            version_id: app.version,
            spec_hash: hash.to_owned(),
            started_at,
            user_id: None,
        }),
    );
    instance.instance_id
}

/// [6.3-A, C34] The instances a gone member left, given to this node by
/// the cleaning while the node runs, are adopted and then kept or stopped
/// by placement, as a rejoin's are: the space's newest instances ask for
/// the places its entry lacks, and with room for two of three the newest
/// is stopped with `space.over_limit`. The node's own instance serves on,
/// and an
/// instance of a space the node had not served is adopted with that
/// space's spec.
#[tokio::test]
async fn instances_given_to_a_running_node_are_kept_or_stopped_by_their_places() {
    let places = Places::default();
    let h = Hub::new();
    let node = h.join(&places, None);
    let app = service(2);
    wanted(&h, &app, "h1").await;
    let waiting = asking(&h, &app);
    h.run(secs(2)).await;
    let Acquired::Granted(lease) = waiting.await.unwrap() else {
        panic!("the request got no instance");
    };
    let own = lease.instance_id().clone();
    assert_eq!(places.of(&node.id, app.space), 1);
    // The gone member's two instances, and one of another space.
    // Started long before the node's own, and long after it: the
    // comparison takes the places of the newest away first (5.2c1).
    let older = given(&h, &app, "h1", 1);
    let newer = given(&h, &app, "h1", i64::MAX / 2);
    let elsewhere = service(2);
    let lone = given(&h, &elsewhere, "e1", 1_700_000_000_000);
    // Listed too, and not given: an instance of this node that it removed
    // while its pod ends, or one a start makes now. It is not adopted.
    let stray = given(&h, &app, "h1", 5);
    let backend = app.spec("h1").backend.clone();
    let ids: HashSet<InstanceId> = [&older, &newer, &lone].into_iter().cloned().collect();
    let report =
        h.d.adopt_given(
            std::slice::from_ref(&backend),
            vec![
                (app.space, app.spec("h1")),
                (elsewhere.space, elsewhere.spec("e1")),
            ],
            &ids,
        )
        .await;
    h.settle().await;
    let mut adopted = [report.ready.clone(), report.starting.clone()].concat();
    adopted.sort();
    let mut expected = vec![older.clone(), newer.clone(), lone.clone()];
    expected.sort();
    assert_eq!(adopted, expected, "{report:?}");
    assert!(!report.ready.contains(&own) && !report.starting.contains(&own));
    let compared = h.d.compare_places().await.unwrap();
    h.settle().await;
    // The places are counts: the two newest of the space ask (the node's
    // own and the newer given one), and the newest finds no room.
    let mut claimed = compared.claimed.clone();
    claimed.sort();
    let mut asked = vec![own.clone(), lone.clone()];
    asked.sort();
    assert_eq!(claimed, asked);
    assert_eq!(compared.stopped, vec![newer.clone()]);
    assert_eq!(places.of(&node.id, app.space), 2);
    assert_eq!(places.of(&node.id, elsewhere.space), 1);
    let over = h.events.of("space.over_limit");
    assert_eq!(over.len(), 1);
    assert_eq!(over[0].detail["instances"][0], newer.as_str());
    h.run(secs(3)).await;
    let live: Vec<InstanceId> = h.live(app.space).into_iter().map(|i| i.id).collect();
    assert!(live.contains(&own) && live.contains(&older) && !live.contains(&newer));
    assert!(!live.contains(&stray), "what was not given is not adopted");
    // Given again (a second cleaning's call): nothing is adopted twice.
    let again =
        h.d.adopt_given(&[backend], vec![(app.space, app.spec("h1"))], &ids)
            .await;
    assert!(again.ready.is_empty() && again.starting.is_empty() && again.stopped.is_empty());
    drop(lease);
}

/// Places that answer an error, or not at all, for 90 s: nothing starts,
/// nothing crashes, and open sessions are served.
#[tokio::test]
async fn while_the_places_do_not_answer_nothing_starts_and_sessions_are_served() {
    for silence in [Answers::Fails, Answers::Never] {
        let places = Places::default();
        let h = Hub::new();
        let node = h.join(&places, None);
        // The time an instance has to start is shorter than the time a
        // question may take: no time runs while the place is asked for.
        let app = App::session().tune(|s| {
            s.capacity.slots_per_instance = Some(1);
            s.capacity.max_instances = Some(4);
            s.capacity.startup_timeout = Some(units::Duration::from_secs(3));
        });
        deployed(&h, &app, "h1").await;
        let page = || {
            Request::page()
                .user(UserId::new())
                .content_session(ContentSessionId::new())
        };
        let mine = page();
        let first = h.lease(app.space, mine.clone()).await;
        let routing = first.routing_value().expect("a new session").to_owned();
        drop(first);
        let mine = mine.routing(routing);
        drop(h.lease(app.space, mine.clone()).await);

        places.answer(silence);
        // Someone else wants a session, for which an instance must start.
        let d = h.d.clone();
        let space = app.space;
        let other = page();
        for second in 0..90 {
            h.clock.advance(secs(1));
            h.d.poke_all();
            for _ in 0..200 {
                tokio::task::yield_now().await;
            }
            if second % 5 == 0 {
                let answer = d.acquire(space, other.clone()).await;
                assert!(!matches!(answer, Acquired::Granted(_)), "{silence:?}");
                // The open session is served all along.
                let served = d.acquire(space, mine.clone()).await;
                assert!(matches!(served, Acquired::Granted(_)), "{silence:?}");
            }
        }
        assert_eq!(h.starts(), 1, "{silence:?}");
        assert_eq!(h.events.count("instance.crashed"), 0, "{silence:?}");
        assert_eq!(h.events.count("space.crash_loop"), 0, "{silence:?}");
        assert_eq!(h.events.count("instance.starting"), 1, "{silence:?}");
        assert_eq!(h.in_state(app.space, InstanceState::Ready).len(), 1);
        // One question may be open at this moment, and it holds its room on
        // the host until it is answered or given up.
        let open = u64::from(silence == Answers::Never);
        assert!(
            (1..=1 + open).contains(&h.d.host_instances()),
            "{silence:?}"
        );
        assert_eq!(places.of(&node.id, app.space), 1);

        // They answer again: the instance starts.
        places.answer(Answers::Yes);
        let mut theirs = None;
        for _ in 0..10 {
            h.clock.advance(secs(1));
            h.d.poke_all();
            for _ in 0..200 {
                tokio::task::yield_now().await;
            }
            if theirs.is_none() {
                theirs = d.acquire(space, other.clone()).await.lease();
            }
        }
        h.settle().await;
        assert!(theirs.is_some(), "{silence:?}");
        assert_eq!(h.starts(), 2, "{silence:?}");
        assert_eq!(places.of(&node.id, app.space), 2);
    }
}

/// [C131(3)] A space that was told it is short, whose wait is over, and
/// that cannot start (here the gate of starts is shut, as it is when the
/// database is out of reach) does not ask to be woken every few
/// milliseconds: over ten seconds of the fake clock it makes few passes
/// and the nearest sleep it holds is not a few milliseconds off.
#[tokio::test]
async fn a_space_that_is_told_it_is_short_and_cannot_start_does_not_wake_every_few_milliseconds() {
    let places = Places::default();
    let app = service(4).tune(|s| s.capacity.min_instances = Some(1));
    let h = Hub::new();
    h.join(&places, None);
    wanted(&h, &app, "h1").await;
    h.d.gate_starts(std::sync::Arc::new(|| false));
    assert_eq!(h.d.below_minimum(app.space, 0, 1), Noted::Waits);
    // The wait before the start is over after a second at most.
    h.advance(Duration::from_millis(1_100)).await;
    let before = h.d.passes_of(app.space);
    // Time as a running Hub sees it: the clock moves a few milliseconds at
    // a time, and each sleep that is over wakes its space.
    for _ in 0..1_000 {
        h.clock.advance(Duration::from_millis(10));
        tokio::task::yield_now().await;
    }
    h.settle().await;
    let passes = h.d.passes_of(app.space) - before;
    assert!(
        passes <= 20,
        "{passes} passes in ten seconds of a space that can do nothing"
    );
}

/// [C131(1)] An idle instance whose scaling down is being asked about
/// goes on taking work. A visitor who arrives while the question is open is
/// served by it; when the answer comes it says yes, the instance is no
/// longer idle, so it is kept and its place, which the store freed, is
/// asked for again. It is not drained under the visitor.
#[tokio::test]
async fn an_idle_instance_takes_work_while_its_scaling_down_is_asked_about() {
    let places = Places::default();
    let h = Hub::new();
    let node = h.join(&places, None);
    let app = service(4).tune(|s| {
        s.capacity.min_instances = Some(1);
        s.capacity.idle_timeout = Some(units::Duration::from_secs(10));
    });
    let instance = deployed(&h, &app, "h1").await;
    // Another node has an instance of the space, so the answer will be
    // yes: this one may go.
    let other = places.node(std::sync::Arc::new(|| 0));
    assert_eq!(
        other
            .claim(
                app.space,
                app.version,
                0,
                limits(4, 1),
                ClaimReason::Demand,
                None
            )
            .await
            .unwrap(),
        Claimed::Yes
    );
    h.run(secs(9)).await;
    // The question that comes at ten seconds is held. While it is open
    // nothing settles, so time is moved by hand.
    places.answer(Answers::Held);
    let tick = |h: &Hub| {
        h.clock.advance(secs(1));
        h.d.poke_all();
    };
    let spin = || async {
        for _ in 0..200 {
            tokio::task::yield_now().await;
        }
    };
    for _ in 0..2 {
        tick(&h);
        spin().await;
    }
    assert!(!h.d.is_quiet(), "the question was not asked");
    let waiting = asking(&h, &app);
    spin().await;
    assert!(
        waiting.is_finished(),
        "the visitor was not served by the idle instance"
    );
    let lease = match waiting.await.unwrap() {
        Acquired::Granted(lease) => lease,
        _ => panic!("the visitor was not granted"),
    };
    // The answer comes: yes. The visitor holds the instance.
    places.release();
    spin().await;
    tick(&h);
    spin().await;
    assert_eq!(
        h.events.count("instance.draining"),
        0,
        "drained under a visitor"
    );
    assert_eq!(h.in_state(app.space, InstanceState::Ready), vec![instance]);
    assert_eq!(h.starts(), 1);
    assert_eq!(
        places.of(&node.id, app.space),
        1,
        "its place was not asked for again"
    );
    drop(lease);
}

/// The set-up of the tests of a place that is asked for again: the idle
/// instance is asked about while a visitor takes it, and its question,
/// which is not answered yet, is answered yes when the places are
/// released, while `claims` say what happens to the claim that follows.
async fn asked_about_with_a_visitor(claims: Claims) -> (Places, Hub, NodePlaces, App, InstanceId) {
    let places = Places::default();
    let h = Hub::new();
    let node = h.join(&places, None);
    let app = service(4).tune(|s| {
        s.capacity.min_instances = Some(1);
        s.capacity.idle_timeout = Some(units::Duration::from_secs(10));
    });
    let instance = deployed(&h, &app, "h1").await;
    let other = places.node(std::sync::Arc::new(|| 0));
    other
        .claim(
            app.space,
            app.version,
            0,
            limits(4, 1),
            ClaimReason::Demand,
            None,
        )
        .await
        .unwrap();
    h.run(secs(9)).await;
    places.answer(Answers::Held);
    places.claims(claims);
    for _ in 0..2 {
        h.clock.advance(secs(1));
        h.d.poke_all();
        spin().await;
    }
    let waiting = asking(&h, &app);
    spin().await;
    let Acquired::Granted(lease) = waiting.await.unwrap() else {
        panic!("the visitor was not granted");
    };
    std::mem::forget(lease);
    (places, h, node, app, instance)
}

/// [`asked_about_with_a_visitor`], and the question is answered.
async fn kept_by_a_visitor_then(claims: Claims) -> (Places, Hub, NodePlaces, App, InstanceId) {
    let (places, h, node, app, instance) = asked_about_with_a_visitor(claims).await;
    places.release();
    spin().await;
    h.clock.advance(secs(1));
    h.d.poke_all();
    spin().await;
    (places, h, node, app, instance)
}

/// Lets every task go as far as it can, with the clock still.
async fn spin() {
    for _ in 0..200 {
        tokio::task::yield_now().await;
    }
}

/// [C75, C95] While claims are paused, as at a rejoin, the comparison
/// claims no place for an instance from before it: neither for one whose
/// place the store dropped with the earlier member, nor for one without a
/// place. The first comparison after the pause does, also when the task
/// that held the pause was aborted.
#[tokio::test]
async fn the_comparison_claims_nothing_while_claims_are_paused() {
    let places = Places::default();
    let h = Hub::new();
    let node = h.join(&places, None);
    let app = service(4);
    let instance = deployed(&h, &app, "h1").await;
    places.clean(&node.id);
    let before = claims(&places).len();

    let paused = h.d.pause_claims().await;
    let second = h.d.pause_claims().await;
    let report = h.d.compare_places().await.unwrap();
    assert_eq!((report.claimed, report.stopped), (Vec::new(), Vec::new()));
    assert_eq!(claims(&places).len(), before, "a place was claimed");
    assert_eq!(places.of(&node.id, app.space), 0);
    // It still waits for the other pause.
    drop(paused);
    let report = h.d.compare_places().await.unwrap();
    assert_eq!(report.claimed, Vec::new());
    let holding = tokio::spawn(async move {
        let _paused = second;
        std::future::pending::<()>().await;
    });
    spin().await;
    holding.abort();
    assert!(holding.await.unwrap_err().is_cancelled());

    let report = h.d.compare_places().await.unwrap();
    assert_eq!(report.claimed, vec![instance.clone()]);
    assert_eq!(places.of(&node.id, app.space), 1);
    assert_eq!(h.in_state(app.space, InstanceState::Ready), vec![instance]);
}

/// The pause waits for the call of the placement that is under way, so
/// that none ends as the new member's, and a comparison that had begun
/// claims nothing more.
#[tokio::test]
async fn a_pause_of_the_claims_waits_for_the_calls_under_way() {
    let places = Places::default();
    let h = Hub::new();
    let node = h.join(&places, None);
    let app = service(4);
    deployed(&h, &app, "h1").await;
    places.clean(&node.id);
    let before = claims(&places).len();
    places.answer(Answers::Held);
    let d = h.d.clone();
    let comparing = tokio::spawn(async move { d.compare_places().await });
    spin().await;
    let d = h.d.clone();
    let pausing = tokio::spawn(async move { d.pause_claims().await });
    spin().await;
    assert!(!pausing.is_finished(), "a call was under way");
    places.release();
    assert_eq!(comparing.await.unwrap().unwrap().claimed, Vec::new());
    let _paused = pausing.await.unwrap();
    assert_eq!(claims(&places).len(), before, "a place was claimed");
}

/// An instance that took work while the question whether it may be stopped
/// was open has given up its place and asks for it again (C143): not while
/// claims are paused. It runs on, and the comparison after the pause
/// claims for it.
#[tokio::test]
async fn an_instance_that_took_work_asks_for_no_place_while_claims_are_paused() {
    let (places, h, node, app, instance) = asked_about_with_a_visitor(Claims::ByTheRules).await;
    let before = claims(&places).len();
    let d = h.d.clone();
    let pausing = tokio::spawn(async move { d.pause_claims().await });
    spin().await;
    places.release();
    let paused = pausing.await.unwrap();
    h.clock.advance(secs(1));
    h.d.poke_all();
    h.settle().await;
    assert_eq!(claims(&places).len(), before, "a place was claimed");
    assert_eq!(places.of(&node.id, app.space), 0);
    assert_eq!(
        h.in_state(app.space, InstanceState::Ready),
        vec![instance.clone()]
    );
    drop(paused);
    let report = h.d.compare_places().await.unwrap();
    assert_eq!(report.claimed, vec![instance]);
    assert_eq!(places.of(&node.id, app.space), 1);
}

/// A start gets no place while claims are paused, whatever the gate of
/// the starts says, and gets one after it.
#[tokio::test]
async fn a_start_claims_nothing_while_claims_are_paused() {
    let places = Places::default();
    let h = Hub::new();
    let node = h.join(&places, None);
    let app = service(4);
    deployed(&h, &app, "h1").await;
    let _busy = h.lease(app.space, Request::held()).await;
    let before = claims(&places).len();
    let paused = h.d.pause_claims().await;
    let waiting = asking(&h, &app);
    h.run(secs(1)).await;
    assert_eq!(claims(&places).len(), before, "a start claimed a place");
    assert_eq!(h.starts(), 1);
    // The visitor is told as on a full host; the next one after the pause
    // gets an instance.
    h.run(secs(4)).await;
    assert!(!matches!(waiting.await.unwrap(), Acquired::Granted(_)));
    assert_eq!(claims(&places).len(), before, "a start claimed a place");
    drop(paused);
    let waiting = asking(&h, &app);
    h.run(secs(4)).await;
    assert!(matches!(waiting.await.unwrap(), Acquired::Granted(_)));
    assert_eq!(claims(&places).len(), before + 1);
    assert_eq!(places.of(&node.id, app.space), 2);
}

/// [C155(2)] An instance that runs without a place still counts for its
/// user in the comparison: the row of the user is not freed under it, and
/// another node cannot bind the user while it runs. Such an instance is
/// one adopted from an earlier spec, which has no place of its own.
#[tokio::test]
async fn the_comparison_keeps_the_row_of_a_user_whose_instance_runs_without_a_place() {
    let places = Places::default();
    let first = Hub::new();
    let app = per_user(4);
    wanted(&first, &app, "h1").await;
    let anna = Person::new("anna");
    let waiting = asking_for(&first, &app, &anna);
    first.run(secs(2)).await;
    let Acquired::Granted(lease) = waiting.await.unwrap() else {
        panic!("the user's instance was not started");
    };
    let instance = lease.instance_id().clone();
    drop(lease);
    first.d.shutdown();
    first.settle().await;
    first.clock.advance(secs(20));

    // A Hub that starts over the same backend, with a spec of its own: the
    // instance is of an earlier one, and has no place. The store has the
    // row of the user from before.
    let h = Hub::over(
        first.backend.clone(),
        first.clock.clone(),
        openseat_dispatch::DispatchOptions::default(),
    );
    let node = h.join(&places, None);
    assert_eq!(
        node.claim(
            app.space,
            app.version,
            0,
            limits(4, 0),
            ClaimReason::Demand,
            Some(anna.user)
        )
        .await
        .unwrap(),
        Claimed::Yes
    );
    h.d.adopt(vec![(app.space, app.spec("h2"))]).await.unwrap();
    h.settle().await;
    assert!(
        h.instances(app.space).iter().any(|i| i.id == instance),
        "the earlier instance was adopted"
    );
    // The next claim is not answered, so only the comparison acts.
    places.claims(Claims::Fail);
    h.d.compare_places().await.unwrap();
    assert_eq!(
        places.bound_of(app.space, anna.user),
        Some(node.id.clone()),
        "the row of the user was freed under a running instance"
    );
}

/// [C155(3)] An instance started for a user is never asked about: the
/// question whether an idle instance may be stopped, and the reclaim that
/// can answer stale after it, are made for instances of the scaler, which
/// are of no user. An idle instance of a user ends with its place and its
/// row given back together.
#[tokio::test]
async fn an_idle_instance_of_a_user_is_not_asked_about_and_frees_its_row_with_its_place() {
    let places = Places::default();
    let h = Hub::new();
    let node = h.join(&places, None);
    let app = per_user(4);
    wanted(&h, &app, "h1").await;
    let anna = Person::new("anna");
    let waiting = asking_for(&h, &app, &anna);
    h.run(secs(2)).await;
    let Acquired::Granted(lease) = waiting.await.unwrap() else {
        panic!("the user's instance was not started");
    };
    drop(lease);
    h.run(secs(30)).await;
    assert_eq!(
        count(&places, |asked| matches!(asked, Asked::Shrink { .. })),
        0
    );
    assert_eq!(places.of(&node.id, app.space), 0);
    assert_eq!(places.bound_of(app.space, anna.user), None);
}

/// [C139(2)] The claim that asks again for the place of an instance that
/// took work is refused: the maximum is the cluster's, so the instance is
/// stopped, with the cause `over_limit` and the event `space.over_limit`.
#[tokio::test]
async fn an_instance_whose_place_is_refused_again_is_stopped() {
    let (places, h, node, app, instance) = kept_by_a_visitor_then(Claims::Full).await;
    h.settle().await;
    let over = h.events.of("space.over_limit");
    assert_eq!(over.len(), 1, "{:?}", h.events.of("instance.stopping"));
    assert_eq!(over[0].detail["instances"][0], instance.as_str());
    assert_eq!(
        h.events.last_cause("instance.stopping").as_deref(),
        Some("over_limit")
    );
    assert_eq!(places.of(&node.id, app.space), 0, "it holds no place");
}

/// [C139(2)] The claim gets no answer: the instance runs on without a
/// place, and the next comparison asks for one again.
#[tokio::test]
async fn an_instance_whose_claim_got_no_answer_asks_again_at_the_next_comparison() {
    let (places, h, node, app, instance) = kept_by_a_visitor_then(Claims::Fail).await;
    assert_eq!(
        h.in_state(app.space, InstanceState::Ready),
        vec![instance.clone()]
    );
    assert_eq!(places.of(&node.id, app.space), 0);
    places.claims(Claims::ByTheRules);
    let compared = h.d.compare_places().await.unwrap();
    assert_eq!(compared.claimed, vec![instance]);
    assert_eq!(places.of(&node.id, app.space), 1);
    assert_eq!(h.events.count("space.over_limit"), 0);
}

/// [C131(2)] The place of an instance that ended counts as given up and
/// not yet given back from the moment it is queued until the store has
/// answered, so that a comparison in between counts it as running and does
/// not take it off a second time.
#[tokio::test]
async fn a_place_given_up_and_not_yet_given_back_is_counted_until_the_store_answers() {
    let places = Places::default();
    let h = Hub::new();
    let node = h.join(&places, None);
    let app = service(4);
    let instance = deployed(&h, &app, "h1").await;
    assert_eq!(places.of(&node.id, app.space), 1);
    assert_eq!(h.d.backs_owed(app.space), 0);
    // The store does not answer the give-back for a while.
    places.answer(Answers::Held);
    h.d.stop_instance(app.space, &instance).unwrap();
    for _ in 0..200 {
        tokio::task::yield_now().await;
    }
    assert_eq!(h.d.backs_owed(app.space), 1, "the give-back is not counted");
    places.release();
    for _ in 0..200 {
        tokio::task::yield_now().await;
    }
    h.run(secs(2)).await;
    assert_eq!(places.of(&node.id, app.space), 0);
    assert_eq!(h.d.backs_owed(app.space), 0, "it counts after the answer");
}

/// A signed-in person with one browser.
struct Person {
    user: UserId,
    name: &'static str,
}

impl Person {
    fn new(name: &'static str) -> Self {
        Self {
            user: UserId::new(),
            name,
        }
    }

    fn known(&self, mut request: Request) -> Request {
        request.user = Some(self.user);
        request.user_name = Some(self.name.to_owned());
        request.content_session = Some(ContentSessionId::new());
        request
    }

    fn held(&self) -> Request {
        self.known(Request::held())
    }

    fn page(&self) -> Request {
        self.known(Request::page())
    }
}

/// An application with one instance per user, whose instances take one
/// request each, at most `max`.
fn per_user(max: u32) -> App {
    App::request().tune(|s| {
        s.session.identity = Some(Identity::Start);
        s.capacity.slots_per_instance = Some(1);
        s.capacity.max_instances = Some(max);
        s.capacity.idle_timeout = Some(units::Duration::from_secs(10));
        s.capacity.wait_timeout = Some(units::Duration::from_secs(2));
    })
}

/// A user's request that waits for its instance, in a task.
fn asking_for(h: &Hub, app: &App, person: &Person) -> JoinHandle<Acquired> {
    let (d, space, request) = (h.d.clone(), app.space, person.held());
    tokio::spawn(async move { d.acquire(space, request).await })
}

/// The users the give-backs were made for, in order.
fn given_back_for(places: &Places) -> Vec<Option<UserId>> {
    places
        .asked()
        .into_iter()
        .filter_map(|asked| match asked {
            Asked::GiveBack { user, .. } => Some(user),
            _ => None,
        })
        .collect()
}

/// The users the claims were made for, in order.
fn claimed_for(places: &Places) -> Vec<Option<UserId>> {
    places
        .asked()
        .into_iter()
        .filter_map(|asked| match asked {
            Asked::Claim { user, .. } => Some(user),
            _ => None,
        })
        .collect()
}

/// [5.2c2] The place of a user's own instance is claimed with that
/// user: their row among the nodes is bound with it, and freed when the
/// instance ends.
#[tokio::test]
async fn a_user_s_own_instance_binds_that_user_s_row_until_it_ends() {
    let places = Places::default();
    let h = Hub::new();
    let node = h.join(&places, None);
    let app = per_user(4);
    wanted(&h, &app, "h1").await;
    let anna = Person::new("anna");
    let waiting = asking_for(&h, &app, &anna);
    h.run(secs(2)).await;
    let Acquired::Granted(lease) = waiting.await.unwrap() else {
        panic!("the user's instance was not started");
    };
    let instance = lease.instance_id().clone();
    assert_eq!(places.bound_of(app.space, anna.user), Some(node.id.clone()));
    assert_eq!(places.of(&node.id, app.space), 1);
    assert_eq!(claimed_for(&places), vec![Some(anna.user)]);

    // It ends: the place is given back with the user, and the row is free.
    drop(lease);
    h.d.stop_instance(app.space, &instance).unwrap();
    h.run(secs(3)).await;
    assert_eq!(places.of(&node.id, app.space), 0);
    assert_eq!(given_back_for(&places), vec![Some(anna.user)]);
    assert_eq!(places.bound_of(app.space, anna.user), None);

    // The user may have an instance again.
    let waiting = asking_for(&h, &app, &anna);
    h.run(secs(2)).await;
    assert!(matches!(waiting.await.unwrap(), Acquired::Granted(_)));
    assert_eq!(places.bound_of(app.space, anna.user), Some(node.id.clone()));
}

/// [5.2c2] A user whose row names another node is told so with
/// `node.session_elsewhere`; nobody else is held up, and the row of the
/// other node is left alone.
#[tokio::test]
async fn a_user_whose_row_names_another_node_is_told_so_and_nobody_else_waits() {
    let places = Places::default();
    let h = Hub::new();
    let node = h.join(&places, None);
    let app = per_user(4);
    wanted(&h, &app, "h1").await;
    let other = places.node(std::sync::Arc::new(|| 0));
    let anna = Person::new("anna");
    let ben = Person::new("ben");
    places.bind(app.space, anna.user, &other.id);

    let waiting = asking_for(&h, &app, &anna);
    h.run(secs(2)).await;
    let Acquired::AtCapacity(refusal) = waiting.await.unwrap() else {
        panic!("the request was not refused");
    };
    assert_eq!(refusal.code, ErrorCode::NodeSessionElsewhere);
    assert_eq!(h.starts(), 0, "the backend was asked");
    assert_eq!(places.of(&node.id, app.space), 0);
    assert_eq!(
        places.bound_of(app.space, anna.user),
        Some(other.id.clone())
    );

    // Nobody else is held up: Ben is served at once.
    let waiting = asking_for(&h, &app, &ben);
    h.run(secs(2)).await;
    assert!(matches!(waiting.await.unwrap(), Acquired::Granted(_)));
    assert_eq!(places.bound_of(app.space, ben.user), Some(node.id.clone()));

    // A browser of Anna's on the starting page hears it at its next request.
    assert!(matches!(
        h.d.acquire(app.space, anna.page()).await,
        Acquired::Wait(_)
    ));
    h.settle().await;
    let Acquired::AtCapacity(refusal) = h.d.acquire(app.space, anna.page()).await else {
        panic!("the page was not refused");
    };
    assert_eq!(refusal.code, ErrorCode::NodeSessionElsewhere);
    assert_eq!(
        places.bound_of(app.space, anna.user),
        Some(other.id.clone())
    );
}

/// [5.2c2] A node that rejoins and finds the user's row on another node
/// stops its own instance of that user; the row of the other node is
/// left alone.
#[tokio::test]
async fn a_rejoin_that_finds_the_row_on_another_node_stops_its_own_instance() {
    let places = Places::default();
    let h = Hub::new();
    let node = h.join(&places, None);
    let app = per_user(4);
    wanted(&h, &app, "h1").await;
    let anna = Person::new("anna");
    let waiting = asking_for(&h, &app, &anna);
    h.run(secs(2)).await;
    let Acquired::Granted(lease) = waiting.await.unwrap() else {
        panic!("the user's instance was not started");
    };
    let instance = lease.instance_id().clone();
    assert_eq!(places.bound_of(app.space, anna.user), Some(node.id.clone()));

    // The node was declared gone and its places were cleaned; the user's
    // instance was started on another node meanwhile.
    places.clean(&node.id);
    let other = places.node(std::sync::Arc::new(|| 0));
    places.bind(app.space, anna.user, &other.id);
    let compared = h.d.compare_places().await.unwrap();
    h.settle().await;
    assert_eq!(compared.stopped, vec![instance.clone()]);
    let over = h.events.of("space.user_elsewhere");
    assert_eq!(over.len(), 1);
    assert_eq!(
        h.events.count("space.over_limit"),
        0,
        "[52c2 L6] not over the limit"
    );
    assert_eq!(over[0].detail["instances"][0], instance.as_str());
    assert_eq!(
        h.events.last_cause("instance.stopping").as_deref(),
        Some("session_elsewhere")
    );
    // The stopped instance had no place to give back, and the row of the
    // other node is left as it is.
    h.run(secs(3)).await;
    assert_eq!(h.live(app.space), Vec::new());
    assert_eq!(places.of(&node.id, app.space), 0);
    assert_eq!(given_back_for(&places), Vec::new());
    assert_eq!(
        places.bound_of(app.space, anna.user),
        Some(other.id.clone())
    );
    drop(lease);
}

/// [5.2c2, C131(6)] An instance stopped for the limit, whose place the
/// store took off, leaves no row of its user on the node: the next
/// comparison puts the row's count right, and the user may start again on
/// any node.
#[tokio::test]
async fn an_instance_stopped_for_the_limit_leaves_no_row_of_its_user() {
    let places = Places::default();
    let h = Hub::new();
    let node = h.join(&places, None);
    let app = per_user(4);
    wanted(&h, &app, "h1").await;
    let anna = Person::new("anna");
    let waiting = asking_for(&h, &app, &anna);
    h.run(secs(2)).await;
    let Acquired::Granted(lease) = waiting.await.unwrap() else {
        panic!("the user's instance was not started");
    };
    let instance = lease.instance_id().clone();

    // The store has no place for the instance any more, and no room for a
    // new claim; the row of the user is still the node's.
    places.clean(&node.id);
    places.bind(app.space, anna.user, &node.id);
    places.claims(Claims::Full);
    let compared = h.d.compare_places().await.unwrap();
    h.settle().await;
    assert_eq!(compared.stopped, vec![instance.clone()]);
    h.run(secs(3)).await;
    assert_eq!(h.live(app.space), Vec::new());
    assert_eq!(places.of(&node.id, app.space), 0);
    assert_eq!(given_back_for(&places), Vec::new());
    // The comparison after it lowers the row's count to what runs.
    places.claims(Claims::ByTheRules);
    h.d.compare_places().await.unwrap();
    assert_eq!(places.bound_of(app.space, anna.user), None);
    drop(lease);
}

/// [C143, L4] A comparison that waits for the place lock while a
/// scale-down question is answered asks for no second place for the
/// instance whose reclaim is queued.
#[tokio::test]
async fn a_comparison_while_a_reclaim_is_queued_asks_for_no_second_place() {
    let places = Places::default();
    let h = Hub::new();
    let node = h.join(&places, None);
    let app = service(4).tune(|s| {
        s.capacity.min_instances = Some(1);
        s.capacity.idle_timeout = Some(units::Duration::from_secs(10));
    });
    let instance = deployed(&h, &app, "h1").await;
    // Another node has an instance of the space, so the answer will be
    // yes: this one may go.
    let other = places.node(std::sync::Arc::new(|| 0));
    assert_eq!(
        other
            .claim(
                app.space,
                app.version,
                0,
                limits(4, 1),
                ClaimReason::Demand,
                None
            )
            .await
            .unwrap(),
        Claimed::Yes
    );
    h.run(secs(9)).await;
    // The question that comes at ten seconds is held. While it is open
    // nothing settles, so time is moved by hand.
    places.answer(Answers::Held);
    let spin = || async {
        for _ in 0..200 {
            tokio::task::yield_now().await;
        }
    };
    for _ in 0..2 {
        h.clock.advance(secs(1));
        h.d.poke_all();
        spin().await;
    }
    assert!(!h.d.is_quiet(), "the question was not asked");
    let waiting = asking(&h, &app);
    spin().await;
    let Acquired::Granted(lease) = waiting.await.unwrap() else {
        panic!("the visitor was not granted");
    };
    std::mem::forget(lease);
    // The claims made so far: the other node's one. This node may add
    // one only: the reclaim.
    let before = claims(&places).len();
    // The comparison waits for the place lock; then the question is
    // answered yes, and the reclaim is queued behind the comparison.
    let d = h.d.clone();
    let compared = tokio::spawn(async move { d.compare_places().await });
    spin().await;
    places.release();
    spin().await;
    h.clock.advance(secs(1));
    h.d.poke_all();
    let report = compared.await.unwrap().unwrap();
    h.settle().await;
    assert_eq!((report.claimed, report.stopped), (Vec::new(), Vec::new()));
    // One claim was made for the instance: the reclaim.
    let made = claims(&places);
    assert_eq!(made.len(), before + 1, "{made:?}");
    assert_eq!(made.last(), Some(&(ClaimReason::Demand, Claimed::Yes)));
    assert_eq!(places.of(&node.id, app.space), 1);
    assert_eq!(
        h.in_state(app.space, InstanceState::Ready),
        vec![instance],
        "the instance was not drained under its visitor"
    );
}

/// [C143, L5] A reclaim refused as stale is no refusal for want of room:
/// the instance keeps running without a place, and the next comparison
/// asks for one again.
#[tokio::test]
async fn a_reclaim_refused_as_stale_leaves_the_instance_running() {
    let (places, h, node, app, instance) = kept_by_a_visitor_then(Claims::Stale).await;
    h.settle().await;
    assert_eq!(
        h.in_state(app.space, InstanceState::Ready),
        vec![instance.clone()]
    );
    assert_eq!(places.of(&node.id, app.space), 0);
    assert_eq!(h.events.count("space.over_limit"), 0);
    assert_eq!(h.events.count("instance.stopping"), 0);
    places.claims(Claims::ByTheRules);
    let compared = h.d.compare_places().await.unwrap();
    assert_eq!(compared.claimed, vec![instance]);
    assert_eq!(places.of(&node.id, app.space), 1);
}

/// [C144(1)] A change under way for the stored number is not stale: the
/// space is numbered by what it works to, the Hub's poll does not ask for
/// the change again, and a claim of the spec in use that is refused for
/// the number the change is for does not call for it either. A candidate
/// that needs longer than a poll takes over, and the command that made
/// the change is answered done, not replaced.
#[tokio::test]
async fn a_change_under_way_for_the_stored_number_is_left_alone() {
    let places = Places::default();
    let h = Hub::new();
    let app = service(4);
    let node = h.join(&places, Some((&app, "h2")));
    let first = deployed(&h, &app, "h1").await;
    assert_eq!(h.d.numbered_spaces(), vec![(app.space, 0)]);
    // The space's spec changes, and its number with it. The candidate
    // needs several probes.
    assert_eq!(places.raise(app.space), 1);
    h.fake.push_behaviour(Behaviour::ReadyAfterProbes(8));
    let mut spec = app.spec("h2");
    spec.wanted = 1;
    let change = h.d.set_spec(app.space, spec, Gate::ReadyFirst);
    h.run(secs(3)).await;
    assert_eq!(h.in_state(app.space, InstanceState::Starting).len(), 1);
    // What the poll asks: the number is the one the change is for.
    assert_eq!(h.d.numbered_spaces(), vec![(app.space, 1)]);
    assert_eq!(h.d.below_minimum(app.space, 1, 1), Noted::Waits);
    assert_eq!(h.d.below_minimum(app.space, 2, 1), Noted::Stale);
    // Demand for a second instance of the spec in use is refused as stale
    // by the store, which has the new number; that does not build the spec
    // again.
    let busy = h.lease(app.space, Request::held()).await;
    let waiting = asking(&h, &app);
    h.run(secs(3)).await;
    assert!(
        claims(&places)
            .iter()
            .any(|(reason, answer)| *reason == ClaimReason::Demand
                && *answer == Claimed::Stale { wanted: 1 }),
        "{:?}",
        claims(&places)
    );
    assert_eq!(
        h.in_state(app.space, InstanceState::Starting).len(),
        1,
        "the change was replaced"
    );
    drop(busy);
    h.run(secs(10)).await;
    change.wait().await.expect("the change took over");
    assert_eq!(h.d.numbered_spaces(), vec![(app.space, 1)]);
    let ready = h.in_state(app.space, InstanceState::Ready);
    assert!(!ready.is_empty() && !ready.contains(&first), "{ready:?}");
    assert_eq!(places.current(app.space), places.of(&node.id, app.space));
    drop(waiting);
}

/// [C131(5), C144(3)] A place stamped anew stays under the maximum: of
/// the places a node has at the old number, no more than fit are moved,
/// counting what the other nodes have at the new one; the instances that
/// did not fit are stopped, the busy ones kept.
#[tokio::test]
async fn a_place_stamped_anew_stays_under_the_maximum() {
    let places = Places::default();
    let h = Hub::new();
    let node = h.join(&places, None);
    let app = service(2);
    wanted(&h, &app, "h1").await;
    let first = asking(&h, &app);
    h.run(secs(1)).await;
    let Acquired::Granted(busy) = first.await.unwrap() else {
        panic!("the first instance was not started");
    };
    let second = asking(&h, &app);
    h.run(secs(1)).await;
    let Acquired::Granted(idle) = second.await.unwrap() else {
        panic!("the second instance was not started");
    };
    let (kept, left) = (busy.instance_id().clone(), idle.instance_id().clone());
    drop(idle);
    assert_eq!(places.of(&node.id, app.space), 2);

    // A change that restarts nothing: the number moves on, and another
    // node has an instance at the new one before this node stamps its own.
    assert_eq!(places.raise(app.space), 1);
    let other = places.node(std::sync::Arc::new(|| 0));
    assert_eq!(
        other
            .claim(
                app.space,
                app.version,
                1,
                limits(2, 0),
                ClaimReason::Demand,
                None
            )
            .await
            .unwrap(),
        Claimed::Yes
    );
    let mut spec = app.spec("h1");
    spec.wanted = 1;
    h.d.set_spec(app.space, spec, Gate::ReadyFirst)
        .wait()
        .await
        .unwrap();
    h.run(secs(4)).await;
    assert_eq!(
        count(&places, |asked| *asked
            == Asked::Restamp {
                from: 0,
                to: 1,
                answer: true,
                left: 1
            }),
        1
    );
    assert_eq!(
        places.current(app.space),
        2,
        "no more than the maximum at the new number"
    );
    assert_eq!(places.all(app.space), 2);
    assert_eq!(places.of(&node.id, app.space), 1);
    let over = h.events.of("space.over_limit");
    assert_eq!(over.len(), 1);
    assert_eq!(over[0].detail["instances"][0], left.as_str());
    assert_eq!(
        h.in_state(app.space, InstanceState::Ready),
        vec![kept],
        "the busy instance was kept"
    );
    drop(busy);
}

/// [C155(1)] When the store moves fewer places than were asked, what stays
/// behind is divided over the instances that hold a place and the
/// give-backs still queued at the old number: a give-back queued frees one
/// of the places that stay behind, so no instance is stopped for it.
#[tokio::test]
async fn a_queued_give_back_frees_a_place_that_stayed_at_the_old_number() {
    let places = Places::default();
    let h = Hub::new();
    let node = h.join(&places, None);
    let app = service(2);
    wanted(&h, &app, "h1").await;
    let first = asking(&h, &app);
    h.run(secs(1)).await;
    let Acquired::Granted(busy) = first.await.unwrap() else {
        panic!("the first instance was not started");
    };
    let second = asking(&h, &app);
    h.run(secs(1)).await;
    let Acquired::Granted(idle) = second.await.unwrap() else {
        panic!("the second instance was not started");
    };
    let (kept, ended) = (busy.instance_id().clone(), idle.instance_id().clone());
    drop(idle);
    assert_eq!(places.of(&node.id, app.space), 2);
    assert_eq!(places.raise(app.space), 1);
    let other = places.node(std::sync::Arc::new(|| 0));
    other
        .claim(
            app.space,
            app.version,
            1,
            limits(2, 0),
            ClaimReason::Demand,
            None,
        )
        .await
        .unwrap();
    // The store does not answer for a while: the stamp anew is asked, and
    // the idle instance ends, so its give-back is queued behind it.
    places.answer(Answers::Held);
    let spin = || async {
        for _ in 0..200 {
            tokio::task::yield_now().await;
        }
    };
    let mut spec = app.spec("h1");
    spec.wanted = 1;
    let change = h.d.set_spec(app.space, spec, Gate::ReadyFirst);
    spin().await;
    h.d.stop_instance(app.space, &ended).unwrap();
    spin().await;
    assert_eq!(h.d.backs_owed(app.space), 1);
    places.release();
    spin().await;
    change.wait().await.unwrap();
    h.run(secs(4)).await;
    assert_eq!(
        count(&places, |asked| *asked
            == Asked::Restamp {
                from: 0,
                to: 1,
                answer: true,
                left: 1
            }),
        1,
        "the stamp anew did not leave a place behind"
    );
    assert_eq!(h.events.count("space.over_limit"), 0);
    assert_eq!(
        h.in_state(app.space, InstanceState::Ready),
        vec![kept],
        "the busy instance was stopped for a place that was given back"
    );
    drop(busy);
}

/// [C144 L9] An instance that is starting counts for its slots in what the
/// node publishes, so that the other nodes do not add one each for the
/// same `spare_slots` while it starts.
#[tokio::test]
async fn a_starting_instance_counts_for_its_slots_in_what_the_node_publishes() {
    let places = Places::default();
    let h = Hub::new();
    let _node = h.join(&places, None);
    let app = service(4);
    wanted(&h, &app, "h1").await;
    h.fake.push_behaviour(Behaviour::ReadyAfterProbes(5));
    let waiting = asking(&h, &app);
    h.run(Duration::from_millis(300)).await;
    assert_eq!(h.in_state(app.space, InstanceState::Starting).len(), 1);
    let published = h.d.published_spaces();
    assert_eq!(published.len(), 1);
    assert_eq!(
        published[0].free_slots, 1,
        "the starting instance's slot is not counted"
    );
    waiting.abort();
}

/// [52c1b-fix L5] A reclaim refused for another reason than room is told
/// from one refused as full: held by another member is `space_elsewhere`
/// with the event `space.held_elsewhere`, and a user's row elsewhere is
/// `session_elsewhere`; only `Full` is over the limit.
#[tokio::test]
async fn a_refused_reclaim_is_told_apart_by_its_kind() {
    for (claims, cause, event) in [
        (Claims::Held, "space_elsewhere", "space.held_elsewhere"),
        (
            Claims::UserElsewhere,
            "session_elsewhere",
            "space.user_elsewhere",
        ),
        (Claims::Full, "over_limit", "space.over_limit"),
    ] {
        let (_places, h, _node, _app, _instance) = kept_by_a_visitor_then(claims).await;
        h.settle().await;
        assert_eq!(h.events.of(event).len(), 1, "{claims:?}");
        assert_eq!(
            h.events.last_cause("instance.stopping").as_deref(),
            Some(cause),
            "{claims:?}"
        );
        for other in [
            "space.over_limit",
            "space.held_elsewhere",
            "space.user_elsewhere",
        ] {
            if other != event {
                assert_eq!(h.events.count(other), 0, "{claims:?} {other}");
            }
        }
    }
}

/// [C98] A visitor's start refused because another member holds the space
/// is answered `node.space_elsewhere` with the holder's name, and does not
/// pause the space as a crash would.
#[tokio::test]
async fn a_start_refused_as_held_is_answered_with_the_holder() {
    let places = Places::default();
    let h = Hub::new();
    let _node = h.join(&places, None);
    let app = service(4);
    wanted(&h, &app, "h1").await;
    places.claims(Claims::Held);
    let waiting = asking(&h, &app);
    h.run(secs(3)).await;
    let refused = waiting.await.unwrap();
    let Acquired::AtCapacity(refusal) = refused else {
        panic!("the visitor was not refused");
    };
    assert_eq!(refusal.code, ErrorCode::NodeSpaceElsewhere);
    assert_eq!(refusal.holder.as_deref(), Some("name-of-the-holder"));
    assert_eq!(h.events.count("instance.crashed"), 0);
}

/// [C75, C98] What a refused claim said of the holder is over once this
/// node's own claim is granted: a visitor who comes while the first
/// instance starts waits for it, and is not told that the earlier holder,
/// which is gone, holds the space.
#[tokio::test]
async fn a_node_that_was_granted_the_space_no_longer_names_the_earlier_holder() {
    let places = Places::default();
    let h = Hub::new();
    let _node = h.join(&places, None);
    let app = service(4).tune(|s| {
        s.capacity.min_instances = Some(1);
        s.capacity.wait_timeout = Some(units::Duration::from_secs(30));
    });
    // Slow enough at its start to be asked for meanwhile.
    h.fake
        .set_behaviour(openseat_exec::fake::Behaviour::ReadyAfterProbes(2));
    places.claims(Claims::Held);
    wanted(&h, &app, "h1").await;
    let refused = asking(&h, &app);
    h.advance(Duration::from_millis(50)).await;
    let Acquired::AtCapacity(refusal) = refused.await.unwrap() else {
        panic!("the visitor was not refused");
    };
    assert_eq!(refusal.code, ErrorCode::NodeSpaceElsewhere);

    // The earlier holder is freed, and this node's start for the minimum
    // gets the place while the refusal is still believed.
    places.claims(Claims::ByTheRules);
    h.d.below_minimum(app.space, 0, 1);
    for _ in 0..100 {
        if places.all(app.space) == 1 {
            break;
        }
        h.advance(Duration::from_millis(10)).await;
    }
    assert_eq!(places.all(app.space), 1, "{:?}", claims(&places));
    assert_eq!(h.in_state(app.space, InstanceState::Starting).len(), 1);
    let waiting = asking(&h, &app);
    h.advance(Duration::from_millis(50)).await;
    h.run(secs(20)).await;
    let answered = waiting.await.unwrap();
    assert!(
        matches!(answered, Acquired::Granted(_)),
        "the new holder refused a visitor: {answered:?}"
    );
}

/// [C75] A start refused because another node holds the space stops what
/// this node still runs of it, and the event says why; the instance that
/// was refused never ran.
#[tokio::test]
async fn a_start_refused_as_held_stops_what_the_node_still_runs_of_the_space() {
    let places = Places::default();
    let h = Hub::new();
    let _node = h.join(&places, None);
    let app = service(4);
    wanted(&h, &app, "h1").await;
    // One visitor keeps the one slot of the one instance there is.
    let first = asking(&h, &app);
    h.run(secs(3)).await;
    let Acquired::Granted(lease) = first.await.unwrap() else {
        panic!("the first visitor got no slot");
    };
    assert_eq!(h.in_state(app.space, InstanceState::Ready).len(), 1);
    // Another node now holds the space; the next visitor needs a start.
    places.claims(Claims::Held);
    let second = asking(&h, &app);
    h.run(secs(3)).await;
    let Acquired::AtCapacity(refusal) = second.await.unwrap() else {
        panic!("the second visitor was not refused");
    };
    assert_eq!(refusal.code, ErrorCode::NodeSpaceElsewhere);
    h.settle().await;
    assert_eq!(h.events.of("space.held_elsewhere").len(), 1);
    assert_eq!(
        h.events.last_cause("instance.stopping").as_deref(),
        Some("space_elsewhere")
    );
    drop(lease);
}

/// A page request of a space kept on one node.
fn asking_a_page(h: &Hub, app: &App) -> JoinHandle<Acquired> {
    let (d, space) = (h.d.clone(), app.space);
    tokio::spawn(async move { d.acquire(space, Request::page()).await })
}

/// [C158(2)] A page request at a node that has no recent answer for a
/// space kept on one node waits for the claim's answer: when another node
/// holds the space, the first request is told so, and not answered with
/// the starting page; a space that is not kept on one node gets the
/// starting page at once.
#[tokio::test]
async fn the_first_page_of_a_one_node_space_waits_for_the_claim() {
    let one = || {
        service(4).tune(|s| {
            s.capacity.nodes = Some(openseat_types::settings::Nodes::One);
        })
    };
    let places = Places::default();
    let h = Hub::new();
    let _node = h.join(&places, None);
    h.d.allow_one_node_without_deadline();
    let app = one();
    wanted(&h, &app, "h1").await;
    places.claims(Claims::Held);
    let page = asking_a_page(&h, &app);
    h.run(secs(3)).await;
    let Acquired::AtCapacity(refusal) = page.await.unwrap() else {
        panic!("the first page was not told who holds the space");
    };
    assert_eq!(refusal.code, ErrorCode::NodeSpaceElsewhere);
    assert_eq!(refusal.holder.as_deref(), Some("name-of-the-holder"));
    // Within the belief of the answer, the next page is told at once; after
    // it, the claim is asked again and the page waits for that answer too.
    for pause in [1, 5, 5] {
        h.run(secs(pause)).await;
        let page = asking_a_page(&h, &app);
        h.run(secs(3)).await;
        let Acquired::AtCapacity(refusal) = page.await.unwrap() else {
            panic!("a later page was not told who holds the space (after {pause} s)");
        };
        assert_eq!(refusal.code, ErrorCode::NodeSpaceElsewhere);
    }

    // Not kept on one node: the starting page, at once.
    let places = Places::default();
    let h = Hub::new();
    let _node = h.join(&places, None);
    let app = service(4);
    wanted(&h, &app, "h1").await;
    places.claims(Claims::Held);
    let page = asking_a_page(&h, &app);
    h.run(secs(3)).await;
    assert!(matches!(page.await.unwrap(), Acquired::Wait(_)));
}

/// [C158(2), C159] A first page waits only for a claim that is in flight:
/// where the claim is granted (this node holds the space) the page gets
/// the starting page at once, and not after the full second.
#[tokio::test]
async fn the_first_page_of_the_holder_does_not_wait_the_second() {
    let places = Places::default();
    let h = Hub::new();
    let _node = h.join(&places, None);
    h.d.allow_one_node_without_deadline();
    let app = service(4).tune(|s| {
        s.capacity.nodes = Some(openseat_types::settings::Nodes::One);
    });
    wanted(&h, &app, "h1").await;
    let page = asking_a_page(&h, &app);
    for _ in 0..10 {
        h.advance(Duration::from_millis(40)).await;
    }
    assert!(
        page.is_finished(),
        "the holder's first page waited for a claim that was granted"
    );
    assert!(!matches!(page.await.unwrap(), Acquired::AtCapacity(_)));
}

fn one_node_service() -> App {
    service(4).tune(|s| {
        s.capacity.nodes = Some(openseat_types::settings::Nodes::One);
    })
}

fn can_arm(h: &Hub) {
    let mut caps = openseat_exec::backend::Backend::capabilities(&h.fake);
    caps.moving_deadline = true;
    h.fake.set_capabilities(caps);
    h.d.deadlines_from(std::sync::Arc::new(|| {
        Some((Duration::from_secs(1_120), Duration::from_secs(120)))
    }));
}

fn starts_of(h: &Hub) -> usize {
    h.fake
        .calls()
        .iter()
        .filter(|call| matches!(call, openseat_exec::fake::Call::Start { .. }))
        .count()
}

/// [5.2d3, C141(1), H1] Where nodes share places, a space on one node does
/// not start on a backend that cannot stop an instance at a deadline, even
/// where a deadline source is there: no claim is made, so the node does not
/// hold the space, and nothing runs.
#[tokio::test]
async fn a_backend_that_cannot_arm_a_deadline_never_starts_a_space_on_one_node() {
    let places = Places::default();
    let h = Hub::new();
    let _node = h.join(&places, None);
    h.d.deadlines_from(std::sync::Arc::new(|| {
        Some((Duration::from_secs(1_120), Duration::from_secs(120)))
    }));
    let app = one_node_service();
    wanted(&h, &app, "h1").await;
    let _page = asking_a_page(&h, &app);
    h.run(secs(10)).await;
    assert_eq!(starts_of(&h), 0, "an instance was started");
    assert!(claims(&places).is_empty(), "a claim was made");
    assert!(h.in_state(app.space, InstanceState::Ready).is_empty());
}

/// [5.2d3, C141(1), H1] The same with a backend that can arm but a node
/// that has no deadline to give yet: nothing starts, no claim is made.
#[tokio::test]
async fn a_node_with_no_deadline_to_give_yet_does_not_start_a_space_on_one_node() {
    let places = Places::default();
    let h = Hub::new();
    let _node = h.join(&places, None);
    let mut caps = openseat_exec::backend::Backend::capabilities(&h.fake);
    caps.moving_deadline = true;
    h.fake.set_capabilities(caps);
    let app = one_node_service();
    wanted(&h, &app, "h1").await;
    let _page = asking_a_page(&h, &app);
    h.run(secs(10)).await;
    assert_eq!(starts_of(&h), 0, "an instance was started");
    assert!(claims(&places).is_empty(), "a claim was made");
}

/// [6.3-B, H1] A backend that moves deadlines but cannot give one to a new
/// instance now (a `kubernetes` backend whose agent image is older than
/// the Hub) does not start a space on one node: no claim, nothing runs.
#[tokio::test]
async fn a_backend_that_arms_no_new_instance_does_not_start_a_space_on_one_node() {
    let places = Places::default();
    let h = Hub::new();
    let _node = h.join(&places, None);
    can_arm(&h);
    h.fake.set_arms_new_instances(false);
    let app = one_node_service();
    wanted(&h, &app, "h1").await;
    let _page = asking_a_page(&h, &app);
    h.run(secs(10)).await;
    assert_eq!(starts_of(&h), 0, "an instance was started");
    assert!(claims(&places).is_empty(), "a claim was made");
}

/// [5.2d3, C141(1), H1] An instance whose first deadline is refused is
/// stopped at once, and none is ready.
#[tokio::test]
async fn an_instance_whose_first_deadline_is_refused_is_stopped() {
    let places = Places::default();
    let h = Hub::new();
    let _node = h.join(&places, None);
    can_arm(&h);
    h.fake.fail_deadlines(Some(Error::new(
        ErrorCode::InstanceLost,
        "scripted fault: the helper is not there",
    )));
    let app = one_node_service();
    wanted(&h, &app, "h1").await;
    let _page = asking_a_page(&h, &app);
    h.run(secs(10)).await;
    assert!(starts_of(&h) >= 1, "the instance was never started");
    // The first instance is stopped by the start itself and again by the
    // crash path that follows: two stops, both with no grace. A start that
    // left the first stop out would show one.
    let first = h
        .fake
        .calls()
        .into_iter()
        .find_map(|call| match call {
            openseat_exec::fake::Call::Start { instance } => Some(instance),
            _ => None,
        })
        .unwrap();
    let stops: Vec<_> = h
        .fake
        .calls()
        .into_iter()
        .filter_map(|call| match call {
            openseat_exec::fake::Call::Stop { instance, grace } if instance == first => Some(grace),
            _ => None,
        })
        .collect();
    assert!(stops.len() >= 2, "{stops:?}");
    assert!(stops.iter().all(|g| g.is_zero()), "{stops:?}");
    assert!(h.in_state(app.space, InstanceState::Ready).is_empty());
}

/// [5.2d3] The same space with a deadline that is armed is ready.
#[tokio::test]
async fn an_instance_whose_first_deadline_is_armed_is_ready() {
    let places = Places::default();
    let h = Hub::new();
    let _node = h.join(&places, None);
    can_arm(&h);
    let app = one_node_service();
    wanted(&h, &app, "h1").await;
    let _page = asking_a_page(&h, &app);
    h.run(secs(10)).await;
    assert_eq!(h.in_state(app.space, InstanceState::Ready).len(), 1);
}

/// GX0: a space the dispatcher was given no spec of, or whose spec was
/// taken back, asks for no place and starts nothing, whoever asks: a
/// visitor, or the poll for the spaces below their minimum.
#[tokio::test]
async fn a_space_without_a_spec_asks_for_no_place() {
    let places = Places::default();
    let h = Hub::new();
    h.join(&places, None);
    let (never, taken_back) = (service(4), service(4));
    deployed(&h, &taken_back, "h1").await;
    h.d.remove_space(taken_back.space).await;
    h.run(secs(3)).await;
    let (asked, starts) = (claims(&places).len(), h.starts());
    assert_eq!((asked, starts), (1, 1));
    for app in [&never, &taken_back] {
        let Acquired::AtCapacity(refusal) = asking(&h, app).await.unwrap() else {
            panic!("a space without a spec serves nobody");
        };
        assert_eq!(refusal.code, ErrorCode::SpaceNotDeployed);
        for _ in 0..3 {
            let _ = h.d.below_minimum(app.space, 0, 1);
            h.run(secs(20)).await;
        }
        assert!(h.d.status(app.space).is_none());
    }
    assert_eq!((claims(&places).len(), h.starts()), (asked, starts));
}
