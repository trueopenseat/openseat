//! The members of a cluster, their leases, the succession and the
//! janitor's act (stage 5, piece 5.2a1).
//!
//! The cases at the top hold on every database. Those under "Several
//! members" need two members that are not ended at once, which only a
//! database that several Hubs use can have; the case under "One Hub on
//! its database" says what a database of one Hub does in their place.

use super::runs::{job_plan, run};
use super::{T0, bundle, deployment, space, user, version};
use crate::model::EndedDeployment;
use crate::model::{
    Beaten, DeploymentState, EndedWhy, HostMark, JoinRefused, JoinRule, Joined, LeaseHeld, Leased,
    Member, MemberActivated, MemberState, NewMember, NodeId, Release, Run, SpaceKind,
};
use crate::repo::{Store, StoreError};
use openseat_types::api::runs::RunState;
use openseat_types::id::UserId;
use openseat_types::{ErrorCode, Fault};
use std::collections::BTreeMap;
use std::time::Duration;

/// A day, in ms: how long an ended row is kept.
const DAY: i64 = 24 * 60 * 60 * 1000;

/// A member to join as, with the serial 7.
pub fn new_member(name: &str) -> NewMember {
    NewMember {
        id: NodeId::new(),
        name: name.to_owned(),
        release: Release {
            text: "1.7.0".to_owned(),
            serial: 7,
        },
        platform: "linux-x86_64".to_owned(),
        fingerprints: BTreeMap::from([
            ("definitions".to_owned(), "sha256:aaaa".to_owned()),
            ("settings".to_owned(), "sha256:bbbb".to_owned()),
        ]),
        host: HostMark {
            boot_id: "6f1c9a52-0d0b-4f0e-9c1d-0a4b8a2f6f10".to_owned(),
            lock_dev: 64_769,
            lock_ino: 1_310_723,
            pid: 4711,
            process_started: 123_456_789,
        },
        proof: "sha256:cccc".to_owned(),
    }
}

/// The rule of a node that joins beside others, with a node timeout of
/// 30 s.
pub fn rule() -> JoinRule {
    JoinRule {
        node_timeout: Duration::from_secs(30),
        succeeds: None,
    }
}

/// Joins as a new member named `name`.
pub async fn joined<S: Store>(store: &S, name: &str) -> Member {
    match store.join_member(&new_member(name), &rule()).await.unwrap() {
        Joined::Member(member) => *member,
        Joined::Refused(why) => panic!("the join of `{name}` was refused: {why:?}"),
    }
}

/// Records the confirmation of C98, which the second member of an
/// installation waits for.
pub async fn confirmed<S: Store>(store: &S) {
    store.confirm_several_nodes(UserId::new()).await.unwrap();
}

async fn stored<S: Store>(store: &S, id: &NodeId) -> Member {
    store.member(id).await.unwrap().expect("the member's row")
}

async fn beat_of<S: Store>(store: &S, id: &NodeId) -> Option<i64> {
    store
        .members()
        .await
        .unwrap()
        .into_iter()
        .find(|(member, _)| member.id == *id)
        .and_then(|(_, beat)| beat.map(|beat| beat.beat_at))
}

async fn lease<S: Store>(store: &S, name: &str, node: &NodeId) -> LeaseHeld {
    match store
        .hold_lease(name, node, Duration::from_secs(60))
        .await
        .unwrap()
    {
        Leased::Held(held) => held,
        other => panic!("the lease `{name}` was not given: {other:?}"),
    }
}

/// Lets the clock that times the rows go on by at least a millisecond.
async fn a_moment() {
    tokio::time::sleep(Duration::from_millis(5)).await;
}

/// What a member leaves in other tables: a job space with a version, and
/// who owns it.
struct World {
    ada: crate::model::User,
    one: crate::model::Version,
}

async fn world<S: Store>(store: &S, name: &str) -> World {
    let ada = match store.user_by_name("ada").await.unwrap() {
        Some(ada) => ada,
        None => {
            let ada = user("ada");
            store.insert_user(&ada).await.unwrap();
            ada
        }
    };
    let mut report = space(name, &ada);
    report.kind = SpaceKind::Job;
    report.content_type = "quarto".to_owned();
    store.insert_space(&report).await.unwrap();
    let files = bundle(&report, "sha256:aaaa");
    store.insert_bundle(&files).await.unwrap();
    let mut one = version(&files);
    one.plan = job_plan();
    let one = store.insert_version(&one).await.unwrap();
    World { ada, one }
}

/// A run of `w` that names the member `node`, queued or running.
async fn run_of<S: Store>(store: &S, w: &World, node: &NodeId, running: bool) -> Run {
    let mut row = run(&w.one, &w.ada);
    row.node_id = node.as_str().to_owned();
    store.insert_run(&row).await.unwrap();
    if !running {
        return row;
    }
    row.state = RunState::Running;
    row.started_at = Some(T0 + 1);
    store.update_run(&row, RunState::Queued).await.unwrap()
}

/// An unfinished deployment in the space of `w` that names `node`.
async fn deployment_of<S: Store>(store: &S, w: &World, node: &NodeId) -> crate::model::Deployment {
    let files = store
        .bundle(w.one.bundle_id)
        .await
        .unwrap()
        .expect("the bundle");
    let mut row = deployment(&files, &w.ada);
    row.node_id = node.as_str().to_owned();
    store.lock_space(&row).await.unwrap();
    row
}

// ---------------------------------------------------------------------
// On every database.

/// [5.2a3, C118(4)] A cleaning answers the deployments it failed with
/// `deploy.interrupted`, in the order of their ids, so that the Hub can
/// write what else an interrupted deployment gets; a deployment whose
/// version it found active is not among them. A cleaning that finds
/// nothing to clean answers `None`.
pub async fn a_cleaning_names_the_deployments_it_failed<S: Store>(store: &S) {
    a_cleaning_names_the_deployments_it_failed_with(store, async |_| {}).await;
}

/// As [`a_cleaning_names_the_deployments_it_failed`]. `revive` makes the
/// member it is given not ended again, on a database where a join ends
/// every other member (SQLite); elsewhere it does nothing.
pub async fn a_cleaning_names_the_deployments_it_failed_with<S: Store>(
    store: &S,
    revive: impl AsyncFnOnce(&NodeId),
) {
    let alpha = joined(store, "alpha").await;
    store.activate_member(&alpha.id).await.unwrap();
    let beta = joined(store, "beta").await;
    let first = world(store, "first").await;
    let second = world(store, "second").await;
    let mut failed = vec![
        deployment_of(store, &second, &beta.id).await.id,
        deployment_of(store, &first, &beta.id).await.id,
    ];
    failed.sort();
    // Left while its deployments were under way: to be cleaned once its
    // last heartbeat is older than the node timeout.
    assert!(store.leave_member(&beta.id, true).await.unwrap());
    revive(&alpha.id).await;
    let janitor = lease(store, "janitor", &alpha.id).await;
    a_moment().await;
    assert_eq!(
        store.uncleaned_members(Duration::ZERO).await.unwrap(),
        vec![beta.id.clone()]
    );
    let report = store
        .clean_member(&beta.id, &janitor)
        .await
        .unwrap()
        .expect("the member is cleaned");
    assert_eq!(report.deployments, failed);
    assert_eq!(report.deployments_failed, 2);
    for id in &failed {
        let row = store.deployment(*id).await.unwrap().unwrap();
        assert_eq!(row.state, DeploymentState::Failed);
        assert_eq!(row.error_code, Some(ErrorCode::DeployInterrupted));
    }
    assert_eq!(store.clean_member(&beta.id, &janitor).await.unwrap(), None);
    // [C125(2)] What the cleaning failed is read again by the member's
    // id, by any node and at any later time; a deployment of another
    // member, and one that ended otherwise, is not among them.
    let third = world(store, "third").await;
    let fourth = world(store, "fourth").await;
    let of_alpha = deployment_of(store, &third, &alpha.id).await;
    let mut succeeded = deployment_of(store, &fourth, &alpha.id).await;
    let succeeded_from = succeeded.state;
    succeeded.state = DeploymentState::Succeeded;
    succeeded.finished_at = Some(succeeded.updated_at);
    store
        .update_deployment(&succeeded, succeeded_from)
        .await
        .unwrap();
    let owed: Vec<_> = store
        .interrupted_deployments_of(&beta.id)
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.id)
        .collect();
    assert_eq!(owed, failed);
    assert_eq!(
        store.interrupted_deployments_of(&alpha.id).await.unwrap(),
        vec![]
    );
    let mut cut = of_alpha.clone();
    cut.state = DeploymentState::Failed;
    cut.error_code = Some(ErrorCode::DeployInterrupted);
    cut.fault = Some(Fault::Hub);
    cut.finished_at = Some(cut.updated_at);
    store.update_deployment(&cut, of_alpha.state).await.unwrap();
    let owed = store.interrupted_deployments_of(&alpha.id).await.unwrap();
    assert_eq!(owed.len(), 1);
    assert_eq!(owed[0].id, of_alpha.id);
}

