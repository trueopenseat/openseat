//! Sign-ins through SAML providers: waiting requests and their caps, the
//! one transaction of a finished sign-in, and replay records.

use super::{T0, session, user};
use crate::model::{Millis, SamlFinish, SamlRequest};
use crate::repo::{Store, StoreError};

const WRITERS: usize = 16;

fn request(key: &str, client_net: &str) -> SamlRequest {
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

pub async fn waiting_requests_and_their_caps<S: Store>(store: &S) {
    let mut first = request("key-1", "net-a");
    first.fresh = true;
    first.reauth_device = Some("device-1".to_owned());
    first.reauth_user = Some("user-1".to_owned());
    assert!(store.insert_saml_request(&first, 2, 3).await.unwrap());
    assert_eq!(
        store.saml_request("key-1").await.unwrap(),
        Some(first.clone())
    );
    assert_eq!(store.saml_request("key-none").await.unwrap(), None);
    // The same key again is a conflict, never a second row.
    assert_eq!(
        store.insert_saml_request(&first, 2, 3).await,
        Err(StoreError::Conflict)
    );

    // Two per address: the third from that address is refused, and one
    // from another address is not.
    let second = request("key-2", "net-a");
    assert!(store.insert_saml_request(&second, 2, 3).await.unwrap());
    assert!(
        !store
            .insert_saml_request(&request("key-3", "net-a"), 2, 3)
            .await
            .unwrap()
    );
    assert_eq!(store.saml_request("key-3").await.unwrap(), None);
    assert!(
        store
            .insert_saml_request(&request("key-4", "2001:db8:1:2::/64"), 2, 3)
            .await
            .unwrap()
    );
    // Three in all.
    assert!(
        !store
            .insert_saml_request(&request("key-5", "net-b"), 2, 3)
            .await
            .unwrap()
    );
    // Expired rows count for nothing, though still stored.
    let later = first.expires_at;
    assert!(
        store
            .insert_saml_request(&at(request("key-6", "net-a"), later), 2, 3)
            .await
            .unwrap()
    );
    assert!(store.saml_request("key-1").await.unwrap().is_some());

    // The clean-up removes what expired, of both tables.
    store
        .finish_saml_sign_in("key-4", "corp", "_a-1", later + 10, None, T0)
        .await
        .unwrap();
    assert_eq!(store.delete_expired_saml_rows(later - 1).await.unwrap(), 0);
    // key-1 and key-2 expire at `later`; key-6 later; the record of `_a-1`
    // at `later + 10`.
    assert_eq!(store.delete_expired_saml_rows(later).await.unwrap(), 2);
    assert_eq!(store.saml_request("key-1").await.unwrap(), None);
    assert!(store.saml_request("key-6").await.unwrap().is_some());
    assert_eq!(store.delete_expired_saml_rows(later + 10).await.unwrap(), 1);
}

pub async fn a_finished_sign_in_is_one_transaction<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    for key in ["key-1", "key-2", "key-3", "key-4"] {
        assert!(
            store
                .insert_saml_request(&request(key, "net-a"), 10, 100)
                .await
                .unwrap()
        );
    }
    let mut signed_in = session(&ada, "s-saml");
    signed_in.not_after = Some(T0 + 5000);

    // Another provider's address does not use the request.
    assert_eq!(
        store
            .finish_saml_sign_in("key-1", "other", "_a-1", T0 + 1000, Some(&signed_in), T0)
            .await
            .unwrap(),
        SamlFinish::RequestGone
    );
    assert!(store.saml_request("key-1").await.unwrap().is_some());
    assert_eq!(store.session(signed_in.id).await.unwrap(), None);

    // Done: the request goes, the session is stored with its end.
    assert_eq!(
        store
            .finish_saml_sign_in("key-1", "corp", "_a-1", T0 + 1000, Some(&signed_in), T0)
            .await
            .unwrap(),
        SamlFinish::Done
    );
    assert_eq!(store.saml_request("key-1").await.unwrap(), None);
    assert_eq!(
        store.session(signed_in.id).await.unwrap(),
        Some(signed_in.clone())
    );

    // The request is gone: a second response to it changes nothing.
    let other = session(&ada, "s-other");
    assert_eq!(
        store
            .finish_saml_sign_in("key-1", "corp", "_a-2", T0 + 1000, Some(&other), T0)
            .await
            .unwrap(),
        SamlFinish::RequestGone
    );
    assert_eq!(store.session(other.id).await.unwrap(), None);

    // The same assertion for another request: refused, and the request
    // still waits.
    assert_eq!(
        store
            .finish_saml_sign_in("key-2", "corp", "_a-1", T0 + 1000, Some(&other), T0)
            .await
            .unwrap(),
        SamlFinish::Replayed
    );
    assert!(store.saml_request("key-2").await.unwrap().is_some());
    assert_eq!(store.session(other.id).await.unwrap(), None);
    // The same id from another provider is another assertion.
    let mut theirs = request("key-5", "net-a");
    theirs.provider_id = "other".to_owned();
    store.insert_saml_request(&theirs, 10, 100).await.unwrap();
    assert_eq!(
        store
            .finish_saml_sign_in("key-5", "other", "_a-1", T0 + 1000, None, T0)
            .await
            .unwrap(),
        SamlFinish::Done
    );
    // Once its record is over, the id is free again.
    assert_eq!(
        store
            .finish_saml_sign_in("key-2", "corp", "_a-1", T0 + 2000, None, T0 + 1000)
            .await
            .unwrap(),
        SamlFinish::Done
    );

    // A session that cannot be stored undoes the rest.
    assert!(
        store
            .finish_saml_sign_in("key-3", "corp", "_a-3", T0 + 1000, Some(&signed_in), T0)
            .await
            .is_err()
    );
    assert!(store.saml_request("key-3").await.unwrap().is_some());
    assert_eq!(
        store
            .finish_saml_sign_in("key-3", "corp", "_a-3", T0 + 1000, None, T0)
            .await
            .unwrap(),
        SamlFinish::Done
    );

    // An expired request is gone, though its row is not deleted yet.
    let expires = request("key-4", "net-a").expires_at;
    assert_eq!(
        store
            .finish_saml_sign_in("key-4", "corp", "_a-4", T0 + 1000, None, expires)
            .await
            .unwrap(),
        SamlFinish::RequestGone
    );
    assert!(store.saml_request("key-4").await.unwrap().is_some());
}

