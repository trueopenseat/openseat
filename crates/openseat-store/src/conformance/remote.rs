//! The rows of a remote kind (stage 6, piece 6.1-B; §6, C32, C33).

use super::T0;
use crate::model::{MemberPod, RemoteChange, RemoteInstance, RemoteKind, RemoteState, RemoteSweep};
use crate::repo::Store;
use openseat_types::id::{InstanceId, SpaceId, VersionId};

pub fn instance(member: &str, epoch: i64) -> RemoteInstance {
    RemoteInstance {
        id: InstanceId::new(),
        backend: "k".to_owned(),
        member_id: member.to_owned(),
        owner_name: format!("{member}-name"),
        owner_epoch: epoch,
        kind: RemoteKind::Instance,
        space_id: SpaceId::new(),
        version_id: VersionId::new(),
        spec_hash: "hash".to_owned(),
        run_id: None,
        bound_user_id: None,
        uid: 12345,
        nonce: "once".to_owned(),
        state: RemoteState::Creating,
        started_at: T0,
        asked_at: None,
        pod_uid: None,
        address: None,
        cert_fingerprint: None,
        image_id: None,
        trusted: vec!["aa".to_owned(), "bb".to_owned()],
        authority: None,
        exit_code: None,
        exit_reason: None,
        ended_at: None,
        finish: None,
        reason: None,
        reason_detail: None,
        sent_pod: Some("{\"pod\":{\"kind\":\"Pod\"}}".to_owned()),
    }
}

/// Makes a change as the row's own holder.
async fn change<S: Store>(store: &S, row: &RemoteInstance, change: RemoteChange) -> bool {
    store
        .change_remote_instance(&row.id, &row.member_id, row.owner_epoch, &change)
        .await
        .unwrap()
}

fn closed(reason: &str, at: i64) -> RemoteChange {
    RemoteChange::Closed {
        reason: reason.to_owned(),
        detail: None,
        at,
        exit_code: None,
        exit_reason: None,
    }
}

/// A row is written before its pod, read back whole, and changes only
/// while its holder and epoch are the stored ones.
pub async fn a_row_is_recorded_first_and_changes_under_its_holder<S: Store>(store: &S) {
    let mut row = instance("m1", 5);
    assert!(store.insert_remote_instance(&row).await.unwrap());
    assert!(
        !store.insert_remote_instance(&row).await.unwrap(),
        "an id is used once"
    );
    assert_eq!(
        store.remote_instance(&row.id).await.unwrap().as_ref(),
        Some(&row)
    );
    assert_eq!(
        store.remote_instance(&InstanceId::new()).await.unwrap(),
        None
    );
    // The pod that was sent is kept as it was written, whatever its size
    // up to a pod object's (1 MiB) and whatever it holds; a row without
    // one reads as without one.
    let mut large = instance("m1", 5);
    let words = "\"é ' \\ ?1 $1 %\",".repeat(60_000);
    large.sent_pod = Some(format!("{{\"pod\":[{words}0]}}"));
    assert!(large.sent_pod.as_ref().is_some_and(|s| s.len() > 900_000));
    let mut none = instance("m1", 5);
    none.sent_pod = None;
    for other in [&large, &none] {
        assert!(store.insert_remote_instance(other).await.unwrap());
        assert_eq!(
            store.remote_instance(&other.id).await.unwrap().as_ref(),
            Some(other)
        );
        assert!(change(store, other, closed("x", T0 + 2)).await);
        assert_eq!(
            store
                .remote_instance(&other.id)
                .await
                .unwrap()
                .map(|r| r.sent_pod),
            Some(other.sent_pod.clone()),
            "no change writes the pod that was sent"
        );
    }

    // Each change writes its own columns.
    assert!(change(store, &row, RemoteChange::Asked { at: T0 + 1 }).await);
    assert!(
        change(
            store,
            &row,
            RemoteChange::Pod {
                uid: Some("uid-1".to_owned()),
                address: Some("192.0.2.7:7443".to_owned()),
            }
        )
        .await
    );
    assert!(
        change(
            store,
            &row,
            RemoteChange::Accepted {
                fingerprint: "ff".to_owned(),
                authority: "aa".to_owned(),
                address: "192.0.2.7:7443".to_owned(),
            }
        )
        .await
    );
    assert!(
        change(
            store,
            &row,
            RemoteChange::Trusted {
                trusted: vec!["aa".to_owned()]
            }
        )
        .await
    );
    row.state = RemoteState::Starting;
    row.asked_at = Some(T0 + 1);
    row.pod_uid = Some("uid-1".to_owned());
    row.address = Some("192.0.2.7:7443".to_owned());
    row.cert_fingerprint = Some("ff".to_owned());
    row.trusted = vec!["aa".to_owned()];
    row.authority = Some("aa".to_owned());
    assert_eq!(
        store.remote_instance(&row.id).await.unwrap().as_ref(),
        Some(&row)
    );

    // Another holder's, or another epoch's, change writes nothing.
    let mut other = row.clone();
    other.member_id = "m2".to_owned();
    assert!(!change(store, &other, closed("x", T0 + 2)).await);
    let mut stale = row.clone();
    stale.owner_epoch = 4;
    assert!(!change(store, &stale, closed("x", T0 + 2)).await);
    let mut gone = row.clone();
    gone.id = InstanceId::new();
    assert!(!change(store, &gone, closed("x", T0 + 2)).await);
    assert_eq!(
        store.remote_instance(&row.id).await.unwrap().as_ref(),
        Some(&row)
    );
}