/// [6.3-A, C34] A member that is cleaned leaves its pods to the cleaner:
/// each open row of an instance, a build or a maintenance pod that names
/// it is the holder of the janitor's lease's now, with the epoch it had
/// (the new holder takes it above that epoch at its first use, C32). A
/// run's row stays: a run passes with its own row (`runs.node_id`). A
/// closed row, and a row of another member, is not changed.
pub async fn a_cleaned_member_s_pods_are_its_cleaners<S: Store>(store: &S) {
    a_cleaned_member_s_pods_are_its_cleaners_with(store, async |_| {}).await;
}

/// As [`a_cleaned_member_s_pods_are_its_cleaners`]. `revive` makes the
/// member it is given not ended again, on a database where a join ends
/// every other member (SQLite); elsewhere it does nothing.
pub async fn a_cleaned_member_s_pods_are_its_cleaners_with<S: Store>(
    store: &S,
    revive: impl AsyncFnOnce(&NodeId),
) {
    use crate::model::{RemoteChange, RemoteKind};
    let alpha = joined(store, "alpha").await;
    store.activate_member(&alpha.id).await.unwrap();
    let beta = joined(store, "beta").await;
    let row = |kind: RemoteKind, member: &NodeId, epoch: i64| {
        let mut row = super::remote::instance(member.as_str(), epoch);
        row.kind = kind;
        row
    };
    let instance = row(RemoteKind::Instance, &beta.id, 7);
    let build = row(RemoteKind::Build, &beta.id, 7);
    let maintenance = row(RemoteKind::Maintenance, &beta.id, 8);
    let run = row(RemoteKind::Run, &beta.id, 7);
    let closed = row(RemoteKind::Instance, &beta.id, 7);
    let own = row(RemoteKind::Instance, &alpha.id, 9);
    // Two rows a later member of beta's node races the cleaning for: it
    // takes the first before the cleaning, the second after.
    let before = row(RemoteKind::Instance, &beta.id, 7);
    let after = row(RemoteKind::Instance, &beta.id, 7);
    for r in [
        &instance,
        &build,
        &maintenance,
        &run,
        &closed,
        &own,
        &before,
        &after,
    ] {
        assert!(store.insert_remote_instance(r).await.unwrap());
    }
    let close = RemoteChange::Closed {
        reason: "stopped".to_owned(),
        detail: None,
        at: T0 + 1,
        exit_code: None,
        exit_reason: None,
    };
    assert!(
        store
            .change_remote_instance(&closed.id, beta.id.as_str(), 7, &close)
            .await
            .unwrap()
    );
    assert!(store.leave_member(&beta.id, true).await.unwrap());
    let successor = "beta-next";
    let taken = store
        .take_remote_instance(
            &before.id,
            (beta.id.as_str(), 7),
            successor,
            &before.owner_name,
            8,
        )
        .await
        .unwrap();
    assert!(
        taken.is_some(),
        "the successor takes it before the cleaning"
    );
    revive(&alpha.id).await;
    let janitor = lease(store, "janitor", &alpha.id).await;
    a_moment().await;
    let report = store
        .clean_member(&beta.id, &janitor)
        .await
        .unwrap()
        .expect("the member is cleaned");
    // The rows it gave, so that the cleaner adopts those and no other.
    let mut given = vec![
        instance.id.clone(),
        build.id.clone(),
        maintenance.id.clone(),
        after.id.clone(),
    ];
    given.sort();
    let mut told = report.given.clone();
    told.sort();
    assert_eq!(told, given);
    // The successor's take after the cleaning names the holder it read,
    // which is no longer the row's: nothing is taken.
    assert!(
        store
            .take_remote_instance(
                &after.id,
                (beta.id.as_str(), 7),
                successor,
                &after.owner_name,
                8
            )
            .await
            .unwrap()
            .is_none(),
        "a take after the cleaning finds the row the cleaner's"
    );
    let holder = async |r: &crate::model::RemoteInstance| {
        let stored = store.remote_instance(&r.id).await.unwrap().unwrap();
        (stored.member_id, stored.owner_name, stored.owner_epoch)
    };
    // Each is the cleaner's under the cleaner's node name, so that a later
    // member of that node takes it too if the cleaner goes before it took
    // it; the epoch is kept.
    for (r, epoch) in [(&instance, 7), (&build, 7), (&maintenance, 8)] {
        assert_eq!(
            holder(r).await,
            (alpha.id.as_str().to_owned(), alpha.name.clone(), epoch),
            "{:?} is the cleaner's",
            r.kind
        );
    }
    let kept = |r: &crate::model::RemoteInstance, member: &NodeId, epoch: i64| {
        (member.as_str().to_owned(), r.owner_name.clone(), epoch)
    };
    assert_eq!(holder(&run).await, kept(&run, &beta.id, 7));
    assert_eq!(holder(&closed).await, kept(&closed, &beta.id, 7));
    assert_eq!(holder(&own).await, kept(&own, &alpha.id, 9));
    assert_eq!(
        holder(&before).await,
        (successor.to_owned(), before.owner_name.clone(), 8),
        "the cleaning leaves what the successor took"
    );
    assert_eq!(
        holder(&after).await,
        (alpha.id.as_str().to_owned(), alpha.name.clone(), 7)
    );
}

