//! One instance per user (`identity = "start"`): the rules of the stage
//! 2a design, section 8, one scenario each, with the fake backend and a
//! clock the tests move by hand.

mod common;

use common::{App, Hub, mins, secs};
use openseat_dispatch::{
    Acquired, DispatchOptions, EVICTION_GUARD, Gate, InstanceState, Lease, Request,
};
use openseat_exec::InstanceRef;
use openseat_exec::fake::Behaviour;
use openseat_types::error::ErrorCode;
use openseat_types::id::{ContentSessionId, InstanceId, UserId};
use openseat_types::settings::Identity;
use openseat_types::spec::InstanceMetadata;
use openseat_types::units;

/// A signed-in person with one browser.
#[derive(Clone)]
struct Person {
    user: UserId,
    name: &'static str,
    groups: Vec<String>,
    content: ContentSessionId,
}

impl Person {
    fn new(name: &'static str) -> Self {
        Self {
            user: UserId::new(),
            name,
            groups: vec!["staff".to_owned()],
            content: ContentSessionId::new(),
        }
    }

    fn known(&self, mut request: Request) -> Request {
        request.user = Some(self.user);
        request.user_name = Some(self.name.to_owned());
        request.groups.clone_from(&self.groups);
        request.content_session = Some(self.content);
        request
    }

    fn page(&self) -> Request {
        self.known(Request::page())
    }

    fn held(&self) -> Request {
        self.known(Request::held())
    }

    fn with_cookie(&self, routing: &str) -> Request {
        self.page().routing(routing)
    }
}

/// An application with one instance per user.
fn per_user(app: App) -> App {
    app.tune(|s| {
        s.session.identity = Some(Identity::Start);
        s.capacity.slots_per_instance = Some(2);
        s.capacity.max_instances = Some(2);
        s.capacity.idle_timeout = Some(units::Duration::from_mins(5));
    })
}

async fn deployed(h: &Hub, app: &App, hash: &str) {
    let change = h.d.set_spec(app.space, app.spec(hash), Gate::Deploy);
    h.settle().await;
    change.wait().await.expect("the deployment succeeds");
}

/// A browser opens the space: the starting page first if the person has
/// no instance yet, then the page.
async fn open(h: &Hub, app: &App, person: &Person) -> Lease {
    match h.d.acquire(app.space, person.page()).await {
        Acquired::Granted(lease) => return lease,
        Acquired::Wait(_) => {}
        other => panic!("expected the starting page, got {other:?}"),
    }
    h.settle().await;
    h.lease(app.space, person.page()).await
}

/// Opens a session and confirms it, as a browser does. Returns the
/// instance and the routing value.
async fn open_session(h: &Hub, app: &App, person: &Person) -> (InstanceId, String) {
    let first = open(h, app, person).await;
    let routing = first.routing_value().expect("a new session").to_owned();
    let instance = first.instance_id().clone();
    drop(first);
    let second = h.lease(app.space, person.with_cookie(&routing)).await;
    assert_eq!(second.instance_id(), &instance);
    drop(second);
    (instance, routing)
}

fn user_of(h: &Hub, app: &App, instance: &InstanceId) -> Option<UserId> {
    h.instances(app.space)
        .into_iter()
        .find(|i| &i.id == instance)
        .and_then(|i| i.user)
}

#[tokio::test]
async fn a_deployment_starts_nothing_and_each_user_gets_an_instance_of_their_own() {
    let h = Hub::new();
    let app = per_user(App::session());
    deployed(&h, &app, "h1").await;
    assert_eq!(h.starts(), 0, "an instance needs its user");

    let anna = Person::new("anna");
    let mut ben = Person::new("ben");
    ben.groups = vec!["staff".to_owned(), "finance".to_owned()];
    let (anna_at, _) = open_session(&h, &app, &anna).await;
    let (ben_at, _) = open_session(&h, &app, &ben).await;
    assert_ne!(anna_at, ben_at);
    assert_eq!(user_of(&h, &app, &anna_at), Some(anna.user));
    assert_eq!(user_of(&h, &app, &ben_at), Some(ben.user));

    // Each instance was told whose it is, and carries it in its metadata.
    let specs = h.fake.specs();
    assert_eq!(specs.len(), 2);
    let of = |id: &InstanceId| specs.iter().find(|s| &s.instance_id == id).unwrap();
    assert_eq!(of(&anna_at).env["OPENSEAT_USER"], "anna");
    assert_eq!(of(&anna_at).env["OPENSEAT_GROUPS"], "staff");
    assert_eq!(of(&anna_at).metadata.user_id, Some(anna.user));
    assert_eq!(of(&ben_at).env["OPENSEAT_USER"], "ben");
    assert_eq!(of(&ben_at).env["OPENSEAT_GROUPS"], "staff,finance");
    assert_eq!(of(&ben_at).metadata.user_id, Some(ben.user));

    // A second tab of Anna, with no routing value of its own, reaches
    // Anna's instance.
    let tab = h.lease(app.space, anna.page()).await;
    assert_eq!(tab.instance_id(), &anna_at);
    assert!(tab.routing_value().is_some(), "it is a session of its own");
    assert_eq!(h.starts(), 2);
    h.check(app.space);
}

