//! The members of a cluster on Postgres (stage 5, piece 5.2a1): the
//! fence of a handle "as" a member, the hold and its heartbeat, the
//! leases of members, the succession, and a command's take of the `hub`
//! lease among members. Races are shown with the store's hooks and with
//! what the server says of its locks, not with sleeps.

use super::{Case, NOW, StoreError, a_write, case, random_hex, timing, written};
use openseat_store::conformance::members::{joined, new_member, rule};
use openseat_store::conformance::{self as fx, runs};
use openseat_store::model::{
    Beaten, EndedWhy, JoinRefused, JoinRule, Joined, LeaseHeld, Leased, Member, MemberActivated,
    MemberState, NodeId, SpaceKind,
};
use openseat_store::postgres::{
    LOCK_PLACEMENT, MEMBER_CHECK, MEMBER_GATE_SHARED, MembersRule, NAMED_LEASE_CHECK, PgStore,
    Point,
};
use openseat_store::repo::{DeploymentRepo, LeaseRepo, MemberRepo, RunRepo, SpaceRepo, UserRepo};
use openseat_types::api::runs::RunState;
use sqlx::postgres::PgConnection;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// The server's time, in ms.
async fn server_now(admin: &mut PgConnection) -> i64 {
    sqlx::query_scalar("SELECT (extract(epoch FROM clock_timestamp()) * 1000)::bigint")
        .fetch_one(&mut *admin)
        .await
        .unwrap()
}

async fn held(store: &PgStore, name: &str, node: &NodeId) -> LeaseHeld {
    match store
        .hold_lease(name, node, Duration::from_secs(600))
        .await
        .unwrap()
    {
        Leased::Held(held) => held,
        other => panic!("the lease `{name}` was not given: {other:?}"),
    }
}

async fn stored(store: &PgStore, id: &NodeId) -> Member {
    store.member(id).await.unwrap().expect("the member's row")
}

async fn beat_of(store: &PgStore, id: &NodeId) -> Option<i64> {
    store
        .members()
        .await
        .unwrap()
        .into_iter()
        .find(|(member, _)| member.id == *id)
        .and_then(|(_, beat)| beat.map(|beat| beat.beat_at))
}

/// Holds a new member named `name` on `store`.
async fn hold(store: &PgStore, name: &str) -> (Member, openseat_store::postgres::PgMemberHold) {
    store
        .hold_member(&new_member(name), &rule())
        .await
        .unwrap()
        .unwrap_or_else(|why| panic!("the join of `{name}` was refused: {why:?}"))
}

/// A write through `store`, owned: for a task.
async fn write(store: PgStore, name: String) -> Result<(), StoreError> {
    a_write(&store, &name).await
}

fn unavailable<T: std::fmt::Debug>(answer: Result<T, StoreError>) -> String {
    match answer {
        Err(StoreError::Unavailable(why)) => why,
        other => panic!("expected Unavailable, got {other:?}"),
    }
}

/// Waits, for up to 60 s, until `sessions` sessions of the case's role
/// wait for a lock: the server says so.
async fn until_waiting_for_a_lock(admin: &mut PgConnection, case: &Case, sessions: i64) {
    for _ in 0..3000 {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity
             WHERE usename = $1 AND wait_event_type = 'Lock'",
        )
        .bind(&case.role)
        .fetch_one(&mut *admin)
        .await
        .unwrap();
        if waiting >= sessions {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{sessions} sessions did not come to wait for a lock");
}

/// Lets the server's clock go on by at least a millisecond.
async fn a_moment() {
    tokio::time::sleep(Duration::from_millis(5)).await;
}

/// What the store sent for the method of [`a_write`] since the recording
/// began.
fn sent(store: &PgStore) -> Vec<String> {
    store
        .recorded()
        .into_iter()
        .filter(|s| s.method == "acquire_lease")
        .map(|s| s.sql)
        .collect()
}

// ---------------------------------------------------------------------
// The kinds table.

/// Calls the member's write method `method` once, on rows it makes
/// first. False for a method that is not one of them.
pub async fn call(store: &PgStore, method: &str) -> bool {
    const METHODS: [&str; 11] = [
        "join_member",
        "activate_member",
        "witness_member",
        "beat",
        "drain_member",
        "declare_gone",
        "clean_member",
        "leave_member",
        "delete_ended_members",
        "hold_lease",
        "drop_lease",
    ];
    if !METHODS.contains(&method) {
        return false;
    }
    store.record(false);
    let janitor = joined(store, &format!("j{}", &random_hex()[..12])).await;
    let lease = held(store, &format!("janitor-{}", random_hex()), &janitor.id).await;
    let member = joined(store, &format!("m{}", &random_hex()[..12])).await;
    store.record(true);
    match method {
        "join_member" => {
            let new = new_member(&format!("n{}", &random_hex()[..12]));
            assert!(matches!(
                store.join_member(&new, &rule()).await.unwrap(),
                Joined::Member(_)
            ));
        }
        "activate_member" => drop(store.activate_member(&member.id).await.unwrap()),
        "witness_member" => drop(store.witness_member(&member.id, &janitor.id).await.unwrap()),
        "beat" => drop(store.beat(&member.id, None).await.unwrap()),
        "drain_member" => drop(store.drain_member(&member.id, None).await.unwrap()),
        "declare_gone" => drop(store.declare_gone(&member.id, 0, &lease).await.unwrap()),
        "clean_member" => drop(store.clean_member(&member.id, &lease).await.unwrap()),
        "leave_member" => assert!(store.leave_member(&member.id, false).await.unwrap()),
        "delete_ended_members" => drop(store.delete_ended_members(0, &lease).await.unwrap()),
        "hold_lease" => drop(
            store
                .hold_lease(&random_hex(), &member.id, Duration::from_secs(60))
                .await
                .unwrap(),
        ),
        "drop_lease" => store.drop_lease(&lease).await.unwrap(),
        _ => unreachable!(),
    }
    true
}

/// C99: a transaction that has both takes the space's own guard before
/// the placement row's, which is inserted if absent and then locked.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_space_s_guard_comes_before_the_placement_row_s() {
    let Some(case) = case().await else { return };
    let store = case.open().await;
    let owner = fx::user("ada");
    store.insert_user(&owner).await.unwrap();
    let space = fx::space("placed", &owner);
    store.insert_space(&space).await.unwrap();
    let id = space.id.to_string();
    for _ in 0..2 {
        store.record(true);
        store
            .guard_space_then_placement_for_tests(&id)
            .await
            .unwrap();
        store.record(false);
        let sent: Vec<String> = store.recorded().into_iter().map(|s| s.sql).collect();
        assert_eq!(sent.len(), 5, "{sent:?}");
        assert_eq!(sent[0], "BEGIN");
        assert!(
            sent[1].contains("FROM spaces") && sent[1].contains("FOR NO KEY UPDATE"),
            "{sent:?}"
        );
        assert!(
            sent[2].starts_with("INSERT INTO space_placement"),
            "{sent:?}"
        );
        assert_eq!(sent[3], LOCK_PLACEMENT);
        assert_eq!(sent[4], "COMMIT");
    }
    let mut admin = case.admin().await;
    let rows: Vec<(String, i64, i64, i64, Option<String>)> =
        sqlx::query_as("SELECT space_id, revision, wanted, minimum, holder FROM space_placement")
            .fetch_all(&mut admin)
            .await
            .unwrap();
    assert_eq!(rows, vec![(id, 1, 0, 0, None)]);
}

