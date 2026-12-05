//! Rows of remains (stage 4, C126): what deletions and moves still have
//! to remove.

use super::backends::{rebuild, rebuild_space};
use super::{T0, space, user};
use crate::model::{Remain, RemainKind};
use crate::repo::{Store, StoreError};
use openseat_types::api::rebuilds::RebuildSpaceState;
use openseat_types::event::Event;

/// A deletion writes its rows of remains and its event in the step that
/// deletes the space: none of it when the space is gone or its revision
/// moved on; a row that names what a stored row names keeps the stored
/// one. The rows are read oldest try first, counted, and deleted.
pub async fn a_deletion_leaves_its_rows_in_one_step<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let doomed = space("doomed", &ada);
    store.insert_space(&doomed).await.unwrap();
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
        Remain::new(
            doomed.id,
            "doomed",
            Some("a"),
            RemainKind::Environment,
            Some("py-1"),
            T0 + 2,
        ),
        Remain::new(doomed.id, "doomed", None, RemainKind::Files, None, T0 + 2),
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
        (files.backend.as_deref(), files.key.as_deref()),
        (None, None)
    );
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

/// A move towards a backend deletes the row of the space's data there in
/// the write of its phase, and only there; a row the store refuses to
/// write deletes nothing. The time a move holds its space is kept.
pub async fn a_move_towards_a_backend_ends_its_remains_there<S: Store>(store: &S) {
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
    for row in [&on_b, &on_c, &env_b] {
        assert!(store.insert_remain(row).await.unwrap());
    }
    let run = rebuild(&root);
    let mut row = rebuild_space(&run, &moving, 0);
    store.insert_rebuild(&run, &[row.clone()]).await.unwrap();

    // Refused: the row names no rebuild that exists. Nothing deleted.
    let mut stray = row.clone();
    stray.rebuild_id = openseat_types::id::RebuildId::new();
    assert_eq!(
        store
            .update_rebuild_space_towards(&stray, T0 + 1, "b")
            .await,
        Err(StoreError::NotFound)
    );
    assert_eq!(store.remains_of(moving.id).await.unwrap().len(), 3);

    row.state = RebuildSpaceState::Deploying;
    row.phase = Some("stopping".to_owned());
    row.held_since = Some(T0 + 2);
    store
        .update_rebuild_space_towards(&row, T0 + 2, "b")
        .await
        .unwrap();
    let left = store.remains_of(moving.id).await.unwrap();
    assert_eq!(left.len(), 2, "{left:#?}");
    assert!(left.iter().any(|r| r.same(&on_c)));
    assert!(left.iter().any(|r| r.same(&env_b)));
    let (_, rows) = store.rebuild(run.id).await.unwrap().unwrap();
    assert_eq!(rows, [row.clone()]);
    assert_eq!(rows[0].held_since, Some(T0 + 2));

    // An ordinary write keeps the rows of remains, and the time it is given.
    row.phase = Some("draining".to_owned());
    store.update_rebuild_space(&row, T0 + 3).await.unwrap();
    assert_eq!(store.remains_of(moving.id).await.unwrap().len(), 2);
    let (_, rows) = store.rebuild(run.id).await.unwrap().unwrap();
    assert_eq!(rows[0].held_since, Some(T0 + 2));
}
