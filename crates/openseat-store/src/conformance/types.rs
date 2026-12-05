//! Values come back as they were written, whatever the database's types.
//!
//! A second database stores the same values in other column types: flags
//! as booleans, JSON in a text column, names in a collation of its own.
//! These cases fail where a type, a collation or a JSON column changes a
//! value on its way in or out.

use super::Outcome;
use super::runs::run;
use super::schedules::stored_version;
use super::{T0, alias, bundle, deployment, device_code, generated_address, group, space, token};
use super::{user, version};
use crate::model::{Identity, IdentityId, SamlFinish};
use crate::model::{SamlCaps, SamlRequest, SecretChange, SpaceKind, User};
use crate::repo::{Store, StoreError};
use openseat_types::event::Event;
use serde_json::json;

/// A text with a character of each of the 17 planes of Unicode, and the
/// characters on either side of the surrogates and at the end of the first
/// plane.
pub(crate) fn every_plane() -> String {
    let mut text: String = (0..=16u32)
        .map(|plane| char::from_u32((plane << 16) | 0x0100).expect("a scalar value"))
        .collect();
    text.push_str("\u{D7FF}\u{E000}\u{FFFD}\u{FFFF}é😀\u{10FFFF}");
    text
}

/// Names in the order of their bytes in UTF-8. `e` with a combining accent
/// is not `é`, and sorts before it.
const BY_BYTES: [&str; 7] = ["B", "Z", "_x", "a", "b", "e\u{301}", "é"];

/// The names of [`BY_BYTES`] in an order that is not theirs.
fn shuffled() -> [&'static str; 7] {
    [
        BY_BYTES[3],
        BY_BYTES[6],
        BY_BYTES[0],
        BY_BYTES[5],
        BY_BYTES[2],
        BY_BYTES[4],
        BY_BYTES[1],
    ]
}

/// JSON whose text a JSON column of a database would change: keys out of
/// order, a long key before a short one, `1e-7`, integers at the edges of
/// 64 bits, and strings with an escaped NUL, every plane and a text that
/// is itself JSON with a duplicate key.
fn awkward_json() -> serde_json::Value {
    json!({
        "long_key": 1,
        "k": 2,
        "b": { "z": [1.10, 1e-7, 0.1, -0.0], "a": null },
        "max": u64::MAX,
        "min": i64::MIN,
        "nul": "a\u{0}b",
        "planes": every_plane(),
        "dup": "{\"a\":1,\"a\":2}",
        "empty": ""
    })
}