// ---------------------------------------------------------------------
// The member's rows.

/// On Postgres a joined member has a beat row with the server's time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_joined_member_has_a_beat_with_the_server_s_time() {
    let Some(case) = case().await else { return };
    let store = case.open().await;
    let mut admin = case.admin().await;
    let before = server_now(&mut admin).await;
    let member = joined(&store, "alpha").await;
    let after = server_now(&mut admin).await;
    assert!((before..=after).contains(&member.created_at));
    let beat = beat_of(&store, &member.id).await.expect("a beat row");
    assert!((before..=after).contains(&beat));
    let now = store.database_now().await.unwrap();
    assert!(now >= after && now <= server_now(&mut admin).await);
}

// ---------------------------------------------------------------------
// The fence of a handle "as" a member (C81, C96).

/// A member that was declared gone commits nothing afterwards: a
/// transaction that had read its row before the declaration ends first,
/// and the declaration waits for it; every transaction begun after is
/// refused and writes no row.
async fn a_member_declared_gone_commits_nothing(through_a_hold: bool) {
    let Some(case) = case().await else { return };
    let store = case
        .open_patient_as("a7000000000000000000000000000001")
        .await;
    let other = case
        .open_patient_as("b7000000000000000000000000000002")
        .await;
    let mut admin = case.admin().await;
    let janitor = joined(&other, "janitor").await;
    let lease = held(&other, "janitor", &janitor.id).await;
    let (member, hold_kept, handle) = if through_a_hold {
        let (member, hold) = hold(&store, "alpha").await;
        let handle = hold.store();
        (member, Some(hold), handle)
    } else {
        let member = joined(&store, "alpha").await;
        let handle = store.as_member(&member.id);
        (member, None, handle)
    };
    a_write(&handle, "before").await.unwrap();
    assert_eq!(written(&mut admin, "before").await, 1);
    let beat_at = beat_of(&other, &member.id).await.unwrap();

    // A transaction of the member has read its row.
    let mut pause = store.pause("acquire_lease", Point::AfterMemberCheck);
    let writing = tokio::spawn(write(handle.clone(), "held".to_owned()));
    tokio::time::timeout(Duration::from_secs(30), pause.reached())
        .await
        .expect("the transaction read the member's row");
    let declaring = {
        let (other, id, lease) = (other.clone(), member.id.clone(), lease.clone());
        tokio::spawn(async move { other.declare_gone(&id, beat_at, &lease).await })
    };
    // The declaration waits for the member's lock.
    until_waiting_for_a_lock(&mut admin, &case, 1).await;
    assert!(!declaring.is_finished());
    assert_eq!(stored(&other, &member.id).await.state, MemberState::Joining);
    pause.release();
    writing.await.unwrap().unwrap();
    assert!(declaring.await.unwrap().unwrap());
    assert_eq!(written(&mut admin, "held").await, 1);
    let gone = stored(&other, &member.id).await;
    assert_eq!(gone.state, MemberState::Gone);
    assert_eq!(gone.ended_why, Some(EndedWhy::Silent));
    assert_eq!(gone.last_beat_at, Some(beat_at));

    // The first transaction begun after: the server's check refuses it.
    store.record(true);
    unavailable(a_write(&handle, "after").await);
    let first = sent(&store);
    assert_eq!(
        first.first().map(String::as_str),
        Some("BEGIN"),
        "{first:?}"
    );
    assert!(first.iter().any(|sql| sql == MEMBER_GATE_SHARED));
    assert!(first.iter().any(|sql| sql == MEMBER_CHECK), "{first:?}");
    assert!(!first.iter().any(|sql| sql == "COMMIT"), "{first:?}");
    assert_eq!(first.last().map(String::as_str), Some("ROLLBACK"));
    // Every later one is refused before anything is sent: ended is for
    // ever.
    for n in 0..3 {
        unavailable(a_write(&handle, &format!("later-{n}")).await);
        unavailable(a_write(&handle.clone(), "after").await);
    }
    assert_eq!(sent(&store), Vec::<String>::new());
    store.record(false);
    let rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM leases WHERE name = 'after' OR name LIKE 'later-%'",
    )
    .fetch_one(&mut admin)
    .await
    .unwrap();
    assert_eq!(rows, 0);
    // A new handle for the ended member is refused by the server too.
    unavailable(a_write(&other.as_member(&member.id), "after").await);
    assert_eq!(written(&mut admin, "after").await, 0);
    if let Some(hold) = hold_kept {
        assert_eq!(hold.beat(None).await.unwrap(), Beaten::Gone);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_declared_gone_commits_nothing_through_its_hold() {
    a_member_declared_gone_commits_nothing(true).await;
}

/// Through a handle from `as_member`, which has no local check: the
/// server's check alone decides.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_declared_gone_commits_nothing_by_the_server_s_check_alone() {
    a_member_declared_gone_commits_nothing(false).await;
}

