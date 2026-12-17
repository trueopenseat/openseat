//! The hostile-peer suite (6.1-A1): what the agent sends to a peer it does
//! not accept. After a TLS 1.3 handshake that it refuses it sends an alert
//! or ends the stream, never a `report` (C52); and it answers no stream
//! before `hello`.

mod common;
use common::*;
use openseat_agent::testkit::{
    Eku, Expect, Hub, HubCertSpec, Refusal, TestAuthority, Versions, client_config, first_read,
    tls_connect,
};
use serde_json::json;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// A client that presents `cert` (or none) and reads: the agent refuses.
async fn refused(rig: &Rig, id: Option<&openseat_agent::testkit::HubIdentity>) -> Refusal {
    let (cfg, _) = client_config(id, rig.expect(), Versions::Tls13);
    let tls = tls_connect(rig.addr(), cfg)
        .await
        .expect("TLS 1.3 completes on the client's side first (C52)");
    first_read(tls, WAIT)
        .await
        .expect("an alert or an end of stream, no bytes")
}

async fn still_serves(rig: &Rig) {
    let (_hub, r) = rig.hub(MEMBER, 1).await;
    assert_eq!(r["instance"], INSTANCE);
}

#[tokio::test]
async fn no_certificate_gets_nothing() {
    let rig = Rig::new().await;
    let r = refused(&rig, None).await;
    println!("no certificate: {r:?}");
    assert_eq!(rig.agent.open_connections(), 0);
    still_serves(&rig).await;
}

#[tokio::test]
async fn another_authoritys_certificate_gets_nothing() {
    let rig = Rig::new().await;
    let other = TestAuthority::new("another authority");
    let id = other.issue(&HubCertSpec::new(MEMBER, INSTALLATION));
    let r = refused(&rig, Some(&id)).await;
    println!("another authority: {r:?}");
    assert_eq!(rig.agent.open_connections(), 0);
    still_serves(&rig).await;
}

#[tokio::test]
async fn a_certificate_that_breaks_a_rule_gets_nothing() {
    let rig = Rig::new().await;
    let base = HubCertSpec::new(MEMBER, INSTALLATION);
    let cases: Vec<(&str, HubCertSpec)> = vec![
        (
            "another installation",
            HubCertSpec::new(MEMBER, "install-2"),
        ),
        (
            "no clientAuth",
            HubCertSpec {
                eku: Eku::ServerAuthOnly,
                ..base.clone()
            },
        ),
        (
            "no key use extension",
            HubCertSpec {
                eku: Eku::Absent,
                ..base.clone()
            },
        ),
        (
            "expired",
            HubCertSpec {
                valid_from_secs: -7200,
                valid_until_secs: -3600,
                ..base.clone()
            },
        ),
        (
            "not yet valid",
            HubCertSpec {
                valid_from_secs: 3600,
                valid_until_secs: 7200,
                ..base.clone()
            },
        ),
        (
            "validity longer than 7 days",
            HubCertSpec {
                valid_from_secs: -3600,
                valid_until_secs: 8 * 24 * 3600,
                ..base.clone()
            },
        ),
        (
            "two members",
            HubCertSpec {
                extra_uris: vec!["openseat:member:other".into()],
                ..base.clone()
            },
        ),
        (
            "no member",
            HubCertSpec {
                member: String::new(),
                ..base.clone()
            },
        ),
    ];
    for (name, spec) in cases {
        let id = rig.auth.issue(&spec);
        let r = refused(&rig, Some(&id)).await;
        println!("{name}: {r:?}");
        assert_eq!(rig.agent.open_connections(), 0, "{name}");
    }
    still_serves(&rig).await;
}

#[tokio::test]
async fn a_wrong_one_time_value_or_instance_gets_nothing() {
    let rig = Rig::new().await;
    let id = rig.hub_cert(MEMBER);
    // The Hub, which chose the value, finds the agent's certificate carries
    // another: it abandons the handshake. The agent sees no connection.
    for expect in [
        Expect {
            nonce: Some("fedcba9876543210fedcba9876543210".into()),
            ..rig.expect()
        },
        Expect {
            instance: Some("another-instance".into()),
            ..rig.expect()
        },
        Expect {
            pin: Some("00".repeat(32)),
            ..rig.expect()
        },
    ] {
        let (cfg, _) = client_config(Some(&id), expect, Versions::Tls13);
        assert!(tls_connect(rig.addr(), cfg).await.is_err());
    }
    assert_eq!(rig.agent.open_connections(), 0);
    still_serves(&rig).await;
}

