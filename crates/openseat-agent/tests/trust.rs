//! The trust update (C27), the closing of connections of a dropped
//! authority and of an expired Hub certificate (C51).

mod common;
use common::*;
use openseat_agent::testkit::{
    Expect, Hub, HubCertSpec, TestAuthority, Versions, client_config, first_read, tls_connect,
};
use serde_json::json;
use std::time::{Duration, Instant};

async fn hub_as(rig: &Rig, auth: &TestAuthority, member: &str, epoch: u64) -> Hub {
    let id = auth.issue(&HubCertSpec::new(member, INSTALLATION));
    let mut hub = Hub::connect(rig.addr(), Some(&id), rig.expect())
        .await
        .unwrap();
    let r = hub
        .request(Hub::hello(INSTANCE, epoch, member))
        .await
        .unwrap();
    assert_eq!(msg_type(&r), "report", "{r:?}");
    hub
}

async fn refused_with(rig: &Rig, auth: &TestAuthority) {
    let id = auth.issue(&HubCertSpec::new(MEMBER, INSTALLATION));
    let (cfg, _) = client_config(Some(&id), Expect::default(), Versions::Tls13);
    let tls = tls_connect(rig.addr(), cfg).await.unwrap();
    first_read(tls, WAIT)
        .await
        .expect("an alert or an end of stream");
}

#[tokio::test]
async fn an_added_authority_is_trusted_and_a_dropped_one_is_closed_and_refused() {
    let rig = Rig::new().await;
    let old = &rig.auth;
    let new = TestAuthority::new("new authority");
    // The new authority is not trusted yet.
    refused_with(&rig, &new).await;

    // Step 1: under the old authority, add the new one.
    let mut on_old = hub_as(&rig, old, MEMBER, 1).await;
    let r = on_old
        .request(json!({"type": "trust_add", "certificate": new.pem()}))
        .await
        .unwrap();
    assert_eq!(msg_type(&r), "ok", "{r:?}");
    assert_eq!(rig.agent.authorities(), 2);
    // The answer names what the agent holds now, sorted: the Hub sees an
    // authority it did not give.
    let mut both = vec![old.fingerprint().to_owned(), new.fingerprint().to_owned()];
    both.sort();
    assert_eq!(r["authorities"], json!(both), "{r:?}");
    // Adding it again changes nothing.
    let r = on_old
        .request(json!({"type": "trust_add", "certificate": new.pem()}))
        .await
        .unwrap();
    assert_eq!(msg_type(&r), "ok");
    assert_eq!(rig.agent.authorities(), 2);
    // Garbage is refused.
    let r = on_old
        .request(json!({"type": "trust_add", "certificate": "nonsense"}))
        .await
        .unwrap();
    assert_eq!(
        (msg_type(&r), r["code"].as_str()),
        ("error", Some("agent.bad_message"))
    );

    // A connection under the new authority is accepted.
    let mut on_new = hub_as(&rig, &new, "member-b", 1).await;
    let mut on_new2 = hub_as(&rig, &new, "member-b", 1).await;

    // A connection cannot drop the authority that vouches for it, and no
    // one drops an authority that is not there by mistake of the name.
    let r = on_old
        .request(json!({"type": "trust_drop", "fingerprint": old.fingerprint()}))
        .await
        .unwrap();
    assert_eq!(r["code"], "agent.bad_message", "{r:?}");

    // Step 3: under the new authority, drop the old one.
    let r = on_new
        .request(json!({"type": "trust_drop", "fingerprint": old.fingerprint()}))
        .await
        .unwrap();
    assert_eq!(msg_type(&r), "ok", "{r:?}");
    assert_eq!(r["authorities"], json!([new.fingerprint()]), "{r:?}");
    assert!(
        on_old.ended(WAIT).await,
        "the old authority's connection is closed"
    );
    // A new connection's report says the same.
    let mut again = Hub::connect(
        rig.addr(),
        Some(&new.issue(&HubCertSpec::new("member-b", INSTALLATION))),
        rig.expect(),
    )
    .await
    .unwrap();
    let report = again
        .request(Hub::hello(INSTANCE, 1, "member-b"))
        .await
        .unwrap();
    assert_eq!(
        report["authorities"],
        json!([new.fingerprint()]),
        "{report:?}"
    );
    assert_eq!(rig.agent.authorities(), 1);
    // The new authority's connections stay.
    let r = on_new2
        .request(json!({"type": "trust_drop", "fingerprint": "00"}))
        .await
        .unwrap();
    assert_eq!(msg_type(&r), "ok");
    // A new connection with the old authority is refused.
    refused_with(&rig, old).await;
    // The last authority is not dropped.
    let r = on_new
        .request(json!({"type": "trust_drop", "fingerprint": new.fingerprint()}))
        .await
        .unwrap();
    assert_eq!(r["code"], "agent.bad_message", "{r:?}");
}

#[tokio::test]
async fn a_connection_is_closed_when_its_hub_certificate_expires() {
    let rig = Rig::new().await;
    let id = rig.auth.issue(&HubCertSpec {
        valid_until_secs: 3,
        ..HubCertSpec::new(MEMBER, INSTALLATION)
    });
    let mut hub = Hub::connect(rig.addr(), Some(&id), rig.expect())
        .await
        .unwrap();
    let r = hub.request(Hub::hello(INSTANCE, 1, MEMBER)).await.unwrap();
    assert_eq!(msg_type(&r), "report");
    // Open: it answers while the certificate lives.
    let r = hub
        .request(json!({"type": "trust_drop", "fingerprint": "00"}))
        .await
        .unwrap();
    assert_eq!(msg_type(&r), "ok");
    let start = Instant::now();
    assert!(hub.ended(Duration::from_secs(10)).await, "closed at expiry");
    let took = start.elapsed();
    assert!(
        took < Duration::from_secs(5),
        "closed at expiry, not later ({took:?})"
    );
    // A new connection with the same expired certificate is refused.
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let (cfg, _) = client_config(Some(&id), rig.expect(), Versions::Tls13);
    let tls = tls_connect(rig.addr(), cfg).await.unwrap();
    first_read(tls, WAIT)
        .await
        .expect("an alert or an end of stream");
    assert_eq!(rig.agent.open_connections(), 0);
}
