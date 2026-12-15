//! The agent's side of the launcher socket (C53, C49, C58), the output
//! (C30), the first-contact report (C28, C55) and the listener report
//! (C62).

mod common;
use base64::Engine;
use common::*;
use openseat_agent::launcher::write_frame;
use openseat_shim::wire::{Ended, EnvEntry, Frame, Refused, SignalRefused, StopResult, Stream};
use serde_json::json;
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::UnixStream;

fn b64(v: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(v)
}

#[tokio::test]
async fn the_socket_is_private_and_takes_one_launcher_before_the_environment() {
    let rig = Rig::new().await;
    let mode = std::fs::metadata(&rig.cfg.launcher_socket)
        .unwrap()
        .permissions()
        .mode()
        & 0o7777;
    assert_eq!(mode, 0o600);
    let (mut hub, r) = rig.hub(MEMBER, 1).await;
    assert_eq!(r["launcher"], false);

    let mut first = rig.launcher().await;
    // Every later connection is closed at once, a good `hello` or not.
    let mut second = UnixStream::connect(&rig.cfg.launcher_socket).await.unwrap();
    assert!(
        closed_by_agent(&mut second).await,
        "a second launcher connection is closed"
    );
    let mut third = UnixStream::connect(&rig.cfg.launcher_socket).await.unwrap();
    let _ = write_frame(&mut third, &Frame::Hello { version: 1, pid: 1 }).await;
    assert!(closed_by_agent(&mut third).await);

    // The first is the launcher: the environment reaches it.
    let r = hub.request(json!({"type": "env", "entries": [{"name": "A", "value": b64(b"one")}, {"name": "B", "value": b64(&[0xff, 0x01])}]})).await.unwrap();
    assert_eq!(msg_type(&r), "ok", "{r:?}");
    let f = read_launcher_frame(&mut first).await.unwrap();
    assert_eq!(
        f,
        Frame::Env {
            entries: vec![
                EnvEntry {
                    name: "A".into(),
                    value: b"one".to_vec()
                },
                EnvEntry {
                    name: "B".into(),
                    value: vec![0xff, 1]
                }
            ]
        }
    );

    // After the environment, a new connection is closed too, and a second
    // environment is refused.
    let mut late = UnixStream::connect(&rig.cfg.launcher_socket).await.unwrap();
    let _ = write_frame(&mut late, &Frame::Hello { version: 1, pid: 1 }).await;
    assert!(
        closed_by_agent(&mut late).await,
        "a connection after `env` is closed"
    );
    let r = hub
        .request(json!({"type": "env", "entries": []}))
        .await
        .unwrap();
    assert_eq!(r["code"], "agent.bad_message", "{r:?}");
    // A new report says so.
    let (_h2, r2) = rig.hub(MEMBER, 1).await;
    assert_eq!(
        (r2["launcher"].clone(), r2["env_handed"].clone()),
        (json!(true), json!(true))
    );
}

#[tokio::test]
async fn a_launcher_that_does_not_say_hello_does_not_count() {
    let rig = Rig::new().await;
    let (mut hub, _) = rig.hub(MEMBER, 1).await;
    // A first connection that sends garbage is consumed, and is closed.
    let mut bad = UnixStream::connect(&rig.cfg.launcher_socket).await.unwrap();
    bad.write_all(&[9, 0, 0, 0, 0, 1, 2, 3]).await.unwrap();
    assert!(closed_by_agent(&mut bad).await);
    // No launcher is there; none can come.
    let mut second = rig.launcher().await;
    assert!(closed_by_agent(&mut second).await);
    let r = hub
        .request(json!({"type": "env", "entries": []}))
        .await
        .unwrap();
    assert_eq!(r["code"], "agent.launcher_missing", "{r:?}");
}

#[tokio::test]
async fn no_launcher_in_time_is_launcher_missing() {
    let rig = Rig::with(|c| c.launcher_timeout = Duration::from_millis(500)).await;
    let (mut hub, _) = rig.hub(MEMBER, 1).await;
    let r = hub
        .request(json!({"type": "env", "entries": [{"name": "A", "value": b64(b"x")}]}))
        .await
        .unwrap();
    assert_eq!(r["code"], "agent.launcher_missing", "{r:?}");
    let r = hub
        .request(json!({"type": "stop", "grace_ms": 100}))
        .await
        .unwrap();
    assert_eq!(r["code"], "agent.launcher_missing", "{r:?}");
}

