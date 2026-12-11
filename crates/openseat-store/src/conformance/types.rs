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
        poll_requested_at: None,
        early_polled_at: None,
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

/// C39's cap, in bytes, on a text from outside in an indexed column. The
/// request layer refuses a longer one on every database; the store keeps
/// a text of this length on every database.
pub const INDEXED_TEXT_CAP: usize = 1024;

/// A length well above the cap, and above what one index entry of
/// Postgres holds when the text does not compress (2704 bytes; 3200 were
/// refused in the experiments).
pub const ABOVE_THE_CAP: usize = 4096;

/// `len` bytes of UTF-8 that do not compress: characters drawn from a
/// fixed pseudo-random sequence seeded by `seed`, from ASCII to the last
/// plane, never U+0000 and never a surrogate. The same seed and length
/// give the same text. A database that compresses an index entry before
/// it measures it (Postgres does) cannot make it shorter, so the case
/// below means the same on every database.
pub fn incompressible(seed: &str, len: usize) -> String {
    // SplitMix64, seeded from the bytes of `seed`.
    let mut state = seed.bytes().fold(0x9E37_79B9_7F4A_7C15_u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01B3)
    });
    let mut next = move || {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    };
    let mut text = String::with_capacity(len);
    while text.len() < len {
        let room = len - text.len();
        let r = next();
        let width = match r % 4 {
            _ if room < 4 => 1,
            0 => 1,
            1 => 2,
            2 => 3,
            _ => 4,
        };
        let pick = (r >> 8) as u32;
        let c = match width {
            // Printable ASCII.
            1 => char::from_u32(0x21 + pick % 94),
            2 => char::from_u32(0x80 + pick % (0x800 - 0x80)),
            // Below the surrogates, then above them.
            3 => {
                let n = pick % (0x1_0000 - 0x800 - 0x800);
                char::from_u32(if n < 0xD800 - 0x800 {
                    0x800 + n
                } else {
                    0xE000 + n - (0xD800 - 0x800)
                })
            }
            _ => char::from_u32(0x1_0000 + pick % (0x11_0000 - 0x1_0000)),
        };
        text.push(c.expect("a scalar value"));
    }
    text
}

/// The indexed columns of C39 this case fills, as `table.column`. The
/// other two of C39's list have shorter limits of their own, kept by
/// their types: a space's name (63 bytes) and a variant's name (40).
pub const INDEXED_TEXT_COLUMNS: [&str; 10] = [
    "users.name",
    "groups.name",
    "identities.provider",
    "identities.subject",
    "login_attempts.user_name",
    "spaces.external_name",
    "secrets.name",
    "integrations.name",
    "addresses.value",
    "saml_assertions.assertion_id",
];

/// A text in each of [`INDEXED_TEXT_COLUMNS`], at C39's cap and above it,
/// that does not compress:
///
/// | Length | `Kept` | `Refused` |
/// | --- | --- | --- |
/// | [`INDEXED_TEXT_CAP`] | stored, found, kept unique | the same |
/// | [`ABOVE_THE_CAP`] | stored, found, kept unique | [`StoreError::Invalid`], nothing written, nothing found |
///
/// `expect` is the outcome above the cap; at the cap every store keeps
/// the text. An index of a database may hold no entry that long; its
/// refusal must never look like an outage.
pub async fn long_texts_in_indexed_columns<S: Store>(store: &S, expect: Outcome) {
    let owner = user("owner");
    store.insert_user(&owner).await.unwrap();
    let held = space("held", &owner);
    store.insert_space(&held).await.unwrap();
    texts_of_one_length(store, &owner, &held, INDEXED_TEXT_CAP, Outcome::Kept).await;
    texts_of_one_length(store, &owner, &held, ABOVE_THE_CAP, expect).await;
}