/// One member, from its join to its orderly stop.
pub async fn one_member_from_join_to_leave<S: Store>(store: &S) {
    assert!(store.members().await.unwrap().is_empty());
    let before = store.database_now().await.unwrap();
    let new = new_member("alpha");
    let Joined::Member(member) = store.join_member(&new, &rule()).await.unwrap() else {
        panic!("the first member joins");
    };
    let after = store.database_now().await.unwrap();
    assert_eq!(member.id, new.id);
    assert_eq!(member.name, "alpha");
    assert_eq!(member.release, new.release);
    assert_eq!(member.platform, new.platform);
    assert_eq!(member.fingerprints, new.fingerprints);
    assert_eq!(member.host, new.host);
    assert_eq!(member.proof, new.proof);
    assert_eq!(member.state, MemberState::Joining);
    assert!((before..=after).contains(&member.created_at));
    assert_eq!(member.seen_by, None);
    assert_eq!(member.ended_at, None);
    assert_eq!(member.ended_why, None);
    assert_eq!(member.cleaned_at, None);
    assert_eq!(stored(store, &new.id).await, *member);
    // A join sent again finds its own row, and makes no second one.
    assert_eq!(
        store.join_member(&new, &rule()).await.unwrap(),
        Joined::Member(member.clone())
    );
    assert_eq!(store.members().await.unwrap().len(), 1);
    let named = store.members_named("alpha").await.unwrap();
    assert_eq!(named.len(), 1);
    assert_eq!(named[0].0, *member);
    assert!(store.members_named("beta").await.unwrap().is_empty());
    assert_eq!(
        store.unseen_members().await.unwrap(),
        vec![(*member).clone()]
    );

    // The first member has nobody to ask: it becomes active unseen.
    assert_eq!(
        store.activate_member(&new.id).await.unwrap(),
        MemberActivated::Yes
    );
    assert_eq!(stored(store, &new.id).await.state, MemberState::Active);
    assert_eq!(
        store.activate_member(&new.id).await.unwrap(),
        MemberActivated::Yes
    );
    assert!(store.unseen_members().await.unwrap().is_empty());

    // The heartbeat says the state and the database's time.
    let before = store.database_now().await.unwrap();
    let Beaten::Is(state, at) = store.beat(&new.id, Some("published")).await.unwrap() else {
        panic!("a member that is not ended beats");
    };
    let after = store.database_now().await.unwrap();
    assert_eq!(state, MemberState::Active);
    assert!((before..=after).contains(&at));
    let (_, beat) = store.members().await.unwrap().remove(0);
    let beat = beat.expect("the heartbeat's row");
    assert_eq!(beat.node_id, new.id);
    assert_eq!(beat.beat_at, at);
    assert_eq!(beat.published.as_deref(), Some("published"));
    // A heartbeat that publishes nothing keeps what was published.
    store.beat(&new.id, None).await.unwrap();
    let (_, beat) = store.members().await.unwrap().remove(0);
    assert_eq!(beat.unwrap().published.as_deref(), Some("published"));

    // The orderly stop, with nothing running.
    assert!(store.leave_member(&new.id, false).await.unwrap());
    let left = stored(store, &new.id).await;
    assert_eq!(left.state, MemberState::Left);
    assert_eq!(left.ended_why, Some(EndedWhy::Stopped));
    assert!(left.ended_at.is_some());
    assert!(left.last_beat_at.is_some(), "the last heartbeat is kept");
    assert_eq!(left.cleaned_at, left.ended_at, "nothing is left to clean");
    assert_eq!(beat_of(store, &new.id).await, None, "the beat row is gone");
    // Ended is for ever.
    assert!(!store.leave_member(&new.id, false).await.unwrap());
    assert!(!store.leave_member(&new.id, true).await.unwrap());
    assert_eq!(store.beat(&new.id, None).await.unwrap(), Beaten::Gone);
    assert_eq!(
        store.activate_member(&new.id).await.unwrap(),
        MemberActivated::Ended
    );
    assert!(!store.drain_member(&new.id, None).await.unwrap());
    assert_eq!(
        store.join_member(&new, &rule()).await.unwrap(),
        Joined::Refused(JoinRefused::Changed)
    );
    assert_eq!(stored(store, &new.id).await, left);
    // A member that does not exist.
    let nobody = NodeId::new();
    assert_eq!(store.member(&nobody).await.unwrap(), None);
    assert_eq!(store.beat(&nobody, None).await.unwrap(), Beaten::Gone);
    assert_eq!(
        store.activate_member(&nobody).await.unwrap(),
        MemberActivated::Ended
    );
    assert!(!store.leave_member(&nobody, true).await.unwrap());
}

/// What a member says of its likeness is recorded after its join, while
/// its row is not ended; an ended row, and a row that is not there, are
/// left as they are.
pub async fn fingerprints_are_recorded_after_the_join<S: Store>(store: &S) {
    let Joined::Member(member) = store
        .join_member(&new_member("alpha"), &rule())
        .await
        .unwrap()
    else {
        panic!("the first member joins");
    };
    let found = BTreeMap::from([("data_dir".to_owned(), "sha256:dddd".to_owned())]);
    assert!(
        store
            .record_member_fingerprints(&member.id, &found)
            .await
            .unwrap()
    );
    assert_eq!(stored(store, &member.id).await.fingerprints, found);
    // Again, with other values: the last ones are kept.
    let again = BTreeMap::from([("data_dir".to_owned(), "sha256:eeee".to_owned())]);
    assert!(
        store
            .record_member_fingerprints(&member.id, &again)
            .await
            .unwrap()
    );
    assert_eq!(stored(store, &member.id).await.fingerprints, again);
    // A row that is ended keeps what it had.
    assert!(store.leave_member(&member.id, false).await.unwrap());
    assert!(
        !store
            .record_member_fingerprints(&member.id, &found)
            .await
            .unwrap()
    );
    assert_eq!(stored(store, &member.id).await.fingerprints, again);
    // A member that does not exist.
    assert!(
        !store
            .record_member_fingerprints(&NodeId::new(), &found)
            .await
            .unwrap()
    );
}

/// A host mark whose numbers are above the largest signed integer is
/// stored and read back equal.
pub async fn a_host_mark_above_the_signed_range<S: Store>(store: &S) {
    let mut new = new_member("alpha");
    new.host = HostMark {
        boot_id: "b".repeat(36),
        lock_dev: u64::MAX,
        lock_ino: u64::MAX - 1,
        pid: u32::MAX,
        process_started: (1 << 63) + 17,
    };
    new.release.serial = u32::MAX;
    let Joined::Member(member) = store.join_member(&new, &rule()).await.unwrap() else {
        panic!("the member joins");
    };
    assert_eq!(member.host, new.host);
    assert_eq!(stored(store, &new.id).await.host, new.host);
    assert_eq!(stored(store, &new.id).await.release, new.release);
    let (listed, _) = store.members().await.unwrap().remove(0);
    assert_eq!(listed.host, new.host);
}

/// C113(4): a member's name and a lease's name have a bound, the same on
/// both databases; a wait longer than the store counts with is taken as
/// the longest.
pub async fn names_have_a_bound<S: Store>(store: &S) {
    let longest = "n".repeat(openseat_types::text::MAX_INDEXED_BYTES);
    let alpha = joined(store, &longest).await;
    assert_eq!(stored(store, &alpha.id).await.name, longest);
    for name in [String::new(), "a\0b".to_owned(), format!("{longest}n")] {
        assert!(
            matches!(
                store.join_member(&new_member(&name), &rule()).await,
                Err(StoreError::Invalid(_))
            ),
            "a name of {} bytes",
            name.len()
        );
        assert!(
            matches!(
                store
                    .hold_lease(&name, &alpha.id, Duration::from_secs(60))
                    .await,
                Err(StoreError::Invalid(_))
            ),
            "a lease's name of {} bytes",
            name.len()
        );
    }
    let mut no_id = new_member("beta");
    no_id.id = NodeId(String::new());
    assert!(matches!(
        store.join_member(&no_id, &rule()).await,
        Err(StoreError::Invalid(_))
    ));
    assert_eq!(store.members().await.unwrap().len(), 1);
    let Leased::Held(lease) = store
        .hold_lease(&longest, &alpha.id, Duration::from_millis(u64::MAX))
        .await
        .unwrap()
    else {
        panic!("the lease is free");
    };
    assert_eq!(lease.name, longest);
    assert_eq!(
        store
            .hold_lease(&longest, &alpha.id, Duration::from_secs(60))
            .await
            .unwrap(),
        Leased::Held(lease)
    );
}

/// `drain_member`, and `leave_member` in its two forms, on a database
/// that has one member: no check is made there that another is active.
pub async fn draining_and_leaving<S: Store>(store: &S) {
    draining_and_leaving_with(store, false).await;
}

/// The same among several members: the member that drains is not the last
/// that is active (5.2e1).
pub async fn draining_and_leaving_among_members<S: Store>(store: &S) {
    draining_and_leaving_with(store, true).await;
}

