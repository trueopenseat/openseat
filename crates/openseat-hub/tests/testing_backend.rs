//! What a Hub with the testing backend (`process`) refuses at start (C49),
//! whatever else is set: running with user id 0 or any capability, and
//! running where the helper or `openseat-pam` is set up, and any `pam`
//! sign-in provider, `allow_unprotected` or not. Most tests give
//! the user ids, the capabilities and the presence of each path
//! themselves, through `refuse_testing_backend`'s arguments; `present`,
//! the reading of `/proc/self/status`, every public `startup::build*` and
//! `openseat-hub check` are tried for real.
//!
//! The test of `present` below a directory that cannot be searched, and
//! those that build a Hub, need a test process that is not root: as root
//! they say that they are skipped. The Hub's tests run as an unprivileged
//! user (docs/install.md); in the hosted CI job a test checks that.

use openseat_hub::startup::{
    self, HELPER_DIR, PAM_DIR, Privileges, parse_privileges, present, refuse_testing_backend,
};
use openseat_types::config::HubConfig;
use openseat_types::helper_protocol::HELPER_SOCKET;
use openseat_types::pam_protocol::PAM_SOCKET;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Set only by the steps of the hosted CI job that run the Hub's tests as
/// the runner's own user.
const UNPRIVILEGED_VARIABLE: &str = "OPENSEAT_TEST_UNPRIVILEGED";

/// An unprivileged process: user id 1000 everywhere, no capability.
fn user() -> Result<Privileges, String> {
    Ok(Privileges {
        uids: [1000; 4],
        ..Privileges::default()
    })
}

/// Root, with every capability, as a container's root is.
fn root() -> Result<Privileges, String> {
    Ok(Privileges {
        uids: [0; 4],
        inheritable: 0,
        permitted: 0x1ff_ffff_ffff,
        effective: 0x1ff_ffff_ffff,
        ambient: 0,
    })
}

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
    assert_eq!(refuse_testing_backend(&systemd, root(), |_| true), Ok(()));
}

#[test]
fn the_testing_backend_starts_unprivileged_where_nothing_is_present() {
    let process = config("process", "");
    assert_eq!(refuse_testing_backend(&process, user(), |_| false), Ok(()));
}

#[test]
fn a_pam_provider_is_refused_with_or_without_allow_unprotected() {
    // A provider with its own socket, and one at the default socket; and
    // another provider beside it, which changes nothing.
    let oidc = "[[auth.providers]]\nid = \"corp\"\nname = \"Corp\"\ntype = \"oidc\"\n\
                issuer = \"https://login.example.com\"\nclient_id = \"hub\"\n\
                client_secret_file = \"/nonexistent/secret\"\n";
    let providers = [
        pam_provider(Path::new("/run/elsewhere/pam.sock")),
        format!(
            "{oidc}[[auth.providers]]\nid = \"host\"\nname = \"This server\"\ntype = \"pam\"\n"
        ),
    ];
    for provider in providers {
        for lifted in ["", "[safeguards]\nallow_unprotected = true\n"] {
            let process = config("process", &format!("{lifted}{provider}"));
            assert_eq!(
                process.safeguards.allow_unprotected,
                !lifted.is_empty(),
                "{lifted}"
            );
            let refused = refuse_testing_backend(&process, user(), |_| false).unwrap_err();
            assert!(refused.contains("backend `testing`"), "{refused}");
            assert!(refused.contains("the testing backend"), "{refused}");
            assert!(refused.contains("provider `host`"), "{refused}");
            assert!(refused.contains("of type `pam`"), "{refused}");
            assert!(refused.contains("this host's accounts"), "{refused}");
            assert!(refused.contains("protects nothing"), "{refused}");
            assert!(
                refused.contains("`safeguards.allow_unprotected` does not lift this"),
                "{refused}"
            );
            assert!(refused.contains("Remove the `pam` provider"), "{refused}");
            assert!(refused.contains("`systemd`"), "{refused}");
        }
    }
    // Without a `pam` provider the same Hub starts, the other provider
    // and `allow_unprotected` included.
    let process = config(
        "process",
        &format!("[safeguards]\nallow_unprotected = true\n{oidc}"),
    );
    assert_eq!(refuse_testing_backend(&process, user(), |_| false), Ok(()));
    // On another backend a `pam` provider is not refused here.
    let systemd = config(
        "systemd",
        &pam_provider(Path::new("/run/elsewhere/pam.sock")),
    );
    assert_eq!(refuse_testing_backend(&systemd, user(), |_| false), Ok(()));
}