/// Every change against the rule ([`RemoteChange::apply`]), from every
/// state a row can be in: the same answer and the same row. A closed row
/// is final; a state moves only from the states its change names; a pod's
/// UID, an agent's fingerprint, an exit and a reason are stored once.
pub async fn each_change_has_its_condition_and_a_closed_row_is_final<S: Store>(store: &S) {
    let text = |s: &str| Some(s.to_owned());
    let changes = [
        RemoteChange::Asked { at: T0 + 1 },
        RemoteChange::Asked { at: T0 + 2 },
        RemoteChange::Pod {
            uid: None,
            address: text("192.0.2.1:7443"),
        },
        RemoteChange::Pod {
            uid: text("uid-1"),
            address: None,
        },
        RemoteChange::Pod {
            uid: text("uid-2"),
            address: text("192.0.2.2:7443"),
        },
        RemoteChange::Accepted {
            fingerprint: "f1".to_owned(),
            authority: "aa".to_owned(),
            address: "192.0.2.3:7443".to_owned(),
        },
        RemoteChange::Accepted {
            fingerprint: "f2".to_owned(),
            authority: "bb".to_owned(),
            address: "192.0.2.4:7443".to_owned(),
        },
        RemoteChange::Ready,
        RemoteChange::Trusted {
            trusted: vec!["bb".to_owned(), "cc".to_owned()],
        },
        RemoteChange::Trusted { trusted: vec![] },
        RemoteChange::Exit {
            code: 3,
            reason: "Error".to_owned(),
        },
        RemoteChange::Exit {
            code: 0,
            reason: "Completed".to_owned(),
        },
        RemoteChange::Stopping {
            reason: None,
            detail: None,
        },
        RemoteChange::Stopping {
            reason: text("backend.pod_mutated"),
            detail: text("a container was added"),
        },
        RemoteChange::Closed {
            reason: "stopped".to_owned(),
            detail: text("asked"),
            at: T0 + 9,
            exit_code: Some(7),
            exit_reason: text("Error"),
        },
        closed("backend.pod_gone", T0 + 10),
        // A finishing's result is stored once.
        RemoteChange::Finished {
            result: "{\"ok\":true}".to_owned(),
        },
        RemoteChange::Finished {
            result: "{\"ok\":false}".to_owned(),
        },
    ];
    // Every row is brought to a state by a prefix of changes, and then
    // each change is tried on a copy of it.
    let prefixes: [&[usize]; 9] = [
        &[0, 3, 5, 10, 16],
        &[],
        &[0],
        &[0, 3],
        &[0, 3, 5],
        &[0, 3, 5, 7, 10],
        &[0, 3, 5, 12],
        &[0, 3, 13],
        &[0, 3, 5, 7, 13, 14],
    ];
    let mut seen = std::collections::BTreeSet::new();
    for prefix in prefixes {
        for (n, tried) in changes.iter().enumerate() {
            let mut model = instance("m1", 5);
            assert!(store.insert_remote_instance(&model).await.unwrap());
            for step in prefix {
                assert!(changes[*step].apply(&mut model), "{prefix:?} {step}");
                assert!(change(store, &model, changes[*step].clone()).await);
            }
            let before = model.clone();
            let want = tried.apply(&mut model);
            let got = change(store, &before, tried.clone()).await;
            assert_eq!(got, want, "{:?} after {prefix:?}: change {n}", before.state);
            assert_eq!(
                store.remote_instance(&model.id).await.unwrap().as_ref(),
                Some(&model),
                "{:?} after {prefix:?}: change {n}",
                before.state
            );
            if before.state == RemoteState::Closed {
                assert!(!got, "a closed row is final: change {n}");
            }
            seen.insert((before.state.as_str(), tried.name(), got));
        }
    }
    // The cases the rule is there for were among them.
    for case in [
        ("closed", "pod", false),
        ("closed", "accepted", false),
        ("closed", "stopping", false),
        ("closed", "closed", false),
        ("stopping", "ready", false),
        ("stopping", "stopping", false),
        ("creating", "ready", false),
        ("starting", "ready", true),
        ("starting", "asked", false),
        ("creating", "asked", true),
        ("stopping", "closed", true),
        ("starting", "finished", true),
        ("closed", "finished", false),
    ] {
        assert!(seen.contains(&case), "{case:?} was not tried");
    }
}

