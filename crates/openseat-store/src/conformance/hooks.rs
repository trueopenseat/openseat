//! The hooks of a space and the marks of an early poll (webhooks, W1;
//! design `webhooks.md`, C6, C18, C21, C22, C23, C26).

use super::integrations::integration;
use super::runs::run;
use super::schedules::stored_version;
use super::{T0, space, user};
use crate::model::{HookCounted, HookMade, HookRotation, PollMarked, Source, SpaceHook, User};
use crate::repo::{Store, StoreError};
use openseat_types::api::hooks::HookKind;
use openseat_types::api::sources::FollowStop;
use openseat_types::id::{HookId, SpaceId};

const HOUR: i64 = 3_600_000;

/// A run hook of `space`, made by `by`, whose secret has the hash `hash`.
pub fn run_hook(space: SpaceId, by: &User, label: &str, hash: &str) -> SpaceHook {
    SpaceHook {
        id: HookId::new(),
        space_id: space,
        kind: HookKind::Run,
        label: label.to_owned(),
        created_at: T0,
        created_by: by.id,
        expires_at: None,
        secret_hash: Some(hash.to_owned()),
        secret_key_id: None,
        secret_ciphertext: None,
        params: None,
        variant: None,
        window_hour: 0,
        window_count: 0,
        last_called_at: None,
        last_outcome: None,
        expiring_told: false,
    }
}

/// A push hook of `space`, whose secret is sealed.
pub fn git_hook(space: SpaceId, by: &User, label: &str) -> SpaceHook {
    SpaceHook {
        kind: HookKind::Git,
        secret_hash: None,
        secret_key_id: Some("k1".to_owned()),
        secret_ciphertext: Some(vec![1, 2, 3]),
        ..run_hook(space, by, label, "unused")
    }
}

pub(super) fn source_of(
    space: SpaceId,
    integration: &crate::model::Integration,
    by: &User,
) -> Source {
    Source {
        space_id: space,
        created_at: T0,
        updated_at: T0,
        revision: 1,
        integration_id: integration.id,
        repository: "acme/analytics".to_owned(),
        git_ref: "main".to_owned(),
        path: ".".to_owned(),
        set_by: by.id,
        set_at: T0,
        follow: true,
        tried_commit: None,
        tries: 0,
        tried_given_up: false,
        stopped_reason: None,
        poll_requested_at: None,
        early_polled_at: None,
    }
}

