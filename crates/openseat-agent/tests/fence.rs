//! What the epoch fence covers (C32), the small pool of unauthenticated
//! handshakes, the listener report's bounds and the agent's own socket.

mod common;
use base64::Engine;
use common::*;
use openseat_agent::testkit::Hub;
use openseat_shim::wire::Frame;
use serde_json::json;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::net::TcpSocket;

fn b64(v: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(v)
}

#[tokio::test]
async fn a_pending_environment_on_a_lower_epoch_is_never_delivered() {
    let rig = Rig::with(|c| c.launcher_timeout = Duration::from_secs(8)).await;
    let (mut a, _) = rig.hub("member-a", 5).await;
    let a_id = a
        .send(json!({"type": "env", "entries": [{"name": "WHO", "value": b64(b"A")}]}))
        .await
        .unwrap();
    // A waits for the launcher. B, a higher epoch, is admitted and A is cut.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (mut b, report) = rig.hub("member-b", 6).await;
    assert_eq!(
        report["env_handed"], false,
        "A's environment was not handed"
    );
    assert!(a.ended(WAIT).await, "A is cut");
    let b_id = b
        .send(json!({"type": "env", "entries": [{"name": "WHO", "value": b64(b"B")}]}))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut l = rig.launcher().await;
    let f = read_launcher_frame(&mut l).await.unwrap();
    assert_eq!(
        f,
        Frame::Env {
            entries: vec![openseat_shim::wire::EnvEntry {
                name: "WHO".into(),
                value: b"B".to_vec()
            }]
        }
    );
    let r = b
        .recv_where(WAIT, |m| m.get("re").and_then(|v| v.as_u64()) == Some(b_id))
        .await
        .unwrap();
    assert_eq!(msg_type(&r), "ok", "{r:?}");
    // Nothing else reaches the launcher, and A got no answer.
    let mut byte = [0u8; 1];
    assert!(
        tokio::time::timeout(Duration::from_millis(500), l.read(&mut byte))
            .await
            .is_err(),
        "no second frame"
    );
    let _ = a_id;
}

#[tokio::test]
async fn a_pending_stop_on_a_lower_epoch_is_never_delivered() {
    let rig = Rig::with(|c| c.launcher_timeout = Duration::from_secs(8)).await;
    let (mut a, _) = rig.hub("member-a", 5).await;
    let _ = a
        .send(json!({"type": "stop", "grace_ms": 100}))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (_b, _) = rig.hub("member-b", 6).await;
    assert!(a.ended(WAIT).await);
    let mut l = rig.launcher().await;
    let mut byte = [0u8; 1];
    assert!(
        tokio::time::timeout(Duration::from_millis(700), l.read(&mut byte))
            .await
            .is_err(),
        "no frame for a cut connection's stop"
    );
}

fn loopback_alias(ip: IpAddr) -> bool {
    TcpSocket::new_v4()
        .and_then(|s| s.bind(SocketAddr::new(ip, 0)))
        .is_ok()
}

async fn silent(addr: SocketAddr, from: IpAddr) -> tokio::net::TcpStream {
    let s = TcpSocket::new_v4().unwrap();
    s.bind(SocketAddr::new(from, 0)).unwrap();
    s.connect(addr).await.unwrap()
}

#[tokio::test]
async fn silent_connections_do_not_lock_the_hub_out() {
    let attacker: IpAddr = "127.0.0.2".parse().unwrap();
    if !loopback_alias(attacker) {
        println!("SKIP: no source address 127.0.0.2 on this host");
        return;
    }
    let rig = Rig::with(|c| {
        c.handshake_timeout = Duration::from_secs(1);
        c.max_preauth = 16;
        c.max_preauth_per_ip = 2;
    })
    .await;
    // One source address fills only its share, however many it opens.
    let mut held = Vec::new();
    for _ in 0..40 {
        held.push(silent(rig.addr(), attacker).await);
    }
    // The Hub (another address) is served at once.
    let (_hub, r) = rig.hub(MEMBER, 1).await;
    assert_eq!(r["instance"], INSTANCE);
    // The surplus was closed at once, the others at the timeout.
    let mut closed = 0;
    for s in held.iter_mut() {
        let mut b = [0u8; 1];
        if matches!(
            tokio::time::timeout(Duration::from_millis(200), s.read(&mut b)).await,
            Ok(Ok(0)) | Ok(Err(_))
        ) {
            closed += 1;
        }
    }
    assert!(closed >= 36, "the surplus is closed ({closed} of 40)");
    // After the timeout the pool is free again, with no help from the peers.
    tokio::time::sleep(Duration::from_millis(1300)).await;
    let id = rig.hub_cert(MEMBER);
    let mut h = Hub::connect_from(rig.addr(), attacker, Some(&id), rig.expect())
        .await
        .unwrap();
    let r = h.request(Hub::hello(INSTANCE, 1, MEMBER)).await.unwrap();
    assert_eq!(msg_type(&r), "report");
}

