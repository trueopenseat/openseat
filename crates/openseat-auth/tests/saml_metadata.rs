//! The Hub's checks of the identity provider's metadata (stage 3c, §1.3,
//! §1.8): exactly one identity provider, a signing certificate, a
//! redirect sign-on address, `validUntil`, size; and rollover.

mod saml_common;

use openseat_auth::saml::{MAX_METADATA_BYTES, MetadataError, Reason, Setup, Tracker};
use saml_common::*;
use sha2::{Digest, Sha256};

fn load(xml: &str) -> Result<Setup, MetadataError> {
    Setup::from_metadata("corp", xml.as_bytes(), &addresses(), mapping(), NOW)
}

fn metadata() -> String {
    text("cases/metadata.xml")
}

/// The metadata's two `KeyDescriptor` lines and the rest.
fn key_lines(xml: &str) -> (Vec<String>, Vec<String>) {
    xml.lines()
        .map(str::to_owned)
        .partition(|l| l.contains("<md:KeyDescriptor"))
}

/// The metadata with only the `n`th certificate.
fn only_certificate(n: usize) -> String {
    let (keys, _) = key_lines(&metadata());
    let mut out = metadata();
    for (i, k) in keys.iter().enumerate() {
        if i != n {
            out = out.replace(&format!("{k}\n"), "");
        }
    }
    out
}

#[test]
fn the_metadata_is_the_research_s() {
    let sum: String = Sha256::digest(read("cases/metadata.xml"))
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(
        sum,
        "1eaa3690a24ce1265abd916b17f1db4d5a9794b28bf54959674aba1c0e930a8b"
    );
}

#[test]
fn one_provider_with_two_certificates_is_read() {
    let setup = load(&metadata()).unwrap();
    assert_eq!(setup.idp_entity_id(), "https://idp.example.test/metadata");
    assert_eq!(setup.signing_certificates(), 2);
    assert_eq!(setup.valid_until(), None);
    assert!(setup.still_valid(NOW));
    assert!(!setup.idp_wants_signed_requests());
    // Both certificates may sign: v04 is signed with the second.
    for case in ["v01-signed-assertion", "v04-second-certificate"] {
        assert_eq!(
            consume_case(&setup, case).unwrap().identity.subject,
            "member-0042",
            "{case}"
        );
    }
}

#[test]
fn two_identity_providers_are_refused() {
    // The research's file: an aggregate of two entities.
    let two = text("metadata-two-idps.xml");
    assert_eq!(load(&two).unwrap_err(), MetadataError::IdentityProviders(2));
    // Two IDPSSODescriptor elements in one entity, which the library would
    // read as one.
    let md = metadata();
    let start = md.find("  <md:IDPSSODescriptor").unwrap();
    let end = md.find("</md:IDPSSODescriptor>").unwrap() + "</md:IDPSSODescriptor>\n".len();
    let twice = format!("{}{}{}", &md[..end], &md[start..end], &md[end..]);
    assert_eq!(
        load(&twice).unwrap_err(),
        MetadataError::IdentityProviders(2)
    );
    // A second one commented out is refused too: the Hub counts start tags.
    let commented = md.replacen(
        "</md:EntityDescriptor>",
        "<!-- <md:IDPSSODescriptor/> --></md:EntityDescriptor>",
        1,
    );
    assert_eq!(
        load(&commented).unwrap_err(),
        MetadataError::IdentityProviders(2)
    );
    // None.
    let none = md.replace("IDPSSODescriptor", "SPSSODescriptor");
    assert_eq!(
        load(&none).unwrap_err(),
        MetadataError::IdentityProviders(0)
    );
}

