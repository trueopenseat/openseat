//! The Hub's link through the relay (stage 6, §10.2, C85, C87, piece
//! 6.4-E): with `agent_route = "relay"` the Hub never dials a pod's
//! address, the agent is judged end to end, and what the relay says or
//! does cannot make the Hub take another agent for the right one.

use openseat_agent::AgentConfig;
use openseat_agent::hub_relay::{Ranges, RelayConfig, RunningRelay, parse_ranges};
use openseat_agent::pki::AgentIdentity;
use openseat_exec::remote::authority::{
    Authorities, AuthorityKey, AuthoritySet, DEFAULT_CERT_LIFE, HubCertSpec, HubCredentials,
};
use openseat_exec::remote::link::{AgentLink, LinkError, LinkParams};
use openseat_exec::remote::relay::{Asked, RelayAsk, RelayFault, RelayRoute};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;

const INSTANCE: &str = "inst-route";
const NONCE: &str = "51000123456789abcdef0123456789ab";
const INSTALLATION: &str = "install-route";
const MEMBER: &str = "member-a";
/// The address of the pod the Hub names: a pod range's, the agent's port.
const POD: &str = "10.42.3.4:7443";

fn ranges() -> Ranges {
    Ranges {
        pods: parse_ranges("10.42.0.0/16\n").unwrap(),
        services: parse_ranges("10.43.0.0/16\n").unwrap(),
        nodes: parse_ranges("192.0.2.0/24\n").unwrap(),
    }
}

struct Rig {
    authority: AuthorityKey,
    agent: openseat_agent::RunningAgent,
    _dir: tempfile::TempDir,
}

async fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let authority = AuthorityKey::generate("test authority").unwrap();
    let mut cfg = AgentConfig::new(
        INSTANCE,
        NONCE,
        INSTALLATION,
        vec![authority.pem().to_owned()],
    );
    cfg.listen = "127.0.0.1:0".parse().unwrap();
    cfg.app_socket = dir.path().join("app.sock");
    cfg.launcher_socket = dir.path().join("agent.sock");
    let agent = openseat_agent::start(cfg).await.unwrap();
    Rig {
        authority,
        agent,
        _dir: dir,
    }
}

/// A relay for the rig's authority that reaches the agent whatever pod
/// address it is asked for.
async fn relay(r: &Rig, to: SocketAddr, f: impl FnOnce(&mut RelayConfig)) -> RunningRelay {
    let mut cfg = RelayConfig::new(
        INSTALLATION,
        vec![r.authority.pem().to_owned()],
        "127.0.0.1:0".parse().unwrap(),
        ranges(),
    );
    cfg.redirect = Some(Arc::new(move |_| to));
    cfg.log = Arc::new(|_| {});
    cfg.handshake_timeout = Duration::from_secs(1);
    f(&mut cfg);
    openseat_agent::hub_relay::start(cfg).await.unwrap()
}

fn creds(key: &AuthorityKey) -> HubCredentials {
    let (name, pem, der) = key.parts();
    let own = AuthorityKey::restore(name, pem, der).unwrap();
    HubCredentials::new(
        Authorities::new(AuthoritySet::single(own)),
        MEMBER,
        INSTALLATION,
        DEFAULT_CERT_LIFE,
    )
}

fn params(key: &AuthorityKey, via: Option<RelayRoute>) -> LinkParams {
    let identity = key
        .issue(&HubCertSpec {
            member: MEMBER.to_owned(),
            installation: INSTALLATION.to_owned(),
            life: Duration::from_secs(3600),
        })
        .unwrap();
    let mut p = LinkParams::new(POD.parse().unwrap(), Arc::new(identity), INSTANCE, 7);
    p.nonce = Some(NONCE.to_owned());
    p.via = via;
    p.connect_timeout = Duration::from_secs(2);
    p.hello_timeout = Duration::from_secs(3);
    p
}

fn route(r: &RunningRelay) -> RelayRoute {
    RelayRoute::new(r.local_addr(), Duration::from_secs(3))
}

