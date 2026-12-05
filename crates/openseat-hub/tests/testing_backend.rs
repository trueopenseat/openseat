//! What a Hub with the testing backend (`process`) refuses at start (C49),
//! whatever else is set: running as user id 0, and running where the
//! helper or `openseat-pam` is set up. Most tests give the user id and the
//! presence of each path themselves, through `refuse_testing_backend`'s
//! arguments; `present` itself, `startup::build` and `openseat-hub check`
//! are tried on real files.
//!
//! The test of `present` below a directory that cannot be searched, and
//! those that build a Hub, need a test process that is not root: as root
//! they say that they are skipped. The Hub's tests run as an unprivileged
//! user (docs/install.md); in the hosted CI job a test checks that.

use openseat_hub::startup::{self, HELPER_DIR, PAM_DIR, present, refuse_testing_backend};
use openseat_types::config::HubConfig;
use openseat_types::helper_protocol::HELPER_SOCKET;
use openseat_types::pam_protocol::PAM_SOCKET;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Set only by the steps of the hosted CI job that run the Hub's tests as
/// the runner's own user.
const UNPRIVILEGED_VARIABLE: &str = "OPENSEAT_TEST_UNPRIVILEGED";

/// An unprivileged user id.
const USER: u32 = 1000;

fn is_root() -> bool {
    rustix::process::geteuid().is_root() || rustix::process::getuid().is_root()
}

/// The fixed paths, in the order the refusal asks for them.
fn fixed_paths() -> [&'static str; 4] {
    [HELPER_DIR, HELPER_SOCKET, PAM_DIR, PAM_SOCKET]
}

/// The text of a configuration in `dir` with this `[[backends]]` kind and
/// `more` at its end.
fn config_text(dir: &Path, kind: &str, more: &str) -> String {
    format!(
        "[server]\nhub_host = \"localhost\"\nlisten = \"127.0.0.1:8080\"\n\
         data_dir = \"{0}/data\"\nkeys_dir = \"{0}/keys\"\nallow_insecure_cookies = true\n\
         [content]\nmode = \"subdomain\"\ndomain = \"apps.test\"\n\
         [tools]\nuv = \"{0}/no-uv\"\n\
         [[interpreters.python]]\nversion = \"3.13\"\npath = \"/nonexistent/python3\"\n\
         [[backends]]\nname = \"testing\"\nkind = \"{kind}\"\ndefault = true\n{more}",
        dir.display()
    )
}

fn config(kind: &str, more: &str) -> HubConfig {
    let text = config_text(Path::new("/nonexistent"), kind, more);
    HubConfig::parse(&text).unwrap_or_else(|e| panic!("{}\n{text}", e.message))
}

/// A provider of type `pam` whose socket is `socket`.
fn pam_provider(socket: &Path) -> String {
    format!(
        "[[auth.providers]]\nid = \"host\"\nname = \"This server\"\ntype = \"pam\"\n\
         socket = \"{}\"\n",
        socket.display()
    )
}

#[test]
fn the_hubs_tests_run_as_a_user_other_than_root_where_the_ci_job_says_so() {
    if std::env::var(UNPRIVILEGED_VARIABLE).as_deref() != Ok("1") {
        eprintln!(
            "SKIPPED: {UNPRIVILEGED_VARIABLE} is not 1: nothing is asserted of the user here"
        );
        return;
    }
    assert!(
        !is_root(),
        "{UNPRIVILEGED_VARIABLE}=1 says the Hub's tests run unprivileged, and this one runs as \
         root"
    );
}

#[test]
fn a_hub_without_the_testing_backend_is_never_refused_here() {
    let systemd = config(
        "systemd",
        &pam_provider(Path::new("/run/elsewhere/pam.sock")),
    );
    assert_eq!(refuse_testing_backend(&systemd, 0, |_| true), Ok(()));
}

#[test]
fn the_testing_backend_starts_unprivileged_where_nothing_is_present() {
    let process = config(
        "process",
        &pam_provider(Path::new("/run/elsewhere/pam.sock")),
    );
    assert_eq!(refuse_testing_backend(&process, USER, |_| false), Ok(()));
}

#[test]
fn user_id_0_is_refused_and_the_message_says_what_to_change() {
    let process = config("process", "");
    let refused = refuse_testing_backend(&process, 0, |_| false).unwrap_err();
    assert!(refused.contains("backend `testing`"), "{refused}");
    assert!(refused.contains("the testing backend"), "{refused}");
    assert!(refused.contains("user id 0"), "{refused}");
    assert!(refused.contains("unprivileged user"), "{refused}");
    assert!(refused.contains("`systemd`"), "{refused}");
}

#[test]
fn each_path_of_the_helper_and_of_openseat_pam_is_refused_by_itself() {
    let process = config("process", "");
    for path in fixed_paths() {
        let refused = refuse_testing_backend(&process, USER, |p| p == Path::new(path)).unwrap_err();
        assert!(refused.contains(&format!("{path} is present")), "{refused}");
        assert!(refused.contains("backend `testing`"), "{refused}");
        assert!(refused.contains("`systemd`"), "{refused}");
        let what = if path.contains("helper") {
            "openseat-helper"
        } else {
            "openseat-pam"
        };
        assert!(refused.contains(what), "{refused}");
    }
}