pub async fn hooks_are_made_within_their_limits<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let report = space("report", &ada);
    store.insert_space(&report).await.unwrap();
    let other = space("other", &ada);
    store.insert_space(&other).await.unwrap();

    // Three run hooks fit a limit of three; the fourth is refused.
    let mut made = Vec::new();
    for n in 0..3 {
        let hook = run_hook(report.id, &ada, &format!("h{n}"), &format!("hash{n}"));
        assert_eq!(store.insert_hook(&hook, 3).await.unwrap(), HookMade::Made);
        made.push(hook);
    }
    let fourth = run_hook(report.id, &ada, "h3", "hash3");
    assert_eq!(
        store.insert_hook(&fourth, 3).await.unwrap(),
        HookMade::TooMany
    );
    assert_eq!(store.hook(fourth.id).await.unwrap(), None);
    // The same insert, repeated, is the same answer and one row.
    assert_eq!(
        store.insert_hook(&made[0], 3).await.unwrap(),
        HookMade::Made
    );
    assert_eq!(store.hooks_of_space(report.id).await.unwrap().len(), 3);
    // The same id with other values is a clash.
    let mut changed = made[0].clone();
    changed.label = "changed".to_owned();
    assert!(store.insert_hook(&changed, 3).await.is_err());
    // The limit is for run hooks of a space: another space has its own.
    let there = run_hook(other.id, &ada, "x", "hash-x");
    assert_eq!(store.insert_hook(&there, 3).await.unwrap(), HookMade::Made);

    // One secret, one hook.
    let same = run_hook(other.id, &ada, "y", "hash0");
    assert_eq!(
        store.insert_hook(&same, 3).await,
        Err(StoreError::NameTaken)
    );

    // Whom and what is missing.
    let stranger = user("stranger");
    assert_eq!(
        store
            .insert_hook(&run_hook(report.id, &stranger, "z", "hash-z"), 3)
            .await,
        Err(StoreError::NotFound)
    );
    assert_eq!(
        store
            .insert_hook(&run_hook(SpaceId::new(), &ada, "z", "hash-z"), 3)
            .await,
        Err(StoreError::NotFound)
    );

    // One push hook a space, which the limit of run hooks does not count.
    let git = git_hook(report.id, &ada, "push");
    assert_eq!(store.insert_hook(&git, 3).await.unwrap(), HookMade::Made);
    assert_eq!(
        store
            .insert_hook(&git_hook(report.id, &ada, "push2"), 3)
            .await
            .unwrap(),
        HookMade::TooMany
    );
    assert_eq!(store.hooks_of_space(report.id).await.unwrap().len(), 4);

    // Reads: by id and by the hash of the secret.
    let read = store.hook(made[1].id).await.unwrap().unwrap();
    assert_eq!(read, made[1]);
    assert_eq!(
        store.hook_by_secret_hash("hash2").await.unwrap(),
        Some(made[2].clone())
    );
    assert_eq!(store.hook_by_secret_hash("nope").await.unwrap(), None);
    let stored_git = store.hook(git.id).await.unwrap().unwrap();
    assert_eq!(stored_git.secret_hash, None);
    assert_eq!(stored_git.secret_ciphertext, Some(vec![1, 2, 3]));
    assert_eq!(store.hook(HookId::new()).await.unwrap(), None);

    // Parameters and variant are kept as written.
    let mut with_params = run_hook(other.id, &ada, "params", "hash-p");
    with_params.params = Some(
        serde_json::json!({"n": 1, "s": "a"})
            .as_object()
            .unwrap()
            .clone(),
    );
    with_params.variant = Some("v1".to_owned());
    with_params.expires_at = Some(T0 + 5);
    store.insert_hook(&with_params, 3).await.unwrap();
    assert_eq!(
        store.hook(with_params.id).await.unwrap(),
        Some(with_params.clone())
    );

    // Deleting returns the row once.
    assert_eq!(
        store.delete_hook(made[0].id).await.unwrap(),
        Some(made[0].clone())
    );
    assert_eq!(store.delete_hook(made[0].id).await.unwrap(), None);
    assert_eq!(store.insert_hook(&fourth, 3).await.unwrap(), HookMade::Made);
}

