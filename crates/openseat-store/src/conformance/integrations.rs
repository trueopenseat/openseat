//! Integrations, connections and sources (stage 2b).

use super::{T0, bundle, deployment, space, user};
use crate::model::{Connection, DeploymentSource, Integration, SealedTokens, Source};
use crate::repo::{Store, StoreError};
use openseat_types::api::integrations::{ConnectionState, IntegrationKind, Template};
use openseat_types::id::{ConnectionId, IntegrationId};

pub(crate) fn integration(name: &str) -> Integration {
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

pub(crate) fn connection(user: &crate::model::User, integration: &Integration) -> Connection {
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
