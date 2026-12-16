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
    const METHODS: [&str; 15] = [
        "join_member",
        "activate_member",
        "witness_member",
        "beat",
        "drain_member",
        "declare_gone",
        "clean_member",
        "leave_member",
        "delete_ended_members",
        "record_member_fingerprints",
        "hold_lease",
        "drop_lease",
        "renew_lease",
        "drop_lease_of",
        "confirm_several_nodes",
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
        "confirm_several_nodes" => drop(
            store
                .confirm_several_nodes(openseat_types::id::UserId::new())
                .await
                .unwrap(),
        ),
        "witness_member" => drop(store.witness_member(&member.id, &janitor.id).await.unwrap()),
        "beat" => drop(store.beat(&member.id, None).await.unwrap()),
        "drain_member" => drop(store.drain_member(&member.id, None).await.unwrap()),
        "declare_gone" => drop(store.declare_gone(&member.id, 0, &lease).await.unwrap()),
        "clean_member" => drop(store.clean_member(&member.id, &lease).await.unwrap()),
        "leave_member" => assert!(store.leave_member(&member.id, false).await.unwrap()),
        "delete_ended_members" => drop(store.delete_ended_members(0, &lease).await.unwrap()),
        // The member's row is not ended: the write is made.
        "record_member_fingerprints" => {
            let mut found = std::collections::BTreeMap::new();
            found.insert("signing_key".to_owned(), "a".repeat(64));
            assert!(
                store
                    .record_member_fingerprints(&member.id, &found)
                    .await
                    .unwrap()
            );
        }
        "hold_lease" => drop(
            store
                .hold_lease(&random_hex(), &member.id, Duration::from_secs(60))
                .await
                .unwrap(),
        ),
        "drop_lease" => store.drop_lease(&lease).await.unwrap(),
        "renew_lease" => drop(
            store
                .renew_lease(&lease.name, &janitor.id, Duration::from_secs(60))
                .await
                .unwrap(),
        ),
        "drop_lease_of" => drop(store.drop_lease_of(&lease.name, &janitor.id).await.unwrap()),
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

/// Fails the test: `what` took more than 5 s in `round`.
fn late<T>(round: usize, what: &str) -> T {
    panic!("round {round}: {what} took more than 5 s")
}

/// A declaration is not held up by writers, and meets no deadlock: with
/// 16 tasks of the member writing without pause, among them writers of
/// the rows that `clean_member` changes and takers of leases for the
/// member (C113(2)), `declare_gone` through the janitor's own handle
/// returns within 5 s and `clean_member` within 5 s more, round after
/// round. So does every other ending of a member: its leave, a join over
/// its stale row, the succession, a cleaning raced with its successor's
/// join (C115(2)), and a command's take.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_declaration_is_not_held_up_by_writers_and_meets_no_deadlock() {
    let Some(case) = case().await else { return };
    let store = case.open_as("a8000000000000000000000000000001").await;
    let other = case.open_as("b8000000000000000000000000000002").await;
    // The janitor is a member, and declares through its own handle under
    // its lease, as a Hub does.
    let mut janitor = joined(&other, "janitor").await;
    let mut as_janitor = other.as_member(&janitor.id);
    let mut lease = held(&as_janitor, "janitor", &janitor.id).await;
    let owner = fx::user("ada");
    other.insert_user(&owner).await.unwrap();
    let stale = JoinRule {
        node_timeout: Duration::ZERO,
        ..rule()
    };
    let mut commands = Vec::new();

    for round in 0..300 {
        let name = format!("node-{round}");
        let member = joined(&store, &name).await;
        // A space of the round's own: only the declaration's cleaning and
        // the succession end its deployment.
        let mut space = fx::space(&format!("report-{round}"), &owner);
        space.kind = SpaceKind::Job;
        other.insert_space(&space).await.unwrap();
        let files = fx::bundle(&space, "sha256:aaaa");
        other.insert_bundle(&files).await.unwrap();
        let mut deployment = fx::deployment(&files, &owner);
        deployment.node_id = member.id.as_str().to_owned();
        other.lock_space(&deployment).await.unwrap();
        let handle = store.as_member(&member.id);
        let stop = Arc::new(AtomicBool::new(false));
        let wrote = Arc::new(AtomicU64::new(0));
        let leased = Arc::new(AtomicU64::new(0));
        let mut writers = Vec::new();
        for task in 0..16 {
            let (handle, stop, wrote) = (handle.clone(), Arc::clone(&stop), Arc::clone(&wrote));
            let leased = Arc::clone(&leased);
            // Leases are also taken for the member by another handle.
            let base = other.clone();
            let node = member.id.clone();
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
                    } else if task % 4 == 1 {
                        // A lease of the member, renewed through its own
                        // handle (tasks 1, 9) and through another's (5,
                        // 13): two leases, so that both ways are taken.
                        let (by, name) = if task % 8 == 1 {
                            (&handle, format!("own-{round}"))
                        } else {
                            (&base, format!("for-{round}"))
                        };
                        match by.hold_lease(&name, &node, Duration::from_secs(60)).await {
                            Ok(Leased::Held(_)) => {
                                leased.fetch_add(1, Ordering::SeqCst);
                                Ok(())
                            }
                            // The member is ended: this writer is done.
                            Ok(Leased::NotAMember) => break,
                            Ok(Leased::Other(holder)) => {
                                panic!("round {round}: the lease is held by {holder:?}")
                            }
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
        // The writers are under way, the takers of leases among them.
        let started = Instant::now();
        while wrote.load(Ordering::SeqCst) < 16 || leased.load(Ordering::SeqCst) < 4 {
            assert!(
                started.elapsed() < Duration::from_secs(60),
                "round {round}: the writers did not write"
            );
            tokio::task::yield_now().await;
        }
        let limit = Duration::from_secs(5);
        match round % 6 {
            // The janitor's declaration, and its cleaning.
            0 => {
                let beat_at = beat_of(&other, &member.id).await.unwrap();
                let declared = tokio::time::timeout(
                    limit,
                    as_janitor.declare_gone(&member.id, beat_at, &lease),
                )
                .await
                .unwrap_or_else(|_| late(round, "the declaration"));
                assert!(declared.unwrap(), "round {round}");
                let cleaned =
                    tokio::time::timeout(limit, as_janitor.clean_member(&member.id, &lease))
                        .await
                        .unwrap_or_else(|_| late(round, "the cleaning"));
                let report = cleaned.unwrap().expect("the member is cleaned");
                assert_eq!(report.deployments_failed, 1, "round {round}");
            }
            // The member's own leave, at an ordinary stop.
            1 => {
                let left = tokio::time::timeout(limit, handle.leave_member(&member.id, true))
                    .await
                    .unwrap_or_else(|_| late(round, "the leave"));
                assert!(left.unwrap(), "round {round}");
            }
            // A join of the same name over the row, as stale.
            2 => {
                a_moment().await;
                let joined =
                    tokio::time::timeout(limit, store.join_member(&new_member(&name), &stale))
                        .await
                        .unwrap_or_else(|_| late(round, "the join over a stale row"));
                assert!(
                    matches!(joined.unwrap(), Joined::Member(_)),
                    "round {round}"
                );
                let ended = stored(&other, &member.id).await;
                assert_eq!(ended.ended_why, Some(EndedWhy::Silent), "round {round}");
            }
            // The succession.
            3 => {
                let succeeding = JoinRule {
                    succeeds: Some(member.id.clone()),
                    ..rule()
                };
                let joined =
                    tokio::time::timeout(limit, store.join_member(&new_member(&name), &succeeding))
                        .await
                        .unwrap_or_else(|_| late(round, "the succession"));
                assert!(
                    matches!(joined.unwrap(), Joined::Member(_)),
                    "round {round}"
                );
                let ended = stored(&other, &member.id).await;
                assert_eq!(ended.ended_why, Some(EndedWhy::Succeeded), "round {round}");
            }
            // A cleaning raced with the succession (C115(2)): the member
            // was stopped with its work left, and its successor joins
            // while the janitor cleans it. One of the two goes first.
            4 => {
                assert!(
                    handle.leave_member(&member.id, true).await.unwrap(),
                    "round {round}"
                );
                let succeeding = JoinRule {
                    succeeds: Some(member.id.clone()),
                    ..rule()
                };
                let successor = new_member(&name);
                let (cleaned, joined) = tokio::join!(
                    tokio::time::timeout(limit, as_janitor.clean_member(&member.id, &lease)),
                    tokio::time::timeout(limit, store.join_member(&successor, &succeeding)),
                );
                let cleaned = cleaned
                    .unwrap_or_else(|_| late(round, "the cleaning beside a succession"))
                    .unwrap();
                let joined = joined
                    .unwrap_or_else(|_| late(round, "the succession beside a cleaning"))
                    .unwrap();
                let ended = stored(&other, &member.id).await;
                assert!(ended.cleaned_at.is_some(), "round {round}");
                match (&cleaned, &joined) {
                    // The succession went first.
                    (None, Joined::Member(_)) => {
                        assert_eq!(ended.ended_why, Some(EndedWhy::Succeeded));
                    }
                    // The cleaning went first: nothing is left to succeed.
                    (Some(report), Joined::Refused(JoinRefused::Changed)) => {
                        assert_eq!(report.deployments_failed, 1, "round {round}");
                        assert_eq!(ended.ended_why, Some(EndedWhy::StoppedRunning));
                    }
                    other => panic!("round {round}: {other:?}"),
                }
            }
            // A command's take, which ends every member as stale: the
            // janitor too, and the members the joins above left.
            _ => {
                a_moment().await;
                let command = case.open().await;
                let taken = tokio::time::timeout(
                    limit,
                    command.hold_hub_among(
                        "command",
                        timing(60_000, 50_000, 30_000),
                        MembersRule {
                            node_timeout: Duration::ZERO,
                            members_wait: Duration::ZERO,
                        },
                    ),
                )
                .await
                .unwrap_or_else(|_| late(round, "the take"));
                let taken = taken.unwrap_or_else(|e| panic!("round {round}: {e:?}"));
                let ended = stored(&other, &member.id).await;
                assert_eq!(ended.ended_why, Some(EndedWhy::Silent), "round {round}");
                taken.release().await.unwrap();
                commands.push(command);
                a_moment().await;
                janitor = joined(&other, &format!("janitor-{round}")).await;
                as_janitor = other.as_member(&janitor.id);
                lease = held(&as_janitor, "janitor", &janitor.id).await;
            }
        }
        stop.store(true, Ordering::SeqCst);
        for writer in writers {
            writer.await.unwrap();
        }
        unavailable(a_write(&handle, "after").await);
        assert_eq!(
            other
                .hold_lease(&format!("own-{round}"), &member.id, Duration::from_secs(60))
                .await
                .unwrap(),
            Leased::NotAMember,
            "round {round}"
        );
    }
    for command in &commands {
        let retried = command.retried();
        assert!(
            !retried.contains(&"40P01"),
            "a command met a deadlock: {retried:?}"
        );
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
        as_janitor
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
    // The installation's confirmation (C98) is in: the answers are about
    // the witness.
    one.confirm_several_nodes(openseat_types::id::UserId::new())
        .await
        .unwrap();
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

/// Two first members of an installation that is not confirmed that
/// activate at once never pass the confirmation both: one is `Yes`, and the
/// other, which finds the first active, is `Unconfirmed` (C98). The
/// schema's lock puts the two activations in order.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_members_that_activate_at_once_do_not_both_pass_the_confirmation() {
    for round in 0..8 {
        let Some(case) = case().await else { return };
        let one = case.open().await;
        let two = case.open().await;
        let a = joined(&one, "a").await;
        let b = joined(&two, "b").await;
        let (x, y) = if round % 2 == 0 {
            tokio::join!(one.activate_member(&a.id), two.activate_member(&b.id))
        } else {
            let (y, x) = tokio::join!(two.activate_member(&b.id), one.activate_member(&a.id));
            (x, y)
        };
        let mut answers = [x.unwrap(), y.unwrap()];
        answers.sort_by_key(|answer| *answer == MemberActivated::Unconfirmed);
        assert_eq!(
            answers,
            [MemberActivated::Yes, MemberActivated::Unconfirmed],
            "round {round}"
        );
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
    // Nine beats, and every one but the slowest answers within 100 ms
    // (C113(3)): one may meet a pause of a machine that does other work
    // beside; a beat that waited for a writer would wait every time.
    let mut took = Vec::new();
    for _ in 0..9 {
        let started = Instant::now();
        assert!(matches!(hold.beat(None).await.unwrap(), Beaten::Is(..)));
        took.push(started.elapsed());
    }
    took.sort();
    assert!(
        took[7] < Duration::from_millis(100),
        "more than one heartbeat of nine waited: {took:?}"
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

/// Names the file of a server whose clock is at least 30 s ahead of this
/// machine's: a file as the one `OPENSEAT_TEST_POSTGRES` names.
const AHEAD_VARIABLE: &str = "OPENSEAT_TEST_POSTGRES_AHEAD";
/// As [`AHEAD_VARIABLE`], of a server whose clock is behind.
const BEHIND_VARIABLE: &str = "OPENSEAT_TEST_POSTGRES_BEHIND";

/// With the value 1, a test that needs a server with a shifted clock
/// fails without one: the variable that requires the cluster tests.
const REQUIRE_CLUSTER_VARIABLE: &str = "OPENSEAT_REQUIRE_CLUSTER";

const CREATE_DATABASE_IF_ABSENT: &str = "CREATE DATABASE openseat_test";

/// A case on the server that `variable` names, or `None` with a line
/// when it names none.
async fn case_on_the_server_of(variable: &str) -> Option<Case> {
    let Some(path) = std::env::var_os(variable) else {
        use std::io::Write;
        // Where the cluster tests are required, a test without its
        // server fails and does not report a pass (C115(3)).
        assert!(
            std::env::var(REQUIRE_CLUSTER_VARIABLE).as_deref() != Ok("1"),
            "{REQUIRE_CLUSTER_VARIABLE}=1, and {variable} names no Postgres server with a \
             shifted clock"
        );
        let test = std::thread::current().name().unwrap_or("a test").to_owned();
        let _ = writeln!(
            std::io::stderr(),
            "skipped: {test}: {variable} names no Postgres server with a shifted clock"
        );
        return None;
    };
    static AHEAD: std::sync::OnceLock<super::Server> = std::sync::OnceLock::new();
    static BEHIND: std::sync::OnceLock<super::Server> = std::sync::OnceLock::new();
    let kept = if variable == AHEAD_VARIABLE {
        &AHEAD
    } else {
        &BEHIND
    };
    let server = kept.get_or_init(|| super::read_config(std::path::Path::new(&path)));
    let mut conn = super::admin(server, &server.admin_database).await;
    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_database WHERE datname = $1)")
            .bind(super::DATABASE)
            .fetch_one(&mut conn)
            .await
            .unwrap();
    if !exists {
        sqlx::raw_sql(CREATE_DATABASE_IF_ABSENT)
            .execute(&mut conn)
            .await
            .unwrap();
    }
    Some(super::case_on(server, super::Shape::default()).await)
}

/// This machine's time, in ms.
fn host_now() -> i64 {
    let since = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    i64::try_from(since.as_millis()).unwrap()
}

/// What "timed by the server" means, on the server of `case`, whose clock
/// is `shift` ms ahead of this machine's: the `hub` lease, a member's
/// lease and a heartbeat carry the server's time; a lease is held until
/// the server's clock is past its expiry, and for as long in this
/// machine's time as its time to live says, whatever the shift.
async fn timed_by_the_server(case: &Case, shift: i64) {
    let mut admin = case.admin().await;
    // The `hub` lease of a command.
    let command = case.open_as("ce000000000000000000000000000009").await;
    let before = server_now(&mut admin).await;
    let lease = command
        .hold_hub("command", timing(10_000, 1_000, 30_000))
        .await
        .unwrap();
    let after = server_now(&mut admin).await;
    let expires_at: i64 = sqlx::query_scalar("SELECT expires_at FROM leases WHERE name = 'hub'")
        .fetch_one(&mut admin)
        .await
        .unwrap();
    assert!(
        (before + 10_000..=after + 10_000).contains(&expires_at),
        "{before} {expires_at} {after}"
    );
    lease.release().await.unwrap();

    let one = case.open().await;
    let two = case.open().await;
    let a = joined(&one, "a").await;
    let b = joined(&two, "b").await;
    let ttl = Duration::from_secs(3);
    for (store, node, other_store, other) in [(&one, &a, &two, &b), (&two, &b, &one, &a)] {
        let before = server_now(&mut admin).await;
        let taken = Instant::now();
        let taken_at_host = host_now();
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
        // Not this machine's time: the expiry is off by the shift.
        let off = expires_at - 3000 - taken_at_host;
        assert!(
            (off - shift).abs() < 10_000,
            "the expiry is {off} ms from this machine's time; the server is {shift} ms ahead"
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
                    // It was held for its time to live in this machine's
                    // time too: a lease counted from a clock 60 s away
                    // would be free at once, or for a minute more.
                    let held_for = taken.elapsed();
                    assert!(
                        held_for >= Duration::from_millis(2_900)
                            && held_for < Duration::from_secs(30),
                        "a lease of 3 s was held for {held_for:?}"
                    );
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

/// How far the server's clock of `case` is ahead of this machine's, in
/// ms.
async fn clock_ahead(case: &Case) -> i64 {
    let mut admin = case.admin().await;
    let before = host_now();
    let server = server_now(&mut admin).await;
    let after = host_now();
    server - i64::midpoint(before, after)
}

/// Leases and heartbeats on Postgres are timed by the server: on the
/// server of the suite, whose clock is this machine's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn leases_and_heartbeats_are_timed_by_the_server() {
    let Some(case) = case().await else { return };
    let shift = clock_ahead(&case).await;
    timed_by_the_server(&case, shift).await;
}

/// The same with the server's clock moved (C113(3)): on a server whose
/// clock is ahead of this machine's by 30 s or more, a lease is taken and
/// runs out at the server's times, and after its own time to live.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn leases_and_heartbeats_are_timed_by_a_server_whose_clock_is_ahead() {
    let Some(case) = case_on_the_server_of(AHEAD_VARIABLE).await else {
        return;
    };
    let shift = clock_ahead(&case).await;
    assert!(
        shift >= 30_000,
        "{AHEAD_VARIABLE} names a server whose clock is {shift} ms ahead: 30 s or more is needed"
    );
    timed_by_the_server(&case, shift).await;
}

/// And on a server whose clock is behind by 30 s or more.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn leases_and_heartbeats_are_timed_by_a_server_whose_clock_is_behind() {
    let Some(case) = case_on_the_server_of(BEHIND_VARIABLE).await else {
        return;
    };
    let shift = clock_ahead(&case).await;
    assert!(
        shift <= -30_000,
        "{BEHIND_VARIABLE} names a server whose clock is {shift} ms ahead: 30 s or more behind \
         is needed"
    );
    timed_by_the_server(&case, shift).await;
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
/// and names the runs that a `stopped_running` one left going.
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
    // The run that waits is not left running: any node starts it
    // (C124(5)). The one that ended is not named either.
    assert_ne!(queued.id, running.id);
    assert_eq!(left[0].runs, vec![running.id]);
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
        "DROP INDEX remote_instances_member; DROP TABLE remote_room; DROP TABLE remote_capacity; DELETE FROM schema_migrations WHERE number = 37; DROP TABLE remote_sweeps; DELETE FROM schema_migrations WHERE number = 36; DROP TABLE member_pods; DROP INDEX remote_instances_ended; DROP INDEX remote_instances_holder; DROP TABLE remote_instances; DELETE FROM schema_migrations WHERE number = 35; ALTER TABLE schema_migrations DROP COLUMN release_serial; DELETE FROM schema_migrations WHERE number = 34; ALTER TABLE nodes DROP COLUMN drained_at; DELETE FROM schema_migrations WHERE number = 33; ALTER TABLE deployments DROP COLUMN notify_written; DELETE FROM schema_migrations WHERE number = 32; DROP TABLE notify_outbox; DROP TABLE space_notify; ALTER TABLE sources DROP COLUMN early_polled_at; ALTER TABLE sources DROP COLUMN poll_requested_at; ALTER TABLE runs DROP COLUMN hook_id; DROP TABLE space_hooks; DELETE FROM schema_migrations WHERE number = 31;
         ALTER TABLE installation DROP COLUMN confirmed_by; ALTER TABLE installation DROP COLUMN confirmed_at;
         DELETE FROM schema_migrations WHERE number = 30;
         ALTER TABLE changes DROP COLUMN note; DELETE FROM schema_migrations WHERE number = 29;
         DROP TABLE review_proofs; DELETE FROM schema_migrations WHERE number = 28;
         DROP TABLE reviews; DELETE FROM schema_migrations WHERE number = 27;
         DROP TABLE dashboard_tokens; DROP TABLE dashboard_codes;
         DELETE FROM schema_migrations WHERE number = 26;
         DELETE FROM schema_migrations WHERE number = 25; DROP TABLE cache_claims; DROP TABLE old_trees; DROP TABLE environment_builds; DROP TABLE environment_claims;
         DELETE FROM schema_migrations WHERE number = 24;
         DROP TABLE bound_instances; DROP TABLE placement_entries;
         DELETE FROM schema_migrations WHERE number = 23;
         ALTER TABLE runs DROP COLUMN has_deadline;
         DELETE FROM schema_migrations WHERE number = 22;
         DROP TABLE space_placement; DROP TABLE node_beats; DROP TABLE nodes;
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

// ---------------------------------------------------------------------
// C113: what the review of the piece found.

/// C113(1): a command that stalled past its lease's time cannot renew it
/// beside a member that joined meanwhile. While the lease is valid the
/// join is refused and the renewal keeps it. Once it has run out, a join
/// held before its commit keeps the renewal waiting at the gate, and the
/// renewal then finds the lease lost; so does the renewal that comes
/// after a join. The member writes, the command does not.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_command_that_stalled_past_its_lease_cannot_renew_beside_a_member() {
    for held_at_the_hook in [true, false] {
        let Some(case) = case().await else { return };
        let command = case
            .open_patient_as("c1130000000000000000000000000001")
            .await;
        let node = case
            .open_patient_as("a1130000000000000000000000000002")
            .await;
        let mut admin = case.admin().await;
        let mut lease = command
            .hold_hub("command", timing(600_000, 500_000, 60_000))
            .await
            .unwrap();
        let fencing = lease.lease().fencing;
        a_write(&command, "by the command").await.unwrap();
        // Valid: the join is refused, nothing is written, and the lease
        // is renewed with its number.
        let refused = node
            .join_member(&new_member("node-a"), &rule())
            .await
            .unwrap();
        assert!(
            matches!(&refused, Joined::Refused(JoinRefused::CommandHolds(holder))
                if holder.starts_with("command")),
            "{refused:?}"
        );
        assert_eq!(lease.renew().await.unwrap().fencing, fencing);
        assert_eq!(hub_fencing(&mut admin).await, fencing);

        // The command stalls, and its lease runs out on the server.
        sqlx::query(
            "UPDATE leases
             SET expires_at = (extract(epoch FROM clock_timestamp()) * 1000)::bigint - 1
             WHERE name = 'hub'",
        )
        .execute(&mut admin)
        .await
        .unwrap();
        let new = new_member("node-a");
        let (member, renewed, mut lease) = if held_at_the_hook {
            // The join has raised the number and has not committed.
            let mut pause = node.pause("join_member", Point::BeforeCommit);
            let joining = {
                let (node, new) = (node.clone(), new.clone());
                tokio::spawn(async move { node.join_member(&new, &rule()).await })
            };
            tokio::time::timeout(Duration::from_secs(30), pause.reached())
                .await
                .expect("the join came to its commit");
            // The command comes back: its renewal waits at the gate.
            let renewing = tokio::spawn(async move {
                let renewed = lease.renew().await.map(|lease| lease.fencing);
                (renewed, lease)
            });
            let mut watcher = case.admin().await;
            until_waiting_for_a_lock(&mut watcher, &case, 1).await;
            assert!(!renewing.is_finished());
            pause.release();
            let member = joining.await.unwrap().unwrap();
            let (renewed, lease) = renewing.await.unwrap();
            (member, renewed, lease)
        } else {
            let member = node.join_member(&new, &rule()).await.unwrap();
            let renewed = lease.renew().await.map(|lease| lease.fencing);
            (member, renewed, lease)
        };
        let Joined::Member(member) = member else {
            panic!("the join was refused beside a lease that ran out: {member:?}");
        };
        // The renewal answers that the lease is lost; its row has the
        // next number and is not valid.
        match renewed {
            // In its words too: the lease ran out; no other Hub has it.
            Err(StoreError::HeldElsewhere(why)) => {
                assert!(why.contains("ran out"), "{why}");
                assert!(!why.contains("held by"), "{why}");
            }
            other => panic!(
                "held at the hook: {held_at_the_hook}: the renewal answered {other:?} beside \
                 the member"
            ),
        }
        assert_eq!(hub_fencing(&mut admin).await, fencing + 1);
        assert_eq!(command.hub_holder().await.unwrap(), None);
        // The command writes nothing more; the member does.
        assert!(a_write(&command, "after the join").await.is_err());
        assert_eq!(written(&mut admin, "after the join").await, 0);
        assert!(lease.renew().await.is_err());
        a_write(&node.as_member(&member.id), "by the member")
            .await
            .unwrap();
        assert_eq!(written(&mut admin, "by the member").await, 1);
        assert_eq!(
            node.activate_member(&member.id).await.unwrap(),
            MemberActivated::Yes
        );
        // A take is refused as beside any member.
        let again = case.open().await;
        let refusal = held_elsewhere(
            again
                .hold_hub("command", timing(60_000, 50_000, 5_000))
                .await,
        );
        assert!(refusal.contains("`node-a`"), "{refusal}");
    }
}

/// The fencing number of the `hub` lease's row.
async fn hub_fencing(admin: &mut PgConnection) -> i64 {
    sqlx::query_scalar("SELECT fencing FROM leases WHERE name = 'hub'")
        .fetch_one(&mut *admin)
        .await
        .unwrap()
}

/// C113(2): `hold_lease` locks no row of `nodes`. A lease taken for a
/// member, by its own handle and by another's, held open before its
/// commit, keeps an ending of the member waiting for the member's lock
/// and for nothing else; the ending follows the commit, and neither
/// meets a deadlock.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lease_taken_for_a_member_and_its_ending_wait_in_one_order() {
    let Some(case) = case().await else { return };
    let store = case
        .open_patient_as("a1130000000000000000000000000003")
        .await;
    let other = case
        .open_patient_as("b1130000000000000000000000000004")
        .await;
    let mut watcher = case.admin().await;
    for (round, own) in [true, false].into_iter().enumerate() {
        let member = joined(&store, &format!("node-{round}")).await;
        let handle = store.as_member(&member.id);
        let by = if own { handle.clone() } else { other.clone() };
        let pausing = if own { &store } else { &other };
        pausing.record(true);
        let mut pause = pausing.pause("hold_lease", Point::BeforeCommit);
        let taking = {
            let (by, node) = (by.clone(), member.id.clone());
            let name = format!("lease-{round}");
            tokio::spawn(async move { by.hold_lease(&name, &node, Duration::from_secs(60)).await })
        };
        tokio::time::timeout(Duration::from_secs(30), pause.reached())
            .await
            .expect("the lease's transaction came to its commit");
        let sent: Vec<String> = pausing
            .recorded()
            .into_iter()
            .filter(|s| s.method == "hold_lease")
            .map(|s| s.sql)
            .collect();
        pausing.record(false);
        // The one row lock is the lease's own (`FOR UPDATE OF l`).
        let locking: Vec<&String> = sent
            .iter()
            .filter(|sql| sql.contains("FOR SHARE") || sql.contains("FOR UPDATE"))
            .collect();
        assert_eq!(locking.len(), 1, "{sent:?}");
        assert!(locking[0].ends_with("FOR UPDATE OF l"), "{sent:?}");
        assert!(
            sent.iter()
                .any(|sql| sql.contains("FROM nodes\n    WHERE id = $1")),
            "the member's row is read: {sent:?}"
        );
        // The member's lock is taken in the body, after the lease's row,
        // for another node and for the handle's own member alike: a drain
        // cannot commit between the read of the state and the commit.
        assert!(sent.iter().any(|sql| sql == MEMBER_GATE_SHARED), "{sent:?}");
        // The member leaves meanwhile, through a third handle.
        let leaving = {
            let (other, id) = (other.clone(), member.id.clone());
            tokio::spawn(async move { other.leave_member(&id, false).await })
        };
        // The leave waits for the member's lock, and for it alone.
        until_waiting_for_a_lock(&mut watcher, &case, 1).await;
        let waits: Vec<String> = sqlx::query_scalar(
            "SELECT l.locktype FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid
             WHERE a.usename = $1 AND NOT l.granted",
        )
        .bind(&case.role)
        .fetch_all(&mut watcher)
        .await
        .unwrap();
        assert_eq!(waits, ["advisory"], "the leave waits for {waits:?}");
        pause.release();
        assert!(matches!(taking.await.unwrap().unwrap(), Leased::Held(_)));
        assert!(leaving.await.unwrap().unwrap());
        assert_eq!(
            stored(&store, &member.id).await.state,
            MemberState::Left,
            "own: {own}"
        );
        assert_eq!(
            by.hold_lease(
                &format!("lease-{round}"),
                &member.id,
                Duration::from_secs(60)
            )
            .await
            .ok(),
            Some(Leased::NotAMember),
            "own: {own}"
        );
    }
    for store in [&store, &other] {
        let retried = store.retried();
        assert!(!retried.contains(&"40P01"), "a deadlock: {retried:?}");
    }
}

/// A commit under a lease against a take-over of that lease: a writer
/// that has read the lease's row and holds it shared keeps the next
/// holder's take waiting, though the lease has run out meanwhile; it
/// commits, the take follows with the next number, and the next write
/// under the old lease commits nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_commit_under_a_lease_comes_before_the_take_that_follows_it() {
    let Some(case) = case().await else { return };
    let store = case
        .open_patient_as("a1130000000000000000000000000005")
        .await;
    let other = case
        .open_patient_as("b1130000000000000000000000000006")
        .await;
    let mut admin = case.admin().await;
    let one = joined(&store, "one").await;
    let two = joined(&store, "two").await;
    let ttl = Duration::from_millis(1_500);
    // A slow machine may let the lease run out before the writer has read
    // its row; such a try shows nothing, and is made again.
    for attempt in 0..20 {
        let name = format!("scheduler-{attempt}");
        let Leased::Held(lease) = store.hold_lease(&name, &one.id, ttl).await.unwrap() else {
            panic!("the lease is free");
        };
        let under = store.as_member(&one.id).under(&lease);
        let mut pause = store.pause("acquire_lease", Point::AfterMemberCheck);
        let written_name = format!("under-{attempt}");
        let writing = tokio::spawn(write(under.clone(), written_name.clone()));
        let reached = tokio::select! {
            () = pause.reached() => true,
            () = tokio::time::sleep(Duration::from_secs(30)) => false,
        };
        if !reached {
            // Refused before its check: the lease had run out.
            drop(pause);
            assert!(writing.await.unwrap().is_err());
            continue;
        }
        // The lease runs out by the server's clock, and the next holder
        // asks: its take waits for the row the writer holds.
        loop {
            let out: bool = sqlx::query_scalar(
                "SELECT expires_at <= (extract(epoch FROM clock_timestamp()) * 1000)::bigint
                 FROM leases WHERE name = $1",
            )
            .bind(&name)
            .fetch_one(&mut admin)
            .await
            .unwrap();
            if out {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let taking = {
            let (other, node, name) = (other.clone(), two.id.clone(), name.clone());
            tokio::spawn(async move {
                other
                    .hold_lease(&name, &node, Duration::from_secs(60))
                    .await
            })
        };
        let mut watcher = case.admin().await;
        until_waiting_for_a_lock(&mut watcher, &case, 1).await;
        assert!(!taking.is_finished());
        assert_eq!(written(&mut admin, &written_name).await, 0);
        pause.release();
        writing.await.unwrap().unwrap();
        assert_eq!(written(&mut admin, &written_name).await, 1);
        let Leased::Held(next) = taking.await.unwrap().unwrap() else {
            panic!("the lease ran out and its row is free");
        };
        assert_eq!(next.holder, two.id);
        assert_eq!(next.fencing, lease.fencing + 1);
        let why = unavailable(a_write(&under, "after the take").await);
        assert!(why.contains(&name), "{why}");
        assert_eq!(written(&mut admin, "after the take").await, 0);
        return;
    }
    panic!("in 20 tries no writer read its lease's row before the lease ran out");
}

/// C113(4): a name that the two databases would not treat alike is
/// refused before anything is sent; a wait near the largest number is
/// taken as the longest the store counts with.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn names_have_a_bound_and_waits_a_longest() {
    let Some(case) = case().await else { return };
    let store = case.open().await;
    let member = joined(&store, "node-a").await;
    let forever = Duration::from_millis(u64::MAX);
    assert!(matches!(
        store
            .hold_lease("for ever", &member.id, forever)
            .await
            .unwrap(),
        Leased::Held(_)
    ));
    let command = case.open().await;
    let refusal = held_elsewhere(
        command
            .hold_hub_among(
                "command",
                timing(60_000, 50_000, 5_000),
                MembersRule {
                    node_timeout: forever,
                    members_wait: forever,
                },
            )
            .await,
    );
    assert!(refusal.contains("`node-a`"), "{refusal}");
    assert!(store.leave_member(&member.id, false).await.unwrap());
    let stale = JoinRule {
        node_timeout: forever,
        ..rule()
    };
    assert!(matches!(
        store
            .join_member(&new_member("node-b"), &stale)
            .await
            .unwrap(),
        Joined::Member(_)
    ));
}

// ---------------------------------------------------------------------
// C115: what the review of the C113 round found.

/// C115(1): the join reads the `hub` lease once. A join is held right
/// after it has read the lease, while the lease is valid; the lease runs
/// out there. The join is then refused, as it read, and the command that
/// comes back renews its lease and writes: there is no member beside it.
/// Never a member and a renewed lease both.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lease_that_runs_out_while_a_join_decides_is_not_missed() {
    // A slow machine may let the lease run out before the join has read
    // it; such a try shows the other, sound outcome, and is made again.
    for attempt in 0..10 {
        let Some(case) = case().await else { return };
        let command = case
            .open_patient_as("c1150000000000000000000000000001")
            .await;
        let node = case
            .open_patient_as("a1150000000000000000000000000002")
            .await;
        let mut admin = case.admin().await;
        let mut lease = command
            .hold_hub("command", timing(3_000, 2_000, 60_000))
            .await
            .unwrap();
        let fencing = lease.lease().fencing;
        // The second statement of the join that is not a guard: the first
        // looks for a row of the member's own id.
        let mut pause = node.pause("join_member", Point::AfterStatement(2));
        let joining = {
            let (node, new) = (node.clone(), new_member("node-a"));
            tokio::spawn(async move { node.join_member(&new, &rule()).await })
        };
        tokio::time::timeout(Duration::from_secs(30), pause.reached())
            .await
            .expect("the join read the lease");
        // The lease runs out by the server's clock while the join stands
        // between its statements.
        super::until_the_lease_ran_out(&mut admin).await;
        pause.release();
        let joined = joining.await.unwrap().unwrap();
        let renewed = lease.renew().await.map(|lease| lease.fencing);
        match (&joined, &renewed) {
            // The join read a valid lease: refused, and nothing is ended.
            (Joined::Refused(JoinRefused::CommandHolds(_)), Ok(number)) => {
                assert_eq!(*number, fencing);
                assert_eq!(node.members().await.unwrap().len(), 0);
                a_write(&command, "by the command").await.unwrap();
                return;
            }
            // The join read a lease that had run out already: it ended
            // it, and the renewal is lost.
            (Joined::Member(_), Err(StoreError::HeldElsewhere(_))) => {
                assert_eq!(hub_fencing(&mut admin).await, fencing + 1);
                assert!(a_write(&command, "by the command").await.is_err());
                eprintln!("attempt {attempt}: the lease ran out before the join read it");
            }
            other => panic!("a join and a renewal beside it: {other:?}"),
        }
    }
    panic!("in 10 tries no join read the lease while it was valid");
}

/// C115(2): a cleaning and a succession of one member take their locks
/// in one order, the rows of the member's work first. Whichever is held
/// with its locks taken, the other waits for the first of them, and none
/// meets a deadlock.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cleaning_and_a_succession_wait_in_one_order() {
    let Some(case) = case().await else { return };
    let store = case
        .open_patient_as("a1150000000000000000000000000003")
        .await;
    let other = case
        .open_patient_as("b1150000000000000000000000000004")
        .await;
    let mut watcher = case.admin().await;
    let janitor = joined(&other, "janitor").await;
    let as_janitor = other.as_member(&janitor.id);
    let lease = held(&as_janitor, "janitor", &janitor.id).await;
    let owner = fx::user("ada");
    other.insert_user(&owner).await.unwrap();
    for (round, cleaning_first) in [true, false].into_iter().enumerate() {
        // A member that was stopped with a deployment unfinished.
        let name = format!("node-{round}");
        let member = joined(&store, &name).await;
        let mut space = fx::space(&format!("report-{round}"), &owner);
        space.kind = SpaceKind::Job;
        other.insert_space(&space).await.unwrap();
        let files = fx::bundle(&space, "sha256:aaaa");
        other.insert_bundle(&files).await.unwrap();
        let mut deployment = fx::deployment(&files, &owner);
        deployment.node_id = member.id.as_str().to_owned();
        other.lock_space(&deployment).await.unwrap();
        assert!(store.leave_member(&member.id, true).await.unwrap());
        let succeeding = JoinRule {
            succeeds: Some(member.id.clone()),
            ..rule()
        };
        let successor = new_member(&name);
        let cleaning = {
            let (by, id, lease) = (as_janitor.clone(), member.id.clone(), lease.clone());
            async move { by.clean_member(&id, &lease).await }
        };
        let joining = {
            let store = store.clone();
            async move { store.join_member(&successor, &succeeding).await }
        };
        let (cleaned, joined) = if cleaning_first {
            // The cleaning holds its first lock, the deployment's row.
            let mut pause = other.pause("clean_member", Point::AfterGuard);
            let cleaning = tokio::spawn(cleaning);
            tokio::time::timeout(Duration::from_secs(30), pause.reached())
                .await
                .expect("the cleaning took its first lock");
            let joining = tokio::spawn(joining);
            until_waiting_for_a_lock(&mut watcher, &case, 1).await;
            assert!(!joining.is_finished());
            pause.release();
            (cleaning.await.unwrap(), joining.await.unwrap())
        } else {
            // The succession has done everything but its commit.
            let mut pause = store.pause("join_member", Point::BeforeCommit);
            let joining = tokio::spawn(joining);
            tokio::time::timeout(Duration::from_secs(30), pause.reached())
                .await
                .expect("the succession came to its commit");
            let cleaning = tokio::spawn(cleaning);
            until_waiting_for_a_lock(&mut watcher, &case, 1).await;
            assert!(!cleaning.is_finished());
            pause.release();
            (cleaning.await.unwrap(), joining.await.unwrap())
        };
        let (cleaned, joined) = (cleaned.unwrap(), joined.unwrap());
        let ended = stored(&other, &member.id).await;
        assert!(ended.cleaned_at.is_some());
        if cleaning_first {
            assert_eq!(cleaned.map(|report| report.deployments_failed), Some(1));
            assert_eq!(joined, Joined::Refused(JoinRefused::Changed));
            assert_eq!(ended.ended_why, Some(EndedWhy::StoppedRunning));
        } else {
            assert_eq!(cleaned.map(|report| report.deployments_failed), None);
            assert!(matches!(joined, Joined::Member(_)), "{joined:?}");
            assert_eq!(ended.ended_why, Some(EndedWhy::Succeeded));
        }
    }
    for store in [&store, &other] {
        let retried = store.retried();
        assert!(!retried.contains(&"40P01"), "a deadlock: {retried:?}");
    }
}

/// C116(7): the succession locks the running runs it moves `FOR NO KEY
/// UPDATE`. A deployment that records its run holds the run's key
/// shared, through the foreign key of `deployments.run_id`; the
/// succession does not wait for it, so the two cannot wait for each
/// other.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_succession_does_not_wait_for_a_writer_that_shares_a_run_s_key() {
    let Some(case) = case().await else { return };
    let store = case
        .open_patient_as("a1160000000000000000000000000007")
        .await;
    let mut writer = case.admin().await;
    let earlier = joined(&store, "alpha").await;
    let owner = fx::user("ada");
    store.insert_user(&owner).await.unwrap();
    let mut space = fx::space("report", &owner);
    space.kind = SpaceKind::Job;
    store.insert_space(&space).await.unwrap();
    let files = fx::bundle(&space, "sha256:aaaa");
    store.insert_bundle(&files).await.unwrap();
    let mut version = fx::version(&files);
    version.plan = runs::job_plan();
    let version = store.insert_version(&version).await.unwrap();
    let mut running = runs::run(&version, &owner);
    running.node_id = earlier.id.as_str().to_owned();
    store.insert_run(&running).await.unwrap();
    running.state = RunState::Running;
    running.started_at = Some(NOW);
    let running = store.update_run(&running, RunState::Queued).await.unwrap();

    // What the check of the foreign key takes for a deployment that
    // names the run, held open.
    sqlx::query("BEGIN").execute(&mut writer).await.unwrap();
    sqlx::query("SELECT 1 FROM runs WHERE id = $1 FOR KEY SHARE")
        .bind(running.id.to_string())
        .execute(&mut writer)
        .await
        .unwrap();
    let succeeding = JoinRule {
        succeeds: Some(earlier.id.clone()),
        ..rule()
    };
    let successor = new_member("alpha");
    let joined = tokio::time::timeout(
        Duration::from_secs(10),
        store.join_member(&successor, &succeeding),
    )
    .await
    .expect("the succession waits for a writer that only shares the run's key");
    assert!(matches!(joined.unwrap(), Joined::Member(_)));
    sqlx::query("ROLLBACK").execute(&mut writer).await.unwrap();
    // The run is the successor's.
    let moved = store.run(running.id).await.unwrap().unwrap();
    assert_eq!(moved.node_id, successor.id.as_str());
    assert_eq!(moved.state, RunState::Running);
    assert!(!store.retried().contains(&"40P01"));
}

/// A write through a handle of any kind.
async fn any_write(store: &openseat_store::HubStore, name: &str) -> Result<(), StoreError> {
    store
        .acquire_lease(name, "test", 60_000, NOW)
        .await
        .map(|_| ())
}

/// [5.2a2, C96] Across a rejoin: the Hub's services use a handle that
/// follows the member (`HubStore::following`), and a task keeps the
/// handle of its first call (`pin_task`). A task of the earlier member
/// that is held between two writes commits nothing when it is let go,
/// although the handle it was given follows the new member by then;
/// a task that starts after the rejoin writes as the new member.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_task_of_the_earlier_member_commits_nothing_after_a_rejoin() {
    use openseat_store::{HubStore, pin_task};
    let Some(case) = case().await else { return };
    let store = case
        .open_patient_as("a7100000000000000000000000000001")
        .await;
    let other = case
        .open_patient_as("b7100000000000000000000000000002")
        .await;
    let mut admin = case.admin().await;
    let janitor = joined(&other, "janitor").await;
    let lease = held(&other, "janitor", &janitor.id).await;
    let earlier = joined(&store, "alpha").await;
    let (following, follow) = HubStore::following(&HubStore::from(store.as_member(&earlier.id)));

    // A task of the earlier member: one write, then it is held.
    let (go, held_here) = tokio::sync::oneshot::channel::<()>();
    let (first_done, first_seen) = tokio::sync::oneshot::channel::<()>();
    let task = {
        let following = following.clone();
        tokio::spawn(pin_task(async move {
            any_write(&following, "task-first").await.unwrap();
            let _ = first_done.send(());
            let _ = held_here.await;
            any_write(&following, "task-second").await
        }))
    };
    first_seen.await.unwrap();
    assert_eq!(written(&mut admin, "task-first").await, 1);

    // The member is declared gone, and the Hub rejoins as a new member.
    let beat_at = beat_of(&other, &earlier.id).await.unwrap();
    assert!(
        other
            .declare_gone(&earlier.id, beat_at, &lease)
            .await
            .unwrap()
    );
    let later = joined(&store, "alpha").await;
    follow.set(&HubStore::from(store.as_member(&later.id)));

    // A new task writes as the new member.
    let fresh = following.clone();
    tokio::spawn(pin_task(async move { any_write(&fresh, "new-task").await }))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(written(&mut admin, "new-task").await, 1);
    // Outside a task's scope the handle follows as well.
    any_write(&following, "service").await.unwrap();

    // The task of the earlier member is let go: it commits nothing.
    go.send(()).unwrap();
    let answer = task.await.unwrap();
    unavailable(answer);
    assert_eq!(written(&mut admin, "task-second").await, 0);
}

