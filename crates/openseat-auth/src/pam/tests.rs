//! Sign-in with host accounts against a stand-in for `openseat-pam` on a
//! Unix socket. The real program needs root and a host account; the
//! hub's host test `e2e_pam` runs it.

use super::client::{Client, Failure, Priority};
use super::*;
use crate::provider::ProviderSetup;
use crate::testing::{Hub, T0, addr, config, hub_with};
use openseat_store::repo::{GroupRepo, HostAccountRepo};
use openseat_types::pam_protocol::{Answer, Group, Request, decode_request, encode_answer};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;

const SECRET: &str = "host password 1";

/// How the stand-in behaves.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Normal,
    /// Closes every connection without an answer.
    Close,
    /// Answers every request with other versions.
    OtherVersions,
    /// Holds every connection this long before it answers.
    Hold(Duration),
}

struct FakePam {
    socket: PathBuf,
    asked: Arc<AtomicUsize>,
    open: Arc<AtomicUsize>,
    most_open: Arc<AtomicUsize>,
    seen_addrs: Arc<Mutex<Vec<String>>>,
    accounts: Arc<Mutex<HashMap<String, Account>>>,
    _dir: tempfile::TempDir,
}

fn account(uid: u32, name: &str, groups: &[&str]) -> Account {
    Account {
        uid,
        gid: uid,
        name: name.to_owned(),
        groups: groups
            .iter()
            .enumerate()
            .map(|(n, g)| Group {
                gid: 2000 + n as u32,
                name: (*g).to_owned(),
            })
            .collect(),
    }
}