async fn texts_of_one_length<S: Store>(
    store: &S,
    owner: &User,
    held: &crate::model::Space,
    len: usize,
    expect: Outcome,
) {
    use crate::model::{AttemptPolicy, LoginReservation};
    let long = |column: &str| incompressible(&format!("{column}:{len}"), len);
    let what = |column: &str| format!("{column}, {len} bytes");
    for column in INDEXED_TEXT_COLUMNS {
        assert_eq!(long(column).len(), len);
    }

    let name = long("users.name");
    let named = user(&name);
    if kept(
        expect,
        &what("users.name"),
        &store.insert_user(&named).await,
    ) {
        assert_eq!(store.user_by_name(&name).await.unwrap(), Some(named));
    } else {
        nothing_found("users.name", store.user_by_name(&name).await);
    }

    let name = long("groups.name");
    let from_provider = group(&name);
    if kept(
        expect,
        &what("groups.name"),
        &store.insert_group(&from_provider).await,
    ) {
        assert_eq!(
            store.group_by_name(&name).await.unwrap(),
            Some(from_provider.clone())
        );
        // A second group of the same name is refused as taken.
        let again = group(&name);
        assert_eq!(store.insert_group(&again).await, Err(StoreError::NameTaken));
    } else {
        nothing_found("groups.name", store.group_by_name(&name).await);
    }

    for (column, provider, subject) in [
        (
            "identities.provider",
            long("identities.provider"),
            "s".to_owned(),
        ),
        (
            "identities.subject",
            "corp".to_owned(),
            long("identities.subject"),
        ),
    ] {
        let identity = Identity {
            id: IdentityId::new(),
            created_at: T0,
            user_id: owner.id,
            provider: provider.clone(),
            subject: subject.clone(),
        };
        if kept(
            expect,
            &what(column),
            &store.insert_identity(&identity).await,
        ) {
            assert_eq!(
                store
                    .identity_by_subject(&provider, &subject)
                    .await
                    .unwrap(),
                Some(identity)
            );
        } else {
            nothing_found(column, store.identity_by_subject(&provider, &subject).await);
        }
    }

    let name = long("login_attempts.user_name");
    let from: std::net::IpAddr = "192.0.2.9".parse().unwrap();
    let policy = AttemptPolicy {
        free_failures: 3,
        first_delay: 1000,
        max_delay: 3000,
    };
    let reserved = store.reserve_login_attempt(&name, from, T0, policy).await;
    if kept(expect, &what("login_attempts.user_name"), &reserved) {
        assert!(matches!(reserved, Ok(LoginReservation::Allowed(_))));
        let row = store.login_attempt(&name, from).await.unwrap().unwrap();
        assert_eq!(row.user_name, name);
    } else {
        nothing_found(
            "login_attempts.user_name",
            store.login_attempt(&name, from).await,
        );
    }

    let external = long("spaces.external_name");
    let with_external = |name: &str| {
        let mut s = space(name, owner);
        s.external = Some(crate::model::External {
            name: external.clone(),
            id: 0,
        });
        s
    };
    let first = with_external(&format!("first-{len}"));
    if kept(
        expect,
        &what("spaces.external_name"),
        &store.insert_space(&first).await,
    ) {
        assert_eq!(
            store
                .insert_space(&with_external(&format!("second-{len}")))
                .await,
            Err(StoreError::ExternalNameTaken)
        );
    } else {
        assert_eq!(store.space(first.id).await.unwrap(), None);
    }

    let name = long("secrets.name");
    let set = SecretChange::Set {
        name: name.clone(),
        key_id: "key-1".to_owned(),
        ciphertext: b"x".to_vec(),
    };
    let before = store.space(held.id).await.unwrap();
    if kept(
        expect,
        &what("secrets.name"),
        &store.change_secret(held.id, &set, T0 + 1).await,
    ) {
        let stored = store.secret(held.id, &name).await.unwrap().unwrap();
        assert_eq!(stored.name, name);
    } else {
        nothing_found("secrets.name", store.secret(held.id, &name).await);
        assert_eq!(store.space(held.id).await.unwrap(), before);
    }

    let name = long("integrations.name");
    let named = super::integrations::integration(&name);
    if kept(
        expect,
        &what("integrations.name"),
        &store.insert_integration(&named).await,
    ) {
        assert_eq!(store.integration_by_name(&name).await.unwrap(), Some(named));
    } else {
        nothing_found("integrations.name", store.integration_by_name(&name).await);
    }

    let value = long("addresses.value");
    let added = store.insert_address(&alias(held, &value), 100).await;
    if kept(expect, &what("addresses.value"), &added) {
        let found = store.address_by_value(&value).await.unwrap().unwrap();
        assert_eq!(found.value, value);
        assert_eq!(
            store
                .insert_address(&alias(held, &value), 100)
                .await
                .map(|_| ()),
            Err(StoreError::NameTaken)
        );
    } else {
        nothing_found("addresses.value", store.address_by_value(&value).await);
    }

    let assertion = long("saml_assertions.assertion_id");
    let finished = store
        .finish_saml_sign_in("corp", &assertion, T0 + 60_000, None, T0)
        .await;
    if kept(expect, &what("saml_assertions.assertion_id"), &finished) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_incompressible_text_is_valid_varied_and_the_same_each_time() {
        for len in [1, 2, 3, 4, 5, INDEXED_TEXT_CAP, ABOVE_THE_CAP] {
            let text = incompressible("seed", len);
            assert_eq!(text.len(), len);
            assert!(!text.contains('\u{0}'));
            assert_eq!(text, incompressible("seed", len));
        }
        assert_ne!(incompressible("a", 64), incompressible("b", 64));
        let text = incompressible("seed", ABOVE_THE_CAP);
        // Characters of every width, and of the last planes.
        for width in 1..=4 {
            assert!(text.chars().any(|c| c.len_utf8() == width), "{width}");
        }
        assert!(text.chars().any(|c| u32::from(c) >= 0x10_0000));
        // A compressor that looks for repeats finds almost none: nearly
        // every run of four bytes is there once.
        let bytes = text.as_bytes();
        let runs: std::collections::HashSet<&[u8]> = bytes.windows(4).collect();
        assert!(runs.len() * 100 >= (bytes.len() - 3) * 99, "{}", runs.len());
    }
}
