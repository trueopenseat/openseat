//! The gate the Hub sets on starts (stage 5, C57(3)): while it answers no,
//! the dispatcher starts no instance; what runs keeps running and serves.

mod common;

use common::{App, Hub, secs};
use openseat_dispatch::{Gate, InstanceState};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[tokio::test]
async fn no_instance_starts_while_the_gate_is_shut_and_what_runs_goes_on() {
    let h = Hub::new();
    let open = Arc::new(AtomicBool::new(false));
    let gate = Arc::clone(&open);
    h.d.gate_starts(Arc::new(move || gate.load(Ordering::SeqCst)));
    // The scaler keeps two idle instances started, once it may.
    let app = App::session().tune(|s| {
        s.capacity.slots_per_instance = Some(1);
        s.capacity.max_instances = Some(4);
        s.capacity.spare_slots = Some(2);
    });
    h.d.set_spec(app.space, app.spec("h1"), Gate::ReadyFirst)
        .wait()
        .await
        .unwrap();
    h.settle().await;
    h.run(secs(10)).await;
    assert_eq!(h.starts(), 0, "an instance started while the gate was shut");

    open.store(true, Ordering::SeqCst);
    h.run(secs(2)).await;
    assert_eq!(h.in_state(app.space, InstanceState::Ready).len(), 2);
    assert_eq!(h.starts(), 2);

    // Shut again: the instances keep running, and a new spec waits for
    // its candidate.
    open.store(false, Ordering::SeqCst);
    let change = h.d.set_spec(app.space, app.spec("h2"), Gate::ReadyFirst);
    h.run(secs(10)).await;
    assert_eq!(h.starts(), 2, "a candidate started while the gate was shut");
    assert_eq!(h.in_state(app.space, InstanceState::Ready).len(), 2);
    open.store(true, Ordering::SeqCst);
    h.run(secs(5)).await;
    change.wait().await.unwrap();
    assert!(h.starts() > 2);
}

/// C58(6), L5: a request refused because the gate is shut is answered
/// with `storage.database_unavailable` and its one fixed text, as every
/// answer with that code (P5, C47).
#[tokio::test]
async fn a_request_refused_while_the_gate_is_shut_has_the_one_fixed_text() {
    let h = Hub::new();
    h.d.gate_starts(Arc::new(|| false));
    let app = App::request().tune(|s| {
        s.capacity.wait_timeout = Some(openseat_types::units::Duration::from_secs(1));
    });
    let _change = h.d.set_spec(app.space, app.spec("h1"), Gate::ReadyFirst);
    h.settle().await;
    let d = h.d.clone();
    let space = app.space;
    let acquired =
        tokio::spawn(async move { d.acquire(space, openseat_dispatch::Request::held()).await });
    h.run(secs(3)).await;
    let acquired = acquired.await.unwrap();
    let refusal = match acquired {
        openseat_dispatch::Acquired::AtCapacity(refusal) => refusal,
        _ => panic!("the request was not refused"),
    };
    assert_eq!(
        refusal.code,
        openseat_types::error::ErrorCode::StorageDatabaseUnavailable
    );
    assert_eq!(
        refusal.message,
        openseat_types::error::DATABASE_UNAVAILABLE_MESSAGE
    );
    assert_eq!(h.starts(), 0);
}