/// A handle is for one member for ever: with two handles of one store,
/// for a member that is then ended and for a new member of the same
/// name, a write through the first commits nothing and a write through
/// the second commits, in either order, round after round.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_handle_is_for_one_member_for_ever() {
    let Some(case) = case().await else { return };
    let store = case.open().await;
    let mut admin = case.admin().await;
    let stale = JoinRule {
        node_timeout: Duration::ZERO,
        ..rule()
    };
    let mut earlier = joined(&store, "node").await;
    let mut first = store.as_member(&earlier.id);
    for round in 0..300 {
        // A write through the first handle, beside the member's end.
        let racing = tokio::spawn(write(first.clone(), format!("race-{round}")));
        let new = new_member("node");
        if round % 2 == 0 {
            assert!(store.leave_member(&earlier.id, false).await.unwrap());
            assert!(matches!(
                store.join_member(&new, &rule()).await.unwrap(),
                Joined::Member(_)
            ));
        } else {
            // Ended by the join of the same name, as stale.
            a_moment().await;
            assert!(
                matches!(
                    store.join_member(&new, &stale).await.unwrap(),
                    Joined::Member(_)
                ),
                "round {round}"
            );
        }
        // It committed, or it committed nothing: never an answer that
        // the rows do not bear out.
        let raced = racing.await.unwrap();
        assert_eq!(
            written(&mut admin, &format!("race-{round}")).await,
            i64::from(raced.is_ok()),
            "round {round}: {raced:?}"
        );
        assert!(stored(&store, &earlier.id).await.state.is_ended());
        let second = store.as_member(&new.id);
        let old = write(first.clone(), format!("old-{round}"));
        let young = write(second.clone(), format!("new-{round}"));
        let (old, young) = if round % 4 < 2 {
            let old = tokio::spawn(old);
            let young = tokio::spawn(young);
            (old.await.unwrap(), young.await.unwrap())
        } else {
            let young = tokio::spawn(young);
            let old = tokio::spawn(old);
            (old.await.unwrap(), young.await.unwrap())
        };
        unavailable(old);
        young.unwrap_or_else(|e| panic!("round {round}: {e:?}"));
        assert_eq!(written(&mut admin, &format!("old-{round}")).await, 0);
        assert_eq!(written(&mut admin, &format!("new-{round}")).await, 1);
        earlier = stored(&store, &new.id).await;
        first = second;
    }
}

/// A declaration is not held up by writers, and meets no deadlock: with
/// 16 tasks of the member writing without pause, among them writers of
/// the rows that `clean_member` changes, `declare_gone` returns within
/// 5 s and `clean_member` within 5 s more, round after round.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_declaration_is_not_held_up_by_writers_and_meets_no_deadlock() {
    let Some(case) = case().await else { return };
    let store = case.open_as("a8000000000000000000000000000001").await;
    let other = case.open_as("b8000000000000000000000000000002").await;
    let janitor = joined(&other, "janitor").await;
    let lease = held(&other, "janitor", &janitor.id).await;
    let owner = fx::user("ada");
    other.insert_user(&owner).await.unwrap();
    let mut space = fx::space("report", &owner);
    space.kind = SpaceKind::Job;
    other.insert_space(&space).await.unwrap();
    let files = fx::bundle(&space, "sha256:aaaa");
    other.insert_bundle(&files).await.unwrap();

    for round in 0..300 {
        let member = joined(&store, &format!("node-{round}")).await;
        let mut deployment = fx::deployment(&files, &owner);
        deployment.node_id = member.id.as_str().to_owned();
        other.lock_space(&deployment).await.unwrap();
        let handle = store.as_member(&member.id);
        let stop = Arc::new(AtomicBool::new(false));
        let wrote = Arc::new(AtomicU64::new(0));
        let mut writers = Vec::new();
        for task in 0..16 {
            let (handle, stop, wrote) = (handle.clone(), Arc::clone(&stop), Arc::clone(&wrote));
            let deployment = deployment.clone();
            writers.push(tokio::spawn(async move {
                while !stop.load(Ordering::SeqCst) {
                    let answer = if task % 4 == 0 {
                        // The row that the cleaning changes.
                        match handle.deployment(deployment.id).await {
                            Ok(Some(mut row)) => {
                                row.updated_at += 1;
                                let state = row.state;
                                handle.update_deployment(&row, state).await.map(|_| ())
                            }
                            Ok(None) => Ok(()),
                            Err(e) => Err(e),
                        }
                    } else {
                        a_write(&handle, &format!("w-{task}")).await
                    };
                    match answer {
                        Ok(()) => {
                            wrote.fetch_add(1, Ordering::SeqCst);
                        }
                        // Two writers of one row: one of them is late.
                        Err(StoreError::Conflict) => {}
                        // The member is ended: this writer is done.
                        Err(_) => break,
                    }
                }
            }));
        }
        // The writers are under way.
        let started = Instant::now();
        while wrote.load(Ordering::SeqCst) < 16 {
            assert!(
                started.elapsed() < Duration::from_secs(60),
                "round {round}: the writers did not write"
            );
            tokio::task::yield_now().await;
        }
        let beat_at = beat_of(&other, &member.id).await.unwrap();
        let declared = tokio::time::timeout(
            Duration::from_secs(5),
            other.declare_gone(&member.id, beat_at, &lease),
        )
        .await
        .unwrap_or_else(|_| panic!("round {round}: the declaration took more than 5 s"));
        assert!(declared.unwrap(), "round {round}");
        let cleaned = tokio::time::timeout(
            Duration::from_secs(5),
            other.clean_member(&member.id, &lease),
        )
        .await
        .unwrap_or_else(|_| panic!("round {round}: the cleaning took more than 5 s"));
        let report = cleaned.unwrap().expect("the member is cleaned");
        assert_eq!(report.deployments_failed, 1, "round {round}");
        stop.store(true, Ordering::SeqCst);
        for writer in writers {
            writer.await.unwrap();
        }
        unavailable(a_write(&handle, "after").await);
    }
    for (who, store) in [("the member's store", &store), ("the janitor's", &other)] {
        let retried = store.retried();
        assert!(
            !retried.contains(&"40P01"),
            "{who} met a deadlock: {retried:?}"
        );
    }

    // A writer stalled after its check is ended by the server after 2 s:
    // the declaration does not wait for it longer.
    let mut admin = case.admin().await;
    let member = joined(&store, "stalled").await;
    let handle = store.as_member(&member.id);
    let beat_at = beat_of(&other, &member.id).await.unwrap();
    let mut stall = store.stall("acquire_lease", Point::AfterMemberCheck);
    let writing = tokio::spawn(write(handle.clone(), "stalled".to_owned()));
    tokio::time::timeout(Duration::from_secs(30), stall.reached())
        .await
        .expect("the write read the member's row");
    let started = Instant::now();
    assert!(
        other
            .declare_gone(&member.id, beat_at, &lease)
            .await
            .unwrap()
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the declaration waited {:?} for a stalled writer",
        started.elapsed()
    );
    stall.release();
    assert!(writing.await.unwrap().is_err(), "the stalled write ended");
    assert_eq!(written(&mut admin, "stalled").await, 0);
}

