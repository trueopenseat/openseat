//! Backends and rebuilds (stage 4).

use super::{T0, bundle, deployment, environment, space, user, version};
use crate::model::{
    Approved, BackendRow, KindClash, ProtectionCheck, REBUILD_SPACE_DELETED, RebuildRow,
    RebuildSpaceRow, Space, User,
};
use crate::repo::{Store, StoreError};
use openseat_types::api::backends::BackendState;
use openseat_types::api::rebuilds::{RebuildSpaceState, RebuildState};
use openseat_types::id::{RebuildId, SpaceId};

pub fn configured(entries: &[(&str, &str)]) -> Vec<(String, String)> {
    entries
        .iter()
        .map(|(name, kind)| ((*name).to_owned(), (*kind).to_owned()))
        .collect()
}

pub fn rebuild(by: &User) -> RebuildRow {
    RebuildRow {
        id: RebuildId::new(),
        created_at: T0,
        updated_at: T0,
        revision: 1,
        requested_by: Some(by.id),
        state: RebuildState::Running,
        to_backend: None,
        allow_weaker: false,
        include_owner_integrations: false,
    }
}

pub fn rebuild_space(of: &RebuildRow, space: &Space, position: i64) -> RebuildSpaceRow {
    RebuildSpaceRow {
        rebuild_id: of.id,
        space_id: space.id,
        space_name: space.name.clone(),
        position,
        state: RebuildSpaceState::Waiting,
        phase: None,
        deployment_id: None,
        reason: None,
        held_since: None,
        from_backend: None,
    }
}

/// A space with one deployment, as a Hub of stage 3d leaves it.
async fn deployed<S: Store>(store: &S, name: &str, owner: &User) -> Space {
    let sp = space(name, owner);
    store.insert_space(&sp).await.unwrap();
    let b = bundle(&sp, &format!("sha256:{name}"));
    store.insert_bundle(&b).await.unwrap();
    store.lock_space(&deployment(&b, owner)).await.unwrap();
    sp
}

pub async fn backends_and_their_states<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    assert!(store.backends().await.unwrap().is_empty());
    let clashes = store
        .sync_backends(&configured(&[("default", "systemd"), ("gpu", "test")]), T0)
        .await
        .unwrap();
    assert!(clashes.is_empty());
    let rows = store.backends().await.unwrap();
    assert_eq!(
        rows,
        [
            BackendRow {
                name: "default".to_owned(),
                kind: "systemd".to_owned(),
                state: BackendState::Open,
                created_at: T0,
                updated_at: T0,
                revision: 1,
                changed_by: None,
            },
            BackendRow {
                name: "gpu".to_owned(),
                kind: "test".to_owned(),
                state: BackendState::Open,
                created_at: T0,
                updated_at: T0,
                revision: 1,
                changed_by: None,
            },
        ]
    );
    let stopped = store
        .set_backend_state("gpu", BackendState::Stopped, Some(ada.id), T0 + 1)
        .await
        .unwrap();
    assert_eq!(stopped.state, BackendState::Stopped);
    assert_eq!(stopped.changed_by, Some(ada.id));
    assert_eq!(stopped.revision, 2);
    assert_eq!(
        store.backend_state("gpu").await.unwrap(),
        Some(BackendState::Stopped)
    );
    assert_eq!(store.backend_state("none").await.unwrap(), None);
    assert_eq!(
        store
            .set_backend_state("none", BackendState::Open, None, T0)
            .await,
        Err(StoreError::NotFound)
    );
    // `missing` is shown, never stored; nor is a state of a newer Hub.
    for state in [BackendState::Missing, BackendState::Unknown] {
        assert!(matches!(
            store.set_backend_state("gpu", state, None, T0).await,
            Err(StoreError::Invalid(_))
        ));
    }
    assert_eq!(
        store.backend_state("gpu").await.unwrap(),
        Some(BackendState::Stopped)
    );

    // A name recorded with another kind is reported, and nothing changes:
    // not the clash, and not a new name given beside it.
    let clashes = store
        .sync_backends(
            &configured(&[("default", "process"), ("new", "test"), ("gpu", "test")]),
            T0 + 2,
        )
        .await
        .unwrap();
    assert_eq!(
        clashes,
        [KindClash {
            name: "default".to_owned(),
            recorded: "systemd".to_owned(),
            configured: "process".to_owned(),
        }]
    );
    assert_eq!(store.backends().await.unwrap().len(), 2);
    assert_eq!(
        store.backend_state("default").await.unwrap(),
        Some(BackendState::Open)
    );
    // A repeat keeps the state an administrator set.
    store
        .sync_backends(&configured(&[("gpu", "test")]), T0 + 3)
        .await
        .unwrap();
    assert_eq!(
        store.backend_state("gpu").await.unwrap(),
        Some(BackendState::Stopped)
    );

    // What a backend established, replaced each time.
    assert_eq!(store.protections("default").await.unwrap(), None);
    let mut check = ProtectionCheck {
        backend: "default".to_owned(),
        kind: "systemd".to_owned(),
        checked_at: T0,
        hub_version: "0.4.0".to_owned(),
        kind_version: "3".to_owned(),
        result: "{}".to_owned(),
    };
    store.record_protections(&check).await.unwrap();
    check.checked_at = T0 + 5;
    check.result = "{\"fs_isolation\":\"tested\"}".to_owned();
    store.record_protections(&check).await.unwrap();
    assert_eq!(store.protections("default").await.unwrap(), Some(check));
}