async fn draining_and_leaving_with<S: Store>(store: &S, others: bool) {
    let alpha = joined(store, "alpha").await;
    // Only an active member drains.
    assert!(!store.drain_member(&alpha.id, Some(T0)).await.unwrap());
    assert_eq!(stored(store, &alpha.id).await.state, MemberState::Joining);
    store.activate_member(&alpha.id).await.unwrap();
    if others {
        let witness = joined(store, "witness").await;
        confirmed(store).await;
        assert!(store.witness_member(&witness.id, &alpha.id).await.unwrap());
        assert_eq!(
            store.activate_member(&witness.id).await.unwrap(),
            MemberActivated::Yes
        );
    }
    assert!(store.drain_member(&alpha.id, Some(T0 + 9)).await.unwrap());
    let draining = stored(store, &alpha.id).await;
    assert_eq!(draining.state, MemberState::Draining);
    assert_eq!(draining.drain_deadline, Some(T0 + 9));
    assert!(!store.drain_member(&alpha.id, Some(T0 + 99)).await.unwrap());
    assert_eq!(stored(store, &alpha.id).await, draining);
    assert_eq!(
        store.activate_member(&alpha.id).await.unwrap(),
        MemberActivated::Draining(Some(T0 + 9))
    );
    assert_eq!(stored(store, &alpha.id).await.state, MemberState::Draining);
    assert_eq!(
        store.beat(&alpha.id, None).await.unwrap(),
        Beaten::Is(
            MemberState::Draining,
            beat_of(store, &alpha.id).await.unwrap()
        )
    );

    // While a run that is going names the member it does not leave as
    // stopped.
    let w = world(store, "report").await;
    let queued = run_of(store, &w, &alpha.id, false).await;
    run_of(store, &w, &alpha.id, true).await;
    assert!(!store.leave_member(&alpha.id, false).await.unwrap());
    assert_eq!(stored(store, &alpha.id).await.state, MemberState::Draining);
    assert!(beat_of(store, &alpha.id).await.is_some());
    // With something running it leaves as `stopped_running`, and is not
    // cleaned.
    assert!(store.leave_member(&alpha.id, true).await.unwrap());
    let left = stored(store, &alpha.id).await;
    assert_eq!(left.state, MemberState::Left);
    assert_eq!(left.ended_why, Some(EndedWhy::StoppedRunning));
    assert_eq!(left.cleaned_at, None);
    assert!(left.last_beat_at.is_some());
    assert_eq!(beat_of(store, &alpha.id).await, None);
    assert_eq!(
        store.run(queued.id).await.unwrap().unwrap().node_id,
        alpha.id.as_str(),
        "leaving touches no other table"
    );
    // It is to be cleaned only once its last heartbeat is older than the
    // node timeout.
    a_moment().await;
    assert!(
        store
            .uncleaned_members(Duration::from_secs(3600))
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store.uncleaned_members(Duration::ZERO).await.unwrap(),
        vec![alpha.id.clone()]
    );

    // A deployment keeps a member from leaving as stopped too.
    let beta = joined(store, "beta").await;
    let other = world(store, "other").await;
    deployment_of(store, &other, &beta.id).await;
    assert!(!store.leave_member(&beta.id, false).await.unwrap());
    assert_eq!(stored(store, &beta.id).await.state, MemberState::Joining);

    // A run that waits is not left running: any node starts it, and the
    // member it names leaves as stopped (C124(5)).
    assert!(store.leave_member(&beta.id, true).await.unwrap());
    let gamma = joined(store, "gamma").await;
    let third = world(store, "third").await;
    let waits = run_of(store, &third, &gamma.id, false).await;
    assert!(store.leave_member(&gamma.id, false).await.unwrap());
    let left = stored(store, &gamma.id).await;
    assert_eq!(left.ended_why, Some(EndedWhy::Stopped));
    assert_eq!(
        store.run(waits.id).await.unwrap().unwrap().state,
        RunState::Queued
    );
}

/// [5.2e1, M-d] The last member that is active is not drained; one that
/// is not the last is, and then the other is the last.
pub async fn the_last_active_member_is_not_drained<S: Store>(store: &S) {
    let alpha = joined(store, "alpha").await;
    store.activate_member(&alpha.id).await.unwrap();
    assert!(!store.drain_member(&alpha.id, None).await.unwrap());
    assert_eq!(stored(store, &alpha.id).await.state, MemberState::Active);
    let beta = joined(store, "beta").await;
    // A member that waits to be active is not one that works.
    assert!(!store.drain_member(&alpha.id, None).await.unwrap());
    confirmed(store).await;
    assert!(store.witness_member(&beta.id, &alpha.id).await.unwrap());
    store.activate_member(&beta.id).await.unwrap();
    assert!(store.drain_member(&alpha.id, Some(T0)).await.unwrap());
    assert!(!store.drain_member(&beta.id, None).await.unwrap());
    assert_eq!(stored(store, &beta.id).await.state, MemberState::Active);
    let drained = stored(store, &alpha.id).await;
    assert_eq!(drained.state, MemberState::Draining);
    assert!(drained.drained_at.is_some());
    assert_eq!(stored(store, &beta.id).await.drained_at, None);
}

/// [5.2e1, M-b] A node whose member was draining and was declared gone
/// comes back draining, with the deadline it had, in the one write that
/// activates it. One that left in an orderly way starts again as a new
/// member.
pub async fn a_node_declared_gone_while_draining_comes_back_draining<S: Store>(store: &S) {
    let alpha = joined(store, "alpha").await;
    store.activate_member(&alpha.id).await.unwrap();
    let beta = joined(store, "beta").await;
    confirmed(store).await;
    assert!(store.witness_member(&beta.id, &alpha.id).await.unwrap());
    assert_eq!(
        store.activate_member(&beta.id).await.unwrap(),
        MemberActivated::Yes
    );
    assert!(store.drain_member(&beta.id, Some(T0 + 9)).await.unwrap());
    let drained = stored(store, &beta.id).await;
    let drained_at = drained.drained_at.expect("when it was drained");
    let Beaten::Is(MemberState::Draining, beat_at) = store.beat(&beta.id, None).await.unwrap()
    else {
        panic!("a draining member beats");
    };
    let janitor = lease(store, "janitor", &alpha.id).await;
    assert!(
        store
            .declare_gone(&beta.id, beat_at, &janitor)
            .await
            .unwrap()
    );
    // The row that is gone keeps when it was drained.
    let gone = stored(store, &beta.id).await;
    assert_eq!(gone.state, MemberState::Gone);
    assert_eq!(gone.drained_at, Some(drained_at));
    assert_eq!(gone.drain_deadline, Some(T0 + 9));

    let again = joined(store, "beta").await;
    assert!(store.witness_member(&again.id, &alpha.id).await.unwrap());
    assert_eq!(
        store.activate_member(&again.id).await.unwrap(),
        MemberActivated::Draining(Some(T0 + 9))
    );
    let carried = stored(store, &again.id).await;
    assert_eq!(carried.state, MemberState::Draining);
    assert_eq!(carried.drain_deadline, Some(T0 + 9));
    assert_eq!(carried.drained_at, Some(drained_at));
    // Asked again, the answer is the same.
    assert_eq!(
        store.activate_member(&again.id).await.unwrap(),
        MemberActivated::Draining(Some(T0 + 9))
    );

    // A member that left, draining, is not carried: the node starts again.
    assert!(store.leave_member(&again.id, false).await.unwrap());
    let fresh = joined(store, "beta").await;
    assert!(store.witness_member(&fresh.id, &alpha.id).await.unwrap());
    assert_eq!(
        store.activate_member(&fresh.id).await.unwrap(),
        MemberActivated::Yes
    );
    assert_eq!(stored(store, &fresh.id).await.state, MemberState::Active);
    assert_eq!(stored(store, &fresh.id).await.drained_at, None);
}

