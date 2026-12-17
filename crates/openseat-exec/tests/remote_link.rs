//! The Hub's side of one connection, against an agent in this process
//! (stage 6, piece 6.1-B; §4 "Messages", C52, C65): the streams the agent
//! opens, and a refusal after the handshake.

#![cfg(feature = "host-pod")]

use openseat_agent::AgentConfig;
use openseat_exec::remote::authority::{AuthorityKey, HubCertSpec};
use openseat_exec::remote::link::{AgentLink, BRIEF, LinkError, LinkParams, brief, error_code};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const INSTANCE: &str = "inst-link";
const NONCE: &str = "41000123456789abcdef0123456789ab";
const INSTALLATION: &str = "install-link";
const MEMBER: &str = "member-a";

struct Rig {
    dir: tempfile::TempDir,
    authority: AuthorityKey,
    agent: openseat_agent::RunningAgent,
    proxy_port: u16,
}

async fn free_port() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    l.local_addr().unwrap().port()
}

async fn rig() -> Rig {
    rig_for(INSTANCE).await
}

/// An agent for the instance `instance`.
async fn rig_for(instance: &str) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let authority = AuthorityKey::generate("test authority").unwrap();
    let proxy_port = free_port().await;
    let mut cfg = AgentConfig::new(
        instance,
        NONCE,
        INSTALLATION,
        vec![authority.pem().to_owned()],
    );
    cfg.listen = "127.0.0.1:0".parse().unwrap();
    cfg.app_socket = dir.path().join("app.sock");
    cfg.launcher_socket = dir.path().join("agent.sock");
    cfg.proxy_port = Some(proxy_port);
    cfg.proxy_hub_wait = Duration::from_secs(5);
    cfg.hub_socket = Some(dir.path().join("hub.sock"));
    cfg.hub_socket_wait = Duration::from_secs(5);
    let agent = openseat_agent::start(cfg).await.unwrap();
    Rig {
        dir,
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
    let held = link.take_incoming();
    assert!(held.is_some(), "given");
    assert!(link.take_incoming().is_none(), "not given twice at once");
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

/// [6.2-B, L4] The streams of a live connection are taken again once
/// their taker let them go: a unit served again after it was closed is
/// given the streams its agent opens from then on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_streams_of_a_live_connection_are_taken_again_after_their_taker_let_them_go() {
    let r = rig().await;
    let mut p = params(&r, &r.authority);
    p.stream_types = vec!["proxy".to_owned()];
    let link = AgentLink::connect(p).await.unwrap();
    for round in 0..2 {
        let mut incoming = link
            .take_incoming()
            .unwrap_or_else(|| panic!("taken in round {round}"));
        let mut build = TcpStream::connect(("127.0.0.1", r.proxy_port))
            .await
            .unwrap();
        build.write_all(b"ping").await.unwrap();
        let mut got = tokio::time::timeout(Duration::from_secs(10), incoming.recv())
            .await
            .expect("a stream arrives")
            .expect("the connection is open");
        let mut buf = [0u8; 4];
        got.stream.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ping", "round {round}");
        drop(incoming);
    }
    assert_eq!(link.refused_streams(), 0);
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

/// What the first cluster showed: the machine named no type of stream for
/// any pod, so the Hub refused every connection a build's agent carried
/// to the package proxy, and a build in a real pod downloaded nothing.
/// The parameters the machine makes from a build's row
/// (`machine::link_params`, which every connection of the machine is made
/// with) hand the stream over; those of any other pod's row refuse it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_machine_names_the_proxy_stream_for_a_build_and_for_no_other_pod() {
    use openseat_exec::remote::machine::link_params;
    use openseat_types::id::{InstanceId, SpaceId, VersionId};
    use openseat_types::remote::{RemoteInstance, RemoteKind, RemoteState};
    for kind in [
        RemoteKind::Build,
        RemoteKind::Instance,
        RemoteKind::Run,
        RemoteKind::Maintenance,
    ] {
        let id = InstanceId::new();
        let r = rig_for(id.as_str()).await;
        let row = RemoteInstance {
            id: id.clone(),
            backend: "k8s".to_owned(),
            member_id: MEMBER.to_owned(),
            owner_name: MEMBER.to_owned(),
            owner_epoch: 7,
            kind,
            space_id: SpaceId::new(),
            version_id: VersionId::new(),
            spec_hash: String::new(),
            run_id: None,
            bound_user_id: None,
            uid: 100_000,
            nonce: NONCE.to_owned(),
            state: RemoteState::Starting,
            started_at: 0,
            asked_at: Some(0),
            pod_uid: Some("uid-1".to_owned()),
            address: Some(r.agent.local_addr().to_string()),
            cert_fingerprint: None,
            image_id: None,
            trusted: Vec::new(),
            authority: None,
            exit_code: None,
            exit_reason: None,
            ended_at: None,
            finish: None,
            reason: None,
            reason_detail: None,
            sent_pod: None,
        };
        let identity = params(&r, &r.authority).identity;
        let link = AgentLink::connect(link_params(&row, identity).unwrap())
            .await
            .unwrap();
        let mut incoming = link.take_incoming().unwrap();
        let mut build = TcpStream::connect(("127.0.0.1", r.proxy_port))
            .await
            .unwrap();
        build.write_all(b"ping").await.unwrap();
        if kind == RemoteKind::Build {
            let got = tokio::time::timeout(Duration::from_secs(10), incoming.recv())
                .await
                .expect("a stream arrives")
                .expect("the connection is open");
            assert_eq!(got.kind, "proxy");
            assert_eq!(link.refused_streams(), 0);
        } else {
            until(&format!("the stream of a {kind:?} pod is refused"), || {
                link.refused_streams() == 1
            })
            .await;
            assert!(incoming.try_recv().is_err(), "{kind:?}");
        }
        r.agent.stop().await;
    }
}