/// [6.4-E] C87, C86: a link through the relay is the agent's: the
/// handshake and `hello` are the Hub's and the agent's own, the agent's
/// certificate is bound to the one-time value and pinned afterwards, and
/// the epoch is the Hub's. The Hub named the pod's address and dialled
/// the relay's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_link_through_the_relay_is_the_agents_and_its_pin_and_epoch_hold() {
    let r = rig().await;
    let relay = relay(&r, r.agent.local_addr(), |_| {}).await;
    let link = AgentLink::connect(params(&r.authority, Some(route(&relay))))
        .await
        .unwrap();
    assert_eq!(link.fingerprint(), r.agent.fingerprint());
    assert_eq!(link.epoch(), 7);
    assert_eq!(link.report()["instance"], INSTANCE);
    assert_eq!(link.addr(), POD.parse::<SocketAddr>().unwrap());
    assert_eq!(r.agent.highest_epoch(), 7);
    // The pinned fingerprint is held through the relay too, and another
    // is refused as another agent.
    link.close();
    let mut pinned = params(&r.authority, Some(route(&relay)));
    pinned.nonce = None;
    pinned.pin = Some(r.agent.fingerprint().to_owned());
    AgentLink::connect(pinned).await.unwrap().close();
    let mut wrong = params(&r.authority, Some(route(&relay)));
    wrong.nonce = None;
    wrong.pin = Some("0".repeat(64));
    assert!(matches!(
        AgentLink::connect(wrong).await,
        Err(LinkError::Identity(_))
    ));
    // The agent's own refusal of a lower epoch is the agent's word, said
    // through the relay.
    let mut low = params(&r.authority, Some(route(&relay)));
    low.epoch = 3;
    match AgentLink::connect(low).await {
        Err(LinkError::Agent {
            code,
            highest_epoch,
            ..
        }) => {
            assert_eq!(code, "agent.epoch_lower");
            assert_eq!(highest_epoch, Some(7));
        }
        other => panic!("{other:?}"),
    }
    relay.stop().await;
    r.agent.stop().await;
}

/// [6.4-E] C87: with a route, the Hub does not dial the pod's address:
/// not when the relay is down, and not when it refuses.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_a_route_the_hub_never_dials_the_pods_address() {
    let r = rig().await;
    // A listener that stands for the pod at the address the link names.
    let pod = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let pod_addr = pod.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let count = hits.clone();
    tokio::spawn(async move {
        while pod.accept().await.is_ok() {
            count.fetch_add(1, Ordering::SeqCst);
        }
    });
    // The relay's address does not answer.
    let dead = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap()
    };
    let mut p = params(
        &r.authority,
        Some(RelayRoute::new(dead, Duration::from_secs(1))),
    );
    p.addr = pod_addr;
    match AgentLink::connect(p).await {
        Err(LinkError::Unreachable(m)) => {
            assert!(m.starts_with("the relay does not answer"), "{m}")
        }
        other => panic!("{other:?}"),
    }
    // A relay that refuses the address (a loopback one, whatever its port).
    let live = relay(&r, r.agent.local_addr(), |c| c.agent_port = pod_addr.port()).await;
    let mut p = params(&r.authority, Some(route(&live)));
    p.addr = pod_addr;
    match AgentLink::connect(p).await {
        Err(LinkError::Unreachable(m)) => {
            assert!(m.contains("relay.address_class"), "{m}");
            assert!(m.contains("the relay refused to open"), "{m}");
        }
        other => panic!("{other:?}"),
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "the pod's address was never dialled"
    );
    live.stop().await;
    r.agent.stop().await;
}

/// [6.4-E] C87: what a relay that is not answering, or that does not
/// accept the Hub's certificate, looks like: named, and never a hang.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_silent_relay_and_one_that_turns_the_hubs_certificate_away_are_named() {
    let r = rig().await;
    // A relay of another authority turns the Hub's certificate away: the
    // connection is closed where the answer was due.
    let other = AuthorityKey::generate("another authority").unwrap();
    let mut cfg = RelayConfig::new(
        INSTALLATION,
        vec![other.pem().to_owned()],
        "127.0.0.1:0".parse().unwrap(),
        ranges(),
    );
    cfg.log = Arc::new(|_| {});
    let strange = openseat_agent::hub_relay::start(cfg).await.unwrap();
    match AgentLink::connect(params(&r.authority, Some(route(&strange)))).await {
        Err(LinkError::Unreachable(m)) => {
            assert!(m.contains("does not accept the Hub's certificate"), "{m}");
        }
        other => panic!("{other:?}"),
    }
    strange.stop().await;
    // One that completes the handshake and says nothing: the wait for the
    // answer is the route's own.
    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let silent_addr = silent.local_addr().unwrap();
    let (cert, key) = {
        let id = AgentIdentity::generate_with("relay", |_| Vec::new()).unwrap();
        (id.cert.clone(), id.private_key())
    };
    let tls = rustls::ServerConfig::builder_with_provider(openseat_agent::pki::provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = silent.accept().await else {
                return;
            };
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut s) = acceptor.accept(tcp).await else {
                    return;
                };
                let mut b = [0u8; 256];
                while let Ok(n) = s.read(&mut b).await {
                    if n == 0 {
                        return;
                    }
                }
            });
        }
    });
    let started = std::time::Instant::now();
    let slow = RelayRoute::new(silent_addr, Duration::from_millis(400));
    assert_eq!(
        AgentLink::connect(params(&r.authority, Some(slow)))
            .await
            .err(),
        Some(LinkError::Timeout)
    );
    assert!(started.elapsed() < Duration::from_secs(3));
    r.agent.stop().await;
}

