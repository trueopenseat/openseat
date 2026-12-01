//! The Hub for real on the systemd backend: the `openseat-hub` binary, the
//! real `openseat-helper`, a real systemd, the `openseat` CLI, uv and the
//! package index. The FastAPI fixture is deployed and served from a
//! transient unit that runs as the space's user.
//!
//! A host test. It needs systemd as the service manager, the helper
//! listening on its socket, the helper's configuration file in
//! `OPENSEAT_HOST_CONFIG`, and to run as the Hub's user. Without systemd
//! or the helper it FAILS, unless `OPENSEAT_SKIP_HOST_TESTS=1` asks for
//! the skip by name: a security test that skips itself silently looks
//! like one that passed. `scripts/host-tests.sh` arranges all of it.

mod common;

use common::{ADMIN_PASSWORD, Hub, project};
use openseat_types::config::HubConfig;
use openseat_types::helper_protocol::HELPER_SOCKET;
use openseat_types::paths::DEFAULT_CONFIG_FILE;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const SKIP_VARIABLE: &str = "OPENSEAT_SKIP_HOST_TESTS";
const ALICE_PASSWORD: &str = "alice has a long password";
const SPACE: &str = "api-on-systemd";

/// Why this machine cannot run the test, or `None` when it can.
fn missing() -> Option<String> {
    if !Path::new("/run/systemd/system").is_dir() {
        return Some("systemd is not this machine's service manager".to_owned());
    }
    if !Path::new(HELPER_SOCKET).exists() {
        return Some(format!(
            "openseat-helper is not listening on {HELPER_SOCKET}"
        ));
    }
    None
}

/// Decides between running, skipping and failing. Returns whether to run.
fn host_tests_can_run(missing: Option<String>, skip: Option<&str>) -> Result<bool, String> {
    match (missing, skip) {
        (None, _) => Ok(true),
        (Some(why), Some("1")) => {
            eprintln!("SKIPPED: the systemd end-to-end test did not run: {why}");
            Ok(false)
        }
        (Some(why), _) => Err(format!(
            "the systemd end-to-end test cannot run here: {why}. Run it on a host with \
             systemd and the helper (`scripts/host-tests.sh`). Set {SKIP_VARIABLE}=1 only \
             where a skipped security test is acceptable and visible, as in the ordinary CI job"
        )),
    }
}

/// The control-group controllers limits need and this host lacks.
fn missing_controllers() -> Vec<&'static str> {
    let enabled = std::fs::read_to_string("/sys/fs/cgroup/system.slice/cgroup.controllers")
        .or_else(|_| std::fs::read_to_string("/sys/fs/cgroup/cgroup.controllers"))
        .unwrap_or_default();
    ["memory", "pids", "cpu"]
        .into_iter()
        .filter(|needed| !enabled.split_whitespace().any(|have| have == *needed))
        .collect()
}

/// The helper's configuration: the Hub must use the same data directory,
/// interpreter and user range.
fn host_config() -> HubConfig {
    let path = std::env::var_os("OPENSEAT_HOST_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_CONFIG_FILE));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "cannot read the helper's configuration {}: {e}. Set OPENSEAT_HOST_CONFIG",
            path.display()
        )
    });
    HubConfig::parse(&text).unwrap_or_else(|e| panic!("{}: {}", path.display(), e.message))
}