/// [5.2a2, C5] Work "under" a lease: every writing transaction made in
/// `under_lease` is checked against the named lease, and commits nothing
/// once the lease has passed to another member.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn work_under_a_lease_commits_nothing_once_the_lease_has_passed() {
    use openseat_store::{HubStore, under_lease};
    let Some(case) = case().await else { return };
    let store = case
        .open_patient_as("a7200000000000000000000000000001")
        .await;
    let mut admin = case.admin().await;
    let alpha = joined(&store, "alpha").await;
    let beta = joined(&store, "beta").await;
    let handle = HubStore::from(store.as_member(&alpha.id));
    let lease = held(&store, "scheduler", &alpha.id).await;
    under_lease(&lease, any_write(&handle, "under-first"))
        .await
        .unwrap();
    assert_eq!(written(&mut admin, "under-first").await, 1);
    // The holder gives the lease up, and another member takes it.
    store.drop_lease(&lease).await.unwrap();
    let _taken = held(&store, "scheduler", &beta.id).await;
    let answer = under_lease(&lease, any_write(&handle, "under-second")).await;
    unavailable(answer);
    assert_eq!(written(&mut admin, "under-second").await, 0);
    // Outside the scope the member still writes.
    any_write(&handle, "outside").await.unwrap();
}

/// A member that is cleaned with its ending has one time in `ended_at`
/// and `cleaned_at`: the statement reads the server's clock once. With
/// two readings the two differed by a millisecond now and then; here 300
/// leaves and 300 successions, each of which would show it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_ending_that_cleans_stores_one_time() {
    let Some(case) = case().await else { return };
    let store = case.open().await;
    let mut earlier = joined(&store, "node").await;
    for round in 0..300 {
        let leaving = joined(&store, &format!("leaving-{round}")).await;
        assert!(store.leave_member(&leaving.id, false).await.unwrap());
        let left = stored(&store, &leaving.id).await;
        assert!(left.ended_at.is_some());
        assert_eq!(left.cleaned_at, left.ended_at, "round {round}: a leave");
        let succeeding = JoinRule {
            succeeds: Some(earlier.id.clone()),
            ..rule()
        };
        let Joined::Member(next) = store
            .join_member(&new_member("node"), &succeeding)
            .await
            .unwrap()
        else {
            panic!("round {round}: the succession was refused");
        };
        let ended = stored(&store, &earlier.id).await;
        assert!(ended.ended_at.is_some());
        assert_eq!(
            ended.cleaned_at, ended.ended_at,
            "round {round}: a succession"
        );
        earlier = *next;
    }
}