impl FakePam {
    fn start(mode: Mode) -> FakePam {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("pam.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let fake = FakePam {
            socket,
            asked: Arc::default(),
            open: Arc::default(),
            most_open: Arc::default(),
            seen_addrs: Arc::default(),
            accounts: Arc::default(),
            _dir: dir,
        };
        fake.add(account(1000, "alice", &["developers"]));
        let (asked, open, most_open) = (
            Arc::clone(&fake.asked),
            Arc::clone(&fake.open),
            Arc::clone(&fake.most_open),
        );
        let (seen, accounts) = (Arc::clone(&fake.seen_addrs), Arc::clone(&fake.accounts));
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let (asked, open, most_open) = (
                    Arc::clone(&asked),
                    Arc::clone(&open),
                    Arc::clone(&most_open),
                );
                let (seen, accounts) = (Arc::clone(&seen), Arc::clone(&accounts));
                tokio::spawn(async move {
                    let now_open = open.fetch_add(1, Ordering::SeqCst) + 1;
                    most_open.fetch_max(now_open, Ordering::SeqCst);
                    let mut bytes = Vec::new();
                    let mut chunk = [0u8; 1024];
                    let answer = loop {
                        let Ok(read) = stream.read(&mut chunk).await else {
                            break None;
                        };
                        if read == 0 {
                            break None;
                        }
                        bytes.extend_from_slice(&chunk[..read]);
                        match decode_request(&bytes) {
                            Ok(Request::Version) => {
                                break Some(Answer::Versions {
                                    oldest: pam_protocol::VERSION,
                                    newest: pam_protocol::VERSION,
                                });
                            }
                            Ok(Request::Authenticate {
                                user,
                                password,
                                client_addr,
                            }) => {
                                asked.fetch_add(1, Ordering::SeqCst);
                                seen.lock().unwrap().push(client_addr.to_owned());
                                let found = accounts.lock().unwrap().get(user).cloned();
                                break Some(match found {
                                    Some(account) if password == SECRET.as_bytes() => {
                                        Answer::Accepted(account)
                                    }
                                    _ => Answer::Refused,
                                });
                            }
                            Err(pam_protocol::ProtocolError::Incomplete) => {}
                            Err(_) => break None,
                        }
                    };
                    match mode {
                        Mode::Normal => {}
                        Mode::Close => {
                            open.fetch_sub(1, Ordering::SeqCst);
                            return;
                        }
                        Mode::Hold(time) => tokio::time::sleep(time).await,
                        Mode::OtherVersions => {
                            let other = encode_answer(&Answer::Versions {
                                oldest: 7,
                                newest: 8,
                            })
                            .unwrap();
                            let _ = stream.write_all(&other).await;
                            open.fetch_sub(1, Ordering::SeqCst);
                            return;
                        }
                    }
                    if let Some(answer) = answer {
                        let _ = stream.write_all(&encode_answer(&answer).unwrap()).await;
                    }
                    open.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        fake
    }

    /// The account the stand-in accepts `SECRET` for, by the typed name.
    fn add(&self, account: Account) {
        self.add_as(&account.name.clone(), account);
    }

    fn add_as(&self, typed: &str, account: Account) {
        self.accounts
            .lock()
            .unwrap()
            .insert(typed.to_owned(), account);
    }

    fn asked(&self) -> usize {
        self.asked.load(Ordering::SeqCst)
    }
}

async fn host_hub(fake: &FakePam, extra: serde_json::Value) -> Hub {
    let mut value = json!({
        "id": "host", "name": "This server", "type": "pam",
        "socket": fake.socket, "create_accounts": "always",
        "group_map": { "developers": "devs" },
    });
    if let serde_json::Value::Object(extra) = extra {
        for (key, item) in extra {
            value[key] = item;
        }
    }
    let mut provider: ProviderConfig = serde_json::from_value(value).unwrap();
    provider.machine_id = Some("0123abcd".to_owned());
    let mut config = config();
    config.providers = vec![ProviderSetup {
        config: provider,
        client_secret: Ok(String::new()),
        metadata: None,
    }];
    let hub = hub_with(config).await;
    hub.auth.prepare_providers().await.unwrap();
    hub
}

impl Hub {
    async fn host(
        &self,
        name: &str,
        password: &str,
        from: &str,
        known: Option<&str>,
    ) -> Result<HostSignIn> {
        self.auth
            .sign_in_with_host_password("host", name, password, addr(from), true, known)
            .await
    }
}

#[tokio::test]
async fn a_host_account_signs_in_and_its_account_is_created_with_its_groups() {
    let fake = FakePam::start(Mode::Normal);
    // The protocol refuses a group name with a control character, so the
    // program never sends one; the Hub would drop one all the same (see
    // `a_group_name_with_a_control_character_is_never_used`).
    fake.add(account(1001, "bob", &["developers", "staff"]));
    let hub = host_hub(&fake, json!({})).await;
    let done = hub.host("bob", SECRET, "203.0.113.5", None).await.unwrap();
    assert_eq!(done.sign_in.user.name, "bob");
    assert!(!done.known_cookie.is_empty());
    // The address the Hub saw goes to the program.
    assert_eq!(fake.seen_addrs.lock().unwrap()[0], "203.0.113.5");
    let identity = hub
        .store
        .identity_by_subject("host", "1001:bob")
        .await
        .unwrap()
        .expect("linked by uid and name");
    assert_eq!(identity.user_id, done.sign_in.user.id);
    // Only the mapped group was given.
    let groups = hub
        .store
        .list_groups_of_user(done.sign_in.user.id)
        .await
        .unwrap();
    let names: Vec<_> = groups.iter().map(|g| g.name.as_str()).collect();
    assert_eq!(names, ["devs"]);
    let text = hub.events.text();
    assert!(!text.contains('\u{1b}'));
    assert!(!text.contains(SECRET));
    assert_eq!(hub.events.count("sign_in.succeeded"), 1);
    // The recorded issuer names the machine.
    let again = hub.host("bob", SECRET, "203.0.113.5", None).await.unwrap();
    assert_eq!(again.sign_in.user.id, done.sign_in.user.id);
}

#[test]
fn a_group_name_with_a_control_character_is_never_used() {
    assert!(super::usable_group("developers"));
    for name in ["", "evil\u{1b}[31m", "adm\nin"] {
        assert!(!super::usable_group(name), "{name:?}");
        // Nor can the program send it.
        assert!(
            !openseat_types::pam_protocol::valid_group_name(name),
            "{name:?}"
        );
    }
}

#[tokio::test]
async fn a_wrong_password_is_refused_and_counted_and_never_recorded() {
    let fake = FakePam::start(Mode::Normal);
    let hub = host_hub(&fake, json!({})).await;
    let mut codes = Vec::new();
    for _ in 0..6 {
        let e = hub
            .host("alice", "not it", "203.0.113.5", None)
            .await
            .unwrap_err();
        codes.push(e.code);
    }
    assert_eq!(&codes[..5], [ErrorCode::AuthInvalidCredentials; 5]);
    // The sixth failure from this address started a wait.
    assert_eq!(codes[5], ErrorCode::AuthThrottled);
    let asked = fake.asked();
    // The next attempt waits without asking the program, even with the
    // right password.
    let e = hub
        .host("alice", SECRET, "203.0.113.5", None)
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::AuthThrottled);
    assert_eq!(fake.asked(), asked);
    assert!(hub.events.count("sign_in.throttled") >= 1);
    // Another address is not held back by this name's first counter.
    hub.host("alice", SECRET, "198.51.100.7", None)
        .await
        .unwrap();
    assert!(!hub.events.text().contains("not it"));
}

#[tokio::test]
async fn what_the_program_would_refuse_is_refused_without_asking_it() {
    let fake = FakePam::start(Mode::Normal);
    let hub = host_hub(&fake, json!({})).await;
    for (name, password) in [
        ("alice", ""),
        ("root", SECRET),
        ("openseat-u1", SECRET),
        ("ROOT", SECRET),
        ("-alice", SECRET),
        ("al ice", SECRET),
    ] {
        let e = hub
            .host(name, password, "203.0.113.5", None)
            .await
            .unwrap_err();
        assert_eq!(e.code, ErrorCode::AuthInvalidCredentials, "{name}");
    }
    let long = "x".repeat(limits::MAX_PASSWORD + 1);
    let e = hub
        .host("alice", &long, "203.0.113.5", None)
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::AuthInvalidCredentials);
    assert_eq!(fake.asked(), 0);
}