#[tokio::test]
async fn slots_per_instance_is_the_number_of_sessions_one_user_may_have_open() {
    let h = Hub::new();
    let app = per_user(App::session());
    deployed(&h, &app, "h1").await;
    let anna = Person::new("anna");
    let (at, _) = open_session(&h, &app, &anna).await;
    let _second = h.lease(app.space, anna.page()).await;
    // Two are open. A third is refused, and no further instance starts.
    let third = h.d.acquire(app.space, anna.page()).await;
    assert_eq!(third.refused(), Some(ErrorCode::SpaceAtCapacity));
    let third = h.d.acquire(app.space, anna.held()).await;
    assert_eq!(third.refused(), Some(ErrorCode::SpaceAtCapacity));
    h.settle().await;
    assert_eq!(h.starts(), 1);
    assert_eq!(h.in_state(app.space, InstanceState::Ready), [at]);
    // Another user is not affected by Anna's sessions.
    let ben = Person::new("ben");
    open_session(&h, &app, &ben).await;
    h.check(app.space);
}

#[tokio::test]
async fn a_request_unit_instance_takes_its_user_s_requests_up_to_its_slots() {
    let h = Hub::new();
    let app = per_user(App::request());
    deployed(&h, &app, "h1").await;
    let anna = Person::new("anna");
    let ben = Person::new("ben");

    // A client that is not a browser is held until the instance is ready.
    let (d, space, request) = (h.d.clone(), app.space, anna.held());
    let waiting = tokio::spawn(async move { d.acquire(space, request).await });
    h.settle().await;
    let one = waiting.await.unwrap().lease().expect("granted once ready");
    let two = h.lease(app.space, anna.held()).await;
    assert_eq!(one.instance_id(), two.instance_id());
    assert_eq!(h.starts(), 1);

    // Both slots are in use: a third request waits for one of them, and
    // does not go to Ben's instance.
    let ben_lease = open(&h, &app, &ben).await;
    assert_ne!(ben_lease.instance_id(), one.instance_id());
    let (d, space, request) = (h.d.clone(), app.space, anna.held());
    let waiting = tokio::spawn(async move { d.acquire(space, request).await });
    h.settle().await;
    assert!(!waiting.is_finished());
    drop(one);
    h.settle().await;
    let three = waiting.await.unwrap().lease().expect("a slot came free");
    assert_eq!(three.instance_id(), two.instance_id());
    assert_eq!(h.starts(), 2);
    h.check(app.space);
}

#[tokio::test]
async fn at_the_maximum_a_new_user_is_refused_until_another_has_no_open_session() {
    let h = Hub::new();
    let app = per_user(App::session());
    deployed(&h, &app, "h1").await;
    let anna = Person::new("anna");
    let ben = Person::new("ben");
    let cleo = Person::new("cleo");
    let (anna_at, anna_cookie) = open_session(&h, &app, &anna).await;
    h.advance(secs(10)).await;
    let (ben_at, ben_cookie) = open_session(&h, &app, &ben).await;

    // Both have a session open: the third user gets the at-capacity
    // answer, as a browser and as any other client.
    for request in [cleo.page(), cleo.held()] {
        let refused = h.d.acquire(app.space, request).await;
        assert_eq!(refused.refused(), Some(ErrorCode::SpaceAtCapacity));
    }
    h.settle().await;
    assert_eq!(h.starts(), 2);
    assert!(h.stops().is_empty());

    // Ben closes his tabs. Long before `idle_timeout`, Cleo is served
    // and Ben's instance is gone; Anna's is untouched. For the length of
    // the guard Ben could still come back to it.
    assert!(h.d.end_session(app.space, &ben_cookie));
    h.settle().await;
    let refused = h.d.acquire(app.space, cleo.page()).await;
    assert_eq!(refused.refused(), Some(ErrorCode::SpaceAtCapacity));
    h.advance(EVICTION_GUARD).await;
    let (cleo_at, _) = open_session(&h, &app, &cleo).await;
    assert_ne!(cleo_at, ben_at);
    assert_eq!(user_of(&h, &app, &cleo_at), Some(cleo.user));
    assert_eq!(h.state_of(app.space, &ben_at), Some(InstanceState::Exited));
    assert_eq!(
        h.events.last_cause("instance.stopping").as_deref(),
        Some("room_for_user")
    );
    let again = h.lease(app.space, anna.with_cookie(&anna_cookie)).await;
    assert_eq!(again.instance_id(), &anna_at);
    assert_eq!(h.live(app.space).len(), 2);
    h.check(app.space);
}

