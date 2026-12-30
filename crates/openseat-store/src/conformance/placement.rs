//! Where the instances of a space run among the members of a cluster
//! (stage 5, piece 5.2c1; C84, C99, C111, C126).
//!
//! The cases at the top hold on every database. Those under "Several
//! members" need two members that are not ended at once, which only a
//! database that several Hubs use can have.

use super::integrations::{attachment_of, integration};
use super::members::{joined, new_member, rule};
use super::runs::job_plan;
use super::{T0, alias, bundle, space, user, version};
use crate::model::{
    Beaten, BelowMinimum, ClaimReason, Claimed, Dropped, EndedWhy, Entry, Integration, JoinRule,
    Joined, LeaseHeld, Leased, Member, MemberActivated, NodeId, PlaceClaim, PlaceLimits,
    RemoteInstance, Restamped, RunningPlaces, SecretChange, Space, SpaceKind, User, Version,
};
use crate::repo::{Store, StoreError};
use openseat_types::api::hub_socket::AttachedAs;
use openseat_types::id::{SpaceId, UserId, VersionId};
use std::time::Duration;

/// A space named `name`, of a user of the same name.
async fn a_space<S: Store>(store: &S, name: &str) -> SpaceId {
    let owner = user(name);
    store.insert_user(&owner).await.unwrap();
    let row = space(name, &owner);
    store.insert_space(&row).await.unwrap();
    row.id
}

/// The first member: it needs no witness.
async fn first<S: Store>(store: &S, name: &str) -> Member {
    let member = joined(store, name).await;
    assert_eq!(
        store.activate_member(&member.id).await.unwrap(),
        MemberActivated::Yes
    );
    member
}

/// A further member, seen by `witness` and active.
async fn further<S: Store>(store: &S, name: &str, witness: &Member) -> Member {
    let member = joined(store, name).await;
    super::members::confirmed(store).await;
    assert!(store.witness_member(&member.id, &witness.id).await.unwrap());
    assert_eq!(
        store.activate_member(&member.id).await.unwrap(),
        MemberActivated::Yes
    );
    member
}

async fn janitor<S: Store>(store: &S, holder: &Member) -> LeaseHeld {
    match store
        .hold_lease("janitor", &holder.id, Duration::from_secs(60))
        .await
        .unwrap()
    {
        Leased::Held(held) => held,
        other => panic!("the janitor's lease was not given: {other:?}"),
    }
}

/// Declares `member` gone, as the janitor does.
async fn gone<S: Store>(store: &S, member: &Member, lease: &LeaseHeld) {
    let Beaten::Is(_, beat_at) = store.beat(&member.id, None).await.unwrap() else {
        panic!("the member beats");
    };
    assert!(
        store
            .declare_gone(&member.id, beat_at, lease)
            .await
            .unwrap()
    );
}

/// A claim of `node` for the number `wanted`.
fn asked(
    node: &Member,
    space: SpaceId,
    version: VersionId,
    wanted: i64,
    (max, min): (u32, u32),
    reason: ClaimReason,
) -> PlaceClaim {
    PlaceClaim {
        short_for_ms: 0,
        node: node.id.clone(),
        space,
        version,
        wanted,
        limits: PlaceLimits {
            max,
            min,
            one: false,
        },
        reason,
        user: None,
    }
}

async fn claim<S: Store>(
    store: &S,
    node: &Member,
    space: SpaceId,
    version: VersionId,
    wanted: i64,
    limits: (u32, u32),
    reason: ClaimReason,
) -> Claimed {
    store
        .claim_place(&asked(node, space, version, wanted, limits, reason))
        .await
        .unwrap()
}

async fn revision<S: Store>(store: &S, space: SpaceId) -> i64 {
    store
        .placement_of(space)
        .await
        .unwrap()
        .expect("the space's row")
        .revision
}

fn entry(space: SpaceId, owner: &NodeId, version: VersionId, wanted: i64, count: u32) -> Entry {
    Entry {
        space,
        owner: owner.clone(),
        version,
        wanted,
        count,
    }
}

// ---------------------------------------------------------------------
// On every database.

/// A claim adds one. The space's row is made when it is first needed,
/// and its `revision` moves with every decision that changed something.
pub async fn a_claim_adds_one<S: Store>(store: &S) {
    let alpha = first(store, "alpha").await;
    let site = a_space(store, "site").await;
    let one = VersionId::new();
    assert_eq!(store.placement_of(site).await.unwrap(), None);
    assert_eq!(store.entries_of(site).await.unwrap(), Vec::new());

    let demand = ClaimReason::Demand;
    assert_eq!(
        claim(store, &alpha, site, one, 0, (2, 0), demand).await,
        Claimed::Yes
    );
    assert_eq!(
        store.entries_of(site).await.unwrap(),
        vec![entry(site, &alpha.id, one, 0, 1)]
    );
    let row = store.placement_of(site).await.unwrap().expect("the row");
    assert_eq!((row.space, row.wanted, row.minimum), (site, 0, 0));
    assert_eq!(row.holder, None);
    let after_one = row.revision;

    assert_eq!(
        claim(store, &alpha, site, one, 0, (2, 0), demand).await,
        Claimed::Yes
    );
    assert_eq!(
        store.entries_of(site).await.unwrap(),
        vec![entry(site, &alpha.id, one, 0, 2)]
    );
    let after_two = revision(store, site).await;
    assert!(after_two > after_one);

    // A refusal changes nothing, the revision neither.
    assert_eq!(
        claim(store, &alpha, site, one, 0, (2, 0), demand).await,
        Claimed::Full
    );
    assert_eq!(revision(store, site).await, after_two);

    // Another version of the space has a row of its own.
    let two = VersionId::new();
    assert_eq!(
        claim(store, &alpha, site, two, 0, (2, 0), ClaimReason::Candidate).await,
        Claimed::Yes
    );
    let mut expected = vec![
        entry(site, &alpha.id, one, 0, 2),
        entry(site, &alpha.id, two, 0, 1),
    ];
    expected.sort_by_key(|entry| entry.version.to_string());
    assert_eq!(store.entries_of(site).await.unwrap(), expected);
    assert_eq!(store.entries_all().await.unwrap(), expected);
    let after_three = revision(store, site).await;
    assert!(after_three > after_two);

    // Giving back subtracts one, and removes the row at none.
    store
        .release_place(&alpha.id, site, two, 0, None)
        .await
        .unwrap();
    assert_eq!(
        store.entries_of(site).await.unwrap(),
        vec![entry(site, &alpha.id, one, 0, 2)]
    );
    let after_four = revision(store, site).await;
    assert!(after_four > after_three);
    // What is not there is given back without a change.
    store
        .release_place(&alpha.id, site, two, 0, None)
        .await
        .unwrap();
    assert_eq!(revision(store, site).await, after_four);

    // A space that does not exist has no place, and gets no row.
    let nowhere = SpaceId::new();
    assert_eq!(
        claim(store, &alpha, nowhere, one, 0, (2, 0), demand).await,
        Claimed::Full
    );
    assert_eq!(store.placement_of(nowhere).await.unwrap(), None);
    // Nor has one that is no member.
    let stranger = Member {
        id: NodeId::new(),
        ..alpha.clone()
    };
    let quiet = a_space(store, "quiet").await;
    assert_eq!(
        claim(store, &stranger, quiet, one, 0, (2, 0), demand).await,
        Claimed::Full
    );
    assert_eq!(store.entries_of(quiet).await.unwrap(), Vec::new());
}

/// The maximum (C99): the claim after `max` current entries answers
/// `Full`; entries that are not current are allowed beside them, up to
/// twice `max` in all. A claim with a number behind the row's answers
/// `Stale` with the row's number.
pub async fn the_maximum_and_a_stale_number<S: Store>(store: &S) {
    let alpha = first(store, "alpha").await;
    let site = a_space(store, "site").await;
    let old = VersionId::new();
    let new = VersionId::new();
    let limits = (2, 0);
    let (demand, candidate) = (ClaimReason::Demand, ClaimReason::Candidate);
    for _ in 0..2 {
        assert_eq!(
            claim(store, &alpha, site, old, 0, limits, demand).await,
            Claimed::Yes
        );
    }
    assert_eq!(
        claim(store, &alpha, site, old, 0, limits, demand).await,
        Claimed::Full
    );
    // A candidate is not held to the maximum, only to twice of it.
    assert_eq!(
        claim(store, &alpha, site, new, 0, limits, candidate).await,
        Claimed::Yes
    );
    store
        .release_place(&alpha.id, site, new, 0, None)
        .await
        .unwrap();

    // The space's spec changed: its number is raised.
    assert_eq!(store.raise_wanted(site, 0).await.unwrap(), 1);
    assert_eq!(store.wanted_of(&[site]).await.unwrap(), vec![(site, 1)]);
    let before = revision(store, site).await;
    assert_eq!(
        claim(store, &alpha, site, old, 0, limits, demand).await,
        Claimed::Stale { wanted: 1 }
    );
    assert_eq!(
        claim(store, &alpha, site, new, 2, limits, demand).await,
        Claimed::Stale { wanted: 1 }
    );
    assert_eq!(revision(store, site).await, before);

    // The two of the old number are not current: two more are allowed.
    for _ in 0..2 {
        assert_eq!(
            claim(store, &alpha, site, new, 1, limits, demand).await,
            Claimed::Yes
        );
    }
    assert_eq!(
        claim(store, &alpha, site, new, 1, limits, demand).await,
        Claimed::Full
    );
    assert_eq!(
        claim(store, &alpha, site, new, 1, limits, candidate).await,
        Claimed::Full,
        "four in all is twice the maximum"
    );
    // One of the old is stopped: a candidate has room, demand has not.
    store
        .release_place(&alpha.id, site, old, 0, None)
        .await
        .unwrap();
    assert_eq!(
        claim(store, &alpha, site, new, 1, limits, demand).await,
        Claimed::Full
    );
    assert_eq!(
        claim(store, &alpha, site, new, 1, limits, candidate).await,
        Claimed::Yes
    );
    let total: u32 = store
        .entries_of(site)
        .await
        .unwrap()
        .iter()
        .map(|entry| entry.count)
        .sum();
    assert_eq!(total, 4);

    assert!(matches!(
        store.raise_wanted(SpaceId::new(), 0).await,
        Err(StoreError::NotFound)
    ));
}

/// `restamp_place` moves the entry to the new number and changes no
/// count (C99); `declare_place` writes the minimum of the row's number.
pub async fn a_new_number_for_the_same_instances<S: Store>(store: &S) {
    let alpha = first(store, "alpha").await;
    let site = a_space(store, "site").await;
    let one = VersionId::new();
    for _ in 0..2 {
        assert_eq!(
            claim(store, &alpha, site, one, 0, (4, 0), ClaimReason::Demand).await,
            Claimed::Yes
        );
    }
    // Not the row's number: nothing moves.
    assert_eq!(
        store
            .restamp_place(&alpha.id, site, one, 0, 1, 4)
            .await
            .unwrap(),
        Restamped::Stale
    );
    assert_eq!(store.raise_wanted(site, 0).await.unwrap(), 1);
    let before = revision(store, site).await;
    assert_eq!(
        store
            .restamp_place(&alpha.id, site, one, 0, 1, 4)
            .await
            .unwrap(),
        Restamped::Moved { left: 0 }
    );
    assert_eq!(
        store.entries_of(site).await.unwrap(),
        vec![entry(site, &alpha.id, one, 1, 2)]
    );
    assert!(revision(store, site).await > before);
    // Sent again, and for an entry that is not there: nothing left, no
    // change.
    let before = revision(store, site).await;
    assert_eq!(
        store
            .restamp_place(&alpha.id, site, one, 0, 1, 4)
            .await
            .unwrap(),
        Restamped::Moved { left: 0 }
    );
    assert_eq!(
        store
            .restamp_place(&alpha.id, site, VersionId::new(), 0, 1, 4)
            .await
            .unwrap(),
        Restamped::Moved { left: 0 }
    );
    assert_eq!(
        store.entries_of(site).await.unwrap(),
        vec![entry(site, &alpha.id, one, 1, 2)]
    );
    assert_eq!(revision(store, site).await, before);
    // Joined to what is there at the new number already.
    assert_eq!(store.raise_wanted(site, 0).await.unwrap(), 2);
    assert_eq!(
        claim(store, &alpha, site, one, 2, (4, 0), ClaimReason::Demand).await,
        Claimed::Yes
    );
    assert_eq!(
        store
            .restamp_place(&alpha.id, site, one, 1, 2, 4)
            .await
            .unwrap(),
        Restamped::Moved { left: 0 }
    );
    assert_eq!(
        store.entries_of(site).await.unwrap(),
        vec![entry(site, &alpha.id, one, 2, 3)]
    );

    // The minimum is the row's number's.
    assert_eq!(store.declare_place(site, 1, 3).await.unwrap(), 2);
    assert_eq!(store.placement_of(site).await.unwrap().unwrap().minimum, 0);
    assert_eq!(store.declare_place(site, 2, 3).await.unwrap(), 2);
    assert_eq!(store.placement_of(site).await.unwrap().unwrap().minimum, 3);
    // A space with no row yet gets one; one that does not exist, none.
    let quiet = a_space(store, "quiet").await;
    assert_eq!(store.declare_place(quiet, 0, 1).await.unwrap(), 0);
    let row = store.placement_of(quiet).await.unwrap().expect("a row");
    assert_eq!((row.wanted, row.minimum), (0, 1));
    let nowhere = SpaceId::new();
    assert_eq!(store.declare_place(nowhere, 0, 1).await.unwrap(), 0);
    assert_eq!(store.placement_of(nowhere).await.unwrap(), None);
    assert_eq!(
        store.wanted_of(&[quiet, nowhere, site]).await.unwrap(),
        vec![(quiet, 0), (nowhere, 0), (site, 2)]
    );
}