/// [6.2-B: a build's, a run's, a maintenance pod's and a check pod's
/// `hub_socket` stream is refused] The parameters the machine makes from
/// a row hand over the stream of an application's connection to its Hub
/// socket for the pod of an instance or a run only (stage 2b §5: every
/// instance has one, a run's included); a check pod's connection
/// (`LinkParams::new`, as the probe pods make it) takes no stream at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_machine_takes_the_hub_socket_stream_of_an_instance_and_of_no_other_pod() {
    use openseat_exec::remote::machine::link_params;
    use openseat_types::id::{InstanceId, SpaceId, VersionId};
    use openseat_types::remote::{RemoteInstance, RemoteKind, RemoteState};
    use tokio::net::UnixStream;
    for kind in [
        Some(RemoteKind::Instance),
        Some(RemoteKind::Build),
        Some(RemoteKind::Run),
        Some(RemoteKind::Maintenance),
        None,
    ] {
        let id = InstanceId::new();
        let r = rig_for(id.as_str()).await;
        let identity = params(&r, &r.authority).identity;
        let p = match kind {
            Some(kind) => {
                let row = RemoteInstance {
                    id: id.clone(),
                    backend: "k8s".to_owned(),
                    member_id: MEMBER.to_owned(),
                    owner_name: MEMBER.to_owned(),
                    owner_epoch: 7,
                    kind,
                    space_id: SpaceId::new(),
                    version_id: VersionId::new(),
                    spec_hash: String::new(),
                    run_id: None,
                    bound_user_id: None,
                    uid: 100_000,
                    nonce: NONCE.to_owned(),
                    state: RemoteState::Starting,
                    started_at: 0,
                    asked_at: Some(0),
                    pod_uid: Some("uid-1".to_owned()),
                    address: Some(r.agent.local_addr().to_string()),
                    cert_fingerprint: None,
                    image_id: None,
                    trusted: Vec::new(),
                    authority: None,
                    exit_code: None,
                    exit_reason: None,
                    ended_at: None,
                    finish: None,
                    reason: None,
                    reason_detail: None,
                    sent_pod: None,
                };
                link_params(&row, identity).unwrap()
            }
            None => {
                let mut p = LinkParams::new(r.agent.local_addr(), identity, id.as_str(), 7);
                p.nonce = Some(NONCE.to_owned());
                p
            }
        };
        let link = AgentLink::connect(p).await.unwrap();
        let mut incoming = link.take_incoming().unwrap();
        let mut app = UnixStream::connect(r.dir.path().join("hub.sock"))
            .await
            .unwrap();
        app.write_all(b"GET /v1/space HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        if matches!(kind, Some(RemoteKind::Instance | RemoteKind::Run)) {
            let mut got = tokio::time::timeout(Duration::from_secs(10), incoming.recv())
                .await
                .expect("a stream arrives")
                .expect("the connection is open");
            assert_eq!(got.kind, "hub_socket");
            let mut buf = [0u8; 13];
            got.stream.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, b"GET /v1/space");
            assert_eq!(link.refused_streams(), 0);
        } else {
            until(&format!("the stream of a {kind:?} pod is refused"), || {
                link.refused_streams() == 1
            })
            .await;
            assert!(incoming.try_recv().is_err(), "{kind:?}");
            // The application's connection ends with nothing read.
            let mut buf = [0u8; 8];
            let n = tokio::time::timeout(Duration::from_secs(10), app.read(&mut buf))
                .await
                .expect("the connection ends")
                .unwrap_or(0);
            assert_eq!(n, 0, "{kind:?}");
        }
        r.agent.stop().await;
    }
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