/// What a party that stands for the relay does after it answered `opened`:
/// it keeps the bytes and speaks as the agent with a certificate of its
/// own. `completed` counts the inner handshakes that completed and `read`
/// the bytes it read after them.
async fn lying_relay(
    identity: AgentIdentity,
) -> (
    SocketAddr,
    Arc<AtomicUsize>,
    Arc<AtomicUsize>,
    Arc<Mutex<Vec<String>>>,
) {
    use openseat_agent::proto;
    let outer = AgentIdentity::generate_with("relay", |_| Vec::new()).unwrap();
    let outer_cfg = rustls::ServerConfig::builder_with_provider(openseat_agent::pki::provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![outer.cert.clone()], outer.private_key())
        .unwrap();
    let inner_cfg = rustls::ServerConfig::builder_with_provider(openseat_agent::pki::provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![identity.cert.clone()], identity.private_key())
        .unwrap();
    let (outer_acceptor, inner_acceptor) = (
        tokio_rustls::TlsAcceptor::from(Arc::new(outer_cfg)),
        tokio_rustls::TlsAcceptor::from(Arc::new(inner_cfg)),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let completed = Arc::new(AtomicUsize::new(0));
    let read = Arc::new(AtomicUsize::new(0));
    let asked = Arc::new(Mutex::new(Vec::new()));
    let (c, rd, a) = (completed.clone(), read.clone(), asked.clone());
    tokio::spawn(async move {
        let _keep = identity;
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let (outer_acceptor, inner_acceptor, c, rd, a) = (
                outer_acceptor.clone(),
                inner_acceptor.clone(),
                c.clone(),
                rd.clone(),
                a.clone(),
            );
            tokio::spawn(async move {
                let Ok(mut s) = outer_acceptor.accept(tcp).await else {
                    return;
                };
                let Ok(open) = proto::read_msg(&mut s).await else {
                    return;
                };
                a.lock()
                    .unwrap()
                    .push(open["to"].as_str().unwrap_or("").to_owned());
                let _ = proto::write_msg(
                    &mut s,
                    &serde_json::json!({"type": "opened", "authorities": []}),
                )
                .await;
                let Ok(mut inner) = inner_acceptor.accept(s).await else {
                    return;
                };
                c.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 4096];
                while let Ok(Ok(n)) =
                    tokio::time::timeout(Duration::from_secs(2), inner.read(&mut buf)).await
                {
                    if n == 0 {
                        break;
                    }
                    rd.fetch_add(n, Ordering::SeqCst);
                }
            });
        }
    });
    (addr, completed, read, asked)
}

/// [6.4-E] C87, C86: a relay cannot stand in for the agent. One that
/// answers `opened` and then speaks TLS as the agent with a certificate of
/// its own, without the binding, with a binding of a guessed value, or
/// with the real agent's binding on another key, is refused in the Hub's
/// certificate check, and nothing (`hello`, `env`) is sent to it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_relay_that_speaks_as_the_agent_is_refused_before_anything_is_sent() {
    use openseat_agent::pki::{URI_BINDING, ValueName, binding, cert_info, value_name};
    let r = rig().await;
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
    let none = AgentIdentity::generate_with(INSTANCE, |_| Vec::new()).unwrap();
    for (name, identity) in [
        ("the agent's binding on another key", copied),
        ("a guessed value", guessed),
        ("no binding", none),
    ] {
        let (addr, completed, read, asked) = lying_relay(identity).await;
        let p = params(
            &r.authority,
            Some(RelayRoute::new(addr, Duration::from_secs(3))),
        );
        match AgentLink::connect(p).await {
            Err(LinkError::Identity(m)) => {
                assert!(!m.contains(NONCE) && !m.contains(&seen), "{name}: {m}")
            }
            other => panic!("{name}: {other:?}"),
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            asked.lock().unwrap().as_slice(),
            [POD],
            "{name}: it was asked for the pod"
        );
        assert_eq!(
            completed.load(Ordering::SeqCst),
            0,
            "{name}: no handshake completed"
        );
        assert_eq!(read.load(Ordering::SeqCst), 0, "{name}: nothing was sent");
    }
    // After first contact the pin holds as well: another certificate, even
    // with the right instance's name, is another agent.
    let pinned_to_other = {
        let (addr, completed, read, _) =
            lying_relay(AgentIdentity::generate(INSTANCE, NONCE).unwrap()).await;
        let mut p = params(
            &r.authority,
            Some(RelayRoute::new(addr, Duration::from_secs(3))),
        );
        p.nonce = None;
        p.pin = Some(r.agent.fingerprint().to_owned());
        let outcome = AgentLink::connect(p).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        (
            outcome,
            completed.load(Ordering::SeqCst),
            read.load(Ordering::SeqCst),
        )
    };
    assert!(
        matches!(pinned_to_other.0, Err(LinkError::Identity(_))),
        "{:?}",
        pinned_to_other.0
    );
    assert_eq!((pinned_to_other.1, pinned_to_other.2), (0, 0));
    r.agent.stop().await;
}

