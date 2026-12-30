//! The `Placement` of the Hub over the store (stage 5, piece 5.2c1): what
//! its calls do on PostgreSQL for the member this process is, and that a
//! Hub on SQLite has none.
//!
//! Needs a server: `OPENSEAT_TEST_POSTGRES` names its file, as for
//! `e2e_postgres.rs`. Without one the test writes one line and passes.

use openseat_hub::placement::{HadPlaces, StorePlacement, placement_for};
use openseat_store::conformance as fx;
use openseat_store::conformance::members::joined;
use openseat_store::model::NodeId;
use openseat_store::postgres::PgStore;
use openseat_store::repo::{PlacementRepo, SpaceRepo, UserRepo};
use openseat_store::testing_postgres as pg;
use openseat_store::{DatabaseKind, HubStore};
use openseat_types::id::VersionId;
use openseat_types::ports::{ClaimReason, Claimed, PlaceLimits, Placement, RunningPlaces};
use std::sync::Arc;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_hub_s_placement_asks_the_store_for_its_member_s_places() {
    let Some(server) = pg::server_or_skip("the_hub_s_placement_asks_the_store") else {
        return;
    };
    let db = server.fresh().await;
    let base = PgStore::open(&db.settings(), 0).await.unwrap();
    let member = joined(&base, "placement-port").await;
    let owner = fx::user("placement-port");
    base.insert_user(&owner).await.unwrap();
    let space = fx::space("placement-port", &owner);
    base.insert_space(&space).await.unwrap();
    let wanted = base.declare_place(space.id, 0, 0).await.unwrap();

    let id = member.id.clone();
    let port = StorePlacement::new(
        HubStore::Postgres(base.as_member(&member.id)),
        Arc::new(move || id.clone()),
    );
    let (version, limits) = (
        VersionId::new(),
        PlaceLimits {
            max: 2,
            min: 0,
            one: false,
        },
    );
    let ask = |reason| port.claim(space.id, version, wanted, limits, reason, None);
    assert_eq!(ask(ClaimReason::Demand).await.unwrap(), Claimed::Yes);
    assert_eq!(ask(ClaimReason::Demand).await.unwrap(), Claimed::Yes);
    assert_eq!(ask(ClaimReason::Demand).await.unwrap(), Claimed::Full);
    assert_eq!(
        port.claim(
            space.id,
            version,
            wanted + 1,
            limits,
            ClaimReason::Demand,
            None
        )
        .await
        .unwrap(),
        Claimed::Stale { wanted }
    );
    let entries = base.entries_of(space.id).await.unwrap();
    assert_eq!((entries.len(), entries[0].count), (1, 2));

    // Scaling down: one place goes back, and the node keeps one it is
    // asked to keep for the minimum of one.
    assert!(
        port.shrink(space.id, version, wanted, 1, None)
            .await
            .unwrap()
    );
    assert!(
        !port
            .shrink(space.id, version, wanted, 1, None)
            .await
            .unwrap()
    );
    // The comparison lowers an entry above what runs, and answers what
    // runs above its entry.
    let running = [RunningPlaces {
        space: space.id,
        version,
        wanted,
        user: None,
        count: 3,
        unplaced: 0,
    }];
    let dropped = port
        .compare(&running, &openseat_types::ports::Unseen::default())
        .await
        .unwrap();
    assert_eq!(dropped.len(), 1);
    assert_eq!(dropped[0].lacking, 2);
    port.give_back(space.id, version, wanted, None)
        .await
        .unwrap();
    assert!(base.entries_of(space.id).await.unwrap().is_empty());

    // The port writes as the member of its handle: a node that is not
    // that member is refused by the store.
    let other = NodeId("not-the-member".to_owned());
    let strange = StorePlacement::new(
        HubStore::Postgres(base.as_member(&member.id)),
        Arc::new(move || other.clone()),
    );
    assert!(
        strange
            .claim(space.id, version, wanted, limits, ClaimReason::Demand, None)
            .await
            .is_err()
    );
}

