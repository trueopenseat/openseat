//! The rows of a remote kind (stage 6, piece 6.1-B; §6, C32, C33).

use super::T0;
use crate::model::{MemberPod, RemoteInstance, RemoteKind, RemoteState};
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

    row.state = RemoteState::Starting;
    row.asked_at = Some(T0 + 1);
    row.pod_uid = Some("uid-1".to_owned());
    row.address = Some("10.0.0.7".to_owned());
    row.cert_fingerprint = Some("ff".to_owned());
    row.trusted = vec!["aa".to_owned()];
    row.authority = Some("aa".to_owned());
    assert!(store.update_remote_instance(&row).await.unwrap());
    assert_eq!(
        store.remote_instance(&row.id).await.unwrap().as_ref(),
        Some(&row)
    );

    // Another holder's, or another epoch's, change writes nothing.
    let mut other = row.clone();
    other.member_id = "m2".to_owned();
    other.state = RemoteState::Closed;
    assert!(!store.update_remote_instance(&other).await.unwrap());
    let mut stale = row.clone();
    stale.owner_epoch = 4;
    stale.state = RemoteState::Closed;
    assert!(!store.update_remote_instance(&stale).await.unwrap());
    let mut gone = row.clone();
    gone.id = InstanceId::new();
    assert!(!store.update_remote_instance(&gone).await.unwrap());
    assert_eq!(
        store.remote_instance(&row.id).await.unwrap().unwrap().state,
        RemoteState::Starting
    );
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
                .take_remote_instance(&row.id, "m2", "m2-name", epoch)
                .await
                .unwrap(),
            None
        );
    }
    let taken = store
        .take_remote_instance(&row.id, "m2", "m2-name", 9)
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
    let mut late = row.clone();
    late.state = RemoteState::Ready;
    assert!(!store.update_remote_instance(&late).await.unwrap());
    // The new holder's is taken.
    let mut mine = taken.clone();
    mine.state = RemoteState::Ready;
    assert!(store.update_remote_instance(&mine).await.unwrap());
    // A row that is gone, or closed, is not taken.
    assert_eq!(
        store
            .take_remote_instance(&InstanceId::new(), "m3", "n", 99)
            .await
            .unwrap(),
        None
    );
    mine.state = RemoteState::Closed;
    mine.ended_at = Some(T0 + 5);
    assert!(store.update_remote_instance(&mine).await.unwrap());
    assert_eq!(
        store
            .take_remote_instance(&row.id, "m3", "n", 99)
            .await
            .unwrap(),
        None
    );
    assert!(store.highest_remote_epoch().await.unwrap() >= 9);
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
    assert_eq!(
        ids(store.remote_instances(Some("k1"), true).await.unwrap()),
        [a.id.clone(), c.id.clone()]
    );
    assert_eq!(store.highest_remote_epoch().await.unwrap(), 8);

    let mut closed = c.clone();
    closed.state = RemoteState::Closed;
    closed.ended_at = Some(T0 + 10);
    closed.reason = Some("done".to_owned());
    assert!(store.update_remote_instance(&closed).await.unwrap());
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
                .take_remote_instance(&id, &format!("m{n}"), "n", 10)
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