/// [C131(5), C144(3)] A place stamped anew checks the maximum as a claim
/// does: of the places a member has at the old number, no more than fit
/// under it are moved, counting what is at the new number already; the
/// others stay at the old number, and the answer says how many. One
/// member.
pub async fn a_place_stamped_anew_stays_under_the_maximum_of_one_member<S: Store>(store: &S) {
    let alpha = first(store, "alpha").await;
    let site = a_space(store, "site").await;
    let one = VersionId::new();
    for _ in 0..3 {
        assert_eq!(
            claim(store, &alpha, site, one, 0, (4, 0), ClaimReason::Demand).await,
            Claimed::Yes
        );
    }
    // A change that restarts nothing: the number moves on, and two
    // instances are started at the new one before the old ones are
    // stamped.
    assert_eq!(store.raise_wanted(site, 0).await.unwrap(), 1);
    for _ in 0..2 {
        assert_eq!(
            claim(store, &alpha, site, one, 1, (4, 0), ClaimReason::Demand).await,
            Claimed::Yes
        );
    }
    let before = revision(store, site).await;
    assert_eq!(
        store
            .restamp_place(&alpha.id, site, one, 0, 1, 4)
            .await
            .unwrap(),
        Restamped::Moved { left: 1 }
    );
    assert!(revision(store, site).await > before);
    assert_eq!(counts_at(store, site, 1).await, 4);
    assert_eq!(counts_at(store, site, 0).await, 1);
    // Nothing more fits: nothing moves, and nothing is written.
    let before = revision(store, site).await;
    assert_eq!(
        store
            .restamp_place(&alpha.id, site, one, 0, 1, 4)
            .await
            .unwrap(),
        Restamped::Moved { left: 1 }
    );
    assert_eq!(revision(store, site).await, before);
    assert_eq!(counts_at(store, site, 1).await, 4);
    // With the maximum raised it fits.
    assert_eq!(
        store
            .restamp_place(&alpha.id, site, one, 0, 1, 5)
            .await
            .unwrap(),
        Restamped::Moved { left: 0 }
    );
    assert_eq!(counts_at(store, site, 1).await, 5);
    assert_eq!(counts_at(store, site, 0).await, 0);
}

/// What the members have of `space` at the number `wanted`, together.
async fn counts_at<S: Store>(store: &S, space: SpaceId, wanted: i64) -> u32 {
    store
        .entries_of(space)
        .await
        .unwrap()
        .iter()
        .filter(|entry| entry.wanted == wanted)
        .map(|entry| entry.count)
        .sum()
}

/// `shrink_place` refuses below the minimum, and `below_minimum` lists
/// the spaces that have less than it with what is missing (F17).
pub async fn the_minimum<S: Store>(store: &S) {
    let alpha = first(store, "alpha").await;
    let site = a_space(store, "site").await;
    let one = VersionId::new();
    let limits = (4, 2);
    assert_eq!(store.below_minimum().await.unwrap(), Vec::new());
    // A claim for the minimum is given while the minimum is not met.
    let minimum = ClaimReason::Minimum;
    assert_eq!(
        claim(store, &alpha, site, one, 0, limits, minimum).await,
        Claimed::Yes
    );
    assert_eq!(store.placement_of(site).await.unwrap().unwrap().minimum, 2);
    assert_eq!(
        store.below_minimum().await.unwrap(),
        vec![BelowMinimum {
            space: site,
            wanted: 0,
            missing: 1,
        }]
    );
    assert_eq!(
        claim(store, &alpha, site, one, 0, limits, minimum).await,
        Claimed::Yes
    );
    assert_eq!(store.below_minimum().await.unwrap(), Vec::new());
    assert_eq!(
        claim(store, &alpha, site, one, 0, limits, minimum).await,
        Claimed::Full
    );
    // At the minimum nothing is given up.
    let before = revision(store, site).await;
    assert!(
        !store
            .shrink_place(&alpha.id, site, one, 0, 2, None)
            .await
            .unwrap()
    );
    assert_eq!(revision(store, site).await, before);
    assert_eq!(
        claim(store, &alpha, site, one, 0, limits, ClaimReason::Demand).await,
        Claimed::Yes
    );
    assert!(
        store
            .shrink_place(&alpha.id, site, one, 0, 2, None)
            .await
            .unwrap()
    );
    assert_eq!(
        store.entries_of(site).await.unwrap(),
        vec![entry(site, &alpha.id, one, 0, 2)]
    );
    assert!(
        !store
            .shrink_place(&alpha.id, site, one, 0, 2, None)
            .await
            .unwrap()
    );
    // An entry that is not there keeps no instance.
    assert!(
        store
            .shrink_place(&alpha.id, site, VersionId::new(), 0, 2, None)
            .await
            .unwrap()
    );
    // The call writes the minimum it brings: with none, both go.
    assert!(
        store
            .shrink_place(&alpha.id, site, one, 0, 0, None)
            .await
            .unwrap()
    );
    assert!(
        store
            .shrink_place(&alpha.id, site, one, 0, 0, None)
            .await
            .unwrap()
    );
    assert_eq!(store.entries_of(site).await.unwrap(), Vec::new());
    assert_eq!(store.placement_of(site).await.unwrap().unwrap().minimum, 0);
    assert_eq!(store.below_minimum().await.unwrap(), Vec::new());

    // An entry that is not current counts for no minimum.
    assert_eq!(
        claim(store, &alpha, site, one, 0, (4, 1), minimum).await,
        Claimed::Yes
    );
    assert_eq!(store.raise_wanted(site, 1).await.unwrap(), 1);
    assert_eq!(
        store.below_minimum().await.unwrap(),
        vec![BelowMinimum {
            space: site,
            wanted: 1,
            missing: 1,
        }]
    );
    // Its instance is what the space has until the member stamps it anew
    // or replaces it: it stays, by the minimum the row has now.
    assert!(
        !store
            .shrink_place(&alpha.id, site, one, 0, 1, None)
            .await
            .unwrap()
    );
    store.declare_place(site, 1, 0).await.unwrap();
    assert!(
        store
            .shrink_place(&alpha.id, site, one, 0, 1, None)
            .await
            .unwrap()
    );
}

/// `set_own_entries` subtracts what the member does not run, adds
/// nothing, and answers what the member runs without an entry.
pub async fn the_comparison_subtracts_and_adds_nothing<S: Store>(store: &S) {
    let alpha = first(store, "alpha").await;
    let site = a_space(store, "site").await;
    let other = a_space(store, "other").await;
    let (one, two) = (VersionId::new(), VersionId::new());
    for _ in 0..3 {
        assert_eq!(
            claim(store, &alpha, site, one, 0, (4, 0), ClaimReason::Demand).await,
            Claimed::Yes
        );
    }
    assert_eq!(
        claim(store, &alpha, other, one, 0, (4, 0), ClaimReason::Demand).await,
        Claimed::Yes
    );
    let runs = |space, version, count| RunningPlaces {
        space,
        version,
        wanted: 0,
        user: None,
        count,
        unplaced: 0,
    };
    // As the entries say: no change.
    let before = (revision(store, site).await, revision(store, other).await);
    assert_eq!(
        store
            .set_own_entries(
                &alpha.id,
                &[runs(site, one, 3), runs(other, one, 1)],
                &openseat_types::ports::Unseen::default()
            )
            .await
            .unwrap(),
        Vec::new()
    );
    assert_eq!(
        (revision(store, site).await, revision(store, other).await),
        before
    );
    // One of three runs, two of a version that has no entry, and nothing
    // of the other space.
    assert_eq!(
        store
            .set_own_entries(
                &alpha.id,
                &[runs(site, one, 1), runs(site, two, 2)],
                &openseat_types::ports::Unseen::default()
            )
            .await
            .unwrap(),
        vec![Dropped {
            space: site,
            version: two,
            wanted: 0,
            lacking: 2,
        }]
    );
    assert_eq!(
        store.entries_all().await.unwrap(),
        vec![entry(site, &alpha.id, one, 0, 1)]
    );
    assert!(revision(store, site).await > before.0);
    assert!(revision(store, other).await > before.1);
    // More runs than the entry has: the entry stays, the rest is told.
    assert_eq!(
        store
            .set_own_entries(
                &alpha.id,
                &[runs(site, one, 3)],
                &openseat_types::ports::Unseen::default()
            )
            .await
            .unwrap(),
        vec![Dropped {
            space: site,
            version: one,
            wanted: 0,
            lacking: 2,
        }]
    );
    assert_eq!(
        store.entries_all().await.unwrap(),
        vec![entry(site, &alpha.id, one, 0, 1)]
    );
    assert_eq!(
        store
            .set_own_entries(&alpha.id, &[], &openseat_types::ports::Unseen::default())
            .await
            .unwrap(),
        Vec::new()
    );
    assert_eq!(store.entries_all().await.unwrap(), Vec::new());
}

/// What a member does not see of its instances says nothing of its entries:
/// the spaces it names keep theirs, and so do those that are, or have a
/// version, on a backend that does not answer, or are on none yet.
pub async fn the_comparison_leaves_what_is_unseen<S: Store>(store: &S) {
    use openseat_types::ports::Unseen;
    let alpha = first(store, "alpha").await;
    let mut spaces = Vec::new();
    for (name, on, had) in [
        ("named", "a", None),
        ("there", "b", None),
        ("was-there", "a", Some("b")),
        ("nowhere", "", None),
        ("elsewhere", "a", Some("a")),
    ] {
        let (_, site) = a_stored_space(store, name).await;
        if !on.is_empty() {
            store.record_space_backend(site.id, on).await.unwrap();
        }
        let of = bundle(&site, &format!("sha256:{name}"));
        store.insert_bundle(&of).await.unwrap();
        let mut version = version(&of);
        version.backend = had.map(str::to_owned);
        store.insert_version(&version).await.unwrap();
        let one = VersionId::new();
        let now = number(store, site.id).await;
        assert_eq!(
            claim(
                store,
                &alpha,
                site.id,
                one,
                now,
                (4, 0),
                ClaimReason::Demand
            )
            .await,
            Claimed::Yes
        );
        spaces.push(site.id);
    }
    let left = async || {
        let entries = store.entries_all().await.unwrap();
        let has = |id: &SpaceId| entries.iter().any(|entry| entry.space == *id);
        spaces.iter().map(has).collect::<Vec<_>>()
    };
    let mut unseen = Unseen {
        spaces: vec![spaces[0]],
        backends: vec!["b".to_owned()],
    };
    let compare = async |unseen: &Unseen| {
        let lacks = store.set_own_entries(&alpha.id, &[], unseen).await;
        assert_eq!(lacks.unwrap(), Vec::new());
    };
    compare(&unseen).await;
    assert_eq!(left().await, [true, true, true, true, false]);
    unseen.backends.clear();
    compare(&unseen).await;
    assert_eq!(left().await, [true, false, false, false, false]);
    compare(&Unseen::default()).await;
    assert_eq!(left().await, [false; 5]);
}

/// A user's own instance is on one member: its row is written with the
/// claim and removed when the place is given back.
pub async fn a_user_s_own_instance<S: Store>(store: &S) {
    let alpha = first(store, "alpha").await;
    let site = a_space(store, "site").await;
    let one = VersionId::new();
    let ada = UserId::new();
    assert_eq!(store.bound_instance(site, ada).await.unwrap(), None);
    let own = PlaceClaim {
        short_for_ms: 0,
        user: Some(ada),
        ..asked(&alpha, site, one, 0, (4, 0), ClaimReason::Demand)
    };
    assert_eq!(store.claim_place(&own).await.unwrap(), Claimed::Yes);
    assert_eq!(
        store.bound_instance(site, ada).await.unwrap(),
        Some(alpha.id.clone())
    );
    // Asked again by the member that has it: given. The binding is
    // counted per claim (C131(6)): the user has two instances on the
    // member, and the row stays until the second is given back.
    assert_eq!(store.claim_place(&own).await.unwrap(), Claimed::Yes);
    store
        .release_place(&alpha.id, site, one, 0, Some(ada))
        .await
        .unwrap();
    assert_eq!(
        store.bound_instance(site, ada).await.unwrap(),
        Some(alpha.id.clone()),
        "the user's other instance still has the row"
    );
    assert_eq!(
        store.entries_of(site).await.unwrap(),
        vec![entry(site, &alpha.id, one, 0, 1)]
    );
    store
        .release_place(&alpha.id, site, one, 0, Some(ada))
        .await
        .unwrap();
    assert_eq!(store.bound_instance(site, ada).await.unwrap(), None);
    assert_eq!(store.entries_of(site).await.unwrap(), Vec::new());
    // A release of more than was claimed changes nothing.
    let before = revision(store, site).await;
    store
        .release_place(&alpha.id, site, one, 0, Some(ada))
        .await
        .unwrap();
    assert_eq!(revision(store, site).await, before);

    // The comparison of the member's places with what it runs puts the
    // count right, as it does the entries (C131(6)): of two claims one
    // instance runs, so one release ends the row.
    for _ in 0..2 {
        assert_eq!(store.claim_place(&own).await.unwrap(), Claimed::Yes);
    }
    let runs = |count| RunningPlaces {
        space: site,
        version: one,
        wanted: 0,
        user: Some(ada),
        count,
        unplaced: 0,
    };
    assert_eq!(
        store
            .set_own_entries(
                &alpha.id,
                &[runs(1)],
                &openseat_types::ports::Unseen::default()
            )
            .await
            .unwrap(),
        Vec::new()
    );
    store
        .release_place(&alpha.id, site, one, 0, Some(ada))
        .await
        .unwrap();
    assert_eq!(store.bound_instance(site, ada).await.unwrap(), None);
    assert_eq!(store.entries_of(site).await.unwrap(), Vec::new());
    // A row whose user runs nothing here goes, though its entry went
    // another way (an instance stopped for a scaling down is subtracted
    // by the question, and its release is not asked again).
    assert_eq!(store.claim_place(&own).await.unwrap(), Claimed::Yes);
    store
        .release_place(&alpha.id, site, one, 0, None)
        .await
        .unwrap();
    assert_eq!(store.entries_of(site).await.unwrap(), Vec::new());
    assert_eq!(
        store.bound_instance(site, ada).await.unwrap(),
        Some(alpha.id.clone())
    );
    assert_eq!(
        store
            .set_own_entries(&alpha.id, &[], &openseat_types::ports::Unseen::default())
            .await
            .unwrap(),
        Vec::new()
    );
    assert_eq!(store.bound_instance(site, ada).await.unwrap(), None);
    // An instance of the user that runs without a place keeps the row:
    // the entry goes with the comparison, and the row stays while the
    // instance runs (C155(2)).
    assert_eq!(store.claim_place(&own).await.unwrap(), Claimed::Yes);
    let unplaced = RunningPlaces {
        count: 0,
        unplaced: 1,
        ..runs(0)
    };
    store
        .set_own_entries(
            &alpha.id,
            &[unplaced],
            &openseat_types::ports::Unseen::default(),
        )
        .await
        .unwrap();
    assert_eq!(store.entries_of(site).await.unwrap(), Vec::new());
    assert_eq!(
        store.bound_instance(site, ada).await.unwrap(),
        Some(alpha.id.clone()),
        "the row of a user whose instance runs without a place was freed"
    );
    assert_eq!(
        store
            .set_own_entries(&alpha.id, &[], &openseat_types::ports::Unseen::default())
            .await
            .unwrap(),
        Vec::new()
    );
    assert_eq!(store.bound_instance(site, ada).await.unwrap(), None);
    // A scaling down takes the user's count with the place.
    assert_eq!(store.claim_place(&own).await.unwrap(), Claimed::Yes);
    assert!(
        store
            .shrink_place(&alpha.id, site, one, 0, 0, Some(ada))
            .await
            .unwrap()
    );
    assert_eq!(store.bound_instance(site, ada).await.unwrap(), None);
    assert_eq!(store.entries_of(site).await.unwrap(), Vec::new());
    // A member may start an instance for the user again.
    assert_eq!(store.claim_place(&own).await.unwrap(), Claimed::Yes);
    assert_eq!(
        store.bound_instance(site, ada).await.unwrap(),
        Some(alpha.id.clone())
    );
}