/// Integers, texts, bytes and JSON are read back as written.
pub async fn values_come_back_as_written<S: Store>(store: &S) {
    // The largest integer, an empty text and every plane, with every flag
    // of a user set.
    let mut ada = user(&every_plane());
    ada.email = Some(String::new());
    ada.otp_expires_at = Some(i64::MAX);
    ada.must_change_password = true;
    ada.disabled = true;
    ada.mail_off = true;
    ada.email_verified = false;
    store.insert_user(&ada).await.unwrap();
    assert_eq!(store.user(ada.id).await.unwrap().as_ref(), Some(&ada));
    assert_eq!(
        store.user_by_name(&every_plane()).await.unwrap().as_ref(),
        Some(&ada)
    );
    let mut flipped = User {
        email: Some(every_plane()),
        otp_expires_at: Some(i64::MIN),
        must_change_password: false,
        disabled: false,
        mail_off: false,
        email_verified: true,
        ..ada.clone()
    };
    flipped = store.update_user(&flipped).await.unwrap();
    assert_eq!(store.user(ada.id).await.unwrap(), Some(flipped));

    // A token's label, empty and of every plane.
    let mut empty = token(&ada, "hash-1");
    empty.label = String::new();
    empty.expires_at = i64::MAX;
    store.insert_token(&empty).await.unwrap();
    assert_eq!(store.token(empty.id).await.unwrap(), Some(empty));
    let mut planes = token(&ada, "hash-2");
    planes.label = every_plane();
    store.insert_token(&planes).await.unwrap();
    assert_eq!(store.token(planes.id).await.unwrap(), Some(planes));

    // Every byte value, in a sealed value.
    let sales = space("sales", &ada);
    store.insert_space(&sales).await.unwrap();
    let every_byte: Vec<u8> = (0..=255u8).chain((0..=255u8).rev()).collect();
    let set = SecretChange::Set {
        name: every_plane(),
        key_id: String::new(),
        ciphertext: every_byte.clone(),
    };
    store.change_secret(sales.id, &set, T0 + 1).await.unwrap();
    let secret = store
        .secret(sales.id, &every_plane())
        .await
        .unwrap()
        .expect("the secret is stored");
    assert_eq!(secret.ciphertext, every_byte);
    assert_eq!(secret.key_id, "");

    // A bundle of the largest size.
    let mut files = bundle(&sales, "sha256:aaaa");
    files.size = i64::MAX;
    store.insert_bundle(&files).await.unwrap();
    assert_eq!(store.bundle(files.id).await.unwrap(), Some(files.clone()));

    // JSON: the text read back is the text written.
    let mut event = Event::new("space.created", T0);
    event.space_id = Some(sales.id);
    event.detail = awkward_json();
    store
        .insert_events(std::slice::from_ref(&event))
        .await
        .unwrap();
    let read = store.list_events(Some(sales.id), None, 10).await.unwrap();
    assert_eq!(read.len(), 1);
    assert_eq!(
        serde_json::to_string(&read[0].detail).unwrap(),
        serde_json::to_string(&event.detail).unwrap()
    );
    assert_eq!(read[0], event);
    let stored = store.insert_version(&version(&files)).await.unwrap();
    let mut given = run(&stored, &ada);
    let serde_json::Value::Object(params) = awkward_json() else {
        unreachable!("an object")
    };
    given.params = Some(params);
    given.params_given = true;
    store.insert_run(&given).await.unwrap();
    let read = store.run(given.id).await.unwrap().unwrap();
    assert_eq!(
        serde_json::to_string(&read.params).unwrap(),
        serde_json::to_string(&given.params).unwrap()
    );
    assert_eq!(read, given);
}