#[test]
fn the_socket_of_a_configured_pam_provider_is_refused() {
    let socket = Path::new("/srv/elsewhere/pam.sock");
    let process = config("process", &pam_provider(socket));
    let refused = refuse_testing_backend(&process, USER, |p| p == socket).unwrap_err();
    assert!(
        refused.contains("/srv/elsewhere/pam.sock is present"),
        "{refused}"
    );
    assert!(refused.contains("provider `host`"), "{refused}");
    // The provider's default socket is the one asked for already.
    let default = config(
        "process",
        "[[auth.providers]]\nid = \"host\"\nname = \"This server\"\ntype = \"pam\"\n",
    );
    let refused =
        refuse_testing_backend(&default, USER, |p| p == Path::new(PAM_SOCKET)).unwrap_err();
    assert!(refused.contains(PAM_SOCKET), "{refused}");
}

#[test]
fn root_is_refused_before_any_path_is_asked_for() {
    let process = config("process", "");
    let refused = refuse_testing_backend(&process, 0, |_| true).unwrap_err();
    assert!(refused.contains("user id 0"), "{refused}");
}

#[test]
fn a_process_entry_beside_another_backend_is_refused_when_the_configuration_is_read() {
    let text = config_text(
        Path::new("/nonexistent"),
        "process",
        "[[backends]]\nname = \"host\"\nkind = \"systemd\"\n",
    );
    let error = HubConfig::parse(&text).unwrap_err();
    assert!(error.message.contains("backends"), "{}", error.message);
    assert!(
        error.message.contains("must be the only backend"),
        "{}",
        error.message
    );
}

#[test]
fn present_counts_only_not_found_as_absent() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("file");
    std::fs::write(&file, b"").unwrap();
    assert!(present(&file));
    assert!(present(dir.path()));
    assert!(!present(&dir.path().join("absent")));

    // A link to nothing is present: `Path::exists` says it is not.
    let dangling = dir.path().join("dangling");
    std::os::unix::fs::symlink(dir.path().join("nowhere"), &dangling).unwrap();
    assert!(!dangling.exists());
    assert!(present(&dangling));
}

#[test]
fn present_counts_a_path_that_cannot_be_examined_as_present() {
    if is_root() {
        eprintln!(
            "SKIPPED: root may search any directory, so a path below a closed directory cannot \
             be shown here; run the Hub's tests as an unprivileged user"
        );
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let closed = dir.path().join("closed");
    std::fs::create_dir(&closed).unwrap();
    let below = closed.join("helper.sock");
    std::fs::write(&below, b"").unwrap();
    let absent = closed.join("absent.sock");
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000)).unwrap();
    let seen = (present(&below), present(&absent), below.exists());
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o700)).unwrap();
    // Neither can be told apart from the other, and both count.
    assert_eq!(seen, (true, true, false));
}

/// Why this machine itself would refuse a Hub on the testing backend, if
/// it would: then the tests that build one cannot show their own cause.
fn refused_here() -> Option<String> {
    if is_root() {
        return Some("this test runs as root".to_owned());
    }
    fixed_paths()
        .into_iter()
        .find(|path| present(Path::new(path)))
        .map(|path| format!("{path} is present on this machine"))
}

#[test]
fn build_refuses_a_file_at_the_socket_of_a_configured_pam_provider() {
    let dir = tempfile::Builder::new()
        .prefix("ost")
        .tempdir_in("/tmp")
        .unwrap();
    let socket: PathBuf = dir.path().join("pam.sock");
    std::fs::write(&socket, b"").unwrap();
    let text = config_text(dir.path(), "process", &pam_provider(&socket));
    let config = HubConfig::parse(&text).unwrap_or_else(|e| panic!("{}\n{text}", e.message));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let refused = runtime
        .block_on(startup::build_with(
            config,
            None,
            Arc::new(openseat_auth::SystemClock),
            openseat_hub::eval_child::Checker::new(env!("CARGO_BIN_EXE_openseat-hub")),
        ))
        .err()
        .expect("the Hub is refused");
    assert!(refused.contains("the testing backend"), "{refused}");
    // Refused before anything was made.
    assert!(!dir.path().join("data").exists());
    match refused_here() {
        None => assert!(
            refused.contains(&format!("{} is present", socket.display())),
            "{refused}"
        ),
        Some(why) => eprintln!("NOT SHOWN HERE: the provider's socket as the cause: {why}"),
    }
}

#[test]
fn check_reports_the_same_refusal() {
    let dir = tempfile::Builder::new()
        .prefix("ost")
        .tempdir_in("/tmp")
        .unwrap();
    let socket = dir.path().join("pam.sock");
    std::fs::write(&socket, b"").unwrap();
    let path = dir.path().join("hub.toml");
    std::fs::write(
        &path,
        config_text(dir.path(), "process", &pam_provider(&socket)),
    )
    .unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_openseat-hub"))
        .arg("check")
        .arg("--config")
        .arg(&path)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(!output.status.success(), "{text}");
    let line = text
        .lines()
        .find(|l| l.contains("PROBLEM: the Hub refuses to start"))
        .unwrap_or_else(|| panic!("no refusal in:\n{text}"));
    assert!(line.contains("the testing backend"), "{line}");
    match refused_here() {
        None => assert!(
            line.contains(&format!("{} is present", socket.display())),
            "{line}"
        ),
        Some(why) => eprintln!("NOT SHOWN HERE: the provider's socket as the cause: {why}"),
    }
}
