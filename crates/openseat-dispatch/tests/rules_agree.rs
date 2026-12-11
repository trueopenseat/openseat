//! The in-memory places of these tests decide as the store does.
//!
//! The dispatcher's tests run against a `Placement` kept in memory, which
//! has its own copy of the rules of the maximum, of twice the maximum, of
//! the minimum and of scaling down. A change of a rule in the store would
//! not be seen there, so this test runs one long, fixed sequence of calls
//! of one node against both and compares every answer and the count the
//! node holds after it (C131, round b).

mod common;

use common::Places;
use openseat_store::conformance as fx;
use openseat_store::conformance::members::joined;
use openseat_store::model::PlaceClaim;
use openseat_store::repo::{PlacementRepo, SpaceRepo, UserRepo};
use openseat_store::sqlite::SqliteStore;
use openseat_types::id::VersionId;
use openseat_types::ports::{ClaimReason, PlaceLimits, Placement};
use std::sync::Arc;

/// One run of `steps` calls, with the limits given.
async fn agree(limits: PlaceLimits, seed: u64, steps: usize) {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&dir.path().join("rules.db"), 1)
        .await
        .unwrap();
    let member = joined(&store, "rules").await;
    let owner = fx::user("rules");
    store.insert_user(&owner).await.unwrap();
    let space = fx::space("rules", &owner);
    store.insert_space(&space).await.unwrap();
    let wanted = store.declare_place(space.id, 0, 0).await.unwrap();

    let places = Places::default();
    for _ in 0..wanted {
        places.raise(space.id);
    }
    let node = places.node(Arc::new(|| 0));
    let version = VersionId::new();

    let mut state = seed;
    let mut next = move |bound: u64| {
        // SplitMix64.
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        (z ^ (z >> 31)) % bound
    };
    for step in 0..steps {
        let call = next(10);
        let what = format!("step {step}, call {call}, limits {limits:?}");
        match call {
            0..=5 => {
                let reason = [
                    ClaimReason::Demand,
                    ClaimReason::Demand,
                    ClaimReason::Minimum,
                    ClaimReason::Candidate,
                ][usize::try_from(next(4)).unwrap()];
                let asked = store
                    .claim_place(&PlaceClaim {
                        short_for_ms: 0,
                        node: member.id.clone(),
                        space: space.id,
                        version,
                        wanted,
                        limits,
                        reason,
                        user: None,
                    })
                    .await
                    .unwrap();
                let answered = node
                    .claim(space.id, version, wanted, limits, reason, None)
                    .await
                    .unwrap();
                assert_eq!(answered, asked, "{what}: claim for {reason:?}");
            }
            6..=7 => {
                let asked = store
                    .shrink_place(&member.id, space.id, version, wanted, limits.min, None)
                    .await
                    .unwrap();
                let answered = node
                    .shrink(space.id, version, wanted, limits.min, None)
                    .await
                    .unwrap();
                assert_eq!(answered, asked, "{what}: scaling down");
            }
            _ => {
                store
                    .release_place(&member.id, space.id, version, wanted, None)
                    .await
                    .unwrap();
                node.give_back(space.id, version, wanted, None)
                    .await
                    .unwrap();
            }
        }
        let held: u32 = store
            .entries_of(space.id)
            .await
            .unwrap()
            .iter()
            .map(|entry| entry.count)
            .sum();
        assert_eq!(places.all(space.id), held, "{what}: the places held");
    }
}

#[tokio::test]
async fn the_in_memory_places_decide_as_the_store_does() {
    for (max, min) in [(3, 0), (3, 2), (1, 1), (4, 4)] {
        for seed in 1..=3 {
            agree(
                PlaceLimits {
                    max,
                    min,
                    one: false,
                },
                seed,
                300,
            )
            .await;
        }
    }
}
