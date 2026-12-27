//! Integrations, connections and sources (stage 2b).

use super::{T0, bundle, deployment, space, user};
use crate::model::{Connection, DeploymentSource, Integration, Owner, SealedTokens, Source};
use crate::repo::{Store, StoreError};
use openseat_types::api::integrations::{ConnectionState, IntegrationKind, Template};
use openseat_types::id::{ConnectionId, IntegrationId};

pub fn integration(name: &str) -> Integration {
    Integration {
        id: IntegrationId::new(),
        created_at: T0,
        updated_at: T0,
        revision: 1,
        name: name.to_owned(),
        display_name: "GitHub".to_owned(),
        template: Template::Github,
        kind: IntegrationKind::User,
        base_url: None,
        endpoints: None,
        client_id: "client".to_owned(),
        client_secret_key_id: "1".to_owned(),
        client_secret_ciphertext: vec![1, 2, 3],
        scopes: vec!["repo".to_owned()],
    }
}

fn tokens(n: u8) -> SealedTokens {
    SealedTokens {
        key_id: "1".to_owned(),
        access_ciphertext: vec![n; 4],
        refresh_ciphertext: Some(vec![n + 100; 4]),
        access_expires_at: Some(T0 + 1000),
    }
}

pub fn connection(user: &crate::model::User, integration: &Integration) -> Connection {
    Connection {
        id: ConnectionId::new(),
        created_at: T0,
        updated_at: T0,
        revision: 1,
        user_id: user.id,
        integration_id: integration.id,
        account_id: "42".to_owned(),
        account_name: "ada-gh".to_owned(),
        tokens: tokens(1),
        granted_scopes: vec!["repo".to_owned()],
        state: ConnectionState::Ok,
        generation: 1,
        connected_at: T0,
    }
}

