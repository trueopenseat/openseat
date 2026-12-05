//! Rows of remains (stage 4, C126): what deletions and moves still have
//! to remove.

use super::backends::{rebuild, rebuild_space};
use super::{T0, bundle, deployment, environment, space, user, version};
use crate::model::{Remain, RemainKind, RemainLogs};
use crate::repo::{Store, StoreError};
use openseat_types::api::rebuilds::RebuildSpaceState;
use openseat_types::event::Event;

/// A deletion writes its rows of remains and its event in the step that
/// deletes the space: none of it when the space is gone or its revision
/// moved on; a row that names what a stored row names keeps the stored
/// one. The rows of its private environments and of its files, with the
/// ids of its logs, are made from the rows the step deletes (C131(1)),
/// also for an environment stored after the caller looked. The rows are
/// read oldest look first, counted, and deleted.
pub async fn a_deletion_leaves_its_rows_in_one_step<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let doomed = space("doomed", &ada);
    store.insert_space(&doomed).await.unwrap();
    // A deployment and a run: their logs are named by the files row.
    let b = bundle(&doomed, "sha256:doomed");
    store.insert_bundle(&b).await.unwrap();
    let d = deployment(&b, &ada);
    store.lock_space(&d).await.unwrap();
    let mut v = version(&b);
    v.backend = Some("a".to_owned());
    let v = store.insert_version(&v).await.unwrap();
    let run = super::runs::run(&v, &ada);
    store.insert_run(&run).await.unwrap();
    // A private environment of the space, and a shared one.
    let mut private = environment("py-1");
    private.private_space_id = Some(doomed.id);
    private.backend = Some("a".to_owned());
    store.insert_environment(&private).await.unwrap();
    let mut shared = environment("py-shared");
    shared.backend = Some("a".to_owned());
    store.insert_environment(&shared).await.unwrap();
    let doomed = store.space(doomed.id).await.unwrap().unwrap();

    // A move's remains on `c`, from before the deletion.
    let earlier = Remain::new(doomed.id, "doomed", Some("c"), RemainKind::Data, None, T0);
    assert!(store.insert_remain(&earlier).await.unwrap());
    // Written again: the stored row is kept.
    let again = Remain {
        since: T0 + 9,
        ..earlier.clone()
    };
    assert!(!store.insert_remain(&again).await.unwrap());
    store
        .note_remain_try(&earlier, T0 + 1, "busy")
        .await
        .unwrap();

    let rows = [
        Remain::new(
            doomed.id,
            "doomed",
            Some("a"),
            RemainKind::Data,
            None,
            T0 + 2,
        ),
        Remain::new(
            doomed.id,
            "doomed",
            Some("c"),
            RemainKind::Data,
            None,
            T0 + 2,
        ),
    ];
    let event = Event::new("space.deleted", T0 + 2).space(doomed.id);

    // A stale revision: nothing.
    assert_eq!(
        store
            .delete_space_leaving(doomed.id, doomed.revision + 1, &rows, &event)
            .await,
        Err(StoreError::Conflict)
    );
    assert!(store.space(doomed.id).await.unwrap().is_some());
    assert_eq!(store.remains_of(doomed.id).await.unwrap().len(), 1);
    assert!(
        store
            .list_events(Some(doomed.id), None, 10)
            .await
            .unwrap()
            .is_empty()
    );

    assert!(
        store
            .delete_space_leaving(doomed.id, doomed.revision, &rows, &event)
            .await
            .unwrap()
    );
    assert!(store.space(doomed.id).await.unwrap().is_none());
    let events = store.list_events(Some(doomed.id), None, 10).await.unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, "space.deleted");
    // The event written again, as the event writer does: kept once.
    store
        .insert_events(std::slice::from_ref(&event))
        .await
        .unwrap();
    assert_eq!(
        store
            .list_events(Some(doomed.id), None, 10)
            .await
            .unwrap()
            .len(),
        1
    );

    let stored = store.remains_of(doomed.id).await.unwrap();
    assert_eq!(stored.len(), 4, "{stored:#?}");
    // Only the shared environment's row is left.
    let left = store
        .list_environments_in_state(private.state)
        .await
        .unwrap();
    assert_eq!(
        left.iter().map(|e| e.key.as_str()).collect::<Vec<_>>(),
        ["py-shared"]
    );
    // Never tried first, the oldest first; the one tried comes last, with
    // its try, and is the one written first.
    let last = stored.last().unwrap();
    assert!(last.same(&earlier));
    assert_eq!(
        (
            last.since,
            last.tries,
            last.tried_at,
            last.last_error.as_deref()
        ),
        (T0, 1, Some(T0 + 1), Some("busy"))
    );
    for row in &stored[..3] {
        assert_eq!((row.tries, row.tried_at, row.since), (0, None, T0 + 2));
    }
    let files = stored.iter().find(|r| r.kind == RemainKind::Files).unwrap();
    assert_eq!(
        (
            files.backend.as_deref(),
            files.key.as_deref(),
            files.space_name.as_str()
        ),
        (None, None, "doomed")
    );
    assert_eq!(
        files.logs,
        RemainLogs {
            deployments: vec![d.id],
            runs: vec![run.id],
        }
    );
    for row in stored.iter().filter(|r| r.kind != RemainKind::Files) {
        assert_eq!(row.logs, RemainLogs::default());
    }
    let environment = stored
        .iter()
        .find(|r| r.kind == RemainKind::Environment)
        .unwrap();
    assert_eq!(
        (environment.backend.as_deref(), environment.key.as_deref()),
        (Some("a"), Some("py-1"))
    );
    assert_eq!(environment.space_name, "doomed");

    // A second deletion of a space that is gone: nothing.
    assert!(
        !store
            .delete_space_leaving(doomed.id, doomed.revision, &rows, &event)
            .await
            .unwrap()
    );

    // Read across spaces, at most `limit`, the one tried longest ago
    // last but one.
    let listed = store.list_remains(10).await.unwrap();
    assert_eq!(listed, stored);
    assert_eq!(store.list_remains(2).await.unwrap(), stored[..2]);
    store
        .note_remain_try(&stored[0], T0 + 5, "helper silent")
        .await
        .unwrap();
    let listed = store.list_remains(10).await.unwrap();
    assert!(listed[listed.len() - 2].same(&earlier));
    assert!(listed[listed.len() - 1].same(&stored[0]));

    // Deleted once gone; a second delete finds nothing.
    for row in &stored {
        assert!(store.delete_remain(row).await.unwrap());
        assert!(!store.delete_remain(row).await.unwrap());
    }
    assert!(store.list_remains(10).await.unwrap().is_empty());
    assert_eq!(
        store.note_remain_try(&earlier, T0 + 6, "x").await,
        Err(StoreError::NotFound)
    );
}