#[tokio::test]
async fn a_udp_socket_on_the_agents_own_port_is_reported() {
    let rig = Rig::with(|c| c.listen = "0.0.0.0:0".parse().unwrap()).await;
    let port = rig.addr().port();
    let udp = match std::net::UdpSocket::bind(("0.0.0.0", port)) {
        Ok(u) => u,
        Err(e) => {
            println!("SKIP: cannot bind UDP on port {port}: {e}");
            return;
        }
    };
    tokio::time::sleep(Duration::from_millis(900)).await;
    let (_h, r) = rig.hub(MEMBER, 1).await;
    let l = r["listeners"].as_array().unwrap();
    assert!(
        l.iter().any(|x| x["proto"] == "udp" && x["port"] == port),
        "UDP on the agent's port is reported: {l:?}"
    );
    assert!(
        !l.iter().any(|x| x["proto"] == "tcp" && x["port"] == port),
        "the agent's own TCP socket is not"
    );
    drop(udp);
}

#[tokio::test]
async fn the_report_lists_at_most_64_listeners_and_counts_the_rest() {
    let rig = Rig::new().await;
    let socks: Vec<_> = (0..100)
        .map(|_| std::net::UdpSocket::bind("0.0.0.0:0").unwrap())
        .collect();
    tokio::time::sleep(Duration::from_millis(900)).await;
    let (_h, r) = rig.hub(MEMBER, 1).await;
    let n = r["listeners"].as_array().unwrap().len();
    assert_eq!(n, 64);
    assert!(r["listeners_truncated"].as_u64().unwrap() >= 36);
    drop(socks);
}

#[tokio::test]
async fn silent_connections_from_many_addresses_do_not_lock_the_hub_out() {
    let addrs: Vec<IpAddr> = (2..=5)
        .map(|n| format!("127.0.0.{n}").parse().unwrap())
        .collect();
    if !addrs.iter().all(|a| loopback_alias(*a)) {
        println!("SKIP: no source addresses 127.0.0.2-5 on this host");
        return;
    }
    let rig = Rig::with(|c| {
        c.handshake_timeout = Duration::from_secs(30);
        c.max_preauth = 16;
        c.max_preauth_per_ip = 4;
    })
    .await;
    // Four addresses, four connections each: the pool is full.
    let mut held = Vec::new();
    for a in &addrs {
        for _ in 0..4 {
            held.push(silent(rig.addr(), *a).await);
        }
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    // The Hub still gets through: the oldest silent handshake gives way.
    let (_hub, r) = rig.hub(MEMBER, 1).await;
    assert_eq!(r["instance"], INSTANCE);
    // And again, with the attackers renewing their connections.
    for a in &addrs {
        held.push(silent(rig.addr(), *a).await);
    }
    let (_hub2, r) = rig.hub(MEMBER, 1).await;
    assert_eq!(r["instance"], INSTANCE);
}

#[tokio::test]
async fn busy_env_slots_are_answered_at_once_and_expiry_still_closes() {
    use openseat_agent::testkit::HubCertSpec;
    let rig = Rig::with(|c| c.launcher_timeout = Duration::from_secs(20)).await;
    let id = rig.auth.issue(&HubCertSpec {
        valid_until_secs: 3,
        ..HubCertSpec::new(MEMBER, INSTALLATION)
    });
    let mut hub = Hub::connect(rig.addr(), Some(&id), rig.expect())
        .await
        .unwrap();
    let r = hub.request(Hub::hello(INSTANCE, 1, MEMBER)).await.unwrap();
    assert_eq!(msg_type(&r), "report");
    let start = std::time::Instant::now();
    let mut ids = Vec::new();
    for _ in 0..5 {
        ids.push(
            hub.send(json!({"type": "env", "entries": [{"name": "A", "value": b64(b"x")}]}))
                .await
                .unwrap(),
        );
    }
    // The fifth is answered at once.
    let fifth = ids[4];
    let r = hub
        .recv_where(Duration::from_secs(2), |m| {
            m.get("re").and_then(|v| v.as_u64()) == Some(fifth)
        })
        .await
        .unwrap();
    assert_eq!(r["code"], "agent.not_ready", "{r:?}");
    // The certificate expires in 3 s; the connection is closed then, not
    // when the waiting requests end (20 s).
    assert!(hub.ended(Duration::from_secs(6)).await, "closed at expiry");
    assert!(start.elapsed() < Duration::from_secs(7));
}
