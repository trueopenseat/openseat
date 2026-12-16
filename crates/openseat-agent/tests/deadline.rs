//! The moving deadline that the agent holds on its own clock (stage 6,
//! piece 6.3-B; C36, C53): `confirm_run` and `confirm_instance` set it to
//! the agent's clock from boot plus what the Hub says is left; when no
//! confirmation came by then, the agent writes the mark `deadline` in its
//! own directory and tells the launcher to stop the workload.

mod common;
use common::*;
use openseat_agent::deadline::{MARK_NAME, Mark, boot_ms, read_mark};
use openseat_shim::wire::{Ended, Frame, StopResult};
use serde_json::json;
use std::time::{Duration, Instant};

const RUN: &str = "0b9d9ee7-0000-4000-8000-000000000001";
const OTHER_RUN: &str = "0b9d9ee7-0000-4000-8000-000000000002";

fn mark_path(rig: &Rig) -> std::path::PathBuf {
    rig.dir.path().join("log").join(MARK_NAME)
}

/// The frame the launcher reads next, within `within`, or `None`.
async fn next_frame(l: &mut tokio::net::UnixStream, within: Duration) -> Option<Frame> {
    tokio::time::timeout(within, read_launcher_frame(l))
        .await
        .ok()
        .flatten()
}

/// [C36] A confirmation sets the deadline on the agent's clock from boot,
/// to now plus what is left, and the answer says it.
#[tokio::test]
async fn a_confirmation_sets_the_deadline_on_the_agents_clock_and_is_acknowledged() {
    let rig = Rig::new().await;
    let (mut hub, _) = rig.hub(MEMBER, 7).await;
    let before = boot_ms();
    let r = hub
        .request(json!({"type": "confirm_run", "run_id": RUN, "epoch": 7, "grace_ms": 60_000}))
        .await
        .unwrap();
    let after = boot_ms();
    assert_eq!(msg_type(&r), "ok", "{r:?}");
    let at = r["deadline_ms"].as_u64().expect("the new deadline");
    assert!(
        at >= before + 60_000 && at <= after + 60_000,
        "{before} {at} {after}"
    );
    assert!(!mark_path(&rig).exists(), "no mark before the deadline");
}

/// [C36, C53] With no confirmation by its deadline the agent writes the
/// mark first, in its own directory, and then tells the launcher to stop
/// the workload (TERM, then KILL after five seconds).
#[tokio::test]
async fn at_the_deadline_the_mark_is_written_and_the_launcher_is_told_to_stop() {
    let rig = Rig::new().await;
    let (mut hub, _) = rig.hub(MEMBER, 1).await;
    let mut l = rig.launcher().await;
    write_frame(&mut l, &Frame::Started { pid: 42 }).await;
    let asked = Instant::now();
    let r = hub
        .request(json!({"type": "confirm_run", "run_id": RUN, "epoch": 1, "grace_ms": 400}))
        .await
        .unwrap();
    assert_eq!(msg_type(&r), "ok", "{r:?}");
    let f = next_frame(&mut l, WAIT).await;
    let took = asked.elapsed();
    assert_eq!(f, Some(Frame::Stop { grace_ms: 5_000 }));
    assert!(
        took >= Duration::from_millis(350) && took < Duration::from_secs(3),
        "{took:?}"
    );
    let mark: Mark = read_mark(&std::fs::read_to_string(mark_path(&rig)).unwrap())
        .expect("the mark is written before the stop");
    let wall = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    assert!(
        (wall - mark.wall_ms).abs() < 5_000,
        "the mark names the time of day of the deadline: {mark:?}"
    );
    write_frame(
        &mut l,
        &Frame::StopResult(StopResult {
            term_sent: true,
            kill_sent: false,
            ended: true,
            refused: vec![],
        }),
    )
    .await;
    // A confirmation after the deadline came does not arm it again.
    let r = hub
        .request(json!({"type": "confirm_run", "run_id": RUN, "epoch": 1, "grace_ms": 60_000}))
        .await
        .unwrap();
    assert_eq!(r["code"], "agent.deadline_came", "{r:?}");
}

