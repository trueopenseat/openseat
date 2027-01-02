//! Placement on Postgres (stage 5, piece 5.2c1): the lock of a space's
//! placement row, its order among the other locks, and the fence of a
//! member's handle. Races are shown with the store's hooks and with what
//! the server says of its locks, not with sleeps.

use super::{Case, NOW, StoreError, case, random_hex};
use openseat_store::conformance as fx;
use openseat_store::conformance::members::{joined, new_member, rule};
use openseat_store::model::{
    Beaten, ClaimReason, Claimed, Entry, JoinRule, Joined, LeaseHeld, Leased, Member, NodeId,
    PlaceClaim, PlaceLimits, Restamped, RunningPlaces,
};
use openseat_store::postgres::{LOCK_PLACEMENT, PgStore, Point};
use openseat_store::repo::{LeaseRepo, MemberRepo, PlacementRepo, SpaceRepo, UserRepo};
use openseat_store::testing_galaxies::UNDO_ON_POSTGRES;
use openseat_types::id::{SpaceId, VersionId};
use sqlx::postgres::PgConnection;
use std::time::Duration;
use tokio::task::JoinHandle;

/// A space of a user of its own.
async fn a_space(store: &PgStore) -> SpaceId {
    let name = format!("s{}", &random_hex()[..12]);
    let owner = fx::user(&name);
    store.insert_user(&owner).await.unwrap();
    let space = fx::space(&name, &owner);
    store.insert_space(&space).await.unwrap();
    space.id
}

async fn a_member(store: &PgStore) -> Member {
    joined(store, &format!("m{}", &random_hex()[..12])).await
}

fn asked(node: &NodeId, space: SpaceId, version: VersionId, max: u32) -> PlaceClaim {
    PlaceClaim {
        short_for_ms: 0,
        node: node.clone(),
        space,
        version,
        wanted: 0,
        limits: PlaceLimits {
            max,
            min: 0,
            one: false,
        },
        reason: ClaimReason::Demand,
        user: None,
    }
}

async fn held(store: &PgStore, node: &NodeId) -> LeaseHeld {
    match store
        .hold_lease("janitor", node, Duration::from_secs(600))
        .await
        .unwrap()
    {
        Leased::Held(held) => held,
        other => panic!("the janitor's lease was not given: {other:?}"),
    }
}

fn unavailable<T: std::fmt::Debug>(answer: Result<T, StoreError>) {
    assert!(
        matches!(answer, Err(StoreError::Unavailable(_))),
        "expected Unavailable, got {answer:?}"
    );
}

/// How many sessions of the case's role wait for a lock: the server says
/// so.
async fn waiting(admin: &mut PgConnection, case: &Case) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM pg_stat_activity
         WHERE usename = $1 AND wait_event_type = 'Lock'",
    )
    .bind(&case.role)
    .fetch_one(&mut *admin)
    .await
    .unwrap()
}