/// [5.2e1, M1] The drain of a node is carried along the node's rows: a row
/// that crashed while it joined, and a row that was cleaned and removed
/// before the node came back, do not lose it, as the join copies it onto
/// the new row.
pub async fn a_drain_is_carried_through_a_row_that_crashed_and_one_that_was_cleaned<S: Store>(
    store: &S,
) {
    let alpha = joined(store, "alpha").await;
    store.activate_member(&alpha.id).await.unwrap();
    let beta = joined(store, "beta").await;
    confirmed(store).await;
    assert!(store.witness_member(&beta.id, &alpha.id).await.unwrap());
    store.activate_member(&beta.id).await.unwrap();
    assert!(store.drain_member(&beta.id, Some(T0 + 9)).await.unwrap());
    let drained_at = stored(store, &beta.id).await.drained_at.expect("drained");
    let janitor = lease(store, "janitor", &alpha.id).await;
    let gone = |id: NodeId| {
        let janitor = janitor.clone();
        async move {
            let Beaten::Is(_, beat_at) = store.beat(&id, None).await.unwrap() else {
                panic!("the member beats");
            };
            assert!(store.declare_gone(&id, beat_at, &janitor).await.unwrap());
        }
    };
    gone(beta.id.clone()).await;
    // The node comes back, and its row crashes while it joins.
    let crashed = joined(store, "beta").await;
    let row = stored(store, &crashed.id).await;
    assert_eq!(row.state, MemberState::Joining);
    assert_eq!(
        row.drained_at,
        Some(drained_at),
        "the join copies the drain"
    );
    assert_eq!(row.drain_deadline, Some(T0 + 9));
    gone(crashed.id.clone()).await;
    let row = stored(store, &crashed.id).await;
    assert_eq!(row.state, MemberState::Gone);
    assert_eq!(row.drained_at, Some(drained_at));
    // Both rows are cleaned, and the clean-up removes what it may: the
    // older row, which a newer one carries; not the newest.
    for id in [&beta.id, &crashed.id] {
        assert!(store.clean_member(id, &janitor).await.unwrap().is_some());
    }
    store
        .delete_ended_members(i64::MAX, &janitor)
        .await
        .unwrap();
    assert!(store.member(&beta.id).await.unwrap().is_none());
    assert!(store.member(&crashed.id).await.unwrap().is_some());
    // The node comes back again: it is draining, with its deadline.
    let again = joined(store, "beta").await;
    assert!(store.witness_member(&again.id, &alpha.id).await.unwrap());
    assert_eq!(
        store.activate_member(&again.id).await.unwrap(),
        MemberActivated::Draining(Some(T0 + 9))
    );
    let row = stored(store, &again.id).await;
    assert_eq!(row.state, MemberState::Draining);
    assert_eq!(row.drained_at, Some(drained_at));
}

/// [5.2e1, M2] A node that was draining comes back `active` when no other
/// member is active: the only member that works is not drained.
pub async fn a_drain_is_dropped_when_no_other_member_is_active<S: Store>(store: &S) {
    let alpha = joined(store, "alpha").await;
    store.activate_member(&alpha.id).await.unwrap();
    let beta = joined(store, "beta").await;
    confirmed(store).await;
    assert!(store.witness_member(&beta.id, &alpha.id).await.unwrap());
    store.activate_member(&beta.id).await.unwrap();
    assert!(store.drain_member(&beta.id, Some(T0 + 9)).await.unwrap());
    let janitor = lease(store, "janitor", &alpha.id).await;
    let Beaten::Is(_, beat_at) = store.beat(&beta.id, None).await.unwrap() else {
        panic!("the member beats");
    };
    assert!(
        store
            .declare_gone(&beta.id, beat_at, &janitor)
            .await
            .unwrap()
    );
    // The other member stops.
    assert!(store.leave_member(&alpha.id, false).await.unwrap());
    let again = joined(store, "beta").await;
    assert_eq!(
        store.activate_member(&again.id).await.unwrap(),
        MemberActivated::DrainDropped
    );
    let row = stored(store, &again.id).await;
    assert_eq!(row.state, MemberState::Active);
    assert_eq!(row.drained_at, None);
    assert_eq!(row.drain_deadline, None);
}

/// Two nodes for the tests of a drain that ended: `alpha`, which is active,
/// and `beta`. `revive` makes the member it is given active again, on a
/// database where a join ends every other member (SQLite); elsewhere it does
/// nothing.
struct Pair<'a, S, F> {
    store: &'a S,
    revive: F,
    alpha: Member,
}

impl<S: Store, F: AsyncFn(&NodeId)> Pair<'_, S, F> {
    async fn of(store: &S, revive: F) -> Pair<'_, S, F> {
        let alpha = joined(store, "alpha").await;
        store.activate_member(&alpha.id).await.unwrap();
        confirmed(store).await;
        Pair {
            store,
            revive,
            alpha,
        }
    }

    /// `beta` starts beside `alpha`, after `earlier` if one is given.
    async fn beta(&self, earlier: Option<&NodeId>) -> (Member, MemberActivated) {
        let after = JoinRule {
            succeeds: earlier.cloned(),
            ..rule()
        };
        let new = new_member("beta");
        let Joined::Member(beta) = self.store.join_member(&new, &after).await.unwrap() else {
            panic!("the join of `beta` was refused");
        };
        (self.revive)(&self.alpha.id).await;
        let seen = self.store.witness_member(&beta.id, &self.alpha.id).await;
        assert!(seen.unwrap());
        let activated = self.store.activate_member(&beta.id).await.unwrap();
        (*beta, activated)
    }

    async fn drained(&self) -> Member {
        let (beta, activated) = self.beta(None).await;
        assert_eq!(activated, MemberActivated::Yes);
        let drained = self.store.drain_member(&beta.id, Some(T0 + 9)).await;
        assert!(drained.unwrap());
        beta
    }

    /// The member goes silent and is declared gone.
    async fn gone(&self, id: &NodeId) {
        let Beaten::Is(_, beat_at) = self.store.beat(id, None).await.unwrap() else {
            panic!("the member beats");
        };
        // A name for each `alpha`: a lease outlives its holder.
        let name = format!("of-{}", self.alpha.id.as_str());
        let held = lease(self.store, &name, &self.alpha.id).await;
        assert!(self.store.declare_gone(id, beat_at, &held).await.unwrap());
    }

    /// No row of `beta` is left with a drain, and it starts as `active`
    /// after `earlier`, also once that member has gone silent.
    async fn is_drained_no_more(&self, earlier: &NodeId) {
        let (next, activated) = self.beta(Some(earlier)).await;
        assert_eq!(activated, MemberActivated::Yes);
        for (row, _) in self.store.members_named("beta").await.unwrap() {
            assert_eq!((row.drained_at, row.drain_deadline), (None, None));
        }
        self.gone(&next.id).await;
        let (_, activated) = self.beta(None).await;
        assert_eq!(activated, MemberActivated::Yes);
    }
}

/// An orderly stop ends a drain, also with something still running: the
/// succession of that member does not bring it back, nor does a later join.
pub async fn an_orderly_stop_with_something_running_ends_a_drain<S: Store>(store: &S) {
    an_orderly_stop_with_something_running_ends_a_drain_with(store, async |_| {}).await;
}

/// As [`an_orderly_stop_with_something_running_ends_a_drain`], with
/// `revive` of [`Pair`].
pub async fn an_orderly_stop_with_something_running_ends_a_drain_with<S: Store>(
    store: &S,
    revive: impl AsyncFn(&NodeId),
) {
    let pair = Pair::of(store, revive).await;
    let beta = pair.drained().await;
    assert!(store.leave_member(&beta.id, true).await.unwrap());
    pair.is_drained_no_more(&beta.id).await;
}

/// An orderly stop ends a drain that earlier rows of the node hold too.
pub async fn an_orderly_stop_ends_a_drain_that_was_carried<S: Store>(store: &S) {
    an_orderly_stop_ends_a_drain_that_was_carried_with(store, async |_| {}).await;
}

/// As [`an_orderly_stop_ends_a_drain_that_was_carried`], with `revive` of
/// [`Pair`].
pub async fn an_orderly_stop_ends_a_drain_that_was_carried_with<S: Store>(
    store: &S,
    revive: impl AsyncFn(&NodeId),
) {
    let pair = Pair::of(store, revive).await;
    let beta = pair.drained().await;
    pair.gone(&beta.id).await;
    let (again, activated) = pair.beta(None).await;
    assert_eq!(activated, MemberActivated::Draining(Some(T0 + 9)));
    assert!(store.leave_member(&again.id, true).await.unwrap());
    pair.is_drained_no_more(&again.id).await;
}

/// A drain that was dropped, since no other member was active, does not
/// come back at a later start beside an active member.
pub async fn a_dropped_drain_does_not_come_back<S: Store>(store: &S) {
    a_dropped_drain_does_not_come_back_with(store, async |_| {}).await;
}

