//! The Hub's side of one connection, against an agent in this process
//! (stage 6, piece 6.1-B; §4 "Messages", C52, C65): the streams the agent
//! opens, and a refusal after the handshake.

#![cfg(feature = "host-pod")]

use openseat_agent::AgentConfig;
use openseat_exec::remote::authority::{AuthorityKey, HubCertSpec};
use openseat_exec::remote::link::{AgentLink, LinkError, LinkParams, error_code};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const INSTANCE: &str = "inst-link";
const NONCE: &str = "once-41";
const INSTALLATION: &str = "install-link";
const MEMBER: &str = "member-a";

struct Rig {
    _dir: tempfile::TempDir,
    authority: AuthorityKey,
    agent: openseat_agent::RunningAgent,
    proxy_port: u16,
}

async fn free_port() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    l.local_addr().unwrap().port()
}

async fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let authority = AuthorityKey::generate("test authority").unwrap();
    let proxy_port = free_port().await;
    let mut cfg = AgentConfig::new(
        INSTANCE,
        NONCE,
        INSTALLATION,
        vec![authority.pem().to_owned()],
    );
    cfg.listen = "127.0.0.1:0".parse().unwrap();
    cfg.app_socket = dir.path().join("app.sock");
    cfg.launcher_socket = dir.path().join("agent.sock");
    cfg.proxy_port = Some(proxy_port);
    cfg.proxy_hub_wait = Duration::from_secs(5);
    let agent = openseat_agent::start(cfg).await.unwrap();
    Rig {
        _dir: dir,
        authority,
        agent,
        proxy_port,
    }
}

fn params(r: &Rig, key: &AuthorityKey) -> LinkParams {
    let identity = key
        .issue(&HubCertSpec {
            member: MEMBER.to_owned(),
            installation: INSTALLATION.to_owned(),
            life: Duration::from_secs(3600),
        })
        .unwrap();
    let mut p = LinkParams::new(r.agent.local_addr(), Arc::new(identity), INSTANCE, 7);
    p.nonce = Some(NONCE.to_owned());
    p
}

async fn until(what: &str, mut f: impl FnMut() -> bool) {
    let end = tokio::time::Instant::now() + Duration::from_secs(10);
    while !f() {
        assert!(tokio::time::Instant::now() < end, "{what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stream_of_a_type_the_kind_does_not_use_is_refused_and_the_connection_stays() {
    let r = rig().await;
    // An instance's connection takes no `proxy` stream.
    let link = AgentLink::connect(params(&r, &r.authority)).await.unwrap();
    assert!(link.take_incoming().is_some(), "given once");
    assert!(link.take_incoming().is_none());
    let mut build = TcpStream::connect(("127.0.0.1", r.proxy_port))
        .await
        .unwrap();
    build
        .write_all(b"CONNECT pypi.invalid:443\r\n")
        .await
        .unwrap();
    until("the stream is refused", || link.refused_streams() == 1).await;
    // The build's connection ends with nothing read; the Hub's goes on.
    let mut buf = [0u8; 8];
    let n = tokio::time::timeout(Duration::from_secs(10), build.read(&mut buf))
        .await
        .expect("the build's connection ends")
        .unwrap_or(0);
    assert_eq!(n, 0);
    assert!(!link.is_closed());
    let answer = link
        .request(
            json!({"type": "trust_add", "certificate": r.authority.pem()}),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    assert_eq!(error_code(&answer), None, "{answer:?}");
    r.agent.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stream_of_a_type_the_kind_uses_is_handed_over_with_its_bytes() {
    let r = rig().await;
    let mut p = params(&r, &r.authority);
    p.stream_types = vec!["proxy".to_owned()];
    let link = AgentLink::connect(p).await.unwrap();
    let mut incoming = link.take_incoming().unwrap();
    let mut build = TcpStream::connect(("127.0.0.1", r.proxy_port))
        .await
        .unwrap();
    build.write_all(b"ping").await.unwrap();
    let mut got = tokio::time::timeout(Duration::from_secs(10), incoming.recv())
        .await
        .expect("a stream arrives")
        .expect("the connection is open");
    assert_eq!(got.kind, "proxy");
    let mut buf = [0u8; 4];
    got.stream.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"ping");
    got.stream.write_all(b"pong").await.unwrap();
    got.stream.flush().await.unwrap();
    build.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"pong");
    assert_eq!(link.refused_streams(), 0);
    r.agent.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_certificate_of_an_authority_the_agent_does_not_hold_is_refused_by_the_agent() {
    let r = rig().await;
    let other = AuthorityKey::generate("another authority").unwrap();
    // The handshake completes on the Hub's side (TLS 1.3); the refusal is
    // an alert or an end of stream where the answer to `hello` was due.
    match AgentLink::connect(params(&r, &other)).await {
        Err(LinkError::Refused(_)) => {}
        other => panic!("not a refusal by the agent: {other:?}"),
    }
    assert_eq!(r.agent.open_connections(), 0);
    // Another instance's name in the certificate is the agent's identity,
    // not a refusal: it is never retried as one.
    let mut p = params(&r, &r.authority);
    p.instance = "another-instance".to_owned();
    match AgentLink::connect(p).await {
        Err(LinkError::Identity(_)) => {}
        other => panic!("not an identity failure: {other:?}"),
    }
    // A lower epoch after a higher one is refused for good, by its code.
    let high = AgentLink::connect(params(&r, &r.authority)).await.unwrap();
    let mut low = params(&r, &r.authority);
    low.epoch = 3;
    match AgentLink::connect(low).await {
        Err(LinkError::Agent { code, .. }) => assert_eq!(code, "agent.epoch_lower"),
        other => panic!("not refused by its epoch: {other:?}"),
    }
    drop(high);
    r.agent.stop().await;
}

/// The authority is kept among the Hub's keys as its certificate and its
/// key. One taken back from them issues certificates that an agent started
/// with the first one's certificate accepts: a Hub that restarts, or
/// another replica, is the same authority.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_authority_taken_back_from_its_parts_is_accepted_by_running_agents() {
    let r = rig().await;
    let (name, pem, key) = r.authority.parts();
    let restored = AuthorityKey::restore(name, pem, key).unwrap();
    assert_eq!(restored.fingerprint(), r.authority.fingerprint());
    assert_eq!(restored.pem(), r.authority.pem());
    let link = AgentLink::connect(params(&r, &restored)).await.unwrap();
    assert_eq!(link.authority(), r.authority.fingerprint());
    assert_eq!(link.report()["instance"], INSTANCE);
    drop(link);
    r.agent.stop().await;
}