pub async fn a_hook_is_rotated_by_its_kind<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let bob = user("bob");
    store.insert_user(&bob).await.unwrap();
    let report = space("report", &ada);
    store.insert_space(&report).await.unwrap();
    let run_h = run_hook(report.id, &ada, "run", "h1");
    let git = git_hook(report.id, &ada, "push");
    store.insert_hook(&run_h, 10).await.unwrap();
    store.insert_hook(&git, 10).await.unwrap();
    store.tell_hook_expiring(run_h.id).await.unwrap();

    // A run hook takes a hash, and the creator becomes the rotator.
    let rotated = store
        .rotate_hook(
            run_h.id,
            &HookRotation {
                created_by: bob.id,
                secret_hash: Some("h2".to_owned()),
                secret_key_id: None,
                secret_ciphertext: None,
                expires_at: Some(T0 + 9),
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rotated.created_by, bob.id);
    assert_eq!(rotated.secret_hash.as_deref(), Some("h2"));
    assert_eq!(rotated.expires_at, Some(T0 + 9));
    assert!(!rotated.expiring_told, "a new secret is told again");
    assert_eq!(store.hook_by_secret_hash("h1").await.unwrap(), None);
    assert_eq!(
        store.hook_by_secret_hash("h2").await.unwrap().map(|h| h.id),
        Some(run_h.id)
    );

    // A secret of the other kind's shape is not written.
    let wrong = HookRotation {
        created_by: ada.id,
        secret_hash: None,
        secret_key_id: Some("k2".to_owned()),
        secret_ciphertext: Some(vec![9]),
        expires_at: None,
    };
    assert_eq!(store.rotate_hook(run_h.id, &wrong).await.unwrap(), None);
    assert_eq!(
        store.hook(run_h.id).await.unwrap().unwrap().secret_hash,
        Some("h2".to_owned())
    );

    // A push hook takes a sealed secret.
    let sealed = store.rotate_hook(git.id, &wrong).await.unwrap().unwrap();
    assert_eq!(sealed.secret_key_id.as_deref(), Some("k2"));
    assert_eq!(sealed.secret_ciphertext, Some(vec![9]));
    assert_eq!(sealed.secret_hash, None);
    let hash = HookRotation {
        created_by: ada.id,
        secret_hash: Some("h3".to_owned()),
        secret_key_id: None,
        secret_ciphertext: None,
        expires_at: None,
    };
    assert_eq!(store.rotate_hook(git.id, &hash).await.unwrap(), None);

    // A hash that another hook has is refused; a hook that is gone is none.
    let second = run_hook(report.id, &ada, "run2", "h4");
    store.insert_hook(&second, 10).await.unwrap();
    let clash = HookRotation {
        secret_hash: Some("h2".to_owned()),
        ..hash.clone()
    };
    assert_eq!(
        store.rotate_hook(second.id, &clash).await,
        Err(StoreError::NameTaken)
    );
    assert_eq!(store.rotate_hook(HookId::new(), &hash).await.unwrap(), None);

    // The hooks whose secret is sealed, for rotating keys.
    let sealed_hooks = store.sealed_hooks().await.unwrap();
    assert_eq!(sealed_hooks.len(), 1);
    assert_eq!(sealed_hooks[0].id, git.id);
    assert!(
        store
            .reseal_hook(git.id, "k2", "k3", &[7, 7])
            .await
            .unwrap()
    );
    assert!(
        !store.reseal_hook(git.id, "k2", "k4", &[8]).await.unwrap(),
        "the old key is not the key any more"
    );
    assert!(
        !store.reseal_hook(run_h.id, "k2", "k3", &[1]).await.unwrap(),
        "a run hook has no sealed secret"
    );
    let after = store.hook(git.id).await.unwrap().unwrap();
    assert_eq!(after.secret_key_id.as_deref(), Some("k3"));
    assert_eq!(after.secret_ciphertext, Some(vec![7, 7]));
}

