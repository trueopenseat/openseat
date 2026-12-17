//! The relay of a Hub outside the cluster (stage 6, §10.2, C87, piece
//! 6.4-E): who it accepts, where it connects, what it copies, and that the
//! Hub's TLS to the agent passes through it untouched.

mod common;
use common::*;
use openseat_agent::hub_relay::{
    Answer, Cidr, Ranges, RelayConfig, RunningRelay, ask_open, code, outer_client_config,
    parse_ranges,
};
use openseat_agent::mux;
use openseat_agent::proto;
use openseat_agent::testkit::{
    Eku, HubCertSpec, HubIdentity, TestAuthority, Versions, client_config,
};
use rustls::pki_types::ServerName;
use serde_json::json;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_util::sync::CancellationToken;
use yamux::Mode;

/// The pod the tests name: in the pod range, on the agent's port.
const POD: &str = "10.42.3.4:7443";

fn ranges() -> Ranges {
    Ranges {
        pods: parse_ranges("10.42.0.0/16\n").unwrap(),
        services: parse_ranges("10.43.0.0/16\n").unwrap(),
        nodes: parse_ranges("192.0.2.0/24\n").unwrap(),
    }
}

type Lines = Arc<Mutex<Vec<String>>>;

/// A relay for the rig's authority, whose connection to the pod named goes
/// to `to`; its log lines are kept.
async fn relay_to(
    auth: &TestAuthority,
    to: SocketAddr,
    f: impl FnOnce(&mut RelayConfig),
) -> (RunningRelay, Lines) {
    let lines: Lines = Arc::default();
    let mut cfg = RelayConfig::new(
        INSTALLATION,
        vec![auth.pem()],
        "127.0.0.1:0".parse().unwrap(),
        ranges(),
    );
    cfg.redirect = Some(Arc::new(move |_| to));
    let sink = lines.clone();
    cfg.log = Arc::new(move |l| sink.lock().unwrap().push(l));
    cfg.handshake_timeout = Duration::from_secs(1);
    f(&mut cfg);
    (openseat_agent::hub_relay::start(cfg).await.unwrap(), lines)
}

/// A stand-in for a pod that counts the connections made to it and echoes.
async fn counting_pod() -> (SocketAddr, Arc<AtomicUsize>) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let n = Arc::new(AtomicUsize::new(0));
    let count = n.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = l.accept().await else {
                return;
            };
            count.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut b = [0u8; 4096];
                while let Ok(n) = s.read(&mut b).await {
                    if n == 0 || s.write_all(&b[..n]).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    (addr, n)
}

async fn outer(relay: SocketAddr, id: &HubIdentity) -> std::io::Result<TlsStream<TcpStream>> {
    let cfg = outer_client_config(id.cert.clone(), id.private_key()).unwrap();
    let tcp = TcpStream::connect(relay).await?;
    let name = ServerName::try_from(openseat_agent::hub_relay::OUTER_NAME).unwrap();
    TlsConnector::from(cfg).connect(name, tcp).await
}

/// Whether a connection with `id` is turned away: the handshake completes
/// on the client's side before the relay has judged the certificate, so the
/// refusal shows when the `open` is asked.
async fn turned_away(relay: SocketAddr, id: &HubIdentity) -> bool {
    match outer(relay, id).await {
        Err(_) => true,
        Ok(mut s) => ask_open(&mut s, POD, "inst-7", Duration::from_secs(3))
            .await
            .is_err(),
    }
}

fn auth_id(auth: &TestAuthority, spec: HubCertSpec) -> HubIdentity {
    auth.issue(&spec)
}

