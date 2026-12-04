//! What the SAML tests share: the fixtures of `tests/fixtures/saml/` and the
//! values they were made for.

#![allow(dead_code)]

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use openseat_auth::saml::{
    Assertion, Mapping, Refusal, ServiceProviderAddresses, Setup, SubjectSource, Tracker,
};

pub const SP: &str = "https://hub.example.test/auth/saml/corp/metadata";
pub const ACS: &str = "https://hub.example.test/auth/saml/corp/acs";
pub const REQUEST: &str = "_req-7f3a9c2e5b1d4a68";
/// 2026-12-04T12:00:00Z, the time the fixtures were made for.
pub const NOW: i64 = 1_796_385_600_000;
pub const SECOND: i64 = 1000;
/// When the tracker of the fixtures' request was made.
pub const STARTED: i64 = NOW - 20 * SECOND;

pub fn path(name: &str) -> String {
    format!("{}/tests/fixtures/saml/{name}", env!("CARGO_MANIFEST_DIR"))
}

pub fn read(name: &str) -> Vec<u8> {
    std::fs::read(path(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
}

pub fn text(name: &str) -> String {
    String::from_utf8(read(name)).unwrap()
}

pub fn addresses() -> ServiceProviderAddresses {
    ServiceProviderAddresses {
        entity_id: SP.to_owned(),
        acs: ACS.to_owned(),
    }
}

/// The mapping the attack set is run with: the persistent name id, the
/// attributes `username` and `groups` the generator writes.
pub fn mapping() -> Mapping {
    Mapping {
        subject: SubjectSource::NameId,
        username_attribute: Some("username".into()),
        email_attribute: None,
        display_name_attribute: None,
        groups_attribute: Some("groups".into()),
        trust_email: false,
    }
}

/// The mapping of the Hub cases, with every attribute.
pub fn full_mapping() -> Mapping {
    Mapping {
        subject: SubjectSource::Attribute("oid".into()),
        username_attribute: Some("username".into()),
        email_attribute: Some("email".into()),
        display_name_attribute: Some("displayName".into()),
        groups_attribute: Some("groups".into()),
        trust_email: true,
    }
}

pub fn setup_with(metadata: &[u8], sp: &ServiceProviderAddresses, mapping: Mapping) -> Setup {
    Setup::from_metadata("corp", metadata, sp, mapping, NOW).unwrap()
}

pub fn setup(mapping: Mapping) -> Setup {
    setup_with(&read("cases/metadata.xml"), &addresses(), mapping)
}

pub fn tracker(setup: &Setup, force_authn: bool) -> Tracker {
    Tracker::for_request_id(setup, REQUEST, STARTED, force_authn)
}

pub fn encoded(xml: &[u8]) -> Vec<u8> {
    STANDARD.encode(xml).into_bytes()
}

/// A stored response (decoded XML) through `consume`.
pub fn consume_xml(
    setup: &Setup,
    xml: &[u8],
    tracker: &Tracker,
    now: i64,
) -> Result<Assertion, Refusal> {
    setup.consume(&encoded(xml), tracker, now)
}

/// A case of `cases/` or `cases/hub/` through `consume`, at the fixtures'
/// time, with the fixtures' request.
pub fn consume_case(setup: &Setup, case: &str) -> Result<Assertion, Refusal> {
    consume_xml(
        setup,
        &read(&format!("cases/{case}.xml")),
        &tracker(setup, false),
        NOW,
    )
}