// ---------------------------------------------------------------------
// A drain and what reads the member's state (stage 5, piece 5.2e1).

/// Two members that are active: the first needs no witness.
async fn two_active(store: &PgStore, tag: &str) -> (Member, Member) {
    let first = joined(store, &format!("first-{tag}")).await;
    assert_eq!(
        store.activate_member(&first.id).await.unwrap(),
        MemberActivated::Yes
    );
    let second = joined(store, &format!("second-{tag}")).await;
    store
        .confirm_several_nodes(openseat_types::id::UserId::new())
        .await
        .unwrap();
    assert!(store.witness_member(&second.id, &first.id).await.unwrap());
    assert_eq!(
        store.activate_member(&second.id).await.unwrap(),
        MemberActivated::Yes
    );
    (first, second)
}

/// M-a: a take of a lease reads the member's state and holds the member's
/// lock, shared, to its commit. A drain that comes between the read and
/// the commit waits for it, so that it cannot commit under a take that
/// read the member as active; the next take reads the drain.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_drain_waits_for_a_take_of_a_lease_that_read_the_member_as_active() {
    let Some(case) = case().await else { return };
    for method in ["hold_lease", "renew_lease"] {
        let store = case
            .open_patient_as(&format!(
                "a113000000000000000000000000{}",
                &random_hex()[..4]
            ))
            .await;
        let other = case
            .open_patient_as(&format!(
                "b113000000000000000000000000{}",
                &random_hex()[..4]
            ))
            .await;
        let mut watcher = case.admin().await;
        let (alpha, _beta) = two_active(&store, method).await;
        let ttl = Duration::from_secs(60);
        if method == "renew_lease" {
            held(&store, "janitor", &alpha.id).await;
        }
        let mut pause = store.pause(method, Point::BeforeCommit);
        let taking = {
            let (store, node) = (store.clone(), alpha.id.clone());
            tokio::spawn(async move {
                if method == "hold_lease" {
                    store
                        .hold_lease("janitor", &node, ttl)
                        .await
                        .map(|leased| matches!(leased, Leased::Held(_)))
                } else {
                    store
                        .renew_lease("janitor", &node, ttl)
                        .await
                        .map(|h| h.is_some())
                }
            })
        };
        tokio::time::timeout(Duration::from_secs(30), pause.reached())
            .await
            .expect("the take came to its commit");
        let draining = {
            let (other, node) = (other.clone(), alpha.id.clone());
            tokio::spawn(async move { other.drain_member(&node, None).await })
        };
        until_waiting_for_a_lock(&mut watcher, &case, 1).await;
        assert_eq!(stored(&store, &alpha.id).await.state, MemberState::Active);
        pause.release();
        assert!(taking.await.unwrap().unwrap(), "{method}");
        assert!(draining.await.unwrap().unwrap(), "{method}");
        assert_eq!(stored(&store, &alpha.id).await.state, MemberState::Draining);
        // The next take reads the drain.
        let again = if method == "hold_lease" {
            matches!(
                store.hold_lease("janitor", &alpha.id, ttl).await.unwrap(),
                Leased::Held(_)
            )
        } else {
            store
                .renew_lease("janitor", &alpha.id, ttl)
                .await
                .unwrap()
                .is_some()
        };
        assert!(!again, "{method}");
        // The members go, for the next round.
        assert!(store.leave_member(&alpha.id, false).await.unwrap());
        assert!(store.leave_member(&_beta.id, false).await.unwrap());
        let retried = store.retried();
        assert!(!retried.contains(&"40P01"), "a deadlock: {retried:?}");
    }
}