/// As [`a_dropped_drain_does_not_come_back`], with `revive` of [`Pair`].
pub async fn a_dropped_drain_does_not_come_back_with<S: Store>(
    store: &S,
    revive: impl AsyncFn(&NodeId),
) {
    let mut pair = Pair::of(store, revive).await;
    let beta = pair.drained().await;
    pair.gone(&beta.id).await;
    assert!(store.leave_member(&pair.alpha.id, false).await.unwrap());
    let alone = joined(store, "beta").await;
    assert_eq!(
        store.activate_member(&alone.id).await.unwrap(),
        MemberActivated::DrainDropped
    );
    pair.alpha = joined(store, "alpha").await;
    (pair.revive)(&alone.id).await;
    let seen = store.witness_member(&pair.alpha.id, &alone.id).await;
    assert!(seen.unwrap());
    assert_eq!(
        store.activate_member(&pair.alpha.id).await.unwrap(),
        MemberActivated::Yes
    );
    pair.is_drained_no_more(&alone.id).await;
}

/// The succession, by `join_member` with `succeeds`.
pub async fn the_succession<S: Store>(store: &S) {
    let earlier = joined(store, "alpha").await;
    store.activate_member(&earlier.id).await.unwrap();
    let Beaten::Is(_, last_beat) = store.beat(&earlier.id, None).await.unwrap() else {
        panic!("the member beats");
    };
    let w = world(store, "report").await;
    let running = run_of(store, &w, &earlier.id, true).await;
    let queued = run_of(store, &w, &earlier.id, false).await;
    let interrupted = deployment_of(store, &w, &earlier.id).await;
    // A deployment that did activate its version is not failed (C57(4)).
    let done = world(store, "done").await;
    let mut activated = deployment_of(store, &done, &earlier.id).await;
    activated.version_id = Some(done.one.id);
    activated.state = DeploymentState::Activating;
    let activated = store
        .update_deployment(&activated, DeploymentState::Queued)
        .await
        .unwrap();
    let mut serving = store.space(done.one.space_id).await.unwrap().unwrap();
    serving.active_version_id = Some(done.one.id);
    store.update_space(&serving).await.unwrap();

    a_moment().await;
    let mut new = new_member("alpha");
    new.host.pid = 4712;
    let succeeding = JoinRule {
        succeeds: Some(earlier.id.clone()),
        ..rule()
    };
    let (Joined::Member(successor), mut ended_with_it) =
        store.join_member_ending(&new, &succeeding).await.unwrap()
    else {
        panic!("the successor joins");
    };
    assert_eq!(successor.state, MemberState::Joining);
    // C120(3): the join answers the deployments it ended, each with the
    // state it was in, so that the process that joined writes their ends.
    ended_with_it.sort_by_key(|end| end.id != interrupted.id);
    assert_eq!(
        ended_with_it,
        vec![
            EndedDeployment {
                id: interrupted.id,
                was: DeploymentState::Queued,
            },
            EndedDeployment {
                id: activated.id,
                was: DeploymentState::Activating,
            },
        ]
    );
    // The same join sent again answers its row, and ends nothing.
    let (again, none) = store.join_member_ending(&new, &succeeding).await.unwrap();
    assert!(matches!(again, Joined::Member(_)), "{again:?}");
    assert_eq!(none, Vec::new());
    let ended = stored(store, &earlier.id).await;
    assert_eq!(ended.state, MemberState::Gone);
    assert_eq!(ended.ended_why, Some(EndedWhy::Succeeded));
    assert_eq!(ended.last_beat_at, Some(last_beat));
    assert_eq!(ended.cleaned_at, ended.ended_at);
    assert!(ended.ended_at.is_some());
    assert_eq!(beat_of(store, &earlier.id).await, None);
    // Its running runs name the new member; a queued one is no one's yet.
    let moved = store.run(running.id).await.unwrap().unwrap();
    assert_eq!(moved.node_id, new.id.as_str());
    assert_eq!(moved.state, RunState::Running);
    assert_eq!(moved.revision, running.revision + 1);
    assert_eq!(
        store.run(queued.id).await.unwrap().unwrap().node_id,
        earlier.id.as_str()
    );
    // Its unfinished deployments are ended.
    let failed = store.deployment(interrupted.id).await.unwrap().unwrap();
    assert_eq!(failed.state, DeploymentState::Failed);
    assert_eq!(failed.error_code, Some(ErrorCode::DeployInterrupted));
    assert_eq!(failed.fault, Some(Fault::Hub));
    assert!(failed.finished_at.is_some());
    let late = store.deployment(activated.id).await.unwrap().unwrap();
    assert_eq!(late.state, DeploymentState::Succeeded);
    assert_eq!(late.error_code, None);
    assert!(
        store
            .list_unfinished_deployments()
            .await
            .unwrap()
            .is_empty()
    );
    // Nothing is left for a janitor.
    assert!(
        store
            .uncleaned_members(Duration::ZERO)
            .await
            .unwrap()
            .is_empty()
    );

    // A row that is ended cannot be succeeded: nothing is written.
    let late = new_member("gamma");
    assert_eq!(
        store.join_member(&late, &succeeding).await.unwrap(),
        Joined::Refused(JoinRefused::Changed)
    );
    assert_eq!(store.member(&late.id).await.unwrap(), None);
    let nobody = JoinRule {
        succeeds: Some(NodeId::new()),
        ..rule()
    };
    assert_eq!(
        store.join_member(&late, &nobody).await.unwrap(),
        Joined::Refused(JoinRefused::Changed)
    );
    assert_eq!(store.member(&late.id).await.unwrap(), None);

    // A member that left while something ran can be succeeded until it
    // is cleaned (C111).
    let going = run_of(store, &w, &new.id, true).await;
    assert!(store.leave_member(&new.id, true).await.unwrap());
    let third = new_member("alpha");
    let after_stop = JoinRule {
        succeeds: Some(new.id.clone()),
        ..rule()
    };
    let Joined::Member(third) = store.join_member(&third, &after_stop).await.unwrap() else {
        panic!("a member that left running is succeeded");
    };
    let ended = stored(store, &new.id).await;
    assert_eq!(ended.state, MemberState::Gone);
    assert_eq!(ended.ended_why, Some(EndedWhy::Succeeded));
    assert!(ended.cleaned_at.is_some());
    assert_eq!(
        store.run(going.id).await.unwrap().unwrap().node_id,
        third.id.as_str()
    );
    assert_eq!(
        store.run(running.id).await.unwrap().unwrap().node_id,
        third.id.as_str()
    );
}

/// `hold_lease` and `drop_lease`, with one member at a time.
pub async fn leases_of_members<S: Store>(store: &S) {
    let alpha = joined(store, "alpha").await;
    // The leases of commands are no member's to hold.
    for reserved in crate::model::RESERVED_LEASES {
        assert!(matches!(
            store
                .hold_lease(reserved, &alpha.id, Duration::from_secs(60))
                .await,
            Err(StoreError::Invalid(_))
        ));
    }
    let nobody = NodeId::new();
    assert_eq!(
        store
            .hold_lease("janitor", &nobody, Duration::from_secs(60))
            .await
            .unwrap(),
        Leased::NotAMember
    );
    let first = lease(store, "janitor", &alpha.id).await;
    assert_eq!(first.name, "janitor");
    assert_eq!(first.holder, alpha.id);
    // A renewal keeps the fencing number.
    assert_eq!(lease(store, "janitor", &alpha.id).await, first);
    // Another lease has a number of its own.
    let scheduler = lease(store, "scheduler", &alpha.id).await;
    assert_eq!(scheduler.name, "scheduler");
    // Dropped and held again by the same member: its own still.
    store.drop_lease(&first).await.unwrap();
    store.drop_lease(&first).await.unwrap();
    assert_eq!(lease(store, "janitor", &alpha.id).await, first);

    // An ended member holds nothing, and what it held is free at once.
    assert!(store.leave_member(&alpha.id, false).await.unwrap());
    assert_eq!(
        store
            .hold_lease("janitor", &alpha.id, Duration::from_secs(60))
            .await
            .unwrap(),
        Leased::NotAMember
    );
    let beta = joined(store, "beta").await;
    let second = lease(store, "janitor", &beta.id).await;
    assert_eq!(second.holder, beta.id);
    assert_eq!(second.fencing, first.fencing + 1, "a new holder: the next");
    assert_eq!(lease(store, "janitor", &beta.id).await, second);
    // Dropping a lease that is another's changes nothing.
    store.drop_lease(&first).await.unwrap();
    assert_eq!(lease(store, "janitor", &beta.id).await, second);
}