/// Two janitors at once declare once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_declarations_at_once_declare_once() {
    let Some(case) = case().await else { return };
    let one = case.open().await;
    let two = case.open().await;
    let janitor = joined(&one, "janitor").await;
    let lease = held(&one, "janitor", &janitor.id).await;
    for round in 0..100 {
        let member = joined(&one, &format!("node-{round}")).await;
        let beat_at = beat_of(&one, &member.id).await.unwrap();
        let (a, b) = tokio::join!(
            one.declare_gone(&member.id, beat_at, &lease),
            two.declare_gone(&member.id, beat_at, &lease),
        );
        let (a, b) = (a.unwrap(), b.unwrap());
        assert!(a ^ b, "round {round}: {a} and {b}");
        let gone = stored(&one, &member.id).await;
        assert_eq!(gone.last_beat_at, Some(beat_at));
        assert_eq!(gone.cleaned_at, None);
    }
}

/// Two first members that activate at once: one `Yes`, one `NotSeen`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn of_two_first_members_that_activate_at_once_one_is_not_seen() {
    let Some(case) = case().await else { return };
    let one = case.open().await;
    let two = case.open().await;
    for round in 0..300 {
        let a = joined(&one, &format!("a-{round}")).await;
        let b = joined(&two, &format!("b-{round}")).await;
        let (x, y) = if round % 2 == 0 {
            tokio::join!(one.activate_member(&a.id), two.activate_member(&b.id))
        } else {
            let (y, x) = tokio::join!(two.activate_member(&b.id), one.activate_member(&a.id));
            (x, y)
        };
        let mut answers = [x.unwrap(), y.unwrap()];
        answers.sort_by_key(|answer| *answer == MemberActivated::NotSeen);
        assert_eq!(
            answers,
            [MemberActivated::Yes, MemberActivated::NotSeen],
            "round {round}"
        );
        // No member is left active for the next round.
        assert!(one.leave_member(&a.id, false).await.unwrap());
        assert!(one.leave_member(&b.id, false).await.unwrap());
    }
}

// ---------------------------------------------------------------------
// The hold (C96, C108).

/// After `hold_member` answered `Held`, a write through the store's base
/// handle, and through a clone of it made before, commits nothing;
/// `join_member` through it still works; the hold's handle writes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn once_a_member_is_held_the_store_s_own_handle_writes_nothing_but_a_join() {
    let Some(case) = case().await else { return };
    let store = case.open().await;
    let mut admin = case.admin().await;
    let before = store.clone();
    let background = store.background();
    a_write(&store, "at first").await.unwrap();
    let (member, hold) = hold(&store, "alpha").await;
    assert_eq!(hold.id(), &member.id);
    assert_eq!(member.state, MemberState::Joining);
    store.record(true);
    for (what, handle) in [
        ("the store's own handle", &store),
        ("a clone made before", &before),
        ("its background lane", &background),
        ("a clone made after", &store.clone()),
    ] {
        let why = unavailable(a_write(handle, "through the base").await);
        assert!(why.contains("holds a member"), "{what}: {why}");
    }
    assert_eq!(sent(&store), Vec::<String>::new(), "nothing was sent");
    store.record(false);
    assert_eq!(written(&mut admin, "through the base").await, 0);
    // Reads go on, and a join.
    assert_eq!(stored(&store, &member.id).await.id, member.id);
    let second = new_member("beta");
    assert!(matches!(
        before.join_member(&second, &rule()).await.unwrap(),
        Joined::Member(_)
    ));
    // The hold's handle writes, as the member.
    let handle = hold.store();
    store.record(true);
    a_write(&handle, "through the hold").await.unwrap();
    let through = sent(&store);
    store.record(false);
    let check = through.iter().position(|sql| sql == MEMBER_CHECK);
    assert_eq!(
        check.map(|at| through[at + 1].as_str()),
        Some("COMMIT"),
        "{through:?}"
    );
    assert_eq!(
        check.map(|at| through[at - 1].as_str()),
        Some(MEMBER_GATE_SHARED)
    );
    assert_eq!(written(&mut admin, "through the hold").await, 1);
    assert_eq!(hold.activate().await.unwrap(), MemberActivated::Yes);
    assert_eq!(stored(&store, &member.id).await.state, MemberState::Active);
    // The orderly stop through the hold.
    assert!(hold.leave(false).await.unwrap());
    let left = stored(&store, &member.id).await;
    assert_eq!(left.state, MemberState::Left);
    assert_eq!(left.ended_why, Some(EndedWhy::Stopped));
    unavailable(a_write(&handle, "after the stop").await);
    // The store's own handle stays shut for the life of the process.
    unavailable(a_write(&store, "after the stop").await);
    assert_eq!(written(&mut admin, "after the stop").await, 0);
}

/// A hold whose `beat` answered `Gone`, and a hold that was dropped: a
/// write through its handle is refused before any statement is sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hold_that_is_gone_or_dropped_shuts_its_handles() {
    let Some(case) = case().await else { return };
    let store = case.open_as("a9000000000000000000000000000001").await;
    let other = case.open_as("b9000000000000000000000000000002").await;
    let mut admin = case.admin().await;
    // Gone: ended by another, learnt by the heartbeat.
    let (member, hold_one) = hold(&store, "alpha").await;
    let handle = hold_one.store();
    let clone = handle.clone();
    a_write(&handle, "alive").await.unwrap();
    assert!(matches!(
        hold_one.beat(Some("published")).await.unwrap(),
        Beaten::Is(MemberState::Joining, _)
    ));
    assert!(other.leave_member(&member.id, true).await.unwrap());
    assert_eq!(hold_one.beat(None).await.unwrap(), Beaten::Gone);
    store.record(true);
    for handle in [&handle, &clone, &hold_one.store()] {
        let why = unavailable(a_write(handle, "gone").await);
        assert!(why.contains("ended"), "{why}");
    }
    assert_eq!(sent(&store), Vec::<String>::new());
    store.record(false);
    assert_eq!(written(&mut admin, "gone").await, 0);

    // Dropped: the handles are shut, and the row is as it was.
    let (member, hold_two) = hold(&other, "beta").await;
    let handle = hold_two.store();
    a_write(&handle, "alive too").await.unwrap();
    drop(hold_two);
    other.record(true);
    unavailable(a_write(&handle, "dropped").await);
    assert_eq!(sent(&other), Vec::<String>::new());
    other.record(false);
    assert_eq!(written(&mut admin, "dropped").await, 0);
    let row = stored(&other, &member.id).await;
    assert_eq!(row.state, MemberState::Joining);
    assert_eq!(row.ended_at, None);
    assert!(beat_of(&other, &member.id).await.is_some());
}