#[tokio::test]
async fn tls_before_1_3_and_plain_bytes_get_nothing() {
    let rig = Rig::new().await;
    let id = rig.hub_cert(MEMBER);
    let (cfg, _) = client_config(Some(&id), rig.expect(), Versions::Tls12);
    assert!(
        tls_connect(rig.addr(), cfg).await.is_err(),
        "TLS 1.2 is refused"
    );

    let mut tcp = tokio::net::TcpStream::connect(rig.addr()).await.unwrap();
    tcp.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n")
        .await
        .unwrap();
    let mut b = [0u8; 256];
    let n = tokio::time::timeout(WAIT, tcp.read(&mut b)).await.unwrap();
    // A TLS alert at most, never an HTTP answer or a message.
    if let Ok(n) = n {
        assert!(n == 0 || b[0] == 0x15, "{:?}", &b[..n]);
    }
    let mut tcp = tokio::net::TcpStream::connect(rig.addr()).await.unwrap();
    tcp.write_all(&[0x16, 0x03, 0x01, 0xff, 0xff, 1, 2, 3])
        .await
        .unwrap();
    let _ = tokio::time::timeout(WAIT, tcp.read(&mut b)).await.unwrap();
    still_serves(&rig).await;
}

#[tokio::test]
async fn the_agent_answers_no_stream_before_hello() {
    let rig = Rig::new().await;
    echo_app(rig.app_sock());
    let id = rig.hub_cert(MEMBER);
    let mut hub = Hub::connect(rig.addr(), Some(&id), rig.expect())
        .await
        .unwrap();
    // The control stream is open (the Hub has begun its first frame) and
    // the agent sends nothing.
    let hello = openseat_agent::testkit::frame(
        &json!({"type": "hello", "id": 1, "version": 1, "instance": INSTANCE, "epoch": 1, "member_id": MEMBER}),
    );
    hub.send_raw(&hello[..3]).await.unwrap();
    assert!(hub.recv(Duration::from_millis(700)).await.is_err());
    // A relay stream opened before the answer to `hello` gets none.
    let mut early = hub.open_relay().await.unwrap();
    early.write_all(b"early bytes").await.unwrap();
    let mut b = [0u8; 16];
    assert!(
        tokio::time::timeout(Duration::from_millis(700), early.read(&mut b))
            .await
            .is_err(),
        "answered before hello"
    );
    // Then `hello` is completed and answered with a report.
    hub.send_raw(&hello[3..]).await.unwrap();
    let r = hub
        .recv_where(WAIT, |m| {
            m.get("type").and_then(|t| t.as_str()) == Some("report")
        })
        .await
        .unwrap();
    assert_eq!(r["re"], 1);
    // The early stream was dropped, not served late.
    let n = tokio::time::timeout(Duration::from_secs(2), early.read(&mut b)).await;
    assert!(!matches!(n, Ok(Ok(k)) if k > 0), "early stream was served");
    // A stream after `hello` is relayed.
    let mut s = hub.open_relay().await.unwrap();
    s.write_all(b"ping").await.unwrap();
    let mut got = [0u8; 4];
    tokio::time::timeout(WAIT, s.read_exact(&mut got))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&got, b"ping");
}

#[tokio::test]
async fn a_bad_first_message_gets_an_error_and_no_report() {
    let rig = Rig::new().await;
    let id = rig.hub_cert(MEMBER);
    let cases: Vec<(&str, serde_json::Value, &str)> = vec![
        (
            "not hello",
            json!({"type": "env", "id": 1, "entries": []}),
            "agent.bad_message",
        ),
        (
            "version 2",
            json!({"type": "hello", "id": 1, "version": 2, "instance": INSTANCE, "epoch": 1, "member_id": MEMBER}),
            "agent.version",
        ),
        (
            "another instance",
            Hub::hello("inst-other", 1, MEMBER),
            "agent.wrong_instance",
        ),
        (
            "another member than the certificate's",
            Hub::hello(INSTANCE, 1, "member-b"),
            "agent.bad_message",
        ),
        (
            "no epoch",
            json!({"type": "hello", "id": 1, "version": 1, "instance": INSTANCE, "member_id": MEMBER}),
            "agent.bad_message",
        ),
        (
            "epoch as text",
            json!({"type": "hello", "id": 1, "version": 1, "instance": INSTANCE, "epoch": "1", "member_id": MEMBER}),
            "agent.bad_message",
        ),
        (
            "id as text",
            json!({"type": "hello", "id": "x", "version": 1, "instance": INSTANCE, "epoch": 1, "member_id": MEMBER}),
            "agent.bad_message",
        ),
    ];
    for (name, msg, code) in cases {
        let mut hub = Hub::connect(rig.addr(), Some(&id), rig.expect())
            .await
            .unwrap();
        hub.send(msg).await.unwrap();
        let m = hub
            .recv(WAIT)
            .await
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(msg_type(&m), "error", "{name}: {m:?}");
        assert_eq!(m["code"], code, "{name}");
        assert!(hub.ended(WAIT).await, "{name}: the connection is closed");
    }
    assert_eq!(rig.agent.open_connections(), 0);
}