pub async fn the_backend_of_a_space_version_run_and_environment<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let sales = space("sales", &ada);
    store.insert_space(&sales).await.unwrap();
    assert_eq!(store.space_backend(sales.id).await.unwrap(), None);
    assert_eq!(store.space(sales.id).await.unwrap().unwrap().backend, None);

    // The first name recorded is kept.
    assert_eq!(
        store
            .record_space_backend(sales.id, "default")
            .await
            .unwrap(),
        "default"
    );
    assert_eq!(
        store.record_space_backend(sales.id, "gpu").await.unwrap(),
        "default"
    );
    assert_eq!(
        store.record_space_backend(SpaceId::new(), "gpu").await,
        Err(StoreError::NotFound)
    );
    let stored = store.space(sales.id).await.unwrap().unwrap();
    assert_eq!(stored.backend.as_deref(), Some("default"));

    // An update of the space's row never writes its backend, and gives
    // back the one recorded.
    let updated = store
        .update_space(&Space {
            backend: Some("elsewhere".to_owned()),
            title: Some("Sales".to_owned()),
            ..stored.clone()
        })
        .await
        .unwrap();
    assert_eq!(updated.backend.as_deref(), Some("default"));
    // So do the Hub socket's write of a space, and a job's activation.
    let titled = store
        .update_title_settings_and_self_access(
            &Space {
                backend: None,
                title: Some("Sales 2".to_owned()),
                ..updated.clone()
            },
            Some(true),
        )
        .await
        .unwrap();
    assert_eq!(titled.backend.as_deref(), Some("default"));
    let mut report = space("report", &ada);
    report.kind = crate::model::SpaceKind::Job;
    report.content_type = "quarto".to_owned();
    store.insert_space(&report).await.unwrap();
    store.record_space_backend(report.id, "gpu").await.unwrap();
    let files = bundle(&report, "sha256:report");
    store.insert_bundle(&files).await.unwrap();
    let mut job = version(&files);
    job.plan = super::runs::job_plan();
    let job = store.insert_version(&job).await.unwrap();
    let mut active = store.space(report.id).await.unwrap().unwrap();
    active.active_version_id = Some(job.id);
    active.backend = Some("elsewhere".to_owned());
    let activated = store.activate_job_version(&active, None).await.unwrap();
    assert_eq!(activated.backend.as_deref(), Some("gpu"));
    assert_eq!(
        store.space_backend(sales.id).await.unwrap().as_deref(),
        Some("default")
    );

    // A move compares the backend it moves from.
    assert_eq!(
        store.set_space_backend(sales.id, "gpu", "other").await,
        Err(StoreError::Conflict)
    );
    assert_eq!(
        store
            .set_space_backend(SpaceId::new(), "default", "gpu")
            .await,
        Err(StoreError::NotFound)
    );
    store
        .set_space_backend(sales.id, "default", "gpu")
        .await
        .unwrap();
    let mut on_gpu = vec![sales.id, report.id];
    on_gpu.sort_by_key(ToString::to_string);
    assert_eq!(store.spaces_on("gpu").await.unwrap(), on_gpu);
    assert!(store.spaces_on("default").await.unwrap().is_empty());
    let api = space("api-1", &ada);
    store.insert_space(&api).await.unwrap();
    store.record_space_backend(api.id, "gpu").await.unwrap();
    let counts = store.space_counts().await.unwrap();
    assert_eq!(counts.len(), 1);
    assert_eq!(counts["gpu"], 3);

    // A version and its runs; an environment by its key.
    let b = bundle(&sales, "sha256:sales");
    store.insert_bundle(&b).await.unwrap();
    let mut v = version(&b);
    v.backend = Some("gpu".to_owned());
    let v = store.insert_version(&v).await.unwrap();
    assert_eq!(
        store
            .version(v.id)
            .await
            .unwrap()
            .unwrap()
            .backend
            .as_deref(),
        Some("gpu")
    );
    assert_eq!(
        store.version_backend(v.id).await.unwrap().as_deref(),
        Some("gpu")
    );
    let r = super::runs::run(&v, &ada);
    store.insert_run(&r).await.unwrap();
    assert_eq!(
        store.run_backend(r.id).await.unwrap().as_deref(),
        Some("gpu")
    );
    let mut env = environment("key-gpu");
    env.backend = Some("gpu".to_owned());
    store.insert_environment(&env).await.unwrap();
    assert_eq!(
        store
            .environment_backend("key-gpu")
            .await
            .unwrap()
            .as_deref(),
        Some("gpu")
    );
    assert_eq!(store.environment_backend("key-none").await.unwrap(), None);
}