/// [6.4-E] C87, C86: the Hub's TLS to the agent runs through the relay: it
/// is the agent that answers `hello`, with the certificate bound to the
/// one-time value, and the relay has copied bytes and no more.
#[tokio::test]
async fn the_hub_reaches_an_agent_through_the_relay_with_its_authentication_intact() {
    let rig = Rig::new().await;
    let (relay, lines) = relay_to(&rig.auth, rig.addr(), |_| {}).await;
    let id = rig.hub_cert(MEMBER);
    let mut o = outer(relay.local_addr(), &id).await.unwrap();
    let answer = ask_open(&mut o, POD, INSTANCE, WAIT).await.unwrap();
    assert_eq!(
        answer,
        Answer::Opened {
            authorities: vec![rig.auth.fingerprint()]
        }
    );
    // The inner handshake and `hello`, as the Hub's link makes them.
    let (cfg, seen) = client_config(Some(&id), rig.expect(), Versions::Tls13);
    let name = ServerName::try_from("openseat-agent.invalid").unwrap();
    let tls = TlsConnector::from(cfg).connect(name, o).await.unwrap();
    let token = CancellationToken::new();
    let m = mux::spawn(tls, Mode::Client, token.clone());
    let mut ctl = m.control.open_stream().await.unwrap();
    proto::write_msg(
        &mut ctl,
        &json!({"type": "hello", "id": 1, "version": proto::VERSION, "instance": INSTANCE,
                "epoch": 1, "member_id": MEMBER, "hub_time_ms": 0, "hub_boot_ms": 0}),
    )
    .await
    .unwrap();
    let report = tokio::time::timeout(WAIT, proto::read_msg(&mut ctl))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(report["type"], "report");
    assert_eq!(report["instance"], INSTANCE);
    // The certificate seen is the agent's own, not the relay's.
    assert_eq!(seen.fingerprint().as_deref(), Some(rig.agent.fingerprint()));
    assert_eq!(rig.agent.open_connections(), 1);
    token.cancel();
    drop(ctl);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let log = lines.lock().unwrap().join("\n");
    assert!(
        log.contains("instance=inst-7") && log.contains("to=10.42.3.4:7443"),
        "{log}"
    );
    assert!(log.contains("opened=1"), "{log}");
    assert!(
        !log.contains(&rig.auth.pem()),
        "no content in the log: {log}"
    );
    assert_eq!(relay.counts().0, 1);
    relay.stop().await;
}

/// [6.4-E] C87: the relay refuses every address it must never open, and
/// makes no connection for any of them.
#[tokio::test]
async fn the_relay_refuses_every_address_it_must_not_open_and_connects_to_none() {
    let rig = Rig::new().await;
    let (pod, hits) = counting_pod().await;
    let (relay, lines) = relay_to(&rig.auth, pod, |_| {}).await;
    let id = rig.hub_cert(MEMBER);
    let cases: &[(&str, &str)] = &[
        ("pod.example.com:7443", code::BAD_TARGET),
        ("localhost:7443", code::BAD_TARGET),
        ("10.42.3.4", code::BAD_TARGET),
        ("10.42.3.4:22", code::PORT),
        ("10.42.3.4:7444", code::PORT),
        ("127.0.0.1:7443", code::ADDRESS_CLASS),
        ("[::1]:7443", code::ADDRESS_CLASS),
        ("169.254.169.254:7443", code::ADDRESS_CLASS),
        ("[fe80::1]:7443", code::ADDRESS_CLASS),
        ("0.0.0.0:7443", code::ADDRESS_CLASS),
        ("224.0.0.1:7443", code::ADDRESS_CLASS),
        ("[::ffff:127.0.0.1]:7443", code::ADDRESS_CLASS),
        ("10.43.0.1:7443", code::SERVICE_OR_NODE),
        ("192.0.2.10:7443", code::SERVICE_OR_NODE),
        ("198.51.100.1:7443", code::OUTSIDE_PODS),
    ];
    for (to, want) in cases {
        let mut o = outer(relay.local_addr(), &id).await.unwrap();
        let answer = ask_open(&mut o, to, "inst-7", WAIT).await.unwrap();
        match answer {
            Answer::Refused { code, .. } => assert_eq!(code, *want, "{to}"),
            other => panic!("{to} was not refused: {other:?}"),
        }
    }
    assert_eq!(hits.load(Ordering::SeqCst), 0, "no connection was made");
    assert_eq!(relay.counts(), (0, cases.len() as u64));
    let log = lines.lock().unwrap().join("\n");
    assert_eq!(
        lines.lock().unwrap().len(),
        cases.len(),
        "one line each: {log}"
    );
    relay.stop().await;
}

