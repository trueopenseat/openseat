//! Cases with more than one writer.

use super::{T0, user};
use crate::repo::{Store, StoreError};

const WRITERS: usize = 16;

/// Many holders claim one free lease at once. Exactly one gets it.
pub async fn one_lease_two_holders<S: Store + Clone + 'static>(store: &S) {
    let mut claims = Vec::new();
    for n in 0..WRITERS {
        let store = store.clone();
        claims.push(tokio::spawn(async move {
            store
                .acquire_lease("deploy", &format!("node-{n}"), 60_000, T0)
                .await
                .unwrap()
        }));
    }
    let mut granted = Vec::new();
    for claim in claims {
        if let Some(lease) = claim.await.unwrap() {
            granted.push(lease);
        }
    }
    assert_eq!(granted.len(), 1, "exactly one holder gets the lease");
    assert_eq!(granted[0].fencing, 1);
}

/// Many writers update one row from the same revision. Exactly one succeeds
/// and the others get a conflict.
pub async fn one_row_two_writers<S: Store + Clone + 'static>(store: &S) {
    let row = user("shared");
    store.insert_user(&row).await.unwrap();
    let mut writes = Vec::new();
    for n in 0..WRITERS {
        let store = store.clone();
        let mut mine = row.clone();
        mine.email = Some(format!("writer-{n}@example.org"));
        writes.push(tokio::spawn(async move { store.update_user(&mine).await }));
    }
    let mut won = Vec::new();
    for write in writes {
        match write.await.unwrap() {
            Ok(stored) => won.push(stored),
            Err(e) => assert_eq!(e, StoreError::Conflict),
        }
    }
    assert_eq!(won.len(), 1, "exactly one writer succeeds");
    assert_eq!(store.user(row.id).await.unwrap(), Some(won.remove(0)));
}

/// Many writers each read, change and write one row, retrying on conflict.
/// No change is lost.
pub async fn a_retry_after_a_conflict_succeeds<S: Store + Clone + 'static>(store: &S) {
    let mut row = user("counter");
    row.otp_expires_at = Some(0);
    store.insert_user(&row).await.unwrap();
    let mut writers = Vec::new();
    for _ in 0..WRITERS {
        let store = store.clone();
        let id = row.id;
        writers.push(tokio::spawn(async move {
            loop {
                let mut current = store.user(id).await.unwrap().unwrap();
                current.otp_expires_at = Some(current.otp_expires_at.unwrap() + 1);
                match store.update_user(&current).await {
                    Ok(_) => return,
                    Err(StoreError::Conflict) => tokio::task::yield_now().await,
                    Err(other) => panic!("unexpected error: {other}"),
                }
            }
        }));
    }
    for writer in writers {
        writer.await.unwrap();
    }
    let end = store.user(row.id).await.unwrap().unwrap();
    assert_eq!(end.otp_expires_at, Some(WRITERS as i64));
    assert_eq!(end.revision, 1 + WRITERS as i64);
}

/// A caller that does not know whether its write arrived sends it again.
pub async fn a_write_repeated_after_an_unknown_outcome<S: Store>(store: &S) {
    let row = user("repeat");
    store.insert_user(&row).await.unwrap();
    // The same insert again succeeds and stores nothing new.
    store.insert_user(&row).await.unwrap();
    assert_eq!(store.list_users().await.unwrap().len(), 1);

    // The same id with other content is not the same write.
    let mut other = row.clone();
    other.email = Some("other@example.org".to_owned());
    assert_eq!(store.insert_user(&other).await, Err(StoreError::Conflict));

    // An update that arrived is not applied twice: the second gets a
    // conflict, and the caller reads the row to see that its change is in.
    let mut change = row.clone();
    change.disabled = true;
    let stored = store.update_user(&change).await.unwrap();
    assert_eq!(store.update_user(&change).await, Err(StoreError::Conflict));
    assert_eq!(store.user(row.id).await.unwrap(), Some(stored));
}