/// [5.2e1, M3] A take that froze after it took the member's lock does not
/// hold the member's own declaration up for the long idle limit: the lock
/// is taken after the 2 s limit is set, and the server ends the frozen
/// transaction.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_frozen_take_does_not_hold_up_the_declaration_of_its_member() {
    let Some(case) = case().await else { return };
    let store = case
        .open_patient_as("a1130000000000000000000000000051")
        .await;
    let other = case
        .open_patient_as("b1130000000000000000000000000052")
        .await;
    let (alpha, beta) = two_active(&store, "frozen").await;
    let janitor = held(&other, "janitor", &beta.id).await;
    let beat_at = beat_of(&other, &alpha.id).await.unwrap();
    let mut pause = store.stall("hold_lease", Point::BeforeCommit);
    let taking = {
        let (store, node) = (store.clone(), alpha.id.clone());
        tokio::spawn(async move {
            store
                .hold_lease("frozen", &node, Duration::from_secs(60))
                .await
        })
    };
    tokio::time::timeout(Duration::from_secs(30), pause.reached())
        .await
        .expect("the take came to its commit");
    let started = Instant::now();
    let declared = tokio::time::timeout(
        Duration::from_secs(20),
        other.declare_gone(&alpha.id, beat_at, &janitor),
    )
    .await
    .expect("the declaration is not held up for the long limit")
    .unwrap();
    assert!(declared);
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(stored(&other, &alpha.id).await.state, MemberState::Gone);
    pause.release();
    assert!(
        !matches!(taking.await.unwrap(), Ok(Leased::Held(_))),
        "the frozen take commits nothing"
    );
    assert!(other.leave_member(&beta.id, false).await.unwrap());
}