pub async fn assigning_what_has_no_backend<S: Store>(store: &S) {
    let ada = user("ada");
    let bob = user("bob");
    store.insert_user(&ada).await.unwrap();
    store.insert_user(&bob).await.unwrap();
    // Two spaces with a deployment, one on a backend already; one without.
    let old = deployed(store, "old", &ada).await;
    let placed = deployed(store, "placed", &ada).await;
    store.record_space_backend(placed.id, "gpu").await.unwrap();
    let empty = space("empty", &ada);
    store.insert_space(&empty).await.unwrap();
    assert_eq!(store.unassigned().await.unwrap(), 1);

    let b = bundle(&old, "sha256:old-2");
    store.insert_bundle(&b).await.unwrap();
    let bare = store.insert_version(&version(&b)).await.unwrap();
    let mut on_gpu = version(&b);
    on_gpu.backend = Some("gpu".to_owned());
    let on_gpu = store.insert_version(&on_gpu).await.unwrap();
    store
        .insert_environment(&environment("key-bare"))
        .await
        .unwrap();
    let mut env = environment("key-gpu");
    env.backend = Some("gpu".to_owned());
    store.insert_environment(&env).await.unwrap();

    // Approvals: by the owner, by someone else, by the owner of a space
    // on another backend.
    let by = |who: &User| Approved {
        version_id: Some(bare.id),
        by: Some(who.id),
        version_at: Some(T0),
        ..Approved::default()
    };
    store.set_approved(old.id, &by(&ada), T0).await.unwrap();
    store.set_approved(empty.id, &by(&bob), T0).await.unwrap();
    store.set_approved(placed.id, &by(&ada), T0).await.unwrap();

    assert_eq!(store.assign_unassigned("default", T0 + 1).await.unwrap(), 1);
    assert_eq!(store.unassigned().await.unwrap(), 0);
    let backend_of = |id| async move { store.space_backend(id).await.unwrap() };
    assert_eq!(backend_of(old.id).await.as_deref(), Some("default"));
    assert_eq!(backend_of(placed.id).await.as_deref(), Some("gpu"));
    assert_eq!(backend_of(empty.id).await, None);
    assert_eq!(
        store.version_backend(bare.id).await.unwrap().as_deref(),
        Some("default")
    );
    assert_eq!(
        store.version_backend(on_gpu.id).await.unwrap().as_deref(),
        Some("gpu")
    );
    assert_eq!(
        store
            .environment_backend("key-bare")
            .await
            .unwrap()
            .as_deref(),
        Some("default")
    );
    assert_eq!(
        store
            .environment_backend("key-gpu")
            .await
            .unwrap()
            .as_deref(),
        Some("gpu")
    );
    let approved = |id| async move { store.space_hub(id).await.unwrap().approved.backend };
    assert_eq!(approved(old.id).await.as_deref(), Some("default"));
    assert_eq!(approved(empty.id).await, None);
    assert_eq!(approved(placed.id).await, None);
    // Repeated, nothing more changes.
    assert_eq!(store.assign_unassigned("other", T0 + 2).await.unwrap(), 0);
    assert_eq!(backend_of(old.id).await.as_deref(), Some("default"));
    assert_eq!(approved(old.id).await.as_deref(), Some("default"));
}

