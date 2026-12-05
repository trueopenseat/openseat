//! Sign-in with host accounts for real (stage 3c, piece 3c.2-B): the
//! `openseat-hub` binary, running as `openseat`, against the real
//! `openseat-pam` behind its packaged units and the host's real PAM, with
//! the test accounts of `tests/e2e/host/pam-accounts.sh`. The real CLI
//! signs in with `--password --provider`.
//!
//! Host tests. `scripts/host-tests.sh` sets up the program, its socket in
//! `OPENSEAT_PAM_HOST_SOCKET` and the accounts, whose password it makes at
//! random for each run and gives in `OPENSEAT_PAM_TEST_PASSWORD`, and runs
//! this program as `openseat`. Without that they FAIL, unless
//! `OPENSEAT_SKIP_HOST_TESTS=1` asks for the skip by name: a security test
//! that skips itself silently looks like one that passed.
//!
//! The Hub runs on the systemd backend over the helper that
//! `scripts/host-tests.sh` starts, with `common`'s configuration for it
//! (`OPENSEAT_HOST_CONFIG`), since a Hub with the testing backend refuses
//! to start beside the helper and `openseat-pam`. Each test empties the
//! helper's data directory first, as the neutral suite does.
//!
//! The Hub of these tests serves plain HTTP on 127.0.0.1 with the host name
//! `localhost`, and the requests come from 127.0.0.1 with no forwarding
//! header: the one way a host password may reach a Hub over plain HTTP.
//! They come one after the other, each name once at a time, from a browser
//! not yet known to the account.

mod common;

use common::{ADMIN_PASSWORD, Hub, Jar, http};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const SKIP_VARIABLE: &str = "OPENSEAT_SKIP_HOST_TESTS";
const SOCKET_VARIABLE: &str = "OPENSEAT_PAM_HOST_SOCKET";
/// The password of every test account (tests/e2e/host/pam-accounts.sh),
/// new for each run of scripts/host-tests.sh. Never printed.
const PASSWORD_VARIABLE: &str = "OPENSEAT_PAM_TEST_PASSWORD";

/// What scripts/host-tests.sh set up: the program's socket and the test
/// accounts' password.
struct Host {
    socket: PathBuf,
    password: String,
}

/// The set-up, or `None` when the test is skipped by name.
fn host() -> Option<Host> {
    if let Some(socket) = std::env::var_os(SOCKET_VARIABLE) {
        let password = std::env::var(PASSWORD_VARIABLE)
            .ok()
            .filter(|p| p.len() >= 16)
            .unwrap_or_else(|| {
                panic!(
                    "{SOCKET_VARIABLE} is set, but {PASSWORD_VARIABLE} does not hold the test \
                     accounts' password (16 characters or more): run this test through \
                     `scripts/host-tests.sh`, which makes the password and the accounts"
                )
            });
        return Some(Host {
            socket: socket.into(),
            password,
        });
    }
    if std::env::var(SKIP_VARIABLE).as_deref() == Ok("1") {
        eprintln!(
            "SKIPPED: the host test of sign-in with host accounts did not run: this machine \
             was not set up by scripts/host-tests.sh"
        );
        return None;
    }
    panic!(
        "the host test of sign-in with host accounts cannot run here: {SOCKET_VARIABLE} is not \
         set. Run `scripts/host-tests.sh`. Set {SKIP_VARIABLE}=1 only where a skipped security \
         test is acceptable and visible, as in the ordinary CI job"
    );
}

/// A stopped Hub with the provider `host` on `socket`, and its first
/// administrator, whose one-time password is replaced. Its backend is
/// the helper's systemd backend: the helper's socket is present on the
/// host, and a Hub with the `process` backend refuses to start there.
fn hub(socket: &Path) -> Hub {
    let mut hub = Hub::on_systemd(&format!(
        "\n[[auth.providers]]\nid = \"host\"\nname = \"This server\"\ntype = \"pam\"\n\
         socket = \"{}\"\ncreate_accounts = [\"ostest-analysts\"]\n\
         [auth.providers.group_map]\n\"ostest-analysts\" = \"analysts\"\n",
        socket.display()
    ));
    let made = hub.operator(&["init-admin"]).ok();
    hub.start();
    hub.login(
        "admin",
        "admin",
        made.stdout.trim(),
        Some(ADMIN_PASSWORD),
        true,
    )
    .ok();
    hub
}