/// Every flag the store keeps is read back as written, set and clear.
pub async fn every_flag_both_ways<S: Store>(store: &S) {
    use crate::model::Source;
    use openseat_types::api::sources::FollowStop;

    // A user's four flags, each set and clear in turn.
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    for n in 0..4 {
        let mut next = store.user(ada.id).await.unwrap().unwrap();
        next.must_change_password = n == 0;
        next.disabled = n == 1;
        next.mail_off = n == 2;
        next.email_verified = n == 3;
        let stored = store.update_user(&next).await.unwrap();
        assert_eq!(store.user(ada.id).await.unwrap(), Some(stored));
    }

    // A token, a device code and a waiting sign-in, each both ways.
    for on in [true, false] {
        let mut t = token(&ada, &format!("token-{on}"));
        t.interactive = on;
        store.insert_token(&t).await.unwrap();
        assert_eq!(store.token(t.id).await.unwrap(), Some(t));

        let mut code = device_code(&format!("device-{on}"), &format!("user-{on}"));
        code.fresh = on;
        store.insert_device_code(&code).await.unwrap();
        assert_eq!(store.device_code(code.id).await.unwrap(), Some(code));

        let request = SamlRequest {
            key: format!("key-{on}"),
            provider_id: "corp".to_owned(),
            nonce_hash: format!("nonce-{on}"),
            request_id: format!("_req-{on}"),
            tracker: (0..=255u8).collect(),
            return_to: "/".to_owned(),
            fresh: on,
            reauth_device: None,
            reauth_user: None,
            client_net: "net".to_owned(),
            client_prefix: "prefix".to_owned(),
            created_at: T0,
            expires_at: T0 + 600_000,
        };
        let caps = SamlCaps {
            per_net: 10,
            per_prefix: 10,
            total: 10,
        };
        store.insert_saml_request(&request, caps).await.unwrap();
        assert_eq!(
            store.saml_request(&request.key).await.unwrap(),
            Some(request)
        );
    }

    // The primary address, moved to an alias and back.
    let mut nightly = space("nightly", &ada);
    nightly.kind = SpaceKind::Job;
    nightly.settings.job.schedule = Some("0 7 * * *".to_owned());
    store.insert_space(&nightly).await.unwrap();
    let generated = generated_address(store, &nightly).await;
    assert!(generated.is_primary);
    store
        .insert_address(&alias(&nightly, "night"), 5)
        .await
        .unwrap();
    let primary = store
        .set_primary_address(nightly.id, "night", T0 + 1)
        .await
        .unwrap()
        .unwrap();
    assert!(primary.is_primary);
    let generated = store.address(generated.id).await.unwrap().unwrap();
    assert!(!generated.is_primary);

    // A deployment that keeps the settings, and one that does not.
    let v1 = stored_version(store, &nightly).await;
    let files = store.bundle(v1.bundle_id).await.unwrap().unwrap();
    for keep in [true, false] {
        let mut d = deployment(&files, &ada);
        d.keep_settings = keep;
        store.lock_space(&d).await.unwrap();
        assert_eq!(store.deployment(d.id).await.unwrap().as_ref(), Some(&d));
        d.state = crate::model::DeploymentState::Failed;
        store
            .update_deployment(&d, crate::model::DeploymentState::Queued)
            .await
            .unwrap();
    }

    // A run with its values given, and one without.
    for given in [true, false] {
        let mut r = run(&v1, &ada);
        r.params_given = given;
        store.insert_run(&r).await.unwrap();
        assert_eq!(store.run(r.id).await.unwrap(), Some(r));
    }

    // A schedule paused and resumed.
    for paused in [true, false] {
        let row = store
            .set_schedule_paused(nightly.id, "", paused, T0 + 2)
            .await
            .unwrap()
            .expect("a schedule");
        assert_eq!(row.paused, paused);
        assert_eq!(store.schedule(nightly.id).await.unwrap(), Some(row));
    }

    // Self-access on and off.
    for on in [true, false] {
        store.set_self_access(nightly.id, on, T0 + 3).await.unwrap();
        assert_eq!(store.space_hub(nightly.id).await.unwrap().self_access, on);
    }

    // A source followed, given up on, and no longer followed.
    let github = super::integrations::integration("github");
    store.insert_integration(&github).await.unwrap();
    let source = Source {
        space_id: nightly.id,
        created_at: T0,
        updated_at: T0,
        revision: 1,
        integration_id: github.id,
        repository: "acme/analytics".to_owned(),
        git_ref: "main".to_owned(),
        path: ".".to_owned(),
        set_by: ada.id,
        set_at: T0,
        follow: true,
        tried_commit: None,
        tries: 0,
        tried_given_up: false,
        stopped_reason: None,
    };
    let stored = store.put_source(&source).await.unwrap();
    assert!(stored.follow && !stored.tried_given_up);
    assert_eq!(store.source(nightly.id).await.unwrap(), Some(stored));
    store
        .note_tried_commit(nightly.id, "c1", T0 + 4)
        .await
        .unwrap();
    assert!(
        store
            .give_up_tried_commit(nightly.id, "c1", T0 + 5)
            .await
            .unwrap()
    );
    let given_up = store.source(nightly.id).await.unwrap().unwrap();
    assert!(given_up.follow && given_up.tried_given_up);
    let stopped = store
        .stop_following(nightly.id, None, FollowStop::Unfollowed, T0 + 6)
        .await
        .unwrap()
        .expect("following stops");
    assert!(!stopped.follow && stopped.tried_given_up);
    assert_eq!(store.source(nightly.id).await.unwrap(), Some(stopped));
}