/// [6.4-E] C87: an address that is a pod's and also a node's or a
/// service's is refused with the service-or-node code.
#[tokio::test]
async fn the_relay_refuses_a_node_and_a_service_address_inside_a_pod_range() {
    let rig = Rig::new().await;
    let (pod, hits) = counting_pod().await;
    let (relay, _lines) = relay_to(&rig.auth, pod, |c| {
        c.ranges = Ranges {
            pods: parse_ranges("10.42.0.0/16\n").unwrap(),
            services: parse_ranges("10.42.200.0/24\n").unwrap(),
            nodes: parse_ranges("10.42.1.0/24\n").unwrap(),
        };
    })
    .await;
    let id = rig.hub_cert(MEMBER);
    for to in ["10.42.200.9:7443", "10.42.1.9:7443"] {
        let mut o = outer(relay.local_addr(), &id).await.unwrap();
        let answer = ask_open(&mut o, to, "inst-7", WAIT).await.unwrap();
        assert!(
            matches!(&answer, Answer::Refused { code: c, .. } if c == code::SERVICE_OR_NODE),
            "{to}: {answer:?}"
        );
    }
    let mut o = outer(relay.local_addr(), &id).await.unwrap();
    assert!(matches!(
        ask_open(&mut o, "10.42.2.9:7443", "inst-7", WAIT)
            .await
            .unwrap(),
        Answer::Opened { .. }
    ));
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    relay.stop().await;
}

/// [6.4-E] C87: only the Hub's member certificate of §4 gets a byte:
/// another authority's, another installation's, an expired or not yet
/// valid one, one without `clientAuth` (or with another use), one that
/// lives longer than 7 days, and none at all are turned away, and no
/// connection is made to a pod for any of them.
#[tokio::test]
async fn the_relay_accepts_only_the_hubs_member_certificate() {
    let rig = Rig::new().await;
    let (pod, hits) = counting_pod().await;
    let (relay, _lines) = relay_to(&rig.auth, pod, |_| {}).await;
    let other = TestAuthority::new("another authority");
    let bad: Vec<(&str, HubIdentity)> = vec![
        (
            "another authority",
            auth_id(&other, HubCertSpec::new(MEMBER, INSTALLATION)),
        ),
        (
            "another installation",
            auth_id(&rig.auth, HubCertSpec::new(MEMBER, "install-2")),
        ),
        (
            "expired",
            auth_id(
                &rig.auth,
                HubCertSpec {
                    valid_from_secs: -7200,
                    valid_until_secs: -3600,
                    ..HubCertSpec::new(MEMBER, INSTALLATION)
                },
            ),
        ),
        (
            "not yet valid",
            auth_id(
                &rig.auth,
                HubCertSpec {
                    valid_from_secs: 3600,
                    valid_until_secs: 7200,
                    ..HubCertSpec::new(MEMBER, INSTALLATION)
                },
            ),
        ),
        (
            "server auth only",
            auth_id(
                &rig.auth,
                HubCertSpec {
                    eku: Eku::ServerAuthOnly,
                    ..HubCertSpec::new(MEMBER, INSTALLATION)
                },
            ),
        ),
        (
            "no key use",
            auth_id(
                &rig.auth,
                HubCertSpec {
                    eku: Eku::Absent,
                    ..HubCertSpec::new(MEMBER, INSTALLATION)
                },
            ),
        ),
        (
            "longer than 7 days",
            auth_id(
                &rig.auth,
                HubCertSpec {
                    valid_until_secs: 8 * 24 * 3600,
                    ..HubCertSpec::new(MEMBER, INSTALLATION)
                },
            ),
        ),
        (
            "an agent's own certificate",
            // What an agent shows: an instance name and no member name.
            {
                let mut spec = HubCertSpec::new("", INSTALLATION);
                spec.member = String::new();
                auth_id(&rig.auth, spec)
            },
        ),
    ];
    for (why, id) in &bad {
        assert!(
            turned_away(relay.local_addr(), id).await,
            "{why} is turned away"
        );
    }
    // No certificate at all.
    {
        use tokio::io::AsyncReadExt as _;
        let cfg = {
            let (cfg, _) = client_config(None, Default::default(), Versions::Tls13);
            cfg
        };
        let tcp = TcpStream::connect(relay.local_addr()).await.unwrap();
        let name = ServerName::try_from("openseat-relay.invalid").unwrap();
        let outcome = TlsConnector::from(cfg).connect(name, tcp).await;
        match outcome {
            Err(_) => {}
            Ok(mut s) => {
                let mut b = [0u8; 8];
                assert!(
                    !matches!(tokio::time::timeout(WAIT, s.read(&mut b)).await, Ok(Ok(n)) if n > 0),
                    "the relay said nothing"
                );
            }
        }
    }
    // TLS 1.2 is not spoken.
    {
        let id = rig.hub_cert(MEMBER);
        let (cfg, _) = client_config(Some(&id), Default::default(), Versions::Tls12);
        let tcp = TcpStream::connect(relay.local_addr()).await.unwrap();
        let name = ServerName::try_from("openseat-relay.invalid").unwrap();
        assert!(TlsConnector::from(cfg).connect(name, tcp).await.is_err());
    }
    assert_eq!(hits.load(Ordering::SeqCst), 0, "no pod was connected to");
    assert_eq!(relay.counts(), (0, 0));
    // The control: the right certificate is let through.
    let mut o = outer(relay.local_addr(), &rig.hub_cert(MEMBER))
        .await
        .unwrap();
    assert!(matches!(
        ask_open(&mut o, POD, "inst-7", WAIT).await.unwrap(),
        Answer::Opened { .. }
    ));
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    relay.stop().await;
}