/// The local check is moved by a heartbeat that succeeded and by nothing
/// else: after a `beat` that fails, a write through the hold's handle is
/// refused 20 s after the last one that succeeded, on the test's clock.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_local_check_moves_only_with_a_heartbeat_that_succeeded() {
    let Some(case) = case().await else { return };
    let store = case.open().await;
    let mut admin = case.admin().await;
    let (member, hold) = hold(&store, "alpha").await;
    let handle = hold.store();
    a_write(&handle, "at once").await.unwrap();
    // 18 s after the join was sent the handle writes; past 20 s it does
    // not, and sends nothing.
    store.move_clock_ahead(Duration::from_secs(18));
    a_write(&handle, "at 18 s").await.unwrap();
    store.move_clock_ahead(Duration::from_secs(3));
    store.record(true);
    let why = unavailable(a_write(&handle, "at 21 s").await);
    assert!(why.contains("heartbeat"), "{why}");
    assert_eq!(sent(&store), Vec::<String>::new());
    store.record(false);
    assert_eq!(written(&mut admin, "at 21 s").await, 0);
    // Reading and joining through other handles moves nothing.
    assert!(store.member(&member.id).await.unwrap().is_some());
    unavailable(a_write(&handle, "at 21 s").await);
    // A heartbeat that succeeds opens it again, for 20 s from when it
    // was sent.
    assert!(matches!(
        hold.beat(None).await.unwrap(),
        Beaten::Is(MemberState::Joining, _)
    ));
    let succeeded = hold.beat_sent_at();
    a_write(&handle, "after a beat").await.unwrap();

    // A heartbeat that fails: its row is locked by another session, and
    // the statement runs into its 5 s.
    sqlx::query("BEGIN").execute(&mut admin).await.unwrap();
    sqlx::query("SELECT 1 FROM node_beats WHERE node_id = $1 FOR UPDATE")
        .bind(member.id.as_str())
        .execute(&mut admin)
        .await
        .unwrap();
    let failed = hold.beat(None).await;
    assert!(failed.is_err(), "{failed:?}");
    assert_eq!(
        hold.beat_sent_at(),
        succeeded,
        "a failed beat moves nothing"
    );
    // 20 s after the last heartbeat that succeeded, less a margin for a
    // slow machine, the handle still writes; past them it does not.
    let since = openseat_store::lease_clock().saturating_sub(succeeded);
    let margin = Duration::from_secs(3);
    let left = Duration::from_secs(20).saturating_sub(since);
    assert!(left > margin, "the failed beat took {since:?}");
    store.move_clock_ahead(left - margin);
    a_write(&handle, "before the 20 s").await.unwrap();
    store.move_clock_ahead(margin);
    store.record(true);
    unavailable(a_write(&handle, "past the 20 s").await);
    assert_eq!(sent(&store), Vec::<String>::new());
    store.record(false);
    assert_eq!(written(&mut admin, "past the 20 s").await, 0);
    sqlx::query("ROLLBACK").execute(&mut admin).await.unwrap();
    assert!(matches!(hold.beat(None).await.unwrap(), Beaten::Is(..)));
    assert!(hold.beat_sent_at() > succeeded);
    a_write(&handle, "after the next beat").await.unwrap();
}

/// A heartbeat through a hold does not wait for the member's writers:
/// with every pooled connection busy and 16 tasks waiting for one,
/// `beat` answers within 100 ms.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_heartbeat_through_a_hold_does_not_wait_for_the_member_s_writers() {
    let Some(case) = case().await else { return };
    let store = case
        .open_patient_as("aa000000000000000000000000000001")
        .await;
    let mut admin = case.admin().await;
    let (_member, hold) = hold(&store, "alpha").await;
    let handle = hold.store();
    // A writer that has read the member's row and holds it shared.
    let mut pause = store.pause("acquire_lease", Point::AfterMemberCheck);
    let paused = tokio::spawn(write(handle.clone(), "paused".to_owned()));
    tokio::time::timeout(Duration::from_secs(30), pause.reached())
        .await
        .expect("the write read the member's row");
    assert!(matches!(hold.beat(None).await.unwrap(), Beaten::Is(..)));
    pause.release();
    paused.await.unwrap().unwrap();

    // Every pooled connection of requests is busy: their writes wait
    // for a lock another session holds on the table they write. 16 more
    // wait for a connection.
    sqlx::query("BEGIN").execute(&mut admin).await.unwrap();
    sqlx::query("LOCK TABLE leases IN ACCESS EXCLUSIVE MODE")
        .execute(&mut admin)
        .await
        .unwrap();
    let pooled = 12;
    let writers: Vec<_> = (0..pooled + 16)
        .map(|n| tokio::spawn(write(handle.clone(), format!("busy-{n}"))))
        .collect();
    let mut watcher = case.admin().await;
    until_waiting_for_a_lock(&mut watcher, &case, pooled).await;
    // The same beats, counted; the median is the answer's time on a
    // machine that does other work beside.
    let mut took = Vec::new();
    for _ in 0..9 {
        let started = Instant::now();
        assert!(matches!(hold.beat(None).await.unwrap(), Beaten::Is(..)));
        took.push(started.elapsed());
    }
    took.sort();
    assert!(
        took[4] < Duration::from_millis(100),
        "a heartbeat waited: {took:?}"
    );
    assert!(writers.iter().all(|writer| !writer.is_finished()));
    sqlx::query("ROLLBACK").execute(&mut admin).await.unwrap();
    for writer in writers {
        writer.await.unwrap().unwrap();
    }
}

// ---------------------------------------------------------------------
// Leases of members (C5).