/// Deleting a space leaves no row of it in the three tables, by either
/// way of deleting.
pub async fn deleting_a_space_removes_its_placement<S: Store>(store: &S) {
    let alpha = first(store, "alpha").await;
    let kept = a_space(store, "kept").await;
    let plain = a_space(store, "plain").await;
    let whole = a_space(store, "whole").await;
    let one = VersionId::new();
    let ada = UserId::new();
    for space in [kept, plain, whole] {
        let own = PlaceClaim {
            short_for_ms: 0,
            user: Some(ada),
            ..asked(&alpha, space, one, 0, (4, 1), ClaimReason::Demand)
        };
        assert_eq!(store.claim_place(&own).await.unwrap(), Claimed::Yes);
    }
    let stored = store.space(plain).await.unwrap().expect("the space");
    store.delete_space(plain, stored.revision).await.unwrap();
    let stored = store.space(whole).await.unwrap().expect("the space");
    store
        .delete_space_cascade(whole, stored.revision)
        .await
        .unwrap();
    for space in [plain, whole] {
        assert_eq!(store.entries_of(space).await.unwrap(), Vec::new());
        assert_eq!(store.placement_of(space).await.unwrap(), None);
        assert_eq!(store.bound_instance(space, ada).await.unwrap(), None);
        // What comes after finds no space.
        assert_eq!(
            claim(store, &alpha, space, one, 0, (4, 1), ClaimReason::Demand).await,
            Claimed::Full
        );
        assert_eq!(store.placement_of(space).await.unwrap(), None);
    }
    assert_eq!(
        store.entries_all().await.unwrap(),
        vec![entry(kept, &alpha.id, one, 0, 1)]
    );
    assert!(store.placement_of(kept).await.unwrap().is_some());
    assert_eq!(
        store.bound_instance(kept, ada).await.unwrap(),
        Some(alpha.id.clone())
    );
}

/// A member that stops with everything stopped leaves no entry. One that
/// leaves with instances running keeps its entries, and they count, until
/// it is cleaned (C111). An ended member is given nothing.
pub async fn a_member_that_leaves<S: Store>(store: &S) {
    let alpha = first(store, "alpha").await;
    let site = a_space(store, "site").await;
    let one = VersionId::new();
    let ada = UserId::new();
    let own = PlaceClaim {
        short_for_ms: 0,
        user: Some(ada),
        ..asked(&alpha, site, one, 0, (4, 1), ClaimReason::Demand)
    };
    assert_eq!(store.claim_place(&own).await.unwrap(), Claimed::Yes);
    assert!(store.leave_member(&alpha.id, true).await.unwrap());
    assert_eq!(
        store.entries_of(site).await.unwrap(),
        vec![entry(site, &alpha.id, one, 0, 1)]
    );
    assert_eq!(
        store.below_minimum().await.unwrap(),
        Vec::new(),
        "its instance runs on: the minimum is met"
    );
    assert_eq!(store.claim_place(&own).await.unwrap(), Claimed::Full);

    // The next start of the Hub of this database, or the janitor of a
    // cluster, cleans it; here a join that ends it does.
    let Joined::Member(beta) = store
        .join_member(&new_member("beta"), &rule())
        .await
        .unwrap()
    else {
        panic!("the join");
    };
    if store
        .member(&alpha.id)
        .await
        .unwrap()
        .unwrap()
        .cleaned_at
        .is_some()
    {
        assert_eq!(store.entries_of(site).await.unwrap(), Vec::new());
        assert_eq!(store.bound_instance(site, ada).await.unwrap(), None);
        assert_eq!(
            store.below_minimum().await.unwrap(),
            vec![BelowMinimum {
                space: site,
                wanted: 0,
                missing: 1,
            }]
        );
    } else {
        // Where the join does not clean (PostgreSQL: the janitor does),
        // what the member that left holds is still counted, so that the
        // minimum stays met until it is cleaned: this is shown, not
        // skipped.
        assert_eq!(
            store.entries_of(site).await.unwrap(),
            vec![entry(site, &alpha.id, one, 0, 1)]
        );
        assert_eq!(store.below_minimum().await.unwrap(), Vec::new());
    }

    // With everything stopped nothing is left.
    let beta = *beta;
    let other = a_space(store, "other").await;
    let own = PlaceClaim {
        short_for_ms: 0,
        user: Some(ada),
        ..asked(&beta, other, one, 0, (4, 0), ClaimReason::Demand)
    };
    assert_eq!(store.claim_place(&own).await.unwrap(), Claimed::Yes);
    assert!(store.leave_member(&beta.id, false).await.unwrap());
    assert_eq!(store.entries_of(other).await.unwrap(), Vec::new());
    assert_eq!(store.bound_instance(other, ada).await.unwrap(), None);
}

/// The succession gives the earlier member's entries, and the rows of
/// its users' own instances, to its successor (C115(2)).
pub async fn the_succession_moves_the_places<S: Store>(store: &S) {
    let earlier = first(store, "alpha").await;
    let site = a_space(store, "site").await;
    let one = VersionId::new();
    let ada = UserId::new();
    let own = PlaceClaim {
        short_for_ms: 0,
        user: Some(ada),
        ..asked(&earlier, site, one, 0, (4, 2), ClaimReason::Demand)
    };
    assert_eq!(store.claim_place(&own).await.unwrap(), Claimed::Yes);
    assert_eq!(
        claim(store, &earlier, site, one, 0, (4, 2), ClaimReason::Demand).await,
        Claimed::Yes
    );
    let mut new = new_member("alpha");
    new.host.pid = 4712;
    let succeeding = JoinRule {
        succeeds: Some(earlier.id.clone()),
        ..rule()
    };
    let Joined::Member(successor) = store.join_member(&new, &succeeding).await.unwrap() else {
        panic!("the successor joins");
    };
    assert_eq!(
        store.entries_of(site).await.unwrap(),
        vec![entry(site, &successor.id, one, 0, 2)]
    );
    assert_eq!(
        store.bound_instance(site, ada).await.unwrap(),
        Some(successor.id.clone())
    );
    assert_eq!(store.below_minimum().await.unwrap(), Vec::new());
    // The successor's own claims join what it was given.
    assert_eq!(
        claim(store, &successor, site, one, 0, (4, 2), ClaimReason::Demand).await,
        Claimed::Yes
    );
    assert_eq!(
        store.entries_of(site).await.unwrap(),
        vec![entry(site, &successor.id, one, 0, 3)]
    );
    // The ended member is given nothing more.
    assert_eq!(
        claim(store, &earlier, site, one, 0, (4, 2), ClaimReason::Demand).await,
        Claimed::Full
    );
}

/// The succession gives the spaces the earlier member held to its
/// successor, and no other (C83, C100).
pub async fn the_succession_moves_the_held_spaces<S: Store>(store: &S) {
    let earlier = first(store, "alpha").await;
    // A fresh member is not taken for a stale one by the join below.
    store.beat(&earlier.id, None).await.unwrap();
    let other = further(store, "beta", &earlier).await;
    let site = a_space(store, "site").await;
    let kept = a_space(store, "kept").await;
    assert_eq!(
        store.hold_space(site, &earlier.id).await.unwrap(),
        Some(earlier.id.clone())
    );
    assert_eq!(
        store.hold_space(kept, &other.id).await.unwrap(),
        Some(other.id.clone())
    );
    let mut new = new_member("alpha");
    new.host.pid = 4712;
    let succeeding = JoinRule {
        succeeds: Some(earlier.id.clone()),
        ..rule()
    };
    let Joined::Member(successor) = store.join_member(&new, &succeeding).await.unwrap() else {
        panic!("the successor joins");
    };
    assert_eq!(
        store.holder_of(site).await.unwrap(),
        Some(successor.id.clone())
    );
    assert_eq!(store.holder_of(kept).await.unwrap(), Some(other.id.clone()));
}

// ---------------------------------------------------------------------
// Several members.

/// [C131(5), C144(3)] A change that restarts nothing, two members: one
/// claims four at the new number, and the other stamps its own four
/// anew. No more than the maximum of four is at the new number afterwards,
/// whichever of them is first; what did not fit stays at the old number.
pub async fn two_members_stamping_places_anew_stay_under_the_maximum<S: Store>(store: &S) {
    let alpha = first(store, "alpha").await;
    let beta = further(store, "beta", &alpha).await;
    let site = a_space(store, "site").await;
    let one = VersionId::new();
    for member in [&alpha, &beta] {
        for _ in 0..2 {
            assert_eq!(
                claim(store, member, site, one, 0, (4, 0), ClaimReason::Demand).await,
                Claimed::Yes
            );
        }
    }
    assert_eq!(store.raise_wanted(site, 0).await.unwrap(), 1);
    // Beta starts three at the new number.
    for _ in 0..3 {
        assert_eq!(
            claim(store, &beta, site, one, 1, (4, 0), ClaimReason::Demand).await,
            Claimed::Yes
        );
    }
    // Both stamp what they have at the old number, at once: one place
    // fits in all.
    let (alpha_left, beta_left) = tokio::join!(
        store.restamp_place(&alpha.id, site, one, 0, 1, 4),
        store.restamp_place(&beta.id, site, one, 0, 1, 4),
    );
    let (alpha_left, beta_left) = (alpha_left.unwrap(), beta_left.unwrap());
    assert_eq!(
        counts_at(store, site, 1).await,
        4,
        "{alpha_left:?} {beta_left:?}"
    );
    assert_eq!(counts_at(store, site, 0).await, 3);
    let left = |answer| match answer {
        Restamped::Moved { left } => left,
        Restamped::Stale => panic!("the number is the row's"),
    };
    assert_eq!(left(alpha_left) + left(beta_left), 3);
    // Nothing is over twice the maximum, and the entries add up.
    let all: u32 = store
        .entries_of(site)
        .await
        .unwrap()
        .iter()
        .map(|entry| entry.count)
        .sum();
    assert_eq!(all, 7);
}

/// Two members with one instance each and a minimum of one: one of the
/// two gives its instance up, the other keeps it.
pub async fn one_of_two_scales_down<S: Store>(store: &S) {
    let alpha = first(store, "alpha").await;
    let beta = further(store, "beta", &alpha).await;
    let site = a_space(store, "site").await;
    let one = VersionId::new();
    for member in [&alpha, &beta] {
        assert_eq!(
            claim(store, member, site, one, 0, (4, 1), ClaimReason::Demand).await,
            Claimed::Yes
        );
    }
    let (first_answer, second_answer) = tokio::join!(
        store.shrink_place(&alpha.id, site, one, 0, 1, None),
        store.shrink_place(&beta.id, site, one, 0, 1, None),
    );
    let answers = [first_answer.unwrap(), second_answer.unwrap()];
    assert_eq!(answers.iter().filter(|yes| **yes).count(), 1, "{answers:?}");
    let left = store.entries_of(site).await.unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].count, 1);
    assert_eq!(store.below_minimum().await.unwrap(), Vec::new());
}

