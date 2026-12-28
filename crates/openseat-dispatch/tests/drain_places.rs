//! A node drains right after an activation raised its space's number
//! (stage 5, piece 5.2e1): its instance waits until the others have
//! replaced it, whether the node knows the new number yet or not, and in
//! whichever order the calls that follow it are answered. The places are
//! those of a real store, whose rule decides.

mod common;

use common::{App, Hub, secs};
use openseat_dispatch::{Gate, InstanceState};
use openseat_store::conformance as fx;
use openseat_store::conformance::members::joined;
use openseat_store::model::PlaceClaim;
use openseat_store::repo::{MemberRepo, PlacementRepo, SpaceRepo, UserRepo};
use openseat_store::sqlite::SqliteStore;
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::id::{InstanceId, NodeId, SpaceId, UserId, VersionId};
use openseat_types::ports::{
    ClaimReason, Claimed, Dropped, PlaceLimits, Placement, PortFuture, Restamped, RunningPlaces,
};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The port of one member over a store, as the Hub's own is. A call can be
/// held before it reaches the store.
struct StorePlaces {
    store: SqliteStore,
    node: NodeId,
    /// The calls held, and how many of each have arrived.
    held: Mutex<BTreeMap<&'static str, usize>>,
    /// The answer of the next stamp is lost, once the store has made it.
    lose_a_stamp: AtomicBool,
}

impl StorePlaces {
    fn hold(&self, call: &'static str) {
        self.held.lock().unwrap().insert(call, 0);
    }

    fn let_go(&self, call: &str) {
        self.held.lock().unwrap().remove(call);
    }

    /// How many calls wait at `call`.
    fn waiting(&self, call: &str) -> usize {
        self.held.lock().unwrap().get(call).copied().unwrap_or(0)
    }

    async fn pass(&self, call: &'static str) {
        if let Some(arrived) = self.held.lock().unwrap().get_mut(call) {
            *arrived += 1;
        }
        while self.held.lock().unwrap().contains_key(call) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
}

impl Placement for StorePlaces {
    fn claim<'a>(
        &'a self,
        space: SpaceId,
        version: VersionId,
        wanted: i64,
        limits: PlaceLimits,
        reason: ClaimReason,
        user: Option<UserId>,
    ) -> PortFuture<'a, Result<Claimed>> {
        Box::pin(async move {
            let claim = PlaceClaim {
                node: self.node.clone(),
                space,
                version,
                wanted,
                limits,
                reason,
                user,
                short_for_ms: u64::MAX,
            };
            Ok(self.store.claim_place(&claim).await?)
        })
    }

    fn give_back<'a>(
        &'a self,
        space: SpaceId,
        version: VersionId,
        wanted: i64,
        user: Option<UserId>,
    ) -> PortFuture<'a, Result<()>> {
        Box::pin(async move {
            Ok(self
                .store
                .release_place(&self.node, space, version, wanted, user)
                .await?)
        })
    }

    fn shrink<'a>(
        &'a self,
        space: SpaceId,
        version: VersionId,
        wanted: i64,
        min: u32,
        user: Option<UserId>,
    ) -> PortFuture<'a, Result<bool>> {
        Box::pin(async move {
            self.pass("shrink").await;
            Ok(self
                .store
                .shrink_place(&self.node, space, version, wanted, min, user)
                .await?)
        })
    }

    fn restamp<'a>(
        &'a self,
        space: SpaceId,
        version: VersionId,
        from: i64,
        to: i64,
        max: u32,
    ) -> PortFuture<'a, Result<Restamped>> {
        Box::pin(async move {
            self.pass("restamp").await;
            let answer = self
                .store
                .restamp_place(&self.node, space, version, from, to, max)
                .await?;
            if self.lose_a_stamp.swap(false, Ordering::SeqCst) {
                return Err(Error::new(ErrorCode::StorageDatabaseUnavailable, "lost"));
            }
            Ok(answer)
        })
    }

    fn declare<'a>(&'a self, space: SpaceId, wanted: i64, min: u32) -> PortFuture<'a, Result<()>> {
        Box::pin(async move {
            self.store.declare_place(space, wanted, min).await?;
            Ok(())
        })
    }

    fn compare<'a>(
        &'a self,
        running: &'a [RunningPlaces],
        unseen: &'a openseat_types::ports::Unseen,
    ) -> PortFuture<'a, Result<Vec<Dropped>>> {
        Box::pin(async move {
            Ok(self
                .store
                .set_own_entries(&self.node, running, unseen)
                .await?)
        })
    }
}