/// [6.4-E] C87: what the first frame must be: one `open` naming `to`,
/// small, in time. Anything else ends the connection and connects to
/// nothing.
#[tokio::test]
async fn the_first_frame_must_be_one_open_and_nothing_else_is_taken() {
    let rig = Rig::new().await;
    let (pod, hits) = counting_pod().await;
    let (relay, _lines) =
        relay_to(&rig.auth, pod, |c| c.open_timeout = Duration::from_secs(1)).await;
    let id = rig.hub_cert(MEMBER);
    let frames: Vec<Vec<u8>> = vec![
        openseat_agent::testkit::frame(&json!({"type": "hello", "id": 1})),
        openseat_agent::testkit::frame(&json!({"type": "open"})),
        openseat_agent::testkit::frame(&json!({"type": "open", "to": 7443})),
        openseat_agent::testkit::frame(&json!({"type": "open", "to": "x".repeat(100)})),
        // Not an object.
        {
            let body = b"[1,2]";
            let mut v = (body.len() as u32).to_be_bytes().to_vec();
            v.extend_from_slice(body);
            v
        },
        // A frame above the limit: the length alone is judged.
        (1_000_000u32).to_be_bytes().to_vec(),
        // Not JSON.
        {
            let body = b"hello";
            let mut v = (body.len() as u32).to_be_bytes().to_vec();
            v.extend_from_slice(body);
            v
        },
    ];
    for frame in frames {
        let mut o = outer(relay.local_addr(), &id).await.unwrap();
        o.write_all(&frame).await.unwrap();
        o.flush().await.unwrap();
        let mut got = Vec::new();
        let outcome = tokio::time::timeout(WAIT, o.read_to_end(&mut got)).await;
        assert!(outcome.is_ok(), "the relay closed the connection");
        let text = String::from_utf8_lossy(&got);
        assert!(!text.contains("opened"), "nothing was opened: {text}");
    }
    // Silence is closed at the time-out.
    let mut o = outer(relay.local_addr(), &id).await.unwrap();
    let mut b = [0u8; 8];
    let r = tokio::time::timeout(Duration::from_secs(5), o.read(&mut b)).await;
    assert!(matches!(r, Ok(Ok(0)) | Ok(Err(_))), "{r:?}");
    assert_eq!(hits.load(Ordering::SeqCst), 0);
    relay.stop().await;
}

/// [6.4-E] C87: the relay's connection to the pod that does not answer is
/// refused, `relay.unreachable`, not left hanging.
#[tokio::test]
async fn a_pod_that_does_not_answer_is_refused_as_unreachable() {
    let rig = Rig::new().await;
    // A port that nothing listens on.
    let dead = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap()
    };
    let (relay, lines) = relay_to(&rig.auth, dead, |_| {}).await;
    let mut o = outer(relay.local_addr(), &rig.hub_cert(MEMBER))
        .await
        .unwrap();
    let answer = ask_open(&mut o, POD, "inst-7", WAIT).await.unwrap();
    assert!(
        matches!(&answer, Answer::Refused { code: c, .. } if c == code::UNREACHABLE),
        "{answer:?}"
    );
    assert!(lines.lock().unwrap()[0].contains("refused=relay.unreachable"));
    relay.stop().await;
}