/// The launcher's side of the agent's socket: connected, and silent after
/// what the test makes it say.
async fn launcher(r: &Rig) -> tokio::net::UnixStream {
    use openseat_shim::wire::{self, Frame};
    let mut s = tokio::net::UnixStream::connect(r.dir.path().join("agent.sock"))
        .await
        .unwrap();
    openseat_agent::launcher::write_frame(
        &mut s,
        &Frame::Hello {
            version: wire::VERSION,
            pid: 1,
        },
    )
    .await
    .unwrap();
    s
}

/// The agent sends what it has to say right after its `report`: the
/// workload's `started`, replayed to every newly admitted connection
/// (C65 (5)). Whoever asks for the connection's messages later is still
/// given it, and so is everyone who asks.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_the_agent_says_right_after_its_report_is_not_lost_to_a_later_reader() {
    let r = rig().await;
    let mut l = launcher(&r).await;
    openseat_agent::launcher::write_frame(&mut l, &openseat_shim::wire::Frame::Started { pid: 42 })
        .await
        .unwrap();
    // The agent has taken it when a connection is told of it.
    let first = AgentLink::connect(params(&r, &r.authority)).await.unwrap();
    let mut seen = first.events();
    let m = tokio::time::timeout(Duration::from_secs(10), seen.recv())
        .await
        .expect("the agent says `started`")
        .unwrap();
    assert_eq!(m["type"], "started", "{m:?}");
    // A new connection: the replay follows the report at once, and nobody
    // reads the connection's messages for a while.
    let link = AgentLink::connect(params(&r, &r.authority)).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    for reader in 0..2 {
        let mut events = link.events();
        let m = tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap_or_else(|_| panic!("reader {reader}: `started` was lost"))
            .unwrap();
        assert_eq!(m["type"], "started", "reader {reader}: {m:?}");
    }
    drop((first, link));
    r.agent.stop().await;
}