/// A stop that closes a row while other tasks of the same holder still
/// write to it: whatever the order, the row ends closed, with the stop's
/// reason, and no later write opens it again.
pub async fn a_close_among_other_changes_at_once_leaves_the_row_closed<
    S: Store + Clone + 'static,
>(
    store: &S,
) {
    for round in 0..8 {
        let row = instance("m1", 5);
        assert!(store.insert_remote_instance(&row).await.unwrap());
        let others = [
            RemoteChange::Asked { at: T0 + 1 },
            RemoteChange::Pod {
                uid: Some("uid-1".to_owned()),
                address: Some("192.0.2.9:7443".to_owned()),
            },
            RemoteChange::Accepted {
                fingerprint: "ff".to_owned(),
                authority: "aa".to_owned(),
                address: "192.0.2.9:7443".to_owned(),
            },
            RemoteChange::Ready,
            RemoteChange::Trusted {
                trusted: vec!["aa".to_owned()],
            },
        ];
        let mut tasks = Vec::new();
        for (n, c) in others.into_iter().enumerate() {
            let (store, row) = (store.clone(), row.clone());
            tasks.push(tokio::spawn(async move {
                if n % 2 == round % 2 {
                    tokio::task::yield_now().await;
                }
                change(&store, &row, c).await
            }));
        }
        let closer = {
            let (store, row) = (store.clone(), row.clone());
            tokio::spawn(async move { change(&store, &row, closed("stopped", T0 + 5)).await })
        };
        assert!(closer.await.unwrap(), "the close is written");
        for t in tasks {
            t.await.unwrap();
        }
        let stored = store.remote_instance(&row.id).await.unwrap().unwrap();
        assert_eq!(stored.state, RemoteState::Closed);
        assert_eq!(stored.reason.as_deref(), Some("stopped"));
        assert_eq!(stored.ended_at, Some(T0 + 5));
        // And afterwards nothing is written at all.
        assert!(!change(store, &row, RemoteChange::Ready).await);
        assert!(
            !change(
                store,
                &row,
                RemoteChange::Stopping {
                    reason: None,
                    detail: None
                }
            )
            .await
        );
        assert_eq!(
            store.remote_instance(&row.id).await.unwrap().unwrap(),
            stored
        );
    }
}

/// A new holder takes a row with a higher epoch only, in one step; the
/// former holder's changes are then refused.
pub async fn a_new_holder_takes_a_row_with_a_higher_epoch<S: Store>(store: &S) {
    let row = instance("m1", 5);
    store.insert_remote_instance(&row).await.unwrap();
    // The same and a lower epoch take nothing.
    for epoch in [5, 4] {
        assert_eq!(
            store
                .take_remote_instance(&row.id, ("m1", 5), "m2", "m2-name", epoch)
                .await
                .unwrap(),
            None
        );
    }
    let taken = store
        .take_remote_instance(&row.id, ("m1", 5), "m2", "m2-name", 9)
        .await
        .unwrap()
        .expect("a higher epoch takes the row");
    assert_eq!(
        (
            taken.member_id.as_str(),
            taken.owner_name.as_str(),
            taken.owner_epoch
        ),
        ("m2", "m2-name", 9)
    );
    assert_eq!(taken.spec_hash, row.spec_hash);
    // The former holder's write is refused.
    let stopping = RemoteChange::Stopping {
        reason: None,
        detail: None,
    };
    assert!(!change(store, &row, stopping.clone()).await);
    // The new holder's is taken.
    assert!(change(store, &taken, stopping).await);
    // A row that is gone, or closed, is not taken.
    assert_eq!(
        store
            .take_remote_instance(&InstanceId::new(), ("m1", 5), "m3", "n", 99)
            .await
            .unwrap(),
        None
    );
    assert!(change(store, &taken, closed("stopped", T0 + 5)).await);
    assert_eq!(
        store
            .take_remote_instance(&row.id, ("m2", 9), "m3", "n", 99)
            .await
            .unwrap(),
        None
    );
    assert!(store.highest_remote_epoch().await.unwrap() >= 9);
}