/// The maximum is one for all members; a user's own instance is on one
/// of them.
pub async fn the_members_share_one_maximum<S: Store>(store: &S) {
    let alpha = first(store, "alpha").await;
    let beta = further(store, "beta", &alpha).await;
    let site = a_space(store, "site").await;
    let one = VersionId::new();
    let demand = ClaimReason::Demand;
    assert_eq!(
        claim(store, &alpha, site, one, 0, (2, 0), demand).await,
        Claimed::Yes
    );
    assert_eq!(
        claim(store, &beta, site, one, 0, (2, 0), demand).await,
        Claimed::Yes
    );
    for member in [&alpha, &beta] {
        assert_eq!(
            claim(store, member, site, one, 0, (2, 0), demand).await,
            Claimed::Full
        );
    }
    let mut expected = vec![
        entry(site, &alpha.id, one, 0, 1),
        entry(site, &beta.id, one, 0, 1),
    ];
    expected.sort_by(|a, b| a.owner.as_str().cmp(b.owner.as_str()));
    assert_eq!(store.entries_of(site).await.unwrap(), expected);

    let own = a_space(store, "own").await;
    let ada = UserId::new();
    let of_alpha = PlaceClaim {
        short_for_ms: 0,
        user: Some(ada),
        ..asked(&alpha, own, one, 0, (4, 0), demand)
    };
    let of_beta = PlaceClaim {
        short_for_ms: 0,
        node: beta.id.clone(),
        ..of_alpha.clone()
    };
    assert_eq!(store.claim_place(&of_alpha).await.unwrap(), Claimed::Yes);
    assert_eq!(
        store.claim_place(&of_beta).await.unwrap(),
        Claimed::UserElsewhere(alpha.id.clone())
    );
    assert_eq!(
        store.entries_of(own).await.unwrap(),
        vec![entry(own, &alpha.id, one, 0, 1)]
    );
    // Given back by another member than the one that has it: no change.
    store
        .release_place(&beta.id, own, one, 0, Some(ada))
        .await
        .unwrap();
    assert_eq!(
        store.bound_instance(own, ada).await.unwrap(),
        Some(alpha.id.clone())
    );
    store
        .release_place(&alpha.id, own, one, 0, Some(ada))
        .await
        .unwrap();
    assert_eq!(store.claim_place(&of_beta).await.unwrap(), Claimed::Yes);
    assert_eq!(
        store.bound_instance(own, ada).await.unwrap(),
        Some(beta.id.clone())
    );
    // The row of one member is not changed by the release of another.
    store
        .release_place(&alpha.id, own, one, 0, Some(ada))
        .await
        .unwrap();
    assert_eq!(
        store.bound_instance(own, ada).await.unwrap(),
        Some(beta.id.clone())
    );
    store
        .release_place(&beta.id, own, one, 0, Some(ada))
        .await
        .unwrap();
    assert_eq!(store.bound_instance(own, ada).await.unwrap(), None);
    assert_eq!(store.entries_of(own).await.unwrap(), Vec::new());
}

/// The entries of a `draining` member count for the maximum and not for
/// the minimum, so that others replace its instances before it stops
/// them (C111).
pub async fn a_draining_member_counts_for_no_minimum<S: Store>(store: &S) {
    let alpha = first(store, "alpha").await;
    let beta = further(store, "beta", &alpha).await;
    let site = a_space(store, "site").await;
    let one = VersionId::new();
    let limits = (3, 1);
    let (demand, minimum) = (ClaimReason::Demand, ClaimReason::Minimum);
    assert_eq!(
        claim(store, &alpha, site, one, 0, limits, minimum).await,
        Claimed::Yes
    );
    assert_eq!(
        claim(store, &beta, site, one, 0, limits, minimum).await,
        Claimed::Full
    );
    assert!(store.drain_member(&alpha.id, None).await.unwrap());
    // The members that stay do not hold the minimum yet: the draining
    // member's instance stays until they have replaced it (piece 5.2e1).
    let before = revision(store, site).await;
    assert!(
        !store
            .shrink_place(&alpha.id, site, one, 0, 1, None)
            .await
            .unwrap()
    );
    assert_eq!(revision(store, site).await, before);
    assert_eq!(
        store.below_minimum().await.unwrap(),
        vec![BelowMinimum {
            space: site,
            wanted: 0,
            missing: 1,
        }]
    );
    // A draining member starts nothing for a minimum; it may for demand.
    assert_eq!(
        claim(store, &alpha, site, one, 0, limits, minimum).await,
        Claimed::Full
    );
    assert_eq!(
        claim(store, &beta, site, one, 0, limits, minimum).await,
        Claimed::Yes
    );
    assert_eq!(store.below_minimum().await.unwrap(), Vec::new());
    assert_eq!(
        claim(store, &beta, site, one, 0, limits, minimum).await,
        Claimed::Full
    );
    // The other member's one instance is all the minimum has.
    assert!(
        !store
            .shrink_place(&beta.id, site, one, 0, 1, None)
            .await
            .unwrap()
    );
    // It takes no place for demand either, and its instance still counts
    // for the maximum.
    assert_eq!(
        claim(store, &alpha, site, one, 0, limits, demand).await,
        Claimed::Full
    );
    assert_eq!(
        claim(store, &alpha, site, one, 0, limits, ClaimReason::Candidate).await,
        Claimed::Full
    );
    // And it gives its own up whatever the minimum.
    assert!(
        store
            .shrink_place(&alpha.id, site, one, 0, 1, None)
            .await
            .unwrap()
    );
    assert!(
        store
            .shrink_place(&alpha.id, site, one, 0, 1, None)
            .await
            .unwrap()
    );
    assert_eq!(
        store.entries_of(site).await.unwrap(),
        vec![entry(site, &beta.id, one, 0, 1)]
    );
}

/// A drain that comes between a raise of the space's number and the moment
/// the member stamps its place anew: the entry of the earlier number waits
/// for the replacement as a current one does. By the row's minimum, since
/// the member may know that of the earlier number only.
pub async fn a_draining_member_s_entry_of_an_earlier_number_waits<S: Store>(store: &S) {
    an_earlier_number_waits(store, false).await;
}

/// [`a_draining_member_s_entry_of_an_earlier_number_waits`], where another
/// member is needed for a drain, and replaces the instance.
pub async fn a_draining_member_s_entry_of_an_earlier_number_waits_for_another<S: Store>(store: &S) {
    an_earlier_number_waits(store, true).await;
}

async fn an_earlier_number_waits<S: Store>(store: &S, others: bool) {
    let alpha = first(store, "alpha").await;
    let beta = if others {
        Some(further(store, "beta", &alpha).await)
    } else {
        None
    };
    let site = a_space(store, "site").await;
    let one = VersionId::new();
    let minimum = ClaimReason::Minimum;
    for _ in 0..2 {
        assert_eq!(
            claim(store, &alpha, site, one, 0, (3, 2), minimum).await,
            Claimed::Yes
        );
    }
    assert_eq!(store.raise_wanted(site, 2).await.unwrap(), 1);
    assert!(store.drain_member(&alpha.id, None).await.unwrap());
    let before = revision(store, site).await;
    let shrink = async || {
        store
            .shrink_place(&alpha.id, site, one, 0, 2, None)
            .await
            .unwrap()
    };
    assert!(!shrink().await, "nothing has replaced the instance");
    assert_eq!(revision(store, site).await, before);
    assert_eq!(
        store.entries_of(site).await.unwrap(),
        vec![entry(site, &alpha.id, one, 0, 2)]
    );
    if let Some(beta) = beta {
        assert_eq!(
            claim(store, &beta, site, one, 1, (3, 2), minimum).await,
            Claimed::Yes
        );
        assert!(!shrink().await, "one of two is there");
        assert_eq!(
            claim(store, &beta, site, one, 1, (3, 2), minimum).await,
            Claimed::Yes
        );
    } else {
        // The space needs none any more, which this member does not know.
        store.declare_place(site, 1, 0).await.unwrap();
    }
    assert!(shrink().await);
    // A user's own instance is no part of a minimum: it goes at once.
    store.declare_place(site, 1, 3).await.unwrap();
    assert!(!shrink().await);
    assert!(
        store
            .shrink_place(&alpha.id, site, one, 0, 0, None)
            .await
            .unwrap()
    );
}

/// A space whose minimum is its maximum, on a member that drains: another
/// member adds the replacement beside the instance that goes, one and no
/// more, and only for the minimum. A new number meanwhile stops neither.
pub async fn a_full_space_is_replaced_in_a_drain<S: Store>(store: &S) {
    let alpha = first(store, "alpha").await;
    let beta = further(store, "beta", &alpha).await;
    a_full_space_is_replaced_by(store, &alpha, &beta).await;
}

/// [`a_full_space_is_replaced_in_a_drain`], of two members that are active.
pub async fn a_full_space_is_replaced_by<S: Store>(store: &S, alpha: &Member, beta: &Member) {
    let site = a_space(store, "site").await;
    let one = VersionId::new();
    let (demand, minimum) = (ClaimReason::Demand, ClaimReason::Minimum);
    let full = (1, 1);
    let claimed =
        async |member: &Member, reason| claim(store, member, site, one, 0, full, reason).await;
    assert_eq!(claimed(alpha, minimum).await, Claimed::Yes);
    assert_eq!(claimed(beta, minimum).await, Claimed::Full);
    assert!(store.drain_member(&alpha.id, None).await.unwrap());
    let shrink = async |wanted| {
        store
            .shrink_place(&alpha.id, site, one, wanted, 1, None)
            .await
            .unwrap()
    };
    assert!(!shrink(0).await);
    assert_eq!(claimed(beta, demand).await, Claimed::Full);
    assert_eq!(claimed(beta, minimum).await, Claimed::Yes, "a replacement");
    for reason in [minimum, demand, ClaimReason::Candidate] {
        assert_eq!(claimed(beta, reason).await, Claimed::Full, "{reason:?}");
    }
    // A change that restarts nothing, before the first is gone: each place
    // moves to the new number, whichever member is the first to stamp its.
    for (from, order) in [(0, [alpha, beta]), (1, [beta, alpha])] {
        assert_eq!(store.raise_wanted(site, 1).await.unwrap(), from + 1);
        for member in order {
            assert_eq!(
                store
                    .restamp_place(&member.id, site, one, from, from + 1, 1)
                    .await
                    .unwrap(),
                Restamped::Moved { left: 0 },
                "from {from}"
            );
        }
    }
    assert!(shrink(2).await);
    assert_eq!(
        store.entries_of(site).await.unwrap(),
        vec![entry(site, &beta.id, one, 2, 1)]
    );
}

/// A place was stamped anew and the answer was lost: the draining member
/// asks under the earlier number, and its instance stays.
pub async fn a_draining_member_s_place_is_found_at_the_new_number<S: Store>(store: &S) {
    let alpha = first(store, "alpha").await;
    let _beta = further(store, "beta", &alpha).await;
    a_place_is_found_at_the_new_number(store, &alpha).await;
}

/// [`a_draining_member_s_place_is_found_at_the_new_number`], of a member
/// that is active and may drain.
pub async fn a_place_is_found_at_the_new_number<S: Store>(store: &S, alpha: &Member) {
    let site = a_space(store, "found").await;
    let one = VersionId::new();
    assert_eq!(
        claim(store, alpha, site, one, 0, (4, 1), ClaimReason::Minimum).await,
        Claimed::Yes
    );
    assert_eq!(store.raise_wanted(site, 1).await.unwrap(), 1);
    assert!(store.drain_member(&alpha.id, None).await.unwrap());
    // Asked twice, as a member does that got no answer: the second finds
    // nothing left to move, and says that all of it is moved.
    for _ in 0..2 {
        assert_eq!(
            store
                .restamp_place(&alpha.id, site, one, 0, 1, 4)
                .await
                .unwrap(),
            Restamped::Moved { left: 0 }
        );
    }
    let shrink = async |version| {
        store
            .shrink_place(&alpha.id, site, version, 0, 1, None)
            .await
            .unwrap()
    };
    assert!(!shrink(one).await, "the place is at the new number");
    assert_eq!(
        store.entries_of(site).await.unwrap(),
        vec![entry(site, &alpha.id, one, 1, 1)]
    );
    // An entry of another version is of other instances.
    assert!(shrink(VersionId::new()).await);
    // Raised once more: the entry is at neither the member's number nor
    // the row's, and nothing is subtracted.
    assert_eq!(store.raise_wanted(site, 1).await.unwrap(), 2);
    assert!(!shrink(one).await, "the place is at a number between");
    // The member learns the new number and stamps from the one it knows,
    // which finds nothing: the entry is still found under the row's.
    let at_the_row = store.shrink_place(&alpha.id, site, one, 2, 1, None).await;
    assert!(!at_the_row.unwrap(), "the place is at an earlier number");
    assert_eq!(
        store.entries_of(site).await.unwrap(),
        vec![entry(site, &alpha.id, one, 1, 1)]
    );
}

/// What a member publishes: the spaces it has a spec of, whether it can
/// start instances, and the versions it cannot start (C166).
fn publishing(spaces: &[SpaceId], can_start: bool, unavailable: &[VersionId]) -> String {
    let ids: Vec<String> = spaces.iter().map(ToString::to_string).collect();
    let versions: Vec<String> = unavailable.iter().map(ToString::to_string).collect();
    serde_json::json!({ "specs": ids, "can_start": can_start, "unavailable": versions }).to_string()
}

async fn publishes<S: Store>(
    store: &S,
    member: &Member,
    spaces: &[SpaceId],
    can_start: bool,
    unavailable: &[VersionId],
) {
    store
        .beat(
            &member.id,
            Some(&publishing(spaces, can_start, unavailable)),
        )
        .await
        .unwrap();
}

/// [C166] A claim for the minimum, by a node that holds more of the
/// space's instances than an active member that can start instances and
/// is not draining, is refused while the space has been short for less
/// than 30 seconds. A member that has no spec of the space yet is waited
/// for; one that reports the version unavailable, one that cannot start
/// instances, a draining one, and a claim made after the 30 seconds do
/// not hold it back.
pub async fn the_minimum_is_spread_one_place_per_node<S: Store>(store: &S) {
    let alpha = first(store, "alpha").await;
    let beta = further(store, "beta", &alpha).await;
    let gamma = further(store, "gamma", &alpha).await;
    let delta = further(store, "delta", &alpha).await;
    the_minimum_is_spread_among(store, [alpha, beta, gamma, delta]).await;
}