/// [6.4-E] C87: one connection, one `open`, then bytes both ways; the end
/// of either side ends the other, and the log counts the bytes of each
/// way and none of their content.
#[tokio::test]
async fn bytes_are_copied_both_ways_and_the_end_of_either_side_ends_the_other() {
    let rig = Rig::new().await;
    // A pod stand-in that says what it gets and ends on a word.
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let pod = l.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = l.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut b = [0u8; 4096];
                loop {
                    let n = s.read(&mut b).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    if &b[..n] == b"end" {
                        let _ = s.write_all(b"bye").await;
                        return;
                    }
                    let _ = s.write_all(&b[..n]).await;
                }
            });
        }
    });
    let (relay, lines) = relay_to(&rig.auth, pod, |_| {}).await;
    let id = rig.hub_cert(MEMBER);
    // A large body, both ways, intact.
    let mut o = outer(relay.local_addr(), &id).await.unwrap();
    assert!(matches!(
        ask_open(&mut o, POD, "inst-9", WAIT).await.unwrap(),
        Answer::Opened { .. }
    ));
    let body: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    let (mut rd, mut wr) = tokio::io::split(o);
    let send = body.clone();
    let writer = tokio::spawn(async move {
        wr.write_all(&send).await.unwrap();
        wr.flush().await.unwrap();
        wr
    });
    let mut back = vec![0u8; body.len()];
    tokio::time::timeout(WAIT, rd.read_exact(&mut back))
        .await
        .unwrap()
        .unwrap();
    assert!(back == body, "the bytes came back whole");
    let wr = writer.await.unwrap();
    // The pod ends: the Hub's side ends after what the pod sent.
    let mut o = rd.unsplit(wr);
    o.write_all(b"end").await.unwrap();
    let mut tail = Vec::new();
    tokio::time::timeout(WAIT, o.read_to_end(&mut tail))
        .await
        .unwrap()
        .ok();
    assert_eq!(tail, b"bye", "what the pod sent before it ended arrives");
    tokio::time::sleep(Duration::from_millis(300)).await;
    // The Hub ends: the pod's side ends too.
    let mut o = outer(relay.local_addr(), &id).await.unwrap();
    assert!(matches!(
        ask_open(&mut o, POD, "inst-10", WAIT).await.unwrap(),
        Answer::Opened { .. }
    ));
    o.write_all(b"ping").await.unwrap();
    let mut b = [0u8; 4];
    o.read_exact(&mut b).await.unwrap();
    drop(o);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let log = lines.lock().unwrap().clone();
    assert_eq!(log.len(), 2, "{log:?}");
    assert!(
        log[0].contains("instance=inst-9")
            && log[0].contains("in=300003")
            && log[0].contains("out=300003"),
        "{}",
        log[0]
    );
    assert!(log[0].contains("the pod ended it"), "{}", log[0]);
    assert!(
        log[1].contains("instance=inst-10") && log[1].contains("in=4 out=4"),
        "{}",
        log[1]
    );
    assert!(log[1].contains("the Hub ended it"), "{}", log[1]);
    relay.stop().await;
}