/// M-d: of two drains of the only two active members, at once, one
/// commits and the other is refused: they take the schema's guard, one
/// after the other.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_drains_of_the_only_two_active_members_do_not_both_commit() {
    let Some(case) = case().await else { return };
    let store = case
        .open_patient_as("a1130000000000000000000000000041")
        .await;
    let other = case
        .open_patient_as("b1130000000000000000000000000042")
        .await;
    let mut watcher = case.admin().await;
    let (alpha, beta) = two_active(&store, "race").await;
    let mut pause = store.pause("drain_member", Point::BeforeCommit);
    let first = {
        let (store, node) = (store.clone(), alpha.id.clone());
        tokio::spawn(async move { store.drain_member(&node, None).await })
    };
    tokio::time::timeout(Duration::from_secs(30), pause.reached())
        .await
        .expect("the drain came to its commit");
    let second = {
        let (other, node) = (other.clone(), beta.id.clone());
        tokio::spawn(async move { other.drain_member(&node, None).await })
    };
    // The second waits for the schema's guard.
    until_waiting_for_a_lock(&mut watcher, &case, 1).await;
    pause.release();
    let answers = [
        first.await.unwrap().unwrap(),
        second.await.unwrap().unwrap(),
    ];
    assert_eq!(answers, [true, false]);
    assert_eq!(stored(&store, &alpha.id).await.state, MemberState::Draining);
    assert_eq!(stored(&store, &beta.id).await.state, MemberState::Active);
}