#[tokio::test]
async fn an_environment_that_waits_for_the_launcher_is_handed_over_when_it_comes() {
    let rig = Rig::with(|c| c.launcher_timeout = Duration::from_secs(5)).await;
    let (mut hub, _) = rig.hub(MEMBER, 1).await;
    let id = hub
        .send(json!({"type": "env", "entries": [{"name": "A", "value": b64(b"late")}]}))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(400)).await;
    let mut l = rig.launcher().await;
    let f = read_launcher_frame(&mut l).await.unwrap();
    assert!(matches!(f, Frame::Env { .. }));
    let r = hub
        .recv_where(WAIT, |m| m.get("re").and_then(|v| v.as_u64()) == Some(id))
        .await
        .unwrap();
    assert_eq!(msg_type(&r), "ok");
}

#[tokio::test]
async fn a_bad_environment_is_refused() {
    let rig = Rig::new().await;
    let (mut hub, _) = rig.hub(MEMBER, 1).await;
    for (name, entries) in [
        ("not base64", json!([{"name": "A", "value": "!!"}])),
        ("empty name", json!([{"name": "", "value": b64(b"x")}])),
        (
            "equals in name",
            json!([{"name": "A=B", "value": b64(b"x")}]),
        ),
        (
            "NUL in value",
            json!([{"name": "A", "value": b64(&[1, 0, 2])}]),
        ),
        ("not a list", json!({"name": "A"})),
        ("no value", json!([{"name": "A"}])),
    ] {
        let r = hub
            .request(json!({"type": "env", "entries": entries}))
            .await
            .unwrap();
        assert_eq!(r["code"], "agent.bad_message", "{name}: {r:?}");
    }
    // Raw values above the environment file's 1 MiB are refused, and the
    // refusal does not use up the hand-over.
    let _l = rig.launcher().await;
    let big = vec![b'x'; 1024 * 1024 + 1];
    let r = hub
        .request(json!({"type": "env", "entries": [{"name": "BIG", "value": b64(&big)}]}))
        .await
        .unwrap();
    assert_eq!(r["code"], "agent.bad_message", "{r:?}");
    let half = vec![b'y'; 600 * 1024];
    let r = hub
        .request(json!({"type": "env", "entries": [{"name": "A", "value": b64(&half)}, {"name": "B", "value": b64(&half)}]}))
        .await
        .unwrap();
    assert_eq!(r["code"], "agent.bad_message", "{r:?}");
    // The refusals did not use up the single hand-over.
    let r = hub
        .request(json!({"type": "env", "entries": [{"name": "A", "value": b64(b"x")}]}))
        .await
        .unwrap();
    assert_eq!(msg_type(&r), "ok", "{r:?}");
}

#[tokio::test]
async fn a_stop_reaches_the_launcher_and_its_answer_reaches_the_hub() {
    let rig = Rig::new().await;
    let (mut hub, _) = rig.hub(MEMBER, 1).await;
    let mut l = rig.launcher().await;
    let id = hub
        .send(json!({"type": "stop", "grace_ms": 1500}))
        .await
        .unwrap();
    let f = read_launcher_frame(&mut l).await.unwrap();
    assert_eq!(f, Frame::Stop { grace_ms: 1500 });
    let result = StopResult {
        term_sent: true,
        kill_sent: true,
        ended: true,
        refused: vec![Refused {
            signal: "TERM".into(),
            errno: "EPERM".into(),
        }],
    };
    write_frame(&mut l, &Frame::StopResult(result))
        .await
        .unwrap();
    let r = hub
        .recv_where(WAIT, |m| m.get("re").and_then(|v| v.as_u64()) == Some(id))
        .await
        .unwrap();
    assert_eq!(msg_type(&r), "stop_result");
    assert_eq!(
        (
            r["term_sent"].clone(),
            r["kill_sent"].clone(),
            r["ended"].clone()
        ),
        (json!(true), json!(true), json!(true))
    );
    assert_eq!(r["refused"], json!([{"signal": "TERM", "errno": "EPERM"}]));
}

