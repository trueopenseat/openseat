//! The Hub's own checks of a response (stage 3c, §1.6 checks 9 and 10,
//! §1.7), the edges of the library's time and address checks with the
//! Hub's configuration, the limits before parsing, and what check 11 is
//! given. The responses are in `tests/fixtures/saml/cases/hub/`.

mod saml_common;

use openseat_auth::provider::ExternalIdentity;
use openseat_auth::saml::{
    Assertion, MAX_ENCODED_RESPONSE_BYTES, Mapping, Reason, Refusal, ServiceProviderAddresses,
    SubjectSource, Tracker,
};
use saml_common::*;
use std::collections::HashSet;

fn hub(case: &str) -> Vec<u8> {
    read(&format!("cases/hub/{case}.xml"))
}

fn v01() -> Vec<u8> {
    read("cases/v01-signed-assertion.xml")
}

fn full(case: &str) -> Result<Assertion, Refusal> {
    let setup = setup(full_mapping());
    consume_xml(&setup, &hub(case), &tracker(&setup, false), NOW)
}

fn refused(result: Result<Assertion, Refusal>) -> Reason {
    match result {
        Ok(a) => panic!("accepted: {a:?}"),
        Err(r) => r.reason,
    }
}

#[test]
fn every_value_comes_from_its_attribute() {
    let a = full("hub-mapping").unwrap();
    assert_eq!(
        a.identity,
        ExternalIdentity {
            provider: "corp".into(),
            subject: "0b5e-member".into(),
            display_name: Some("Member Forty-Two".into()),
            username: Some("member".into()),
            email: Some("member@example.org".into()),
            email_verified: true,
            groups: Some(vec!["staff".into(), "analysts".into()]),
            auth_time: Some((NOW - 10 * SECOND) / SECOND),
        }
    );
    assert_eq!(a.issuer, "https://idp.example.test/metadata");
    assert_eq!(a.authn_instant, Some(NOW - 10 * SECOND));
    assert_eq!(a.session_not_on_or_after, Some(NOW + 3600 * SECOND));
    assert_eq!(a.assertion_id, "_a-0001");
    assert_eq!(a.in_response_to, REQUEST);
    // The confirmation and the conditions end at +300 s, before the flow's
    // end (start + 600 s); plus 60 s.
    assert_eq!(a.replay_until, NOW + 360 * SECOND);
}

#[test]
fn the_replay_record_ends_with_the_flow_when_the_assertion_lasts_longer() {
    // Started 9 minutes before: the flow ends at +60 s, before the
    // assertion's +300 s.
    let setup = setup(full_mapping());
    let tracker = Tracker::for_request_id(&setup, REQUEST, NOW - 540 * SECOND, false);
    let a = consume_xml(&setup, &hub("hub-mapping"), &tracker, NOW).unwrap();
    assert_eq!(a.replay_until, NOW + 120 * SECOND);
}

#[test]
fn an_e_mail_is_verified_only_when_trusted() {
    let setup = setup(Mapping {
        trust_email: false,
        ..full_mapping()
    });
    let a = consume_xml(&setup, &hub("hub-mapping"), &tracker(&setup, false), NOW).unwrap();
    assert_eq!(a.identity.email.as_deref(), Some("member@example.org"));
    assert!(!a.identity.email_verified);
}

#[test]
fn single_values_and_sizes() {
    // Check 9: the subject and the user name have one value; e-mail and
    // display name with two are left out.
    assert_eq!(refused(full("hub-two-subjects")), Reason::Subject);
    assert_eq!(refused(full("hub-two-usernames")), Reason::Username);
    let two = full("hub-two-emails").unwrap();
    assert_eq!(two.identity.email, None);
    assert!(!two.identity.email_verified);
    assert_eq!(two.identity.display_name, None);
    assert_eq!(two.identity.subject, "0b5e-member");
    // A subject attribute that is missing.
    let setup = setup(Mapping {
        subject: SubjectSource::Attribute("employeeNumber".into()),
        ..full_mapping()
    });
    let got = consume_xml(&setup, &hub("hub-mapping"), &tracker(&setup, false), NOW);
    assert_eq!(refused(got), Reason::Subject);
    // A persistent name id of 256 bytes.
    let by_name_id = setup_name_id();
    let got = consume_xml(
        &by_name_id,
        &hub("hub-long-subject"),
        &tracker(&by_name_id, false),
        NOW,
    );
    assert_eq!(refused(got), Reason::Subject);
}