/// [`the_minimum_is_spread_one_place_per_node`] for four members that
/// are `active`. A store that keeps one member at a time (SQLite) is
/// given members its test made active by hand. The last member is made
/// `draining` here.
pub async fn the_minimum_is_spread_among<S: Store>(store: &S, members: [Member; 4]) {
    let [alpha, beta, gamma, delta] = members;
    let site = a_space(store, "site").await;
    let other = a_space(store, "other").await;
    let late = a_space(store, "late").await;
    let one = VersionId::new();
    let limits = (6, 3);
    let minimum = ClaimReason::Minimum;
    let asked_after = |node: &Member, space: SpaceId, short_for_ms: u64| {
        let mut claim = asked(node, space, one, 0, limits, minimum);
        claim.short_for_ms = short_for_ms;
        claim
    };
    // Alpha has the spec of the site; beta has none yet, and can start
    // instances; gamma reports the version unavailable; delta drains.
    publishes(store, &alpha, &[site], true, &[]).await;
    publishes(store, &beta, &[], true, &[]).await;
    publishes(store, &gamma, &[site], true, &[one]).await;
    publishes(store, &delta, &[site], true, &[]).await;
    assert!(store.drain_member(&delta.id, None).await.unwrap());

    // Alpha holds nothing, as every other: it claims at once.
    assert_eq!(
        store
            .claim_place(&asked_after(&alpha, site, 0))
            .await
            .unwrap(),
        Claimed::Yes
    );
    // Alpha holds one and beta none: alpha waits for beta, though beta
    // has no spec of the site, for the whole of the 30 seconds and not a
    // millisecond less.
    for waited in [0, 1, 29_999] {
        assert_eq!(
            store
                .claim_place(&asked_after(&alpha, site, waited))
                .await
                .unwrap(),
            Claimed::Full,
            "after {waited} ms"
        );
    }
    assert_eq!(counts_at(store, site, 0).await, 1);
    // A refusal by the spread writes no place.
    assert_eq!(
        store.entries_of(site).await.unwrap(),
        vec![entry(site, &alpha.id, one, 0, 1)]
    );
    // Beta holds none: it claims at once, though alpha holds one.
    assert_eq!(
        store
            .claim_place(&asked_after(&beta, site, 0))
            .await
            .unwrap(),
        Claimed::Yes
    );
    // Alpha and beta hold one each. Gamma reports the version unavailable
    // and delta is draining: neither holds alpha back, though each holds
    // none.
    assert_eq!(
        store
            .claim_place(&asked_after(&alpha, site, 0))
            .await
            .unwrap(),
        Claimed::Yes
    );
    assert_eq!(counts_at(store, site, 0).await, 3);

    // Gamma can start no instance now, though the version is not
    // unavailable to it: it does not hold alpha back either.
    publishes(store, &gamma, &[site, other], false, &[]).await;
    for node in [&alpha, &beta, &alpha] {
        assert_eq!(
            store
                .claim_place(&asked_after(node, other, 0))
                .await
                .unwrap(),
            Claimed::Yes,
            "{}",
            node.name
        );
    }
    assert_eq!(counts_at(store, other, 0).await, 3);

    // After the 30 seconds any node may claim, as before.
    assert_eq!(
        store
            .claim_place(&asked_after(&alpha, late, 0))
            .await
            .unwrap(),
        Claimed::Yes
    );
    assert_eq!(
        store
            .claim_place(&asked_after(&alpha, late, 0))
            .await
            .unwrap(),
        Claimed::Full
    );
    assert_eq!(
        store
            .claim_place(&asked_after(&alpha, late, 30_000))
            .await
            .unwrap(),
        Claimed::Yes
    );
    // Only a claim for the minimum is spread: demand is not.
    let mut demand = asked(&alpha, late, one, 0, limits, ClaimReason::Demand);
    demand.short_for_ms = 0;
    assert_eq!(store.claim_place(&demand).await.unwrap(), Claimed::Yes);
}

/// [C75, C157, 5.2d3] The holder of a space whose member is ended is freed
/// by the janitor's call and by nothing else: not while the member is
/// active, not by another member's name, not without the lease. The row's
/// number rises and the event `space.holder_freed` is recorded once, with
/// the freeing, and a second call changes nothing. A member that left with
/// nothing running is freed the same way.
pub async fn an_ended_holder_is_freed_under_the_janitor_s_lease<S: Store>(store: &S) {
    let alpha = first(store, "alpha").await;
    let beta = further(store, "beta", &alpha).await;
    let gamma = further(store, "gamma", &alpha).await;
    let lease = janitor(store, &alpha).await;
    let site = a_space(store, "site").await;
    let other = a_space(store, "other").await;
    let one = VersionId::new();
    assert_eq!(
        store
            .claim_place(&asked_one(&beta, site, one, true))
            .await
            .unwrap(),
        Claimed::Yes
    );
    assert_eq!(
        store
            .claim_place(&asked_one(&gamma, other, one, true))
            .await
            .unwrap(),
        Claimed::Yes
    );
    assert_eq!(store.spaces_held_by(&beta.id).await.unwrap(), vec![site]);
    assert_eq!(store.spaces_held_by(&alpha.id).await.unwrap(), Vec::new());
    // A member that is not ended is not freed, by itself or by another.
    assert!(
        !store
            .free_ended_holder(site, &beta.id, &lease)
            .await
            .unwrap()
    );
    assert_eq!(store.holder_of(site).await.unwrap(), Some(beta.id.clone()));

    gone(store, &beta, &lease).await;
    let revision = store.placement_of(site).await.unwrap().unwrap().revision;
    assert_eq!(
        store.holder_of(site).await.unwrap(),
        Some(beta.id.clone()),
        "declaring a member gone does not free what it holds"
    );
    // Not the holder: nothing changes.
    assert!(
        !store
            .free_ended_holder(site, &alpha.id, &lease)
            .await
            .unwrap()
    );
    assert!(
        !store
            .free_ended_holder(other, &beta.id, &lease)
            .await
            .unwrap()
    );
    // Not under the lease: nothing is committed.
    let not_held = LeaseHeld {
        fencing: lease.fencing + 1,
        ..lease.clone()
    };
    assert!(matches!(
        store.free_ended_holder(site, &beta.id, &not_held).await,
        Err(StoreError::Unavailable(_))
    ));
    assert_eq!(store.holder_of(site).await.unwrap(), Some(beta.id.clone()));
    assert_eq!(
        store.placement_of(site).await.unwrap().unwrap().revision,
        revision
    );
    // Under it, the holder goes, the number rises, one event is written.
    assert!(
        store
            .free_ended_holder(site, &beta.id, &lease)
            .await
            .unwrap()
    );
    assert_eq!(store.holder_of(site).await.unwrap(), None);
    assert!(store.spaces_held_by(&beta.id).await.unwrap().is_empty());
    assert_eq!(
        store.placement_of(site).await.unwrap().unwrap().revision,
        revision + 1
    );
    assert!(
        !store
            .free_ended_holder(site, &beta.id, &lease)
            .await
            .unwrap()
    );
    let freed: Vec<_> = store
        .list_events(Some(site), None, 50)
        .await
        .unwrap()
        .into_iter()
        .filter(|event| event.kind == "space.holder_freed")
        .collect();
    assert_eq!(freed.len(), 1, "{freed:?}");
    assert!(
        freed[0].detail.to_string().contains(beta.id.as_str()),
        "{freed:?}"
    );
    // Another space of another holder is as it was.
    assert_eq!(
        store.holder_of(other).await.unwrap(),
        Some(gamma.id.clone())
    );
    // The space can be held again, by another member.
    assert_eq!(
        store.hold_space(site, &alpha.id).await.unwrap(),
        Some(alpha.id.clone())
    );
    // A member that left with nothing running is ended too.
    assert!(store.leave_member(&gamma.id, false).await.unwrap());
    assert!(
        store
            .free_ended_holder(other, &gamma.id, &lease)
            .await
            .unwrap()
    );
    assert_eq!(store.holder_of(other).await.unwrap(), None);
}

/// The wait of the tests of taking back: long beside the test.
const LONG: std::time::Duration = std::time::Duration::from_secs(600);

/// [C92, C100] A later member of the node takes back the spaces that the
/// earlier one holds, all in one call, while the wait is not over: never
/// of a member that is not gone, nor once its last heartbeat is as old as
/// the wait, although the janitor has not freed them. Whichever of the
/// two comes first, the taking back or the freeing, the other finds
/// nothing.
pub async fn held_spaces_are_taken_back_within_the_wait_only<S: Store>(store: &S) {
    let alpha = first(store, "alpha").await;
    let beta = further(store, "beta", &alpha).await;
    let lease = janitor(store, &alpha).await;
    let mut held = Vec::new();
    for name in ["site", "other", "late"] {
        let space = a_space(store, name).await;
        assert_eq!(
            store.hold_space(space, &beta.id).await.unwrap(),
            Some(beta.id.clone())
        );
        held.push(space);
    }
    held.sort_unstable();
    let nothing: Vec<SpaceId> = Vec::new();
    // Not gone: its spaces are its own.
    let taken = store.take_back_spaces(&beta.id, &alpha.id, LONG).await;
    assert_eq!(taken.unwrap(), nothing);
    gone(store, &beta, &lease).await;
    let again = further(store, "beta", &alpha).await;
    // The wait is over and the janitor has not come yet: nothing.
    std::thread::sleep(std::time::Duration::from_millis(5));
    let taken = store
        .take_back_spaces(&beta.id, &again.id, std::time::Duration::from_millis(1))
        .await;
    assert_eq!(taken.unwrap(), nothing);
    assert_eq!(store.spaces_held_by(&beta.id).await.unwrap(), held);
    // The janitor came first for one of them.
    let freed = held.remove(1);
    assert!(
        store
            .free_ended_holder(freed, &beta.id, &lease)
            .await
            .unwrap()
    );
    let mut before = Vec::new();
    for space in &held {
        before.push(revision(store, *space).await);
    }
    let taken = store
        .take_back_spaces(&beta.id, &again.id, LONG)
        .await
        .unwrap();
    assert_eq!(taken, held);
    assert_eq!(store.spaces_held_by(&again.id).await.unwrap(), held);
    assert_eq!(store.holder_of(freed).await.unwrap(), None);
    for (space, before) in held.iter().zip(before) {
        assert_eq!(revision(store, *space).await, before + 1);
        // The janitor comes second.
        assert!(
            !store
                .free_ended_holder(*space, &beta.id, &lease)
                .await
                .unwrap()
        );
        assert_eq!(
            store.holder_of(*space).await.unwrap(),
            Some(again.id.clone())
        );
    }
    // Once: there is nothing left.
    let taken = store
        .take_back_spaces(&beta.id, &again.id, LONG)
        .await
        .unwrap();
    assert_eq!(taken, Vec::new());
}

/// [C100, C111] For each way a member ends: the spaces of one that was
/// silent, and of one that left while something of it ran and was cleaned,
/// are taken back, by the same limit. One that left so and is not cleaned
/// is succeeded instead; one that left with nothing running, and one that
/// was succeeded, give nothing back.
pub async fn held_spaces_are_taken_back_by_how_the_member_ended<S: Store>(store: &S) {
    let alpha = first(store, "alpha").await;
    let lease = janitor(store, &alpha).await;
    let nothing: Vec<SpaceId> = Vec::new();
    for (name, why, clean, back) in [
        ("silent", EndedWhy::Silent, true, true),
        ("silent-young", EndedWhy::Silent, false, true),
        ("left", EndedWhy::StoppedRunning, true, true),
        ("left-young", EndedWhy::StoppedRunning, false, false),
        ("stopped", EndedWhy::Stopped, false, false),
    ] {
        let earlier = further(store, name, &alpha).await;
        let space = a_space(store, &format!("of-{name}")).await;
        assert_eq!(
            store.hold_space(space, &earlier.id).await.unwrap(),
            Some(earlier.id.clone())
        );
        match why {
            EndedWhy::Silent => gone(store, &earlier, &lease).await,
            _ => {
                let running = why == EndedWhy::StoppedRunning;
                assert!(store.leave_member(&earlier.id, running).await.unwrap());
            }
        }
        if clean {
            let cleaned = store.clean_member(&earlier.id, &lease).await.unwrap();
            assert!(cleaned.is_some(), "{name}");
        }
        let row = store.member(&earlier.id).await.unwrap().unwrap();
        assert_eq!(row.ended_why, Some(why), "{name}");
        let later = further(store, &format!("{name}-later"), &alpha).await;
        std::thread::sleep(Duration::from_millis(5));
        let taken = store
            .take_back_spaces(&earlier.id, &later.id, Duration::from_millis(1))
            .await
            .unwrap();
        assert_eq!(taken, nothing, "{name}: the limit is over");
        let taken = store
            .take_back_spaces(&earlier.id, &later.id, LONG)
            .await
            .unwrap();
        assert_eq!(taken, if back { vec![space] } else { vec![] }, "{name}");
        let holder = if back { &later.id } else { &earlier.id };
        assert_eq!(
            store.holder_of(space).await.unwrap(),
            Some(holder.clone()),
            "{name}"
        );
    }
    // The succession has moved what the member held.
    let earlier = further(store, "succeeded", &alpha).await;
    let space = a_space(store, "of-succeeded").await;
    store.hold_space(space, &earlier.id).await.unwrap();
    let successor = new_member("succeeded");
    let succeeding = JoinRule {
        succeeds: Some(earlier.id.clone()),
        ..rule()
    };
    store.join_member(&successor, &succeeding).await.unwrap();
    let row = store.member(&earlier.id).await.unwrap().unwrap();
    assert_eq!(row.ended_why, Some(EndedWhy::Succeeded));
    let taken = store
        .take_back_spaces(&earlier.id, &alpha.id, LONG)
        .await
        .unwrap();
    assert_eq!(taken, nothing);
    assert_eq!(store.holder_of(space).await.unwrap(), Some(successor.id));
}