/// [C36] Each accepted confirmation is the deadline: one moved on before
/// it comes is not acted on at the first.
#[tokio::test]
async fn a_confirmation_moves_the_deadline_on() {
    let rig = Rig::new().await;
    let (mut hub, _) = rig.hub(MEMBER, 1).await;
    let mut l = rig.launcher().await;
    write_frame(&mut l, &Frame::Started { pid: 42 }).await;
    for grace in [500, 4_000] {
        let r = hub
            .request(json!({"type": "confirm_run", "run_id": RUN, "epoch": 1, "grace_ms": grace}))
            .await
            .unwrap();
        assert_eq!(msg_type(&r), "ok", "{r:?}");
    }
    assert_eq!(next_frame(&mut l, Duration::from_millis(1_800)).await, None);
    assert!(!mark_path(&rig).exists());
    assert_eq!(
        next_frame(&mut l, WAIT).await,
        Some(Frame::Stop { grace_ms: 5_000 })
    );
    assert!(mark_path(&rig).exists());
}

/// [C36] A workload that ended by itself before its deadline is not
/// stopped, and there is no mark: its end is its own.
#[tokio::test]
async fn a_workload_that_ended_before_its_deadline_has_no_mark() {
    let rig = Rig::new().await;
    let (mut hub, _) = rig.hub(MEMBER, 1).await;
    let mut l = rig.launcher().await;
    write_frame(&mut l, &Frame::Started { pid: 42 }).await;
    let r = hub
        .request(json!({"type": "confirm_run", "run_id": RUN, "epoch": 1, "grace_ms": 600}))
        .await
        .unwrap();
    assert_eq!(msg_type(&r), "ok", "{r:?}");
    write_frame(
        &mut l,
        &Frame::Ended(Ended {
            code: Some(0),
            signal: None,
            deadline: false,
        }),
    )
    .await;
    assert_eq!(next_frame(&mut l, Duration::from_millis(1_500)).await, None);
    assert!(!mark_path(&rig).exists());
}

/// [C32, C36] A confirmation names the connection's own epoch and the one
/// run the agent holds a deadline for; any other is refused and changes
/// nothing.
#[tokio::test]
async fn a_confirmation_of_another_epoch_or_run_is_refused() {
    let rig = Rig::new().await;
    let (mut hub, _) = rig.hub(MEMBER, 3).await;
    let r = hub
        .request(json!({"type": "confirm_run", "run_id": RUN, "epoch": 2, "grace_ms": 60_000}))
        .await
        .unwrap();
    assert_eq!(r["code"], "agent.bad_message", "{r:?}");
    let r = hub
        .request(json!({"type": "confirm_run", "run_id": RUN, "epoch": 3}))
        .await
        .unwrap();
    assert_eq!(r["code"], "agent.bad_message", "{r:?}");
    let r = hub
        .request(json!({"type": "confirm_run", "run_id": RUN, "epoch": 3, "grace_ms": 60_000}))
        .await
        .unwrap();
    assert_eq!(msg_type(&r), "ok", "{r:?}");
    let r = hub
        .request(
            json!({"type": "confirm_run", "run_id": OTHER_RUN, "epoch": 3, "grace_ms": 60_000}),
        )
        .await
        .unwrap();
    assert_eq!(r["code"], "agent.bad_message", "{r:?}");
    let r = hub
        .request(json!({"type": "confirm_instance", "epoch": 3, "grace_ms": 60_000}))
        .await
        .unwrap();
    assert_eq!(r["code"], "agent.bad_message", "{r:?}");
}

/// [C75 of stage 5] An instance's deadline is held the same way: at it the
/// workload is stopped.
#[tokio::test]
async fn an_instances_deadline_stops_its_workload() {
    let rig = Rig::new().await;
    let (mut hub, _) = rig.hub(MEMBER, 1).await;
    let mut l = rig.launcher().await;
    write_frame(&mut l, &Frame::Started { pid: 42 }).await;
    let r = hub
        .request(json!({"type": "confirm_instance", "epoch": 1, "grace_ms": 300}))
        .await
        .unwrap();
    assert_eq!(msg_type(&r), "ok", "{r:?}");
    assert_eq!(
        next_frame(&mut l, WAIT).await,
        Some(Frame::Stop { grace_ms: 5_000 })
    );
}

async fn write_frame(l: &mut tokio::net::UnixStream, f: &Frame) {
    openseat_agent::launcher::write_frame(l, f).await.unwrap();
}