#[tokio::test]
async fn room_is_made_by_stopping_the_instance_that_has_been_idle_longest() {
    let h = Hub::new();
    let app = per_user(App::session()).tune(|s| s.capacity.max_instances = Some(3));
    deployed(&h, &app, "h1").await;
    let people: Vec<Person> = ["anna", "ben", "cleo"]
        .into_iter()
        .map(Person::new)
        .collect();
    let mut at = Vec::new();
    for person in &people {
        at.push(open_session(&h, &app, person).await);
        h.advance(secs(5)).await;
    }
    // Cleo leaves first, then Anna. Ben stays.
    assert!(h.d.end_session(app.space, &at[2].1));
    h.advance(secs(5)).await;
    assert!(h.d.end_session(app.space, &at[0].1));
    h.advance(EVICTION_GUARD).await;

    let dora = Person::new("dora");
    open_session(&h, &app, &dora).await;
    assert_eq!(h.state_of(app.space, &at[2].0), Some(InstanceState::Exited));
    assert_eq!(h.state_of(app.space, &at[0].0), Some(InstanceState::Ready));
    assert_eq!(h.state_of(app.space, &at[1].0), Some(InstanceState::Ready));
}

#[tokio::test]
async fn a_user_between_two_requests_does_not_lose_their_instance_to_an_arrival() {
    let h = Hub::new();
    let app = per_user(App::request()).tune(|s| s.capacity.max_instances = Some(1));
    deployed(&h, &app, "h1").await;
    let anna = Person::new("anna");
    let ben = Person::new("ben");

    // Anna's instance has just become ready and she has not come back
    // from the starting page yet: it is hers all the same.
    let waiting = h.d.acquire(app.space, anna.page()).await;
    assert!(matches!(waiting, Acquired::Wait(_)));
    h.settle().await;
    let refused = h.d.acquire(app.space, ben.page()).await;
    assert_eq!(refused.refused(), Some(ErrorCode::SpaceAtCapacity));

    // She clicks every few seconds. No request of hers is open when Ben
    // asks, and Ben asks all the time.
    let at = h.lease(app.space, anna.page()).await.instance_id().clone();
    for _ in 0..20 {
        h.advance(EVICTION_GUARD - secs(1)).await;
        for request in [ben.page(), ben.held()] {
            let refused = h.d.acquire(app.space, request).await;
            assert_eq!(refused.refused(), Some(ErrorCode::SpaceAtCapacity));
        }
        let lease = h.lease(app.space, anna.page()).await;
        assert_eq!(lease.instance_id(), &at);
    }
    assert_eq!(h.starts(), 1);
    assert!(h.stops().is_empty());

    // Once she has been away for the length of the guard, Ben is served.
    h.advance(EVICTION_GUARD).await;
    let lease = open(&h, &app, &ben).await;
    assert_eq!(user_of(&h, &app, lease.instance_id()), Some(ben.user));
    assert_eq!(h.state_of(app.space, &at), Some(InstanceState::Exited));
    h.check(app.space);
}

#[tokio::test]
async fn the_wait_limit_is_counted_for_each_user() {
    let h = Hub::new();
    let app = per_user(App::request()).tune(|s| {
        s.capacity.slots_per_instance = Some(1);
        s.capacity.wait_limit = Some(2);
    });
    deployed(&h, &app, "h1").await;
    let anna = Person::new("anna");
    let ben = Person::new("ben");
    let anna_lease = open(&h, &app, &anna).await;
    let ben_lease = open(&h, &app, &ben).await;

    // Anna fills her queue behind her one slot, and is refused beyond it.
    let hold = |person: &Person| {
        let (d, space, request) = (h.d.clone(), app.space, person.held());
        tokio::spawn(async move { d.acquire(space, request).await })
    };
    let held: Vec<_> = (0..2).map(|_| hold(&anna)).collect();
    h.settle().await;
    let refused = h.d.acquire(app.space, anna.held()).await;
    assert_eq!(refused.refused(), Some(ErrorCode::SpaceAtCapacity));

    // Ben's requests wait for Ben's instance. Anna's queue is not his.
    let ben_held: Vec<_> = (0..2).map(|_| hold(&ben)).collect();
    h.settle().await;
    assert!(ben_held.iter().all(|task| !task.is_finished()));
    let refused = h.d.acquire(app.space, ben.held()).await;
    assert_eq!(refused.refused(), Some(ErrorCode::SpaceAtCapacity));
    drop(ben_lease);
    h.settle().await;
    let mut granted = 0;
    for task in ben_held {
        if task.is_finished() {
            let lease = task.await.unwrap().lease().expect("Ben's slot came free");
            assert_eq!(user_of(&h, &app, lease.instance_id()), Some(ben.user));
            granted += 1;
        }
    }
    assert_eq!(granted, 1);
    assert!(held.iter().all(|task| !task.is_finished()));
    drop(anna_lease);
}