// ---------------------------------------------------------------------
// Several members.

/// A member joins, is seen, becomes active, beats, is declared gone, is
/// cleaned, and its ended row is removed a day later and not before.
pub async fn a_member_is_seen_declared_gone_and_cleaned<S: Store>(store: &S) {
    let alpha = joined(store, "alpha").await;
    assert_eq!(
        store.activate_member(&alpha.id).await.unwrap(),
        MemberActivated::Yes
    );
    let beta = joined(store, "beta").await;
    a_moment().await;
    let gamma = joined(store, "gamma").await;
    assert_eq!(
        store.unseen_members().await.unwrap(),
        vec![beta.clone(), gamma.clone()]
    );
    // While another member is active, a second member waits for the
    // confirmation of C98 (C112(7)), and then must be seen by one.
    assert_eq!(
        store.activate_member(&beta.id).await.unwrap(),
        MemberActivated::Unconfirmed
    );
    assert_eq!(stored(store, &beta.id).await.state, MemberState::Joining);
    confirmed(store).await;
    assert_eq!(
        store.activate_member(&beta.id).await.unwrap(),
        MemberActivated::NotSeen
    );
    assert_eq!(stored(store, &beta.id).await.state, MemberState::Joining);
    // A member that is not active is no witness.
    assert!(!store.witness_member(&beta.id, &gamma.id).await.unwrap());
    assert!(!store.witness_member(&beta.id, &beta.id).await.unwrap());
    assert!(
        !store
            .witness_member(&beta.id, &NodeId::new())
            .await
            .unwrap()
    );
    assert_eq!(stored(store, &beta.id).await.seen_by, None);
    assert_eq!(
        store.activate_member(&beta.id).await.unwrap(),
        MemberActivated::NotSeen
    );
    assert!(store.witness_member(&beta.id, &alpha.id).await.unwrap());
    assert_eq!(
        stored(store, &beta.id).await.seen_by,
        Some(alpha.id.clone())
    );
    // The first witness stays.
    assert!(!store.witness_member(&beta.id, &alpha.id).await.unwrap());
    assert_eq!(store.unseen_members().await.unwrap(), vec![gamma.clone()]);
    assert_eq!(
        store.activate_member(&beta.id).await.unwrap(),
        MemberActivated::Yes
    );
    assert_eq!(stored(store, &beta.id).await.state, MemberState::Active);
    // An active member is not witnessed again.
    assert!(!store.witness_member(&beta.id, &alpha.id).await.unwrap());

    let Beaten::Is(MemberState::Active, beat_at) = store.beat(&beta.id, None).await.unwrap() else {
        panic!("an active member beats");
    };
    assert_eq!(beat_of(store, &beta.id).await, Some(beat_at));
    let w = world(store, "report").await;
    let running = run_of(store, &w, &beta.id, true).await;
    let waiting = run_of(store, &w, &beta.id, false).await;
    let interrupted = deployment_of(store, &w, &beta.id).await;

    // The janitor's lease; another member asks and is told who has it.
    let janitor = lease(store, "janitor", &alpha.id).await;
    assert_eq!(
        store
            .hold_lease("janitor", &beta.id, Duration::from_secs(60))
            .await
            .unwrap(),
        Leased::Other(alpha.id.clone())
    );
    let events_before = store.list_events(None, None, 100).await.unwrap().len();

    // Declared with an older heartbeat than the row has: nothing.
    assert!(
        !store
            .declare_gone(&beta.id, beat_at - 1, &janitor)
            .await
            .unwrap()
    );
    // Declared without the lease: nothing.
    let not_held = LeaseHeld {
        fencing: janitor.fencing + 1,
        ..janitor.clone()
    };
    assert!(
        !store
            .declare_gone(&beta.id, beat_at, &not_held)
            .await
            .unwrap()
    );
    let not_the_holder = LeaseHeld {
        holder: gamma.id.clone(),
        ..janitor.clone()
    };
    assert!(
        !store
            .declare_gone(&beta.id, beat_at, &not_the_holder)
            .await
            .unwrap()
    );
    assert_eq!(stored(store, &beta.id).await.state, MemberState::Active);
    assert_eq!(beat_of(store, &beta.id).await, Some(beat_at));
    assert!(
        store
            .uncleaned_members(Duration::ZERO)
            .await
            .unwrap()
            .is_empty()
    );

    // Declared: the member's two rows change, and nothing else.
    assert!(
        store
            .declare_gone(&beta.id, beat_at, &janitor)
            .await
            .unwrap()
    );
    let gone = stored(store, &beta.id).await;
    assert_eq!(gone.state, MemberState::Gone);
    assert_eq!(gone.ended_why, Some(EndedWhy::Silent));
    assert_eq!(gone.last_beat_at, Some(beat_at));
    assert_eq!(gone.cleaned_at, None);
    assert!(gone.ended_at.is_some());
    assert_eq!(beat_of(store, &beta.id).await, None);
    assert_eq!(
        store.run(running.id).await.unwrap().unwrap(),
        running,
        "the declaration touches no run"
    );
    assert_eq!(
        store
            .deployment(interrupted.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        DeploymentState::Queued,
        "the declaration touches no deployment"
    );
    assert_eq!(
        store.list_events(None, None, 100).await.unwrap().len(),
        events_before
    );
    // Declared once.
    assert!(
        !store
            .declare_gone(&beta.id, beat_at, &janitor)
            .await
            .unwrap()
    );
    assert_eq!(store.beat(&beta.id, None).await.unwrap(), Beaten::Gone);
    assert_eq!(
        store
            .uncleaned_members(Duration::from_secs(30))
            .await
            .unwrap(),
        vec![beta.id.clone()]
    );

    // Cleaned, by another holder of the lease than the one that declared.
    assert!(store.witness_member(&gamma.id, &alpha.id).await.unwrap());
    assert_eq!(
        store.activate_member(&gamma.id).await.unwrap(),
        MemberActivated::Yes
    );
    store.drop_lease(&janitor).await.unwrap();
    let next = lease(store, "janitor", &gamma.id).await;
    assert_eq!(next.fencing, janitor.fencing + 1);
    // The earlier holder cleans nothing.
    assert!(matches!(
        store.clean_member(&beta.id, &janitor).await,
        Err(StoreError::Unavailable(_))
    ));
    assert_eq!(stored(store, &beta.id).await.cleaned_at, None);
    let report = store
        .clean_member(&beta.id, &next)
        .await
        .unwrap()
        .expect("the member is cleaned");
    assert_eq!(report.deployments_failed, 1);
    assert_eq!(report.deployments, vec![interrupted.id]);
    let cleaned = stored(store, &beta.id).await;
    assert!(cleaned.cleaned_at.is_some());
    assert_eq!(cleaned.last_beat_at, Some(beat_at));
    let failed = store.deployment(interrupted.id).await.unwrap().unwrap();
    assert_eq!(failed.state, DeploymentState::Failed);
    assert_eq!(failed.error_code, Some(ErrorCode::DeployInterrupted));
    assert_eq!(failed.fault, Some(Fault::Hub));
    // `node.gone` is recorded once, however often the cleaning is called.
    let gone_events = |events: Vec<openseat_types::event::Event>| {
        events
            .into_iter()
            .filter(|event| event.kind == "node.gone")
            .collect::<Vec<_>>()
    };
    let recorded = gone_events(store.list_events(None, None, 100).await.unwrap());
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].detail["node"], beta.id.as_str());
    assert_eq!(recorded[0].detail["name"], "beta");
    assert_eq!(recorded[0].detail["deployments_failed"], 1);
    assert_eq!(store.clean_member(&beta.id, &next).await.unwrap(), None);
    assert_eq!(store.clean_member(&alpha.id, &next).await.unwrap(), None);
    assert_eq!(stored(store, &beta.id).await, cleaned);
    assert_eq!(
        gone_events(store.list_events(None, None, 100).await.unwrap()).len(),
        1
    );
    assert!(
        store
            .uncleaned_members(Duration::ZERO)
            .await
            .unwrap()
            .is_empty()
    );

    // Its ended row is removed a day after it ended and not before, and
    // not while a run that is going names it. A run that waits keeps no
    // row (C124(5)).
    let ended_at = cleaned.ended_at.unwrap();
    assert!(matches!(
        store.delete_ended_members(ended_at + 1, &janitor).await,
        Err(StoreError::Unavailable(_))
    ));
    assert_eq!(
        store.delete_ended_members(ended_at, &next).await.unwrap(),
        0,
        "not before"
    );
    assert_eq!(
        store
            .delete_ended_members(ended_at + 1, &next)
            .await
            .unwrap(),
        0,
        "a run still names it"
    );
    let mut over = store.run(running.id).await.unwrap().unwrap();
    over.state = RunState::Lost;
    over.finished_at = Some(T0 + DAY);
    store.update_run(&over, RunState::Running).await.unwrap();
    assert_eq!(
        store
            .delete_ended_members(ended_at + 1, &next)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        store.run(waiting.id).await.unwrap().unwrap().state,
        RunState::Queued,
        "the run that waits is still there, for any node to start"
    );
    assert_eq!(store.member(&beta.id).await.unwrap(), None);
    assert_eq!(store.members().await.unwrap().len(), 2);
}