pub async fn one_running_rebuild<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let a = space("a", &ada);
    let b = space("b", &ada);
    store.insert_space(&a).await.unwrap();
    store.insert_space(&b).await.unwrap();
    let first = rebuild(&ada);
    let rows = [rebuild_space(&first, &b, 0), rebuild_space(&first, &a, 1)];
    assert!(store.insert_rebuild(&first, &rows).await.unwrap());
    // Repeated, it is the same rebuild; with other content, it is not.
    assert!(store.insert_rebuild(&first, &rows).await.unwrap());
    assert_eq!(
        store.insert_rebuild(&first, &rows[..1]).await,
        Err(StoreError::Conflict)
    );
    let changed = RebuildRow {
        allow_weaker: true,
        ..first.clone()
    };
    assert_eq!(
        store.insert_rebuild(&changed, &rows).await,
        Err(StoreError::Conflict)
    );
    let second = rebuild(&ada);
    assert!(
        !store
            .insert_rebuild(&second, &[rebuild_space(&second, &a, 0)])
            .await
            .unwrap()
    );
    assert_eq!(store.rebuild(second.id).await.unwrap(), None);
    // One that is over is stored while another runs.
    let old = RebuildRow {
        state: RebuildState::Finished,
        ..rebuild(&ada)
    };
    assert!(
        store
            .insert_rebuild(&old, &[rebuild_space(&old, &a, 0)])
            .await
            .unwrap()
    );
    let (running, spaces) = store.running_rebuild().await.unwrap().unwrap();
    assert_eq!(running, first);
    assert_eq!(spaces, rows);

    // Rows that cannot be stored store nothing.
    let bad = RebuildRow {
        state: RebuildState::Finished,
        ..rebuild(&ada)
    };
    let gone = space("gone", &ada);
    for (spaces, error) in [
        (vec![rebuild_space(&first, &a, 0)], StoreError::Conflict),
        (vec![rebuild_space(&bad, &gone, 0)], StoreError::NotFound),
        (
            vec![rebuild_space(&bad, &a, 0), rebuild_space(&bad, &a, 1)],
            StoreError::NameTaken,
        ),
        (
            vec![rebuild_space(&bad, &a, 0), rebuild_space(&bad, &b, 0)],
            StoreError::NameTaken,
        ),
    ] {
        assert_eq!(store.insert_rebuild(&bad, &spaces).await, Err(error));
        assert_eq!(store.rebuild(bad.id).await.unwrap(), None);
    }

    // A space's progress moves the rebuild on.
    let mut row = rows[0].clone();
    row.state = RebuildSpaceState::Failed;
    row.reason = Some("the build failed".to_owned());
    row.phase = Some("deploying".to_owned());
    store.update_rebuild_space(&row, T0 + 4).await.unwrap();
    let (moved, spaces) = store.rebuild(first.id).await.unwrap().unwrap();
    assert_eq!(spaces[0], row);
    assert_eq!(moved.updated_at, T0 + 4);
    assert_eq!(moved.revision, 2);
    assert_eq!(
        store
            .update_rebuild_space(&rebuild_space(&second, &a, 0), T0)
            .await,
        Err(StoreError::NotFound)
    );
    // A rebuild that is over keeps its spaces as they were, but a space
    // that had not ended takes its end, once.
    assert_eq!(
        store
            .update_rebuild_space(&rebuild_space(&old, &a, 0), T0 + 5)
            .await,
        Err(StoreError::Conflict)
    );
    let mut begun = rebuild_space(&old, &a, 0);
    begun.state = RebuildSpaceState::Deploying;
    assert_eq!(
        store.update_rebuild_space(&begun, T0 + 5).await,
        Err(StoreError::Conflict)
    );
    let (before, _) = store.rebuild(old.id).await.unwrap().unwrap();
    let mut ended = rebuild_space(&old, &a, 0);
    ended.state = RebuildSpaceState::Succeeded;
    store.update_rebuild_space(&ended, T0 + 6).await.unwrap();
    let (after, spaces) = store.rebuild(old.id).await.unwrap().unwrap();
    assert_eq!(spaces, vec![ended.clone()]);
    assert_eq!(after.state, before.state);
    assert_eq!(after.updated_at, T0 + 6);
    assert_eq!(after.revision, before.revision + 1);
    ended.state = RebuildSpaceState::Failed;
    assert_eq!(
        store.update_rebuild_space(&ended, T0 + 7).await,
        Err(StoreError::Conflict)
    );
    assert_eq!(
        store
            .update_rebuild_space(&rebuild_space(&old, &gone, 0), T0 + 7)
            .await,
        Err(StoreError::NotFound)
    );

    // A move under way when its rebuild ended stores its phases to its
    // end (C57); it does not go back to waiting.
    let cut = RebuildRow {
        state: RebuildState::Cancelled,
        ..rebuild(&ada)
    };
    let mut moving = rebuild_space(&cut, &b, 0);
    moving.state = RebuildSpaceState::Deploying;
    moving.phase = Some("handed_over".to_owned());
    assert!(store.insert_rebuild(&cut, &[moving.clone()]).await.unwrap());
    moving.phase = Some("taken".to_owned());
    store.update_rebuild_space(&moving, T0 + 7).await.unwrap();
    assert_eq!(
        store.rebuild(cut.id).await.unwrap().unwrap().1,
        vec![moving.clone()]
    );
    let mut back = moving.clone();
    back.state = RebuildSpaceState::Waiting;
    assert_eq!(
        store.update_rebuild_space(&back, T0 + 7).await,
        Err(StoreError::Conflict)
    );
    moving.state = RebuildSpaceState::Failed;
    moving.phase = None;
    store.update_rebuild_space(&moving, T0 + 8).await.unwrap();
    moving.state = RebuildSpaceState::Deploying;
    assert_eq!(
        store.update_rebuild_space(&moving, T0 + 8).await,
        Err(StoreError::Conflict)
    );

    // `running` is no end.
    assert_eq!(
        store
            .finish_rebuild(first.id, RebuildState::Running, T0 + 8)
            .await,
        Err(StoreError::Conflict)
    );
    assert_eq!(
        store
            .finish_rebuild(RebuildId::new(), RebuildState::Running, T0)
            .await,
        Err(StoreError::NotFound)
    );
    let done = store
        .finish_rebuild(first.id, RebuildState::Cancelled, T0 + 9)
        .await
        .unwrap();
    assert_eq!(done.state, RebuildState::Cancelled);
    assert_eq!(done.updated_at, T0 + 9);
    assert_eq!(done.revision, 3);
    assert_eq!(
        store
            .finish_rebuild(first.id, RebuildState::Finished, T0 + 10)
            .await,
        Err(StoreError::Conflict)
    );
    assert_eq!(
        store
            .finish_rebuild(RebuildId::new(), RebuildState::Finished, T0)
            .await,
        Err(StoreError::NotFound)
    );
    assert_eq!(store.running_rebuild().await.unwrap(), None);
    // With none running, another may start.
    assert!(
        store
            .insert_rebuild(&second, &[rebuild_space(&second, &a, 0)])
            .await
            .unwrap()
    );
}