#[tokio::test]
async fn one_user_s_crashing_instance_does_not_stop_the_application_for_the_others() {
    let h = Hub::new();
    let app = per_user(App::session()).tune(|s| s.capacity.max_instances = Some(5));
    deployed(&h, &app, "h1").await;
    let anna = Person::new("anna");
    let ben = Person::new("ben");
    let cleo = Person::new("cleo");
    // The application is seen to work.
    open_session(&h, &app, &anna).await;

    // Ben's instance exits at every start.
    h.fake.set_behaviour(Behaviour::ExitsAtStart { code: 1 });
    let mut last = None;
    for _ in 0..10 {
        let _ = h.d.acquire(app.space, ben.page()).await;
        h.settle().await;
        last = h.d.acquire(app.space, ben.page()).await.refused();
        if last == Some(ErrorCode::SpaceCrashLoop) {
            break;
        }
    }
    assert_eq!(last, Some(ErrorCode::SpaceCrashLoop));
    let crashed = h.starts();
    assert_eq!(crashed, 1 + 3, "the threshold, counted for Ben");
    // Nothing more is started for him for now.
    for _ in 0..3 {
        let refused = h.d.acquire(app.space, ben.page()).await;
        assert_eq!(refused.refused(), Some(ErrorCode::SpaceCrashLoop));
        h.settle().await;
    }
    assert_eq!(h.starts(), crashed);

    // Cleo is not held back by it: her instance is started at once.
    h.fake.set_behaviour(Behaviour::ReadyAfterProbes(0));
    let (cleo_at, _) = open_session(&h, &app, &cleo).await;
    assert_eq!(user_of(&h, &app, &cleo_at), Some(cleo.user));
    assert_eq!(h.starts(), crashed + 1);
    let refused = h.d.acquire(app.space, ben.page()).await;
    assert_eq!(refused.refused(), Some(ErrorCode::SpaceCrashLoop));

    // After the pause one start is made for Ben, and it works.
    h.advance(DispatchOptions::default().backoff_initial).await;
    let (ben_at, _) = open_session(&h, &app, &ben).await;
    assert_eq!(user_of(&h, &app, &ben_at), Some(ben.user));
    assert_eq!(h.starts(), crashed + 2);
    h.check(app.space);
}

#[tokio::test]
async fn an_instance_whose_user_has_no_session_is_stopped_after_the_idle_timeout() {
    let h = Hub::new();
    let app = per_user(App::session());
    deployed(&h, &app, "h1").await;
    let anna = Person::new("anna");
    let ben = Person::new("ben");
    let (anna_at, anna_cookie) = open_session(&h, &app, &anna).await;
    let (ben_at, _ben_cookie) = open_session(&h, &app, &ben).await;
    let _ben_socket = h
        .lease(app.space, ben.with_cookie(&_ben_cookie).websocket())
        .await;

    assert!(h.d.end_session(app.space, &anna_cookie));
    h.run(mins(5) - secs(2)).await;
    assert_eq!(h.state_of(app.space, &anna_at), Some(InstanceState::Ready));
    h.run(secs(3)).await;
    assert_eq!(h.state_of(app.space, &anna_at), Some(InstanceState::Exited));
    assert_eq!(
        h.events.last_cause("instance.draining").as_deref(),
        Some("idle")
    );
    // Ben's session is open, so his instance stays however long it takes.
    h.run(mins(10)).await;
    assert_eq!(h.state_of(app.space, &ben_at), Some(InstanceState::Ready));

    // When Anna comes back she gets a new instance.
    let (anna_again, _) = open_session(&h, &app, &anna).await;
    assert_ne!(anna_again, anna_at);
    assert_eq!(user_of(&h, &app, &anna_again), Some(anna.user));
}