fn setup_name_id() -> openseat_auth::saml::Setup {
    setup(Mapping {
        subject: SubjectSource::NameId,
        ..full_mapping()
    })
}

#[test]
fn groups_are_refused_above_the_limits_never_cut() {
    assert_eq!(refused(full("hub-1001-groups")), Reason::Groups);
    assert_eq!(refused(full("hub-long-group")), Reason::Groups);
    let thousand = full("hub-1000-groups").unwrap();
    assert_eq!(thousand.identity.groups.unwrap().len(), 1000);
    // Empty is not missing: one removes the provider's groups, the other
    // leaves them.
    assert_eq!(
        full("hub-empty-groups").unwrap().identity.groups,
        Some(vec![])
    );
    assert_eq!(full("hub-no-groups").unwrap().identity.groups, None);
}

#[test]
fn a_request_with_force_authn_needs_a_sign_in_of_the_last_five_minutes() {
    let setup = setup(full_mapping());
    let fresh = tracker(&setup, true);
    // Signed in an hour ago at the provider: fine for a normal sign-in,
    // refused for a fresh one.
    let stale = hub("hub-stale-authn");
    let normal = consume_xml(&setup, &stale, &tracker(&setup, false), NOW).unwrap();
    assert_eq!(
        normal.identity.auth_time,
        Some((NOW - 3600 * SECOND) / SECOND)
    );
    assert_eq!(
        refused(consume_xml(&setup, &stale, &fresh, NOW)),
        Reason::NotFresh
    );
    // AuthnInstant is NOW - 10 s: 300 s old at NOW + 290 s, 301 s at + 291 s.
    let v01 = v01();
    let by_name_id = setup_name_id();
    let fresh = tracker(&by_name_id, true);
    assert!(consume_xml(&by_name_id, &v01, &fresh, NOW + 290 * SECOND).is_ok());
    assert_eq!(
        refused(consume_xml(&by_name_id, &v01, &fresh, NOW + 291 * SECOND)),
        Reason::NotFresh
    );
    // Without an authentication statement there is no sign-in time; the
    // library's fallback to IssueInstant is not taken.
    let none = consume_xml(
        &setup,
        &hub("hub-no-authn-statement"),
        &tracker(&setup, false),
        NOW,
    )
    .unwrap();
    assert_eq!(none.authn_instant, None);
    assert_eq!(none.identity.auth_time, None);
    assert_eq!(
        refused(consume_xml(
            &setup,
            &hub("hub-no-authn-statement"),
            &tracker(&setup, true),
            NOW
        )),
        Reason::NotFresh
    );
}

#[test]
fn a_session_the_provider_ended_is_refused() {
    let setup = setup(full_mapping());
    let ended = hub("hub-session-ended");
    // It ended 30 s ago: the library allows its clock difference, the Hub
    // does not.
    assert_eq!(
        refused(consume_xml(&setup, &ended, &tracker(&setup, false), NOW)),
        Reason::SessionEnded
    );
    assert_eq!(
        refused(consume_xml(
            &setup,
            &ended,
            &tracker(&setup, false),
            NOW - 30 * SECOND
        )),
        Reason::SessionEnded
    );
    let a = consume_xml(&setup, &ended, &tracker(&setup, false), NOW - 31 * SECOND).unwrap();
    assert_eq!(a.session_not_on_or_after, Some(NOW - 30 * SECOND));
}