pub async fn calls_are_counted_by_the_hour<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let report = space("report", &ada);
    store.insert_space(&report).await.unwrap();
    let hook = run_hook(report.id, &ada, "run", "h1");
    store.insert_hook(&hook, 10).await.unwrap();

    let hour = (T0 / HOUR) * HOUR;
    for want in 1..=3 {
        assert_eq!(
            store.count_hook_call(hook.id, hour, 3).await.unwrap(),
            HookCounted::Counted { count: want }
        );
    }
    assert_eq!(
        store.count_hook_call(hook.id, hour, 3).await.unwrap(),
        HookCounted::AtLimit
    );
    // Nothing was written by the refused call.
    assert_eq!(store.hook(hook.id).await.unwrap().unwrap().window_count, 3);
    // A limit of nothing admits nothing; the next hour starts again.
    assert_eq!(
        store
            .count_hook_call(hook.id, hour + HOUR, 0)
            .await
            .unwrap(),
        HookCounted::AtLimit
    );
    assert_eq!(
        store
            .count_hook_call(hook.id, hour + HOUR, 3)
            .await
            .unwrap(),
        HookCounted::Counted { count: 1 }
    );
    let stored = store.hook(hook.id).await.unwrap().unwrap();
    assert_eq!((stored.window_hour, stored.window_count), (hour + HOUR, 1));
    // A call counted for an hour before the window's is in the window: the
    // count does not start over and the window does not go back.
    assert_eq!(
        store.count_hook_call(hook.id, hour, 3).await.unwrap(),
        HookCounted::Counted { count: 2 }
    );
    let stored = store.hook(hook.id).await.unwrap().unwrap();
    assert_eq!((stored.window_hour, stored.window_count), (hour + HOUR, 2));
    assert_eq!(
        store.count_hook_call(hook.id, hour, 3).await.unwrap(),
        HookCounted::Counted { count: 3 }
    );
    assert_eq!(
        store.count_hook_call(hook.id, hour, 3).await.unwrap(),
        HookCounted::AtLimit
    );
    assert_eq!(
        store.count_hook_call(HookId::new(), hour, 3).await.unwrap(),
        HookCounted::NoHook
    );

    // The outcome of a call is recorded once a second.
    assert!(
        store
            .record_hook_outcome(hook.id, "started", T0)
            .await
            .unwrap()
    );
    assert!(
        !store
            .record_hook_outcome(hook.id, "refused", T0 + 999)
            .await
            .unwrap()
    );
    assert!(
        store
            .record_hook_outcome(hook.id, "refused", T0 + 1000)
            .await
            .unwrap()
    );
    let stored = store.hook(hook.id).await.unwrap().unwrap();
    assert_eq!(stored.last_called_at, Some(T0 + 1000));
    assert_eq!(stored.last_outcome.as_deref(), Some("refused"));
    assert!(
        !store
            .record_hook_outcome(HookId::new(), "started", T0)
            .await
            .unwrap()
    );

    // Run hooks that expire soon are told once.
    let mut soon = run_hook(report.id, &ada, "soon", "h2");
    soon.expires_at = Some(T0 + 100);
    let mut later = run_hook(report.id, &ada, "later", "h3");
    later.expires_at = Some(T0 + 10_000);
    store.insert_hook(&soon, 10).await.unwrap();
    store.insert_hook(&later, 10).await.unwrap();
    let ids = |hooks: Vec<SpaceHook>| hooks.into_iter().map(|h| h.id).collect::<Vec<_>>();
    assert_eq!(
        ids(store.run_hooks_expiring(T0 + 500).await.unwrap()),
        [soon.id]
    );
    assert_eq!(
        ids(store.run_hooks_expiring(T0 + 20_000).await.unwrap()),
        [soon.id, later.id]
    );
    assert!(store.tell_hook_expiring(soon.id).await.unwrap());
    assert!(!store.tell_hook_expiring(soon.id).await.unwrap());
    assert_eq!(
        ids(store.run_hooks_expiring(T0 + 20_000).await.unwrap()),
        [later.id]
    );
}

pub async fn counting_calls_at_once<S: Store + Clone + 'static>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let report = space("report", &ada);
    store.insert_space(&report).await.unwrap();
    let hook = run_hook(report.id, &ada, "run", "h1");
    store.insert_hook(&hook, 10).await.unwrap();
    let hour = (T0 / HOUR) * HOUR;
    let mut tasks = Vec::new();
    for _ in 0..12 {
        let store = store.clone();
        let id = hook.id;
        tasks.push(tokio::spawn(async move {
            store.count_hook_call(id, hour, 5).await.unwrap()
        }));
    }
    let mut counted = 0;
    let mut refused = 0;
    for task in tasks {
        match task.await.unwrap() {
            HookCounted::Counted { .. } => counted += 1,
            HookCounted::AtLimit => refused += 1,
            HookCounted::NoHook => panic!("the hook is there"),
        }
    }
    assert_eq!((counted, refused), (5, 7));
    assert_eq!(store.hook(hook.id).await.unwrap().unwrap().window_count, 5);
}