#[tokio::test]
async fn what_the_launcher_reports_reaches_the_hub_and_the_log() {
    let rig = Rig::new().await;
    let (mut hub, _) = rig.hub(MEMBER, 1).await;
    let mut l = rig.launcher().await;
    write_frame(&mut l, &Frame::Started { pid: 42 })
        .await
        .unwrap();
    write_frame(
        &mut l,
        &Frame::Out {
            stream: Stream::Output,
            data: b"hello out\n".to_vec(),
        },
    )
    .await
    .unwrap();
    write_frame(
        &mut l,
        &Frame::Out {
            stream: Stream::Errors,
            data: b"hello err\n".to_vec(),
        },
    )
    .await
    .unwrap();
    write_frame(
        &mut l,
        &Frame::ExecFailed {
            errno: "ENOEXEC".into(),
            command: "/app/run".into(),
        },
    )
    .await
    .unwrap();
    write_frame(
        &mut l,
        &Frame::SignalRefused(SignalRefused {
            signal: "TERM".into(),
            target: "group".into(),
            errno: "EPERM".into(),
        }),
    )
    .await
    .unwrap();
    write_frame(
        &mut l,
        &Frame::Ended(Ended {
            code: Some(3),
            signal: None,
            deadline: false,
        }),
    )
    .await
    .unwrap();

    let m = hub
        .recv_where(WAIT, |m| msg_type(m) == "started")
        .await
        .unwrap();
    assert_eq!(m["pid"], 42);
    let m = hub
        .recv_where(WAIT, |m| msg_type(m) == "exec_failed")
        .await
        .unwrap();
    assert_eq!(
        (m["errno"].clone(), m["command"].clone()),
        (json!("ENOEXEC"), json!("/app/run"))
    );
    let m = hub
        .recv_where(WAIT, |m| msg_type(m) == "signal_refused")
        .await
        .unwrap();
    assert_eq!(
        (m["signal"].clone(), m["target"].clone(), m["errno"].clone()),
        (json!("TERM"), json!("group"), json!("EPERM"))
    );
    let m = hub
        .recv_where(WAIT, |m| msg_type(m) == "ended")
        .await
        .unwrap();
    assert_eq!(
        (m["code"].clone(), m["deadline"].clone()),
        (json!(3), json!(false))
    );
    // Every message has an id, rising.
    assert!(m["id"].as_u64().unwrap() > 1);

    // The output is in the log, written by the agent; synced in a second.
    tokio::time::sleep(Duration::from_millis(1300)).await;
    let log = std::fs::read(rig.log_path()).unwrap();
    assert_eq!(log, b"hello out\nhello err\n");

    // A Hub that connects later learns what it missed.
    let (mut late, _) = rig.hub(MEMBER, 2).await;
    let m = late
        .recv_where(WAIT, |m| msg_type(m) == "ended")
        .await
        .unwrap();
    assert_eq!(m["code"], 3);
    let m = late
        .recv_where(WAIT, |m| msg_type(m) == "exec_failed")
        .await
        .unwrap();
    assert_eq!(m["errno"], "ENOEXEC");
}

#[tokio::test]
async fn a_launcher_that_sends_what_only_the_agent_sends_is_dropped() {
    let rig = Rig::new().await;
    let (mut hub, _) = rig.hub(MEMBER, 1).await;
    let mut l = rig.launcher().await;
    write_frame(&mut l, &Frame::Env { entries: vec![] })
        .await
        .unwrap();
    assert!(closed_by_agent(&mut l).await);
    let r = hub
        .request(json!({"type": "stop", "grace_ms": 10}))
        .await
        .unwrap();
    assert_eq!(r["code"], "agent.launcher_missing", "{r:?}");
}

#[tokio::test]
async fn the_report_gives_every_field_and_each_mounts_owner_group_and_mode() {
    let rig = Rig::new().await;
    let (_hub, r) = rig.hub(MEMBER, 7).await;
    for k in [
        "type",
        "version",
        "agent_version",
        "instance",
        "highest_epoch",
        "architecture",
        "uid",
        "gid",
        "groups",
        "cap_eff",
        "no_new_privs",
        "seccomp",
        "apparmor",
        "apparmor_mode",
        "readonly_root",
        "mounts",
        "listeners",
        "launcher",
        "boot_time_ms",
        "authorities",
        "re",
        "id",
    ] {
        assert!(r.contains_key(k), "report lacks `{k}`");
    }
    assert_eq!(
        (
            r["version"].clone(),
            r["instance"].clone(),
            r["highest_epoch"].clone()
        ),
        (json!(1), json!(INSTANCE), json!(7))
    );
    assert_eq!(r["architecture"], std::env::consts::ARCH);
    assert_eq!(
        r["uid"].as_u64().unwrap() as u32,
        rustix::process::getuid().as_raw()
    );
    assert!(
        r["no_new_privs"].is_boolean()
            && r["readonly_root"].is_boolean()
            && r["launcher"].is_boolean()
    );
    let mounts = r["mounts"].as_array().unwrap();
    assert!(!mounts.is_empty());
    for m in mounts {
        for k in [
            "path",
            "fstype",
            "source",
            "options",
            "owner_uid",
            "owner_gid",
            "mode",
        ] {
            assert!(m.get(k).is_some(), "mount lacks `{k}`: {m}");
        }
    }
    // The owner, group and mode are the directory's own.
    use std::os::unix::fs::MetadataExt;
    let root = mounts.iter().find(|m| m["path"] == "/").unwrap();
    let md = std::fs::metadata("/").unwrap();
    assert_eq!(root["owner_uid"].as_u64().unwrap() as u32, md.uid());
    assert_eq!(root["owner_gid"].as_u64().unwrap() as u32, md.gid());
    assert_eq!(
        root["mode"].as_str().unwrap(),
        format!("{:04o}", md.mode() & 0o7777)
    );
    assert!(r["listeners"].as_array().is_some());
}

