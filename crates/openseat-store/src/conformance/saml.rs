//! Sign-ins through SAML providers: waiting requests and their caps, the
//! claim of a request, the one transaction of a finished sign-in, and
//! replay records.

use super::{T0, session, user};
use crate::model::{Millis, SamlCaps, SamlFinish, SamlRequest};
use crate::repo::{Store, StoreError};

const WRITERS: usize = 16;

fn request(key: &str, client_net: &str, client_prefix: &str) -> SamlRequest {
    SamlRequest {
        key: key.to_owned(),
        provider_id: "corp".to_owned(),
        nonce_hash: format!("hash-of-{key}"),
        request_id: format!("_req-{key}"),
        tracker: vec![1, 2, 3, 0, 255],
        return_to: "/spaces".to_owned(),
        fresh: false,
        reauth_device: None,
        reauth_user: None,
        client_net: client_net.to_owned(),
        client_prefix: client_prefix.to_owned(),
        created_at: T0,
        expires_at: T0 + 600_000,
    }
}

/// A request made at `at`, with the same life.
fn at(mut r: SamlRequest, at: Millis) -> SamlRequest {
    r.created_at = at;
    r.expires_at = at + 600_000;
    r
}

/// Caps high enough not to matter.
const ROOMY: SamlCaps = SamlCaps {
    per_net: 100,
    per_prefix: 100,
    total: 100,
};

async fn waits<S: Store>(store: &S, key: &str) -> bool {
    store.saml_request(key).await.unwrap().is_some()
}

pub async fn waiting_requests_and_their_caps<S: Store>(store: &S) {
    let caps = SamlCaps {
        per_net: 2,
        per_prefix: 3,
        total: 5,
    };
    let mut first = request("key-1", "net-a", "pre-1");
    first.fresh = true;
    first.reauth_device = Some("device-1".to_owned());
    first.reauth_user = Some("user-1".to_owned());
    assert_eq!(store.insert_saml_request(&first, caps).await.unwrap(), 0);
    assert_eq!(
        store.saml_request("key-1").await.unwrap(),
        Some(first.clone())
    );
    assert_eq!(store.saml_request("key-none").await.unwrap(), None);
    // The same key again is a conflict, never a second row.
    assert_eq!(
        store.insert_saml_request(&first, caps).await,
        Err(StoreError::Conflict)
    );

    // Two per address: a third from that address takes the place of the
    // oldest of that address.
    let second = at(request("key-2", "net-a", "pre-1"), T0 + 1);
    assert_eq!(store.insert_saml_request(&second, caps).await.unwrap(), 0);
    let third = at(request("key-3", "net-a", "pre-1"), T0 + 2);
    assert_eq!(store.insert_saml_request(&third, caps).await.unwrap(), 1);
    assert!(!waits(store, "key-1").await);
    assert!(waits(store, "key-2").await && waits(store, "key-3").await);

    // Three per wider network: a fourth from another address of it takes
    // the place of the network's oldest.
    let fourth = at(request("key-4", "net-b", "pre-1"), T0 + 3);
    assert_eq!(store.insert_saml_request(&fourth, caps).await.unwrap(), 0);
    let fifth = at(request("key-5", "net-c", "pre-1"), T0 + 4);
    assert_eq!(store.insert_saml_request(&fifth, caps).await.unwrap(), 1);
    assert!(!waits(store, "key-2").await);

    // Five in all: the network with the most makes room, not the
    // newcomer's and not the one with the oldest single row.
    let sixth = at(request("key-6", "2001:db8:1:2::/64", "pre-2"), T0 + 5);
    assert_eq!(store.insert_saml_request(&sixth, caps).await.unwrap(), 0);
    let seventh = at(request("key-7", "net-e", "pre-3"), T0 + 6);
    assert_eq!(store.insert_saml_request(&seventh, caps).await.unwrap(), 0);
    let eighth = at(request("key-8", "net-f", "pre-4"), T0 + 7);
    assert_eq!(store.insert_saml_request(&eighth, caps).await.unwrap(), 1);
    assert!(!waits(store, "key-3").await);
    for key in ["key-4", "key-5", "key-6", "key-7", "key-8"] {
        assert!(waits(store, key).await, "{key}");
    }

    // Expired rows count for nothing, though still stored.
    let later = T0 + 600_010;
    let ninth = at(request("key-9", "net-a", "pre-1"), later);
    assert_eq!(store.insert_saml_request(&ninth, caps).await.unwrap(), 0);
    assert!(waits(store, "key-4").await);

    // The clean-up removes what expired, of both tables.
    assert_eq!(
        store
            .finish_saml_sign_in("corp", "_a-1", later + 10, None, T0)
            .await
            .unwrap(),
        SamlFinish::Done
    );
    assert_eq!(
        store.delete_expired_saml_rows(T0 + 600_002).await.unwrap(),
        0
    );
    // key-4 to key-8 expire at T0 + 600_003 to T0 + 600_007; key-9 later;
    // the record of `_a-1` at `later + 10`.
    assert_eq!(
        store.delete_expired_saml_rows(T0 + 600_007).await.unwrap(),
        5
    );
    assert!(!waits(store, "key-4").await);
    assert!(waits(store, "key-9").await);
    assert_eq!(store.delete_expired_saml_rows(later + 10).await.unwrap(), 1);
}