/// What is under way on a connection: a request that waits for its answer
/// and a stream that is open both count, so that a connection that is
/// being replaced is not closed under either (C51).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_that_waits_and_an_open_stream_count_as_under_way() {
    let r = rig().await;
    let _l = launcher(&r).await;
    let link = Arc::new(AgentLink::connect(params(&r, &r.authority)).await.unwrap());
    assert_eq!((link.busy(), link.open_streams()), (0, 0));
    // The launcher never answers the stop: the request waits.
    let asking = {
        let link = link.clone();
        tokio::spawn(async move {
            link.request(
                json!({"type": "stop", "grace_ms": 5000}),
                Duration::from_millis(800),
            )
            .await
        })
    };
    until("the request is counted", || link.busy() == 1).await;
    assert_eq!(link.open_streams(), 0, "a request is no relayed stream");
    // The agent says whether it reached the application before a stream
    // is given out: with nothing at the socket there is none, and none
    // is counted.
    let refused = link.open_relay().await.expect_err("no application");
    assert_eq!(refused.kind(), std::io::ErrorKind::ConnectionRefused);
    assert_eq!((link.busy(), link.open_streams()), (1, 0));
    let app = tokio::net::UnixListener::bind(r.dir.path().join("app.sock")).unwrap();
    let _app = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((s, _)) = app.accept().await {
            held.push(s);
        }
    });
    let relay = link.open_relay().await.expect("a stream");
    assert_eq!((link.busy(), link.open_streams()), (2, 1));
    assert_eq!(asking.await.unwrap(), Err(LinkError::Timeout));
    assert_eq!((link.busy(), link.open_streams()), (1, 1));
    drop(relay);
    assert_eq!((link.busy(), link.open_streams()), (0, 0));
    r.agent.stop().await;
}

/// An agent's text is cut to what a row and a log line hold, at a
/// character, and loses its control characters.
#[test]
fn an_agents_text_is_cut_at_a_character_and_loses_its_control_characters() {
    assert_eq!(brief("as it is", BRIEF), "as it is");
    assert_eq!(brief("a\nb\u{1b}[31mc\0", BRIEF), "a b [31mc ");
    let long = "é".repeat(1 << 20);
    let cut = brief(&long, BRIEF);
    assert!(cut.len() <= BRIEF, "{}", cut.len());
    assert!(cut.ends_with('…') && cut.starts_with("ééé"));
    assert!(cut.chars().count() > 100);
    // Never inside a character, whatever the limit.
    for max in 3..12 {
        let cut = brief("aé€𝄞aé€𝄞", max);
        assert!(cut.len() <= max, "{max}: {cut}");
    }
    assert_eq!(brief("abc", 3), "abc");
}

// ----- the binding of first contact (C86, piece 6.4-C) ----------------------

/// A party that answers at the agent's address with a certificate of its
/// own (a relay or a routed network on the path, or an older agent): it
/// completes a TLS 1.3 handshake as a server with `identity`, and counts
/// the handshakes that completed and the bytes it read after them.
struct Party {
    addr: std::net::SocketAddr,
    completed: Arc<std::sync::atomic::AtomicUsize>,
    read: Arc<std::sync::atomic::AtomicUsize>,
}

async fn party(identity: openseat_agent::pki::AgentIdentity) -> Party {
    let tls = rustls::ServerConfig::builder_with_provider(openseat_agent::pki::provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![identity.cert.clone()], identity.private_key())
        .unwrap();
    party_over(tls).await
}

/// Shows `cert` and signs the handshake with `key`, whatever key `cert`
/// names: a party that replays a certificate it saw on the path.
#[derive(Debug)]
struct Replayed(Arc<rustls::sign::CertifiedKey>);

impl rustls::server::ResolvesServerCert for Replayed {
    fn resolve(
        &self,
        _: rustls::server::ClientHello<'_>,
    ) -> Option<Arc<rustls::sign::CertifiedKey>> {
        Some(self.0.clone())
    }
}

/// A [`Party`] that shows the certificate of `shown` and holds the key of
/// `holds` only.
async fn replaying_party(
    shown: &openseat_agent::pki::AgentIdentity,
    holds: &openseat_agent::pki::AgentIdentity,
) -> Party {
    let provider = openseat_agent::pki::provider();
    let key = provider
        .key_provider
        .load_private_key(holds.private_key())
        .unwrap();
    let certified = rustls::sign::CertifiedKey::new(vec![shown.cert.clone()], key);
    let tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(Replayed(Arc::new(certified))));
    party_over(tls).await
}