pub async fn deleting_what_a_rebuild_names<S: Store>(store: &S) {
    let ada = user("ada");
    let root = user("root");
    store.insert_user(&ada).await.unwrap();
    store.insert_user(&root).await.unwrap();
    store
        .sync_backends(&configured(&[("default", "systemd")]), T0)
        .await
        .unwrap();
    store
        .set_backend_state("default", BackendState::Closed, Some(root.id), T0)
        .await
        .unwrap();
    let a = deployed(store, "a", &ada).await;
    let b = space("b", &ada);
    store.insert_space(&b).await.unwrap();
    let c = space("c", &ada);
    store.insert_space(&c).await.unwrap();

    // A finished rebuild of `c`, and a running one of `a`, `b` and `c`.
    let old = RebuildRow {
        state: RebuildState::Finished,
        ..rebuild(&root)
    };
    let mut old_c = rebuild_space(&old, &c, 0);
    old_c.state = RebuildSpaceState::Succeeded;
    store.insert_rebuild(&old, &[old_c.clone()]).await.unwrap();
    let first = rebuild(&root);
    let deployed_by = store
        .list_deployments(a.id, None, 10)
        .await
        .unwrap()
        .remove(0);
    let mut on_a = rebuild_space(&first, &a, 0);
    on_a.deployment_id = Some(deployed_by.id);
    on_a.state = RebuildSpaceState::Deploying;
    let mut on_c = rebuild_space(&first, &c, 2);
    on_c.state = RebuildSpaceState::Succeeded;
    let rows = [on_a, rebuild_space(&first, &b, 1), on_c];
    store.insert_rebuild(&first, &rows).await.unwrap();

    // The administrator who changed a state and started a rebuild can be
    // deleted: neither row refers to the account.
    let root = store.user(root.id).await.unwrap().unwrap();
    store.delete_user(root.id, root.revision).await.unwrap();
    assert_eq!(store.user(root.id).await.unwrap(), None);
    let (kept, _) = store.rebuild(first.id).await.unwrap().unwrap();
    assert_eq!(kept.requested_by, Some(root.id));

    // A space renamed, then deleted: its rows keep the name it had last.
    let b = store
        .update_space(&Space {
            name: "b-2".parse().unwrap(),
            ..store.space(b.id).await.unwrap().unwrap()
        })
        .await
        .unwrap();
    // Both deletions keep the space's rows. In the running rebuild, a
    // space not yet done is skipped and one done is left as it is; a
    // finished rebuild is not changed.
    store.delete_space(b.id, b.revision).await.unwrap();
    store.delete_space_cascade(a.id, a.revision).await.unwrap();
    let c = store.space(c.id).await.unwrap().unwrap();
    store.delete_space(c.id, c.revision).await.unwrap();
    for id in [a.id, b.id, c.id] {
        assert_eq!(store.space(id).await.unwrap(), None);
    }
    let (_, spaces) = store.rebuild(first.id).await.unwrap().unwrap();
    let skipped = |row: &RebuildSpaceRow| RebuildSpaceRow {
        state: RebuildSpaceState::Skipped,
        reason: Some(REBUILD_SPACE_DELETED.to_owned()),
        ..row.clone()
    };
    assert_eq!(
        spaces,
        [
            skipped(&rows[0]),
            RebuildSpaceRow {
                space_name: "b-2".parse().unwrap(),
                ..skipped(&rows[1])
            },
            rows[2].clone(),
        ]
    );
    let (_, spaces) = store.rebuild(old.id).await.unwrap().unwrap();
    assert_eq!(spaces, [old_c]);
    // The running rebuild goes on and ends.
    store
        .finish_rebuild(first.id, RebuildState::Finished, T0 + 1)
        .await
        .unwrap();
}