/// Names are listed in the order of their bytes, and are equal only when
/// their bytes are.
pub async fn names_are_ordered_by_bytes<S: Store>(store: &S) {
    let owner = user("owner-of-the-secrets");
    store.insert_user(&owner).await.unwrap();
    let sales = space("sales", &owner);
    store.insert_space(&sales).await.unwrap();
    for name in shuffled() {
        store.insert_user(&user(name)).await.unwrap();
        store.insert_group(&group(name)).await.unwrap();
        let set = SecretChange::Set {
            name: name.to_owned(),
            key_id: "key-1".to_owned(),
            ciphertext: vec![1],
        };
        store.change_secret(sales.id, &set, T0 + 1).await.unwrap();
    }
    let users: Vec<String> = store
        .list_users()
        .await
        .unwrap()
        .into_iter()
        .map(|u| u.name)
        .filter(|n| n != &owner.name)
        .collect();
    assert_eq!(users, BY_BYTES);
    let numbered: Vec<String> = store
        .list_users_numbered()
        .await
        .unwrap()
        .into_iter()
        .map(|(u, _)| u.name)
        .filter(|n| n != &owner.name)
        .collect();
    assert_eq!(numbered, BY_BYTES);
    let groups: Vec<String> = store
        .list_groups()
        .await
        .unwrap()
        .into_iter()
        .map(|g| g.name)
        .collect();
    assert_eq!(groups, BY_BYTES);
    let secrets: Vec<String> = store
        .list_secrets(sales.id)
        .await
        .unwrap()
        .into_iter()
        .map(|s| s.name)
        .collect();
    assert_eq!(secrets, BY_BYTES);

    // Equal only by bytes: neither case nor accents are folded.
    for (asked, found) in [("b", "b"), ("e\u{301}", "e\u{301}"), ("é", "é")] {
        let got = store.user_by_name(asked).await.unwrap().unwrap();
        assert_eq!(got.name, found);
    }
    for missing in ["A", "_X", "e", "\u{c9}", "b "] {
        assert_eq!(
            store.user_by_name(missing).await.unwrap(),
            None,
            "{missing}"
        );
    }
}

/// Whether a write was kept as `expect` says: `true` when it was stored,
/// `false` when it was refused as [`StoreError::Invalid`]. Any other
/// answer, or the other of the two, fails the case.
fn kept<T: std::fmt::Debug>(expect: Outcome, what: &str, written: &Result<T, StoreError>) -> bool {
    match (expect, written) {
        (Outcome::Kept, Ok(_)) => true,
        (Outcome::Refused, Err(StoreError::Invalid(_))) => false,
        (expect, other) => panic!("{what}: expected {expect:?}, got {other:?}"),
    }
}

/// A read by a value that cannot be stored finds nothing, or is refused
/// as [`StoreError::Invalid`].
fn nothing_found<T: std::fmt::Debug>(what: &str, read: Result<Option<T>, StoreError>) {
    match read {
        Ok(None) | Err(StoreError::Invalid(_)) => {}
        other => panic!("{what}: a value that was refused is found: {other:?}"),
    }
}

/// A text that holds U+0000, in each place that outside input fills, is
/// stored and read back as it is, or refused with [`StoreError::Invalid`]
/// and nothing written, as `expect` says. A database's refusal of the
/// character must never look like an outage.
pub async fn a_text_with_nul<S: Store>(store: &S, expect: Outcome) {
    let nul = "nul\u{0}name";
    let named = user(nul);
    if kept(expect, "a user's name", &store.insert_user(&named).await) {
        assert_eq!(store.user(named.id).await.unwrap().as_ref(), Some(&named));
        assert_eq!(
            store.user_by_name(nul).await.unwrap().as_ref(),
            Some(&named)
        );
        assert_eq!(store.user_by_name("nul").await.unwrap(), None);
    } else {
        assert_eq!(store.user(named.id).await.unwrap(), None);
        nothing_found("a user's name", store.user_by_name(nul).await);
    }

    // An update changes the row whole, or not at all.
    let plain = user("plain");
    store.insert_user(&plain).await.unwrap();
    let mut changed = plain.clone();
    changed.email = Some("\u{0}".to_owned());
    let written = store.update_user(&changed).await;
    if kept(expect, "a user's address", &written) {
        assert_eq!(store.user(plain.id).await.unwrap(), written.ok());
    } else {
        assert_eq!(store.user(plain.id).await.unwrap(), Some(plain.clone()));
    }

    // A group's name and an identity's subject, as a provider sends them.
    let from_provider = group(nul);
    if kept(
        expect,
        "a group's name",
        &store.insert_group(&from_provider).await,
    ) {
        assert_eq!(store.group_by_name(nul).await.unwrap(), Some(from_provider));
    } else {
        nothing_found("a group's name", store.group_by_name(nul).await);
    }
    let identity = Identity {
        id: IdentityId::new(),
        created_at: T0,
        user_id: plain.id,
        provider: "corp".to_owned(),
        subject: nul.to_owned(),
    };
    if kept(expect, "a subject", &store.insert_identity(&identity).await) {
        assert_eq!(
            store.identity_by_subject("corp", nul).await.unwrap(),
            Some(identity)
        );
    } else {
        nothing_found("a subject", store.identity_by_subject("corp", nul).await);
    }

    // An external name, as a client of another program sends it.
    let mut report = space("report", &plain);
    report.external = Some(crate::model::External {
        name: nul.to_owned(),
        id: 0,
    });
    if kept(
        expect,
        "an external name",
        &store.insert_space(&report).await,
    ) {
        let stored = store.space(report.id).await.unwrap().unwrap();
        assert_eq!(stored.external.map(|e| e.name).as_deref(), Some(nul));
    } else {
        assert_eq!(store.space(report.id).await.unwrap(), None);
    }
}

