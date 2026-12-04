use super::*;

fn code(text: &str) -> ErrorCode {
    Address::parse(text).unwrap_err().code
}

#[test]
fn a_plain_address_is_accepted_with_its_domain_in_lower_case() {
    let a = Address::parse("Finance.Team+q4@Example.COM").unwrap();
    assert_eq!(a.as_str(), "Finance.Team+q4@example.com");
    assert_eq!(a.domain(), "example.com");
    assert_eq!(a.local(), "Finance.Team+q4");
    assert_eq!(a.key(), "finance.team+q4@example.com");
    for ok in ["a@b", "x_y.z-1@mail.example.co.uk", "1@2.example"] {
        Address::parse(ok).unwrap_or_else(|e| panic!("{ok}: {e}"));
    }
}

#[test]
fn anything_but_one_plain_address_is_invalid() {
    for bad in [
        "",
        "no-at.example.com",
        "a@b@example.com",
        "Finance <finance@example.com>",
        "\"finance\"@example.com",
        "finance@example.com\r\nBcc: x@evil.example",
        "finance@example.com\nBcc: x@evil.example",
        "fin ance@example.com",
        "finance(comment)@example.com",
        "finance@[127.0.0.1]",
        "finance@example.com,other@example.com",
        "finance@example.com>",
        "<finance@example.com>",
        "finance@-example.com",
        "finance@example..com",
        "finance@",
        "@example.com",
        ".finance@example.com",
        "fin..ance@example.com",
        "finance.@example.com",
        "fïnance@example.com",
        "finance@exämple.com",
        "finance@example.com\0",
        // Relayed on by some servers to the address before `%` or after
        // `!`.
        "finance%other.example@example.com",
        "other.example!finance@example.com",
        "%@example.com",
        "!@example.com",
    ] {
        assert_eq!(code(bad), ErrorCode::MailInvalid, "{bad:?}");
    }
    let long = format!("{}@example.com", "a".repeat(65));
    assert_eq!(code(&long), ErrorCode::MailInvalid);
}

#[test]
fn a_message_about_an_invalid_address_shows_no_line_break() {
    let e = Address::parse("x@example.com\r\nBcc: y@evil.example").unwrap_err();
    assert!(!e.message.contains('\n') && !e.message.contains('\r'));
}

#[test]
fn an_account_s_address_is_the_same_whatever_the_case_of_its_letters() {
    let listed = Address::parse("Finance.Team@Example.COM").unwrap();
    assert!(listed.same_as("finance.team@example.com"));
    assert!(listed.same_as("FINANCE.TEAM@EXAMPLE.COM"));
    assert!(!listed.same_as("finance.team@example.com.evil"));
    assert!(!listed.same_as("finance.team2@example.com"));
    assert!(!listed.same_as(" finance.team@example.com"));
}

#[test]
fn only_the_exact_domain_is_allowed() {
    let allowed = vec!["example.com".to_owned()];
    assert!(
        Address::parse("a@example.com")
            .unwrap()
            .in_domains(&allowed)
    );
    assert!(
        Address::parse("a@EXAMPLE.com")
            .unwrap()
            .in_domains(&allowed)
    );
    assert!(
        !Address::parse("a@sub.example.com")
            .unwrap()
            .in_domains(&allowed)
    );
    assert!(
        !Address::parse("a@example.com.evil")
            .unwrap()
            .in_domains(&allowed)
    );
    assert!(!Address::parse("a@notexample.com").unwrap().in_domains(&[]));
}

#[test]
fn entries_are_roles_or_addresses() {
    assert_eq!(Entry::parse("owner").unwrap(), Entry::Role(MailRole::Owner));
    assert_eq!(
        Entry::parse("collaborators").unwrap(),
        Entry::Role(MailRole::Collaborators)
    );
    assert_eq!(
        Entry::parse("viewers").unwrap(),
        Entry::Role(MailRole::Viewers)
    );
    // A role is written in lower case; anything else must be an address.
    assert_eq!(
        Entry::parse("Owner").unwrap_err().code,
        ErrorCode::MailInvalid
    );
    assert_eq!(
        Entry::parse("everyone").unwrap_err().code,
        ErrorCode::MailInvalid
    );
    let ranks: Vec<u8> = ["viewers", "x@example.com", "collaborators", "owner"]
        .iter()
        .map(|t| Entry::parse(t).unwrap().rank())
        .collect();
    assert_eq!(ranks, [3, 2, 1, 0]);
}

#[test]
fn a_list_is_checked_against_the_allowed_domains_and_its_length() {
    let allowed = vec!["example.com".to_owned()];
    let list: Vec<String> = [
        "viewers",
        "finance@example.com",
        "viewers",
        "FINANCE@example.com",
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect();
    let entries = check_list("on_success", &list, &allowed).unwrap();
    assert_eq!(entries.len(), 2, "{entries:?}");

    for (bad, expected) in [
        ("x@other.example", ErrorCode::MailRecipientNotAllowed),
        ("x@sub.example.com", ErrorCode::MailRecipientNotAllowed),
        ("x\n@example.com", ErrorCode::MailInvalid),
        ("X <x@example.com>", ErrorCode::MailInvalid),
        ("\"x\"@example.com", ErrorCode::MailInvalid),
        ("x@y@example.com", ErrorCode::MailInvalid),
    ] {
        let e = check_list("on_success", &[bad.to_owned()], &allowed).unwrap_err();
        assert_eq!(e.code, expected, "{bad:?}");
    }

    let twenty: Vec<String> = (0..20).map(|i| format!("p{i}@example.com")).collect();
    check_list("on_failure", &twenty, &allowed).unwrap();
    let mut more = twenty;
    more.push("p20@example.com".to_owned());
    more.push("owner".to_owned());
    let e = check_list("on_failure", &more, &allowed).unwrap_err();
    assert_eq!(e.code, ErrorCode::MailInvalid);
    assert!(e.message.contains("21"), "{}", e.message);
}

#[test]
fn allowed_domains_are_domain_names_in_lower_case() {
    assert!(is_allowed_domain("example.com"));
    assert!(!is_allowed_domain("Example.com"));
    assert!(!is_allowed_domain("*.example.com"));
    assert!(!is_allowed_domain("@example.com"));
    assert!(!is_allowed_domain(""));
}

#[test]
fn a_title_becomes_one_short_line() {
    assert_eq!(
        clean_title("Sales\r\nBcc: x@evil.example"),
        "Sales Bcc: x@evil.example"
    );
    assert_eq!(clean_title("a\u{2028}b\u{202e}c\td\u{7}e"), "a b c d e");
    let long = "é".repeat(300);
    assert_eq!(clean_title(&long).chars().count(), TITLE_CHARS);
    assert_eq!(clean_title("  \n "), "");
}

#[test]
fn a_sender_is_an_address_with_or_without_a_name() {
    assert_eq!(
        parse_sender("hub@example.com").unwrap(),
        (None, Address::parse("hub@example.com").unwrap())
    );
    assert_eq!(
        parse_sender("Open Seat Hub <hub@example.com>").unwrap(),
        (
            Some("Open Seat Hub".to_owned()),
            Address::parse("hub@example.com").unwrap()
        )
    );
    for bad in [
        "Hub <hub@example.com",
        "\"Hub\" <hub@example.com>",
        "Hub\r\nBcc: x <hub@example.com>",
        "Hub <hub@example.com> x",
        "Hub <<hub@example.com>>",
    ] {
        assert!(parse_sender(bad).is_err(), "{bad:?}");
    }
}