/// A take names the holder and the epoch it read (C32, C67 (7)): a row
/// that another holder took since, even with a lower epoch than the
/// taker's, is not taken from it.
pub async fn a_take_names_the_holder_it_takes_from<S: Store>(store: &S) {
    let row = instance("m1", 5);
    store.insert_remote_instance(&row).await.unwrap();
    // Another live member took it meanwhile, with epoch 7.
    let other = store
        .take_remote_instance(&row.id, ("m1", 5), "m2", "m2-name", 7)
        .await
        .unwrap()
        .expect("the holder read is the stored one");
    assert_eq!((other.member_id.as_str(), other.owner_epoch), ("m2", 7));
    // A take that read the row as `m1`'s takes nothing, whatever its epoch.
    for (from, epoch) in [(("m1", 5), 100), (("m2", 5), 100), (("m1", 7), 100)] {
        assert_eq!(
            store
                .take_remote_instance(&row.id, from, "m3", "m3-name", epoch)
                .await
                .unwrap(),
            None,
            "taken from {from:?}"
        );
    }
    let stored = store.remote_instance(&row.id).await.unwrap().unwrap();
    assert_eq!((stored.member_id.as_str(), stored.owner_epoch), ("m2", 7));
    // Named as it is, it is taken.
    let taken = store
        .take_remote_instance(&row.id, ("m2", 7), "m3", "m3-name", 8)
        .await
        .unwrap()
        .expect("named as stored");
    assert_eq!((taken.member_id.as_str(), taken.owner_epoch), ("m3", 8));
}

/// Listing, the highest epoch, and the removal of ended rows by age.
pub async fn rows_are_listed_and_ended_rows_go_by_age<S: Store>(store: &S) {
    assert_eq!(store.highest_remote_epoch().await.unwrap(), 0);
    let mut a = instance("m1", 3);
    a.backend = "k1".to_owned();
    a.started_at = T0 + 1;
    let mut b = instance("m2", 8);
    b.backend = "k2".to_owned();
    b.started_at = T0 + 2;
    let mut c = instance("m1", 2);
    c.backend = "k1".to_owned();
    c.started_at = T0 + 3;
    for row in [&a, &b, &c] {
        assert!(store.insert_remote_instance(row).await.unwrap());
    }
    let ids = |rows: Vec<RemoteInstance>| rows.into_iter().map(|r| r.id).collect::<Vec<_>>();
    assert_eq!(
        ids(store.remote_instances(None, true).await.unwrap()),
        [a.id.clone(), b.id.clone(), c.id.clone()]
    );
    // A listed row is the stored one without `sent_pod`, which only the
    // read of one row gives.
    assert!(a.sent_pod.is_some(), "the case's rows say what was sent");
    for listed in store.remote_instances(None, true).await.unwrap() {
        let mut one = store.remote_instance(&listed.id).await.unwrap().unwrap();
        assert!(one.sent_pod.is_some() && listed.sent_pod.is_none());
        one.sent_pod = None;
        assert_eq!(listed, one);
    }
    assert_eq!(
        ids(store.remote_instances(Some("k1"), true).await.unwrap()),
        [a.id.clone(), c.id.clone()]
    );
    assert_eq!(store.highest_remote_epoch().await.unwrap(), 8);

    assert!(change(store, &c, closed("done", T0 + 10)).await);
    assert_eq!(
        ids(store.remote_instances(Some("k1"), true).await.unwrap()),
        [a.id.clone()]
    );
    assert_eq!(
        ids(store.remote_instances(Some("k1"), false).await.unwrap()),
        [a.id.clone(), c.id.clone()]
    );
    // Only a closed row older than the time goes.
    assert_eq!(
        store.delete_ended_remote_instances(T0 + 10).await.unwrap(),
        0
    );
    assert_eq!(
        store.delete_ended_remote_instances(T0 + 11).await.unwrap(),
        1
    );
    assert_eq!(store.remote_instance(&c.id).await.unwrap(), None);
    assert_eq!(store.remote_instances(None, false).await.unwrap().len(), 2);
}

/// Where a member runs: one row for each member, replaced as it changes.
pub async fn a_member_s_pod_is_one_row<S: Store>(store: &S) {
    assert_eq!(store.member_pod("m1").await.unwrap(), None);
    let mut row = MemberPod {
        member_id: "m1".to_owned(),
        namespace: "hub".to_owned(),
        pod_name: "hub-0".to_owned(),
        pod_uid: "u1".to_owned(),
    };
    store.set_member_pod(&row).await.unwrap();
    assert_eq!(store.member_pod("m1").await.unwrap().as_ref(), Some(&row));
    row.pod_uid = "u2".to_owned();
    store.set_member_pod(&row).await.unwrap();
    assert_eq!(store.member_pod("m1").await.unwrap().as_ref(), Some(&row));
    assert_eq!(store.member_pod("m2").await.unwrap(), None);
}