#[test]
fn user_id_0_is_refused_and_the_message_says_what_to_change() {
    let process = config("process", "");
    let refused = refuse_testing_backend(&process, root(), |_| false).unwrap_err();
    assert!(refused.contains("backend `testing`"), "{refused}");
    assert!(refused.contains("the testing backend"), "{refused}");
    assert!(refused.contains("user id 0"), "{refused}");
    assert!(refused.contains("unprivileged user"), "{refused}");
    assert!(refused.contains("`systemd`"), "{refused}");
}

#[test]
fn any_user_id_0_is_refused_saved_and_file_system_ones_too() {
    let process = config("process", "");
    for at in 0..4 {
        let mut uids = [1000; 4];
        uids[at] = 0;
        let refused = refuse_testing_backend(
            &process,
            Ok(Privileges {
                uids,
                ..Privileges::default()
            }),
            |_| false,
        )
        .unwrap_err();
        assert!(refused.contains("user id 0"), "{at}: {refused}");
    }
}

#[test]
fn a_capability_in_any_set_but_the_bounding_one_is_refused() {
    let process = config("process", "");
    let bind = 1u64 << 10;
    type Set = fn(&mut Privileges) -> &mut u64;
    let sets: [(&str, Set); 4] = [
        ("inheritable", |p| &mut p.inheritable),
        ("permitted", |p| &mut p.permitted),
        ("effective", |p| &mut p.effective),
        ("ambient", |p| &mut p.ambient),
    ];
    for (name, set) in sets {
        // Not even the capability to bind a low port.
        let mut privileges = Privileges {
            uids: [1000; 4],
            ..Privileges::default()
        };
        *set(&mut privileges) = bind;
        let refused = refuse_testing_backend(&process, Ok(privileges), |_| false).unwrap_err();
        assert!(
            refused.contains(&format!("{name}: CAP_NET_BIND_SERVICE")),
            "{refused}"
        );
        assert!(refused.contains("above 1023"), "{refused}");
        assert!(refused.contains("no capability"), "{refused}");
    }
    let mut privileges = Privileges {
        uids: [1000; 4],
        ..Privileges::default()
    };
    privileges.ambient = (1 << 21) | (1 << 63);
    let refused = refuse_testing_backend(&process, Ok(privileges), |_| false).unwrap_err();
    assert!(
        refused.contains("ambient: CAP_SYS_ADMIN, capability 63"),
        "{refused}"
    );
}

#[test]
fn privileges_that_cannot_be_read_are_refused() {
    let process = config("process", "");
    let refused = refuse_testing_backend(
        &process,
        Err("/proc/self/status cannot be read (gone)".to_owned()),
        |_| false,
    )
    .unwrap_err();
    assert!(refused.contains("cannot be told"), "{refused}");
    assert!(refused.contains("(gone)"), "{refused}");
}