#[tokio::test]
async fn a_listener_beyond_loopback_is_reported_within_ten_seconds() {
    // The default poll: every 10 seconds.
    let rig = Rig::with(|c| {
        c.listener_poll = openseat_agent::AgentConfig::new("", "", "", vec![]).listener_poll
    })
    .await;
    assert_eq!(rig.cfg.listener_poll, Duration::from_secs(10));
    let (mut hub, _) = rig.hub(MEMBER, 1).await;
    let exposed = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
    let loopback = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let udp = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
    let (exp_port, loop_port, udp_port) = (
        exposed.local_addr().unwrap().port(),
        loopback.local_addr().unwrap().port(),
        udp.local_addr().unwrap().port(),
    );
    let start = std::time::Instant::now();
    let m = hub
        .recv_where(Duration::from_secs(12), |m| {
            msg_type(m) == "listener" && m["port"] == exp_port
        })
        .await
        .expect("the listener is reported");
    assert_eq!(
        (m["proto"].clone(), m["address"].clone()),
        (json!("tcp"), json!("0.0.0.0"))
    );
    // The design bound: one poll (10 s) plus the time one scan takes, which
    // is a few milliseconds; half a second of slack covers a loaded host.
    assert!(
        start.elapsed() <= Duration::from_secs(10) + Duration::from_millis(500),
        "within 10 s plus one scan ({:?})",
        start.elapsed()
    );
    let m = hub
        .recv_where(Duration::from_secs(12), |m| {
            msg_type(m) == "listener" && m["port"] == udp_port
        })
        .await
        .expect("the UDP socket is reported");
    assert_eq!(m["proto"], "udp");
    // A new connection's report lists it; loopback and the agent's own port never.
    let (_h2, r) = rig.hub(MEMBER, 1).await;
    let ports: Vec<u64> = r["listeners"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["port"].as_u64().unwrap())
        .collect();
    assert!(ports.contains(&(exp_port as u64)));
    assert!(
        !ports.contains(&(loop_port as u64)),
        "loopback is not reported"
    );
    assert!(
        !ports.contains(&(rig.addr().port() as u64)),
        "the agent's own port is not reported"
    );
    drop((exposed, loopback, udp));
}

#[tokio::test]
async fn an_environment_of_one_mebibyte_goes_through_end_to_end() {
    let rig = Rig::new().await;
    let (mut hub, _) = rig.hub(MEMBER, 1).await;
    let mut l = rig.launcher().await;
    let big = vec![b'z'; 1024 * 1024];
    // The frame is larger than the socket's buffer: read it as it is written.
    let id = hub
        .send(json!({"type": "env", "entries": [{"name": "BIG", "value": b64(&big)}]}))
        .await
        .unwrap();
    let Frame::Env { entries } = read_launcher_frame(&mut l).await.unwrap() else {
        panic!("not env")
    };
    assert_eq!(entries[0].value.len(), 1024 * 1024);
    let r = hub
        .recv_where(WAIT, |m| m.get("re").and_then(|v| v.as_u64()) == Some(id))
        .await
        .unwrap();
    assert_eq!(msg_type(&r), "ok", "{r:?}");
}

#[tokio::test]
async fn a_launcher_frame_that_claims_env_or_stop_is_refused_at_the_header() {
    for ty in [2u8, 6u8] {
        let rig = Rig::new().await;
        let mut l = rig.launcher().await;
        // The header of a frame of 1 MiB; the payload never comes.
        let len = (1024 * 1024u32).to_be_bytes();
        l.write_all(&[ty, len[0], len[1], len[2], len[3]])
            .await
            .unwrap();
        assert!(closed_by_agent(&mut l).await, "type {ty}");
    }
}

#[tokio::test]
async fn a_lagging_connection_is_sent_the_last_signal_refused_again() {
    let rig = Rig::with(|c| c.bus_capacity = 2).await;
    let (mut hub, _) = rig.hub(MEMBER, 1).await;
    let mut l = rig.launcher().await;
    let mut burst = Vec::new();
    for i in 0..300 {
        let f = Frame::SignalRefused(SignalRefused {
            signal: "TERM".into(),
            target: "group".into(),
            errno: format!("E{i}"),
        });
        burst.extend_from_slice(&f.encode().unwrap());
    }
    l.write_all(&burst).await.unwrap();
    // Whether or not the connection lagged, it ends up knowing the last.
    let m = hub
        .recv_where(WAIT, |m| {
            msg_type(m) == "signal_refused" && m["errno"] == "E299"
        })
        .await
        .expect("the last signal_refused arrives");
    assert_eq!(m["signal"], "TERM");
}
