//! The test of AC0 on the store, shared by the SQLite and the PostgreSQL
//! conformance files: each runs it on its own database.

use openseat_store::HubStore;
use openseat_store::conformance;
use openseat_store::model::{AccessRule, Principal, ServerRole, SpaceRole, note_unknown_role};
use openseat_store::repo::{AccessRepo, GroupRepo, SpaceRepo, StoreError, UserRepo};
use openseat_store::testing_roles::{self, KeyAt};
use std::future::Future;

const T0: i64 = 1_800_000_000_000;
const K1: &str = "galaxy-server"; // a server role of a newer release
const K2: &str = "galaxy-space"; // a space role of a newer release
const K3: &str = "galaxy-group"; // a group's server role of a newer release

fn rule(space: openseat_types::id::SpaceId, who: Principal, role: SpaceRole) -> AccessRule {
    AccessRule {
        created_at: T0,
        space_id: space,
        principal: who,
        role,
        galaxy_bound: false,
    }
}

/// `open` opens the store on the same database each time it is called.
pub async fn run<F, Fut>(open: F)
where
    F: Fn() -> Fut,
    Fut: Future<Output = HubStore>,
{
    let store = open().await;
    let carol = conformance::user("carol");
    let mut olga = conformance::user("olga");
    olga.role = ServerRole::Publisher;
    store.insert_user(&carol).await.unwrap();
    store.insert_user(&olga).await.unwrap();
    let auditors = conformance::group("auditors");
    store.insert_group(&auditors).await.unwrap();
    store
        .add_group_member(auditors.id, carol.id, T0)
        .await
        .unwrap();
    let sales = conformance::space("sales", &olga);
    store.insert_space(&sales).await.unwrap();
    store
        .replace_access_rules(
            sales.id,
            &[
                rule(sales.id, Principal::User(carol.id), SpaceRole::Viewer),
                rule(
                    sales.id,
                    Principal::Group(auditors.id),
                    SpaceRole::Collaborator,
                ),
            ],
        )
        .await
        .unwrap();

    // Then, as a newer release would.
    testing_roles::add_newer_schema(&store).await.unwrap();
    testing_roles::add_newer_schema(&store).await.unwrap();
    testing_roles::write_key(&store, KeyAt::User(carol.id), K1)
        .await
        .unwrap();
    for principal in [Principal::User(carol.id), Principal::Group(auditors.id)] {
        testing_roles::write_key(
            &store,
            KeyAt::Rule {
                space: sales.id,
                principal,
            },
            K2,
        )
        .await
        .unwrap();
    }
    testing_roles::write_key(&store, KeyAt::GroupRole(auditors.id), K3)
        .await
        .unwrap();

    // The store is opened again on that schema: it opens.
    store.close().await;
    let store = open().await;
    assert_eq!(
        store.user(carol.id).await.unwrap().unwrap().role,
        ServerRole::Unknown
    );
    assert!(store.list_users().await.is_ok());
    let rules = store.list_access_rules(sales.id).await.unwrap();
    assert_eq!(rules.len(), 2);
    assert!(rules.iter().all(|r| r.role == SpaceRole::Unknown));
    assert!(store.list_access_rules_of_user(carol.id).await.is_ok());
    assert!(store.group(auditors.id).await.unwrap().is_some());
    assert!(!note_unknown_role("server", K1) && !note_unknown_role("space", K2));

    // An update by this release keeps the key, by both update methods.
    let mut c = store.user(carol.id).await.unwrap().unwrap();
    c.email = Some("carol@example.test".into());
    let c = store.update_user(&c).await.unwrap();
    assert_eq!(
        testing_roles::stored_key(&store, KeyAt::User(carol.id))
            .await
            .unwrap()
            .as_deref(),
        Some(K1)
    );
    let mut c = c;
    c.email = Some("carol2@example.test".into());
    store.update_user_keeping_an_admin(&c).await.unwrap();
    assert_eq!(
        testing_roles::stored_key(&store, KeyAt::User(carol.id))
            .await
            .unwrap()
            .as_deref(),
        Some(K1)
    );

    // Writing an unknown role is refused, and writes nothing.
    let mut x = conformance::user("xavier");
    x.role = ServerRole::Unknown;
    assert!(matches!(
        store.insert_user(&x).await,
        Err(StoreError::Invalid(_))
    ));
    assert_eq!(store.user(x.id).await.unwrap(), None);
    let put = rule(sales.id, Principal::User(olga.id), SpaceRole::Unknown);
    assert!(matches!(
        store.put_access_rule(&put).await,
        Err(StoreError::Invalid(_))
    ));
    let both = [
        rule(sales.id, Principal::User(olga.id), SpaceRole::Viewer),
        rule(sales.id, Principal::User(carol.id), SpaceRole::Unknown),
    ];
    assert!(matches!(
        store.replace_access_rules(sales.id, &both).await,
        Err(StoreError::Invalid(_))
    ));
    let rules = store.list_access_rules(sales.id).await.unwrap();
    assert_eq!(rules.len(), 2);
    for r in &rules {
        let at = KeyAt::Rule {
            space: sales.id,
            principal: r.principal,
        };
        assert_eq!(
            testing_roles::stored_key(&store, at)
                .await
                .unwrap()
                .as_deref(),
            Some(K2)
        );
    }

    // Texts near a seeded word.
    for near in ["Admin", " admin", ""] {
        testing_roles::write_key(&store, KeyAt::User(olga.id), near)
            .await
            .unwrap();
        assert_eq!(
            store.user(olga.id).await.unwrap().unwrap().role,
            ServerRole::Unknown,
            "{near:?}"
        );
    }
}