/// Two holders try to take one row at once: one wins.
pub async fn two_takes_at_once_have_one_winner<S: Store + Clone + 'static>(store: &S) {
    let row = instance("m0", 1);
    store.insert_remote_instance(&row).await.unwrap();
    let mut tasks = Vec::new();
    for n in 0..8 {
        let store = store.clone();
        let id = row.id.clone();
        tasks.push(tokio::spawn(async move {
            store
                .take_remote_instance(&id, ("m0", 1), &format!("m{n}"), "n", 10)
                .await
                .unwrap()
                .is_some()
        }));
    }
    let mut won = 0;
    for task in tasks {
        won += usize::from(task.await.unwrap());
    }
    assert_eq!(won, 1, "one epoch is taken once");
}

/// What a backend records of the sweep of pods without a row (C35): one
/// row for each backend, replaced as it changes.
pub async fn a_backend_s_sweep_is_one_row<S: Store>(store: &S) {
    assert_eq!(store.remote_sweep("k1").await.unwrap(), None);
    let mut row = RemoteSweep {
        backend: "k1".to_owned(),
        clean_stop: Some("mark-1".to_owned()),
        allowed: None,
        left: Vec::new(),
    };
    store.set_remote_sweep(&row).await.unwrap();
    assert_eq!(store.remote_sweep("k1").await.unwrap(), Some(row.clone()));
    row.clean_stop = None;
    row.allowed = Some("word".to_owned());
    row.left = vec!["uid-a".to_owned(), "uid-b".to_owned()];
    store.set_remote_sweep(&row).await.unwrap();
    assert_eq!(store.remote_sweep("k1").await.unwrap(), Some(row));
    // Another backend's row is its own.
    assert_eq!(store.remote_sweep("k2").await.unwrap(), None);
}

/// [6.3-A, C37] A counted insert keeps the backend within its limits: its
/// open rows of every member and kind, and their memory. A closed row
/// counts nothing, nor does another backend's; an id is used once.
pub async fn a_counted_insert_keeps_within_the_backends_limits<S: Store>(store: &S) {
    use crate::model::{Inserted, Room};
    let room = |memory: u64| Room {
        max_instances: 2,
        max_memory: Some(250),
        memory,
    };
    let on = |member: &str| {
        let mut row = instance(member, 3);
        row.backend = "counted".to_owned();
        row
    };
    let first = on("member-a");
    assert_eq!(
        store
            .insert_counted_remote_instance(&first, &room(100))
            .await
            .unwrap(),
        Inserted::Stored
    );
    assert_eq!(
        store
            .insert_counted_remote_instance(&first, &room(100))
            .await
            .unwrap(),
        Inserted::Exists
    );
    // Over the memory: 100 + 200 > 250.
    assert_eq!(
        store
            .insert_counted_remote_instance(&on("member-b"), &room(200))
            .await
            .unwrap(),
        Inserted::Full
    );
    let second = on("member-b");
    assert_eq!(
        store
            .insert_counted_remote_instance(&second, &room(100))
            .await
            .unwrap(),
        Inserted::Stored
    );
    // Over the count, though the memory fits.
    assert_eq!(
        store
            .insert_counted_remote_instance(&on("member-c"), &room(0))
            .await
            .unwrap(),
        Inserted::Full
    );
    // Another backend's rows are not counted.
    let mut elsewhere = on("member-c");
    elsewhere.backend = "other".to_owned();
    assert_eq!(
        store
            .insert_counted_remote_instance(&elsewhere, &room(100))
            .await
            .unwrap(),
        Inserted::Stored
    );
    // A closed row gives its room back.
    let close = RemoteChange::Closed {
        reason: "stopped".to_owned(),
        detail: None,
        at: T0 + 5,
        exit_code: None,
        exit_reason: None,
    };
    assert!(
        store
            .change_remote_instance(&first.id, "member-a", 3, &close)
            .await
            .unwrap()
    );
    assert_eq!(
        store
            .insert_counted_remote_instance(&on("member-c"), &room(150))
            .await
            .unwrap(),
        Inserted::Stored
    );
    let open = store.remote_instances(Some("counted"), true).await.unwrap();
    assert_eq!(open.len(), 2);
}
