//! The moving deadline that the agent holds on its own clock (stage 6,
//! piece 6.3-B; C36, C53): `confirm_run` and `confirm_instance` set it to
//! the agent's clock from boot plus what the Hub says is left; when no
//! confirmation came by then, the agent writes the mark `deadline` in its
//! own directory and tells the launcher to stop the workload.

mod common;
use common::*;
use openseat_agent::deadline::{MARK_NAME, Mark, boot_ms, read_mark};
use openseat_agent::testkit::Hub;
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
/// to the moment the Hub stamped it plus what was left then, and the
/// answer says it.
#[tokio::test]
async fn a_confirmation_sets_the_deadline_on_the_agents_clock_and_is_acknowledged() {
    let rig = Rig::new().await;
    let (mut hub, _) = rig.hub(MEMBER, 7).await;
    let before = boot_ms();
    let r = hub
        .request(json!({"type": "confirm_run", "run_id": RUN, "epoch": 7, "grace_ms": 60_000, "hub_sent_ms": boot_ms()}))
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
        .request(json!({"type": "confirm_run", "run_id": RUN, "epoch": 1, "grace_ms": 400, "hub_sent_ms": boot_ms()}))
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
    assert!(
        !mark.stopped,
        "stopping until the launcher answers: {mark:?}"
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
    let stopped = wait_for_mark(&rig, |m| m.is_some_and(|m| m.stopped)).await;
    assert!(stopped, "the launcher signalled it: the mark is stopped");
    // A confirmation after the deadline came does not arm it again.
    let r = hub
        .request(json!({"type": "confirm_run", "run_id": RUN, "epoch": 1, "grace_ms": 60_000, "hub_sent_ms": boot_ms()}))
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
            .request(json!({"type": "confirm_run", "run_id": RUN, "epoch": 1, "grace_ms": grace, "hub_sent_ms": boot_ms()}))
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
        .request(json!({"type": "confirm_run", "run_id": RUN, "epoch": 1, "grace_ms": 600, "hub_sent_ms": boot_ms()}))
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
        .request(json!({"type": "confirm_run", "run_id": RUN, "epoch": 2, "grace_ms": 60_000, "hub_sent_ms": boot_ms()}))
        .await
        .unwrap();
    assert_eq!(r["code"], "agent.bad_message", "{r:?}");
    let r = hub
        .request(json!({"type": "confirm_run", "run_id": RUN, "epoch": 3}))
        .await
        .unwrap();
    assert_eq!(r["code"], "agent.bad_message", "{r:?}");
    // Without the moment the Hub stamped it.
    let r = hub
        .request(json!({"type": "confirm_run", "run_id": RUN, "epoch": 3, "grace_ms": 60_000}))
        .await
        .unwrap();
    assert_eq!(r["code"], "agent.bad_message", "{r:?}");
    let r = hub
        .request(json!({"type": "confirm_run", "run_id": RUN, "epoch": 3, "grace_ms": 60_000, "hub_sent_ms": boot_ms()}))
        .await
        .unwrap();
    assert_eq!(msg_type(&r), "ok", "{r:?}");
    let r = hub
        .request(
            json!({"type": "confirm_run", "run_id": OTHER_RUN, "epoch": 3, "grace_ms": 60_000, "hub_sent_ms": boot_ms()}),
        )
        .await
        .unwrap();
    assert_eq!(r["code"], "agent.bad_message", "{r:?}");
    let r = hub
        .request(json!({"type": "confirm_instance", "epoch": 3, "grace_ms": 60_000, "hub_sent_ms": boot_ms()}))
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
        .request(json!({"type": "confirm_instance", "epoch": 1, "grace_ms": 300, "hub_sent_ms": boot_ms()}))
        .await
        .unwrap();
    assert_eq!(msg_type(&r), "ok", "{r:?}");
    assert_eq!(
        next_frame(&mut l, WAIT).await,
        Some(Frame::Stop { grace_ms: 5_000 })
    );
}

/// [C36] A confirmation that reaches the agent late (held in a buffer, a
/// connection being made, a frozen agent) does not move the deadline past
/// the Hub's: what it waited for after the Hub stamped it is not added.
#[tokio::test]
async fn a_confirmation_delivered_late_does_not_move_the_deadline_past_the_hubs() {
    let rig = Rig::new().await;
    let (mut hub, _) = rig.hub(MEMBER, 1).await;
    let mut l = rig.launcher().await;
    write_frame(&mut l, &Frame::Started { pid: 42 }).await;
    // Stamped 3 s ago with 3.5 s left: the Hub's deadline is in 0.5 s.
    let stamped = boot_ms() - 3_000;
    let r = hub
        .request(json!({"type": "confirm_run", "run_id": RUN, "epoch": 1, "grace_ms": 3_500, "hub_sent_ms": stamped}))
        .await
        .unwrap();
    let now = boot_ms();
    assert_eq!(msg_type(&r), "ok", "{r:?}");
    let at = r["deadline_ms"].as_u64().unwrap();
    assert!(
        at <= now + 1_000,
        "the Hub's deadline, not 3.5 s on: {at} {now}"
    );
    assert_eq!(
        next_frame(&mut l, Duration::from_millis(2_000)).await,
        Some(Frame::Stop { grace_ms: 5_000 })
    );
}

/// [C36] A confirmation on a connection whose `hello` carried no clock of
/// the Hub's is refused: its delay could not be told.
#[tokio::test]
async fn a_confirmation_without_the_hubs_clock_in_the_hello_is_refused() {
    let rig = Rig::new().await;
    let id = rig.hub_cert(MEMBER);
    let mut hub = Hub::connect(rig.addr(), Some(&id), rig.expect())
        .await
        .unwrap();
    let mut hello = Hub::hello(INSTANCE, 1, MEMBER);
    hello.as_object_mut().unwrap().remove("hub_boot_ms");
    let r = hub.request(hello).await.unwrap();
    assert_eq!(r["type"], "report", "{r:?}");
    let r = hub
        .request(json!({"type": "confirm_run", "run_id": RUN, "epoch": 1, "grace_ms": 60_000, "hub_sent_ms": boot_ms()}))
        .await
        .unwrap();
    assert_eq!(r["code"], "agent.bad_message", "{r:?}");
}

/// [C36] With no launcher at the deadline, the stop waits for one: a
/// launcher that connects later is told to stop before anything else, and
/// the environment is refused from the deadline on, so nothing starts.
/// The launcher answers that there was nothing to signal; as the workload
/// never started, the mark stays, stopped: the end is the deadline's, and
/// the run is tried again.
#[tokio::test]
async fn with_no_launcher_at_the_deadline_the_stop_is_sent_when_one_connects() {
    let rig = Rig::with(|c| c.launcher_timeout = Duration::from_secs(8)).await;
    let (mut hub, _) = rig.hub(MEMBER, 1).await;
    let r = hub
        .request(json!({"type": "confirm_run", "run_id": RUN, "epoch": 1, "grace_ms": 300, "hub_sent_ms": boot_ms()}))
        .await
        .unwrap();
    assert_eq!(msg_type(&r), "ok", "{r:?}");
    assert!(
        wait_for_mark(&rig, |m| m.is_some_and(|m| !m.stopped)).await,
        "the mark is written at the deadline, stopping"
    );
    // The environment, sent after the deadline, is refused once a
    // launcher is there.
    let env_id = hub
        .send(json!({"type": "env", "entries": []}))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    let mut l = rig.launcher().await;
    assert_eq!(
        next_frame(&mut l, WAIT).await,
        Some(Frame::Stop { grace_ms: 5_000 }),
        "the stop is the first frame"
    );
    let r = hub
        .recv_where(WAIT, |m| {
            m.get("re").and_then(|v| v.as_u64()) == Some(env_id)
        })
        .await
        .unwrap();
    assert_eq!(r["code"], "agent.deadline_came", "{r:?}");
    write_frame(
        &mut l,
        &Frame::StopResult(StopResult {
            term_sent: false,
            kill_sent: false,
            ended: true,
            refused: vec![],
        }),
    )
    .await;
    // Never started: the deadline ended the run, and the mark says so.
    assert!(
        wait_for_mark(&rig, |m| m.is_some_and(|m| m.stopped)).await,
        "the mark stays, stopped"
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(mark_path(&rig).exists());
    assert_eq!(next_frame(&mut l, Duration::from_millis(500)).await, None);
}

/// [C36] A stop that signalled nothing to a workload still going (the
/// signal was refused) is sent again until one is sent.
#[tokio::test]
async fn a_stop_that_signalled_nothing_is_sent_again() {
    let rig = Rig::new().await;
    let (mut hub, _) = rig.hub(MEMBER, 1).await;
    let mut l = rig.launcher().await;
    write_frame(&mut l, &Frame::Started { pid: 42 }).await;
    let r = hub
        .request(json!({"type": "confirm_run", "run_id": RUN, "epoch": 1, "grace_ms": 200, "hub_sent_ms": boot_ms()}))
        .await
        .unwrap();
    assert_eq!(msg_type(&r), "ok", "{r:?}");
    for _ in 0..2 {
        assert_eq!(
            next_frame(&mut l, WAIT).await,
            Some(Frame::Stop { grace_ms: 5_000 })
        );
        write_frame(
            &mut l,
            &Frame::StopResult(StopResult {
                term_sent: false,
                kill_sent: false,
                ended: false,
                refused: vec![openseat_shim::wire::Refused {
                    signal: "TERM".into(),
                    errno: "EPERM".into(),
                }],
            }),
        )
        .await;
    }
    assert_eq!(
        next_frame(&mut l, WAIT).await,
        Some(Frame::Stop { grace_ms: 5_000 })
    );
    assert!(wait_for_mark(&rig, |m| m.is_some_and(|m| !m.stopped)).await);
}

/// [C36] A workload that ended just as its deadline came (the launcher
/// answers the stop with nothing signalled) has no mark: its end is its
/// own.
#[tokio::test]
async fn a_workload_that_ended_as_the_deadline_came_has_no_mark() {
    let rig = Rig::new().await;
    let (mut hub, _) = rig.hub(MEMBER, 1).await;
    let mut l = rig.launcher().await;
    let r = hub
        .request(json!({"type": "env", "entries": []}))
        .await
        .unwrap();
    assert_eq!(msg_type(&r), "ok", "{r:?}");
    assert_eq!(
        next_frame(&mut l, WAIT).await,
        Some(Frame::Env { entries: vec![] })
    );
    write_frame(&mut l, &Frame::Started { pid: 42 }).await;
    let r = hub
        .request(json!({"type": "confirm_run", "run_id": RUN, "epoch": 1, "grace_ms": 200, "hub_sent_ms": boot_ms()}))
        .await
        .unwrap();
    assert_eq!(msg_type(&r), "ok", "{r:?}");
    assert_eq!(
        next_frame(&mut l, WAIT).await,
        Some(Frame::Stop { grace_ms: 5_000 })
    );
    write_frame(
        &mut l,
        &Frame::StopResult(StopResult {
            term_sent: false,
            kill_sent: false,
            ended: true,
            refused: vec![],
        }),
    )
    .await;
    assert!(wait_for_mark(&rig, |m| m.is_none()).await);
}

/// [C32, C36] A confirmation of a lower epoch that races a higher
/// admission arms nothing unless it was answered: a connection that was
/// replaced moves no deadline.
#[tokio::test]
async fn a_lower_epoch_confirmation_racing_a_higher_admission_arms_nothing() {
    let rig = Rig::new().await;
    let (mut a, _) = rig.hub("member-a", 5).await;
    let mut l = rig.launcher().await;
    write_frame(&mut l, &Frame::Started { pid: 42 }).await;
    let id = a
        .send(json!({"type": "confirm_run", "run_id": RUN, "epoch": 5, "grace_ms": 300, "hub_sent_ms": boot_ms()}))
        .await
        .unwrap();
    let (_b, _) = rig.hub("member-b", 6).await;
    let answered = a
        .recv_where(Duration::from_secs(2), |m| {
            m.get("re").and_then(|v| v.as_u64()) == Some(id)
        })
        .await
        .is_ok_and(|r| msg_type(&r) == "ok");
    let stop = next_frame(&mut l, Duration::from_millis(1_500)).await;
    if answered {
        assert_eq!(stop, Some(Frame::Stop { grace_ms: 5_000 }));
    } else {
        assert_eq!(stop, None, "nothing was armed");
        assert!(!mark_path(&rig).exists());
    }
}

/// [C36] The stop is the agent's own: it is sent with no Hub connected,
/// and when a higher epoch was admitted since the confirmation.
#[tokio::test]
async fn the_stop_is_sent_whatever_connection_comes_or_goes() {
    let rig = Rig::new().await;
    let (mut a, _) = rig.hub("member-a", 5).await;
    let mut l = rig.launcher().await;
    write_frame(&mut l, &Frame::Started { pid: 42 }).await;
    let r = a
        .request(json!({"type": "confirm_run", "run_id": RUN, "epoch": 5, "grace_ms": 600, "hub_sent_ms": boot_ms()}))
        .await
        .unwrap();
    assert_eq!(msg_type(&r), "ok", "{r:?}");
    let (b, _) = rig.hub("member-b", 6).await;
    drop(b);
    drop(a);
    assert_eq!(
        next_frame(&mut l, WAIT).await,
        Some(Frame::Stop { grace_ms: 5_000 })
    );
}

/// Waits until the mark is as `ok` says.
async fn wait_for_mark(rig: &Rig, ok: impl Fn(Option<&Mark>) -> bool) -> bool {
    let until = Instant::now() + WAIT;
    while Instant::now() < until {
        let m = std::fs::read_to_string(mark_path(rig))
            .ok()
            .and_then(|t| read_mark(&t));
        if ok(m.as_ref()) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

async fn write_frame(l: &mut tokio::net::UnixStream, f: &Frame) {
    openseat_agent::launcher::write_frame(l, f).await.unwrap();
}