/// Waits, for up to 60 s, until `sessions` sessions wait for a lock.
async fn until_waiting(admin: &mut PgConnection, case: &Case, sessions: i64) {
    for _ in 0..3000 {
        if waiting(admin, case).await >= sessions {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{sessions} sessions did not come to wait for a lock");
}

async fn reached(pause: &mut openseat_store::postgres::Pause, what: &str) {
    tokio::time::timeout(Duration::from_secs(60), pause.reached())
        .await
        .unwrap_or_else(|_| panic!("{what}"));
}

fn no_deadlock(stores: &[&PgStore]) {
    for store in stores {
        let retried = store.retried();
        assert!(!retried.contains(&"40P01"), "a deadlock: {retried:?}");
    }
}

fn total(entries: &[Entry]) -> u32 {
    entries.iter().map(|entry| entry.count).sum()
}

// ---------------------------------------------------------------------
// The kinds table.

/// Calls the write method `method` of placement once, on rows it makes
/// first. False for a method that is not one of them.
pub async fn call(store: &PgStore, method: &str) -> bool {
    const METHODS: [&str; 13] = [
        "claim_place",
        "release_place",
        "shrink_place",
        "restamp_place",
        "declare_place",
        "make_place",
        "raise_wanted",
        "set_own_entries",
        "hold_space",
        "free_space",
        "free_ended_holder",
        "free_drained_holder",
        "take_back_spaces",
    ];
    if !METHODS.contains(&method) {
        return false;
    }
    store.record(false);
    let member = a_member(store).await;
    let space = a_space(store).await;
    let version = VersionId::new();
    let claim = asked(&member.id, space, version, 4);
    if method != "claim_place" {
        assert_eq!(store.claim_place(&claim).await.unwrap(), Claimed::Yes);
    }
    if method == "restamp_place" {
        assert_eq!(store.raise_wanted(space, 0).await.unwrap(), 1);
    }
    store.record(true);
    let id = &member.id;
    match method {
        "claim_place" => assert_eq!(store.claim_place(&claim).await.unwrap(), Claimed::Yes),
        "release_place" => store
            .release_place(id, space, version, 0, None)
            .await
            .unwrap(),
        "shrink_place" => assert!(
            store
                .shrink_place(id, space, version, 0, 0, None)
                .await
                .unwrap()
        ),
        "restamp_place" => assert_eq!(
            store
                .restamp_place(id, space, version, 0, 1, 4)
                .await
                .unwrap(),
            Restamped::Moved { left: 0 }
        ),
        "declare_place" => assert_eq!(store.declare_place(space, 0, 1).await.unwrap(), 0),
        "make_place" => assert_eq!(store.make_place(space).await.unwrap(), 0),
        "raise_wanted" => assert_eq!(store.raise_wanted(space, 0).await.unwrap(), 1),
        "set_own_entries" => assert_eq!(
            store
                .set_own_entries(id, &[], &openseat_types::ports::Unseen::default())
                .await
                .unwrap(),
            Vec::new(),
            "the member runs nothing"
        ),
        "hold_space" => drop(store.hold_space(space, id).await.unwrap()),
        "free_space" => drop(store.free_space(space, id).await.unwrap()),
        "take_back_spaces" => {
            let later = a_member(store).await;
            let wait = Duration::from_secs(600);
            drop(store.take_back_spaces(id, &later.id, wait).await.unwrap());
        }
        "free_drained_holder" => drop(store.free_drained_holder(space, id).await.unwrap()),
        "free_ended_holder" => {
            let Leased::Held(lease) = store
                .hold_lease("janitor", id, Duration::from_secs(60))
                .await
                .unwrap()
            else {
                panic!("the lease was not given");
            };
            let _ = store.free_ended_holder(space, id, &lease).await.unwrap();
        }
        _ => unreachable!(),
    }
    true
}

/// Every write of placement inserts the space's placement row if it is
/// absent and locks it, before anything else; the deletion of a space,
/// which has the space's own guard too, takes that one first (C99, F28).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_placement_row_is_locked_first_and_after_the_space_s_own() {
    let Some(case) = case().await else { return };
    let store = case.open().await;
    for method in [
        "claim_place",
        "release_place",
        "shrink_place",
        "restamp_place",
        "declare_place",
        "make_place",
        "raise_wanted",
        "set_own_entries",
        "hold_space",
        "free_space",
        "free_ended_holder",
        "free_drained_holder",
    ] {
        assert!(call(&store, method).await);
        store.record(false);
        let sent: Vec<String> = store
            .recorded()
            .into_iter()
            .filter(|s| s.method == method)
            .map(|s| s.sql)
            .collect();
        assert_eq!(sent[0], "BEGIN", "{method}");
        assert!(
            sent[1].starts_with("INSERT INTO space_placement"),
            "{method}: {sent:?}"
        );
        assert_eq!(sent[2], LOCK_PLACEMENT, "{method}");
        assert_eq!(sent.last().map(String::as_str), Some("COMMIT"), "{method}");
    }

    let member = a_member(&store).await;
    for method in ["delete_space", "delete_space_cascade"] {
        let space = a_space(&store).await;
        let claim = asked(&member.id, space, VersionId::new(), 4);
        assert_eq!(store.claim_place(&claim).await.unwrap(), Claimed::Yes);
        let revision = store.space(space).await.unwrap().unwrap().revision;
        store.record(true);
        if method == "delete_space" {
            store.delete_space(space, revision).await.unwrap();
        } else {
            store.delete_space_cascade(space, revision).await.unwrap();
        }
        store.record(false);
        let sent: Vec<String> = store
            .recorded()
            .into_iter()
            .filter(|s| s.method == method)
            .map(|s| s.sql)
            .collect();
        let at = |what: &dyn Fn(&str) -> bool| {
            sent.iter()
                .position(|sql| what(sql))
                .unwrap_or_else(|| panic!("{method}: {sent:?}"))
        };
        let own = at(&|sql| sql.contains("FROM spaces") && sql.contains("FOR UPDATE"));
        let placed = at(&|sql| sql.starts_with("INSERT INTO space_placement"));
        assert!(own < placed, "{method}: {sent:?}");
        assert_eq!(sent[placed + 1], LOCK_PLACEMENT, "{method}");
        let first_delete = at(&|sql| {
            sql.starts_with("DELETE FROM placement_entries")
                || sql.starts_with("DELETE FROM bound_instances")
                || sql.starts_with("DELETE FROM space_placement")
        });
        assert!(placed < first_delete, "{method}: {sent:?}");
        assert_eq!(store.entries_of(space).await.unwrap(), Vec::new());
        assert_eq!(store.placement_of(space).await.unwrap(), None);
    }
}

// ---------------------------------------------------------------------
// The lock of the placement row (C84).

/// Sixteen claims of four members at once for a space with a maximum of
/// four. Each is held when it has read the entries. With the placement
/// row's lock one reads at a time, and four are given. Without it all
/// sixteen read before any wrote, and all sixteen are given: on every
/// run, since every one is held until all have read.
async fn sixteen_claims(guarded: bool) {
    let Some(case) = case().await else { return };
    let mut settings = case.settings();
    settings.pool_size = 48;
    settings.lock_timeout = Duration::from_secs(60);
    let store = PgStore::open(&settings, NOW)
        .await
        .expect("the store opens");
    let mut admin = case.admin().await;
    let mut members = Vec::new();
    for _ in 0..4 {
        members.push(a_member(&store).await);
    }
    let space = a_space(&store).await;
    let version = VersionId::new();
    // The row is there: only the lock differs between the two ways.
    assert_eq!(store.declare_place(space, 0, 0).await.unwrap(), 0);
    if !guarded {
        store.without_guard("claim_place");
    }
    // A claim's statements that are not guards are: the placement row, the
    // space, the member's own entries, the member's state, and fifth the
    // counted entries. Held after the fifth, a claim has read the entries
    // and written nothing. (Held after the fourth, as this test once did,
    // a claim read them only after it was released, and it raced the
    // commits of the others: it saw some of them, and was refused.)
    let held_at = Point::AfterStatement(5);
    let mut pauses = Vec::new();
    for _ in 0..(if guarded { 1 } else { 16 }) {
        pauses.push(store.pause("claim_place", held_at));
    }
    let claims: Vec<JoinHandle<Claimed>> = (0..16)
        .map(|n| {
            let store = store.clone();
            let claim = asked(&members[n % 4].id, space, version, 4);
            tokio::spawn(async move { store.claim_place(&claim).await.unwrap() })
        })
        .collect();
    for pause in &mut pauses {
        reached(pause, "a claim read the entries").await;
    }
    if guarded {
        // The others wait for the row the first holds.
        until_waiting(&mut admin, &case, 15).await;
    }
    assert!(claims.iter().all(|claim| !claim.is_finished()));
    assert_eq!(store.entries_of(space).await.unwrap(), Vec::new());
    for pause in &pauses {
        pause.release();
    }
    let mut given = 0;
    for claim in claims {
        match claim.await.unwrap() {
            Claimed::Yes => given += 1,
            Claimed::Full => {}
            other => panic!("{other:?}"),
        }
    }
    let entries = store.entries_of(space).await.unwrap();
    if guarded {
        assert_eq!((given, total(&entries)), (4, 4));
    } else {
        assert_eq!((given, total(&entries)), (16, 16));
    }
    no_deadlock(&[&store]);
}

/// [C92, C100] The janitor frees a space while a later process of the node
/// takes it back: the one that has the placement row's lock is waited for,
/// and the other then finds nothing.
async fn a_freeing_and_a_taking_back(janitor_first: bool) {
    let Some(case) = case().await else { return };
    let store = case.open().await;
    let other = case.open().await;
    let mut watcher = case.admin().await;
    let judge = a_member(&other).await;
    let lease = held(&other, &judge.id).await;
    let earlier = a_member(&store).await;
    let later = a_member(&store).await;
    let space = a_space(&store).await;
    assert_eq!(
        store.hold_space(space, &earlier.id).await.unwrap(),
        Some(earlier.id.clone())
    );
    let Beaten::Is(_, beat_at) = other.beat(&earlier.id, None).await.unwrap() else {
        panic!("the member beats");
    };
    assert!(
        other
            .declare_gone(&earlier.id, beat_at, &lease)
            .await
            .unwrap()
    );
    let freeing = {
        let (other, from) = (other.clone(), earlier.id.clone());
        async move { other.free_ended_holder(space, &from, &lease).await.unwrap() }
    };
    let taking = {
        let (store, from, to) = (store.clone(), earlier.id.clone(), later.id.clone());
        async move {
            store
                .take_back_spaces(&from, &to, Duration::from_secs(600))
                .await
                .unwrap()
        }
    };
    let (freed, taken) = if janitor_first {
        let mut pause = other.pause("free_ended_holder", Point::BeforeCommit);
        let freeing = tokio::spawn(freeing);
        reached(&mut pause, "the freeing came to its commit").await;
        let taking = tokio::spawn(taking);
        until_waiting(&mut watcher, &case, 1).await;
        pause.release();
        (freeing.await.unwrap(), taking.await.unwrap())
    } else {
        let mut pause = store.pause("take_back_spaces", Point::BeforeCommit);
        let taking = tokio::spawn(taking);
        reached(&mut pause, "the taking back came to its commit").await;
        let freeing = tokio::spawn(freeing);
        until_waiting(&mut watcher, &case, 1).await;
        pause.release();
        (freeing.await.unwrap(), taking.await.unwrap())
    };
    let holder = store.holder_of(space).await.unwrap();
    if janitor_first {
        assert_eq!((freed, taken, holder), (true, vec![], None));
    } else {
        assert_eq!(
            (freed, taken, holder),
            (false, vec![space], Some(later.id.clone()))
        );
    }
    no_deadlock(&[&store, &other]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_space_the_janitor_frees_first_is_not_taken_back() {
    a_freeing_and_a_taking_back(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_space_taken_back_first_is_not_freed_by_the_janitor() {
    a_freeing_and_a_taking_back(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sixteen_claims_under_the_lock_keep_the_maximum_of_four() {
    sixteen_claims(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sixteen_claims_without_the_lock_pass_the_maximum_of_four() {
    sixteen_claims(false).await;
}

// ---------------------------------------------------------------------
// The fence (C96).

/// A claim through the handle of a member holds the member's lock, shared,
/// from the read of the member's state to its commit: the declaration that
/// the member is gone waits for it, and the claim, decided while the member
/// stood, commits first (piece 5.2e1). A claim that comes after the
/// declaration reads the member as gone and is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_claim_comes_before_the_declaration_that_waits_for_it() {
    let Some(case) = case().await else { return };
    let store = case
        .open_patient_as("a5210000000000000000000000000001")
        .await;
    let other = case
        .open_patient_as("b5210000000000000000000000000002")
        .await;
    let mut watcher = case.admin().await;
    let janitor = a_member(&other).await;
    let lease = held(&other, &janitor.id).await;
    let member = a_member(&store).await;
    let handle = store.as_member(&member.id);
    let space = a_space(&store).await;
    let version = VersionId::new();
    let claim = asked(&member.id, space, version, 4);
    assert_eq!(handle.claim_place(&claim).await.unwrap(), Claimed::Yes);
    let Beaten::Is(_, beat_at) = other.beat(&member.id, None).await.unwrap() else {
        panic!("the member beats");
    };

    let mut pause = store.pause("claim_place", Point::BeforeCommit);
    let claiming = {
        let (handle, claim) = (handle.clone(), claim.clone());
        tokio::spawn(async move { handle.claim_place(&claim).await })
    };
    reached(&mut pause, "the claim came to its commit").await;
    // The claim holds the member's lock: the declaration waits for it.
    let declaring = {
        let (other, id, lease) = (other.clone(), member.id.clone(), lease.clone());
        tokio::spawn(async move { other.declare_gone(&id, beat_at, &lease).await })
    };
    until_waiting(&mut watcher, &case, 1).await;
    assert!(!declaring.is_finished());
    pause.release();
    assert_eq!(claiming.await.unwrap().unwrap(), Claimed::Yes);
    assert!(declaring.await.unwrap().unwrap());
    let entries = other.entries_of(space).await.unwrap();
    assert_eq!(total(&entries), 2, "{entries:?}");
    // A claim after the declaration is refused, and so is any later call
    // through the handle.
    assert_eq!(handle.claim_place(&claim).await.unwrap(), Claimed::Full);
    unavailable(
        handle
            .release_place(&member.id, space, version, 0, None)
            .await,
    );
    unavailable(
        handle
            .set_own_entries(&member.id, &[], &openseat_types::ports::Unseen::default())
            .await,
    );
    unavailable(handle.raise_wanted(space, 0).await);
    assert_eq!(total(&other.entries_of(space).await.unwrap()), 2);
    assert_eq!(other.wanted_of(&[space]).await.unwrap(), vec![(space, 0)]);
    // What it claimed before goes when it is cleaned.
    let report = other
        .clean_member(&member.id, &lease)
        .await
        .unwrap()
        .expect("the member is cleaned");
    assert_eq!((report.places, report.bound), (2, 0));
    assert_eq!(other.entries_of(space).await.unwrap(), Vec::new());
    no_deadlock(&[&store, &other]);
}

// ---------------------------------------------------------------------
// The order of the locks (C115(2)).

/// A claim holds the row of the member's entry before its commit asks
/// for the member's lock. The succession, which ends the member under
/// that lock held alone, takes the member's entries first: whichever of
/// the two is held with its locks taken, the other waits for the first
/// of them, and none meets a deadlock.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_claim_and_the_member_s_succession_meet_no_deadlock() {
    let Some(case) = case().await else { return };
    let store = case
        .open_patient_as("a5210000000000000000000000000003")
        .await;
    let other = case
        .open_patient_as("b5210000000000000000000000000004")
        .await;
    let mut watcher = case.admin().await;
    // A space the member holds is moved to the successor as well
    // (`MOVE_HELD`), and its row is locked in the claim's order.
    for (claim_first, holds) in [(true, false), (false, false), (true, true), (false, true)] {
        let name = format!("node-{claim_first}-{holds}");
        let member = joined(&store, &name).await;
        let handle = store.as_member(&member.id);
        let space = a_space(&store).await;
        let version = VersionId::new();
        let mut claim = asked(&member.id, space, version, 4);
        claim.limits.one = holds;
        assert_eq!(handle.claim_place(&claim).await.unwrap(), Claimed::Yes);
        let successor = new_member(&name);
        let succeeding = JoinRule {
            succeeds: Some(member.id.clone()),
            ..rule()
        };
        let claiming = async move { handle.claim_place(&claim).await };
        let joining = {
            let (other, successor) = (other.clone(), successor.clone());
            async move { other.join_member(&successor, &succeeding).await }
        };
        let (claimed, joined) = if claim_first {
            let mut pause = store.pause("claim_place", Point::BeforeCommit);
            let claiming = tokio::spawn(claiming);
            reached(&mut pause, "the claim came to its commit").await;
            let joining = tokio::spawn(joining);
            // The succession waits for the entry's row.
            until_waiting(&mut watcher, &case, 1).await;
            assert!(!joining.is_finished());
            pause.release();
            (claiming.await.unwrap(), joining.await.unwrap())
        } else {
            let mut pause = other.pause("join_member", Point::BeforeCommit);
            let joining = tokio::spawn(joining);
            reached(&mut pause, "the succession came to its commit").await;
            let claiming = tokio::spawn(claiming);
            // The claim waits for the entry's row.
            until_waiting(&mut watcher, &case, 1).await;
            assert!(!claiming.is_finished());
            pause.release();
            (claiming.await.unwrap(), joining.await.unwrap())
        };
        assert!(matches!(joined.unwrap(), Joined::Member(_)));
        let entries = other.entries_of(space).await.unwrap();
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert_eq!(entries[0].owner, successor.id, "{entries:?}");
        assert_eq!(
            other.holder_of(space).await.unwrap(),
            holds.then(|| successor.id.clone()),
            "the held space goes to the successor"
        );
        if claim_first {
            // The claim was the member's while it stood, and moved.
            assert_eq!(claimed.unwrap(), Claimed::Yes);
            assert_eq!(entries[0].count, 2);
        } else {
            // The claim waited for the entry's row, which the succession
            // had locked first; the member was replaced when it came to
            // look at its state.
            assert_eq!(claimed.unwrap(), Claimed::Full);
            assert_eq!(entries[0].count, 1);
        }
    }
    no_deadlock(&[&store, &other]);
}

/// The cleaning of a member takes no lock of the member: it waits for a
/// claim of the member that holds an entry's row, and the claim, which
/// then finds its member ended, writes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_claim_and_the_member_s_cleaning_meet_no_deadlock() {
    let Some(case) = case().await else { return };
    let store = case
        .open_patient_as("a5210000000000000000000000000005")
        .await;
    let other = case
        .open_patient_as("b5210000000000000000000000000006")
        .await;
    let mut watcher = case.admin().await;
    let janitor = a_member(&other).await;
    let as_janitor = other.as_member(&janitor.id);
    let lease = held(&as_janitor, &janitor.id).await;
    for claim_first in [true, false] {
        let member = a_member(&store).await;
        let handle = store.as_member(&member.id);
        let space = a_space(&store).await;
        let version = VersionId::new();
        let claim = asked(&member.id, space, version, 4);
        assert_eq!(handle.claim_place(&claim).await.unwrap(), Claimed::Yes);
        let Beaten::Is(_, beat_at) = other.beat(&member.id, None).await.unwrap() else {
            panic!("the member beats");
        };
        let claiming = async move { handle.claim_place(&claim).await };
        let cleaning = {
            let (by, id, lease) = (as_janitor.clone(), member.id.clone(), lease.clone());
            async move { by.clean_member(&id, &lease).await }
        };
        let declared = async |by: &PgStore| {
            assert!(by.declare_gone(&member.id, beat_at, &lease).await.unwrap());
        };
        let (claimed, cleaned) = if claim_first {
            let mut pause = store.pause("claim_place", Point::BeforeCommit);
            let claiming = tokio::spawn(claiming);
            reached(&mut pause, "the claim came to its commit").await;
            // The declaration waits for the member's lock, which the
            // claim holds, shared.
            let declaring = {
                let (by, lease) = (as_janitor.clone(), lease.clone());
                let id = member.id.clone();
                tokio::spawn(async move { by.declare_gone(&id, beat_at, &lease).await })
            };
            until_waiting(&mut watcher, &case, 1).await;
            assert!(!declaring.is_finished());
            pause.release();
            let claimed = claiming.await.unwrap();
            assert!(declaring.await.unwrap().unwrap());
            (claimed, tokio::spawn(cleaning).await.unwrap())
        } else {
            declared(&as_janitor).await;
            let mut pause = other.pause("clean_member", Point::BeforeCommit);
            let cleaning = tokio::spawn(cleaning);
            reached(&mut pause, "the cleaning came to its commit").await;
            // A claim of a member that is gone waits for the entry rows
            // that the cleaning holds (they come before the member's
            // lock, C94), and is refused when it has them.
            let claiming = tokio::spawn(claiming);
            until_waiting(&mut watcher, &case, 1).await;
            assert!(!claiming.is_finished());
            pause.release();
            let claimed = claiming.await.unwrap();
            (claimed, cleaning.await.unwrap())
        };
        let report = cleaned.unwrap().expect("the member is cleaned");
        if claim_first {
            // The claim was decided while the member stood: it commits.
            assert_eq!(claimed.unwrap(), Claimed::Yes);
            assert_eq!(report.places, 2);
        } else {
            assert_eq!(claimed.unwrap(), Claimed::Full);
            assert_eq!(report.places, 1);
        }
        assert_eq!(other.entries_of(space).await.unwrap(), Vec::new());
    }
    no_deadlock(&[&store, &other]);
}

/// A member's orderly stop holds the member's lock alone, and a claim of
/// the member that holds an entry's row will ask for that lock: the stop
/// does not wait for the row. It leaves it; the row counts for nothing,
/// and goes with the member's own row.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_claim_and_the_member_s_orderly_stop_meet_no_deadlock() {
    let Some(case) = case().await else { return };
    let store = case
        .open_patient_as("a5210000000000000000000000000007")
        .await;
    let other = case
        .open_patient_as("b5210000000000000000000000000008")
        .await;
    let mut watcher = case.admin().await;
    let janitor = a_member(&other).await;
    let lease = held(&other, &janitor.id).await;
    for claim_first in [true, false] {
        let member = a_member(&store).await;
        let handle = store.as_member(&member.id);
        let space = a_space(&store).await;
        let version = VersionId::new();
        let claim = asked(&member.id, space, version, 1);
        assert_eq!(handle.claim_place(&claim).await.unwrap(), Claimed::Yes);
        let again = PlaceClaim {
            short_for_ms: 0,
            limits: PlaceLimits {
                max: 4,
                min: 0,
                one: false,
            },
            ..claim.clone()
        };
        let claiming = {
            let handle = handle.clone();
            async move { handle.claim_place(&again).await }
        };
        let leaving = {
            let (handle, id) = (handle.clone(), member.id.clone());
            async move { handle.leave_member(&id, false).await }
        };
        if claim_first {
            let mut pause = store.pause("claim_place", Point::BeforeCommit);
            let claiming = tokio::spawn(claiming);
            reached(&mut pause, "the claim came to its commit").await;
            // The stop waits for the member's lock, which the claim holds,
            // shared; the claim commits first, and the stop removes what
            // the member has.
            let leaving = tokio::spawn(leaving);
            until_waiting(&mut watcher, &case, 1).await;
            assert!(!leaving.is_finished());
            pause.release();
            assert_eq!(claiming.await.unwrap().unwrap(), Claimed::Yes);
            assert!(leaving.await.unwrap().unwrap());
            let entries = other.entries_of(space).await.unwrap();
            assert_eq!(total(&entries), 0, "{entries:?}");
            let late = asked(&janitor.id, space, version, 1);
            assert_eq!(other.claim_place(&late).await.unwrap(), Claimed::Yes);
            // It goes with the member's row.
            let ended = other.member(&member.id).await.unwrap().unwrap();
            let removed = other
                .delete_ended_members(ended.ended_at.unwrap() + 1, &lease)
                .await
                .unwrap();
            assert!(removed >= 1);
            let entries = other.entries_of(space).await.unwrap();
            assert_eq!(entries.len(), 1, "{entries:?}");
            assert_eq!(entries[0].owner, janitor.id);
        } else {
            let mut pause = store.pause("leave_member", Point::BeforeCommit);
            let leaving = tokio::spawn(leaving);
            reached(&mut pause, "the stop came to its commit").await;
            let claiming = tokio::spawn(claiming);
            // The claim waits for the entry's row, which the stop removed.
            until_waiting(&mut watcher, &case, 1).await;
            assert!(!claiming.is_finished());
            pause.release();
            assert!(leaving.await.unwrap().unwrap());
            // The member that stopped is read as ended, in the body.
            assert_eq!(claiming.await.unwrap().unwrap(), Claimed::Full);
            assert_eq!(other.entries_of(space).await.unwrap(), Vec::new());
        }
    }
    no_deadlock(&[&store, &other]);
}

/// The comparison of a member that runs nothing of a space it has no
/// entry of leaves no row behind, and one for a space that was deleted
/// writes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_comparison_that_changes_nothing_keeps_no_row() {
    let Some(case) = case().await else { return };
    let store = case.open().await;
    let member = a_member(&store).await;
    let space = a_space(&store).await;
    let version = VersionId::new();
    let runs = [RunningPlaces {
        space,
        version,
        wanted: 0,
        user: None,
        count: 1,
        unplaced: 0,
    }];
    let dropped = store
        .set_own_entries(&member.id, &runs, &openseat_types::ports::Unseen::default())
        .await
        .unwrap();
    assert_eq!(dropped.len(), 1);
    assert_eq!(dropped[0].lacking, 1);
    assert_eq!(store.placement_of(space).await.unwrap(), None);
    let nowhere = [RunningPlaces {
        space: SpaceId::new(),
        ..runs[0]
    }];
    assert_eq!(
        store
            .set_own_entries(
                &member.id,
                &nowhere,
                &openseat_types::ports::Unseen::default()
            )
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(store.placement_of(nowhere[0].space).await.unwrap(), None);
}

/// [C131 round b] A handle that writes as a member writes that member's
/// places only: a claim, a release, a scaling down and a restamp that name
/// another node are refused, and nothing is written.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_s_handle_writes_the_places_of_that_member_only() {
    let Some(case) = case().await else { return };
    let store = case.open().await;
    let (mine, other) = (a_member(&store).await, a_member(&store).await);
    let handle = store.as_member(&mine.id);
    let space = a_space(&store).await;
    let version = VersionId::new();
    let refused = |answer: Result<(), StoreError>| {
        assert!(
            matches!(answer, Err(StoreError::Invalid(_))),
            "expected Invalid, got {answer:?}"
        );
    };
    refused(
        handle
            .claim_place(&asked(&other.id, space, version, 4))
            .await
            .map(|_| ()),
    );
    refused(
        handle
            .release_place(&other.id, space, version, 0, None)
            .await,
    );
    refused(
        handle
            .shrink_place(&other.id, space, version, 0, 0, None)
            .await
            .map(|_| ()),
    );
    refused(
        handle
            .restamp_place(&other.id, space, version, 0, 1, 4)
            .await
            .map(|_| ()),
    );
    assert!(store.entries_of(space).await.unwrap().is_empty());
    // Its own member's are written as before.
    assert_eq!(
        handle
            .claim_place(&asked(&mine.id, space, version, 4))
            .await
            .unwrap(),
        Claimed::Yes
    );
}

/// [C159, C158(4)] A draining member that has a row of a user's own
/// instance and no placement entry (an instance that runs without a
/// place, as after an adoption) still counts for the confirmation of a
/// second node.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_draining_member_with_a_bound_instance_and_no_entry_counts_for_the_confirmation() {
    use openseat_store::model::MemberActivated;
    let Some(case) = case().await else { return };
    let store = case.open().await;
    let alpha = joined(&store, "alpha").await;
    store.activate_member(&alpha.id).await.unwrap();
    let mut admin = case.admin().await;
    sqlx::query(
        "INSERT INTO bound_instances (space_id, user_id, node_id, count)
         VALUES ('s-bound', 'u-bound', $1, 1)",
    )
    .bind(alpha.id.as_str())
    .execute(&mut admin)
    .await
    .unwrap();
    // The member that drains is not the last that is active; the other
    // one stops, and the confirmation is in.
    let gamma = joined(&store, "gamma").await;
    store
        .confirm_several_nodes(openseat_types::id::UserId::new())
        .await
        .unwrap();
    assert!(store.witness_member(&gamma.id, &alpha.id).await.unwrap());
    store.activate_member(&gamma.id).await.unwrap();
    assert!(store.drain_member(&alpha.id, None).await.unwrap());
    assert!(store.leave_member(&gamma.id, false).await.unwrap());
    let beta = joined(&store, "beta").await;
    assert_eq!(
        store.activate_member(&beta.id).await.unwrap(),
        MemberActivated::NotSeen,
        "the draining member still has a user's own instance"
    );
    sqlx::query("DELETE FROM bound_instances WHERE node_id = $1")
        .bind(alpha.id.as_str())
        .execute(&mut admin)
        .await
        .unwrap();
    assert_eq!(
        store.activate_member(&beta.id).await.unwrap(),
        MemberActivated::Yes
    );
}

// ---------------------------------------------------------------------
// A drain and a claim (stage 5, piece 5.2e1).

/// M-a: a claim reads the member's state under the member's lock, shared,
/// to its commit. A drain that comes between the read and the commit
/// waits for it, so that no claim commits for a member that drains
/// first; the next claim reads the drain and is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_drain_waits_for_a_claim_that_read_the_member_as_active() {
    let Some(case) = case().await else { return };
    let store = case
        .open_patient_as("a5210000000000000000000000000051")
        .await;
    let other = case
        .open_patient_as("b5210000000000000000000000000052")
        .await;
    let mut watcher = case.admin().await;
    let alpha = a_member(&store).await;
    store.activate_member(&alpha.id).await.unwrap();
    let beta = a_member(&store).await;
    store
        .confirm_several_nodes(openseat_types::id::UserId::new())
        .await
        .unwrap();
    assert!(store.witness_member(&beta.id, &alpha.id).await.unwrap());
    store.activate_member(&beta.id).await.unwrap();
    let space = a_space(&store).await;
    let version = VersionId::new();
    let claim = asked(&alpha.id, space, version, 4);
    let mut pause = store.pause("claim_place", Point::BeforeCommit);
    let claiming = {
        let (store, claim) = (store.clone(), claim.clone());
        tokio::spawn(async move { store.claim_place(&claim).await })
    };
    reached(&mut pause, "the claim came to its commit").await;
    let draining = {
        let (other, node) = (other.clone(), alpha.id.clone());
        tokio::spawn(async move { other.drain_member(&node, None).await })
    };
    until_waiting(&mut watcher, &case, 1).await;
    pause.release();
    assert_eq!(claiming.await.unwrap().unwrap(), Claimed::Yes);
    assert!(draining.await.unwrap().unwrap());
    assert_ne!(store.claim_place(&claim).await.unwrap(), Claimed::Yes);
    no_deadlock(&[&store, &other]);
}

/// [6.3-A, C37, M7] A counted insert of a pod's row takes its locks in the
/// one order: the space's row (shared), its placement row, and the
/// backend's record last; a claim of a place takes the first two in that
/// order and never the backend's record. So a claim and an insert, for one
/// space or two, never wait on each other in a circle.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_counted_insert_takes_the_space_then_its_placement_then_the_backend() {
    use openseat_store::model::{Inserted, Room};
    use openseat_store::repo::RemoteRepo;
    let Some(case) = case().await else { return };
    let store = case.open().await;
    let member = a_member(&store).await;
    let space = a_space(&store).await;
    let version = VersionId::new();
    store.record(true);
    assert_eq!(
        store
            .claim_place(&asked(&member.id, space, version, 4))
            .await
            .unwrap(),
        Claimed::Yes
    );
    let mut row = fx::remote::instance(member.id.as_str(), 1);
    row.space_id = space;
    let room = Room {
        max_instances: 4,
        max_memory: None,
        memory: 0,
    };
    assert_eq!(
        store
            .insert_counted_remote_instance(&row, &room)
            .await
            .unwrap(),
        Inserted::Stored
    );
    store.record(false);
    // `recorded` forgets what it gives: taken once, for both methods.
    let sent = store.recorded();
    let of = |method: &str| -> Vec<String> {
        sent.iter()
            .filter(|s| s.method == method)
            .map(|s| s.sql.clone())
            .collect()
    };
    let claim = of("claim_place");
    assert!(
        claim.iter().all(|sql| !sql.contains("remote_capacity")),
        "a claim takes no backend's record: {claim:?}"
    );
    let insert = of("insert_counted_remote_instance");
    let at = |what: &dyn Fn(&str) -> bool| {
        insert
            .iter()
            .position(|sql| what(sql))
            .unwrap_or_else(|| panic!("{insert:?}"))
    };
    let space_row = at(&|sql| sql.contains("FROM spaces") && sql.contains("FOR SHARE"));
    let placement = at(&|sql| sql.contains("FROM space_placement") && sql.contains("FOR UPDATE"));
    let backend = at(&|sql| sql.contains("FROM remote_capacity") && sql.contains("FOR UPDATE"));
    let count = at(&|sql| sql.contains("count(*)"));
    let stored = at(&|sql| sql.trim_start().starts_with("INSERT INTO remote_instances"));
    assert!(
        space_row < placement && placement < backend && backend < count && count < stored,
        "{insert:?}"
    );
    // No placement row is made for a space that has none.
    let lone = a_space(&store).await;
    let mut other = fx::remote::instance(member.id.as_str(), 1);
    other.space_id = lone;
    assert_eq!(
        store
            .insert_counted_remote_instance(&other, &room)
            .await
            .unwrap(),
        Inserted::Stored
    );
    let mut admin = case.admin().await;
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM space_placement WHERE space_id = $1")
        .bind(lone.to_string())
        .fetch_one(&mut admin)
        .await
        .unwrap();
    assert_eq!(rows, 0);
}

/// [6.3-A, C37] Two Hub processes (two stores on one database) that insert
/// pods' rows of one backend at once never pass its `max_instances` or its
/// `max_memory`: the count and the insert are one step under the backend's
/// record, whichever process writes. A busy process is not refused while
/// the other is idle: the limit is the backend's, not a share of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_processes_inserting_at_once_never_pass_the_backends_limits() {
    use openseat_store::model::{Inserted, Room};
    use openseat_store::repo::RemoteRepo;
    let Some(case) = case().await else { return };
    let (one, two) = (case.open().await, case.open().await);
    for (limits, expected) in [
        // By the count: three of twelve.
        (
            Room {
                max_instances: 3,
                max_memory: None,
                memory: 100,
            },
            3,
        ),
        // By the memory: two of twelve (100 each, at most 250).
        (
            Room {
                max_instances: 100,
                max_memory: Some(250),
                memory: 100,
            },
            2,
        ),
    ] {
        // The whole id: its first digits are the time, the same for both limits
        // when the first is done quickly.
        let backend = format!("k{}", random_hex());
        let mut tasks = Vec::new();
        for i in 0..12 {
            let store = if i % 2 == 0 { one.clone() } else { two.clone() };
            let mut row = fx::remote::instance(if i % 2 == 0 { "hub-a" } else { "hub-b" }, 1);
            row.backend = backend.clone();
            row.space_id = SpaceId::new();
            tasks.push(tokio::spawn(async move {
                store
                    .insert_counted_remote_instance(&row, &limits)
                    .await
                    .unwrap()
            }));
        }
        let mut stored = 0;
        for task in tasks {
            if task.await.unwrap() == Inserted::Stored {
                stored += 1;
            }
        }
        assert_eq!(stored, expected, "{limits:?}");
        let open = one.remote_instances(Some(&backend), true).await.unwrap();
        assert_eq!(open.len(), expected);
        // One process alone may use the whole room the other leaves.
        let mut more = fx::remote::instance("hub-a", 1);
        more.backend = backend.clone();
        assert_eq!(
            one.insert_counted_remote_instance(&more, &limits)
                .await
                .unwrap(),
            Inserted::Full
        );
    }
}