#[tokio::test]
async fn a_user_who_loses_access_loses_their_instance_and_nobody_else_does() {
    let h = Hub::new();
    let app = per_user(App::session());
    deployed(&h, &app, "h1").await;
    let anna = Person::new("anna");
    let ben = Person::new("ben");
    let (anna_at, anna_cookie) = open_session(&h, &app, &anna).await;
    let (ben_at, ben_cookie) = open_session(&h, &app, &ben).await;
    let _socket = h
        .lease(app.space, anna.with_cookie(&anna_cookie).websocket())
        .await;
    assert_eq!(h.d.bound_users(), {
        let mut both = vec![(app.space, anna.user), (app.space, ben.user)];
        both.sort();
        both
    });

    assert_eq!(h.d.drop_user(app.space, anna.user), 1);
    h.settle().await;
    // The backend was asked to stop it, which closes its connections.
    assert_eq!(h.state_of(app.space, &anna_at), Some(InstanceState::Exited));
    assert!(h.stops().iter().any(|(id, _)| id == &anna_at));
    assert_eq!(
        h.events.last_cause("instance.stopping").as_deref(),
        Some("access_lost")
    );
    assert_eq!(h.d.bound_users(), [(app.space, ben.user)]);
    let ben_again = h.lease(app.space, ben.with_cookie(&ben_cookie)).await;
    assert_eq!(ben_again.instance_id(), &ben_at);
    // Nothing to stop the second time, or for a user without an instance.
    assert_eq!(h.d.drop_user(app.space, anna.user), 0);
    assert_eq!(h.d.drop_user(app.space, UserId::new()), 0);
    h.check(app.space);
}

#[tokio::test]
async fn a_routing_value_of_one_user_is_not_honoured_for_another() {
    let h = Hub::new();
    let app = per_user(App::session());
    deployed(&h, &app, "h1").await;
    let anna = Person::new("anna");
    let (anna_at, anna_cookie) = open_session(&h, &app, &anna).await;

    // Mallory has Anna's routing cookie and even her content session id,
    // but is somebody else.
    let mut mallory = Person::new("mallory");
    mallory.content = anna.content;
    let lease = open(&h, &app, &mallory.clone()).await;
    assert_ne!(lease.instance_id(), &anna_at);
    drop(lease);
    let lease = h.lease(app.space, mallory.with_cookie(&anna_cookie)).await;
    assert_ne!(lease.instance_id(), &anna_at, "never Anna's instance");
    assert_eq!(user_of(&h, &app, lease.instance_id()), Some(mallory.user));

    // A request without a user has no instance it could be sent to.
    let nobody = h.d.acquire(app.space, Request::page()).await;
    assert_eq!(nobody.refused(), Some(ErrorCode::SpaceAtCapacity));
    let nobody =
        h.d.acquire(app.space, Request::page().routing(anna_cookie.as_str()))
            .await;
    assert!(nobody.lease().is_none());
    h.settle().await;
    assert_eq!(h.starts(), 2);
    h.check(app.space);
}

#[tokio::test]
async fn after_a_hub_restart_each_user_reaches_their_own_instance_and_none_is_replaced() {
    let h = Hub::new();
    let app = per_user(App::session());
    deployed(&h, &app, "h1").await;
    let anna = Person::new("anna");
    let ben = Person::new("ben");
    let (anna_at, anna_cookie) = open_session(&h, &app, &anna).await;
    let (ben_at, _) = open_session(&h, &app, &ben).await;
    h.d.shutdown();
    h.settle().await;
    h.clock.advance(secs(20));
    // Something in the backend claims to be of this space and of nobody.
    let stray = InstanceRef::new(InstanceId::new());
    h.fake.insert_existing(
        &stray,
        Some(InstanceMetadata {
            instance_id: stray.instance_id.clone(),
            space_id: app.space,
            version_id: app.version,
            spec_hash: "h1".to_owned(),
            started_at: 1_700_000_000_000,
            user_id: None,
        }),
    );

    let h2 = Hub::over(
        h.backend.clone(),
        h.clock.clone(),
        DispatchOptions::default(),
    );
    let report = h2.d.adopt(vec![(app.space, app.spec("h1"))]).await.unwrap();
    h2.settle().await;
    let mut both = vec![anna_at.clone(), ben_at.clone()];
    both.sort();
    assert_eq!(report.ready, both);
    assert_eq!(report.stopped, [(stray.instance_id.clone(), "no_user")]);
    assert_eq!(user_of(&h2, &app, &anna_at), Some(anna.user));
    assert_eq!(user_of(&h2, &app, &ben_at), Some(ben.user));

    // Anna returns with her routing value, Ben with a new tab.
    let lease = h2.lease(app.space, anna.with_cookie(&anna_cookie)).await;
    assert_eq!(lease.instance_id(), &anna_at);
    let lease = h2.lease(app.space, ben.page()).await;
    assert_eq!(lease.instance_id(), &ben_at);
    // Ben cannot get to Anna's instance with her cookie.
    let mut thief = ben.clone();
    thief.content = anna.content;
    let lease = h2.lease(app.space, thief.with_cookie(&anna_cookie)).await;
    assert_eq!(lease.instance_id(), &ben_at);

    h2.run(secs(30)).await;
    assert_eq!(h2.starts(), 2, "no instance was started again");
    let stopped: Vec<InstanceId> = h2.stops().into_iter().map(|(id, _)| id).collect();
    assert_eq!(stopped, [stray.instance_id], "and none of theirs stopped");
    h2.check(app.space);
}