/// The Hub's configuration for this test: the helper's directories, and
/// the protections `require` names.
fn hub_config(host: &HubConfig, port: u16, require: Option<&[&str]>) -> String {
    let python = &host.interpreters.python[0];
    let require = match require {
        // The default: all six.
        None => String::new(),
        Some(names) => format!(
            "require = [{}]\n",
            names
                .iter()
                .map(|n| format!("\"{n}\""))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    };
    format!(
        "[server]\nhub_host = \"{}\"\nlisten = \"127.0.0.1:{port}\"\n\
         data_dir = \"{}\"\nkeys_dir = \"{}\"\nallow_insecure_cookies = true\n\n\
         [content]\nmode = \"subdomain\"\ndomain = \"{}\"\n\n\
         [isolation]\nuid_range = [{}, {}]\n{require}\n\
         [tools]\nuv = \"{}\"\n\n\
         [[interpreters.python]]\nversion = \"{}\"\npath = \"{}\"\n\n\
         [[backends]]\nname = \"systemd\"\nkind = \"systemd\"\ndefault = true\n",
        common::HUB_HOST,
        host.server.data_dir.display(),
        host.server.keys_dir.display(),
        common::CONTENT_DOMAIN,
        host.isolation.uid_range[0],
        host.isolation.uid_range[1],
        host.tools.uv.display(),
        python.version,
        python.path.display(),
    )
}

fn line_of<'a>(report: &'a str, protection: &str) -> &'a str {
    report
        .lines()
        .find(|l| l.trim_start().starts_with(&format!("{protection}:")))
        .unwrap_or_else(|| panic!("{protection} is not reported:\n{report}"))
}

fn systemctl(args: &[&str]) -> String {
    let output = std::process::Command::new("systemctl")
        .args(args)
        .output()
        .expect("systemctl runs");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn served(hub: &Hub, token: &str) -> serde_json::Value {
    let bearer = format!("Bearer {token}");
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let reply = hub.space(SPACE, "GET", "/", &[("Authorization", &bearer)]);
        if reply.status == 200 {
            return reply.json();
        }
        assert!(
            Instant::now() < deadline,
            "the space does not serve: {} {}",
            reply.status,
            reply.text()
        );
        std::thread::sleep(Duration::from_millis(250));
    }
}