#[test]
fn the_status_file_is_read_whole_or_not_at_all() {
    let status = "Name:\thub\nUid:\t1000\t1001\t1002\t1003\nGid:\t1000\t1000\t1000\t1000\n\
                  CapInh:\t0000000000000001\nCapPrm:\t0000000000000002\n\
                  CapEff:\t0000000000000004\nCapBnd:\t000001ffffffffff\n\
                  CapAmb:\t0000000000000400\n";
    assert_eq!(
        parse_privileges(status),
        Ok(Privileges {
            uids: [1000, 1001, 1002, 1003],
            inheritable: 1,
            permitted: 2,
            effective: 4,
            ambient: 0x400,
        })
    );
    for (key, broken) in [
        ("CapAmb", status.replace("CapAmb:\t0000000000000400\n", "")),
        (
            "CapEff",
            status.replace("CapEff:\t0000000000000004", "CapEff:\tzz"),
        ),
        ("Uid", status.replace("\t1003\n", "\n")),
        ("Uid", status.replace("Uid:", "Uids:")),
    ] {
        let why = parse_privileges(&broken).unwrap_err();
        assert!(why.contains(key), "{key}: {why}");
    }
    // This process's own file can be read.
    let own = startup::privileges().unwrap();
    assert_eq!(own.uids[1], rustix::process::geteuid().as_raw());
}

#[test]
fn each_path_of_the_helper_and_of_openseat_pam_is_refused_by_itself() {
    let process = config("process", "");
    for path in fixed_paths() {
        let refused =
            refuse_testing_backend(&process, user(), |p| p == Path::new(path)).unwrap_err();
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
    let refused = refuse_testing_backend(&process, user(), |p| p == socket).unwrap_err();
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
        refuse_testing_backend(&default, user(), |p| p == Path::new(PAM_SOCKET)).unwrap_err();
    assert!(refused.contains(PAM_SOCKET), "{refused}");
}

#[test]
fn root_is_refused_before_any_path_is_asked_for() {
    let process = config("process", "");
    let refused = refuse_testing_backend(&process, root(), |_| true).unwrap_err();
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
    refuse_testing_backend(&config("process", ""), startup::privileges(), present).err()
}

/// A configuration on the testing backend in `dir`, with a file at the
/// socket of its `pam` provider, and that socket.
fn refused_config(dir: &Path) -> (HubConfig, PathBuf) {
    let socket: PathBuf = dir.join("pam.sock");
    std::fs::write(&socket, b"").unwrap();
    let text = config_text(dir, "process", &pam_provider(&socket));
    let config = HubConfig::parse(&text).unwrap_or_else(|e| panic!("{}\n{text}", e.message));
    (config, socket)
}

/// The public `build*` functions of `startup`, each of which this file
/// tries below. A new one must be added here and tried too.
const BUILD_FUNCTIONS: [&str; 7] = [
    "build",
    "build_for_command",
    "build_with_clock",
    "build_with",
    "build_with_clocks",
    "build_with_backends",
    "build_with_relayed_backends",
];

#[test]
fn every_public_build_function_is_tried_here() {
    let source = include_str!("../src/startup.rs");
    let mut found: Vec<&str> = source
        .lines()
        .filter_map(|line| {
            let rest = line.trim_start().strip_prefix("pub ")?;
            let rest = rest.strip_prefix("async ").unwrap_or(rest);
            let name = rest.strip_prefix("fn ")?;
            let name = &name[..name.find(['(', '<'])?];
            name.starts_with("build").then_some(name)
        })
        .filter(|name| *name != "build_settings")
        .collect();
    found.sort_unstable();
    let mut known = BUILD_FUNCTIONS.to_vec();
    known.sort_unstable();
    assert_eq!(
        found, known,
        "a public `build*` of startup.rs is not tried by \
         every_build_function_refuses_a_file_at_the_socket_of_a_configured_pam_provider"
    );
}

#[test]
fn every_build_function_refuses_a_file_at_the_socket_of_a_configured_pam_provider() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    for name in BUILD_FUNCTIONS {
        let dir = tempfile::Builder::new()
            .prefix("ost")
            .tempdir_in("/tmp")
            .unwrap();
        let (config, socket) = refused_config(dir.path());
        let checker = || openseat_hub::eval_child::Checker::new(env!("CARGO_BIN_EXE_openseat-hub"));
        let clock = || Arc::new(openseat_auth::SystemClock);
        let built = runtime.block_on(async {
            match name {
                "build" => startup::build(config, None).await,
                "build_for_command" => startup::build_for_command(config).await,
                "build_with_clock" => startup::build_with_clock(config, None, clock()).await,
                "build_with" => startup::build_with(config, None, clock(), checker()).await,
                "build_with_clocks" => {
                    startup::build_with_clocks(
                        config,
                        None,
                        clock(),
                        checker(),
                        Arc::new(openseat_dispatch::SystemClock::new()),
                    )
                    .await
                }
                "build_with_backends" => {
                    startup::build_with_backends(
                        config,
                        None,
                        clock(),
                        checker(),
                        Arc::new(openseat_dispatch::SystemClock::new()),
                        Vec::new(),
                    )
                    .await
                }
                "build_with_relayed_backends" => {
                    startup::build_with_relayed_backends(
                        config,
                        None,
                        clock(),
                        checker(),
                        Arc::new(openseat_dispatch::SystemClock::new()),
                        Vec::new(),
                        Vec::new(),
                    )
                    .await
                }
                other => panic!("`{other}` is not tried"),
            }
        });
        let refused = built
            .err()
            .unwrap_or_else(|| panic!("{name}: the Hub is built"));
        assert!(refused.contains("the testing backend"), "{name}: {refused}");
        // Refused before anything was made.
        assert!(!dir.path().join("data").exists(), "{name}");
        match refused_here() {
            None => assert!(
                refused.contains(&format!("{} is present", socket.display())),
                "{name}: {refused}"
            ),
            Some(why) => {
                eprintln!("NOT SHOWN HERE: {name}: the provider's socket as the cause: {why}")
            }
        }
    }
}