/// A write through a handle "under" a lease commits while the lease is
/// held, and commits nothing once another holder took it, with the
/// holder's own renewal held back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_write_under_a_lease_commits_only_while_the_lease_is_held() {
    let Some(case) = case().await else { return };
    let store = case.open().await;
    let mut admin = case.admin().await;
    let one = joined(&store, "one").await;
    let two = joined(&store, "two").await;
    let lease = held(&store, "scheduler", &one.id).await;
    let under = store.as_member(&one.id).under(&lease);
    store.record(true);
    a_write(&under, "held").await.unwrap();
    let sent_held = sent(&store);
    store.record(false);
    // The lease's row is read before the member's lock is taken, and
    // only the commit follows the member's check.
    let lease_check = sent_held
        .iter()
        .position(|sql| sql == NAMED_LEASE_CHECK)
        .expect("the lease's row is read");
    assert_eq!(
        sent_held[lease_check + 1],
        MEMBER_GATE_SHARED,
        "{sent_held:?}"
    );
    assert_eq!(sent_held[lease_check + 2], MEMBER_CHECK);
    assert_eq!(sent_held[lease_check + 3], "COMMIT");
    assert_eq!(written(&mut admin, "held").await, 1);

    // The lease runs out on the server, and the holder does not renew.
    sqlx::query(
        "UPDATE leases SET expires_at = (extract(epoch FROM clock_timestamp()) * 1000)::bigint - 1
         WHERE name = 'scheduler'",
    )
    .execute(&mut admin)
    .await
    .unwrap();
    unavailable(a_write(&under, "ran out").await);
    assert_eq!(written(&mut admin, "ran out").await, 0);
    // Another member takes it.
    let next = held(&store, "scheduler", &two.id).await;
    assert_eq!(next.fencing, lease.fencing + 1);
    assert_eq!(
        store
            .hold_lease("scheduler", &one.id, Duration::from_secs(60))
            .await
            .unwrap(),
        Leased::Other(two.id.clone())
    );
    store.record(true);
    let why = unavailable(a_write(&under, "taken").await);
    assert!(why.contains("scheduler"), "{why}");
    let sent_taken = sent(&store);
    store.record(false);
    assert!(sent_taken.iter().any(|sql| sql == NAMED_LEASE_CHECK));
    assert!(
        !sent_taken.iter().any(|sql| sql == "COMMIT"),
        "{sent_taken:?}"
    );
    assert!(!sent_taken.iter().any(|sql| sql == MEMBER_CHECK));
    assert_eq!(written(&mut admin, "taken").await, 0);
    // The member itself still writes, without the lease; and the new
    // holder under it.
    a_write(&store.as_member(&one.id), "without").await.unwrap();
    a_write(&store.as_member(&two.id).under(&next), "by the next")
        .await
        .unwrap();
    // A lease whose holder is ended no longer covers a write.
    assert!(store.leave_member(&two.id, false).await.unwrap());
    unavailable(a_write(&store.as_member(&one.id).under(&next), "of the ended").await);
    assert_eq!(written(&mut admin, "of the ended").await, 0);
    assert_eq!(
        store
            .hold_lease("scheduler", &two.id, Duration::from_secs(60))
            .await
            .unwrap(),
        Leased::NotAMember
    );
    // Free at once: the first takes it with the next number.
    let again = held(&store, "scheduler", &one.id).await;
    assert_eq!(again.fencing, next.fencing + 1);
}

/// Leases and heartbeats on Postgres are timed by the server: with the
/// test's clock 60 s ahead in one store and 60 s behind in another, a
/// lease is taken and runs out at the same server times.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn leases_and_heartbeats_are_timed_by_the_server() {
    let Some(case) = case().await else { return };
    let ahead = case.open().await;
    let behind = case.open().await;
    ahead.move_clock_ahead(Duration::from_secs(60));
    behind.move_clock_back(Duration::from_secs(60));
    let mut admin = case.admin().await;
    let a = joined(&ahead, "a").await;
    let b = joined(&behind, "b").await;
    let ttl = Duration::from_secs(3);
    for (store, node, other_store, other) in [(&ahead, &a, &behind, &b), (&behind, &b, &ahead, &a)]
    {
        let before = server_now(&mut admin).await;
        let Leased::Held(lease) = store.hold_lease("x", &node.id, ttl).await.unwrap() else {
            panic!("the lease is free");
        };
        let after = server_now(&mut admin).await;
        let expires_at: i64 = sqlx::query_scalar("SELECT expires_at FROM leases WHERE name = 'x'")
            .fetch_one(&mut admin)
            .await
            .unwrap();
        assert!(
            (before + 3000..=after + 3000).contains(&expires_at),
            "{before} {expires_at} {after}"
        );
        // Held, by the server's clock, whatever the asker's clock says.
        assert_eq!(
            other_store.hold_lease("x", &other.id, ttl).await.unwrap(),
            Leased::Other(node.id.clone())
        );
        // And free once the server's clock is past its expiry.
        let started = Instant::now();
        loop {
            let now = other_store.database_now().await.unwrap();
            match other_store.hold_lease("x", &other.id, ttl).await.unwrap() {
                Leased::Held(next) => {
                    assert!(now.max(server_now(&mut admin).await) >= expires_at);
                    assert_eq!(next.fencing, lease.fencing + 1);
                    other_store.drop_lease(&next).await.unwrap();
                    break;
                }
                Leased::Other(holder) => {
                    assert_eq!(holder, node.id);
                    assert!(now < expires_at, "held past its expiry: {now} {expires_at}");
                }
                Leased::NotAMember => panic!("the member is not ended"),
            }
            assert!(started.elapsed() < Duration::from_secs(60));
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        // A heartbeat has the server's time.
        let before = server_now(&mut admin).await;
        let Beaten::Is(_, beat_at) = store.beat(&node.id, None).await.unwrap() else {
            panic!("the member beats");
        };
        let after = server_now(&mut admin).await;
        assert!((before..=after).contains(&beat_at));
    }
}

// ---------------------------------------------------------------------
// The succession.