/// [C100, C111] What another member holds, and what nobody holds, stays as
/// it is; so do the spaces of a member that left and is not cleaned, and a
/// space with an instance elsewhere that is not the later member's. A member that is
/// ended takes nothing.
pub async fn what_is_not_the_gone_member_s_is_not_taken_back<S: Store>(store: &S) {
    let alpha = first(store, "alpha").await;
    let beta = further(store, "beta", &alpha).await;
    let gamma = further(store, "gamma", &alpha).await;
    let lease = janitor(store, &alpha).await;
    let of_alpha = a_space(store, "of-alpha").await;
    let of_nobody = a_space(store, "of-nobody").await;
    let of_beta = a_space(store, "of-beta").await;
    let elsewhere = a_space(store, "elsewhere").await;
    let of_gamma = a_space(store, "of-gamma").await;
    store.make_place(of_nobody).await.unwrap();
    for (space, node) in [
        (of_alpha, &alpha),
        (of_beta, &beta),
        (elsewhere, &beta),
        (of_gamma, &gamma),
    ] {
        assert_eq!(
            store.hold_space(space, &node.id).await.unwrap(),
            Some(node.id.clone())
        );
    }
    // The janitor's member has a pod of the space since the cleaning.
    let pod = RemoteInstance {
        space_id: elsewhere,
        ..super::remote::instance(alpha.id.as_str(), 1)
    };
    assert!(store.insert_remote_instance(&pod).await.unwrap());
    gone(store, &beta, &lease).await;
    assert!(store.leave_member(&gamma.id, true).await.unwrap());
    let again = further(store, "beta", &alpha).await;
    // An ended member takes nothing.
    let taken = store.take_back_spaces(&beta.id, &gamma.id, LONG).await;
    assert!(!taken.is_ok_and(|taken| !taken.is_empty()));
    let taken = store
        .take_back_spaces(&gamma.id, &again.id, LONG)
        .await
        .unwrap();
    assert_eq!(taken, Vec::new(), "left, and not cleaned: it is succeeded");
    let taken = store
        .take_back_spaces(&beta.id, &again.id, LONG)
        .await
        .unwrap();
    assert_eq!(taken, vec![of_beta]);
    for (space, holder) in [
        (of_alpha, Some(&alpha)),
        (of_nobody, None),
        (of_beta, Some(&again)),
        (elsewhere, Some(&beta)),
        (of_gamma, Some(&gamma)),
    ] {
        assert_eq!(
            store.holder_of(space).await.unwrap(),
            holder.map(|member| member.id.clone())
        );
    }
}

/// The entries of a `gone` member count for nothing, and those of a
/// member that left as `stopped_running` for the maximum and the minimum
/// until it is cleaned (C111). The cleaning deletes a member's entries
/// and the rows of its users' own instances and reports them; a second
/// cleaning changes nothing, and what a member that joined again claimed
/// since is kept.
pub async fn entries_of_ended_members<S: Store>(store: &S) {
    let alpha = first(store, "alpha").await;
    let beta = further(store, "beta", &alpha).await;
    let gamma = further(store, "gamma", &alpha).await;
    let lease = janitor(store, &alpha).await;
    let site = a_space(store, "site").await;
    let own = a_space(store, "own").await;
    let one = VersionId::new();
    let ada = UserId::new();
    let limits = (2, 2);
    let (demand, minimum) = (ClaimReason::Demand, ClaimReason::Minimum);
    // `beta` has the two instances of the site, and ada's own.
    for _ in 0..2 {
        assert_eq!(
            claim(store, &beta, site, one, 0, limits, minimum).await,
            Claimed::Yes
        );
    }
    let of_beta = PlaceClaim {
        short_for_ms: 0,
        user: Some(ada),
        ..asked(&beta, own, one, 0, (4, 0), demand)
    };
    assert_eq!(store.claim_place(&of_beta).await.unwrap(), Claimed::Yes);
    assert_eq!(store.below_minimum().await.unwrap(), Vec::new());

    // The only entries of the site belong to a member that is gone.
    gone(store, &beta, &lease).await;
    assert_eq!(
        store.below_minimum().await.unwrap(),
        vec![BelowMinimum {
            space: site,
            wanted: 0,
            missing: 2,
        }]
    );
    assert_eq!(
        store.entries_of(site).await.unwrap(),
        vec![entry(site, &beta.id, one, 0, 2)],
        "its rows stay until it is cleaned"
    );
    // Its user's own instance is no one's.
    let of_alpha = PlaceClaim {
        short_for_ms: 0,
        node: alpha.id.clone(),
        ..of_beta.clone()
    };
    assert_eq!(store.claim_place(&of_alpha).await.unwrap(), Claimed::Yes);
    assert_eq!(
        store.bound_instance(own, ada).await.unwrap(),
        Some(alpha.id.clone())
    );
    store
        .release_place(&alpha.id, own, one, 0, Some(ada))
        .await
        .unwrap();
    // `gamma` starts the two that are missing, and leaves while they run.
    for _ in 0..2 {
        assert_eq!(
            claim(store, &gamma, site, one, 0, limits, minimum).await,
            Claimed::Yes
        );
    }
    assert_eq!(
        claim(store, &gamma, site, one, 0, limits, demand).await,
        Claimed::Full
    );
    assert_eq!(store.claim_place(&of_beta).await.unwrap(), Claimed::Full);

    // The cleaning removes what the gone member had, and says so.
    let report = store
        .clean_member(&beta.id, &lease)
        .await
        .unwrap()
        .expect("the member is cleaned");
    assert_eq!((report.places, report.bound), (3, 0));
    let of_gamma = vec![entry(site, &gamma.id, one, 0, 2)];
    assert_eq!(store.entries_all().await.unwrap(), of_gamma);
    assert_eq!(store.clean_member(&beta.id, &lease).await.unwrap(), None);
    assert_eq!(store.entries_all().await.unwrap(), of_gamma);

    assert!(store.leave_member(&gamma.id, true).await.unwrap());
    assert_eq!(store.below_minimum().await.unwrap(), Vec::new());
    assert_eq!(
        claim(store, &alpha, site, one, 0, limits, demand).await,
        Claimed::Full,
        "what it left running counts for the maximum"
    );
    assert_eq!(
        claim(store, &alpha, site, one, 0, limits, minimum).await,
        Claimed::Full
    );
    let of_gamma_user = PlaceClaim {
        short_for_ms: 0,
        node: gamma.id.clone(),
        ..of_beta.clone()
    };
    assert_eq!(
        store.claim_place(&of_gamma_user).await.unwrap(),
        Claimed::Full,
        "an ended member is given nothing"
    );
    tokio::time::sleep(Duration::from_millis(5)).await;
    let report = store
        .clean_member(&gamma.id, &lease)
        .await
        .unwrap()
        .expect("the member is cleaned");
    assert_eq!((report.places, report.bound), (2, 0));
    assert_eq!(store.entries_all().await.unwrap(), Vec::new());
    assert_eq!(
        store.below_minimum().await.unwrap(),
        vec![BelowMinimum {
            space: site,
            wanted: 0,
            missing: 2,
        }]
    );

    // The node of `beta` joins again and claims; a cleaning of its
    // earlier row that comes late takes nothing of that.
    let again = further(store, "beta", &alpha).await;
    let of_again = PlaceClaim {
        short_for_ms: 0,
        node: again.id.clone(),
        ..of_beta.clone()
    };
    assert_eq!(store.claim_place(&of_again).await.unwrap(), Claimed::Yes);
    assert_eq!(
        claim(store, &again, site, one, 0, limits, minimum).await,
        Claimed::Yes
    );
    assert_eq!(store.clean_member(&beta.id, &lease).await.unwrap(), None);
    let mut expected = vec![
        entry(own, &again.id, one, 0, 1),
        entry(site, &again.id, one, 0, 1),
    ];
    expected.sort_by_key(|entry| entry.space.to_string());
    assert_eq!(store.entries_all().await.unwrap(), expected);
    assert_eq!(
        store.bound_instance(own, ada).await.unwrap(),
        Some(again.id.clone())
    );
    // A user's own row of a member that is cleaned goes with it.
    gone(store, &again, &lease).await;
    let report = store
        .clean_member(&again.id, &lease)
        .await
        .unwrap()
        .expect("the member is cleaned");
    assert_eq!((report.places, report.bound), (2, 1));
    assert_eq!(store.bound_instance(own, ada).await.unwrap(), None);
}
// ---------------------------------------------------------------------
// The writes that change what a spec is built from (stage 5, piece
// 5.2c2): each raises the space's number in its own transaction. A case
// per method fails when the number stays.

/// A stored space named `name`, of a user of the same name, with its
/// owner.
async fn a_stored_space<S: Store>(store: &S, name: &str) -> (User, Space) {
    let owner = user(name);
    store.insert_user(&owner).await.unwrap();
    let row = space(name, &owner);
    store.insert_space(&row).await.unwrap();
    (owner, row)
}

/// A job space with two versions.
async fn a_job_space<S: Store>(store: &S) -> (Space, Version, Version) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let mut report = space("report", &ada);
    report.kind = SpaceKind::Job;
    report.content_type = "quarto".to_owned();
    store.insert_space(&report).await.unwrap();
    let files = bundle(&report, "sha256:aaaa");
    store.insert_bundle(&files).await.unwrap();
    let mut one = version(&files);
    one.plan = job_plan();
    let one = store.insert_version(&one).await.unwrap();
    let two = store.insert_version(&version(&files)).await.unwrap();
    (report, one, two)
}

/// A stored space with an integration attached to it in the given way.
async fn an_attached_space<S: Store>(store: &S, way: AttachedAs) -> (Space, Integration) {
    let (ada, site) = a_stored_space(store, "site").await;
    let github = integration("github");
    store.insert_integration(&github).await.unwrap();
    store
        .put_attachment(&attachment_of(&site, &github, way, &ada), site.owner)
        .await
        .unwrap();
    (site, github)
}

/// The space's number: 0 for a space that has no row.
async fn number<S: Store>(store: &S, space: SpaceId) -> i64 {
    store.wanted_of(&[space]).await.unwrap()[0].1
}

/// The minimum of the space's row.
async fn minimum<S: Store>(store: &S, space: SpaceId) -> u32 {
    store
        .placement_of(space)
        .await
        .unwrap()
        .expect("the row")
        .minimum
}

/// `make_place` makes the row of a space that has none, with the number
/// 0 and the minimum 0, and leaves a row that is there as it is, whatever
/// its minimum: for a caller that writes no minimum of a row another node
/// may have made in the meantime (C143, L3).
pub async fn a_row_is_made_and_left_alone<S: Store>(store: &S) {
    let alpha = first(store, "alpha").await;
    let site = a_space(store, "site").await;
    assert_eq!(store.placement_of(site).await.unwrap(), None);
    assert_eq!(store.make_place(site).await.unwrap(), 0);
    let row = store.placement_of(site).await.unwrap().expect("the row");
    assert_eq!((row.wanted, row.minimum), (0, 0));
    // A claim brings a minimum, and the number moves.
    assert_eq!(
        claim(
            store,
            &alpha,
            site,
            VersionId::new(),
            0,
            (4, 2),
            ClaimReason::Minimum
        )
        .await,
        Claimed::Yes
    );
    assert_eq!(store.raise_wanted(site, 2).await.unwrap(), 1);
    assert_eq!(store.make_place(site).await.unwrap(), 1);
    let row = store.placement_of(site).await.unwrap().unwrap();
    assert_eq!((row.wanted, row.minimum), (1, 2));
    // A space that does not exist gets no row.
    let nowhere = SpaceId::new();
    assert_eq!(store.make_place(nowhere).await.unwrap(), 0);
    assert_eq!(store.placement_of(nowhere).await.unwrap(), None);
}

/// A raise writes the minimum the space's own settings set, and keeps
/// the row's when they set none: the store does not know the
/// installation's defaults (C126(1), C139(1)).
pub async fn a_raise_writes_the_minimum_of_the_space<S: Store>(store: &S) {
    let alpha = first(store, "alpha").await;
    let (_, site) = a_stored_space(store, "site").await;
    assert_eq!(
        claim(
            store,
            &alpha,
            site.id,
            VersionId::new(),
            0,
            (4, 2),
            ClaimReason::Minimum
        )
        .await,
        Claimed::Yes
    );
    assert_eq!(minimum(store, site.id).await, 2);
    // The space sets none: a change of settings leaves the minimum alone.
    let mut stored = store.space(site.id).await.unwrap().unwrap();
    stored.title = Some("A title".to_owned());
    store.update_space(&stored).await.unwrap();
    assert_eq!(minimum(store, site.id).await, 2);
    // The space sets one: the write that brings it writes the minimum.
    let mut stored = store.space(site.id).await.unwrap().unwrap();
    stored.settings.capacity.min_instances = Some(3);
    store.update_space(&stored).await.unwrap();
    assert_eq!(minimum(store, site.id).await, 3);
    // It sets none again: the row keeps what it has until a claim brings
    // the minimum of the settings as resolved.
    let mut stored = store.space(site.id).await.unwrap().unwrap();
    stored.settings.capacity.min_instances = None;
    store.update_space(&stored).await.unwrap();
    assert_eq!(minimum(store, site.id).await, 3);
}

/// `update_space`: an activation of a service version, then a change of
/// the row.
pub async fn update_space_raises_the_number<S: Store>(store: &S) {
    let (_, site) = a_stored_space(store, "site").await;
    let files = bundle(&site, "sha256:aaaa");
    store.insert_bundle(&files).await.unwrap();
    let one = store.insert_version(&version(&files)).await.unwrap();
    let mut active = site.clone();
    active.active_version_id = Some(one.id);
    store.update_space(&active).await.unwrap();
    assert_eq!(number(store, site.id).await, 1, "an activation");
    let mut changed = store.space(site.id).await.unwrap().unwrap();
    changed.title = Some("A title".to_owned());
    store.update_space(&changed).await.unwrap();
    assert_eq!(number(store, site.id).await, 2, "a change of the row");
}

/// `update_title_settings_and_self_access`: a change of settings.
pub async fn update_title_settings_and_self_access_raises_the_number<S: Store>(store: &S) {
    let (_, mut site) = a_stored_space(store, "site").await;
    site.settings.capacity.max_instances = Some(4);
    store
        .update_title_settings_and_self_access(&site, None)
        .await
        .unwrap();
    assert_eq!(number(store, site.id).await, 1);
}