#[test]
fn a_fastapi_space_is_deployed_and_served_from_a_unit_of_the_systemd_backend() {
    let skip = std::env::var(SKIP_VARIABLE).ok();
    match host_tests_can_run(missing(), skip.as_deref()) {
        Ok(true) => {}
        Ok(false) => return,
        Err(why) => panic!("{why}"),
    }
    let host = host_config();
    let me = std::fs::metadata("/proc/self").unwrap().uid();
    let owner = std::fs::metadata(&host.server.data_dir)
        .expect("the helper's data directory")
        .uid();
    assert_eq!(
        me, owner,
        "this test runs as the Hub's user, the owner of the data directory (user id {owner}); \
         use `scripts/host-tests.sh`"
    );
    let controllers = missing_controllers();
    let limits_possible = controllers.is_empty();

    // --- check, with the default: all six protections required ---
    let mut hub = Hub::with_config(|_, port| hub_config(&host, port, None));
    let check = hub.operator(&["check"]);
    let report = &check.stdout;
    eprintln!("openseat-hub check:\n{report}");
    assert!(
        report.contains("probed now: the helper attempted"),
        "{report}"
    );
    for protection in ["fs_isolation", "distinct_identity", "survives_hub_restart"] {
        let line = line_of(report, protection);
        assert!(line.contains("instances present"), "{line}");
        assert!(line.contains("builds present"), "{line}");
    }
    // Limits are present exactly where the kernel can enforce them.
    let limits = line_of(report, "resource_limits");
    if limits_possible {
        assert!(limits.contains("instances present (tested)"), "{limits}");
    } else {
        eprintln!(
            "NOT VERIFIED HERE: resource limits: this host's control groups have no {} \
             controller (read from /sys/fs/cgroup). `check` must say so:",
            controllers.join(", ")
        );
        assert!(limits.contains("MISSING"), "{limits}");
        assert!(
            report.contains("`memory` succeeded") || report.contains("memory (resource_limits"),
            "{report}"
        );
    }
    // Network policy and peer isolation are established by test: every
    // unit has a network namespace of its own (pasta for `network =
    // allow`, an empty one for `deny` and for builds).
    for protection in ["network_policy", "peer_isolation"] {
        let line = line_of(report, protection);
        assert!(line.contains("instances present (tested)"), "{line}");
        assert!(line.contains("builds present (tested)"), "{line}");
    }
    assert!(!report.contains("PARTIAL"), "{report}");

    let otp = hub.operator(&["init-admin"]).ok().stdout.trim().to_owned();
    let dir;
    let alice;
    let users = |hub: &mut Hub| -> (String, PathBuf) {
        hub.login("admin", "admin", &otp, Some(ADMIN_PASSWORD), true)
            .ok();
        let made = hub
            .cli(
                "admin",
                None,
                &[
                    "--json",
                    "admin",
                    "users",
                    "create",
                    "alice",
                    "--role",
                    "publisher",
                ],
                None,
            )
            .ok();
        let user: serde_json::Value = serde_json::from_str(&made.stdout).unwrap();
        let alice_otp = user["one_time_password"].as_str().expect("shown once");
        hub.login("alice", "alice", alice_otp, Some(ALICE_PASSWORD), false)
            .ok();
        let dir = project(hub, "fastapi", SPACE);
        hub.cli("alice", Some(&dir), &["init"], None).ok();
        (hub.token("alice"), dir)
    };
    if limits_possible {
        // --- a normally booted host: the DEFAULT `isolation.require`, all
        // six protections, and the host is ready. No "unfit" warning. ---
        assert_eq!(check.code, 0, "{}", check.all());
        assert!(
            report.trim_end().ends_with("result: ready"),
            "with the default `isolation.require` this host must be ready:\n{report}"
        );
        assert!(!report.contains("MISSING"), "{report}");
        assert!(!report.contains("NOT FIT FOR UNTRUSTED CODE"), "{report}");
        // What was verified nowhere is still said.
        assert!(report.contains("Not verified anywhere"), "{report}");
        hub.start();
        assert!(
            !hub.log().contains("isolation.protection_missing"),
            "{}",
            hub.log()
        );
        (alice, dir) = users(&mut hub);
    } else {
        // --- this machine cannot enforce limits: with all six required
        // the host is not ready and says why, and nothing deploys ---
        assert_eq!(check.code, 1, "{}", check.all());
        assert!(report.contains("REQUIRED by isolation.require"), "{report}");
        assert!(report.trim_end().ends_with("problem(s) to fix"), "{report}");
        assert!(
            report.contains("NOT FIT FOR UNTRUSTED CODE ON THIS HOST"),
            "{report}"
        );
        hub.start();
        assert!(
            hub.log().contains("isolation.protection_missing"),
            "the Hub says at start what it will refuse:\n{}",
            hub.log()
        );
        (alice, dir) = users(&mut hub);
        let refused = hub.cli("alice", Some(&dir), &["deploy"], None);
        assert_ne!(refused.code, 0, "{}", refused.all());
        assert!(
            refused.all().contains("isolation.protection_missing"),
            "{}",
            refused.all()
        );
        assert!(
            refused.all().contains("resource_limits"),
            "{}",
            refused.all()
        );
        // The only thing missing is the limits.
        assert!(
            !refused.all().contains("network_policy") && !refused.all().contains("peer_isolation"),
            "{}",
            refused.all()
        );
        assert!(
            systemctl(&["list-units", "--no-legend", "openseat-i-*"])
                .trim()
                .is_empty(),
            "a refused deployment started a unit"
        );
        hub.stop();

        // --- an operator who requires everything but the limits ---
        eprintln!(
            "NOT VERIFIED HERE: a deployment with the default `isolation.require`: it needs \
             resource limits, which this host cannot enforce. Deploying with the other five."
        );
        let require = [
            "fs_isolation",
            "distinct_identity",
            "survives_hub_restart",
            "network_policy",
            "peer_isolation",
        ];
        let port = hub.port;
        std::fs::write(hub.config_path(), hub_config(&host, port, Some(&require))).unwrap();
        let check = hub.operator(&["check"]);
        assert_eq!(check.code, 0, "{}", check.all());
        assert!(
            check.stdout.trim_end().ends_with("result: ready"),
            "{}",
            check.stdout
        );
        hub.start();
    }

    // --- G-1 on the systemd backend: deploy, and the fixture answers ---
    let deployed = hub.cli("alice", Some(&dir), &["deploy"], None);
    assert_eq!(
        deployed.code,
        0,
        "{}\n--- the Hub's log ---\n{}",
        deployed.all(),
        hub.log()
    );
    assert!(
        deployed.all().contains("building environment"),
        "{}",
        deployed.all()
    );
    let answer = served(&hub, &alice);
    assert_eq!(answer["fixture"], "fastapi");
    assert_eq!(answer["version"], "1");
    let instance = answer["instance"]
        .as_str()
        .expect("the instance's id")
        .to_owned();

    // The instance is a unit of systemd, running as a user of the range
    // that is neither the Hub's nor root.
    let unit = format!("openseat-i-{instance}.service");
    let shown = systemctl(&[
        "show",
        &unit,
        "-p",
        "ActiveState",
        "-p",
        "User",
        "-p",
        "ControlGroup",
    ]);
    assert!(shown.contains("ActiveState=active"), "{shown}");
    let user: u32 = shown
        .lines()
        .find_map(|l| l.strip_prefix("User="))
        .and_then(|u| u.parse().ok())
        .unwrap_or_else(|| panic!("the unit has no numeric user: {shown}"));
    let [first, last] = host.isolation.uid_range;
    assert!((first..=last).contains(&user), "{shown}");
    assert_ne!(user, me);
    // The space's network setting is the default, `allow`: the instance
    // has a network namespace of its own, held by its network unit.
    let network = systemctl(&["show", &unit, "-p", "NetworkNamespacePath", "-p", "BindsTo"]);
    assert!(
        network.contains(&format!(
            "NetworkNamespacePath=/run/openseat-netns/i-{instance}"
        )),
        "{network}"
    );
    let network_unit = format!("openseat-n-i-{instance}.service");
    assert!(network.contains(&network_unit), "{network}");
    assert!(
        systemctl(&["show", &network_unit, "-p", "ActiveState"]).contains("ActiveState=active"),
        "the instance's network unit is not running"
    );
    // Nothing the unit shows holds the instance's environment.
    let all = systemctl(&["show", &unit]);
    assert!(
        !all.contains("OPENSEAT_VERSION"),
        "the environment is a unit property"
    );
    // The environment was built by a build unit and handed to the Hub.
    let envs: Vec<_> = std::fs::read_dir(host.server.data_dir.join("envs"))
        .unwrap()
        .map(|e| e.unwrap())
        .filter(|e| e.path().join("bin/python").exists())
        .collect();
    assert!(!envs.is_empty(), "no built environment");
    for env in &envs {
        let meta = env.metadata().unwrap();
        assert_eq!(meta.uid(), me, "a finished environment is the Hub's");
        assert_eq!(
            meta.mode() & 0o222,
            0,
            "a finished environment is read-only"
        );
    }

    // --- G-6: the Hub is killed; the unit is not; the Hub finds it again ---
    hub.kill();
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        systemctl(&["show", &unit, "-p", "ActiveState"]).contains("ActiveState=active"),
        "the instance ended with the Hub"
    );
    hub.start();
    let again = served(&hub, &alice);
    assert_eq!(
        again["instance"], instance,
        "the Hub serves from the instance that kept running"
    );
    hub.stop();
    // Units are not the Hub's children: they stay until the helper is
    // asked to stop them. The runner ends them after the tests.
}

#[test]
fn without_a_host_the_test_fails_unless_the_skip_is_asked_for_by_name() {
    let no_systemd = || Some("systemd is not this machine's service manager".to_owned());
    assert_eq!(host_tests_can_run(None, None), Ok(true));
    assert_eq!(host_tests_can_run(None, Some("1")), Ok(true));
    assert_eq!(host_tests_can_run(no_systemd(), Some("1")), Ok(false));
    for not_asked in [None, Some(""), Some("0"), Some("true")] {
        let err = host_tests_can_run(no_systemd(), not_asked).unwrap_err();
        assert!(err.contains("cannot run here"), "{not_asked:?}");
        assert!(err.contains(SKIP_VARIABLE));
    }
}
