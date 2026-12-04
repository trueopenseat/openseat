//! What sign-in with host accounts needs (stage 3c).

use super::{T0, user};
use crate::model::{AttemptPolicy, Identity, IdentityId, LoginReservations};
use crate::repo::Store;
use std::net::IpAddr;

/// Several counts are taken in one step: all of them, or none while any
/// is in its delay.
pub async fn several_counts_in_one_step<S: Store>(store: &S) {
    let home: IpAddr = "192.0.2.7".parse().unwrap();
    let any: IpAddr = "0.0.0.0".parse().unwrap();
    let two = AttemptPolicy {
        free_failures: 2,
        first_delay: 1000,
        max_delay: 4000,
    };
    let five = AttemptPolicy {
        free_failures: 5,
        first_delay: 1000,
        max_delay: 4000,
    };
    let keys = vec![
        ("host:h:ada".to_owned(), home, five),
        ("host-name:h:ada".to_owned(), any, two),
    ];
    for n in 1..=2 {
        let LoginReservations::Allowed(rows) =
            store.reserve_login_attempts(&keys, T0).await.unwrap()
        else {
            panic!("refused at {n}");
        };
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].user_name, "host:h:ada");
        assert_eq!(rows[0].failures, n);
        assert_eq!(rows[1].client_addr, any);
        assert_eq!(rows[1].failures, n);
    }
    // The second row is in its delay: nothing is counted, the first row
    // included.
    let LoginReservations::Refused(row) = store.reserve_login_attempts(&keys, T0).await.unwrap()
    else {
        panic!("allowed in the delay");
    };
    assert_eq!(row.user_name, "host-name:h:ada");
    assert_eq!(row.next_allowed_at, T0 + 1000);
    let first = store
        .login_attempt("host:h:ada", home)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.failures, 2);
    // After the delay both are counted again.
    let LoginReservations::Allowed(rows) = store
        .reserve_login_attempts(&keys, T0 + 1000)
        .await
        .unwrap()
    else {
        panic!("refused after the delay");
    };
    assert_eq!(rows[0].failures, 3);
    assert_eq!(rows[1].failures, 3);
    assert_eq!(rows[1].next_allowed_at, T0 + 1000 + 2000);
    // A list without the row in its delay is not held back by it.
    let LoginReservations::Allowed(rows) = store
        .reserve_login_attempts(&keys[..1], T0 + 1001)
        .await
        .unwrap()
    else {
        panic!("refused by a row that was not asked for");
    };
    assert_eq!(rows[0].failures, 4);
    // An empty list counts nothing and is allowed.
    assert_eq!(
        store.reserve_login_attempts(&[], T0).await.unwrap(),
        LoginReservations::Allowed(Vec::new())
    );
}

/// The identities of a provider that share the uid or the name of a host
/// account, compared exactly: `_` and `%` are letters here.
pub async fn identities_sharing_a_uid_or_a_name<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    for (at, (provider, subject)) in (T0 + 1..).zip([
        ("host", "1001:ada"),
        ("host", "1002:a_b"),
        ("host", "10011:bob"),
        ("other", "1001:ada"),
    ]) {
        store
            .insert_identity(&Identity {
                id: IdentityId::new(),
                created_at: at,
                user_id: ada.id,
                provider: provider.to_owned(),
                subject: subject.to_owned(),
            })
            .await
            .unwrap();
    }
    let subjects =
        |found: Vec<Identity>| -> Vec<String> { found.into_iter().map(|i| i.subject).collect() };
    let found = store
        .identities_conflicting("host", "1001:", ":carol")
        .await
        .unwrap();
    assert_eq!(subjects(found), ["1001:ada"]);
    let found = store
        .identities_conflicting("host", "1003:", ":ada")
        .await
        .unwrap();
    assert_eq!(subjects(found), ["1001:ada"]);
    let found = store
        .identities_conflicting("host", "1001:", ":bob")
        .await
        .unwrap();
    assert_eq!(subjects(found), ["1001:ada", "10011:bob"]);
    // `_` is a letter, not a pattern.
    let found = store
        .identities_conflicting("host", "9:", ":a%b")
        .await
        .unwrap();
    assert!(found.is_empty());
    let found = store
        .identities_conflicting("host", "", ":a_b")
        .await
        .unwrap();
    assert_eq!(subjects(found), ["1002:a_b"]);
    // Empty prefix and suffix match nothing.
    assert!(
        store
            .identities_conflicting("host", "", "")
            .await
            .unwrap()
            .is_empty()
    );
}
