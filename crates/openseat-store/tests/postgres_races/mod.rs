//! The guards of 5.1-B2's write methods, raced (C37): the first
//! transaction is held at a point; with the guard the second waits, and
//! with the guard taken out the anomaly it prevents appears, every run.

use super::{NOW, StoreError, both_ways, content_session, race, random_hex, session, user};
use openseat_store::conformance::{self as fx, integrations, mail, runs};
use openseat_store::model::{
    AddressAdded, AtStart, BackendsAtStart, ContentSession, ForeignBundle, Galaxy, GeneratedValue,
    Owner, Principal, QuotaMethod, SessionAddress, Space, User, Volume, VolumeMountRow,
    VolumeState, VolumeStep,
};
use openseat_store::postgres::{PgStore, Point};
use openseat_store::repo::{
    AddressRepo, BackendRepo, CargoCacheRepo, DeploymentRepo, ForeignBundleRepo, GalaxyRepo,
    GeneratedRepo, HookRepo, IntegrationRepo, MailRepo, RunRepo, SessionRepo, SpaceRepo, UserRepo,
    VolumeRepo,
};
use openseat_types::api::hub_socket::AttachedAs;
use openseat_types::id::{ForeignBundleId, VolumeId};

/// A user and a space of theirs, stored.
async fn owner_and_space(store: &PgStore) -> (User, Space) {
    let owner = user(&format!("o{}", &random_hex()[..10]));
    store.insert_user(&owner).await.unwrap();
    let space = fx::space(&format!("s{}", &random_hex()[..10]), &owner);
    store.insert_space(&space).await.unwrap();
    let space = store.space(space.id).await.unwrap().unwrap();
    (owner, space)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_space_guards_the_limit_on_aliases() {
    both_ways(|store, guarded| async move {
        let (_, space) = owner_and_space(&store).await;
        if !guarded {
            store.without_guard("insert_address");
        }
        let (a, b) = (store.clone(), store.clone());
        let (one, two) = (fx::alias(&space, "one"), fx::alias(&space, "two"));
        let (x, y, waited) = race(
            &store,
            "insert_address",
            Point::BeforeCommit,
            async move { a.insert_address(&one, 1).await },
            async move { b.insert_address(&two, 1).await },
        )
        .await;
        assert_eq!(x.unwrap(), AddressAdded::Added);
        if guarded {
            assert!(waited);
            assert_eq!(y.unwrap(), AddressAdded::LimitReached);
        } else {
            // Two aliases, with room for one.
            assert_eq!(y.unwrap(), AddressAdded::Added);
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_space_guards_its_primary_address() {
    both_ways(|store, guarded| async move {
        let (_, space) = owner_and_space(&store).await;
        for value in ["one", "two"] {
            store
                .insert_address(&fx::alias(&space, value), 10)
                .await
                .unwrap();
        }
        if !guarded {
            store.without_guard("set_primary_address");
        }
        let (a, b) = (store.clone(), store.clone());
        let id = space.id;
        let (x, y, waited) = race(
            &store,
            "set_primary_address",
            Point::BeforeCommit,
            async move { a.set_primary_address(id, "one", NOW).await },
            async move { b.set_primary_address(id, "two", NOW).await },
        )
        .await;
        assert!(x.unwrap().is_some());
        if guarded {
            assert!(waited);
            assert!(y.unwrap().is_some());
            let primary: Vec<String> = store
                .addresses_of_space(id)
                .await
                .unwrap()
                .into_iter()
                .filter(|a| a.is_primary)
                .map(|a| a.value)
                .collect();
            assert_eq!(primary, ["two"]);
        } else {
            // The second did not see the first's primary, and made a
            // second one, which the unique key refuses.
            assert_eq!(y, Err(StoreError::NameTaken));
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_deleted_address_is_locked_before_its_content_sessions_go() {
    both_ways(|store, guarded| async move {
        let (owner, space) = owner_and_space(&store).await;
        let alias = fx::alias(&space, "one");
        store.insert_address(&alias, 10).await.unwrap();
        let s = session(&owner, &random_hex());
        store.insert_session(&s).await.unwrap();
        if !guarded {
            store.without_guard("delete_address");
        }
        let opened = ContentSession {
            at: Some(SessionAddress {
                space_id: space.id,
                address_id: alias.id,
            }),
            ..content_session(&s)
        };
        let (a, b) = (store.clone(), store.clone());
        let id = space.id;
        // Held once its content sessions are deleted: statement 3, after
        // the read of the alias and the delete of codes.
        let (deleted, inserted, waited) = race(
            &store,
            "delete_address",
            Point::AfterStatement(3),
            async move { a.delete_address(id, "one", NOW).await },
            async move { b.insert_content_session(&opened).await },
        )
        .await;
        if guarded {
            assert!(waited);
            assert!(deleted.unwrap().is_some());
            assert_eq!(inserted, Err(StoreError::InUse));
        } else {
            inserted.unwrap();
            assert_eq!(deleted, Err(StoreError::InUse));
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_space_guards_its_one_deployment_at_a_time() {
    both_ways(|store, guarded| async move {
        let (owner, space) = owner_and_space(&store).await;
        let files = fx::bundle(&space, &format!("sha256:{}", random_hex()));
        store.insert_bundle(&files).await.unwrap();
        if !guarded {
            store.without_guard("lock_space");
        }
        let (a, b) = (store.clone(), store.clone());
        let (one, two) = (
            fx::deployment(&files, &owner),
            fx::deployment(&files, &owner),
        );
        let (x, y, waited) = race(
            &store,
            "lock_space",
            Point::BeforeCommit,
            async move { a.lock_space(&one).await },
            async move { b.lock_space(&two).await },
        )
        .await;
        x.unwrap();
        if guarded {
            assert!(waited);
            assert_eq!(y, Err(StoreError::InProgress));
        } else {
            // Two deployments of one space at once.
            y.unwrap();
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_space_guards_the_numbers_of_its_versions() {
    both_ways(|store, guarded| async move {
        let (_, space) = owner_and_space(&store).await;
        let files = fx::bundle(&space, &format!("sha256:{}", random_hex()));
        store.insert_bundle(&files).await.unwrap();
        if !guarded {
            store.without_guard("insert_version");
        }
        let (a, b) = (store.clone(), store.clone());
        let (one, two) = (fx::version(&files), fx::version(&files));
        let (x, y, waited) = race(
            &store,
            "insert_version",
            Point::BeforeCommit,
            async move { a.insert_version(&one).await },
            async move { b.insert_version(&two).await },
        )
        .await;
        let first = x.unwrap().number;
        if guarded {
            assert!(waited);
            assert_eq!(y.unwrap().number, first + 1);
        } else {
            // Both took the same number; the unique key refuses the second.
            assert_eq!(y.map(|v| v.number), Err(StoreError::NameTaken));
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_space_guards_the_limit_on_foreign_bundles() {
    both_ways(|store, guarded| async move {
        let (owner, space) = owner_and_space(&store).await;
        if !guarded {
            store.without_guard("put_foreign_bundle");
        }
        let bundle = |space: &Space, owner: &User| ForeignBundle {
            id: ForeignBundleId::new(),
            created_at: NOW,
            space_id: space.id,
            format: "zip".to_owned(),
            size: 10,
            uploaded_by: owner.id,
            expires_at: NOW + 60_000,
        };
        let (one, two) = (bundle(&space, &owner), bundle(&space, &owner));
        // Each keeps the other, so that one of them must be refused.
        let keep = [one.id, two.id];
        let (a, b) = (store.clone(), store.clone());
        let (x, y, waited) = race(
            &store,
            "put_foreign_bundle",
            Point::BeforeCommit,
            async move { a.put_foreign_bundle(&one, &keep, 1).await },
            async move { b.put_foreign_bundle(&two, &keep, 1).await },
        )
        .await;
        x.unwrap();
        if guarded {
            assert!(waited);
            assert_eq!(y.map(|_| ()), Err(StoreError::InProgress));
        } else {
            // Two bundles kept, with room for one.
            y.unwrap();
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_space_guards_a_grant_against_a_detach() {
    both_ways(|store, guarded| async move {
        let (owner, space) = owner_and_space(&store).await;
        let integration = integrations::integration(&format!("i{}", &random_hex()[..10]));
        store.insert_integration(&integration).await.unwrap();
        store
            .put_connection(&integrations::connection(&owner, &integration))
            .await
            .unwrap();
        store
            .put_attachment(
                &integrations::attachment_of(&space, &integration, AttachedAs::Viewer, &owner),
                space.owner,
            )
            .await
            .unwrap();
        if !guarded {
            store.without_guard("put_grant");
        }
        let grant = integrations::grant_of(&owner, &space, &integration);
        let (a, b) = (store.clone(), store.clone());
        let (sid, iid, owned) = (space.id, integration.id, space.owner);
        let (detached, granted, waited) = race(
            &store,
            "delete_attachment",
            Point::BeforeCommit,
            async move { a.delete_attachment(sid, iid, owned).await },
            async move { b.put_grant(&grant).await },
        )
        .await;
        assert!(detached.unwrap());
        if guarded {
            assert!(waited);
            assert_eq!(granted, Err(StoreError::Conflict));
        } else {
            // A grant to a space the integration is no longer attached to.
            granted.unwrap();
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_deleted_integration_is_locked_before_its_connections_go() {
    both_ways(|store, guarded| async move {
        let owner = user(&format!("o{}", &random_hex()[..10]));
        store.insert_user(&owner).await.unwrap();
        let integration = integrations::integration(&format!("i{}", &random_hex()[..10]));
        store.insert_integration(&integration).await.unwrap();
        if !guarded {
            store.without_guard("delete_integration");
        }
        let connection = integrations::connection(&owner, &integration);
        let (a, b) = (store.clone(), store.clone());
        let id = integration.id;
        // Held once its connections are deleted: statement 5, after the
        // list and the deletes of grants, attachments and sources.
        let (deleted, connected, waited) = race(
            &store,
            "delete_integration",
            Point::AfterStatement(5),
            async move { a.delete_integration(id).await },
            async move { b.put_connection(&connection).await },
        )
        .await;
        if guarded {
            assert!(waited);
            deleted.unwrap();
            assert_eq!(connected.map(|_| ()), Err(StoreError::InUse));
        } else {
            connected.unwrap();
            assert_eq!(deleted.map(|_| ()), Err(StoreError::InUse));
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_space_guards_the_revision_of_mail_settings() {
    both_ways(|store, guarded| async move {
        let (owner, space) = owner_and_space(&store).await;
        if !guarded {
            store.without_guard("put_mail_settings");
        }
        let one = mail::settings(space.id, owner.id, &["owner"], &[]);
        let two = mail::settings(space.id, owner.id, &[], &["owner"]);
        let (a, b) = (store.clone(), store.clone());
        // Both expect no settings yet.
        let (x, y, waited) = race(
            &store,
            "put_mail_settings",
            Point::BeforeCommit,
            async move { a.put_mail_settings(&one, 0).await },
            async move { b.put_mail_settings(&two, 0).await },
        )
        .await;
        x.unwrap();
        if guarded {
            assert!(waited);
            assert_eq!(y.map(|_| ()), Err(StoreError::Conflict));
        } else {
            // The second wrote over a revision it did not expect.
            assert_ne!(y.map(|_| ()), Err(StoreError::Conflict));
        }
    })
    .await;
}

/// Two connections make the value of one space at once: the second waits
/// for the first to commit, stores nothing, and both read what the first
/// stored. The unique key alone says so too, without the space's guard.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_connections_that_make_a_value_at_once_read_the_same() {
    both_ways(|store, guarded| async move {
        let (_, space) = owner_and_space(&store).await;
        if !guarded {
            store.without_guard("insert_generated_value_if_absent");
        }
        let id = space.id;
        let one = fx::generated::generated(id, "SECRET_KEY_BASE", b"one");
        let two = fx::generated::generated(id, "SECRET_KEY_BASE", b"two");
        let make = |store: PgStore, value: GeneratedValue| async move {
            let won = store.insert_generated_value_if_absent(&value).await;
            (won.unwrap(), store.generated_values(id).await.unwrap())
        };
        let (x, y, waited) = race(
            &store,
            "insert_generated_value_if_absent",
            Point::BeforeCommit,
            make(store.clone(), one.clone()),
            make(store.clone(), two),
        )
        .await;
        assert!(waited);
        assert_eq!(x, (true, vec![one.clone()]));
        assert_eq!(y, (false, vec![one]));
    })
    .await;
}

/// A value made while its space is deleted: whichever is first, no value
/// is left without its space.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_value_and_the_delete_of_its_space_wait_for_each_other() {
    both_ways(|store, guarded| async move {
        if !guarded {
            store.without_guard("insert_generated_value_if_absent");
        }
        // The value first: the delete waits for it and takes it along.
        let (owner, space) = owner_and_space(&store).await;
        let (id, revision) = (space.id, space.revision);
        let made = fx::generated::generated(id, "SECRET_KEY_BASE", b"made");
        let (a, b) = (store.clone(), store.clone());
        let (stored, deleted, waited) = race(
            &store,
            "insert_generated_value_if_absent",
            Point::BeforeCommit,
            async move { a.insert_generated_value_if_absent(&made).await },
            async move { b.delete_space(id, revision).await },
        )
        .await;
        // The reference of the new row holds the space without the guard
        // too.
        assert!(waited);
        assert_eq!((stored, deleted), (Ok(true), Ok(())));
        assert_eq!(store.list_all_generated_values().await.unwrap(), []);

        // The delete first, held once this table's rows are deleted and
        // before the space is: statement 24, after the five that
        // `a_deleted_space_is_locked_before_its_rows_go` counts and
        // nineteen deletes.
        let space = fx::space(&format!("t{}", &random_hex()[..10]), &owner);
        store.insert_space(&space).await.unwrap();
        let (id, revision) = (space.id, space.revision);
        let late = fx::generated::generated(id, "SECRET_KEY_BASE", b"late");
        let (a, b) = (store.clone(), store.clone());
        let (deleted, stored, waited) = race(
            &store,
            "delete_space",
            Point::AfterStatement(24),
            async move { a.delete_space(id, revision).await },
            async move { b.insert_generated_value_if_absent(&late).await },
        )
        .await;
        assert!(waited);
        assert_eq!(deleted, Ok(()));
        if guarded {
            assert_eq!(stored, Err(StoreError::NotFound));
        } else {
            // It read the space before it was gone; the reference refuses.
            assert_eq!(stored, Err(StoreError::InUse));
        }
        assert_eq!(store.list_all_generated_values().await.unwrap(), []);
    })
    .await;
}

/// Two connections empty the cache of one space at once: the second waits
/// for the first and answers the number after it. The row alone does that
/// too, without the space's guard.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_connections_that_start_a_generation_get_two() {
    both_ways(|store, guarded| async move {
        let (_, space) = owner_and_space(&store).await;
        if !guarded {
            store.without_guard("next_cargo_cache_generation");
        }
        let (a, b) = (store.clone(), store.clone());
        let (x, y, waited) = race(
            &store,
            "next_cargo_cache_generation",
            Point::BeforeCommit,
            async move { a.next_cargo_cache_generation(space.id).await },
            async move { b.next_cargo_cache_generation(space.id).await },
        )
        .await;
        assert!(waited);
        assert_eq!((x, y), (Ok(1), Ok(2)));
        assert_eq!(store.cargo_cache_generation(space.id).await, Ok(2));
    })
    .await;
}

/// The cache of a space is emptied while the space is deleted, held once
/// this table's row is deleted and before the space is: statement 25. No
/// generation is left without its space.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_generation_and_the_delete_of_its_space_wait_for_each_other() {
    both_ways(|store, guarded| async move {
        if !guarded {
            store.without_guard("next_cargo_cache_generation");
        }
        let (_, space) = owner_and_space(&store).await;
        let (id, revision) = (space.id, space.revision);
        let (a, b) = (store.clone(), store.clone());
        let (deleted, started, waited) = race(
            &store,
            "delete_space",
            Point::AfterStatement(25),
            async move { a.delete_space(id, revision).await },
            async move { b.next_cargo_cache_generation(id).await },
        )
        .await;
        assert!(waited);
        assert_eq!(deleted, Ok(()));
        let want = if guarded {
            StoreError::NotFound
        } else {
            // It read the space before it was gone; the reference refuses.
            StoreError::InUse
        };
        assert_eq!(started, Err(want));
        assert_eq!(store.cargo_cache_generation(id).await, Ok(0));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_deleted_space_is_locked_before_its_rows_go() {
    both_ways(|store, guarded| async move {
        let (owner, space) = owner_and_space(&store).await;
        if !guarded {
            store.without_guard("delete_space");
        }
        let (a, b) = (store.clone(), store.clone());
        let (id, revision) = (space.id, space.revision);
        let late = ForeignBundle {
            id: ForeignBundleId::new(),
            created_at: NOW,
            space_id: space.id,
            format: "zip".to_owned(),
            size: 10,
            uploaded_by: owner.id,
            expires_at: NOW + 60_000,
        };
        // Held once every child is deleted, before the space: statement
        // 21, after the read of the revision, the two statements that keep
        // the rebuilds' rows, the two that keep who had a volume, and
        // sixteen deletes.
        let (deleted, added, waited) = race(
            &store,
            "delete_space",
            Point::AfterStatement(21),
            async move { a.delete_space(id, revision).await },
            async move { b.put_foreign_bundle(&late, &[], 5).await },
        )
        .await;
        if guarded {
            assert!(waited);
            deleted.unwrap();
            // The bundle's put waited for the space and found it gone.
            assert_eq!(added.map(|_| ()), Err(StoreError::NotFound));
        } else {
            added.unwrap();
            assert_eq!(deleted, Err(StoreError::InUse));
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_owner_guards_the_external_names_of_its_spaces() {
    both_ways(|store, guarded| async move {
        let owner = user(&format!("o{}", &random_hex()[..10]));
        store.insert_user(&owner).await.unwrap();
        if !guarded {
            store.without_guard("insert_space");
        }
        let external = |name: &str| Space {
            external: Some(openseat_store::model::External {
                name: "report".to_owned(),
                id: 0,
            }),
            ..fx::space(name, &owner)
        };
        let (one, two) = (external("sone"), external("stwo"));
        let (a, b) = (store.clone(), store.clone());
        let (x, y, waited) = race(
            &store,
            "insert_space",
            Point::BeforeCommit,
            async move { a.insert_space(&one).await },
            async move { b.insert_space(&two).await },
        )
        .await;
        x.unwrap();
        if guarded {
            assert!(waited);
        }
        // Without the guard, the counter of external numbers makes the
        // second wait, and the unique key refuses its name: no anomaly
        // shows (a finding of piece 5.1-B2).
        assert_eq!(y, Err(StoreError::ExternalNameTaken));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_runs_pruned_are_locked_and_listed_again() {
    both_ways(|store, guarded| async move {
        let (owner, space) = owner_and_space(&store).await;
        let files = fx::bundle(&space, &format!("sha256:{}", random_hex()));
        store.insert_bundle(&files).await.unwrap();
        let version = store.insert_version(&fx::version(&files)).await.unwrap();
        let old = openseat_store::model::Run {
            state: openseat_types::api::runs::RunState::Failed,
            ..runs::run(&version, &owner)
        };
        store.insert_run(&old).await.unwrap();
        if !guarded {
            store.without_guard("prune_runs");
        }
        // Held once the runs are listed, before they are locked: an output
        // comes for the listed run meanwhile.
        let mut listed = store.pause("prune_runs", Point::AfterStatement(1));
        let a = store.clone();
        let id = space.id;
        let pruning = tokio::spawn(async move { a.prune_runs(id, 0, NOW).await });
        listed.reached().await;
        store.insert_output(&runs::output(&old)).await.unwrap();
        listed.release();
        let pruned = pruning.await.unwrap();
        if guarded {
            // Listed again among the locked runs: the run has an output now
            // and stays.
            assert_eq!(pruned.unwrap(), []);
        } else {
            assert_eq!(pruned.map(|_| ()), Err(StoreError::InUse));
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_key_of_the_first_start_lets_one_hub_assign() {
    both_ways(|store, guarded| async move {
        // A space deployed before the upgrade: it has a deployment and no
        // backend.
        let (owner, space) = owner_and_space(&store).await;
        let files = fx::bundle(&space, &format!("sha256:{}", random_hex()));
        store.insert_bundle(&files).await.unwrap();
        store
            .lock_space(&fx::deployment(&files, &owner))
            .await
            .unwrap();
        if !guarded {
            store.without_guard("record_backends_at_start");
        }
        let start = |store: PgStore| async move {
            let configured = vec![("local".to_owned(), "process".to_owned())];
            store
                .record_backends_at_start(BackendsAtStart {
                    configured: &configured,
                    default: "local",
                    default_takes_spaces: true,
                    now: NOW,
                })
                .await
        };
        let (x, y, waited) = race(
            &store,
            "record_backends_at_start",
            Point::BeforeCommit,
            start(store.clone()),
            start(store.clone()),
        )
        .await;
        assert_eq!(
            x.unwrap(),
            AtStart::Recorded {
                assigned: Some(1),
                environments: 0
            }
        );
        if guarded {
            assert!(waited);
            // The second found a backend recorded: no assignment.
            assert_eq!(
                y.unwrap(),
                AtStart::Recorded {
                    assigned: None,
                    environments: 0
                }
            );
        } else {
            // Both decided that nothing was recorded: two assignments, and
            // two events `backend.assigned`.
            assert_eq!(
                y.unwrap(),
                AtStart::Recorded {
                    assigned: Some(0),
                    environments: 0
                }
            );
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_space_guards_a_move_against_a_delete() {
    both_ways(|store, guarded| async move {
        let (_, space) = owner_and_space(&store).await;
        store.record_space_backend(space.id, "local").await.unwrap();
        let space = store.space(space.id).await.unwrap().unwrap();
        if !guarded {
            store.without_guard("update_space_moved");
        }
        let (a, b) = (store.clone(), store.clone());
        let (moved, id, revision) = (space.clone(), space.id, space.revision);
        let (x, y, waited) = race(
            &store,
            "update_space_moved",
            Point::BeforeCommit,
            async move { a.update_space_moved(&moved, "local", "other").await },
            async move { b.delete_space(id, revision).await },
        )
        .await;
        assert_eq!(x.unwrap().backend.as_deref(), Some("other"));
        // The delete waited for the move and found another revision. The
        // move's own write of the row holds the delete back without the
        // guard too: no anomaly shows (the guard keeps the order of the
        // space's guard for every write of its settings).
        assert!(waited);
        assert_eq!(y, Err(StoreError::Conflict));
        let _ = guarded;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_key_of_container_uids_gives_two_spaces_two_ids() {
    both_ways(|store, guarded| async move {
        let (owner, one) = owner_and_space(&store).await;
        // The first ten digits of the random text are its time: another
        // letter keeps the two names apart.
        let two = fx::space(&format!("t{}", &random_hex()[..10]), &owner);
        store.insert_space(&two).await.unwrap();
        if !guarded {
            store.without_guard("allocate_container_uid");
        }
        let (a, b) = (store.clone(), store.clone());
        // Held once the lowest free id is read (after the space's row and
        // its own id), before it is written.
        let (x, y, waited) = race(
            &store,
            "allocate_container_uid",
            Point::AfterStatement(3),
            async move { a.allocate_container_uid(one.id, 10_000, 10_009).await },
            async move { b.allocate_container_uid(two.id, 10_000, 10_009).await },
        )
        .await;
        assert_eq!(waited, guarded);
        if guarded {
            assert_eq!(x.unwrap(), Some(10_000));
            assert_eq!(y.unwrap(), Some(10_001));
        } else {
            // Both read 10000 as free; the second wrote it first, and the
            // unique key refuses the first.
            assert_eq!(y.unwrap(), Some(10_000));
            assert_eq!(x, Err(StoreError::NameTaken));
        }
    })
    .await;
}

/// C58(6), J2: a deletion of a space that writes the row of its data
/// itself takes the space's id first, as a deletion of a row of its data
/// does. A deletion of the space's last earlier row of data, made while
/// the space's deletion is under way, waits for it and then releases the
/// id; without the lock, the space's deletion saw that row, wrote none,
/// and the id stays being released with no row of the space's data.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_deleted_space_s_id_waits_for_the_deletion_of_its_data_row() {
    use openseat_store::model::{Remain, RemainKind};
    use openseat_store::repo::RemainsRepo;
    use openseat_types::event::Event;
    both_ways(|store, guarded| async move {
        let (_, space) = owner_and_space(&store).await;
        assert!(
            store
                .allocate_container_uid(space.id, 10_000, 10_009)
                .await
                .unwrap()
                .is_some()
        );
        let earlier = Remain::new(
            space.id,
            space.name.as_str(),
            Some("c"),
            RemainKind::Data,
            None,
            NOW,
        );
        assert!(store.insert_remain(&earlier).await.unwrap());
        if !guarded {
            store.without_guard("delete_space_leaving");
        }
        let (a, b) = (store.clone(), store.clone());
        let (id, revision) = (space.id, space.revision);
        let event = Event::new("space.deleted", NOW).space(space.id);
        // Held once the row of the space's data was looked for, before the
        // id is marked as being released: after the read of the revision,
        // the two reads of logs, the rows of files and of environments,
        // the lock of the id (guarded only) and the insert of the data row.
        let after_insert = if guarded { 7 } else { 6 };
        let (deleted, removed, waited) = race(
            &store,
            "delete_space_leaving",
            Point::AfterStatement(after_insert),
            async move { a.delete_space_leaving(id, revision, &[], &event).await },
            async move { b.delete_remain(&earlier).await },
        )
        .await;
        assert!(deleted.unwrap());
        assert!(removed.unwrap());
        assert_eq!(waited, guarded);
        let data_rows = store
            .remains_of(id)
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.kind == RemainKind::Data)
            .count();
        // Not found once the space is gone and its id released.
        let held = match store.container_uid(id).await {
            Err(StoreError::NotFound) => None,
            other => other.unwrap(),
        };
        if guarded {
            // Released with the last row of its data, which went after the
            // space: nothing is held, and nothing is left to remove.
            assert_eq!((held, data_rows), (None, 0));
        } else {
            assert_eq!((held.is_some(), data_rows), (true, 0));
        }
    })
    .await;
}

/// A job-kind space with two runs that wait.
async fn two_waiting_runs(store: &PgStore) -> (Space, [openseat_store::model::Run; 2]) {
    let (owner, space) = owner_and_space(store).await;
    let files = fx::bundle(&space, &format!("sha256:{}", random_hex()));
    store.insert_bundle(&files).await.unwrap();
    let version = store.insert_version(&fx::version(&files)).await.unwrap();
    let waiting = [runs::run(&version, &owner), runs::run(&version, &owner)];
    (space, waiting)
}

/// [5.2d1, C84] Two members take two runs of a space that has room for
/// one. Under the placement row's lock the second waits and finds no
/// room; without it both are taken, and the limit is passed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_placement_row_guards_the_limit_of_a_space_s_runs() {
    use openseat_store::model::{NodeId, TakeGate, Taken};
    use openseat_types::api::runs::RunState;
    use openseat_types::settings::Concurrency;
    both_ways(|store, guarded| async move {
        let (space, waiting) = two_waiting_runs(&store).await;
        for run in &waiting {
            store.insert_run(run).await.unwrap();
        }
        if !guarded {
            store.without_guard("take_run");
        }
        let room = TakeGate {
            one: false,
            per_space: Some(1),
            concurrency: Concurrency::Allow,
        };
        let (a, b) = (store.clone(), store.clone());
        let [one, two] = waiting.map(|run| openseat_store::model::Run {
            state: RunState::Running,
            started_at: Some(NOW),
            ..run
        });
        let (x, y, waited) = race(
            &store,
            "take_run",
            Point::BeforeCommit,
            async move {
                a.take_run(&one, &NodeId("node-1".to_owned()), room, false)
                    .await
            },
            async move {
                b.take_run(&two, &NodeId("node-2".to_owned()), room, false)
                    .await
            },
        )
        .await;
        assert!(matches!(x.unwrap(), Taken::Yes(row) if row.node_id == "node-1"));
        let going = store
            .list_unfinished_runs_of(space.id)
            .await
            .unwrap()
            .into_iter()
            .filter(|row| row.state == RunState::Running)
            .count();
        if guarded {
            assert!(waited);
            assert_eq!(y.unwrap(), Taken::NoRoom);
            assert_eq!(going, 1);
        } else {
            // Two runs going, with room for one.
            assert!(matches!(y.unwrap(), Taken::Yes(row) if row.node_id == "node-2"));
            assert_eq!(going, 2);
        }
    })
    .await;
}

/// [5.2d1, C84] Two requests against a queue with one place. Under the
/// placement row's lock the second waits and is refused; without it both
/// are stored.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_placement_row_guards_the_queue_of_a_space() {
    use openseat_store::model::{Admitted, RunGate};
    use openseat_types::settings::Concurrency;
    both_ways(|store, guarded| async move {
        let (space, [one, two]) = two_waiting_runs(&store).await;
        if !guarded {
            store.without_guard("request_run");
        }
        let gate = RunGate {
            concurrency: Concurrency::Queue,
            queue: 1,
        };
        let (a, b) = (store.clone(), store.clone());
        let (x, y, waited) = race(
            &store,
            "request_run",
            Point::BeforeCommit,
            async move { a.request_run(&one, gate).await },
            async move { b.request_run(&two, gate).await },
        )
        .await;
        assert_eq!(x.unwrap(), Admitted::Yes);
        let stored = store.list_unfinished_runs_of(space.id).await.unwrap().len();
        if guarded {
            assert!(waited);
            assert_eq!(y.unwrap(), Admitted::QueueFull(1));
            assert_eq!(stored, 1);
        } else {
            // Two runs wait, in a queue of one.
            assert_eq!(y.unwrap(), Admitted::Yes);
            assert_eq!(stored, 2);
        }
    })
    .await;
}

/// [5.2d1, C84] The same with `skip`: of two requests at once one is
/// admitted, and without the lock both are.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_placement_row_guards_a_space_that_skips() {
    use openseat_store::model::{Admitted, RunGate};
    use openseat_types::api::runs::RunState;
    use openseat_types::settings::Concurrency;
    both_ways(|store, guarded| async move {
        let (_, [one, two]) = two_waiting_runs(&store).await;
        if !guarded {
            store.without_guard("request_run");
        }
        let gate = RunGate {
            concurrency: Concurrency::Skip,
            queue: 9,
        };
        let first = one.id;
        let (a, b) = (store.clone(), store.clone());
        let (x, y, waited) = race(
            &store,
            "request_run",
            Point::BeforeCommit,
            async move { a.request_run(&one, gate).await },
            async move { b.request_run(&two, gate).await },
        )
        .await;
        assert_eq!(x.unwrap(), Admitted::Yes);
        if guarded {
            assert!(waited);
            assert_eq!(y.unwrap(), Admitted::AlreadyActive(first, RunState::Queued));
        } else {
            assert_eq!(y.unwrap(), Admitted::Yes);
        }
    })
    .await;
}

/// The creator's row is locked `FOR KEY SHARE` by `insert_hook` (C21): while
/// `delete_user` holds it `FOR UPDATE`, even after its own delete of the run
/// hooks, a hook of that user waits, and finds the account gone. With a plain
/// read of the row instead, the hook is written and outlives the account (the
/// mutation check of this case: change the statement to a plain `SELECT`).
/// The guard is not one a test can take out by name, so this case runs once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_run_hook_outlives_its_creator_s_account() {
    both_ways(|store, guarded| async move {
        if !guarded {
            return;
        }
        let (_, space) = owner_and_space(&store).await;
        let creator = user(&format!("c{}", &random_hex()[..10]));
        store.insert_user(&creator).await.unwrap();
        let hook = fx::hooks::run_hook(space.id, &creator, "run", &random_hex());
        let (a, b) = (store.clone(), store.clone());
        let (id, revision) = (creator.id, creator.revision);
        let inserted = hook.clone();
        // Held once the account's run hooks are deleted: statement 6, after
        // the read of the revision and the deletes of the codes, content
        // sessions, sessions, tokens and run hooks.
        let (deleted, made, waited) = race(
            &store,
            "delete_user",
            Point::AfterStatement(6),
            async move { a.delete_user(id, revision).await },
            async move { b.insert_hook(&inserted, 10).await },
        )
        .await;
        assert!(waited, "the hook waited for the account's row");
        deleted.unwrap();
        assert_eq!(made, Err(StoreError::NotFound));
        assert!(store.hooks_of_space(space.id).await.unwrap().is_empty());
    })
    .await;
}

/// A galaxy with a quota for one volume of ten bytes and not for two, and
/// the account that owns it.
async fn a_galaxy_with_storage(store: &PgStore) -> (User, Galaxy) {
    let owner = user(&format!("o{}", &random_hex()[..10]));
    store.insert_user(&owner).await.unwrap();
    let mut made = fx::galaxy(&format!("g{}", &random_hex()[..10]));
    made.bounds.volume_quota = 15;
    let member = fx::galaxy_member(&made, Principal::User(owner.id), "owner");
    store.insert_galaxy(&made, &member, 99).await.unwrap();
    (owner, made)
}

fn a_volume(of: &Galaxy, name: &str) -> Volume {
    Volume {
        id: VolumeId::new(),
        created_at: NOW,
        updated_at: NOW,
        revision: 1,
        galaxy_id: of.id,
        name: name.to_owned(),
        kind: "process".to_owned(),
        backend: None,
        quota_bytes: 10,
        method: QuotaMethod::Measured,
        shared_writers: false,
        state: VolumeState::Creating,
        group_id: None,
        project_id: None,
        used_bytes: None,
        unshared_files: None,
        measured_at: None,
        delete_after: None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_key_of_volumes_guards_the_sum_of_their_quotas() {
    both_ways(|store, guarded| async move {
        let (_, galaxy) = a_galaxy_with_storage(&store).await;
        if !guarded {
            store.without_guard("insert_volume");
        }
        let (a, b) = (store.clone(), store.clone());
        let (one, two) = (a_volume(&galaxy, "one"), a_volume(&galaxy, "two"));
        let (x, y, waited) = race(
            &store,
            "insert_volume",
            Point::BeforeCommit,
            async move { a.insert_volume(&one, None).await },
            async move { b.insert_volume(&two, None).await },
        )
        .await;
        x.unwrap();
        assert_eq!(waited, guarded);
        if guarded {
            let full = StoreError::AtLimit {
                bound: "volume_quota",
                max: 15,
            };
            assert_eq!(y, Err(full));
        } else {
            // Twenty bytes of fifteen.
            y.unwrap();
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_volume_guards_its_one_writer() {
    both_ways(|store, guarded| async move {
        let (owner, galaxy) = a_galaxy_with_storage(&store).await;
        let local = [("local".to_owned(), "process".to_owned())];
        store.sync_backends(&local, NOW).await.unwrap();
        let data = a_volume(&galaxy, "data");
        store.insert_volume(&data, None).await.unwrap();
        let made = VolumeStep::Made {
            group_id: None,
            project_id: None,
        };
        store
            .step_volume(data.id, VolumeState::Creating, made, NOW)
            .await
            .unwrap();
        let mut mounts = Vec::new();
        for name in ["ingest", "board"] {
            let mut space = fx::space(name, &owner);
            space.owner = Owner::Galaxy(galaxy.id);
            store
                .insert_space_in_galaxy(&space, owner.id)
                .await
                .unwrap();
            store.record_space_backend(space.id, "local").await.unwrap();
            mounts.push(VolumeMountRow {
                volume_id: data.id,
                space_id: space.id,
                created_at: NOW,
                updated_at: NOW,
                revision: 1,
                path: "/mnt/data".to_owned(),
                read_only: false,
            });
        }
        if !guarded {
            store.without_guard("put_mount");
        }
        let (a, b) = (store.clone(), store.clone());
        let (one, two) = (mounts.remove(0), mounts.remove(0));
        let (x, y, waited) = race(
            &store,
            "put_mount",
            Point::BeforeCommit,
            async move { a.put_mount(&one, 1).await },
            async move { b.put_mount(&two, 1).await },
        )
        .await;
        x.unwrap();
        assert_eq!(waited, guarded);
        if guarded {
            assert_eq!(y, Err(StoreError::WriterTaken));
        } else {
            // Two spaces write to a volume that has one writer.
            y.unwrap();
        }
    })
    .await;
}