pub async fn the_poll_mark_is_outside_the_sources_revision<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let sales = space("sales", &ada);
    store.insert_space(&sales).await.unwrap();
    let github = integration("github");
    store.insert_integration(&github).await.unwrap();

    // No source, no mark.
    assert_eq!(
        store.request_poll(sales.id, T0).await.unwrap(),
        PollMarked::NoSource
    );
    assert!(!store.claim_early_poll(sales.id, T0, 60_000).await.unwrap());

    let stored = store
        .put_source(&source_of(sales.id, &github, &ada))
        .await
        .unwrap();
    assert_eq!(stored.revision, 1);
    assert_eq!(
        (stored.poll_requested_at, stored.early_polled_at),
        (None, None)
    );

    // A mark is set once, and a second request leaves it as it was.
    assert_eq!(
        store.request_poll(sales.id, T0 + 10).await.unwrap(),
        PollMarked::Requested
    );
    assert_eq!(
        store.request_poll(sales.id, T0 + 20).await.unwrap(),
        PollMarked::Coalesced
    );
    let marked = store.source(sales.id).await.unwrap().unwrap();
    assert_eq!(marked.poll_requested_at, Some(T0 + 10));
    // C23: the mark did not change the revision, nor the time of an update.
    assert_eq!(marked.revision, stored.revision);
    assert_eq!(marked.updated_at, stored.updated_at);

    // The follower sees the mark in the list of sources it reads.
    let followed = store.followed_sources().await.unwrap();
    assert_eq!(followed.len(), 1);
    assert_eq!(followed[0].poll_requested_at, Some(T0 + 10));

    // Claiming takes the mark and records the time of the early poll.
    assert!(
        store
            .claim_early_poll(sales.id, T0 + 100, 60_000)
            .await
            .unwrap()
    );
    assert!(
        !store
            .claim_early_poll(sales.id, T0 + 101, 60_000)
            .await
            .unwrap(),
        "no mark, nothing to claim"
    );
    let claimed = store.source(sales.id).await.unwrap().unwrap();
    assert_eq!(claimed.poll_requested_at, None);
    assert_eq!(claimed.early_polled_at, Some(T0 + 100));
    assert_eq!(claimed.revision, stored.revision);

    // A mark made too soon after the early poll waits for the gap.
    assert_eq!(
        store.request_poll(sales.id, T0 + 200).await.unwrap(),
        PollMarked::Requested
    );
    assert!(
        !store
            .claim_early_poll(sales.id, T0 + 59_999, 60_000)
            .await
            .unwrap()
    );
    assert_eq!(
        store
            .source(sales.id)
            .await
            .unwrap()
            .unwrap()
            .poll_requested_at,
        Some(T0 + 200),
        "the mark stays until it is honoured"
    );
    assert!(
        store
            .claim_early_poll(sales.id, T0 + 60_100, 60_000)
            .await
            .unwrap()
    );

    // A writer that read the revision before the marks went on writing:
    // the source is stopped at that revision, and the marks do not stand
    // in its way (C23).
    store.request_poll(sales.id, T0 + 70_000).await.unwrap();
    store
        .claim_early_poll(sales.id, T0 + 130_000, 60_000)
        .await
        .unwrap();
    store.request_poll(sales.id, T0 + 140_000).await.unwrap();
    let stopped = store
        .stop_following(
            sales.id,
            Some(stored.revision),
            FollowStop::ConnectionMissing,
            T0 + 150_000,
        )
        .await
        .unwrap()
        .expect("the revision is the one the marks left");
    assert!(!stopped.follow);
    assert_eq!(stopped.revision, stored.revision + 1);
    // Following that stopped and the mark: the mark is kept for a source
    // that is followed again, and is of no use to one that is not.
    assert_eq!(
        store.request_poll(sales.id, T0 + 160_000).await.unwrap(),
        PollMarked::Coalesced
    );

    // A put of the source keeps the marks it does not write.
    let mut again = source_of(sales.id, &github, &ada);
    again.revision = stopped.revision;
    again.updated_at = T0 + 170_000;
    let put = store.put_source(&again).await.unwrap();
    assert_eq!(put.early_polled_at, Some(T0 + 130_000));

    // The source is gone and so are its marks.
    store.delete_source(sales.id).await.unwrap();
    assert_eq!(
        store.request_poll(sales.id, T0).await.unwrap(),
        PollMarked::NoSource
    );
}