async fn party_over(tls: rustls::ServerConfig) -> Party {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let completed = Arc::new(AtomicUsize::new(0));
    let read = Arc::new(AtomicUsize::new(0));
    let (c, r) = (completed.clone(), read.clone());
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let (acceptor, c, r) = (acceptor.clone(), c.clone(), r.clone());
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(tcp).await else {
                    return;
                };
                c.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 4096];
                while let Ok(Ok(n)) =
                    tokio::time::timeout(Duration::from_secs(2), tls.read(&mut buf)).await
                {
                    if n == 0 {
                        break;
                    }
                    r.fetch_add(n, Ordering::SeqCst);
                }
            });
        }
    });
    Party {
        addr,
        completed,
        read,
    }
}

impl Party {
    /// Whether no handshake completed and nothing reached it: the Hub
    /// abandoned the handshake before it sent anything.
    fn got_nothing(&self) -> bool {
        use std::sync::atomic::Ordering;
        self.completed.load(Ordering::SeqCst) == 0 && self.read.load(Ordering::SeqCst) == 0
    }
}

fn first_contact(addr: std::net::SocketAddr, key: &AuthorityKey) -> LinkParams {
    let identity = key
        .issue(&HubCertSpec {
            member: MEMBER.to_owned(),
            installation: INSTALLATION.to_owned(),
            life: Duration::from_secs(3600),
        })
        .unwrap();
    let mut p = LinkParams::new(addr, Arc::new(identity), INSTANCE, 7);
    p.nonce = Some(NONCE.to_owned());
    p
}

/// [6.4-C] C86: a party on the path that shows the instance's name and
/// the real agent's binding (which it saw in the agent's certificate) with
/// a key of its own is refused in the certificate check: the binding is
/// of another key. So is one that binds a value it guessed to its own key.
/// Neither completes the handshake, so nothing, `env` least of all, is
/// sent to it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_party_on_the_path_without_the_agents_key_and_value_is_refused_before_anything_is_sent() {
    use openseat_agent::pki::{
        AgentIdentity, URI_BINDING, ValueName, binding, cert_info, value_name,
    };
    let authority = AuthorityKey::generate("test authority").unwrap();
    let real = AgentIdentity::generate(INSTANCE, NONCE).unwrap();
    let info = cert_info(real.cert.as_ref()).unwrap();
    let ValueName::Binding(seen) = value_name(&info) else {
        panic!("the agent binds")
    };
    let seen = seen.to_owned();
    let copied =
        AgentIdentity::generate_with(INSTANCE, |_| vec![format!("{URI_BINDING}{seen}")]).unwrap();
    let guessed = AgentIdentity::generate_with(INSTANCE, |spki| {
        vec![format!(
            "{URI_BINDING}{}",
            binding("a-guess", INSTANCE, spki)
        )]
    })
    .unwrap();
    let other_instance = AgentIdentity::generate_with(INSTANCE, |spki| {
        vec![format!("{URI_BINDING}{}", binding(NONCE, "another", spki))]
    })
    .unwrap();
    let none = AgentIdentity::generate_with(INSTANCE, |_| Vec::new()).unwrap();
    for (name, identity) in [
        ("the agent's binding on another key", copied),
        ("a guessed value bound to its own key", guessed),
        ("a binding for another instance", other_instance),
        ("no binding at all", none),
    ] {
        let p = party(identity).await;
        match AgentLink::connect(first_contact(p.addr, &authority)).await {
            Err(LinkError::Identity(m)) => {
                assert!(!m.contains(NONCE) && !m.contains(&seen), "{name}: {m}");
            }
            other => panic!("{name}: not refused as another agent: {other:?}"),
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(p.got_nothing(), "{name}");
    }
    // The real agent's own certificate is accepted in the check: the
    // handshake completes (this party then says nothing, so no `report`).
    let p = party(real).await;
    let mut params = first_contact(p.addr, &authority);
    params.hello_timeout = Duration::from_millis(500);
    if let Err(LinkError::Identity(m) | LinkError::Unbound(m)) = AgentLink::connect(params).await {
        panic!("refused: {m}");
    }
    until("the handshake completed", || {
        p.completed.load(std::sync::atomic::Ordering::SeqCst) == 1
    })
    .await;
}