/// [6.4-E] C87: the agent's limits before the handshake. With the pool
/// full, the seventeenth silent connection takes the oldest one's slot,
/// which is closed, and the Hub still gets through.
#[tokio::test]
async fn the_seventeenth_pending_handshake_closes_the_oldest() {
    let addrs: Vec<IpAddr> = (2..=6)
        .map(|n| format!("127.0.0.{n}").parse().unwrap())
        .collect();
    let alias = |ip: IpAddr| {
        TcpSocket::new_v4()
            .and_then(|s| s.bind(SocketAddr::new(ip, 0)))
            .is_ok()
    };
    if !addrs.iter().all(|a| alias(*a)) {
        println!("SKIP: no source addresses 127.0.0.2-6 on this host");
        return;
    }
    let rig = Rig::new().await;
    let (relay, _lines) = relay_to(&rig.auth, rig.addr(), |c| {
        c.handshake_timeout = Duration::from_secs(30);
        // The agent's own limits, set for the case.
        c.max_preauth = 16;
        c.max_preauth_per_ip = 4;
    })
    .await;
    let at = relay.local_addr();
    let silent = |from: IpAddr| async move {
        let s = TcpSocket::new_v4().unwrap();
        s.bind(SocketAddr::new(from, 0)).unwrap();
        s.connect(at).await.unwrap()
    };
    // 16 silent connections, four from each of four addresses.
    let mut held = Vec::new();
    for a in &addrs[..4] {
        for _ in 0..4 {
            held.push(silent(*a).await);
        }
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    // The seventeenth, from a fifth address.
    let seventeenth = silent(addrs[4]).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut b = [0u8; 1];
    let first = tokio::time::timeout(Duration::from_secs(2), held[0].read(&mut b)).await;
    assert!(
        matches!(first, Ok(Ok(0)) | Ok(Err(_))),
        "the oldest was closed: {first:?}"
    );
    let second = tokio::time::timeout(Duration::from_millis(300), held[1].read(&mut b)).await;
    assert!(second.is_err(), "the second is still held: {second:?}");
    // A source address that fills only its share (4) cannot take more.
    let mut one_source = Vec::new();
    for _ in 0..12 {
        one_source.push(silent(addrs[4]).await);
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut closed = 0;
    for s in one_source
        .iter_mut()
        .chain(std::iter::once(&mut { seventeenth }))
    {
        if matches!(
            tokio::time::timeout(Duration::from_millis(100), s.read(&mut b)).await,
            Ok(Ok(0)) | Ok(Err(_))
        ) {
            closed += 1;
        }
    }
    assert!(
        closed >= 9,
        "one source fills its share only ({closed} closed)"
    );
    // The Hub still gets through.
    let mut o = outer(relay.local_addr(), &rig.hub_cert(MEMBER))
        .await
        .unwrap();
    assert!(matches!(
        ask_open(&mut o, POD, "inst-7", WAIT).await.unwrap(),
        Answer::Opened { .. }
    ));
    relay.stop().await;
}

/// [6.4-E] C87: a relay that dies ends the links it carried and nothing
/// else: the agent keeps running, and the Hub connects again through a
/// second relay at the same epoch, with nothing adopted or stopped.
#[tokio::test]
async fn a_killed_relay_ends_its_links_only_and_a_second_relay_carries_the_next() {
    let rig = Rig::new().await;
    let (first, _l1) = relay_to(&rig.auth, rig.addr(), |_| {}).await;
    let (second, _l2) = relay_to(&rig.auth, rig.addr(), |_| {}).await;
    let id = rig.hub_cert(MEMBER);

    async fn link(
        relay: SocketAddr,
        rig: &Rig,
        id: &HubIdentity,
    ) -> (
        tokio::io::WriteHalf<openseat_agent::mux::MuxStream>,
        tokio::io::ReadHalf<openseat_agent::mux::MuxStream>,
        openseat_agent::mux::Mux,
        CancellationToken,
    ) {
        let mut o = outer(relay, id).await.unwrap();
        assert!(matches!(
            ask_open(&mut o, POD, INSTANCE, WAIT).await.unwrap(),
            Answer::Opened { .. }
        ));
        let (cfg, _) = client_config(Some(id), rig.expect(), Versions::Tls13);
        let name = ServerName::try_from("openseat-agent.invalid").unwrap();
        let tls = TlsConnector::from(cfg).connect(name, o).await.unwrap();
        let token = CancellationToken::new();
        let m = mux::spawn(tls, Mode::Client, token.clone());
        let ctl = m.control.open_stream().await.unwrap();
        let (mut rd, mut wr) = tokio::io::split(ctl);
        proto::write_msg(
            &mut wr,
            &json!({"type": "hello", "id": 1, "version": proto::VERSION, "instance": INSTANCE,
                    "epoch": 1, "member_id": MEMBER, "hub_time_ms": 0, "hub_boot_ms": 0}),
        )
        .await
        .unwrap();
        let r = tokio::time::timeout(WAIT, proto::read_msg(&mut rd))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(r["type"], "report");
        (wr, rd, m, token)
    }

    let (_wr, mut rd, m, token) = link(first.local_addr(), &rig, &id).await;
    first.stop().await;
    // The link ends: the control stream is read to its end.
    let ended = tokio::time::timeout(WAIT, async {
        loop {
            match proto::read_msg(&mut rd).await {
                Ok(_) => continue,
                Err(_) => return,
            }
        }
    })
    .await;
    assert!(ended.is_ok(), "the link ended with the relay");
    token.cancel();
    drop(m);
    // The agent is where it was, with its epoch.
    assert_eq!(rig.agent.highest_epoch(), 1);
    // The Hub connects again, through the second relay, at the same epoch.
    let (_wr2, _rd2, _m2, token2) = link(second.local_addr(), &rig, &id).await;
    assert_eq!(rig.agent.highest_epoch(), 1, "the epoch did not change");
    token2.cancel();
    second.stop().await;
}

/// [6.4-E] C87: the configuration the chart's ConfigMap mounts: all five
/// files are required and none of the ranges may be empty, so that a
/// relay without the ranges it must never open does not start.
#[test]
fn the_relay_reads_its_configuration_from_the_mounted_files_and_refuses_gaps() {
    let auth = TestAuthority::new("a");
    let dir = tempfile::tempdir().unwrap();
    let put = |name: &str, text: &str| std::fs::write(dir.path().join(name), text).unwrap();
    let listen: SocketAddr = "0.0.0.0:7444".parse().unwrap();
    assert!(
        RelayConfig::from_dir(dir.path(), listen, 7443)
            .unwrap_err()
            .contains("installation")
    );
    put("installation", "install-1\n");
    put("authorities.pem", &auth.pem());
    put("pod-ranges", "10.42.0.0/16\n");
    put("service-ranges", "10.43.0.0/16\n");
    assert!(
        RelayConfig::from_dir(dir.path(), listen, 7443)
            .unwrap_err()
            .contains("node-ranges")
    );
    put("node-ranges", "# none\n");
    assert!(
        RelayConfig::from_dir(dir.path(), listen, 7443)
            .unwrap_err()
            .contains("names no range")
    );
    put("node-ranges", "192.0.2.0/24\n");
    let cfg = RelayConfig::from_dir(dir.path(), listen, 7443).unwrap();
    assert_eq!(cfg.installation, "install-1");
    assert_eq!(cfg.authorities.len(), 1);
    assert_eq!(cfg.ranges.nodes, vec![Cidr::parse("192.0.2.0/24").unwrap()]);
    put("pod-ranges", "10.42.0.1/16\n");
    assert!(
        RelayConfig::from_dir(dir.path(), listen, 7443)
            .unwrap_err()
            .contains("host bits")
    );
    put("pod-ranges", "10.42.0.0/16\n");
    put("authorities.pem", "not a certificate");
    assert!(
        RelayConfig::from_dir(dir.path(), listen, 7443)
            .unwrap_err()
            .contains("authorities.pem")
    );
}

/// [6.4-E] C87: a relay with no authority, or with a range of the three
/// missing, does not start.
#[tokio::test]
async fn a_relay_without_its_authorities_or_ranges_does_not_start() {
    let auth = TestAuthority::new("a");
    let new = || {
        RelayConfig::new(
            INSTALLATION,
            vec![auth.pem()],
            "127.0.0.1:0".parse().unwrap(),
            ranges(),
        )
    };
    let mut c = new();
    c.authorities.clear();
    assert!(openseat_agent::hub_relay::start(c).await.is_err());
    for which in 0..3 {
        let mut c = new();
        match which {
            0 => c.ranges.pods.clear(),
            1 => c.ranges.services.clear(),
            _ => c.ranges.nodes.clear(),
        }
        assert!(
            openseat_agent::hub_relay::start(c).await.is_err(),
            "{which}"
        );
    }
    let mut c = new();
    c.authorities = vec!["junk".into()];
    assert!(openseat_agent::hub_relay::start(c).await.is_err());
    assert!(openseat_agent::hub_relay::start(new()).await.is_ok());
}

/// [6.4-E] C87: every link of the Hub comes from the Hub's one address, so
/// 32 links made at once through one relay all open, not the few that a
/// per-source cap of 4 would leave.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn thirty_two_links_made_at_once_from_one_address_all_open() {
    let rig = Rig::new().await;
    let (relay, _lines) = relay_to(&rig.auth, rig.addr(), |_| {}).await;
    let id = rig.hub_cert(MEMBER);
    let at = relay.local_addr();
    let mut tasks = Vec::new();
    for _ in 0..32 {
        let id = id.clone();
        tasks.push(tokio::spawn(async move {
            let mut o = outer(at, &id).await.ok()?;
            let a = ask_open(&mut o, POD, INSTANCE, WAIT).await.ok()?;
            Some((matches!(a, Answer::Opened { .. }), o))
        }));
    }
    let mut opened = 0;
    let mut held = Vec::new();
    for t in tasks {
        if let Some((true, o)) = t.await.unwrap() {
            opened += 1;
            held.push(o);
        }
    }
    assert_eq!(opened, 32);
    drop(held);
    relay.stop().await;
}

/// [6.4-E] C87: a relay at its limit of connections says `relay.busy`
/// before it closes, so that the Hub can tell it from a refused certificate.
#[tokio::test]
async fn a_relay_at_its_limit_of_connections_says_busy() {
    let rig = Rig::new().await;
    let (relay, lines) = relay_to(&rig.auth, rig.addr(), |c| c.max_connections = 1).await;
    let id = rig.hub_cert(MEMBER);
    let mut first = outer(relay.local_addr(), &id).await.unwrap();
    let a = ask_open(&mut first, POD, INSTANCE, WAIT).await.unwrap();
    assert!(matches!(a, Answer::Opened { .. }));
    let mut second = outer(relay.local_addr(), &id).await.unwrap();
    match ask_open(&mut second, POD, INSTANCE, WAIT).await.unwrap() {
        Answer::Refused { code: c, .. } => assert_eq!(c, code::BUSY),
        other => panic!("{other:?}"),
    }
    assert!(
        lines
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.contains("refused=relay.busy")),
        "{:?}",
        lines.lock().unwrap()
    );
    drop(first);
    relay.stop().await;
}