#[tokio::test]
async fn a_changed_spec_replaces_a_user_s_instance_once_they_have_no_open_session() {
    let h = Hub::new();
    let app = per_user(App::session());
    deployed(&h, &app, "h1").await;
    let anna = Person::new("anna");
    let ben = Person::new("ben");
    let (anna_at, anna_cookie) = open_session(&h, &app, &anna).await;
    let (ben_at, ben_cookie) = open_session(&h, &app, &ben).await;

    // The change ends at once: there is no user to try the new spec for.
    let change = h.d.set_spec(app.space, app.spec("h2"), Gate::ReadyFirst);
    change.wait().await.unwrap();
    h.run(secs(5)).await;
    assert!(h.stops().is_empty(), "both have a session open");
    assert_eq!(h.starts(), 2);
    // Their sessions go on, and a further tab still reaches the same
    // instance.
    let lease = h.lease(app.space, anna.with_cookie(&anna_cookie)).await;
    assert_eq!(lease.instance_id(), &anna_at);
    drop(lease);
    let tab = h.lease(app.space, anna.page()).await;
    assert_eq!(tab.instance_id(), &anna_at);
    let tab_cookie = tab.routing_value().unwrap().to_owned();
    drop(tab);
    let old = h.instances(app.space);
    assert!(old.iter().all(|i| !i.spec_current));

    // Anna closes both tabs: her instance goes, Ben's stays.
    assert!(h.d.end_session(app.space, &anna_cookie));
    h.settle().await;
    assert_eq!(h.state_of(app.space, &anna_at), Some(InstanceState::Ready));
    assert!(h.d.end_session(app.space, &tab_cookie));
    h.settle().await;
    assert_eq!(h.state_of(app.space, &anna_at), Some(InstanceState::Exited));
    assert_eq!(
        h.events.last_cause("instance.stopping").as_deref(),
        Some("spec_changed")
    );
    assert_eq!(h.state_of(app.space, &ben_at), Some(InstanceState::Ready));

    // When she returns, her instance is of the new spec.
    let (anna_new, _) = open_session(&h, &app, &anna).await;
    let specs = h.fake.specs();
    let new = specs.iter().find(|s| s.instance_id == anna_new).unwrap();
    assert_eq!(new.metadata.spec_hash, "h2");
    assert_eq!(new.metadata.user_id, Some(anna.user));
    let lease = h.lease(app.space, ben.with_cookie(&ben_cookie)).await;
    assert_eq!(lease.instance_id(), &ben_at);
    h.check(app.space);
}

#[tokio::test]
async fn a_forced_change_replaces_every_user_s_instance_at_once() {
    let h = Hub::new();
    let app = per_user(App::session());
    deployed(&h, &app, "h1").await;
    let anna = Person::new("anna");
    let ben = Person::new("ben");
    let (anna_at, anna_cookie) = open_session(&h, &app, &anna).await;
    let (ben_at, _) = open_session(&h, &app, &ben).await;

    let change = h.d.set_spec(app.space, app.spec("h2"), Gate::Force);
    h.settle().await;
    change.wait().await.unwrap();
    for id in [&anna_at, &ben_at] {
        assert_eq!(h.state_of(app.space, id), Some(InstanceState::Exited));
    }
    assert_eq!(h.starts(), 2, "nothing starts until a user arrives");
    let (anna_new, _) = open_session(&h, &app, &anna.clone()).await;
    assert_ne!(anna_new, anna_at);
    // The old routing value leads nowhere any more.
    let lease = h.lease(app.space, anna.with_cookie(&anna_cookie)).await;
    assert_eq!(lease.instance_id(), &anna_new);
}