#[test]
fn build_refuses_a_pam_provider_whose_socket_is_absent_even_with_allow_unprotected() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    for lifted in ["", "[safeguards]\nallow_unprotected = true\n"] {
        let dir = tempfile::Builder::new()
            .prefix("ost")
            .tempdir_in("/tmp")
            .unwrap();
        let socket = dir.path().join("pam.sock");
        let text = config_text(
            dir.path(),
            "process",
            &format!("{lifted}{}", pam_provider(&socket)),
        );
        let config = HubConfig::parse(&text).unwrap_or_else(|e| panic!("{}\n{text}", e.message));
        let refused = runtime
            .block_on(startup::build(config, None))
            .err()
            .unwrap_or_else(|| panic!("{lifted}: the Hub is built"));
        assert!(refused.contains("the testing backend"), "{refused}");
        assert!(!dir.path().join("data").exists());
        match refused_here() {
            None => assert!(refused.contains("of type `pam`"), "{lifted}: {refused}"),
            Some(why) => eprintln!("NOT SHOWN HERE: the `pam` provider as the cause: {why}"),
        }
    }
}

#[test]
fn check_reports_the_same_refusal() {
    let dir = tempfile::Builder::new()
        .prefix("ost")
        .tempdir_in("/tmp")
        .unwrap();
    let (_, socket) = refused_config(dir.path());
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
        .find(|l| l.contains("PROBLEM: a Hub started by the user running `check`"))
        .unwrap_or_else(|| panic!("no refusal in:\n{text}"));
    assert!(line.contains("the testing backend"), "{line}");
    assert!(
        line.contains(&format!("user id {}", rustix::process::geteuid().as_raw())),
        "{line}"
    );
    assert!(
        line.contains("Run `check` as the user the Hub runs as"),
        "{line}"
    );
    match refused_here() {
        None => assert!(
            line.contains(&format!("{} is present", socket.display())),
            "{line}"
        ),
        Some(why) => eprintln!("NOT SHOWN HERE: the provider's socket as the cause: {why}"),
    }
}