#[tokio::test]
async fn hostile_frames_on_the_control_stream_end_the_connection() {
    let rig = Rig::new().await;
    let id = rig.hub_cert(MEMBER);
    let frames: Vec<(&str, Vec<u8>)> = vec![
        (
            "oversize length",
            (3u32 * 1024 * 1024).to_be_bytes().to_vec(),
        ),
        ("not JSON", [&5u32.to_be_bytes()[..], b"hello"].concat()),
        ("a JSON array", [&2u32.to_be_bytes()[..], b"[]"].concat()),
    ];
    for (name, raw) in frames {
        // Before `hello`, and after it.
        let mut hub = Hub::connect(rig.addr(), Some(&id), rig.expect())
            .await
            .unwrap();
        hub.send_raw(&raw).await.unwrap();
        assert!(hub.ended(WAIT).await, "{name} before hello");
        let (mut hub, _) = rig.hub(MEMBER, 1).await;
        hub.send_raw(&raw).await.unwrap();
        assert!(hub.ended(WAIT).await, "{name} after hello");
    }
    // A truncated frame ends it when the Hub stops sending.
    let mut hub = Hub::connect(rig.addr(), Some(&id), rig.expect())
        .await
        .unwrap();
    hub.send_raw(&[0, 0, 1, 0, b'{']).await.unwrap();
    let _ = hub.recv(Duration::from_millis(500)).await;
    assert_eq!(rig.agent.open_connections(), 0);
    still_serves(&rig).await;
}

#[tokio::test]
async fn a_connection_that_never_says_hello_is_closed() {
    let rig = Rig::with(|c| c.hello_timeout = Duration::from_millis(500)).await;
    let id = rig.hub_cert(MEMBER);
    let mut hub = Hub::connect(rig.addr(), Some(&id), rig.expect())
        .await
        .unwrap();
    assert!(hub.ended(WAIT).await);
}

#[tokio::test]
async fn a_lower_epoch_is_refused_for_good() {
    let rig = Rig::new().await;
    let (mut a, r) = rig.hub(MEMBER, 10).await;
    assert_eq!(r["highest_epoch"], 10);
    let id = rig.hub_cert(MEMBER);
    for _ in 0..2 {
        let mut hub = Hub::connect(rig.addr(), Some(&id), rig.expect())
            .await
            .unwrap();
        hub.send(Hub::hello(INSTANCE, 9, MEMBER)).await.unwrap();
        let m = hub.recv(WAIT).await.unwrap();
        assert_eq!(
            (msg_type(&m), m["code"].as_str()),
            ("error", Some("agent.epoch_lower")),
            "{m:?}"
        );
        // It is told the highest epoch seen (C32).
        assert_eq!(m["highest_epoch"], 10, "{m:?}");
        assert!(hub.ended(WAIT).await);
    }
    assert_eq!(rig.agent.highest_epoch(), 10);
    // The connection at 10 is untouched, and the same epoch is accepted.
    let ok = a
        .request(json!({"type": "trust_drop", "fingerprint": "00"}))
        .await
        .unwrap();
    assert_eq!(msg_type(&ok), "ok");
    let (_b, _) = rig.hub(MEMBER, 10).await;
    assert_eq!(rig.agent.open_connections(), 2);
}

#[tokio::test]
async fn a_higher_epoch_closes_every_lower_connection_and_cuts_a_relay() {
    let rig = Rig::new().await;
    silent_app(rig.app_sock());
    let (mut old, _) = rig.hub(MEMBER, 5).await;
    let (mut same, _) = rig.hub("member-a", 5).await;
    // A relay in flight on the old connection.
    let mut relay = old.open_relay().await.unwrap();
    relay.write_all(b"request").await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;

    let (mut newer, r) = rig.hub("member-b", 6).await;
    assert_eq!(r["highest_epoch"], 6);
    assert!(old.ended(WAIT).await, "the lower connection is closed");
    assert!(same.ended(WAIT).await, "every lower connection is closed");
    let mut b = [0u8; 8];
    let n = tokio::time::timeout(WAIT, relay.read(&mut b))
        .await
        .expect("the relay is cut, not left hanging");
    assert!(matches!(n, Ok(0) | Err(_)), "{n:?}");
    // A later exchange on a cut connection is refused.
    if let Ok(mut later) = old.open_relay().await {
        let _ = later.write_all(b"later").await;
        let n = tokio::time::timeout(WAIT, later.read(&mut b))
            .await
            .expect("refused, not left hanging");
        assert!(matches!(n, Ok(0) | Err(_)), "{n:?}");
    }
    assert_eq!(rig.agent.open_connections(), 1);
    // The newer one works.
    let ok = newer
        .request(json!({"type": "trust_drop", "fingerprint": "00"}))
        .await
        .unwrap();
    assert_eq!(msg_type(&ok), "ok");
}

#[tokio::test]
async fn the_epoch_can_not_go_back_by_reconnecting() {
    let rig = Rig::new().await;
    let (a, _) = rig.hub(MEMBER, 20).await;
    drop(a);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let id = rig.hub_cert(MEMBER);
    let mut hub = Hub::connect(rig.addr(), Some(&id), rig.expect())
        .await
        .unwrap();
    hub.send(Hub::hello(INSTANCE, 19, MEMBER)).await.unwrap();
    let m = hub.recv(WAIT).await.unwrap();
    assert_eq!(m["code"], "agent.epoch_lower");
}