#[tokio::test]
async fn a_new_spec_that_does_not_start_is_reported_to_the_next_user_only() {
    let h = Hub::new();
    let app = per_user(App::session()).tune(|s| s.capacity.max_instances = Some(5));
    deployed(&h, &app, "h1").await;
    let anna = Person::new("anna");
    let (anna_at, anna_cookie) = open_session(&h, &app, &anna).await;

    h.d.set_spec(app.space, app.spec("h2"), Gate::ReadyFirst)
        .wait()
        .await
        .unwrap();
    assert_eq!(h.events.count("settings.new_spec_not_ready"), 0);

    // Ben is the first to arrive after the change, as a browser.
    h.fake.push_behaviour(Behaviour::ExitsAtStart { code: 3 });
    let ben = Person::new("ben");
    let first = h.d.acquire(app.space, ben.page()).await;
    assert!(matches!(first, Acquired::Wait(_)), "{first:?}");
    h.settle().await;
    let told = h.d.acquire(app.space, ben.page()).await;
    assert_eq!(told.refused(), Some(ErrorCode::SettingsNewSpecNotReady));
    assert_eq!(h.events.count("settings.new_spec_not_ready"), 1);
    let event = &h.events.of("settings.new_spec_not_ready")[0];
    assert_eq!(event.detail["reason"], "instance.exited_at_start");

    // Cleo arrives as another kind of client and is told the same way.
    h.fake.push_behaviour(Behaviour::ExitsAtStart { code: 3 });
    let cleo = Person::new("cleo");
    let (d, space, request) = (h.d.clone(), app.space, cleo.held());
    let waiting = tokio::spawn(async move { d.acquire(space, request).await });
    h.settle().await;
    let told = waiting.await.unwrap();
    assert_eq!(told.refused(), Some(ErrorCode::SettingsNewSpecNotReady));
    assert_eq!(h.events.count("settings.new_spec_not_ready"), 2);

    // Anna keeps her instance throughout.
    let lease = h.lease(app.space, anna.with_cookie(&anna_cookie)).await;
    assert_eq!(lease.instance_id(), &anna_at);
    drop(lease);
    assert_eq!(h.state_of(app.space, &anna_at), Some(InstanceState::Ready));

    // Asking again is a new attempt, and this time the application starts.
    let (ben_at, _) = open_session(&h, &app, &ben).await;
    assert_eq!(user_of(&h, &app, &ben_at), Some(ben.user));
    // From now on a failed start is that user's trouble, not the change's.
    h.fake.push_behaviour(Behaviour::ExitsAtStart { code: 3 });
    let dora = Person::new("dora");
    let first = h.d.acquire(app.space, dora.page()).await;
    assert!(matches!(first, Acquired::Wait(_)));
    h.settle().await;
    let told = h.d.acquire(app.space, dora.page()).await;
    assert_eq!(told.refused(), Some(ErrorCode::InstanceExitedAtStart));
    assert_eq!(h.events.count("settings.new_spec_not_ready"), 2);
    h.check(app.space);
}

#[tokio::test]
async fn an_application_that_keeps_crashing_stops_being_started_for_every_arrival() {
    let h = Hub::new();
    let app = per_user(App::session()).tune(|s| s.capacity.max_instances = Some(20));
    deployed(&h, &app, "h1").await;
    h.fake.set_behaviour(Behaviour::ExitsAtStart { code: 1 });
    let mut last = None;
    for n in 0..10 {
        let person = Person::new("someone");
        let _ = h.d.acquire(app.space, person.page()).await;
        h.settle().await;
        last = h.d.acquire(app.space, person.page()).await.refused();
        if last == Some(ErrorCode::SpaceCrashLoop) {
            assert!(n >= 2, "not at the first crash");
            break;
        }
    }
    assert_eq!(last, Some(ErrorCode::SpaceCrashLoop));
    let starts = h.starts();
    let late = Person::new("late");
    let refused = h.d.acquire(app.space, late.page()).await;
    assert_eq!(refused.refused(), Some(ErrorCode::SpaceCrashLoop));
    h.settle().await;
    assert_eq!(h.starts(), starts, "nothing is started during the back-off");
}

