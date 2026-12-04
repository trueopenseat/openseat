//! The attack set of the research (stage 3c, Q5) as permanent tests: every
//! case of `tests/fixtures/saml/cases/` through `saml::Setup`, each with one
//! pinned outcome (stage 3c, Verification Plan). A failure after an upgrade
//! of the `saml` crate is a reason not to take the upgrade.

mod saml_common;

use openseat_auth::saml::{Mapping, Reason, SubjectSource};
use saml_common::*;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

/// What a case must give.
#[derive(Debug, PartialEq, Eq)]
enum Pinned {
    /// Accepted, with this subject and user name.
    Accept(&'static str, &'static str),
    Refuse,
}

fn pinned(case: &str) -> Pinned {
    match case {
        "v01-signed-assertion"
        | "v02-signed-response"
        | "v03-both-signed"
        | "v04-second-certificate"
        | "v05-no-keyinfo"
        | "v06-keyinfo-other-cert"
        | "p05-xinclude" => Pinned::Accept("member-0042", "member"),
        // The full signed text, never the text before the comment.
        "t01-comment-in-nameid" => Pinned::Accept("admin.evil-0042", "member"),
        "t02-comment-in-attribute" => Pinned::Accept("member-0042", "admin.evil"),
        _ => Pinned::Refuse,
    }
}

/// The reasons a case of the set may be refused for: the library's checks.
/// A refusal before the library (size, base64, tracker) or a panic would
/// mean the case did not test the library.
fn library_reason(reason: Reason) -> bool {
    !matches!(
        reason,
        Reason::TooLarge
            | Reason::NotBase64
            | Reason::MetadataExpired
            | Reason::Tracker
            | Reason::Internal
            | Reason::LibraryPanic
    )
}

fn cases() -> Vec<(String, String)> {
    text("cases/cases.tsv")
        .lines()
        .filter(|l| !l.starts_with('#'))
        .map(|l| {
            let mut parts = l.split('\t');
            (
                parts.next().unwrap().to_owned(),
                parts.next().unwrap().to_owned(),
            )
        })
        .collect()
}

#[test]
fn the_fixtures_are_the_research_s() {
    let mut checked = 0;
    for line in text("cases.sha256").lines() {
        let (sum, name) = line.split_once("  ").unwrap();
        let got = Sha256::digest(read(&format!("cases/{name}")));
        let got: String = got.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(got, sum, "{name}");
        checked += 1;
    }
    // The 61 cases; metadata.xml is compared in `saml_metadata.rs`.
    assert_eq!(checked, 61);
    assert_eq!(cases().len(), 61);
}

/// Words of the documents that must never appear in a refusal's text.
const DOCUMENT_WORDS: &[&str] = &[
    "member", "admin", "evil", "other-", "staff", "example", "_a-", "_r-", "_req", "lol", "passwd",
];

#[test]
fn every_case_gives_its_pinned_outcome() {
    let setup = setup(mapping());
    let mut table = BTreeMap::new();
    let mut wrong = Vec::new();
    for (case, _expected) in cases() {
        let got = consume_case(&setup, &case);
        let line = match &got {
            Ok(a) => format!(
                "accept {} {}",
                a.identity.subject,
                a.identity.username.as_deref().unwrap_or("-")
            ),
            Err(r) => format!("refuse {} ({})", r.reason, r.detail),
        };
        table.insert(case.clone(), line);
        match (pinned(&case), got) {
            (Pinned::Accept(subject, username), Ok(a)) => {
                if a.identity.subject != subject
                    || a.identity.username.as_deref() != Some(username)
                    || a.identity.groups != Some(vec!["staff".to_owned()])
                    || a.in_response_to != REQUEST
                    || a.issuer != "https://idp.example.test/metadata"
                {
                    wrong.push(format!("{case}: accepted with {:?}", a.identity));
                }
            }
            (Pinned::Refuse, Err(r)) => {
                if !library_reason(r.reason) {
                    wrong.push(format!("{case}: refused before the library: {r}"));
                }
                let shown = format!("{r} {r:?}");
                for word in DOCUMENT_WORDS {
                    if shown.contains(word) {
                        wrong.push(format!("{case}: the refusal shows `{word}`: {shown}"));
                    }
                }
            }
            (want, got) => wrong.push(format!("{case}: wanted {want:?}, got {got:?}")),
        }
    }
    for (case, line) in &table {
        println!("{case:38} {line}");
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    assert_eq!(table.len(), 61);
}

#[test]
fn a_transient_name_id_is_refused_for_a_name_id_subject_and_accepted_for_an_attribute() {
    let by_name_id = setup(mapping());
    let refused = consume_case(&by_name_id, "h08-transient-nameid").unwrap_err();
    assert_eq!(refused.reason, Reason::NameIdFormat, "{refused}");

    let by_attribute = setup(Mapping {
        subject: SubjectSource::Attribute("username".into()),
        ..mapping()
    });
    let accepted = consume_case(&by_attribute, "h08-transient-nameid").unwrap();
    assert_eq!(accepted.identity.subject, "member");
}

#[test]
fn the_cases_hold_with_the_subject_in_an_attribute() {
    // The same set with the subject in an attribute: no name-id format is
    // asked for, so only h08 changes.
    let setup = setup(Mapping {
        subject: SubjectSource::Attribute("username".into()),
        ..mapping()
    });
    for (case, _) in cases() {
        let got = consume_case(&setup, &case);
        let accept = case == "h08-transient-nameid" || matches!(pinned(&case), Pinned::Accept(..));
        assert_eq!(got.is_ok(), accept, "{case}: {got:?}");
    }
}