/// A transaction of the earlier member that follows the succession
/// commits nothing; run against a join of a third node of another name
/// at once, both succeed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_succession_and_a_join_of_another_name_at_once_both_succeed() {
    let Some(case) = case().await else { return };
    let one = case.open().await;
    let two = case.open().await;
    let mut admin = case.admin().await;
    for round in 0..50 {
        let earlier = joined(&one, &format!("node-{round}")).await;
        let handle = one.as_member(&earlier.id);
        a_write(&handle, "before").await.unwrap();
        let successor = new_member(&format!("node-{round}"));
        let third = new_member(&format!("third-{round}"));
        let succeeding = JoinRule {
            succeeds: Some(earlier.id.clone()),
            ..rule()
        };
        let plain = rule();
        let (x, y) = if round % 2 == 0 {
            tokio::join!(
                one.join_member(&successor, &succeeding),
                two.join_member(&third, &plain)
            )
        } else {
            let (y, x) = tokio::join!(
                two.join_member(&third, &plain),
                one.join_member(&successor, &succeeding)
            );
            (x, y)
        };
        assert!(matches!(x.unwrap(), Joined::Member(_)), "round {round}");
        assert!(matches!(y.unwrap(), Joined::Member(_)), "round {round}");
        let ended = stored(&one, &earlier.id).await;
        assert_eq!(ended.state, MemberState::Gone);
        assert_eq!(ended.ended_why, Some(EndedWhy::Succeeded));
        assert!(ended.last_beat_at.is_some());
        assert!(ended.cleaned_at.is_some());
        let name = format!("after-{round}");
        unavailable(a_write(&handle, &name).await);
        assert_eq!(written(&mut admin, &name).await, 0);
        a_write(&one.as_member(&successor.id), &name).await.unwrap();
        assert!(one.leave_member(&successor.id, false).await.unwrap());
        assert!(one.leave_member(&third.id, false).await.unwrap());
    }
}

// ---------------------------------------------------------------------
// A command's take of the `hub` lease among members (C106, C111).

fn held_elsewhere<T>(answer: Result<T, StoreError>) -> String {
    match answer {
        Err(StoreError::HeldElsewhere(why)) => why,
        Err(other) => panic!("expected HeldElsewhere, got {other:?}"),
        Ok(_) => panic!("expected HeldElsewhere, and the lease was taken"),
    }
}

/// `hold_hub` is refused while a member's heartbeat is fresh, naming the
/// node; with only stale members it ends them as `silent` and is refused
/// with the time left until `members_wait` has passed since their last
/// heartbeat, and succeeds after; a join answers `CommandHolds` while
/// the lease is held.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_command_waits_for_the_members_of_a_cluster() {
    let Some(case) = case().await else { return };
    let node = case.open_as("ab000000000000000000000000000001").await;
    let command = case.open_as("cb000000000000000000000000000002").await;
    let mut admin = case.admin().await;
    let t = timing(60_000, 50_000, 5_000);
    let member = joined(&node, "node-a").await;
    let beat_at = beat_of(&node, &member.id).await.unwrap();
    // A fresh heartbeat keeps the command out, also by the default rule.
    let fresh_rule = MembersRule {
        node_timeout: Duration::from_secs(30),
        members_wait: Duration::from_millis(2500),
    };
    for refusal in [
        held_elsewhere(command.hold_hub_among("command", t, fresh_rule).await),
        held_elsewhere(command.hold_hub("command", t).await),
    ] {
        assert!(refusal.contains("`node-a`"), "{refusal}");
        assert!(refusal.contains("in use"), "{refusal}");
    }
    assert_eq!(command.hub_holder().await.unwrap(), None);
    assert_eq!(stored(&node, &member.id).await.state, MemberState::Joining);
    assert_eq!(written(&mut admin, "hub").await, 0);
    // The command's own store is not shut by a take that was refused.
    a_write(&command, "by the command").await.unwrap();

    // Stale: the take ends it as silent, and that stays, though the take
    // is refused with the time that is left.
    a_moment().await;
    let stale_rule = MembersRule {
        node_timeout: Duration::ZERO,
        ..fresh_rule
    };
    let refusal = held_elsewhere(command.hold_hub_among("command", t, stale_rule).await);
    assert!(refusal.contains("`node-a`"), "{refusal}");
    assert!(refusal.contains("went silent"), "{refusal}");
    assert!(refusal.contains("s more"), "{refusal}");
    let ended = stored(&node, &member.id).await;
    assert_eq!(ended.state, MemberState::Gone);
    assert_eq!(ended.ended_why, Some(EndedWhy::Silent));
    assert_eq!(ended.last_beat_at, Some(beat_at));
    assert_eq!(ended.cleaned_at, None, "a janitor cleans it");
    assert_eq!(beat_of(&node, &member.id).await, None);
    unavailable(a_write(&node.as_member(&member.id), "of the ended").await);
    // It succeeds once the wait has passed since the last heartbeat, and
    // not before.
    let started = Instant::now();
    let lease = loop {
        let before = server_now(&mut admin).await;
        match command.hold_hub_among("command", t, stale_rule).await {
            Ok(lease) => {
                assert!(server_now(&mut admin).await >= beat_at + 2500);
                break lease;
            }
            Err(StoreError::HeldElsewhere(why)) => {
                assert!(why.contains("went silent"), "{why}");
                assert!(before < beat_at + 2500, "refused past the wait: {why}");
            }
            Err(other) => panic!("{other:?}"),
        }
        assert!(started.elapsed() < Duration::from_secs(60));
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert!(lease.left_running().is_empty());
    assert!(command.hub_holder().await.unwrap().is_some());

    // While the command holds the lease, no node joins.
    let new = new_member("node-b");
    let Joined::Refused(JoinRefused::CommandHolds(holder)) =
        node.join_member(&new, &rule()).await.unwrap()
    else {
        panic!("a command holds the database");
    };
    assert!(holder.starts_with("command ["), "{holder}");
    assert_eq!(node.member(&new.id).await.unwrap(), None);
    lease.release().await.unwrap();
    assert!(matches!(
        node.join_member(&new, &rule()).await.unwrap(),
        Joined::Member(_)
    ));
}