fn host_sign_in(hub: &Hub, user: &str, password: &str) -> common::Reply {
    let form = format!(
        "username={user}&password={}&return=%2F",
        openseat_types::api::encode_segment(password)
    );
    let origin = hub.hub_origin();
    http(
        hub.port,
        "POST",
        &hub.hub_host(),
        "/auth/signin/host",
        &[
            ("Content-Type", "application/x-www-form-urlencoded"),
            ("Origin", &origin),
        ],
        Some(form.as_bytes()),
    )
}

/// The processes named `openseat-pam`, from `/proc`.
fn program_processes() -> usize {
    std::fs::read_dir("/proc")
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| {
            std::fs::read_to_string(entry.path().join("comm"))
                .is_ok_and(|comm| comm.trim() == "openseat-pam")
        })
        .count()
}

#[test]
fn a_host_account_signs_in_on_the_page_and_from_the_cli() {
    let Some(host) = host() else { return };
    assert!(
        !rustix::process::getuid().is_root(),
        "this test runs as the Hub's user, not as root"
    );
    let password = host.password.as_str();
    let hub = hub(&host.socket);
    let page = http(hub.port, "GET", &hub.hub_host(), "/auth/signin", &[], None);
    assert!(
        page.text().contains("action=\"/auth/signin/host\""),
        "{}",
        page.text()
    );

    // CUJ-A2 on the page.
    let reply = host_sign_in(&hub, "ostest-member", password);
    assert_eq!(
        reply.status,
        303,
        "{}\n{}\n(the reason the program refused is in the journal of the units \
         openseat-test-pam@*, which scripts/host-tests.sh prints)",
        reply.text(),
        hub.log()
    );
    let mut jar = Jar::default();
    jar.take(&reply);
    assert!(jar.has("openseat_session"));
    assert!(jar.has("openseat_known"));
    let user = hub.api(
        "GET",
        "/api/v1/users/ostest-member",
        Some(&hub.token("admin")),
        None,
    );
    assert_eq!(user.status, 200, "{}", user.text());
    assert!(user.text().contains("analysts"), "{}", user.text());

    // A refusal, and a name the Hub refuses itself.
    let started = Instant::now();
    let reply = host_sign_in(&hub, "ostest-outsider", password);
    assert_eq!(reply.status, 401, "{}", reply.text());
    assert!(started.elapsed() >= Duration::from_secs(2));
    assert_eq!(host_sign_in(&hub, "root", password).status, 401);

    // The program runs only while it answers.
    let deadline = Instant::now() + Duration::from_secs(5);
    while program_processes() > 0 {
        assert!(
            Instant::now() < deadline,
            "openseat-pam stayed after its answer"
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    // The CLI, with the password from standard input.
    let server = hub.hub_origin();
    let ran = hub
        .cli(
            "member",
            None,
            &[
                "login",
                "--server",
                &server,
                "--username",
                "ostest-member",
                "--password-stdin",
                "--provider",
                "host",
            ],
            Some(&format!("{password}\n")),
        )
        .ok();
    assert!(ran.all().contains("ostest-member"), "{}", ran.all());
    let me = hub.api("GET", "/api/v1/users/me", Some(&hub.token("member")), None);
    assert_eq!(me.status, 200, "{}", me.text());
    assert!(me.text().contains("ostest-member"), "{}", me.text());

    // The password is in no log.
    assert!(
        !hub.log().contains(password),
        "the Hub's log holds a password"
    );
}

#[test]
fn without_the_program_sign_in_is_unavailable_and_the_local_administrator_signs_in() {
    let Some(host) = host() else { return };
    let missing = host.socket.with_file_name("absent.sock");
    let hub = hub(&missing);
    let reply = host_sign_in(&hub, "ostest-member", &host.password);
    assert_eq!(reply.status, 503, "{}", reply.text());
    hub.browser_sign_in("admin", ADMIN_PASSWORD);
}