pub async fn integrations_and_connections<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let github = integration("github");
    store.insert_integration(&github).await.unwrap();
    let mut twin = integration("github");
    twin.id = IntegrationId::new();
    assert_eq!(
        store.insert_integration(&twin).await,
        Err(StoreError::NameTaken)
    );
    assert_eq!(
        store.integration_by_name("github").await.unwrap(),
        Some(github.clone())
    );

    // A connection is stored, and replaced under the same id only.
    let conn = connection(&ada, &github);
    let stored = store.put_connection(&conn).await.unwrap();
    assert_eq!(stored.generation, 1);
    let mut other_id = conn.clone();
    other_id.id = ConnectionId::new();
    assert_eq!(
        store.put_connection(&other_id).await,
        Err(StoreError::Conflict)
    );
    let mut again = conn.clone();
    again.account_name = "ada-two".to_owned();
    again.tokens = tokens(2);
    let replaced = store.put_connection(&again).await.unwrap();
    assert_eq!(replaced.generation, 2);
    assert_eq!(replaced.account_name, "ada-two");

    // A refresh that read generation 1 writes nothing; one that read 2 does.
    assert!(
        !store
            .replace_connection_tokens(conn.id, 1, &tokens(3), T0 + 1)
            .await
            .unwrap()
    );
    let now = store.connection(ada.id, github.id).await.unwrap().unwrap();
    assert_eq!(now.tokens, tokens(2));
    assert!(
        store
            .replace_connection_tokens(conn.id, 2, &tokens(4), T0 + 2)
            .await
            .unwrap()
    );
    let now = store.connection_by_id(conn.id).await.unwrap().unwrap();
    assert_eq!((now.generation, now.tokens.clone()), (3, tokens(4)));
    assert!(
        !store
            .set_connection_state(conn.id, 2, ConnectionState::Broken, T0 + 3)
            .await
            .unwrap()
    );
    assert!(
        store
            .set_connection_state(conn.id, 3, ConnectionState::Broken, T0 + 3)
            .await
            .unwrap()
    );

    // Changing the scopes makes every connection reconnect.
    let mut changed = github.clone();
    changed.scopes = vec!["repo".to_owned(), "read:user".to_owned()];
    let after = store
        .update_integration(&changed, true, T0 + 4)
        .await
        .unwrap();
    assert_eq!(after.revision, 2);
    assert_eq!(
        store
            .connection(ada.id, github.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        ConnectionState::ReconnectNeeded
    );
    assert_eq!(
        store.update_integration(&changed, false, T0 + 5).await,
        Err(StoreError::Conflict)
    );
    assert_eq!(store.count_connections(github.id).await.unwrap(), 1);
    // The change raised the generation: a refresh that read the connection
    // before it writes nothing, and cannot undo `reconnect_needed`, nor can
    // one that read it after.
    let marked = store.connection_by_id(conn.id).await.unwrap().unwrap();
    assert_eq!(marked.generation, 4);
    for read in [3, 4] {
        assert!(
            !store
                .replace_connection_tokens(conn.id, read, &tokens(8), T0 + 6)
                .await
                .unwrap(),
            "{read}"
        );
    }
    let now = store.connection_by_id(conn.id).await.unwrap().unwrap();
    assert_eq!(
        (now.state, now.generation, now.tokens),
        (ConnectionState::ReconnectNeeded, 4, tokens(4))
    );

    // A re-sealed connection keeps its generation.
    assert!(
        store
            .reseal_connection(conn.id, 4, &tokens(9))
            .await
            .unwrap()
    );
    let now = store.connection_by_id(conn.id).await.unwrap().unwrap();
    assert_eq!((now.generation, now.tokens), (4, tokens(9)));
    assert!(
        store
            .reseal_integration_secret(github.id, "1", "2", &[7])
            .await
            .unwrap()
    );
    assert!(
        !store
            .reseal_integration_secret(github.id, "1", "2", &[7])
            .await
            .unwrap()
    );

    // Disconnecting returns the row, once.
    let gone = store.delete_connection(ada.id, github.id).await.unwrap();
    assert_eq!(gone.map(|c| c.id), Some(conn.id));
    assert_eq!(
        store.delete_connection(ada.id, github.id).await.unwrap(),
        None
    );
}

pub async fn sources_and_removal<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let sales = space("sales", &ada);
    store.insert_space(&sales).await.unwrap();
    let github = integration("github");
    store.insert_integration(&github).await.unwrap();
    store
        .put_connection(&connection(&ada, &github))
        .await
        .unwrap();
    let source = Source {
        space_id: sales.id,
        created_at: T0,
        updated_at: T0,
        revision: 1,
        integration_id: github.id,
        repository: "acme/analytics".to_owned(),
        git_ref: "main".to_owned(),
        path: "dashboard".to_owned(),
        set_by: ada.id,
        set_at: T0,
        follow: false,
        tried_commit: None,
        tries: 0,
        tried_given_up: false,
        stopped_reason: None,
        poll_requested_at: None,
        early_polled_at: None,
    };
    let stored = store.put_source(&source).await.unwrap();
    assert_eq!(stored, source);
    let mut moved = source.clone();
    moved.git_ref = "release".to_owned();
    moved.updated_at = T0 + 1;
    let stored = store.put_source(&moved).await.unwrap();
    assert_eq!((stored.revision, stored.git_ref.as_str()), (2, "release"));

    // A deployment records what it fetched; so does its version.
    let b = bundle(&sales, "hash-1");
    store.insert_bundle(&b).await.unwrap();
    let d = deployment(&b, &ada);
    store.lock_space(&d).await.unwrap();
    assert_eq!(store.deployment_source(d.id).await.unwrap(), None);
    let fetched = DeploymentSource {
        repository: "acme/analytics".to_owned(),
        git_ref: "release".to_owned(),
        commit: "c0ffee".to_owned(),
    };
    store.set_deployment_source(d.id, &fetched).await.unwrap();
    assert_eq!(
        store.deployment_source(d.id).await.unwrap(),
        Some(fetched.clone())
    );
    assert_eq!(
        store.deployment(d.id).await.unwrap().unwrap().source,
        Some(fetched.clone())
    );
    // A deployment created with its source stores both in one write.
    let other = space("reports", &ada);
    store.insert_space(&other).await.unwrap();
    let ob = bundle(&other, "hash-2");
    store.insert_bundle(&ob).await.unwrap();
    let mut with = deployment(&ob, &ada);
    with.source = Some(fetched.clone());
    store.lock_space(&with).await.unwrap();
    assert_eq!(
        store.deployment_source(with.id).await.unwrap(),
        Some(fetched.clone())
    );
    assert_eq!(store.deployment(with.id).await.unwrap().unwrap(), with);

    // Removing the integration removes its connections and sources.
    let removed = store.delete_integration(github.id).await.unwrap();
    assert_eq!(removed.len(), 1);
    assert_eq!(store.source(sales.id).await.unwrap(), None);
    assert_eq!(store.connection(ada.id, github.id).await.unwrap(), None);
    assert_eq!(store.integration(github.id).await.unwrap(), None);
    assert!(!store.delete_source(sales.id).await.unwrap());
}