/// Many finishes of one request at once, and of one assertion through many
/// requests: one wins each time.
pub async fn one_request_and_one_assertion_finished_by_many<S: Store + Clone + 'static>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    store
        .insert_saml_request(&request("key-0", "net-a"), 100, 100)
        .await
        .unwrap();
    let mut finishers = Vec::new();
    for n in 0..WRITERS {
        let store = store.clone();
        let signed_in = session(&ada, &format!("s-{n}"));
        finishers.push(tokio::spawn(async move {
            let assertion = format!("_a-{n}");
            store
                .finish_saml_sign_in("key-0", "corp", &assertion, T0 + 1000, Some(&signed_in), T0)
                .await
                .unwrap()
        }));
    }
    let mut done = 0;
    for f in finishers {
        match f.await.unwrap() {
            SamlFinish::Done => done += 1,
            SamlFinish::RequestGone => {}
            SamlFinish::Replayed => panic!("every assertion id differs"),
        }
    }
    assert_eq!(done, 1, "one request gives one session");

    for n in 0..WRITERS {
        store
            .insert_saml_request(&request(&format!("key-{}", n + 1), "net-a"), 100, 100)
            .await
            .unwrap();
    }
    let mut finishers = Vec::new();
    for n in 0..WRITERS {
        let store = store.clone();
        finishers.push(tokio::spawn(async move {
            let key = format!("key-{}", n + 1);
            store
                .finish_saml_sign_in(&key, "corp", "_a-same", T0 + 1000, None, T0)
                .await
                .unwrap()
        }));
    }
    let mut done = 0;
    for f in finishers {
        match f.await.unwrap() {
            SamlFinish::Done => done += 1,
            SamlFinish::Replayed => {}
            SamlFinish::RequestGone => panic!("every request differs"),
        }
    }
    assert_eq!(done, 1, "one assertion is used once");
}

/// Many starts at one moment from one address and from many: the caps
/// hold.
pub async fn starts_at_one_moment_stay_within_the_caps<S: Store + Clone + 'static>(store: &S) {
    let mut starters = Vec::new();
    for n in 0..WRITERS * 2 {
        let store = store.clone();
        starters.push(tokio::spawn(async move {
            let net = if n % 2 == 0 {
                "net-a".to_owned()
            } else {
                format!("198.51.100.{n}")
            };
            store
                .insert_saml_request(&request(&format!("key-{n}"), &net), 3, 10)
                .await
                .unwrap()
        }));
    }
    let mut stored = Vec::new();
    for (n, s) in starters.into_iter().enumerate() {
        if s.await.unwrap() {
            stored.push(n);
        }
    }
    assert_eq!(stored.len(), 10, "{stored:?}");
    assert!(stored.iter().filter(|n| *n % 2 == 0).count() <= 3);
}