/// A text of several kilobytes, in each indexed column that outside input
/// fills, is stored, found and kept unique, or refused with
/// [`StoreError::Invalid`] and nothing written, as `expect` says. An index
/// of a database may hold no entry that long; its refusal must never look
/// like an outage.
pub async fn long_texts_in_indexed_columns<S: Store>(store: &S, expect: Outcome) {
    // 8 KiB of text, with characters of every plane among it.
    let long = |tag: &str| {
        let mut text = format!("{tag}-");
        while text.len() < 8192 {
            text.push_str(&every_plane());
        }
        text
    };
    let owner = user("owner");
    store.insert_user(&owner).await.unwrap();

    let name = long("user");
    let named = user(&name);
    if kept(expect, "a long user name", &store.insert_user(&named).await) {
        assert_eq!(store.user_by_name(&name).await.unwrap(), Some(named));
    } else {
        nothing_found("a long user name", store.user_by_name(&name).await);
    }

    let name = long("group");
    let from_provider = group(&name);
    if kept(
        expect,
        "a long group name",
        &store.insert_group(&from_provider).await,
    ) {
        assert_eq!(
            store.group_by_name(&name).await.unwrap(),
            Some(from_provider.clone())
        );
        // A second group of the same name is refused as taken.
        let mut again = group(&name);
        again.id = openseat_types::id::GroupId::new();
        assert_eq!(store.insert_group(&again).await, Err(StoreError::NameTaken));
    } else {
        nothing_found("a long group name", store.group_by_name(&name).await);
    }

    let subject = long("subject");
    let identity = Identity {
        id: IdentityId::new(),
        created_at: T0,
        user_id: owner.id,
        provider: "corp".to_owned(),
        subject: subject.clone(),
    };
    if kept(
        expect,
        "a long subject",
        &store.insert_identity(&identity).await,
    ) {
        assert_eq!(
            store.identity_by_subject("corp", &subject).await.unwrap(),
            Some(identity)
        );
    } else {
        nothing_found(
            "a long subject",
            store.identity_by_subject("corp", &subject).await,
        );
    }

    let external = long("external");
    let with_external = |name: &str| {
        let mut s = space(name, &owner);
        s.external = Some(crate::model::External {
            name: external.clone(),
            id: 0,
        });
        s
    };
    let first = with_external("first");
    if kept(
        expect,
        "a long external name",
        &store.insert_space(&first).await,
    ) {
        assert_eq!(
            store.insert_space(&with_external("second")).await,
            Err(StoreError::ExternalNameTaken)
        );
    } else {
        assert_eq!(store.space(first.id).await.unwrap(), None);
    }

    let assertion = long("assertion");
    let finished = store
        .finish_saml_sign_in("corp", &assertion, T0 + 60_000, None, T0)
        .await;
    if kept(expect, "a long assertion id", &finished) {
        assert_eq!(finished, Ok(SamlFinish::Done));
        assert_eq!(
            store
                .finish_saml_sign_in("corp", &assertion, T0 + 60_000, None, T0 + 1)
                .await,
            Ok(SamlFinish::Replayed),
            "a long assertion id is found again"
        );
    }
}