/// `change_secret`: a secret set.
pub async fn change_secret_raises_the_number<S: Store>(store: &S) {
    let (_, site) = a_stored_space(store, "site").await;
    let set = SecretChange::Set {
        name: "A".to_owned(),
        key_id: "key-1".to_owned(),
        ciphertext: vec![1],
    };
    store.change_secret(site.id, &set, T0 + 1).await.unwrap();
    assert_eq!(number(store, site.id).await, 1);
}

/// `change_secrets`: several secrets set as one.
pub async fn change_secrets_raises_the_number<S: Store>(store: &S) {
    let (_, site) = a_stored_space(store, "site").await;
    let changes = [
        SecretChange::Set {
            name: "A".to_owned(),
            key_id: "key-1".to_owned(),
            ciphertext: vec![1],
        },
        SecretChange::Set {
            name: "B".to_owned(),
            key_id: "key-1".to_owned(),
            ciphertext: vec![2],
        },
    ];
    store
        .change_secrets(site.id, &changes, T0 + 1)
        .await
        .unwrap();
    assert_eq!(number(store, site.id).await, 1);
}

/// `activate_job_version`: a job's version made active.
pub async fn activate_job_version_raises_the_number<S: Store>(store: &S) {
    let (report, one, _) = a_job_space(store).await;
    let mut active = report.clone();
    active.active_version_id = Some(one.id);
    active.updated_at = T0 + 1;
    store.activate_job_version(&active, None).await.unwrap();
    assert_eq!(number(store, report.id).await, 1);
}

/// `activate_job_version_with`: two versions made active, one after
/// the other.
pub async fn activate_job_version_with_raises_the_number<S: Store>(store: &S) {
    let (report, one, two) = a_job_space(store).await;
    let mut active = report.clone();
    active.active_version_id = Some(one.id);
    active.updated_at = T0 + 1;
    store
        .activate_job_version_with(&active, None, &[])
        .await
        .unwrap();
    assert_eq!(number(store, report.id).await, 1);
    let mut next = store.space(report.id).await.unwrap().unwrap();
    next.active_version_id = Some(two.id);
    next.updated_at = T0 + 2;
    store
        .activate_job_version_with(&next, None, &[])
        .await
        .unwrap();
    assert_eq!(number(store, report.id).await, 2);
}

/// `put_attachment`: an integration attached to a space.
pub async fn put_attachment_raises_the_number<S: Store>(store: &S) {
    let (site, _) = an_attached_space(store, AttachedAs::Viewer).await;
    assert_eq!(number(store, site.id).await, 1);
}

/// `delete_attachment`: an integration detached from a space. One that
/// was not attached changes nothing.
pub async fn delete_attachment_raises_the_number<S: Store>(store: &S) {
    let (site, github) = an_attached_space(store, AttachedAs::Viewer).await;
    let before = number(store, site.id).await;
    assert!(
        store
            .delete_attachment(site.id, github.id, site.owner)
            .await
            .unwrap()
    );
    assert_eq!(number(store, site.id).await, before + 1);
    assert!(
        !store
            .delete_attachment(site.id, github.id, site.owner)
            .await
            .unwrap()
    );
    assert_eq!(number(store, site.id).await, before + 1);
}

/// `owner_changed`: the attachments of a new owner are removed. With
/// none left, nothing changes.
pub async fn owner_changed_raises_the_number<S: Store>(store: &S) {
    let (site, _) = an_attached_space(store, AttachedAs::Owner).await;
    let before = number(store, site.id).await;
    store.owner_changed(site.id).await.unwrap();
    assert_eq!(number(store, site.id).await, before + 1);
    store.owner_changed(site.id).await.unwrap();
    assert_eq!(number(store, site.id).await, before + 1);
}

/// `update_integration`: an integration that a space has attached
/// changes.
pub async fn update_integration_raises_the_number<S: Store>(store: &S) {
    let (site, mut github) = an_attached_space(store, AttachedAs::Viewer).await;
    let before = number(store, site.id).await;
    github.display_name = "GitHub Enterprise".to_owned();
    store
        .update_integration(&github, false, T0 + 1)
        .await
        .unwrap();
    assert_eq!(number(store, site.id).await, before + 1);
}

/// `delete_integration`: an integration that a space has attached is
/// deleted.
pub async fn delete_integration_raises_the_number<S: Store>(store: &S) {
    let (site, github) = an_attached_space(store, AttachedAs::Viewer).await;
    let before = number(store, site.id).await;
    store.delete_integration(github.id).await.unwrap();
    assert_eq!(number(store, site.id).await, before + 1);
}

/// `record_space_backend`: a backend assigned to a space. One that was
/// there already changes nothing.
pub async fn record_space_backend_raises_the_number<S: Store>(store: &S) {
    let (_, site) = a_stored_space(store, "site").await;
    assert_eq!(
        store.record_space_backend(site.id, "local").await.unwrap(),
        "local"
    );
    assert_eq!(number(store, site.id).await, 1);
    assert_eq!(
        store.record_space_backend(site.id, "other").await.unwrap(),
        "local"
    );
    assert_eq!(number(store, site.id).await, 1);
}

/// `set_space_backend`: a space moved to another backend.
pub async fn set_space_backend_raises_the_number<S: Store>(store: &S) {
    let (_, site) = a_stored_space(store, "site").await;
    store.record_space_backend(site.id, "local").await.unwrap();
    store
        .set_space_backend(site.id, "local", "other")
        .await
        .unwrap();
    assert_eq!(number(store, site.id).await, 2);
}

/// `update_space_moved`: the activation of a move.
pub async fn update_space_moved_raises_the_number<S: Store>(store: &S) {
    let (_, site) = a_stored_space(store, "site").await;
    store.record_space_backend(site.id, "a").await.unwrap();
    let mut active = store.space(site.id).await.unwrap().unwrap();
    active.title = Some("A title".to_owned());
    store.update_space_moved(&active, "a", "b").await.unwrap();
    assert_eq!(number(store, site.id).await, 2);
}

/// `set_primary_address`: another address made the primary one. An
/// address that is added is not primary and is not part of a spec; the
/// one that is primary already changes nothing.
pub async fn set_primary_address_raises_the_number<S: Store>(store: &S) {
    let (_, site) = a_stored_space(store, "site").await;
    store
        .insert_address(&alias(&site, "one"), 10)
        .await
        .unwrap();
    assert_eq!(number(store, site.id).await, 0);
    store
        .set_primary_address(site.id, "one", T0 + 1)
        .await
        .unwrap()
        .expect("the address");
    assert_eq!(number(store, site.id).await, 1);
    store
        .set_primary_address(site.id, "one", T0 + 2)
        .await
        .unwrap();
    assert_eq!(number(store, site.id).await, 1);
}

/// `delete_address`: the primary address deleted. An alias that is not
/// primary is not part of a spec.
pub async fn delete_address_raises_the_number<S: Store>(store: &S) {
    let (_, site) = a_stored_space(store, "site").await;
    store
        .insert_address(&alias(&site, "one"), 10)
        .await
        .unwrap();
    store
        .insert_address(&alias(&site, "two"), 10)
        .await
        .unwrap();
    store
        .set_primary_address(site.id, "one", T0 + 1)
        .await
        .unwrap();
    let before = number(store, site.id).await;
    store.delete_address(site.id, "two", T0 + 2).await.unwrap();
    assert_eq!(number(store, site.id).await, before);
    store
        .delete_address(site.id, "one", T0 + 3)
        .await
        .unwrap()
        .expect("the address");
    assert_eq!(number(store, site.id).await, before + 1);
}

// ---------------------------------------------------------------------
// A space that one member holds (stage 5, piece 5.2c3; C75).

/// A claim of `node` for a space kept on one member (`one`), or not.
fn asked_one(node: &Member, space: SpaceId, version: VersionId, one: bool) -> PlaceClaim {
    let mut claim = asked(node, space, version, 0, (4, 0), ClaimReason::Demand);
    claim.limits.one = one;
    claim
}

/// [C75] The first claim of a space kept on one member writes the holder
/// and the same member claims on; `hold_space` and `free_space` are the
/// calls for the rest, and a claim of a space that is not asked to be so
/// kept leaves the holder as it is (C157).
pub async fn the_first_claim_writes_the_holder<S: Store>(store: &S) {
    let alpha = first(store, "alpha").await;
    let site = a_space(store, "site").await;
    let one = VersionId::new();
    assert_eq!(store.holder_of(site).await.unwrap(), None);
    // A claim of a space that is not kept on one member writes none.
    assert_eq!(
        store
            .claim_place(&asked_one(&alpha, site, one, false))
            .await
            .unwrap(),
        Claimed::Yes
    );
    assert_eq!(store.holder_of(site).await.unwrap(), None);
    assert_eq!(
        store
            .claim_place(&asked_one(&alpha, site, one, true))
            .await
            .unwrap(),
        Claimed::Yes
    );
    assert_eq!(store.holder_of(site).await.unwrap(), Some(alpha.id.clone()));
    assert_eq!(
        store.placement_of(site).await.unwrap().unwrap().holder,
        Some(alpha.id.clone())
    );
    // The holder claims on.
    assert_eq!(
        store
            .claim_place(&asked_one(&alpha, site, one, true))
            .await
            .unwrap(),
        Claimed::Yes
    );
    // Freeing is by the holder only; a stranger changes nothing.
    assert!(!store.free_space(site, &NodeId::new()).await.unwrap());
    assert_eq!(store.holder_of(site).await.unwrap(), Some(alpha.id.clone()));
    assert!(store.free_space(site, &alpha.id).await.unwrap());
    assert!(!store.free_space(site, &alpha.id).await.unwrap());
    assert_eq!(store.holder_of(site).await.unwrap(), None);
    // `hold_space` makes the member the holder, once.
    assert_eq!(
        store.hold_space(site, &alpha.id).await.unwrap(),
        Some(alpha.id.clone())
    );
    assert_eq!(store.holder_of(site).await.unwrap(), Some(alpha.id.clone()));
    // A claim that does not ask for one node, at the present number,
    // does not free it (C157).
    assert_eq!(
        store
            .claim_place(&asked_one(&alpha, site, one, false))
            .await
            .unwrap(),
        Claimed::Yes
    );
    assert_eq!(store.holder_of(site).await.unwrap(), Some(alpha.id.clone()));
    assert!(store.free_space(site, &alpha.id).await.unwrap());
    // A space that does not exist, and a member that is not one, have
    // no holder to make.
    assert_eq!(
        store.hold_space(SpaceId::new(), &alpha.id).await.unwrap(),
        None
    );
    assert_eq!(store.hold_space(site, &NodeId::new()).await.unwrap(), None);
    assert_eq!(store.holder_of(site).await.unwrap(), None);
}

/// [C75] A change of the space's own settings to `"one"` names the holder
/// from the instances there are, and a change to `"any"` frees it.
pub async fn a_change_to_one_names_the_holder_and_a_change_to_any_frees_it<S: Store>(store: &S) {
    let alpha = first(store, "alpha").await;
    let (_, mut site) = a_stored_space(store, "site").await;
    let version = VersionId::new();
    // No instance: nothing to name.
    site.settings.capacity.nodes = Some(openseat_types::settings::Nodes::One);
    store
        .update_title_settings_and_self_access(&site, None)
        .await
        .unwrap();
    assert_eq!(store.holder_of(site.id).await.unwrap(), None);
    // The setting is read from the row (a node that rejoins reads it when
    // the space has no holder), and a space that is not there has none.
    assert_eq!(
        store.own_nodes_of(site.id).await.unwrap(),
        Some(openseat_types::settings::Nodes::One)
    );
    assert_eq!(store.own_nodes_of(SpaceId::new()).await.unwrap(), None);
    let wanted = number(store, site.id).await;
    assert_eq!(
        claim(
            store,
            &alpha,
            site.id,
            version,
            wanted,
            (4, 0),
            ClaimReason::Demand
        )
        .await,
        Claimed::Yes
    );
    assert_eq!(store.holder_of(site.id).await.unwrap(), None);
    let mut again = store.space(site.id).await.unwrap().unwrap();
    again.title = Some("Changed".to_owned());
    store.update_space(&again).await.unwrap();
    assert_eq!(
        store.holder_of(site.id).await.unwrap(),
        Some(alpha.id.clone()),
        "a write while the setting is `one` names the holder"
    );
    let mut any = store.space(site.id).await.unwrap().unwrap();
    any.settings.capacity.nodes = Some(openseat_types::settings::Nodes::Any);
    store
        .update_title_settings_and_self_access(&any, None)
        .await
        .unwrap();
    assert_eq!(
        store.own_nodes_of(site.id).await.unwrap(),
        Some(openseat_types::settings::Nodes::Any)
    );
    assert_eq!(store.holder_of(site.id).await.unwrap(), None);
}