/// `join_member`, each step of its order.
pub async fn joining_beside_other_members<S: Store>(store: &S) {
    let alpha = joined(store, "alpha").await;
    let Beaten::Is(_, alpha_beat) = store.beat(&alpha.id, None).await.unwrap() else {
        panic!("the member beats");
    };
    // A second member of a name whose heartbeat is fresh.
    let second = new_member("alpha");
    let Joined::Refused(JoinRefused::NameHeld(holder, beat)) =
        store.join_member(&second, &rule()).await.unwrap()
    else {
        panic!("the name is held");
    };
    assert_eq!(holder.id, alpha.id);
    assert_eq!(beat.beat_at, alpha_beat);
    assert_eq!(store.member(&second.id).await.unwrap(), None);
    assert_eq!(stored(store, &alpha.id).await.state, MemberState::Joining);

    // A member of another name joins beside the other.
    let Joined::Member(beta) = store
        .join_member(&new_member("beta"), &rule())
        .await
        .unwrap()
    else {
        panic!("a member of another name joins");
    };
    assert!(beat_of(store, &beta.id).await.is_some());

    // No member more than one release away.
    for (serial, refused) in [
        (9, Some(JoinRefused::Behind { serial: 7 })),
        (5, Some(JoinRefused::Ahead { serial: 7 })),
        (8, None),
        (10, Some(JoinRefused::Behind { serial: 7 })),
        (6, Some(JoinRefused::Ahead { serial: 8 })),
    ] {
        let mut new = new_member(&format!("serial-{serial}"));
        new.release.serial = serial;
        let answer = store.join_member(&new, &rule()).await.unwrap();
        match refused {
            Some(why) => {
                assert_eq!(answer, Joined::Refused(why), "{serial}");
                assert_eq!(store.member(&new.id).await.unwrap(), None);
            }
            None => assert!(matches!(answer, Joined::Member(_)), "{serial}"),
        }
    }

    // With a heartbeat older than the node timeout, the earlier row of
    // the name is ended as silent in the joining transaction, with its
    // last heartbeat, and the join succeeds. A member of another name is
    // left alone.
    a_moment().await;
    let stale = JoinRule {
        node_timeout: Duration::ZERO,
        ..rule()
    };
    let Joined::Member(again) = store.join_member(&second, &stale).await.unwrap() else {
        panic!("a stale row of the name is ended");
    };
    assert_eq!(again.id, second.id);
    let ended = stored(store, &alpha.id).await;
    assert_eq!(ended.state, MemberState::Gone);
    assert_eq!(ended.ended_why, Some(EndedWhy::Silent));
    assert_eq!(ended.last_beat_at, Some(alpha_beat));
    assert_eq!(ended.cleaned_at, None, "a janitor cleans it");
    assert_eq!(beat_of(store, &alpha.id).await, None);
    assert_eq!(stored(store, &beta.id).await.state, MemberState::Joining);
    assert_eq!(
        store
            .uncleaned_members(Duration::from_secs(30))
            .await
            .unwrap(),
        vec![alpha.id.clone()]
    );
}

// ---------------------------------------------------------------------
// One Hub on its database.

/// A database that one Hub uses at a time: a row that is not ended when a
/// Hub joins belongs to a process that has ended, whatever its name. The
/// join ends it as silent and cleans it, and never refuses.
pub async fn one_hub_on_its_database<S: Store>(store: &S) {
    let alpha = joined(store, "alpha").await;
    store.activate_member(&alpha.id).await.unwrap();
    let Beaten::Is(_, beat_at) = store.beat(&alpha.id, None).await.unwrap() else {
        panic!("the member beats");
    };
    let w = world(store, "report").await;
    let running = run_of(store, &w, &alpha.id, true).await;
    let interrupted = deployment_of(store, &w, &alpha.id).await;

    // The Hub's name was changed between two starts.
    let beta = new_member("beta");
    let Joined::Member(beta) = store.join_member(&beta, &rule()).await.unwrap() else {
        panic!("the join is never refused here");
    };
    let ended = stored(store, &alpha.id).await;
    assert_eq!(ended.state, MemberState::Gone);
    assert_eq!(ended.ended_why, Some(EndedWhy::Silent));
    assert_eq!(ended.last_beat_at, Some(beat_at));
    assert!(ended.cleaned_at.is_some(), "the join cleans it");
    assert_eq!(beat_of(store, &alpha.id).await, None);
    let failed = store.deployment(interrupted.id).await.unwrap().unwrap();
    assert_eq!(failed.state, DeploymentState::Failed);
    assert_eq!(failed.error_code, Some(ErrorCode::DeployInterrupted));
    assert_eq!(
        store.run(running.id).await.unwrap().unwrap().node_id,
        alpha.id.as_str(),
        "without `succeeds` no run is moved"
    );
    let gone: Vec<_> = store
        .list_events(None, None, 100)
        .await
        .unwrap()
        .into_iter()
        .filter(|event| event.kind == "node.gone")
        .collect();
    assert_eq!(gone.len(), 1);
    assert_eq!(gone[0].detail["node"], alpha.id.as_str());
    assert!(
        store
            .uncleaned_members(Duration::ZERO)
            .await
            .unwrap()
            .is_empty()
    );
    // A member of the same name is ended the same way: never NameHeld.
    store.beat(&beta.id, None).await.unwrap();
    let again = new_member("beta");
    let Joined::Member(again) = store.join_member(&again, &rule()).await.unwrap() else {
        panic!("the join never answers NameHeld here");
    };
    assert_eq!(stored(store, &beta.id).await.state, MemberState::Gone);
    assert_eq!(store.members().await.unwrap().len(), 3);

    // Ended rows are removed by the lease's holder a day after they
    // ended and not before, and not while an unfinished run names them.
    let held = lease(store, "janitor", &again.id).await;
    let beta_ended = stored(store, &beta.id).await.ended_at.unwrap();
    assert_eq!(
        store.delete_ended_members(beta_ended, &held).await.unwrap(),
        0
    );
    assert_eq!(
        store
            .delete_ended_members(beta_ended + 1, &held)
            .await
            .unwrap(),
        1,
        "the row of `beta`; a run names the row of `alpha`"
    );
    assert_eq!(store.member(&beta.id).await.unwrap(), None);
    assert!(store.member(&alpha.id).await.unwrap().is_some());
}