/// [6.4-C] C86: an agent built before 6.4-C shows the one-time value
/// itself and no binding. Where the connection does not accept one (a Hub
/// outside the cluster, or a pod made since the binding) it is named as
/// such, `Unbound`, in the certificate check, before anything is sent, and
/// also when its fingerprint is pinned. Where it is accepted (inside, a
/// pod made before), the value is compared as before, and another value is
/// another agent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_older_agent_is_named_in_the_certificate_check_and_accepted_only_where_allowed() {
    use openseat_agent::pki::{AgentIdentity, URI_NONCE, fingerprint};
    let authority = AuthorityKey::generate("test authority").unwrap();
    let older =
        || AgentIdentity::generate_with(INSTANCE, |_| vec![format!("{URI_NONCE}{NONCE}")]).unwrap();
    // Refused, first contact.
    let p = party(older()).await;
    match AgentLink::connect(first_contact(p.addr, &authority)).await {
        Err(LinkError::Unbound(m)) => {
            assert!(m.contains("6.4-C") && !m.contains(NONCE), "{m}")
        }
        other => panic!("not named as an older agent: {other:?}"),
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(p.got_nothing());
    // Refused, pinned.
    let identity = older();
    let pin = fingerprint(identity.cert.as_ref());
    let p = party(identity).await;
    let mut params = first_contact(p.addr, &authority);
    params.nonce = None;
    params.pin = Some(pin.clone());
    assert!(matches!(
        AgentLink::connect(params).await,
        Err(LinkError::Unbound(_))
    ));
    assert!(p.got_nothing());
    // Accepted where allowed, first contact and pinned: the handshake
    // completes.
    for pinned in [false, true] {
        let identity = older();
        let pin = fingerprint(identity.cert.as_ref());
        let p = party(identity).await;
        let mut params = first_contact(p.addr, &authority);
        params.accept_unbound = true;
        params.hello_timeout = Duration::from_millis(500);
        if pinned {
            params.nonce = None;
            params.pin = Some(pin);
        }
        if let Err(LinkError::Identity(m) | LinkError::Unbound(m)) =
            AgentLink::connect(params).await
        {
            panic!("refused: {m}");
        }
        until("the handshake completed", || {
            p.completed.load(std::sync::atomic::Ordering::SeqCst) == 1
        })
        .await;
    }
    // Where allowed, another value is another agent.
    let p = party(older()).await;
    let mut params = first_contact(p.addr, &authority);
    params.accept_unbound = true;
    params.nonce = Some("fedcba9876543210fedcba9876543210".to_owned());
    assert!(matches!(
        AgentLink::connect(params).await,
        Err(LinkError::Identity(_))
    ));
    assert!(p.got_nothing());
}