/// Refused responses of a request are counted, and the request goes at
/// the cap.
pub async fn refusals_of_a_request_are_counted<S: Store>(store: &S) {
    for key in ["key-1", "key-2"] {
        store
            .insert_saml_request(&request(key, "net-a", "pre-1"), ROOMY)
            .await
            .unwrap();
    }
    assert!(!store.count_saml_refusal("key-1", 3).await.unwrap());
    assert!(!store.count_saml_refusal("key-1", 3).await.unwrap());
    assert!(waits(store, "key-1").await);
    assert!(store.count_saml_refusal("key-1", 3).await.unwrap());
    assert!(!waits(store, "key-1").await);
    // Another request has a count of its own; an unknown key none.
    assert!(!store.count_saml_refusal("key-2", 3).await.unwrap());
    assert!(waits(store, "key-2").await);
    assert!(!store.count_saml_refusal("key-none", 3).await.unwrap());
}

pub async fn a_finished_sign_in_is_one_transaction<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    for key in ["key-1", "key-2"] {
        store
            .insert_saml_request(&request(key, "net-a", "pre-1"), ROOMY)
            .await
            .unwrap();
    }
    // Another provider's address does not claim the request.
    assert!(
        !store
            .claim_saml_request("key-1", "other", T0)
            .await
            .unwrap()
    );
    assert!(waits(store, "key-1").await);
    // A claim takes the request once.
    assert!(store.claim_saml_request("key-1", "corp", T0).await.unwrap());
    assert!(!waits(store, "key-1").await);
    assert!(!store.claim_saml_request("key-1", "corp", T0).await.unwrap());
    // An expired request is not claimed, though its row is not deleted yet.
    let expires = request("key-2", "net-a", "pre-1").expires_at;
    assert!(
        !store
            .claim_saml_request("key-2", "corp", expires)
            .await
            .unwrap()
    );
    assert!(waits(store, "key-2").await);

    let mut signed_in = session(&ada, "s-saml");
    signed_in.not_after = Some(T0 + 5000);
    // Done: the assertion is recorded, the session stored with its end.
    assert_eq!(
        store
            .finish_saml_sign_in("corp", "_a-1", T0 + 1000, Some(&signed_in), T0)
            .await
            .unwrap(),
        SamlFinish::Done
    );
    assert_eq!(
        store.session(signed_in.id).await.unwrap(),
        Some(signed_in.clone())
    );
    // The same assertion again: refused, and no session.
    let other = session(&ada, "s-other");
    assert_eq!(
        store
            .finish_saml_sign_in("corp", "_a-1", T0 + 1000, Some(&other), T0)
            .await
            .unwrap(),
        SamlFinish::Replayed
    );
    assert_eq!(store.session(other.id).await.unwrap(), None);
    // The same id from another provider is another assertion.
    assert_eq!(
        store
            .finish_saml_sign_in("other", "_a-1", T0 + 1000, None, T0)
            .await
            .unwrap(),
        SamlFinish::Done
    );
    // Once its record is over, the id is free again.
    assert_eq!(
        store
            .finish_saml_sign_in("corp", "_a-1", T0 + 2000, None, T0 + 1000)
            .await
            .unwrap(),
        SamlFinish::Done
    );

    // A session that cannot be stored undoes the record.
    assert!(
        store
            .finish_saml_sign_in("corp", "_a-3", T0 + 1000, Some(&signed_in), T0)
            .await
            .is_err()
    );
    assert_eq!(
        store
            .finish_saml_sign_in("corp", "_a-3", T0 + 1000, None, T0)
            .await
            .unwrap(),
        SamlFinish::Done
    );
}

/// Many claims of one request at once, and many finishes of one
/// assertion: one wins each time.
pub async fn one_request_and_one_assertion_finished_by_many<S: Store + Clone + 'static>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    store
        .insert_saml_request(&request("key-0", "net-a", "pre-1"), ROOMY)
        .await
        .unwrap();
    let mut claimers = Vec::new();
    for _ in 0..WRITERS {
        let store = store.clone();
        claimers.push(tokio::spawn(async move {
            store.claim_saml_request("key-0", "corp", T0).await.unwrap()
        }));
    }
    let mut claimed = 0;
    for c in claimers {
        claimed += usize::from(c.await.unwrap());
    }
    assert_eq!(claimed, 1, "one request is claimed once");

    let mut finishers = Vec::new();
    for n in 0..WRITERS {
        let store = store.clone();
        let signed_in = session(&ada, &format!("s-{n}"));
        finishers.push(tokio::spawn(async move {
            store
                .finish_saml_sign_in("corp", "_a-same", T0 + 1000, Some(&signed_in), T0)
                .await
                .unwrap()
        }));
    }
    let mut done = 0;
    for f in finishers {
        match f.await.unwrap() {
            SamlFinish::Done => done += 1,
            SamlFinish::Replayed => {}
        }
    }
    assert_eq!(done, 1, "one assertion is used once");
}

/// Many starts at one moment from one address and from many: the caps
/// hold, and every start is stored.
pub async fn starts_at_one_moment_stay_within_the_caps<S: Store + Clone + 'static>(store: &S) {
    let caps = SamlCaps {
        per_net: 3,
        per_prefix: 5,
        total: 10,
    };
    let mut starters = Vec::new();
    for n in 0..WRITERS * 2 {
        let store = store.clone();
        starters.push(tokio::spawn(async move {
            let net = if n % 2 == 0 {
                "net-a".to_owned()
            } else {
                format!("198.51.100.{n}")
            };
            let r = request(&format!("key-{n}"), &net, &net);
            store.insert_saml_request(&r, caps).await.unwrap()
        }));
    }
    let mut evicted = 0;
    for s in starters {
        evicted += s.await.unwrap();
    }
    let mut waiting = Vec::new();
    for n in 0..WRITERS * 2 {
        if waits(store, &format!("key-{n}")).await {
            waiting.push(n);
        }
    }
    assert_eq!(waiting.len(), 10, "{waiting:?}");
    assert_eq!(evicted, WRITERS as u64 * 2 - 10);
    assert!(waiting.iter().filter(|n| *n % 2 == 0).count() <= 3);
}