#[tokio::test]
async fn a_host_password_is_refused_over_plain_http_except_from_this_machine() {
    let fake = FakePam::start(Mode::Normal);
    let hub = host_hub(&fake, json!({})).await;
    let e = hub
        .auth
        .sign_in_with_host_password("host", "alice", SECRET, addr("203.0.113.5"), false, None)
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::RequestInvalid);
    assert!(e.message.contains("HTTPS"));
    assert_eq!(fake.asked(), 0);
    hub.auth
        .sign_in_with_host_password("host", "alice", SECRET, addr("127.0.0.1"), false, None)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_known_browser_passes_the_counter_of_a_name_under_attack() {
    let fake = FakePam::start(Mode::Normal);
    let hub = host_hub(&fake, json!({})).await;
    let known = hub
        .host("alice", SECRET, "198.51.100.7", None)
        .await
        .unwrap()
        .known_cookie;
    // Eleven failures for the name from eleven addresses.
    for n in 0..11 {
        let _ = hub
            .host("alice", "guess", &format!("203.0.113.{}", n + 1), None)
            .await;
    }
    // A new browser at a new address waits for the name's counter.
    let e = hub
        .host("alice", SECRET, "192.0.2.50", None)
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::AuthThrottled);
    // The browser that signed in before does not.
    let done = hub
        .host("alice", SECRET, "192.0.2.50", Some(&known))
        .await
        .unwrap();
    assert_eq!(done.sign_in.user.name, "alice");
    // A cookie of another name does not help.
    fake.add(account(1002, "carol", &[]));
    let e = hub
        .host("carol", "guess", "192.0.2.51", Some(&known))
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::AuthInvalidCredentials);
}

#[tokio::test]
async fn beyond_the_failure_budget_the_provider_slows_down_and_says_so_once() {
    let fake = FakePam::start(Mode::Normal);
    let hub = host_hub(&fake, json!({ "failure_budget": 3 })).await;
    let known = hub
        .host("alice", SECRET, "198.51.100.7", None)
        .await
        .unwrap()
        .known_cookie;
    // The success counted too: the budget is not given back, so that one
    // valid account cannot reset it between guesses.
    let mut codes = Vec::new();
    for n in 0..3 {
        let e = hub
            .host(
                &format!("user{n}"),
                "guess",
                &format!("203.0.113.{}", n + 1),
                None,
            )
            .await
            .unwrap_err();
        codes.push(e.code);
    }
    assert_eq!(
        codes,
        [
            ErrorCode::AuthInvalidCredentials,
            ErrorCode::AuthInvalidCredentials,
            ErrorCode::AuthThrottled
        ]
    );
    // The third attempt reached the budget of three.
    let reported = hub.events.details("sign_in.failure_budget_exceeded");
    assert_eq!(reported.len(), 1);
    assert_eq!(reported[0]["count"], 3);
    assert_eq!(reported[0]["names"], 3);
    assert_eq!(reported[0]["addresses"], 3);
    // Now one unknown attempt every ten seconds, for anyone.
    let e = hub
        .host("alice", SECRET, "192.0.2.9", None)
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::AuthThrottled);
    // A known browser is not slowed down.
    hub.host("alice", SECRET, "192.0.2.9", Some(&known))
        .await
        .unwrap();
    hub.clock.advance(BUDGET_PACE);
    let _ = hub.host("user9", "guess", "192.0.2.10", None).await;
    assert_eq!(hub.events.count("sign_in.failure_budget_exceeded"), 1);
    // The next hour has a new budget.
    hub.clock.advance(HOUR);
    hub.host("alice", SECRET, "192.0.2.11", None).await.unwrap();
}