/// From the review of 6.4-C: a party on the path that replays the real
/// agent's whole certificate, binding and all, without its key passes the
/// certificate check (the binding is of the key the certificate names) and
/// fails at the handshake's CertificateVerify, which it cannot sign: at
/// first contact and against the pin alike. Nothing is sent to it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_agents_certificate_replayed_without_its_key_fails_the_handshake() {
    use openseat_agent::pki::{AgentIdentity, fingerprint};
    let authority = AuthorityKey::generate("test authority").unwrap();
    let real = AgentIdentity::generate(INSTANCE, NONCE).unwrap();
    let own = AgentIdentity::generate(INSTANCE, NONCE).unwrap();
    for pinned in [false, true] {
        let p = replaying_party(&real, &own).await;
        let mut params = first_contact(p.addr, &authority);
        if pinned {
            params.nonce = None;
            params.pin = Some(fingerprint(real.cert.as_ref()));
        }
        match AgentLink::connect(params).await {
            Ok(_) => panic!("pinned {pinned}: a replayed certificate was accepted"),
            Err(e) => {
                let m = e.to_string();
                assert!(!matches!(e, LinkError::Unbound(_)), "pinned {pinned}: {m}");
                // The CertificateVerify's signature, by another key.
                assert!(m.contains("BadSignature"), "pinned {pinned}: {m}");
                assert!(!m.contains(NONCE), "pinned {pinned}: {m}");
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(p.got_nothing(), "pinned {pinned}");
    }
    // The real agent's key with its certificate completes the handshake:
    // the replay fails for the key alone.
    let p = replaying_party(&real, &real).await;
    let mut params = first_contact(p.addr, &authority);
    params.hello_timeout = Duration::from_millis(500);
    if let Err(LinkError::Identity(m) | LinkError::Unbound(m)) = AgentLink::connect(params).await {
        panic!("refused: {m}");
    }
    until("the handshake completed", || {
        p.completed.load(std::sync::atomic::Ordering::SeqCst) == 1
    })
    .await;
}

/// A gate over a clock that moves only when told to, confirmed now.
fn gate() -> (
    openseat_types::fence::Fence,
    Arc<std::sync::atomic::AtomicU64>,
) {
    let at = Arc::new(std::sync::atomic::AtomicU64::new(1_000_000));
    let read = Arc::clone(&at);
    let fence = openseat_types::fence::Fence::new(
        "hub.lock",
        Arc::new(move || Duration::from_millis(read.load(std::sync::atomic::Ordering::SeqCst))),
    );
    fence.confirmed(fence.now());
    (fence, at)
}

/// [6.4-D, C89] The `hello` of a connection raises the agent's highest
/// epoch: it is not sent while the gate of `hub.lock` is shut, and no
/// connection is made for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hello_is_not_sent_while_the_gate_is_shut() {
    let r = rig().await;
    let (fence, at) = gate();
    let mut p = params(&r, &r.authority);
    p.fence = Some(fence.clone());
    p.epoch = 40;
    at.fetch_add(20_000, std::sync::atomic::Ordering::SeqCst);
    match AgentLink::connect(p.clone()).await {
        Err(LinkError::Shut(why)) => assert!(why.contains("hub.lock"), "{why}"),
        other => panic!("{:?}", other.map(|_| ())),
    }
    // The agent saw nothing: a connection of a lower epoch is still taken.
    let low = params(&r, &r.authority);
    let link = AgentLink::connect(low)
        .await
        .expect("epoch 7 is not behind");
    assert_eq!(
        link.report().get("highest_epoch").and_then(|e| e.as_u64()),
        Some(7)
    );
    drop(link);
    // Confirmed again, the same connection is made.
    fence.confirmed(fence.now());
    AgentLink::connect(p).await.expect("opens again");
    r.agent.stop().await;
}

/// [6.4-D, C89] A request that changes something in the pod is asked of
/// the gate right before its bytes are written, also when the connection
/// was made while it was open: `trust_add`, `trust_drop`, `env`, `stop`.
/// What only asks is sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_is_not_written_to_an_open_connection_once_the_gate_shut() {
    let r = rig().await;
    let (fence, at) = gate();
    let mut p = params(&r, &r.authority);
    p.fence = Some(fence.clone());
    let link = AgentLink::connect(p).await.unwrap();
    at.fetch_add(20_000, std::sync::atomic::Ordering::SeqCst);
    for message in [
        json!({"type": "trust_add", "certificate": r.authority.pem()}),
        json!({"type": "trust_drop", "fingerprint": "00"}),
        json!({"type": "env", "entries": []}),
        json!({"type": "stop", "grace_ms": 10}),
    ] {
        let kind = message["type"].as_str().unwrap().to_owned();
        match link.request(message, Duration::from_secs(2)).await {
            Err(LinkError::Shut(why)) => assert!(why.contains("hub.lock"), "{kind}: {why}"),
            other => panic!("{kind}: {other:?}"),
        }
    }
    // Nothing reached the agent: it still trusts one authority.
    fence.confirmed(fence.now());
    let held = link
        .request(
            json!({"type": "trust_add", "certificate": r.authority.pem()}),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    assert_eq!(error_code(&held), None, "{held:?}");
    r.agent.stop().await;
}
