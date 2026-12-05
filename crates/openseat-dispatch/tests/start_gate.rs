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