/// [6.4-E] C87: `check`'s and the rotation's questions to the relay: an
/// address it must refuse is refused with its code, a pod is opened and
/// the authorities it holds are listed, and a relay that is not there is
/// an error, not an answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_relay_is_asked_what_it_refuses_and_what_it_holds() {
    let r = rig().await;
    let relay = relay(&r, r.agent.local_addr(), |_| {}).await;
    let ask = RelayAsk::new(creds(&r.authority), route(&relay));
    for (to, want) in [
        ("10.43.0.10:7443", "relay.service_or_node"),
        ("192.0.2.5:7443", "relay.service_or_node"),
        ("127.0.0.1:7443", "relay.address_class"),
        ("203.0.113.9:7443", "relay.outside_pod_ranges"),
        ("10.42.3.4:53", "relay.port"),
    ] {
        match ask.ask(to, "check").await {
            Ok(Asked::Refused { code, .. }) => assert_eq!(code, want, "{to}"),
            other => panic!("{to}: {other:?}"),
        }
    }
    match ask.ask(POD, "check").await {
        Ok(Asked::Opened(list)) => assert_eq!(list, vec![r.authority.fingerprint().to_owned()]),
        other => panic!("{other:?}"),
    }
    let listed = openseat_exec::remote::relay::authorities_of(
        &creds(&r.authority),
        &route(&relay),
        POD.parse().unwrap(),
    )
    .await;
    assert_eq!(listed, Ok(vec![r.authority.fingerprint().to_owned()]));
    // A relay that cannot carry what was asked is an error.
    let refused = openseat_exec::remote::relay::authorities_of(
        &creds(&r.authority),
        &route(&relay),
        "10.43.0.10:7443".parse().unwrap(),
    )
    .await;
    assert!(refused.unwrap_err().contains("relay.service_or_node"));
    relay.stop().await;
    let gone = ask.ask(POD, "check").await;
    assert!(matches!(gone, Err(RelayFault::Unreachable(_))), "{gone:?}");
    r.agent.stop().await;
}

/// [6.4-E] C87: the relay lists the authorities it holds, so a second
/// authority added to its start shows, which is what step 2 of a rotation
/// asks for.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_relay_lists_a_second_authority_once_it_was_started_with_it() {
    let r = rig().await;
    let second = AuthorityKey::generate("second authority").unwrap();
    let relay = relay(&r, r.agent.local_addr(), |c| {
        c.authorities.push(second.pem().to_owned());
    })
    .await;
    let list = openseat_exec::remote::relay::authorities_of(
        &creds(&r.authority),
        &route(&relay),
        POD.parse().unwrap(),
    )
    .await
    .unwrap();
    let mut want = vec![
        r.authority.fingerprint().to_owned(),
        second.fingerprint().to_owned(),
    ];
    want.sort();
    assert_eq!(list, want);
    relay.stop().await;
    r.agent.stop().await;
}

/// [6.4-E] A write to the agent and a read of what it sends cross the
/// relay whole: the control stream's request is answered through it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_to_the_agent_is_answered_through_the_relay() {
    let r = rig().await;
    let relay = relay(&r, r.agent.local_addr(), |_| {}).await;
    let link = AgentLink::connect(params(&r.authority, Some(route(&relay))))
        .await
        .unwrap();
    let answer = link
        .request(
            serde_json::json!({"type": "trust_add", "certificate": r.authority.pem()}),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    assert_eq!(
        openseat_exec::remote::link::error_code(&answer),
        None,
        "{answer:?}"
    );
    // The relay ends: so does the link, and the agent is still there.
    relay.stop().await;
    tokio::time::timeout(Duration::from_secs(5), link.closed())
        .await
        .expect("the link ended with the relay");
    assert_eq!(r.agent.highest_epoch(), 7);
    r.agent.stop().await;
}