/// [C75, G-6] What tells an ordinary restart from a start after the spaces
/// were freed: a successor has the places and the held space of the member
/// before it; one whose earlier member had none (a start that failed after
/// it joined, say) has none either, and so has another member's id.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_successor_had_the_places_of_the_member_before_it_and_no_others() {
    use openseat_store::conformance::members::{new_member, rule};
    use openseat_store::model::{JoinRule, Joined};
    use openseat_store::repo::MemberRepo;
    let Some(server) = pg::server_or_skip("a_successor_had_the_places") else {
        return;
    };
    for claims in [true, false] {
        let db = server.fresh().await;
        let base = PgStore::open(&db.settings(), 0).await.unwrap();
        let earlier = joined(&base, "had-places").await;
        let owner = fx::user("had-places");
        base.insert_user(&owner).await.unwrap();
        let space = fx::space("had-places", &owner);
        base.insert_space(&space).await.unwrap();
        let wanted = base.declare_place(space.id, 0, 0).await.unwrap();
        if claims {
            let id = earlier.id.clone();
            let port = StorePlacement::new(
                HubStore::Postgres(base.as_member(&earlier.id)),
                Arc::new(move || id.clone()),
            );
            let limits = PlaceLimits {
                max: 1,
                min: 0,
                one: true,
            };
            let claimed = port
                .claim(
                    space.id,
                    VersionId::new(),
                    wanted,
                    limits,
                    ClaimReason::Demand,
                    None,
                )
                .await;
            assert_eq!(claimed.unwrap(), Claimed::Yes);
        }
        let succeeding = JoinRule {
            succeeds: Some(earlier.id.clone()),
            ..rule()
        };
        let next = new_member("had-places");
        let Joined::Member(next) = base.join_member(&next, &succeeding).await.unwrap() else {
            panic!("the successor joins");
        };
        let store = HubStore::Postgres(base.as_member(&next.id));
        let had = HadPlaces::read(&store, next.id.clone()).await.unwrap();
        assert_eq!(had.had(&next.id, space.id), claims);
        assert!(!had.had(&earlier.id, space.id));
    }
}

/// A Hub that is alone on SQLite sets no placement: its dispatcher decides
/// alone.
#[tokio::test]
async fn a_hub_on_sqlite_has_no_placement() {
    let dir = tempfile::tempdir().unwrap();
    let store = pg::store_at(&dir.path().join("hub.db"), 0).await;
    let none = placement_for(
        DatabaseKind::Sqlite,
        store,
        Arc::new(|| NodeId("a".to_owned())),
    );
    assert!(none.is_none());
}

/// DL-4: the Hub claims no place for a space whose owner it cannot read,
/// though the store would give one, and it claims one for a galaxy's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_place_is_claimed_for_a_space_of_an_unknown_owner() {
    use openseat_store::testing_galaxies as newer;
    use openseat_types::error::ErrorCode;
    use openseat_types::id::GalaxyId;
    let Some(server) = pg::server_or_skip("no_place_is_claimed_for_a_space_of_an_unknown_owner")
    else {
        return;
    };
    let db = server.fresh().await;
    let base = PgStore::open(&db.settings(), 0).await.unwrap();
    let member = joined(&base, "placement-galaxy").await;
    let owner = fx::user("placement-galaxy");
    base.insert_user(&owner).await.unwrap();
    let store = HubStore::Postgres(base.clone());
    let (galaxys, unknown) = (fx::space("ingest", &owner), fx::space("board", &owner));
    let mut numbers = Vec::new();
    for space in [&galaxys, &unknown] {
        base.insert_space(space).await.unwrap();
        numbers.push(base.declare_place(space.id, 0, 0).await.unwrap());
    }
    let analytics = GalaxyId::new();
    newer::add_newer_schema(&store).await.unwrap();
    newer::insert_galaxy(&store, analytics, "analytics")
        .await
        .unwrap();
    newer::give_to_galaxy(&store, galaxys.id, analytics)
        .await
        .unwrap();
    newer::write_owners(&store, unknown.id, None, None)
        .await
        .unwrap();

    let id = member.id.clone();
    let port = StorePlacement::new(
        HubStore::Postgres(base.as_member(&member.id)),
        Arc::new(move || id.clone()),
    );
    let limits = PlaceLimits {
        max: 2,
        min: 0,
        one: false,
    };
    for (space, wanted) in [&galaxys, &unknown].into_iter().zip(numbers) {
        for reason in [ClaimReason::Demand, ClaimReason::Candidate] {
            let claimed = port
                .claim(space.id, VersionId::new(), wanted, limits, reason, None)
                .await;
            if space.id == galaxys.id {
                assert_eq!(claimed.unwrap(), Claimed::Yes);
                continue;
            }
            let refused = claimed.unwrap_err();
            assert_eq!(refused.code, ErrorCode::NodeSpaceElsewhere, "{refused:?}");
        }
        let places = base.entries_of(space.id).await.unwrap();
        assert_eq!(places.is_empty(), space.id == unknown.id, "{places:?}");
    }
}