/// A rebuild's deployment takes a space's lock as a person's does, also
/// when it names the source of the version it rebuilds, which following
/// does not have as its tried commit (stage 4, C58).
pub async fn a_rebuild_locks_a_space_as_a_request_does<S: Store>(store: &S) {
    use crate::model::{DeploymentSource, DeploymentState};
    use openseat_types::api::deployments::DeploymentTrigger;
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let sp = space("sales", &ada);
    store.insert_space(&sp).await.unwrap();
    let b = bundle(&sp, "sha256:sales");
    store.insert_bundle(&b).await.unwrap();
    let mut rebuilt = deployment(&b, &ada);
    rebuilt.trigger = DeploymentTrigger::Rebuild;
    rebuilt.keep_settings = true;
    rebuilt.source = Some(DeploymentSource {
        repository: "acme/sales".to_owned(),
        git_ref: "main".to_owned(),
        commit: "c1".to_owned(),
    });
    store.lock_space(&rebuilt).await.unwrap();
    let read = store.deployment(rebuilt.id).await.unwrap().unwrap();
    assert_eq!(read.trigger, DeploymentTrigger::Rebuild);
    assert_eq!(read.source, rebuilt.source);
    // The lock is held as for any deployment.
    let mut other = deployment(&b, &ada);
    other.trigger = DeploymentTrigger::Rebuild;
    assert_eq!(store.lock_space(&other).await, Err(StoreError::InProgress));
    let mut ended = read.clone();
    ended.state = DeploymentState::Succeeded;
    store
        .update_deployment(&ended, DeploymentState::Queued)
        .await
        .unwrap();
    store.lock_space(&other).await.unwrap();
}

/// Ending a rebuild together with its waiting spaces, and finding the
/// rebuilds that are over with a space that has not ended.
pub async fn ending_a_rebuild_with_its_waiting_spaces<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let a = space("a", &ada);
    let b = space("b", &ada);
    let c = space("c", &ada);
    for sp in [&a, &b, &c] {
        store.insert_space(sp).await.unwrap();
    }
    let first = rebuild(&ada);
    let mut done = rebuild_space(&first, &a, 0);
    done.state = RebuildSpaceState::Succeeded;
    let mut begun = rebuild_space(&first, &b, 1);
    begun.state = RebuildSpaceState::Deploying;
    let rows = [done.clone(), begun.clone(), rebuild_space(&first, &c, 2)];
    assert!(store.insert_rebuild(&first, &rows).await.unwrap());
    assert_eq!(store.unsettled_rebuilds().await.unwrap(), Vec::new());

    // What is no end is refused, and changes nothing.
    for (state, waiting) in [
        (RebuildState::Running, RebuildSpaceState::Skipped),
        (RebuildState::Cancelled, RebuildSpaceState::Waiting),
        (RebuildState::Cancelled, RebuildSpaceState::Deploying),
        (RebuildState::Cancelled, RebuildSpaceState::Succeeded),
    ] {
        assert_eq!(
            store
                .end_rebuild(first.id, state, waiting, "no", T0 + 1)
                .await,
            Err(StoreError::Conflict),
            "{state:?} {waiting:?}"
        );
    }
    assert_eq!(
        store
            .end_rebuild(
                RebuildId::new(),
                RebuildState::Cancelled,
                RebuildSpaceState::Skipped,
                "no",
                T0
            )
            .await,
        Err(StoreError::NotFound)
    );
    let (running, _) = store.running_rebuild().await.unwrap().unwrap();
    assert_eq!(running, first);

    // One step: the rebuild ends, the waiting space with it; the one
    // deploying and the one that ended keep their state.
    let (ended, spaces) = store
        .end_rebuild(
            first.id,
            RebuildState::Cancelled,
            RebuildSpaceState::Skipped,
            "the rebuild was cancelled",
            T0 + 2,
        )
        .await
        .unwrap();
    assert_eq!(ended.state, RebuildState::Cancelled);
    assert_eq!(ended.updated_at, T0 + 2);
    assert_eq!(ended.revision, 2);
    let mut skipped = rebuild_space(&first, &c, 2);
    skipped.state = RebuildSpaceState::Skipped;
    skipped.reason = Some("the rebuild was cancelled".to_owned());
    assert_eq!(spaces, vec![done.clone(), begun.clone(), skipped.clone()]);
    assert_eq!(
        store.rebuild(first.id).await.unwrap(),
        Some((ended.clone(), spaces.clone()))
    );
    assert_eq!(store.running_rebuild().await.unwrap(), None);
    // Once over, it is not ended again.
    assert_eq!(
        store
            .end_rebuild(
                first.id,
                RebuildState::Finished,
                RebuildSpaceState::Failed,
                "no",
                T0 + 3
            )
            .await,
        Err(StoreError::Conflict)
    );

    // Over, with a space still deploying: it is found until that space
    // takes its end. A running rebuild and one that is settled are not.
    let second = rebuild(&ada);
    assert!(
        store
            .insert_rebuild(&second, &[rebuild_space(&second, &a, 0)])
            .await
            .unwrap()
    );
    let settled = RebuildRow {
        state: RebuildState::Finished,
        ..rebuild(&ada)
    };
    let mut ended_row = rebuild_space(&settled, &a, 0);
    ended_row.state = RebuildSpaceState::Failed;
    assert!(store.insert_rebuild(&settled, &[ended_row]).await.unwrap());
    let left = RebuildRow {
        created_at: T0 + 10,
        state: RebuildState::Finished,
        ..rebuild(&ada)
    };
    assert!(
        store
            .insert_rebuild(&left, &[rebuild_space(&left, &b, 0)])
            .await
            .unwrap()
    );
    let found = store.unsettled_rebuilds().await.unwrap();
    assert_eq!(
        found,
        vec![
            (ended.clone(), spaces.clone()),
            (left.clone(), vec![rebuild_space(&left, &b, 0)]),
        ]
    );
    let mut failed = begun.clone();
    failed.state = RebuildSpaceState::Failed;
    failed.reason = Some("the build failed".to_owned());
    store.update_rebuild_space(&failed, T0 + 4).await.unwrap();
    let mut gone = rebuild_space(&left, &b, 0);
    gone.state = RebuildSpaceState::Skipped;
    store.update_rebuild_space(&gone, T0 + 4).await.unwrap();
    assert_eq!(store.unsettled_rebuilds().await.unwrap(), Vec::new());
}