pub async fn credentials_of_a_user_go_together<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let bob = user("bob");
    store.insert_user(&bob).await.unwrap();
    let cy = user("cy");
    store.insert_user(&cy).await.unwrap();
    let report = space("report", &ada);
    store.insert_space(&report).await.unwrap();
    let other = space("other", &ada);
    store.insert_space(&other).await.unwrap();

    let by_bob = run_hook(report.id, &bob, "bob1", "b1");
    let by_bob_too = run_hook(other.id, &bob, "bob2", "b2");
    let by_cy = run_hook(report.id, &cy, "cy1", "c1");
    let push_of_bob = git_hook(report.id, &bob, "push");
    for hook in [&by_bob, &by_bob_too, &by_cy, &push_of_bob] {
        store.insert_hook(hook, 10).await.unwrap();
    }
    for n in 0..2 {
        let token = super::token(&bob, &format!("{:064x}", n + 1));
        store.insert_token(&token).await.unwrap();
    }
    let token_of_cy = super::token(&cy, &format!("{:064x}", 9));
    store.insert_token(&token_of_cy).await.unwrap();

    let mut mine = store.run_hooks_of_user(bob.id).await.unwrap();
    mine.sort_by(|a, b| a.label.cmp(&b.label));
    assert_eq!(mine, [by_bob.clone(), by_bob_too.clone()]);

    let deleted = store.delete_credentials_of_user(bob.id).await.unwrap();
    assert_eq!(deleted.tokens, 2);
    let mut gone = deleted.hooks.clone();
    gone.sort_by(|a, b| a.label.cmp(&b.label));
    assert_eq!(gone, [by_bob.clone(), by_bob_too.clone()]);
    assert_eq!(store.hook(by_bob.id).await.unwrap(), None);
    assert_eq!(store.hook(by_bob_too.id).await.unwrap(), None);
    // The push hook is not a credential of its creator, and the others
    // are not his.
    assert_eq!(
        store.hook(push_of_bob.id).await.unwrap(),
        Some(push_of_bob.clone())
    );
    assert_eq!(store.hook(by_cy.id).await.unwrap(), Some(by_cy.clone()));
    assert_eq!(
        store.token(token_of_cy.id).await.unwrap().map(|t| t.id),
        Some(token_of_cy.id)
    );
    // Again: nothing is left.
    let none = store.delete_credentials_of_user(bob.id).await.unwrap();
    assert_eq!((none.tokens, none.hooks.len()), (0, 0));
    assert_eq!(
        store
            .delete_credentials_of_user(user("nobody").id)
            .await
            .unwrap()
            .tokens,
        0
    );

    // Deleting the user deletes the run hooks of the user, too, and keeps
    // the push hook, which belongs to its space.
    let again = run_hook(other.id, &bob, "bob3", "b3");
    store.insert_hook(&again, 10).await.unwrap();
    let bob = store.user(bob.id).await.unwrap().unwrap();
    store.delete_user(bob.id, bob.revision).await.unwrap();
    assert_eq!(store.hook(again.id).await.unwrap(), None);
    assert_eq!(
        store.hook(push_of_bob.id).await.unwrap(),
        Some(push_of_bob.clone())
    );
}

pub async fn a_run_keeps_the_hook_it_came_through<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let report = space("report", &ada);
    store.insert_space(&report).await.unwrap();
    let version = stored_version(store, &report).await;
    let hook = run_hook(report.id, &ada, "run", "h1");
    store.insert_hook(&hook, 10).await.unwrap();
    let mut through = run(&version, &ada);
    through.hook_id = Some(hook.id);
    store.insert_run(&through).await.unwrap();
    let plain = run(&version, &ada);
    store.insert_run(&plain).await.unwrap();
    assert_eq!(
        store.run(through.id).await.unwrap().unwrap().hook_id,
        Some(hook.id)
    );
    assert_eq!(store.run(plain.id).await.unwrap().unwrap().hook_id, None);
    // Not a reference: the hook may go before the run does.
    store.delete_hook(hook.id).await.unwrap();
    assert_eq!(
        store.run(through.id).await.unwrap().unwrap().hook_id,
        Some(hook.id)
    );
}