#[test]
fn the_time_bounds_hold_with_sixty_seconds_of_difference() {
    // v01: NotBefore NOW - 60 s, NotOnOrAfter NOW + 300 s.
    let setup = setup(mapping());
    let tracker = tracker(&setup, false);
    let v01 = v01();
    assert!(consume_xml(&setup, &v01, &tracker, NOW - 120 * SECOND).is_ok());
    assert_eq!(
        refused(consume_xml(&setup, &v01, &tracker, NOW - 121 * SECOND)),
        Reason::Time
    );
    assert!(consume_xml(&setup, &v01, &tracker, NOW + 359 * SECOND).is_ok());
    assert_eq!(
        refused(consume_xml(&setup, &v01, &tracker, NOW + 360 * SECOND)),
        Reason::Time
    );
}

#[test]
fn a_response_needs_the_tracker_of_its_request() {
    let setup = setup(mapping());
    let v01 = v01();
    // Another request.
    let other = Tracker::for_request_id(&setup, "_req-0000000000000000", STARTED, false);
    assert_eq!(
        refused(consume_xml(&setup, &v01, &other, NOW)),
        Reason::InResponseTo
    );
    // A request made by the Hub, with its random id.
    let (_, random) = setup
        .start(false, "AAAAAAAAAAAAAAAAAAAAAA", STARTED)
        .unwrap();
    assert_eq!(
        refused(consume_xml(&setup, &v01, &random, NOW)),
        Reason::InResponseTo
    );
    // No InResponseTo at all: unsolicited.
    let setup = setup_name_id();
    let got = consume_xml(
        &setup,
        &hub("hub-no-inresponseto"),
        &tracker(&setup, false),
        NOW,
    );
    assert_eq!(refused(got), Reason::InResponseTo);
    // A tracker older than the flow.
    let old = Tracker::for_request_id(&setup, REQUEST, NOW - 601 * SECOND, false);
    assert_eq!(
        refused(consume_xml(&setup, &v01, &old, NOW)),
        Reason::Tracker
    );
    let edge = Tracker::for_request_id(&setup, REQUEST, NOW - 600 * SECOND, false);
    assert!(consume_xml(&setup, &v01, &edge, NOW).is_ok());
}

#[test]
fn another_audience_or_address_is_refused() {
    let md = read("cases/metadata.xml");
    let other_entity = setup_with(
        &md,
        &ServiceProviderAddresses {
            entity_id: "https://hub.example.org/auth/saml/corp/metadata".into(),
            acs: ACS.into(),
        },
        mapping(),
    );
    assert_eq!(
        refused(consume_case(&other_entity, "v01-signed-assertion")),
        Reason::Audience
    );
    let other_acs = setup_with(
        &md,
        &ServiceProviderAddresses {
            entity_id: SP.into(),
            acs: "https://hub.example.org/auth/saml/corp/acs".into(),
        },
        mapping(),
    );
    // The response's Destination is checked first, then the Recipient.
    assert_eq!(
        refused(consume_case(&other_acs, "v01-signed-assertion")),
        Reason::Destination
    );
    assert_eq!(
        refused(consume_case(&other_acs, "v02-signed-response")),
        Reason::Destination
    );
}

#[test]
fn one_time_use_is_refused() {
    // The library enforces it only with its own replay cache, which the
    // Hub does not pass.
    assert_eq!(refused(full("hub-one-time-use")), Reason::OneTimeUse);
}

#[test]
fn a_replayed_response_gives_the_same_record_keys() {
    // `consume` keeps no state: check 11 is the caller's. A record keyed on
    // the assertion id and on the request id refuses a second use of
    // either.
    let setup = setup(full_mapping());
    let tracker = tracker(&setup, false);
    let mut assertions = HashSet::new();
    let mut requests = HashSet::new();
    let mut record = |a: &Assertion| {
        let new_assertion = assertions.insert(a.assertion_id.clone());
        let new_request = requests.insert(a.in_response_to.clone());
        new_assertion && new_request
    };
    let first = consume_xml(&setup, &hub("hub-mapping"), &tracker, NOW).unwrap();
    let again = consume_xml(&setup, &hub("hub-mapping"), &tracker, NOW + SECOND).unwrap();
    let other = consume_xml(&setup, &hub("hub-second-assertion-id"), &tracker, NOW).unwrap();
    assert!(record(&first));
    assert!(!record(&again), "the same response twice");
    assert_ne!(other.assertion_id, first.assertion_id);
    assert!(!record(&other), "a second assertion for one request");
}