/// A move's activation: the active version and the backend change in one
/// step, or neither does (C57).
pub async fn a_move_activates_and_changes_the_backend_at_once<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let sales = space("sales", &ada);
    store.insert_space(&sales).await.unwrap();
    store.record_space_backend(sales.id, "a").await.unwrap();
    let files = bundle(&sales, "sha256:sales");
    store.insert_bundle(&files).await.unwrap();
    let mut on_b = version(&files);
    on_b.backend = Some("b".to_owned());
    let on_b = store.insert_version(&on_b).await.unwrap();
    let stored = store.space(sales.id).await.unwrap().unwrap();
    let mut active = stored.clone();
    active.active_version_id = Some(on_b.id);
    active.title = Some("Sales".to_owned());

    // From another backend than the recorded one: nothing changes.
    assert_eq!(
        store.update_space_moved(&active, "c", "b").await,
        Err(StoreError::Conflict)
    );
    // From another backend and with an old revision: the backend is
    // checked first, and nothing changes.
    let both = Space {
        revision: stored.revision - 1,
        ..active.clone()
    };
    assert_eq!(
        store.update_space_moved(&both, "c", "b").await,
        Err(StoreError::Conflict)
    );
    // With an old revision: the backend does not change either.
    let old = Space {
        revision: stored.revision - 1,
        ..active.clone()
    };
    assert_eq!(
        store.update_space_moved(&old, "a", "b").await,
        Err(StoreError::Conflict)
    );
    let unchanged = store.space(sales.id).await.unwrap().unwrap();
    assert_eq!(unchanged.backend.as_deref(), Some("a"));
    assert_eq!(unchanged.active_version_id, None);
    assert_eq!(unchanged.revision, stored.revision);
    assert_eq!(
        store
            .update_space_moved(
                &Space {
                    id: SpaceId::new(),
                    ..active.clone()
                },
                "a",
                "b"
            )
            .await,
        Err(StoreError::NotFound)
    );

    let moved = store.update_space_moved(&active, "a", "b").await.unwrap();
    assert_eq!(moved.backend.as_deref(), Some("b"));
    assert_eq!(moved.active_version_id, Some(on_b.id));
    assert_eq!(moved.revision, stored.revision + 1);
    let read = store.space(sales.id).await.unwrap().unwrap();
    assert_eq!(read, moved);
    assert_eq!(
        store.space_backend(sales.id).await.unwrap().as_deref(),
        Some("b")
    );
}