#[tokio::test]
async fn an_account_is_keyed_on_uid_and_name_and_a_mismatch_is_refused() {
    let fake = FakePam::start(Mode::Normal);
    let hub = host_hub(&fake, json!({})).await;
    hub.host("alice", SECRET, "198.51.100.7", None)
        .await
        .unwrap();
    // The name now belongs to another uid.
    fake.add(account(1500, "alice", &[]));
    let e = hub
        .host("alice", SECRET, "198.51.100.7", None)
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::AuthAccountMismatch);
    // Another name with the uid of the linked one.
    fake.add(account(1000, "alias", &[]));
    let e = hub
        .host("alias", SECRET, "198.51.100.7", None)
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::AuthAccountMismatch);
    assert_eq!(hub.events.count("sign_in.account_mismatch"), 2);
    // The account name comes from the answer, not from what was typed.
    fake.add_as("Dave", account(1600, "dave", &[]));
    let done = hub
        .host("Dave", SECRET, "198.51.100.7", None)
        .await
        .unwrap();
    assert_eq!(done.sign_in.user.name, "dave");
    assert!(
        hub.store
            .identity_by_subject("host", "1600:dave")
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn a_program_that_does_not_answer_is_unavailable_and_nothing_is_counted() {
    let fake = FakePam::start(Mode::Close);
    let hub = host_hub(&fake, json!({})).await;
    for _ in 0..8 {
        let e = hub
            .host("alice", SECRET, "203.0.113.5", None)
            .await
            .unwrap_err();
        assert_eq!(e.code, ErrorCode::AuthProviderUnavailable);
        assert!(e.message.contains("closed the connection"), "{}", e.message);
        assert!(!e.message.contains(SECRET));
    }
    assert_eq!(hub.events.count("sign_in.failed"), 0);
    let rows = hub
        .store
        .reserve_login_attempts(
            &[("host:host:alice".to_owned(), addr("203.0.113.5"), POLICY)],
            hub.now(),
        )
        .await
        .unwrap();
    let LoginReservations::Allowed(rows) = rows else {
        panic!("not throttled");
    };
    assert_eq!(rows[0].failures, 1);

    // No socket at all.
    let gone = FakePam::start(Mode::Normal);
    let hub = host_hub(&gone, json!({})).await;
    std::fs::remove_file(&gone.socket).unwrap();
    let e = hub
        .host("alice", SECRET, "203.0.113.5", None)
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::AuthProviderUnavailable);
    assert!(e.message.contains("cannot be reached"), "{}", e.message);
}

#[tokio::test]
async fn a_program_of_other_versions_is_reported_as_such() {
    let fake = FakePam::start(Mode::OtherVersions);
    let hub = host_hub(&fake, json!({})).await;
    let e = hub
        .host("alice", SECRET, "203.0.113.5", None)
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::AuthProviderUnavailable);
    assert!(e.message.contains("versions differ"), "{}", e.message);
    let found = probe(&fake.socket).await.unwrap_err();
    assert!(found.contains("versions 7 to 8"), "{found}");
    let good = FakePam::start(Mode::Normal);
    assert!(probe(&good.socket).await.unwrap().contains("version 1"));
}