#[test]
fn the_limits_hold_before_anything_is_parsed() {
    let setup = setup(mapping());
    let tracker = tracker(&setup, false);
    let big = vec![b'A'; MAX_ENCODED_RESPONSE_BYTES + 4];
    assert_eq!(
        refused(setup.consume(&big, &tracker, NOW)),
        Reason::TooLarge
    );
    assert_eq!(
        refused(setup.consume(b"not base64 at all!", &tracker, NOW)),
        Reason::NotBase64
    );
    // Base64 in lines of 76, as some providers send it, and without
    // padding.
    let encoded = encoded(&v01());
    let wrapped: Vec<u8> = encoded
        .chunks(76)
        .flat_map(|line| line.iter().copied().chain(*b"\r\n"))
        .collect();
    assert!(setup.consume(&wrapped, &tracker, NOW).is_ok());
    let unpadded: Vec<u8> = encoded.iter().copied().filter(|b| *b != b'=').collect();
    assert!(setup.consume(&unpadded, &tracker, NOW).is_ok());
    // A response just within the limit that is not XML.
    let junk = encoded_len_xml(MAX_ENCODED_RESPONSE_BYTES);
    assert_eq!(
        refused(setup.consume(&junk, &tracker, NOW)),
        Reason::Malformed
    );
    // Nesting: 120 elements inside the response's Extensions are beyond
    // the library's depth of 100 (p04 has 5000); a document type
    // declaration of any kind is refused (p01 to p03 have entities).
    let v01 = String::from_utf8(v01()).unwrap();
    let deep = v01.replacen(
        "<samlp:Status>",
        &format!(
            "<samlp:Extensions>{}{}</samlp:Extensions><samlp:Status>",
            "<x>".repeat(120),
            "</x>".repeat(120)
        ),
        1,
    );
    assert_eq!(
        refused(consume_xml(&setup, deep.as_bytes(), &tracker, NOW)),
        Reason::Malformed
    );
    let doctype = v01.replacen("?>", "?><!DOCTYPE x>", 1);
    assert_eq!(
        refused(consume_xml(&setup, doctype.as_bytes(), &tracker, NOW)),
        Reason::Malformed
    );
}

/// `n` bytes of base64 of something that is not XML.
fn encoded_len_xml(n: usize) -> Vec<u8> {
    let raw = vec![b'<'; n / 4 * 3];
    let e = encoded(&raw);
    assert!(e.len() <= n);
    e
}

#[test]
fn no_change_of_one_byte_gives_another_identity() {
    // Each byte of v01 and v02 changed in turn: a refusal, or an
    // acceptance with exactly the signed identity (a change the signature
    // does not cover, such as in the unsigned response's whitespace).
    let setup = setup(mapping());
    let tracker = tracker(&setup, false);
    let mut accepted = 0;
    for case in ["v01-signed-assertion", "v02-signed-response"] {
        let xml = read(&format!("cases/{case}.xml"));
        let signed = consume_xml(&setup, &xml, &tracker, NOW).unwrap().identity;
        for at in 0..xml.len() {
            for flip in [0x01, 0x20] {
                let mut changed = xml.clone();
                changed[at] ^= flip;
                if let Ok(a) = consume_xml(&setup, &changed, &tracker, NOW) {
                    accepted += 1;
                    assert_eq!(a.identity, signed, "{case}: byte {at} ^ {flip:#x}");
                }
            }
        }
    }
    println!("{accepted} changed documents accepted, all with the signed identity");
}
