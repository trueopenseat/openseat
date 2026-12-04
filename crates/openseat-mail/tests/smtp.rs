//! Sending against a stand-in server: plain text, STARTTLS and TLS from
//! the first byte; refusals, a silent server, a dropped connection, no
//! STARTTLS offered, and a certificate for another name.

mod support;

use openseat_mail::Smtp;
use openseat_types::config::{EmailConfig, MailEncryption};
use openseat_types::mail::{Address, MailMessage};
use std::time::Duration;
use support::standin::{Behaviour, Mode, StandIn};

const PASSWORD: &str = "pw-7c1e9b";

fn config(port: u16, encryption: MailEncryption, sign_in: bool) -> EmailConfig {
    EmailConfig {
        host: Some("127.0.0.1".into()),
        port: Some(port),
        encryption,
        ca_file: None,
        username: sign_in.then(|| "hub".to_owned()),
        password_file: None,
        from: Some("Open Seat Hub <hub@example.com>".into()),
        allowed_domains: vec![],
        verified_addresses_only: false,
    }
}

fn smtp(standin: &StandIn, encryption: MailEncryption, sign_in: bool) -> Smtp {
    let ca = (encryption != MailEncryption::None).then_some(standin.ca_pem.as_bytes());
    Smtp::from_config(
        &config(standin.port, encryption, sign_in),
        "hub.example.com",
        ca,
        sign_in.then(|| PASSWORD.to_owned()),
    )
    .unwrap()
    .with_timeout(Duration::from_secs(2))
}

fn mail(to: &str) -> MailMessage {
    MailMessage {
        to: Address::parse(to).unwrap(),
        subject: "[hub.example.com] report: run succeeded".into(),
        body: "Space:    report\n.\n..hidden\nOpen: https://report.example.com/\n".into(),
    }
}

#[tokio::test]
async fn plain_text_delivers_one_mail_with_the_hub_s_headers() {
    let standin = StandIn::start(Mode::Plain).await;
    let sender = smtp(&standin, MailEncryption::None, false);
    let answer = sender.deliver(&mail("bob@example.com")).await.unwrap();
    assert!(answer.starts_with("250"), "{answer}");
    let mails = standin.mails();
    assert_eq!(mails.len(), 1);
    let got = &mails[0];
    assert_eq!(got.from, "hub@example.com");
    assert_eq!(got.to, ["bob@example.com"]);
    assert_eq!(
        got.header("From").unwrap(),
        "\"Open Seat Hub\" <hub@example.com>"
    );
    assert_eq!(got.header("To").unwrap(), "bob@example.com");
    assert_eq!(
        got.header("Subject").unwrap(),
        "[hub.example.com] report: run succeeded"
    );
    assert_eq!(got.header("Auto-Submitted").unwrap(), "auto-generated");
    assert!(got.header("Date").is_some());
    let id = got.header("Message-ID").unwrap();
    assert!(
        id.starts_with('<') && id.ends_with("@hub.example.com>"),
        "{id}"
    );
    // Lines of a single dot travel whole.
    assert_eq!(
        got.body().trim_end(),
        "Space:    report\n.\n..hidden\nOpen: https://report.example.com/"
    );
    assert!(standin.commands()[0].eq_ignore_ascii_case("EHLO hub.example.com"));
}

#[tokio::test]
async fn starttls_and_tls_from_the_first_byte_check_the_certificate_and_sign_in() {
    for (mode, encryption) in [
        (Mode::StartTls, MailEncryption::Starttls),
        (Mode::Tls, MailEncryption::Tls),
    ] {
        let standin = StandIn::start(mode).await;
        let sender = smtp(&standin, encryption, true);
        sender.deliver(&mail("bob@example.com")).await.unwrap();
        assert_eq!(standin.mails().len(), 1, "{mode:?}");
        let commands = standin.commands();
        let auth = commands.iter().position(|c| c.starts_with("AUTH")).unwrap();
        if mode == Mode::StartTls {
            let tls = commands.iter().position(|c| c == "STARTTLS").unwrap();
            assert!(tls < auth, "signed in before STARTTLS: {commands:?}");
        }
        // The sender shows no password.
        assert!(!format!("{sender:?}").contains(PASSWORD));
    }
}