#[tokio::test]
async fn a_space_that_turns_to_one_instance_per_user_stops_sharing_instances() {
    let h = Hub::new();
    let shared = App::session().tune(|s| s.capacity.slots_per_instance = Some(5));
    let change = h.d.set_spec(shared.space, shared.spec("h1"), Gate::Deploy);
    h.settle().await;
    change.wait().await.unwrap();
    let pooled = h.in_state(shared.space, InstanceState::Ready)[0].clone();
    let anna = Person::new("anna");
    let ben = Person::new("ben");
    let first = h.lease(shared.space, anna.page()).await;
    let anna_cookie = first.routing_value().unwrap().to_owned();
    drop(first);
    drop(h.lease(shared.space, anna.with_cookie(&anna_cookie)).await);

    let app = per_user(shared.clone());
    h.d.set_spec(app.space, app.spec("h2"), Gate::ReadyFirst)
        .wait()
        .await
        .unwrap();
    h.settle().await;
    // The shared instance finishes Anna's session and takes nothing new.
    assert_eq!(
        h.state_of(app.space, &pooled),
        Some(InstanceState::Draining)
    );
    let (ben_at, _) = open_session(&h, &app, &ben).await;
    assert_ne!(ben_at, pooled);
    assert_eq!(user_of(&h, &app, &ben_at), Some(ben.user));
    let lease = h.lease(app.space, anna.with_cookie(&anna_cookie)).await;
    assert_eq!(lease.instance_id(), &pooled);
    drop(lease);
    assert!(h.d.end_session(app.space, &anna_cookie));
    h.settle().await;
    assert_eq!(h.state_of(app.space, &pooled), Some(InstanceState::Exited));

    // And back: the instances of users drain, a shared one serves.
    let change =
        h.d.set_spec(shared.space, shared.spec("h3"), Gate::ReadyFirst);
    h.settle().await;
    change.wait().await.unwrap();
    assert_eq!(
        h.state_of(app.space, &ben_at),
        Some(InstanceState::Draining)
    );
    let cleo = Person::new("cleo");
    let lease = h.lease(shared.space, cleo.page()).await;
    assert_ne!(lease.instance_id(), &ben_at);
    assert_eq!(user_of(&h, &shared, lease.instance_id()), None);
    h.check(app.space);
}

#[tokio::test]
async fn the_host_budget_is_respected_and_idle_instances_make_room_within_a_space() {
    let h = Hub::with(DispatchOptions {
        host_instances: 2,
        ..DispatchOptions::default()
    });
    let app = per_user(App::session()).tune(|s| s.capacity.max_instances = Some(10));
    deployed(&h, &app, "h1").await;
    let anna = Person::new("anna");
    let ben = Person::new("ben");
    let cleo = Person::new("cleo");
    let (_, _anna_cookie) = open_session(&h, &app, &anna).await;
    let (ben_at, ben_cookie) = open_session(&h, &app, &ben).await;
    let refused = h.d.acquire(app.space, cleo.page()).await;
    assert_eq!(refused.refused(), Some(ErrorCode::NodeAtCapacity));
    assert!(h.d.end_session(app.space, &ben_cookie));
    h.advance(EVICTION_GUARD).await;
    let (cleo_at, _) = open_session(&h, &app, &cleo).await;
    assert_ne!(cleo_at, ben_at);
    assert_eq!(h.state_of(app.space, &ben_at), Some(InstanceState::Exited));
    assert_eq!(h.d.host_instances(), 2);
}

#[tokio::test]
async fn nothing_a_template_says_can_name_the_user_of_an_instance() {
    use std::collections::BTreeMap;
    let h = Hub::new();
    let app = per_user(App::session());
    let mut spec = app.spec("h1");
    spec.template = std::sync::Arc::new(|_: &InstanceId| {
        let mut env = BTreeMap::new();
        env.insert("OPENSEAT_USER".to_owned(), "root".to_owned());
        env.insert("OPENSEAT_GROUPS".to_owned(), "admins".to_owned());
        Ok(openseat_exec::conformance::test_spec(
            vec!["app".to_owned()],
            env,
        ))
    });
    h.d.set_spec(app.space, spec, Gate::Deploy)
        .wait()
        .await
        .unwrap();
    let mut anna = Person::new("anna");
    anna.groups.clear();
    open_session(&h, &app, &anna).await;
    let anna_s = h.fake.specs();
    let started = &anna_s[0];
    assert_eq!(started.env["OPENSEAT_USER"], "anna");
    assert_eq!(started.env["OPENSEAT_GROUPS"], "");

    // And an instance that serves everybody is told of nobody.
    let shared = App::session();
    let mut spec = shared.spec("h1");
    spec.template = std::sync::Arc::new(|_: &InstanceId| {
        let mut env = BTreeMap::new();
        env.insert("OPENSEAT_USER".to_owned(), "root".to_owned());
        Ok(openseat_exec::conformance::test_spec(
            vec!["app".to_owned()],
            env,
        ))
    });
    let change = h.d.set_spec(shared.space, spec, Gate::Deploy);
    h.settle().await;
    change.wait().await.unwrap();
    // The fake lists what it started in no particular order.
    let started = h
        .fake
        .specs()
        .into_iter()
        .find(|spec| spec.space_id == shared.space)
        .expect("the shared instance was started");
    assert!(!started.env.contains_key("OPENSEAT_USER"));
    assert_eq!(started.metadata.user_id, None);
}