#[test]
fn an_aggregate_with_one_identity_provider_and_a_service_provider_is_read() {
    let md = metadata();
    let entity = md.trim_start_matches("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    let sp = r#"<md:EntityDescriptor entityID="https://sp.example.test/metadata"><md:SPSSODescriptor protocolSupportEnumeration="urn:oasis:names:tc:SAML:2.0:protocol"><md:AssertionConsumerService Binding="urn:oasis:names:tc:SAML:2.0:bindings:HTTP-POST" Location="https://sp.example.test/acs" index="0"/></md:SPSSODescriptor></md:EntityDescriptor>"#;
    let aggregate = format!(
        "<md:EntitiesDescriptor xmlns:md=\"urn:oasis:names:tc:SAML:2.0:metadata\">{sp}{entity}</md:EntitiesDescriptor>"
    );
    let setup = load(&aggregate).unwrap();
    assert_eq!(setup.idp_entity_id(), "https://idp.example.test/metadata");
}

#[test]
fn a_provider_without_a_signing_certificate_is_refused() {
    let (keys, rest) = key_lines(&metadata());
    assert_eq!(keys.len(), 2);
    let without = rest.join("\n");
    assert_eq!(
        load(&without).unwrap_err(),
        MetadataError::NoSigningCertificate
    );
    // A certificate for encryption only does not sign.
    let encryption_only = only_certificate(0).replace("use=\"signing\"", "use=\"encryption\"");
    assert_eq!(
        load(&encryption_only).unwrap_err(),
        MetadataError::NoSigningCertificate
    );
    // A certificate without a use signs.
    let no_use = only_certificate(0).replace(" use=\"signing\"", "");
    assert_eq!(load(&no_use).unwrap().signing_certificates(), 1);
}

#[test]
fn a_provider_without_a_redirect_sign_on_address_is_refused() {
    let post_only = metadata().replace("bindings:HTTP-Redirect", "bindings:HTTP-POST");
    assert_eq!(
        load(&post_only).unwrap_err(),
        MetadataError::NoRedirectSignOn
    );
}

/// The metadata with `validUntil` on its entity.
fn valid_until(at: &str) -> String {
    metadata().replacen("entityID=", &format!("validUntil=\"{at}\" entityID="), 1)
}

#[test]
fn valid_until_is_checked_at_load_start_and_response() {
    // Passed: refused at load.
    assert_eq!(
        load(&valid_until("2026-12-04T11:59:59Z")).unwrap_err(),
        MetadataError::Expired
    );
    assert_eq!(
        load(&valid_until("2026-12-04T12:00:00Z")).unwrap_err(),
        MetadataError::Expired
    );
    // A minute ahead: usable until then.
    let setup = load(&valid_until("2026-12-04T12:01:00Z")).unwrap();
    let end = NOW + 60 * SECOND;
    assert_eq!(setup.valid_until(), Some(end));
    assert!(setup.still_valid(end - 1));
    assert!(!setup.still_valid(end));
    assert!(
        setup
            .start(false, "AAAAAAAAAAAAAAAAAAAAAA", end - 1)
            .is_ok()
    );
    assert_eq!(
        setup
            .start(false, "AAAAAAAAAAAAAAAAAAAAAA", end)
            .unwrap_err()
            .reason,
        Reason::MetadataExpired
    );
    // A response after validUntil, to a request made before.
    let tracker = Tracker::for_request_id(&setup, REQUEST, STARTED, false);
    let v01 = read("cases/v01-signed-assertion.xml");
    assert!(consume_xml(&setup, &v01, &tracker, end - 1).is_ok());
    assert_eq!(
        consume_xml(&setup, &v01, &tracker, end).unwrap_err().reason,
        Reason::MetadataExpired
    );
    // On the descriptor rather than the entity.
    let on_descriptor = metadata().replacen(
        "<md:IDPSSODescriptor ",
        "<md:IDPSSODescriptor validUntil=\"2026-12-04T11:00:00Z\" ",
        1,
    );
    assert_eq!(load(&on_descriptor).unwrap_err(), MetadataError::Expired);
}

#[test]
fn the_earliest_valid_until_of_the_file_counts() {
    // An aggregate whose root is valid for a year, around an entity that
    // has expired: the entity's counts.
    let md = metadata();
    let entity = md
        .trim_start_matches("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n")
        .replacen(
            "entityID=",
            "validUntil=\"2026-12-04T11:00:00Z\" entityID=",
            1,
        );
    let aggregate = |inner: &str| {
        format!(
            "<md:EntitiesDescriptor xmlns:md=\"urn:oasis:names:tc:SAML:2.0:metadata\" \
             validUntil=\"2027-12-04T12:00:00Z\">{inner}</md:EntitiesDescriptor>"
        )
    };
    assert_eq!(
        load(&aggregate(&entity)).unwrap_err(),
        MetadataError::Expired
    );
    // An inner EntitiesDescriptor ancestor.
    let nested = format!(
        "<md:EntitiesDescriptor validUntil=\"2026-12-04T12:00:00Z\">{}</md:EntitiesDescriptor>",
        md.trim_start_matches("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n")
    );
    assert_eq!(
        load(&aggregate(&nested)).unwrap_err(),
        MetadataError::Expired
    );
    // All later than now: the earliest is kept.
    let later = md
        .trim_start_matches("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n")
        .replacen(
            "entityID=",
            "validUntil=\"2026-12-04T12:05:00Z\" entityID=",
            1,
        );
    assert_eq!(
        load(&aggregate(&later)).unwrap().valid_until(),
        Some(NOW + 300 * SECOND)
    );
    // A value that is not a date and time is refused: where the library
    // reads it, and on an ancestor, where it does not.
    assert!(matches!(
        load(&valid_until("next year")).unwrap_err(),
        MetadataError::Malformed(_)
    ));
    let bad_ancestor = nested.replacen("2026-12-04T12:00:00Z", "next year", 1);
    assert_eq!(
        load(&aggregate(&bad_ancestor)).unwrap_err(),
        MetadataError::BadValidUntil
    );
}

/// The base64 of a PEM certificate, on one line.
fn certificate_base64(pem: &str) -> String {
    pem.lines().filter(|l| !l.starts_with("-----")).collect()
}

#[test]
fn a_short_rsa_signing_key_is_refused() {
    let md = only_certificate(0);
    let strong = certificate_base64(&text("keys-test-only/idp.crt.pem"));
    assert!(md.contains(&strong));
    let weak = certificate_base64(&text("keys-test-only/weak-rsa1024.crt.pem"));
    let with_weak = md.replace(&strong, &weak);
    assert_eq!(load(&with_weak).unwrap_err(), MetadataError::WeakKey(1024));
    // Also beside a strong one: every signing key counts.
    let both = metadata().replace(&strong, &weak);
    assert_eq!(load(&both).unwrap_err(), MetadataError::WeakKey(1024));
    // The research's keys are 2048 bits, the large fixture's 4096.
    assert!(load(&md).is_ok());
    assert!(load(&text("metadata-4096.xml")).is_ok());
    assert!(!MetadataError::WeakKey(1024).to_string().contains("example"));
}

#[test]
fn oversized_malformed_and_typed_documents_are_refused() {
    let md = metadata();
    let padded = md.replacen(
        "</md:EntityDescriptor>",
        &format!(
            "<!-- {} --></md:EntityDescriptor>",
            "x".repeat(MAX_METADATA_BYTES)
        ),
        1,
    );
    assert_eq!(load(&padded).unwrap_err(), MetadataError::TooLarge);
    let with_dtd = md.replacen(
        "<md:EntityDescriptor",
        "<!DOCTYPE md:EntityDescriptor [<!ENTITY e \"x\">]>\n<md:EntityDescriptor",
        1,
    );
    assert!(matches!(
        load(&with_dtd).unwrap_err(),
        MetadataError::Malformed(_)
    ));
    let deep = md.replacen(
        "</md:IDPSSODescriptor>",
        &format!(
            "{}{}</md:IDPSSODescriptor>",
            "<x>".repeat(200),
            "</x>".repeat(200)
        ),
        1,
    );
    assert!(matches!(
        load(&deep).unwrap_err(),
        MetadataError::Malformed(_)
    ));
    let truncated = &md[..md.len() / 2];
    assert!(matches!(
        load(truncated).unwrap_err(),
        MetadataError::Malformed(_)
    ));
    // The messages are the operator's and name no value of the file.
    for e in [
        MetadataError::IdentityProviders(2),
        MetadataError::Expired,
        MetadataError::TooLarge,
        MetadataError::BadValidUntil,
        MetadataError::WeakKey(1024),
        MetadataError::WeakKey(0),
    ] {
        assert!(!e.to_string().contains("example"), "{e}");
    }
}

#[test]
fn a_sign_in_keeps_the_certificates_it_started_with() {
    // Started with the first certificate only; the file then has only the
    // second: a response signed with the first is refused, though it was
    // trusted when the request was made, and so is one signed with the
    // second, which was not.
    let before = load(&only_certificate(0)).unwrap();
    let after = load(&only_certificate(1)).unwrap();
    let tracker = Tracker::for_request_id(&before, REQUEST, STARTED, false);
    for case in ["v01-signed-assertion", "v04-second-certificate"] {
        let got = consume_xml(&after, &read(&format!("cases/{case}.xml")), &tracker, NOW);
        assert_eq!(got.unwrap_err().reason, Reason::Signature, "{case}");
    }
    // Rollover: the second certificate added while the sign-in waits.
    let both = load(&metadata()).unwrap();
    let got = consume_xml(
        &both,
        &read("cases/v01-signed-assertion.xml"),
        &tracker,
        NOW,
    );
    assert!(got.is_ok(), "{got:?}");
    let got = consume_xml(
        &both,
        &read("cases/v04-second-certificate.xml"),
        &tracker,
        NOW,
    );
    assert_eq!(got.unwrap_err().reason, Reason::Signature);
}