/// `hold_hub` does not wait for a member that `left`, in either form,
/// and names the runs of a `stopped_running` one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_command_does_not_wait_for_a_member_that_left() {
    let Some(case) = case().await else { return };
    let node = case.open_as("ac000000000000000000000000000001").await;
    let command = case.open_as("cc000000000000000000000000000002").await;
    let stopped = joined(&node, "stopped").await;
    let going = joined(&node, "going").await;
    let owner = fx::user("ada");
    node.insert_user(&owner).await.unwrap();
    let mut space = fx::space("report", &owner);
    space.kind = SpaceKind::Job;
    node.insert_space(&space).await.unwrap();
    let files = fx::bundle(&space, "sha256:aaaa");
    node.insert_bundle(&files).await.unwrap();
    let mut version = fx::version(&files);
    version.plan = runs::job_plan();
    let version = node.insert_version(&version).await.unwrap();
    let mut running = runs::run(&version, &owner);
    running.node_id = going.id.as_str().to_owned();
    node.insert_run(&running).await.unwrap();
    running.state = RunState::Running;
    running.started_at = Some(NOW);
    let running = node.update_run(&running, RunState::Queued).await.unwrap();
    let mut queued = runs::run(&version, &owner);
    queued.node_id = going.id.as_str().to_owned();
    node.insert_run(&queued).await.unwrap();
    let mut finished = runs::run(&version, &owner);
    finished.node_id = going.id.as_str().to_owned();
    node.insert_run(&finished).await.unwrap();
    finished.state = RunState::Cancelled;
    finished.finished_at = Some(NOW);
    node.update_run(&finished, RunState::Queued).await.unwrap();

    assert!(node.leave_member(&stopped.id, false).await.unwrap());
    assert!(node.leave_member(&going.id, true).await.unwrap());
    // With the default rule, whose wait is minutes long: at once.
    let lease = command
        .hold_hub("command", timing(60_000, 50_000, 5_000))
        .await
        .expect("a member that left does not hold a command up");
    let left = lease.left_running();
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(left[0].member.id, going.id);
    assert_eq!(left[0].member.name, "going");
    assert_eq!(left[0].member.ended_why, Some(EndedWhy::StoppedRunning));
    let mut runs_left = vec![running.id, queued.id];
    runs_left.sort();
    assert_eq!(left[0].runs, runs_left);
    // Through `HubStore` the same.
    lease.release().await.unwrap();
    let hub: openseat_store::HubStore = command.clone().into();
    let hold = hub
        .hold_hub_among(
            "command",
            timing(60_000, 50_000, 5_000),
            Duration::from_secs(30),
            Duration::from_secs(340),
        )
        .await
        .unwrap();
    assert_eq!(hold.left_running().len(), 1);
    hold.release().await.unwrap();
}

/// A join and a take never both succeed. First with the join held right
/// after it took the schema's lock: the take waits for it, the server
/// says so, and is then refused. Then raced, round after round.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_join_and_a_take_at_once_never_both_succeed() {
    let Some(case) = case().await else { return };
    let node = case
        .open_patient_as("ad000000000000000000000000000001")
        .await;
    let command = case
        .open_patient_as("cd000000000000000000000000000002")
        .await;
    command.keep_sessions_of_the_holder_before();
    let t = timing(60_000, 50_000, 30_000);
    let members = MembersRule {
        node_timeout: Duration::from_secs(30),
        members_wait: Duration::ZERO,
    };
    let mut admin = case.admin().await;
    let first = new_member("first");
    let mut pause = node.pause("join_member", Point::AfterGuard);
    let joining = {
        let (node, first) = (node.clone(), first.clone());
        tokio::spawn(async move { node.join_member(&first, &rule()).await })
    };
    tokio::time::timeout(Duration::from_secs(30), pause.reached())
        .await
        .expect("the join took the schema's lock");
    let taking = {
        let command = command.clone();
        tokio::spawn(async move { command.hold_hub_among("command", t, members).await })
    };
    until_waiting_for_a_lock(&mut admin, &case, 1).await;
    assert!(!taking.is_finished());
    pause.release();
    assert!(matches!(joining.await.unwrap().unwrap(), Joined::Member(_)));
    let refusal = held_elsewhere(taking.await.unwrap());
    assert!(refusal.contains("`first`"), "{refusal}");
    assert!(node.leave_member(&first.id, false).await.unwrap());

    // How long a take alone needs, connection and all: the joins of the
    // rounds start within that time.
    let started = Instant::now();
    let lease = command.hold_hub_among("command", t, members).await.unwrap();
    let alone = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
    lease.release().await.unwrap();
    let (mut joins, mut takes) = (0, 0);
    for round in 0..300_u64 {
        let new = new_member(&format!("node-{round}"));
        let plain = rule();
        // The take opens a connection first; the join starts a little
        // later, by a time that differs from round to round, so that
        // either comes first often.
        let late = Duration::from_micros(round * 7919 % alone.max(1));
        let (joined, taken) = tokio::join!(
            async {
                tokio::time::sleep(late).await;
                node.join_member(&new, &plain).await
            },
            command.hold_hub_among("command", t, members)
        );
        match (joined.unwrap(), taken) {
            (Joined::Member(member), Err(StoreError::HeldElsewhere(why))) => {
                assert!(why.contains(&format!("`node-{round}`")), "{why}");
                assert_eq!(command.hub_holder().await.unwrap(), None);
                assert!(node.leave_member(&member.id, false).await.unwrap());
                joins += 1;
            }
            (Joined::Refused(JoinRefused::CommandHolds(_)), Ok(lease)) => {
                assert_eq!(node.member(&new.id).await.unwrap(), None);
                lease.release().await.unwrap();
                takes += 1;
            }
            (joined, taken) => panic!(
                "round {round}: the join answered {joined:?} and the take {:?}",
                taken.map(|lease| lease.lease().clone())
            ),
        }
    }
    assert_eq!(joins + takes, 300);
    assert!(
        joins > 0 && takes > 0,
        "the race went one way only: {joins} joins and {takes} takes"
    );
}

/// A fresh store is a store without members: `hold_hub` behaves as in
/// 5.1, and so does it on a schema whose migrations have not brought the
/// members' tables.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_members_a_take_is_as_before() {
    let Some(case) = case().await else { return };
    let store = case.open().await;
    assert!(store.members().await.unwrap().is_empty());
    let lease = store
        .hold_hub("hub", timing(60_000, 50_000, 5_000))
        .await
        .unwrap();
    assert_eq!(lease.lease().fencing, 1);
    assert!(lease.left_running().is_empty());
    a_write(&store, "held").await.unwrap();
    lease.release().await.unwrap();
    unavailable(a_write(&store, "released").await);
    // A schema at 20: a Hub takes the lease before it migrates.
    let mut admin = case.admin().await;
    sqlx::raw_sql(
        "DROP TABLE space_placement; DROP TABLE node_beats; DROP TABLE nodes;
         DELETE FROM schema_migrations WHERE number = 21",
    )
    .execute(&mut admin)
    .await
    .unwrap();
    let lease = store
        .hold_hub("hub", timing(60_000, 50_000, 5_000))
        .await
        .unwrap();
    assert_eq!(lease.lease().fencing, 2);
    a_write(&store, "held again").await.unwrap();
    lease.release().await.unwrap();
}