/// Waits until `what` holds; false after ten seconds.
async fn becomes(mut what: impl AsyncFnMut() -> bool) -> bool {
    for _ in 0..5_000 {
        if what().await {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    false
}

/// A node with one instance of a space whose minimum is one, for the
/// number 0. It is the one member SQLite admits, so nothing replaces the
/// instance (the store's own suite has the two members of PostgreSQL).
struct World {
    h: Hub,
    app: App,
    places: Arc<StorePlaces>,
    instance: InstanceId,
    _dir: tempfile::TempDir,
}

impl World {
    async fn new() -> World {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(&dir.path().join("places.db"), 1)
            .await
            .unwrap();
        let node = joined(&store, "drains").await.id;
        store.activate_member(&node).await.unwrap();
        let mut app = App::request().tune(|s| {
            s.capacity.slots_per_instance = Some(1);
            s.capacity.min_instances = Some(1);
            s.capacity.max_instances = Some(4);
        });
        let owner = fx::user("ada");
        store.insert_user(&owner).await.unwrap();
        let space = fx::space("site", &owner);
        store.insert_space(&space).await.unwrap();
        app.space = space.id;
        let places = Arc::new(StorePlaces {
            store,
            node,
            held: Mutex::default(),
            lose_a_stamp: AtomicBool::new(false),
        });
        let h = Hub::new();
        h.d.place_with(places.clone(), Arc::new(|_, _| {}));
        let change = h.d.set_spec(app.space, app.spec("h1"), Gate::Deploy);
        change.wait().await.expect("the deployment succeeds");
        let mut world = World {
            instance: InstanceId::new(),
            h,
            app,
            places,
            _dir: dir,
        };
        world.quiet().await;
        let ready = world.ready();
        assert_eq!(ready.len(), 1);
        world.instance = ready[0].clone();
        assert_eq!(world.own().await, [(0, 1)]);
        world
    }

    fn ready(&self) -> Vec<InstanceId> {
        self.h.in_state(self.app.space, InstanceState::Ready)
    }

    async fn quiet(&self) {
        let mut seen = 0;
        let quiet = becomes(async || {
            seen = if self.h.d.is_quiet() { seen + 1 } else { 0 };
            seen > 5
        });
        assert!(quiet.await, "the dispatcher did not settle");
    }

    async fn run(&self, seconds: u64) {
        for _ in 0..seconds {
            self.h.clock.advance(secs(1));
            self.h.d.poke_all();
            self.quiet().await;
        }
    }

    /// The number and the count of each entry of the node.
    async fn own(&self) -> Vec<(i64, u32)> {
        let entries = self.places.store.entries_of(self.app.space).await.unwrap();
        entries
            .iter()
            .map(|entry| (entry.wanted, entry.count))
            .collect()
    }

    /// An activation raised the number, to `wanted`.
    async fn raise(&self, wanted: i64) {
        let raised = self.places.store.raise_wanted(self.app.space, 1).await;
        assert_eq!(raised.unwrap(), wanted);
    }

    /// The node reads the number, as its poll does.
    fn poll(&self, wanted: i64) {
        self.poll_with(&self.app, wanted);
    }

    fn poll_with(&self, app: &App, wanted: i64) {
        let mut spec = app.spec("h1");
        spec.wanted = wanted;
        drop(self.h.d.set_spec(self.app.space, spec, Gate::ReadyFirst));
    }

    async fn drain(&self) {
        let store = &self.places.store;
        assert!(store.drain_member(&self.places.node, None).await.unwrap());
        self.h.d.begin_drain();
    }

    /// The instance is there, with its place at the new number `wanted`,
    /// and goes once the space's minimum allows it.
    async fn stays_while_the_minimum_needs_it(&self, wanted: i64) {
        self.run(3).await;
        assert_eq!(
            self.ready(),
            std::slice::from_ref(&self.instance),
            "it went at once"
        );
        assert_eq!(self.own().await, [(wanted, 1)]);
        let none = self.app.clone().tune(|s| {
            s.capacity.min_instances = Some(0);
        });
        self.poll_with(&none, wanted);
        self.run(3).await;
        assert_eq!(self.ready(), []);
        assert_eq!(self.own().await, []);
    }
}

/// The drain comes between the activation and the node's poll.
#[tokio::test]
async fn an_instance_waits_for_its_replacement_before_its_node_knows_the_new_number() {
    let w = World::new().await;
    w.raise(1).await;
    w.drain().await;
    w.run(3).await;
    assert_eq!(
        w.ready(),
        std::slice::from_ref(&w.instance),
        "it went at once"
    );
    assert_eq!(w.own().await, [(0, 1)]);
    w.poll(1);
    w.stays_while_the_minimum_needs_it(1).await;
}

/// The drain begins while the place is stamped with the new number: the
/// question whether the instance may go waits for that answer.
#[tokio::test]
async fn an_instance_is_not_asked_about_while_its_place_is_stamped_anew() {
    let w = World::new().await;
    w.places.hold("restamp");
    w.places.hold("shrink");
    w.raise(1).await;
    w.poll(1);
    assert!(becomes(async || w.places.waiting("restamp") == 1).await);
    w.drain().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let asked = w.places.waiting("shrink");
    w.places.let_go("restamp");
    assert!(becomes(async || w.own().await == [(1, 1)]).await);
    w.places.let_go("shrink");
    w.stays_while_the_minimum_needs_it(1).await;
    assert_eq!(asked, 0, "it was asked about under its earlier number");
}

/// The node reads the new number while the question is open: the place is
/// stamped anew once the question is answered.
#[tokio::test]
async fn a_place_is_not_stamped_anew_while_its_instance_is_asked_about() {
    let w = World::new().await;
    w.places.hold("shrink");
    w.raise(1).await;
    w.drain().await;
    assert!(becomes(async || w.places.waiting("shrink") == 1).await);
    w.poll(1);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let own = w.own().await;
    w.places.let_go("shrink");
    w.stays_while_the_minimum_needs_it(1).await;
    assert_eq!(own, [(0, 1)], "stamped anew under an open question");
}

/// The place is stamped with the new number and the answer is lost: the
/// instance has a place all the same, which the node finds by asking again.
#[tokio::test]
async fn an_instance_whose_place_was_stamped_without_an_answer_waits_too() {
    let w = World::new().await;
    w.raise(1).await;
    w.places.lose_a_stamp.store(true, Ordering::SeqCst);
    w.poll(1);
    w.quiet().await;
    assert!(!w.places.lose_a_stamp.load(Ordering::SeqCst));
    assert_eq!(w.own().await, [(1, 1)]);
    w.drain().await;
    w.stays_while_the_minimum_needs_it(1).await;
}

/// The answer of a stamp is lost and the number is raised again before the
/// node asks again: the stamp from the second number to the third finds no
/// instance on the node, so the first number is asked about all the same.
#[tokio::test]
async fn a_lost_stamp_is_asked_about_again_after_a_further_number() {
    let w = World::new().await;
    w.raise(1).await;
    w.places.lose_a_stamp.store(true, Ordering::SeqCst);
    w.poll(1);
    w.quiet().await;
    assert!(!w.places.lose_a_stamp.load(Ordering::SeqCst));
    w.raise(2).await;
    w.poll(2);
    w.quiet().await;
    assert_eq!(w.own().await, [(2, 1)]);
    w.drain().await;
    w.stays_while_the_minimum_needs_it(2).await;
}

/// As before, and the node has not read the third number when it drains:
/// its place is at neither the number it knows nor the row's.
#[tokio::test]
async fn an_instance_stays_whose_place_is_at_a_number_between() {
    let w = World::new().await;
    w.raise(1).await;
    w.places.lose_a_stamp.store(true, Ordering::SeqCst);
    w.poll(1);
    w.quiet().await;
    assert!(!w.places.lose_a_stamp.load(Ordering::SeqCst));
    w.raise(2).await;
    w.drain().await;
    w.quiet().await;
    assert_eq!(w.own().await, [(1, 1)]);
    w.poll(2);
    w.stays_while_the_minimum_needs_it(2).await;
}