/// [C75] While a holder is set, a claim of another member is refused and
/// names the holder, and writes no entry; a claim at a stale number is
/// still stale.
pub async fn another_member_s_claim_is_refused_with_the_holder<S: Store>(store: &S) {
    let alpha = first(store, "alpha").await;
    let beta = further(store, "beta", &alpha).await;
    let site = a_space(store, "site").await;
    let other = a_space(store, "other").await;
    let version = VersionId::new();
    assert_eq!(
        store
            .claim_place(&asked_one(&alpha, site, version, true))
            .await
            .unwrap(),
        Claimed::Yes
    );
    let before = revision(store, site).await;
    for _ in 0..2 {
        assert_eq!(
            store
                .claim_place(&asked_one(&beta, site, version, true))
                .await
                .unwrap(),
            Claimed::HeldBy(alpha.id.clone())
        );
    }
    assert_eq!(
        revision(store, site).await,
        before,
        "a refusal writes nothing"
    );
    assert_eq!(
        store.entries_of(site).await.unwrap(),
        vec![entry(site, &alpha.id, version, 0, 1)]
    );
    let mut stale = asked_one(&beta, site, version, true);
    stale.wanted = 7;
    assert_eq!(
        store.claim_place(&stale).await.unwrap(),
        Claimed::Stale { wanted: 0 }
    );
    // Another space is not held, and the same member may hold it.
    assert_eq!(
        store
            .claim_place(&asked_one(&beta, other, version, true))
            .await
            .unwrap(),
        Claimed::Yes
    );
    assert_eq!(store.holder_of(other).await.unwrap(), Some(beta.id.clone()));
    // `hold_space` answers the holder to another member.
    assert_eq!(
        store.hold_space(site, &beta.id).await.unwrap(),
        Some(alpha.id.clone())
    );
    // Freed, and with no instance of the first, the other member may
    // hold it: the instances there are name the holder (C75).
    assert!(store.free_space(site, &alpha.id).await.unwrap());
    assert_eq!(
        store
            .claim_place(&asked_one(&beta, site, version, true))
            .await
            .unwrap(),
        Claimed::HeldBy(alpha.id.clone()),
        "alpha still has an instance"
    );
    assert!(store.free_space(site, &alpha.id).await.unwrap());
    store
        .release_place(&alpha.id, site, version, 0, None)
        .await
        .unwrap();
    assert_eq!(
        store
            .claim_place(&asked_one(&beta, site, version, true))
            .await
            .unwrap(),
        Claimed::Yes
    );
    assert_eq!(store.holder_of(site).await.unwrap(), Some(beta.id.clone()));
}

/// [C75] When the setting changes to `"one"` while several members have
/// instances, the change's transaction names the member with the most
/// instances, the lowest id among equals.
pub async fn the_holder_named_by_a_change_has_the_most_instances<S: Store>(store: &S) {
    let alpha = first(store, "alpha").await;
    let beta = further(store, "beta", &alpha).await;
    let gamma = further(store, "gamma", &alpha).await;
    let (_, mut site) = a_stored_space(store, "site").await;
    let version = VersionId::new();
    let wanted = store.make_place(site.id).await.unwrap();
    for (member, count) in [(&alpha, 1), (&beta, 2), (&gamma, 2)] {
        for _ in 0..count {
            assert_eq!(
                claim(
                    store,
                    member,
                    site.id,
                    version,
                    wanted,
                    (8, 0),
                    ClaimReason::Demand
                )
                .await,
                Claimed::Yes
            );
        }
    }
    site.settings.capacity.nodes = Some(openseat_types::settings::Nodes::One);
    store
        .update_title_settings_and_self_access(&site, None)
        .await
        .unwrap();
    let lowest = if beta.id.as_str() < gamma.id.as_str() {
        &beta
    } else {
        &gamma
    };
    assert_eq!(
        store.holder_of(site.id).await.unwrap(),
        Some(lowest.id.clone()),
        "most instances, the lowest id among equals"
    );
    // The members that are not the holder are refused from now on.
    let wanted = number(store, site.id).await;
    let mut ask = asked_one(&alpha, site.id, version, true);
    ask.wanted = wanted;
    assert_eq!(
        store.claim_place(&ask).await.unwrap(),
        Claimed::HeldBy(lowest.id.clone())
    );

    // One member with more than the others wins whatever its id.
    let (_, mut busy) = a_stored_space(store, "busy").await;
    let wanted = store.make_place(busy.id).await.unwrap();
    for (member, count) in [(&alpha, 3), (&beta, 1), (&gamma, 2)] {
        for _ in 0..count {
            claim(
                store,
                member,
                busy.id,
                version,
                wanted,
                (8, 0),
                ClaimReason::Demand,
            )
            .await;
        }
    }
    busy.settings.capacity.nodes = Some(openseat_types::settings::Nodes::One);
    store
        .update_title_settings_and_self_access(&busy, None)
        .await
        .unwrap();
    assert_eq!(
        store.holder_of(busy.id).await.unwrap(),
        Some(alpha.id.clone())
    );
}

/// [C98] The second member of an installation stays `joining` until the
/// confirmation is recorded, which is recorded once and read back.
pub async fn the_second_member_waits_for_the_confirmation<S: Store>(store: &S) {
    let alpha = first(store, "alpha").await;
    assert_eq!(store.confirmation().await.unwrap(), None);
    let beta = joined(store, "beta").await;
    assert_eq!(
        store.activate_member(&beta.id).await.unwrap(),
        MemberActivated::Unconfirmed
    );
    assert_eq!(
        store.activate_member(&beta.id).await.unwrap(),
        MemberActivated::Unconfirmed
    );
    assert!(store.confirm_several_nodes(UserId::new()).await.unwrap());
    let at = store.confirmation().await.unwrap().expect("recorded");
    // Once: a second confirmation changes nothing.
    assert!(!store.confirm_several_nodes(UserId::new()).await.unwrap());
    assert_eq!(store.confirmation().await.unwrap(), Some(at));
    assert!(store.witness_member(&beta.id, &alpha.id).await.unwrap());
    assert_eq!(
        store.activate_member(&beta.id).await.unwrap(),
        MemberActivated::Yes
    );
    // A third member is not asked again.
    let gamma = joined(store, "gamma").await;
    store.witness_member(&gamma.id, &alpha.id).await.unwrap();
    assert_eq!(
        store.activate_member(&gamma.id).await.unwrap(),
        MemberActivated::Yes
    );
}

/// [C98] On every database: the confirmation is recorded once; the first
/// member needs none.
pub async fn the_confirmation_is_recorded_once<S: Store>(store: &S) {
    assert_eq!(store.confirmation().await.unwrap(), None);
    let alpha = joined(store, "alpha").await;
    assert_eq!(
        store.activate_member(&alpha.id).await.unwrap(),
        MemberActivated::Yes
    );
    assert!(store.confirm_several_nodes(UserId::new()).await.unwrap());
    assert!(store.confirmation().await.unwrap().is_some());
    assert!(!store.confirm_several_nodes(UserId::new()).await.unwrap());
}

/// [C157] A claim that does not ask for one node, by the holder or by
/// another member, never clears the holder; a draining member is never
/// named holder, by a claim or by `hold_space`.
pub async fn a_claim_that_does_not_ask_for_one_node_keeps_the_holder_and_a_draining_member_is_not_named<
    S: Store,
>(
    store: &S,
) {
    let alpha = first(store, "alpha").await;
    let beta = further(store, "beta", &alpha).await;
    let site = a_space(store, "site").await;
    let version = VersionId::new();
    assert_eq!(
        store
            .claim_place(&asked_one(&alpha, site, version, true))
            .await
            .unwrap(),
        Claimed::Yes
    );
    for member in [&beta, &alpha, &beta] {
        assert_eq!(
            store
                .claim_place(&asked_one(member, site, version, false))
                .await
                .unwrap(),
            Claimed::Yes
        );
        assert_eq!(
            store.holder_of(site).await.unwrap(),
            Some(alpha.id.clone()),
            "a claim that does not ask for one node clears nothing"
        );
    }
    // Only freeing clears it.
    assert!(store.free_space(site, &alpha.id).await.unwrap());
    assert_eq!(store.holder_of(site).await.unwrap(), None);

    // A draining member is not named: not by its own claim, not by
    // `hold_space`, and not by the instances it has.
    let gamma = further(store, "gamma", &alpha).await;
    let quiet = a_space(store, "quiet").await;
    assert!(store.drain_member(&gamma.id, None).await.unwrap());
    assert_eq!(
        store
            .claim_place(&asked_one(&gamma, quiet, version, true))
            .await
            .unwrap(),
        Claimed::Full
    );
    assert_eq!(store.hold_space(quiet, &gamma.id).await.unwrap(), None);
    assert_eq!(store.holder_of(quiet).await.unwrap(), None);
    assert_eq!(
        store.hold_space(quiet, &beta.id).await.unwrap(),
        Some(beta.id.clone())
    );
}

/// [C157] The confirmation of a second node counts every member that
/// still runs instances, a draining one too.
pub async fn the_confirmation_counts_a_draining_member_that_runs_instances<S: Store>(store: &S) {
    let alpha = first(store, "alpha").await;
    let site = a_space(store, "site").await;
    let version = VersionId::new();
    assert_eq!(
        store
            .claim_place(&asked_one(&alpha, site, version, false))
            .await
            .unwrap(),
        Claimed::Yes
    );
    // The member that drains is not the last that is active; the other
    // one stops, and the confirmation is in: what a second node waits for
    // is then to be seen by a member that counts.
    let gamma = further(store, "gamma", &alpha).await;
    assert!(store.drain_member(&alpha.id, None).await.unwrap());
    assert!(store.leave_member(&gamma.id, false).await.unwrap());
    let beta = joined(store, "beta").await;
    assert_eq!(
        store.activate_member(&beta.id).await.unwrap(),
        MemberActivated::NotSeen,
        "the draining member still runs an instance"
    );
    store
        .release_place(&alpha.id, site, version, 0, None)
        .await
        .unwrap();
    assert_eq!(
        store.activate_member(&beta.id).await.unwrap(),
        MemberActivated::Yes,
        "nothing runs on the draining member any more"
    );
}

/// [C158(4)] A draining member that runs only users' own instances still
/// counts for the confirmation of a second node.
pub async fn the_confirmation_counts_a_draining_member_that_runs_a_user_s_own_instance<S: Store>(
    store: &S,
) {
    let alpha = first(store, "alpha").await;
    let site = a_space(store, "site").await;
    let version = VersionId::new();
    let ada = UserId::new();
    let own = PlaceClaim {
        short_for_ms: 0,
        user: Some(ada),
        ..asked(&alpha, site, version, 0, (4, 0), ClaimReason::Demand)
    };
    assert_eq!(store.claim_place(&own).await.unwrap(), Claimed::Yes);
    let gamma = further(store, "gamma", &alpha).await;
    assert!(store.drain_member(&alpha.id, None).await.unwrap());
    assert!(store.leave_member(&gamma.id, false).await.unwrap());
    let beta = joined(store, "beta").await;
    assert_eq!(
        store.activate_member(&beta.id).await.unwrap(),
        MemberActivated::NotSeen,
        "the draining member still runs a user's own instance"
    );
    store
        .release_place(&alpha.id, site, version, 0, Some(ada))
        .await
        .unwrap();
    assert_eq!(
        store.activate_member(&beta.id).await.unwrap(),
        MemberActivated::Yes
    );
}

/// [C75, C157, 5.2e1] A draining holder of a space kept on one member gives
/// up its places once they are idle, though no other member holds the
/// minimum: no other member can claim while it holds the space. Its last
/// place frees the holder in the same transaction, so that another member
/// claims.
pub async fn a_draining_holder_gives_up_its_last_place_and_the_holder<S: Store>(store: &S) {
    let alpha = first(store, "alpha").await;
    let beta = further(store, "beta", &alpha).await;
    let site = a_space(store, "site").await;
    let one = VersionId::new();
    let mut held = asked(&alpha, site, one, 0, (4, 1), ClaimReason::Minimum);
    held.limits.one = true;
    assert_eq!(store.claim_place(&held).await.unwrap(), Claimed::Yes);
    let mut second = held.clone();
    second.limits.min = 2;
    assert_eq!(store.claim_place(&second).await.unwrap(), Claimed::Yes);
    let mut other = asked(&beta, site, one, 0, (4, 1), ClaimReason::Minimum);
    other.limits.one = true;
    assert_eq!(
        store.claim_place(&other).await.unwrap(),
        Claimed::HeldBy(alpha.id.clone())
    );
    assert!(store.drain_member(&alpha.id, None).await.unwrap());
    // The first place goes and the holder stays: one place is left.
    assert!(
        store
            .shrink_place(&alpha.id, site, one, 0, 1, None)
            .await
            .unwrap()
    );
    assert_eq!(store.holder_of(site).await.unwrap(), Some(alpha.id.clone()));
    assert_eq!(
        store.claim_place(&other).await.unwrap(),
        Claimed::HeldBy(alpha.id.clone())
    );
    // The last place frees the holder, with the row's number raised.
    let before = revision(store, site).await;
    assert!(
        store
            .shrink_place(&alpha.id, site, one, 0, 1, None)
            .await
            .unwrap()
    );
    assert_eq!(store.holder_of(site).await.unwrap(), None);
    assert!(revision(store, site).await > before);
    assert_eq!(store.entries_of(site).await.unwrap(), Vec::new());
    // And another member claims the space.
    assert_eq!(store.claim_place(&other).await.unwrap(), Claimed::Yes);
    assert_eq!(store.holder_of(site).await.unwrap(), Some(beta.id.clone()));
}

/// [C75, 5.2e1, H2] The holder of a drained node is freed only when the node
/// has no place of the space counted: a place that is still there (an
/// instance not yet confirmed stopped) keeps it. The row's number rises
/// once; a node that does not hold the space frees nothing.
pub async fn a_drained_holder_is_freed_only_with_no_place_counted<S: Store>(store: &S) {
    let alpha = first(store, "alpha").await;
    let beta = further(store, "beta", &alpha).await;
    let site = a_space(store, "site").await;
    let one = VersionId::new();
    assert_eq!(
        store
            .claim_place(&asked_one(&alpha, site, one, true))
            .await
            .unwrap(),
        Claimed::Yes
    );
    assert!(store.drain_member(&alpha.id, None).await.unwrap());
    assert!(!store.free_drained_holder(site, &alpha.id).await.unwrap());
    assert_eq!(store.holder_of(site).await.unwrap(), Some(alpha.id.clone()));
    store
        .release_place(&alpha.id, site, one, 0, None)
        .await
        .unwrap();
    assert_eq!(store.holder_of(site).await.unwrap(), Some(alpha.id.clone()));
    assert!(!store.free_drained_holder(site, &beta.id).await.unwrap());
    let before = revision(store, site).await;
    assert!(store.free_drained_holder(site, &alpha.id).await.unwrap());
    assert_eq!(store.holder_of(site).await.unwrap(), None);
    assert_eq!(revision(store, site).await, before + 1);
    assert!(!store.free_drained_holder(site, &alpha.id).await.unwrap());
    assert_eq!(revision(store, site).await, before + 1);
}