/// Following (stage 3a): tries, giving up, stopping, the conditional
/// deployment, and the exclusion of an attachment as `owner`.
pub async fn following_a_source<S: Store>(store: &S) {
    use openseat_types::api::deployments::DeploymentTrigger;
    use openseat_types::api::hub_socket::AttachedAs;
    use openseat_types::api::sources::FollowStop;
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let bob = user("bob");
    store.insert_user(&bob).await.unwrap();
    let sales = space("sales", &ada);
    store.insert_space(&sales).await.unwrap();
    let github = integration("github");
    store.insert_integration(&github).await.unwrap();
    let source = Source {
        space_id: sales.id,
        created_at: T0,
        updated_at: T0,
        revision: 1,
        integration_id: github.id,
        repository: "acme/analytics".to_owned(),
        git_ref: "main".to_owned(),
        path: ".".to_owned(),
        set_by: bob.id,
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
    assert!(stored.follow);
    assert_eq!(
        store
            .followed_sources()
            .await
            .unwrap()
            .iter()
            .map(|s| s.space_id)
            .collect::<Vec<_>>(),
        [sales.id]
    );

    // Tries: one per commit, counted up for the same one, and only at the
    // revision read while the source is followed.
    let tried = store
        .try_followed_commit(sales.id, stored.revision, "c1", T0 + 1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (tried.tried_commit.as_deref(), tried.tries),
        (Some("c1"), 1)
    );
    assert_eq!(
        store
            .try_followed_commit(sales.id, stored.revision, "c1", T0 + 2)
            .await
            .unwrap(),
        None
    );
    let again = store
        .try_followed_commit(sales.id, tried.revision, "c1", T0 + 2)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(again.tries, 2);
    // A try that made no deployment is taken back, only while the source
    // is as that try left it.
    let third = store
        .try_followed_commit(sales.id, again.revision, "c1", T0 + 2)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(third.tries, 3);
    assert!(
        store
            .undo_followed_try(sales.id, &third, &again, T0 + 2)
            .await
            .unwrap()
    );
    assert!(
        !store
            .undo_followed_try(sales.id, &third, &again, T0 + 2)
            .await
            .unwrap()
    );
    let undone = store.source(sales.id).await.unwrap().unwrap();
    assert_eq!(
        (undone.tried_commit.as_deref(), undone.tries),
        (Some("c1"), 2)
    );
    // Tried by a person too meanwhile: one try fewer.
    let third = store
        .try_followed_commit(sales.id, undone.revision, "c1", T0 + 2)
        .await
        .unwrap()
        .unwrap();
    store
        .note_tried_commit(sales.id, "c1", T0 + 2)
        .await
        .unwrap();
    assert!(
        store
            .undo_followed_try(sales.id, &third, &undone, T0 + 2)
            .await
            .unwrap()
    );
    assert_eq!(store.source(sales.id).await.unwrap().unwrap().tries, 3);
    // Back to two tries, as the rest of this test expects.
    let current = store.source(sales.id).await.unwrap().unwrap();
    let mut two = current.clone();
    two.tries = 2;
    let mut three = current.clone();
    three.tries = 3;
    assert!(
        store
            .undo_followed_try(sales.id, &three, &two, T0 + 2)
            .await
            .unwrap()
    );
    assert_eq!(store.source(sales.id).await.unwrap().unwrap().tries, 2);

    // A followed deployment is stored only for the tried commit, by the
    // source owner, while it is not given up.
    let b = bundle(&sales, "hash-1");
    store.insert_bundle(&b).await.unwrap();
    let followed = |by: &crate::model::User, commit: &str| {
        let mut d = deployment(&b, by);
        d.trigger = DeploymentTrigger::Follow;
        d.source = Some(DeploymentSource {
            repository: "acme/analytics".to_owned(),
            git_ref: "main".to_owned(),
            commit: commit.to_owned(),
        });
        d
    };
    assert_eq!(
        store.lock_space(&followed(&bob, "c2")).await,
        Err(StoreError::Conflict)
    );
    assert_eq!(
        store.lock_space(&followed(&ada, "c1")).await,
        Err(StoreError::Conflict)
    );
    let d = followed(&bob, "c1");
    store.lock_space(&d).await.unwrap();
    let read = store.deployment(d.id).await.unwrap().unwrap();
    assert_eq!(read.trigger, DeploymentTrigger::Follow);
    // While it is in progress, another is refused as in progress.
    assert_eq!(
        store.lock_space(&followed(&bob, "c1")).await,
        Err(StoreError::InProgress)
    );
    let mut ended = read.clone();
    ended.state = crate::model::DeploymentState::Failed;
    store
        .update_deployment(&ended, crate::model::DeploymentState::Queued)
        .await
        .unwrap();

    // Given up once; then no followed deployment of it.
    assert!(
        store
            .give_up_tried_commit(sales.id, "c1", T0 + 3)
            .await
            .unwrap()
    );
    assert!(
        !store
            .give_up_tried_commit(sales.id, "c1", T0 + 3)
            .await
            .unwrap()
    );
    assert!(
        !store
            .give_up_tried_commit(sales.id, "c9", T0 + 3)
            .await
            .unwrap()
    );
    assert_eq!(
        store.lock_space(&followed(&bob, "c1")).await,
        Err(StoreError::Conflict)
    );
    // A person's deployment of a new commit is noted; tries start again.
    store
        .note_tried_commit(sales.id, "c3", T0 + 4)
        .await
        .unwrap();
    let noted = store.source(sales.id).await.unwrap().unwrap();
    assert_eq!(
        (
            noted.tried_commit.as_deref(),
            noted.tries,
            noted.tried_given_up
        ),
        (Some("c3"), 1, false)
    );

    // An integration cannot be attached as `owner` to a followed space.
    assert_eq!(
        store
            .put_attachment(
                &attachment_of(&sales, &github, AttachedAs::Owner, &ada),
                sales.owner
            )
            .await,
        Err(StoreError::Conflict)
    );
    store
        .put_attachment(
            &attachment_of(&sales, &github, AttachedAs::Viewer, &ada),
            sales.owner,
        )
        .await
        .unwrap();

    // Stopping: only at the revision given, once, with its reason.
    assert_eq!(
        store
            .stop_following(sales.id, Some(1), FollowStop::OwnerInactive, T0 + 5)
            .await
            .unwrap(),
        None
    );
    let stopped = store
        .stop_following(sales.id, None, FollowStop::Superseded, T0 + 5)
        .await
        .unwrap()
        .unwrap();
    assert!(!stopped.follow);
    assert_eq!(stopped.stopped_reason, Some(FollowStop::Superseded));
    assert_eq!(
        store
            .stop_following(sales.id, None, FollowStop::Superseded, T0 + 6)
            .await
            .unwrap(),
        None
    );
    assert!(store.followed_sources().await.unwrap().is_empty());
    // Not followed: attaching as `owner` is allowed, and then following
    // cannot be turned on.
    store
        .put_attachment(
            &attachment_of(&sales, &github, AttachedAs::Owner, &ada),
            sales.owner,
        )
        .await
        .unwrap();
    assert_eq!(store.put_source(&source).await, Err(StoreError::Conflict));
    let mut unfollowed = source.clone();
    unfollowed.follow = false;
    let set = store.put_source(&unfollowed).await.unwrap();
    // Setting the source again clears what was tried and why it stopped.
    assert_eq!(
        (set.tried_commit, set.tries, set.stopped_reason),
        (None, 0, None)
    );

    // Sign-ins in person: the latest is kept.
    assert_eq!(store.last_sign_in(bob.id).await.unwrap(), None);
    store.record_sign_in(bob.id, T0 + 10).await.unwrap();
    store.record_sign_in(bob.id, T0 + 5).await.unwrap();
    assert_eq!(store.last_sign_in(bob.id).await.unwrap(), Some(T0 + 10));
}

pub fn grant_of(
    user: &crate::model::User,
    space: &crate::model::Space,
    integration: &Integration,
) -> crate::model::Grant {
    crate::model::Grant {
        id: openseat_types::id::GrantId::new(),
        created_at: T0,
        updated_at: T0,
        revision: 1,
        user_id: user.id,
        space_id: space.id,
        integration_id: integration.id,
        account_id: "42".to_owned(),
        granted_scopes: vec!["repo".to_owned()],
        owner: space.owner,
        control_revision: None,
        granted_at: T0,
        last_used_at: None,
    }
}

pub fn attachment_of(
    space: &crate::model::Space,
    integration: &Integration,
    way: openseat_types::api::hub_socket::AttachedAs,
    by: &crate::model::User,
) -> crate::model::Attachment {
    crate::model::Attachment {
        space_id: space.id,
        integration_id: integration.id,
        attached_as: way,
        attached_by: by.id,
        attached_at: T0,
    }
}

/// Attaching, grants and their replacement.
pub async fn attachments_and_grants<S: Store>(store: &S) {
    use openseat_types::api::hub_socket::AttachedAs;
    let bob = user("bob");
    let ada = user("ada");
    for u in [&bob, &ada] {
        store.insert_user(u).await.unwrap();
    }
    let team = space("team", &bob);
    store.insert_space(&team).await.unwrap();
    let github = integration("github");
    store.insert_integration(&github).await.unwrap();

    assert_eq!(store.attachments(team.id).await.unwrap(), []);
    // Nothing to agree to yet: no attachment, no connection.
    assert_eq!(
        store.put_grant(&grant_of(&ada, &team, &github)).await,
        Err(StoreError::Conflict)
    );
    let viewer = attachment_of(&team, &github, AttachedAs::Viewer, &bob);
    store.put_attachment(&viewer, team.owner).await.unwrap();
    assert_eq!(
        store.put_grant(&grant_of(&ada, &team, &github)).await,
        Err(StoreError::Conflict)
    );
    let mut ada_github = connection(&ada, &github);
    // A connection with another account, or other scopes, or that must
    // be made again, is not what the viewer agreed for.
    for change in [
        |c: &mut Connection| c.account_id = "43".to_owned(),
        |c: &mut Connection| c.granted_scopes = vec!["repo".to_owned(), "gist".to_owned()],
        |c: &mut Connection| c.state = ConnectionState::ReconnectNeeded,
    ] {
        let mut other = ada_github.clone();
        change(&mut other);
        other.id = ConnectionId::new();
        store.delete_connection(ada.id, github.id).await.unwrap();
        store.put_connection(&other).await.unwrap();
        assert_eq!(
            store.put_grant(&grant_of(&ada, &team, &github)).await,
            Err(StoreError::Conflict)
        );
    }
    ada_github.id = ConnectionId::new();
    store.delete_connection(ada.id, github.id).await.unwrap();
    store.put_connection(&ada_github).await.unwrap();
    // For another owner than the space's.
    let mut stale_owner = grant_of(&ada, &team, &github);
    stale_owner.owner = Owner::User(ada.id);
    assert_eq!(
        store.put_grant(&stale_owner).await,
        Err(StoreError::Conflict)
    );
    // An owner that is no account is not stored by this release.
    stale_owner.owner = Owner::Unknown;
    assert!(matches!(
        store.put_grant(&stale_owner).await,
        Err(StoreError::Invalid(_))
    ));
    assert_eq!(
        store.attachment(team.id, github.id).await.unwrap(),
        Some(viewer.clone())
    );

    let grant = grant_of(&ada, &team, &github);
    store.put_grant(&grant).await.unwrap();
    assert_eq!(
        store.grant(ada.id, team.id, github.id).await.unwrap(),
        Some(grant.clone())
    );
    store.touch_grant(grant.id, T0 + 5).await.unwrap();
    let touched = store.grant_by_id(grant.id).await.unwrap().unwrap();
    assert_eq!(touched.last_used_at, Some(T0 + 5));
    // A new grant for the same space and integration replaces the old.
    let again = grant_of(&ada, &team, &github);
    store.put_grant(&again).await.unwrap();
    assert_eq!(store.grant_by_id(grant.id).await.unwrap(), None);
    assert_eq!(
        store.grants_of_user(ada.id).await.unwrap(),
        std::slice::from_ref(&again)
    );

    // Attaching again the same way keeps the grants; another way ends them.
    store.put_attachment(&viewer, team.owner).await.unwrap();
    assert!(store.grant_by_id(again.id).await.unwrap().is_some());
    store
        .put_attachment(
            &attachment_of(&team, &github, AttachedAs::Owner, &bob),
            team.owner,
        )
        .await
        .unwrap();
    assert_eq!(store.grant_by_id(again.id).await.unwrap(), None);
    assert_eq!(
        store
            .attachment(team.id, github.id)
            .await
            .unwrap()
            .unwrap()
            .attached_as,
        AttachedAs::Owner
    );

    // Attached another way: a consent given meanwhile stores nothing.
    let third = grant_of(&ada, &team, &github);
    assert_eq!(store.put_grant(&third).await, Err(StoreError::Conflict));
    // Detached, then attached again: nothing comes back, nothing stays.
    store.put_attachment(&viewer, team.owner).await.unwrap();
    store.put_grant(&third).await.unwrap();
    assert!(
        store
            .delete_attachment(team.id, github.id, team.owner)
            .await
            .unwrap()
    );
    assert_eq!(store.put_grant(&third).await, Err(StoreError::Conflict));
    store.put_attachment(&viewer, team.owner).await.unwrap();
    assert_eq!(store.grant(ada.id, team.id, github.id).await.unwrap(), None);
    // Disconnected: the same.
    store.delete_connection(ada.id, github.id).await.unwrap();
    assert_eq!(store.put_grant(&third).await, Err(StoreError::Conflict));
    ada_github.id = ConnectionId::new();
    store.put_connection(&ada_github).await.unwrap();

    // Withdrawing returns the grant once.
    store.put_grant(&third).await.unwrap();
    assert_eq!(
        store.delete_grant(third.id).await.unwrap(),
        Some(third.clone())
    );
    assert_eq!(store.delete_grant(third.id).await.unwrap(), None);
}

/// Each removal of B10 takes the grants, and the attachments, with it.
pub async fn what_removes_grants_and_attachments<S: Store>(store: &S) {
    use openseat_types::api::hub_socket::AttachedAs;
    let bob = user("bob");
    let ada = user("ada");
    let eve = user("eve");
    for u in [&bob, &ada, &eve] {
        store.insert_user(u).await.unwrap();
    }
    let team = space("team", &bob);
    let other = space("other", &bob);
    for s in [&team, &other] {
        store.insert_space(s).await.unwrap();
    }
    let github = integration("github");
    let gitlab = integration("gitlab");
    for i in [&github, &gitlab] {
        store.insert_integration(i).await.unwrap();
    }
    for c in [
        connection(&ada, &github),
        connection(&eve, &github),
        connection(&ada, &gitlab),
        connection(&eve, &gitlab),
    ] {
        store.put_connection(&c).await.unwrap();
    }

    // Detaching removes the grants for that space and integration only.
    for (s, i) in [(&team, &github), (&team, &gitlab), (&other, &github)] {
        store
            .put_attachment(&attachment_of(s, i, AttachedAs::Viewer, &bob), s.owner)
            .await
            .unwrap();
    }
    let a1 = grant_of(&ada, &team, &github);
    let a2 = grant_of(&ada, &team, &gitlab);
    let a3 = grant_of(&ada, &other, &github);
    let e1 = grant_of(&eve, &team, &github);
    for g in [&a1, &a2, &a3, &e1] {
        store.put_grant(g).await.unwrap();
    }
    assert!(
        store
            .delete_attachment(team.id, github.id, team.owner)
            .await
            .unwrap()
    );
    assert!(
        !store
            .delete_attachment(team.id, github.id, team.owner)
            .await
            .unwrap()
    );
    assert_eq!(store.grant_by_id(a1.id).await.unwrap(), None);
    assert_eq!(store.grant_by_id(e1.id).await.unwrap(), None);
    assert!(store.grant_by_id(a2.id).await.unwrap().is_some());
    assert!(store.grant_by_id(a3.id).await.unwrap().is_some());

    // Disconnecting removes the user's grants for that integration.
    store.delete_connection(ada.id, github.id).await.unwrap();
    assert_eq!(store.grant_by_id(a3.id).await.unwrap(), None);
    assert!(store.grant_by_id(a2.id).await.unwrap().is_some());

    // A new owner: grants lapse, `owner` attachments go, others stay.
    store
        .put_attachment(
            &attachment_of(&team, &github, AttachedAs::Owner, &bob),
            team.owner,
        )
        .await
        .unwrap();
    store
        .set_approved(
            team.id,
            &crate::model::Approved {
                settings: Some("x".to_owned()),
                ..Default::default()
            },
            T0,
        )
        .await
        .unwrap();
    store.owner_changed(team.id).await.unwrap();
    assert_eq!(store.grant_by_id(a2.id).await.unwrap(), None);
    assert_eq!(store.attachment(team.id, github.id).await.unwrap(), None);
    assert!(
        store
            .attachment(team.id, gitlab.id)
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(
        store.space_hub(team.id).await.unwrap().approved,
        crate::model::Approved::default()
    );

    // Removing the integration removes its attachments and grants.
    let a4 = grant_of(&eve, &other, &github);
    store.put_grant(&a4).await.unwrap();
    store.delete_integration(github.id).await.unwrap();
    assert_eq!(store.grant_by_id(a4.id).await.unwrap(), None);
    assert_eq!(store.attachment(other.id, github.id).await.unwrap(), None);

    // Removing a user, or a space, removes theirs.
    let a5 = grant_of(&eve, &team, &gitlab);
    store.put_grant(&a5).await.unwrap();
    let eve = store.user(eve.id).await.unwrap().unwrap();
    store.delete_user(eve.id, eve.revision).await.unwrap();
    assert_eq!(store.grant_by_id(a5.id).await.unwrap(), None);
    let a6 = grant_of(&ada, &team, &gitlab);
    store.put_grant(&a6).await.unwrap();
    store.set_self_access(team.id, true, T0).await.unwrap();
    let team = store.space(team.id).await.unwrap().unwrap();
    store.delete_space(team.id, team.revision).await.unwrap();
    assert_eq!(store.grant_by_id(a6.id).await.unwrap(), None);
    assert_eq!(store.attachments(team.id).await.unwrap(), []);
    assert!(!store.space_hub(team.id).await.unwrap().self_access);
}

/// Self-access and the approved state of a space.
pub async fn self_access_and_approval<S: Store>(store: &S) {
    let bob = user("bob");
    store.insert_user(&bob).await.unwrap();
    let team = space("team", &bob);
    store.insert_space(&team).await.unwrap();
    assert_eq!(
        store.space_hub(team.id).await.unwrap(),
        crate::model::SpaceHub::default()
    );
    store.set_self_access(team.id, true, T0).await.unwrap();
    assert!(store.space_hub(team.id).await.unwrap().self_access);
    let approved = crate::model::Approved {
        version_id: Some(openseat_types::id::VersionId::new()),
        settings: Some("digest".to_owned()),
        secrets_revision: Some(3),
        by: Some(bob.id),
        version_at: Some(T0),
        settings_at: Some(T0 + 1),
        secrets_at: Some(T0 + 2),
        backend: Some("default".to_owned()),
    };
    store.set_approved(team.id, &approved, T0).await.unwrap();
    let hub = store.space_hub(team.id).await.unwrap();
    assert_eq!(hub.approved, approved);
    // Setting one does not change the other.
    assert!(hub.self_access);
    store.set_self_access(team.id, false, T0).await.unwrap();
    assert_eq!(store.space_hub(team.id).await.unwrap().approved, approved);

    // The title, the settings and the self-access go together, on the
    // revision read.
    let read = store.space(team.id).await.unwrap().unwrap();
    let mut titled = read.clone();
    titled.title = Some("Team".to_owned());
    titled.settings.capacity.max_instances = Some(3);
    titled.updated_at = T0 + 1;
    let stored = store
        .update_title_settings_and_self_access(&titled, Some(true))
        .await
        .unwrap();
    assert_eq!(stored.revision, read.revision + 1);
    assert_eq!(store.space(team.id).await.unwrap().unwrap(), stored);
    assert!(store.space_hub(team.id).await.unwrap().self_access);
    // A stale revision stores neither.
    let mut stale = titled.clone();
    stale.title = Some("Other".to_owned());
    stale.settings.capacity.max_instances = Some(4);
    assert_eq!(
        store
            .update_title_settings_and_self_access(&stale, Some(false))
            .await,
        Err(StoreError::Conflict)
    );
    assert_eq!(
        store
            .space(team.id)
            .await
            .unwrap()
            .unwrap()
            .title
            .as_deref(),
        Some("Team")
    );
    assert_eq!(
        store
            .space(team.id)
            .await
            .unwrap()
            .unwrap()
            .settings
            .capacity
            .max_instances,
        Some(3)
    );
    assert!(store.space_hub(team.id).await.unwrap().self_access);
    // Without a self-access, only the title.
    let mut untitled = stored.clone();
    untitled.title = None;
    let stored = store
        .update_title_settings_and_self_access(&untitled, None)
        .await
        .unwrap();
    assert_eq!(stored.title, None);
    assert!(store.space_hub(team.id).await.unwrap().self_access);
    let mut gone = space("gone", &bob);
    gone.title = Some("x".to_owned());
    assert_eq!(
        store
            .update_title_settings_and_self_access(&gone, None)
            .await,
        Err(StoreError::NotFound)
    );
}