#[tokio::test]
async fn no_mail_without_starttls_or_with_a_certificate_for_another_name() {
    // STARTTLS required, not offered: nothing is sent, not even the
    // credentials.
    let standin = StandIn::start(Mode::Plain).await;
    let error = smtp(&standin, MailEncryption::Starttls, true)
        .deliver(&mail("bob@example.com"))
        .await
        .unwrap_err();
    assert!(error.server && !error.for_good, "{error:?}");
    assert!(error.message.contains("STARTTLS"), "{error:?}");
    assert!(
        !standin
            .commands()
            .iter()
            .any(|c| c.starts_with("AUTH") || c.starts_with("MAIL"))
    );

    // A certificate of the trusted CA, for another name.
    for mode in [Mode::StartTls, Mode::Tls] {
        let standin = StandIn::start_named(mode, "mail.example.org").await;
        let encryption = if mode == Mode::Tls {
            MailEncryption::Tls
        } else {
            MailEncryption::Starttls
        };
        let error = smtp(&standin, encryption, true)
            .deliver(&mail("bob@example.com"))
            .await
            .unwrap_err();
        assert!(error.server && !error.for_good, "{error:?}");
        assert!(
            error.message.to_ascii_lowercase().contains("certificate"),
            "{error:?}"
        );
        assert!(standin.mails().is_empty());
        assert!(!standin.commands().iter().any(|c| c.starts_with("AUTH")));
    }

    // A certificate of a CA that is not trusted.
    let standin = StandIn::start(Mode::Tls).await;
    let sender = Smtp::from_config(
        &config(standin.port, MailEncryption::Tls, false),
        "hub.example.com",
        Some(standin.other_ca_pem.as_bytes()),
        None,
    )
    .unwrap();
    let error = sender.deliver(&mail("bob@example.com")).await.unwrap_err();
    assert!(error.server, "{error:?}");
    assert!(standin.mails().is_empty());
}

#[tokio::test]
async fn refusals_for_now_and_for_good() {
    let standin = StandIn::start(Mode::Plain).await;
    let sender = smtp(&standin, MailEncryption::None, false);
    for (to, for_good) in [
        ("later@example.com", false),
        ("never@example.com", true),
        ("datalater@example.com", false),
        ("datanever@example.com", true),
    ] {
        let error = sender.deliver(&mail(to)).await.unwrap_err();
        assert_eq!(error.for_good, for_good, "{to}: {error:?}");
        assert!(!error.server, "{to}: {error:?}");
    }
    assert!(standin.mails().is_empty());
    // Each mail had a connection of its own, one after the other.
    assert_eq!(standin.connections(), 4);
}

#[tokio::test]
async fn a_refused_sign_in_is_for_now_and_names_no_password() {
    let standin = StandIn::start(Mode::Plain).await;
    standin.set(Behaviour::RefuseSignIn);
    let error = smtp(&standin, MailEncryption::None, true)
        .deliver(&mail("bob@example.com"))
        .await
        .unwrap_err();
    assert!(error.server && !error.for_good, "{error:?}");
    assert!(error.message.contains("535"), "{error:?}");
    assert!(!error.message.contains(PASSWORD));
    assert!(!standin.commands().iter().any(|c| c.starts_with("MAIL")));
}

#[tokio::test]
async fn a_silent_server_and_a_dropped_connection_are_for_now() {
    let standin = StandIn::start(Mode::Plain).await;
    standin.set(Behaviour::Silent);
    let sender = smtp(&standin, MailEncryption::None, false);
    let started = std::time::Instant::now();
    let error = sender.deliver(&mail("bob@example.com")).await.unwrap_err();
    assert!(error.server && !error.for_good, "{error:?}");
    assert!(started.elapsed() < Duration::from_secs(10));

    standin.set(Behaviour::Drop);
    let error = sender.deliver(&mail("bob@example.com")).await.unwrap_err();
    assert!(error.server && !error.for_good, "{error:?}");

    standin.set(Behaviour::DropInData);
    let error = sender.deliver(&mail("bob@example.com")).await.unwrap_err();
    assert!(!error.for_good, "{error:?}");
    assert!(standin.mails().is_empty());

    // Nothing listening at all.
    let port = standin.port;
    drop(standin);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let sender = Smtp::from_config(
        &config(port, MailEncryption::None, false),
        "hub.example.com",
        None,
        None,
    )
    .unwrap();
    let error = sender.deliver(&mail("bob@example.com")).await.unwrap_err();
    assert!(error.server && !error.for_good, "{error:?}");
}

#[tokio::test]
async fn a_subject_cannot_add_a_header_or_a_recipient() {
    let standin = StandIn::start(Mode::Plain).await;
    let sender = smtp(&standin, MailEncryption::None, false);
    let mut message = mail("bob@example.com");
    message.subject = "report\r\nBcc: x@evil.example\r\n\r\nbody".into();
    sender.deliver(&message).await.unwrap();
    let mails = standin.mails();
    assert_eq!(mails[0].to, ["bob@example.com"]);
    assert!(mails[0].header("Bcc").is_none());
    assert!(
        !standin
            .commands()
            .iter()
            .any(|c| c.to_ascii_lowercase().contains("evil.example"))
    );
}

#[test]
fn settings_that_cannot_work_are_refused() {
    let email = config(25, MailEncryption::Tls, false);
    assert!(Smtp::from_config(&email, "hub.example.com", Some(b"no pem here"), None).is_err());
    let mut email = config(25, MailEncryption::None, true);
    assert!(Smtp::from_config(&email, "hub.example.com", None, None).is_err());
    email.username = None;
    email.from = None;
    assert!(Smtp::from_config(&email, "hub.example.com", None, None).is_err());
}