/// [6.3-A, C37, L2] Migration 37 on PostgreSQL backfills what each open
/// row made before it takes, as on SQLite: a counted insert after it
/// counts those rows' memory; a closed row counts none.
#[tokio::test]
async fn the_open_rows_before_migration_37_count_their_pods_memory() {
    use openseat_store::model::{Inserted, RemoteState, Room};
    use openseat_store::repo::RemoteRepo;
    fn sent_with(limits: &[&str]) -> String {
        let containers: Vec<serde_json::Value> = limits
            .iter()
            .map(|m| serde_json::json!({ "name": "c", "resources": { "limits": { "memory": m } } }))
            .collect();
        serde_json::json!({ "pod": { "kind": "Pod", "spec": { "containers": containers } } })
            .to_string()
    }

    let Some(case) = case().await else { return };
    let store = case.open().await;
    let gib = 1u64 << 30;
    let pod = gib + (64u64 << 20);
    for (state, text) in [
        (RemoteState::Ready, sent_with(&[&gib.to_string(), "64Mi"])),
        (RemoteState::Creating, sent_with(&["1Gi", "65536Ki"])),
        (RemoteState::Closed, sent_with(&["1Gi", "64Mi"])),
    ] {
        let mut row = fx::remote::instance("member-a", 1);
        row.state = state;
        row.sent_pod = Some(text);
        assert!(store.insert_remote_instance(&row).await.unwrap());
    }
    store.close().await;
    drop(store);
    let mut admin = case.admin().await;
    sqlx::raw_sql(UNDO_ON_POSTGRES)
        .execute(&mut admin)
        .await
        .unwrap();
    sqlx::raw_sql(
        "DROP TABLE roles; DROP TABLE access_revision; \
         ALTER TABLE groups DROP COLUMN server_role; \
         DELETE FROM schema_migrations WHERE number = 39; \
         DROP TABLE hub_lock; DELETE FROM schema_migrations WHERE number = 38; \
         DROP INDEX remote_instances_member; DROP TABLE remote_room; \
         DROP TABLE remote_capacity; DELETE FROM schema_migrations WHERE number = 37",
    )
    .execute(&mut admin)
    .await
    .unwrap();
    drop(admin);
    let store = case.open().await;
    let room = |memory| Room {
        max_instances: 100,
        max_memory: Some(2 * pod + 100),
        memory,
    };
    let mut row = fx::remote::instance("member-b", 1);
    assert_eq!(
        store
            .insert_counted_remote_instance(&row, &room(100))
            .await
            .unwrap(),
        Inserted::Stored
    );
    row.id = openseat_types::id::InstanceId::new();
    assert_eq!(
        store
            .insert_counted_remote_instance(&row, &room(1))
            .await
            .unwrap(),
        Inserted::Full,
        "the rows made before the migration count no memory"
    );
}