/// A move writes the rows of the places it is about to put data on and to
/// leave, and ends the rows of places that became the space's own, in the
/// write of its phase (C131(2)); a row stored already is kept as it is,
/// and a row the store refuses to write writes and deletes nothing. The
/// time a move holds its space and its source are kept.
pub async fn a_move_writes_and_ends_its_rows_with_its_phase<S: Store>(store: &S) {
    let ada = user("ada");
    let root = user("root");
    store.insert_user(&ada).await.unwrap();
    store.insert_user(&root).await.unwrap();
    let moving = space("moving", &ada);
    store.insert_space(&moving).await.unwrap();
    let on_b = Remain::new(moving.id, "moving", Some("b"), RemainKind::Data, None, T0);
    let on_c = Remain::new(moving.id, "moving", Some("c"), RemainKind::Data, None, T0);
    let env_b = Remain::new(
        moving.id,
        "moving",
        Some("b"),
        RemainKind::Environment,
        Some("k"),
        T0,
    );
    for row in [&on_c, &env_b] {
        assert!(store.insert_remain(row).await.unwrap());
    }
    store.note_remain_try(&on_c, T0 + 1, "busy").await.unwrap();
    let run = rebuild(&root);
    let mut row = rebuild_space(&run, &moving, 0);
    store.insert_rebuild(&run, &[row.clone()]).await.unwrap();

    // Refused: the row names no rebuild that exists. Nothing written or
    // deleted.
    let mut stray = row.clone();
    stray.rebuild_id = openseat_types::id::RebuildId::new();
    let later_b = Remain::new(
        moving.id,
        "moving",
        Some("b"),
        RemainKind::Data,
        None,
        T0 + 2,
    );
    let later_c = Remain::new(
        moving.id,
        "moving",
        Some("c"),
        RemainKind::Data,
        None,
        T0 + 2,
    );
    assert_eq!(
        store
            .update_rebuild_space_remains(&stray, T0 + 1, std::slice::from_ref(&later_b), &[])
            .await,
        Err(StoreError::NotFound)
    );
    assert_eq!(store.remains_of(moving.id).await.unwrap().len(), 2);

    // The first phase: the row of `b` is written, and the row of `c`,
    // stored already, is kept with its try.
    row.state = RebuildSpaceState::Deploying;
    row.phase = Some("stopping".to_owned());
    row.held_since = Some(T0 + 2);
    row.from_backend = Some("c".to_owned());
    store
        .update_rebuild_space_remains(&row, T0 + 2, &[later_b.clone(), later_c.clone()], &[])
        .await
        .unwrap();
    let left = store.remains_of(moving.id).await.unwrap();
    assert_eq!(left.len(), 3, "{left:#?}");
    let b = left.iter().find(|r| r.same(&on_b)).unwrap();
    assert_eq!((b.since, b.tries), (T0 + 2, 0));
    let c = left.iter().find(|r| r.same(&on_c)).unwrap();
    assert_eq!((c.since, c.tries, c.tried_at), (T0, 1, Some(T0 + 1)));
    let (_, rows) = store.rebuild(run.id).await.unwrap().unwrap();
    assert_eq!(rows, [row.clone()]);
    assert_eq!(
        (rows[0].held_since, rows[0].from_backend.as_deref()),
        (Some(T0 + 2), Some("c"))
    );

    // An ordinary write keeps the rows of remains, the time and the source.
    row.phase = Some("draining".to_owned());
    store.update_rebuild_space(&row, T0 + 3).await.unwrap();
    assert_eq!(store.remains_of(moving.id).await.unwrap().len(), 3);
    let (_, rows) = store.rebuild(run.id).await.unwrap().unwrap();
    assert_eq!(rows[0].held_since, Some(T0 + 2));
    assert_eq!(rows[0].from_backend.as_deref(), Some("c"));

    // The end: the place it went back to is the space's own again; only
    // that row goes, the environment's stays.
    row.phase = None;
    row.held_since = None;
    store
        .update_rebuild_space_remains(&row, T0 + 4, &[], std::slice::from_ref(&on_c))
        .await
        .unwrap();
    let left = store.remains_of(moving.id).await.unwrap();
    assert_eq!(left.len(), 2, "{left:#?}");
    assert!(left.iter().any(|r| r.same(&on_b)));
    assert!(left.iter().any(|r| r.same(&env_b)));
}