/// [6.4-E] C87: a `list` frame returns the fingerprints of the authorities
/// the relay holds and opens no pod; a certificate it does not accept gets
/// nothing.
#[tokio::test]
async fn a_list_frame_names_the_authorities_and_opens_no_pod() {
    let rig = Rig::new().await;
    let (pod, hits) = counting_pod().await;
    let (relay, _lines) = relay_to(&rig.auth, pod, |_| {}).await;
    let id = rig.hub_cert(MEMBER);
    let mut o = outer(relay.local_addr(), &id).await.unwrap();
    let list = openseat_agent::hub_relay::ask_list(&mut o, WAIT)
        .await
        .unwrap();
    assert_eq!(list, vec![rig.auth.fingerprint()]);
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    let other = TestAuthority::new("other");
    let stranger = auth_id(&other, HubCertSpec::new(MEMBER, INSTALLATION));
    assert!(turned_away(relay.local_addr(), &stranger).await);
    relay.stop().await;
}

/// [6.4-E] C87: a relay is started with at most four authorities.
#[test]
fn a_relay_is_started_with_at_most_four_authorities() {
    let dir = tempfile::tempdir().unwrap();
    let put = |name: &str, text: &str| std::fs::write(dir.path().join(name), text).unwrap();
    put("installation", "i");
    put("pod-ranges", "10.42.0.0/16\n");
    put("service-ranges", "10.43.0.0/16\n");
    put("node-ranges", "192.0.2.0/24\n");
    let listen: SocketAddr = "0.0.0.0:7444".parse().unwrap();
    let pems = |n: usize| {
        (0..n)
            .map(|i| TestAuthority::new(&format!("a{i}")).pem())
            .collect::<Vec<_>>()
            .join("\n")
    };
    put("authorities.pem", &pems(4));
    assert_eq!(
        RelayConfig::from_dir(dir.path(), listen, 7443)
            .unwrap()
            .authorities
            .len(),
        4
    );
    put("authorities.pem", &pems(5));
    let e = RelayConfig::from_dir(dir.path(), listen, 7443).unwrap_err();
    assert!(e.contains("at most 4 authorities"), "{e}");
}

