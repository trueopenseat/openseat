//! Unit tests of the parts that need no stored response. The responses are
//! in `tests/saml_*.rs`.

use super::*;

const SP: &str = "https://hub.example.test/auth/saml/corp/metadata";
const ACS: &str = "https://hub.example.test/auth/saml/corp/acs";
/// 2026-12-04T12:00:00Z.
const NOW: Millis = 1_796_385_600_000;

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(format!(
        "{}/tests/fixtures/saml/{name}",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap()
}

fn addresses() -> ServiceProviderAddresses {
    ServiceProviderAddresses {
        entity_id: SP.to_owned(),
        acs: ACS.to_owned(),
    }
}

fn setup(metadata: &str) -> Setup {
    Setup::from_metadata(
        "corp",
        &fixture(metadata),
        &addresses(),
        Mapping::default(),
        NOW,
    )
    .unwrap()
}

const RELAY: &str = "AAAAAAAAAAAAAAAAAAAAAA";

#[test]
fn the_tracker_is_small_enough_for_a_row() {
    // Two 4096-bit certificates: the tracker keeps their fingerprints, not
    // the certificates, so their size does not matter.
    let setup = setup("metadata-4096.xml");
    assert_eq!(setup.signing_certificates(), 2);
    let (_, tracker) = setup.start(true, RELAY, NOW).unwrap();
    let bytes = tracker.bytes();
    println!("tracker: {} bytes", bytes.len());
    assert!(bytes.len() <= 1024, "{}", bytes.len());
}

#[test]
fn a_tracker_comes_back_from_its_bytes_and_nothing_else_is_one() {
    let setup = setup("cases/metadata.xml");
    let (_, tracker) = setup.start(false, RELAY, NOW).unwrap();
    let bytes = tracker.bytes();
    let back = Tracker::from_bytes(&bytes).unwrap();
    assert_eq!(back, tracker);
    assert!(!back.force_authn());
    assert!(setup.start(true, RELAY, NOW).unwrap().1.force_authn());
    assert_eq!(
        back.open(from_millis(NOW)).unwrap().request_id(),
        tracker.request_id()
    );
    // The key is not shown.
    assert!(!format!("{back:?}").contains(&format!("{:?}", back.key)));

    let mut other_version = bytes.clone();
    other_version[0] = 2;
    let mut bad_flag = bytes.clone();
    bad_flag[1] = 7;
    let mut long_id = bytes.clone();
    long_id[34] = 200;
    for junk in [
        Vec::new(),
        vec![1],
        vec![1, 0],
        bytes[..35].to_vec(),
        other_version,
        bad_flag,
        long_id,
        [&bytes[..], b"=".as_slice()].concat(),
        vec![b'A'; 5000],
    ] {
        assert!(Tracker::from_bytes(&junk).is_none(), "{junk:?}");
    }
    // A changed key, or another request id than the sealed one, reads as a
    // tracker that does not open.
    let mut other_key = bytes.clone();
    other_key[5] ^= 1;
    let mut other_id = bytes.clone();
    other_id[40] ^= 1;
    for changed in [other_key, other_id] {
        let changed = Tracker::from_bytes(&changed).unwrap();
        assert!(changed.open(from_millis(NOW)).is_none());
    }
}

#[test]
fn a_tracker_lasts_as_long_as_the_flow() {
    let setup = setup("cases/metadata.xml");
    let (_, tracker) = setup.start(false, RELAY, NOW).unwrap();
    let life = Millis::try_from(FLOW_LIFE.as_millis()).unwrap();
    assert!(tracker.open(from_millis(NOW + life)).is_some());
    assert!(tracker.open(from_millis(NOW + life + 1)).is_none());
}

#[test]
fn the_request_is_a_redirect_with_the_relay_state() {
    let setup = setup("cases/metadata.xml");
    let (url, a) = setup.start(true, RELAY, NOW).unwrap();
    let (_, b) = setup.start(false, "BBBBBBBBBBBBBBBBBBBB-_", NOW).unwrap();
    assert!(
        url.as_str()
            .starts_with("https://idp.example.test/sso?SAMLRequest="),
        "{url}"
    );
    assert!(
        url.as_str().ends_with(&format!("&RelayState={RELAY}")),
        "{url}"
    );
    assert_ne!(a.request_id(), b.request_id());
    for bad in [
        "",
        "short",
        &"A".repeat(23),
        "AAAAAAAAAAAAAAAAAAAA+/",
        "AAAAAAAAAAAAAAAAAAAAA=",
    ] {
        assert!(!is_relay_state(bad), "{bad}");
        assert_eq!(
            setup.start(false, bad, NOW).unwrap_err().reason,
            Reason::Internal
        );
    }
}

#[test]
fn the_testing_tracker_has_the_given_id_and_start() {
    let setup = setup("cases/metadata.xml");
    let t = Tracker::for_request_id(&setup, "_req-7f3a9c2e5b1d4a68", NOW - 20_000, false);
    assert_eq!(t.request_id(), "_req-7f3a9c2e5b1d4a68");
    let opened = t.open(from_millis(NOW)).unwrap();
    assert_eq!(to_millis(opened.issued_at()), NOW - 20_000);
}

#[test]
fn the_hub_metadata_asks_for_signed_assertions_and_has_no_key() {
    let xml = setup("cases/metadata.xml").sp_metadata_xml().unwrap();
    for part in [
        &format!("entityID=\"{SP}\""),
        &format!("Location=\"{ACS}\""),
        "urn:oasis:names:tc:SAML:2.0:bindings:HTTP-POST",
        "WantAssertionsSigned=\"true\"",
        "AuthnRequestsSigned=\"false\"",
        "urn:oasis:names:tc:SAML:2.0:nameid-format:persistent",
    ] {
        assert!(xml.contains(part), "{part} not in {xml}");
    }
    assert!(!xml.contains("KeyDescriptor"), "{xml}");
    assert!(!xml.contains("SingleLogoutService"), "{xml}");
    // With the subject in an attribute, no name-id format is asked for.
    let by_attribute =
        sp_metadata_xml(&addresses(), &SubjectSource::Attribute("oid".into())).unwrap();
    assert!(!by_attribute.contains("nameid-format"), "{by_attribute}");
}

#[test]
fn milliseconds_and_system_time_agree() {
    for at in [0, 1, NOW, -1_000, -1] {
        assert_eq!(to_millis(from_millis(at)), at);
    }
}