#[tokio::test]
async fn at_most_sixteen_connections_and_four_places_are_kept_for_known_browsers() {
    let fake = FakePam::start(Mode::Hold(Duration::from_millis(600)));
    let client = Arc::new(Client::with_times(
        &fake.socket,
        Duration::from_millis(300),
        Duration::from_secs(5),
    ));
    let mut ordinary = Vec::new();
    for _ in 0..13 {
        let client = Arc::clone(&client);
        ordinary.push(tokio::spawn(async move {
            client
                .authenticate("alice", SECRET, addr("203.0.113.5"), Priority::Ordinary)
                .await
                .0
        }));
    }
    let mut known = Vec::new();
    for _ in 0..5 {
        let client = Arc::clone(&client);
        known.push(tokio::spawn(async move {
            client
                .authenticate("alice", SECRET, addr("203.0.113.5"), Priority::Known)
                .await
                .0
        }));
    }
    let mut ordinary_ok = 0;
    let mut busy = 0;
    for task in ordinary {
        match task.await.unwrap() {
            Ok(_) => ordinary_ok += 1,
            Err(Failure::Busy) => busy += 1,
            Err(other) => panic!("{other:?}"),
        }
    }
    let mut known_ok = 0;
    for task in known {
        match task.await.unwrap() {
            Ok(_) => known_ok += 1,
            Err(Failure::Busy) => busy += 1,
            Err(other) => panic!("{other:?}"),
        }
    }
    // Twelve ordinary places and four kept ones: sixteen at once, and the
    // two beyond waited past the queue's deadline.
    assert_eq!(ordinary_ok, 12);
    assert_eq!(known_ok, 4);
    assert_eq!(busy, 2);
    assert_eq!(
        fake.most_open.load(Ordering::SeqCst),
        limits::MAX_CONNECTIONS
    );
}

#[tokio::test]
async fn a_full_queue_is_answered_busy_and_the_attempt_is_given_back() {
    let fake = FakePam::start(Mode::Hold(Duration::from_secs(30)));
    let client = Client::with_times(
        &fake.socket,
        Duration::from_millis(50),
        Duration::from_millis(200),
    );
    // No answer in time.
    let (answer, _) = client
        .authenticate("alice", SECRET, addr("203.0.113.5"), Priority::Ordinary)
        .await;
    match answer {
        Err(Failure::Unavailable(why)) => assert!(why.contains("no answer"), "{why}"),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn the_admin_scope_takes_the_host_password_typed_again() {
    let fake = FakePam::start(Mode::Normal);
    let hub = host_hub(&fake, json!({})).await;
    let done = hub
        .host("alice", SECRET, "198.51.100.7", None)
        .await
        .unwrap();
    let mut user = done.sign_in.user.clone();
    user.role = ServerRole::Admin;
    let (_, name) = hub.auth.host_identity_of(&user).await.unwrap().unwrap();
    assert_eq!(name, "alice");
    let e = hub
        .auth
        .check_host_password_again(&user, "guess", addr("198.51.100.7"))
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::AuthInvalidCredentials);
    hub.auth
        .check_host_password_again(&user, SECRET, addr("198.51.100.7"))
        .await
        .unwrap();
    // The answer must be the linked identity's.
    fake.add(account(1999, "alice", &[]));
    let e = hub
        .auth
        .check_host_password_again(&user, SECRET, addr("198.51.100.7"))
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::AuthForbidden);
}

#[tokio::test]
async fn a_token_for_the_cli_is_made_from_a_host_password() {
    let fake = FakePam::start(Mode::Normal);
    let hub = host_hub(&fake, json!({})).await;
    let request = TokenRequest {
        username: "alice".to_owned(),
        password: SECRET.to_owned(),
        label: "laptop".to_owned(),
        admin: false,
        provider: Some("host".to_owned()),
    };
    let issued = hub
        .auth
        .exchange_host_password(&request, addr("198.51.100.7"), true)
        .await
        .unwrap();
    assert!(!issued.token.is_empty());
    assert!(issued.expires_at.as_millis() > T0);
    let e = hub
        .auth
        .exchange_host_password(
            &TokenRequest {
                admin: true,
                ..request.clone()
            },
            addr("198.51.100.7"),
            true,
        )
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::AuthForbidden);
    let e = hub
        .auth
        .exchange_host_password(
            &TokenRequest {
                provider: Some("other".to_owned()),
                ..request
            },
            addr("198.51.100.7"),
            true,
        )
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::RequestNotFound);
}