/// [6.4-E] C87: the command line takes a value as the next word or after
/// `=`, so the arguments the chart renders are the ones the process reads.
#[test]
fn the_command_line_takes_both_forms_of_a_value() {
    use openseat_agent::hub_relay::parse_args;
    let words = |l: &[&str]| l.iter().map(std::ffi::OsString::from).collect::<Vec<_>>();
    let apart = parse_args(&words(&[
        "relay",
        "--config-dir",
        "/c",
        "--listen",
        "0.0.0.0:7444",
        "--agent-port",
        "7443",
    ]))
    .unwrap();
    let joined = parse_args(&words(&[
        "relay",
        "--config-dir=/c",
        "--listen=0.0.0.0:7444",
        "--agent-port=7443",
    ]))
    .unwrap();
    assert_eq!(apart, joined);
    assert_eq!(apart.listen.port(), 7444);
    let tuned = parse_args(&words(&[
        "relay",
        "--config-dir=/c",
        "--max-pending=9",
        "--max-pending-per-source",
        "3",
    ]))
    .unwrap();
    assert_eq!((tuned.max_pending, tuned.max_pending_per_source), (9, 3));
    for bad in [
        &["relay"][..],
        &["relay", "--config-dir"],
        &["relay", "--config-dir=/c", "--listen=nowhere"],
        &["relay", "--config-dir=/c", "--agent-port=x"],
        &["relay", "--config-dir=/c", "--max-pending=0"],
        &["relay", "--config-dir=/c", "--other"],
    ] {
        assert!(parse_args(&words(bad)).is_err(), "{bad:?}");
    }
}