/// What `check` reads for the safeguards (stage 5, piece 5.1-C2), through
/// [`crate::HubStore::safeguard_facts`]: the same facts from either
/// database. Returns them, for a store that can read them another way too.
pub async fn the_facts_of_the_safeguards(store: &crate::HubStore) -> crate::sqlite::SafeguardFacts {
    use crate::model::SecretChange;
    use crate::repo::*;
    let empty = store.safeguard_facts().await.unwrap();
    assert_eq!(empty, crate::sqlite::SafeguardFacts::default());

    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let sales = deployed(store, "sales", &ada).await;
    store.record_space_backend(sales.id, "gpu").await.unwrap();
    let api = space("api-1", &ada);
    store.insert_space(&api).await.unwrap();
    let bare = space("bare", &ada);
    store.insert_space(&bare).await.unwrap();
    let set = |name: &str| SecretChange::Set {
        name: name.to_owned(),
        key_id: "key-1".to_owned(),
        ciphertext: b"sealed".to_vec(),
    };
    store
        .change_secret(sales.id, &set("DB_URL"), T0 + 1)
        .await
        .unwrap();
    store
        .change_secret(sales.id, &set("API_KEY"), T0 + 2)
        .await
        .unwrap();
    store
        .change_secret(api.id, &set("TOKEN"), T0 + 3)
        .await
        .unwrap();
    // A value the Hub made is no secret that somebody gave it: a space that
    // holds nothing else is not counted, or a Hub on an unprotected backend
    // would not start again after it made one.
    let made = super::generated::generated(bare.id, "SECRET_KEY_BASE", b"sealed");
    assert!(store.insert_generated_value_if_absent(&made).await.unwrap());

    store
        .sync_backends(&configured(&[("default", "systemd"), ("gpu", "test")]), T0)
        .await
        .unwrap();
    let check = ProtectionCheck {
        backend: "default".to_owned(),
        kind: "systemd".to_owned(),
        checked_at: T0 + 4,
        hub_version: "0.5.0".to_owned(),
        kind_version: "3".to_owned(),
        result: "{\"fs_isolation\":\"tested\"}".to_owned(),
    };
    store.record_protections(&check).await.unwrap();

    let github = super::integrations::integration("github");
    store.insert_integration(&github).await.unwrap();
    store
        .put_connection(&super::integrations::connection(&ada, &github))
        .await
        .unwrap();

    let facts = store.safeguard_facts().await.unwrap();
    assert_eq!(
        facts,
        crate::sqlite::SafeguardFacts {
            integrations: 1,
            connections: 1,
            secrets: 3,
            secret_spaces: vec![
                ("api-1".to_owned(), None),
                ("sales".to_owned(), Some("gpu".to_owned())),
            ],
            checks: vec![check],
        }
    );
    facts
}

/// The queued runs of a moved space take the version active on its
/// target (C114); a run of a deployment's render, a run that is not
/// queued, one of a version on the target and another space's run keep
/// their own.
pub async fn queued_runs_follow_a_move<S: Store>(store: &S) {
    use super::runs::{job_plan, run};
    use openseat_types::api::runs::{RunState, RunTrigger};
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let mut versions = Vec::new();
    for name in ["sales", "other"] {
        let space = space(name, &ada);
        store.insert_space(&space).await.unwrap();
        store.record_space_backend(space.id, "a").await.unwrap();
        let files = bundle(&space, &format!("sha256:{name}"));
        store.insert_bundle(&files).await.unwrap();
        for (number, on) in [(1, "a"), (2, "b")] {
            let mut v = version(&files);
            v.number = number;
            v.plan = job_plan();
            v.backend = Some(on.to_owned());
            versions.push(store.insert_version(&v).await.unwrap());
        }
    }
    let (old, new, others) = (&versions[0], &versions[1], &versions[2]);
    let queued = run(old, &ada);
    let render = crate::model::Run {
        trigger: RunTrigger::Deploy,
        ..run(old, &ada)
    };
    let going = crate::model::Run {
        state: RunState::Running,
        ..run(old, &ada)
    };
    let on_target = run(new, &ada);
    let elsewhere = run(others, &ada);
    for r in [&queued, &render, &going, &on_target, &elsewhere] {
        store.insert_run(r).await.unwrap();
    }

    let at = T0 + 5;
    assert_eq!(
        store
            .move_queued_runs(old.space_id, "b", new.id, new.number, at)
            .await
            .unwrap(),
        1
    );
    let moved = store.run(queued.id).await.unwrap().unwrap();
    assert_eq!(moved.version_id, new.id);
    assert_eq!(moved.version_number, new.number);
    assert_eq!(moved.revision, queued.revision + 1);
    assert_eq!(moved.updated_at, at);
    assert_eq!(moved.state, RunState::Queued);
    for kept in [&render, &going, &on_target, &elsewhere] {
        let read = store.run(kept.id).await.unwrap().unwrap();
        assert_eq!(read.version_id, kept.version_id, "{kept:?}");
        assert_eq!(read.revision, kept.revision, "{kept:?}");
    }
    // Repeated, it changes nothing more.
    assert_eq!(
        store
            .move_queued_runs(old.space_id, "b", new.id, new.number, at)
            .await
            .unwrap(),
        0
    );
}

/// The rebuild made next after another: by creation time, then by id.
pub async fn the_next_rebuild_by_creation_time_and_id<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let ended = |created_at| {
        let mut row = rebuild(&ada);
        row.state = RebuildState::Finished;
        row.created_at = created_at;
        row.updated_at = created_at;
        row
    };
    let (mut first, mut same_time, later) = (ended(T0), ended(T0), ended(T0 + 5));
    if same_time.id < first.id {
        std::mem::swap(&mut first.id, &mut same_time.id);
    }
    // Stored out of order.
    for row in [&later, &same_time, &first] {
        assert!(store.insert_rebuild(row, &[]).await.unwrap());
    }
    assert_eq!(
        store.next_rebuild(&first).await.unwrap(),
        Some(same_time.clone())
    );
    assert_eq!(
        store.next_rebuild(&same_time).await.unwrap(),
        Some(later.clone())
    );
    assert_eq!(store.next_rebuild(&later).await.unwrap(), None);
}
