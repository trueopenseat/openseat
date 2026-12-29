//! The Hub for real on the systemd backend: the `openseat-hub` binary, the
//! real `openseat-helper`, a real systemd, the `openseat` CLI, uv, R and
//! the package repositories. Every built-in content type is deployed and
//! served from a transient unit that runs as the space's user, in a
//! network namespace of its own, from an environment a build unit made
//! through the Hub's build proxy.
//!
//! Host tests. They need systemd as the service manager, the helper
//! listening on its socket, the helper's configuration file in
//! `OPENSEAT_HOST_CONFIG`, and to run as the Hub's user. Without systemd
//! or the helper they FAIL, unless `OPENSEAT_SKIP_HOST_TESTS=1` asks for
//! the skip by name: a security test that skips itself silently looks
//! like one that passed. `scripts/host-tests.sh` arranges all of it.
//!
//! The two R tests also need R, listed in the helper's configuration
//! with a package repository (the script writes both when it finds R; see
//! there for `OPENSEAT_TEST_R_REPOSITORY`). On a host without R they FAIL
//! and name `OPENSEAT_SKIP_R_TESTS`, which skips them aloud.
//!
//! The tests share the helper's data directory, so they run one at a
//! time, and each new test deletes its space when it is done.

mod common;

use common::{
    ADMIN_PASSWORD, Hub, computed_by_shiny, host_config, hub_config, missing_controllers, project,
};
use openseat_types::config::HubConfig;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const SKIP_VARIABLE: &str = "OPENSEAT_SKIP_HOST_TESTS";
const SKIP_R_VARIABLE: &str = "OPENSEAT_SKIP_R_TESTS";
const ALICE_PASSWORD: &str = "alice has a long password";
const SPACE: &str = "api-on-systemd";

/// Why this machine cannot run the test, or `None` when it can.
fn missing() -> Option<String> {
    if !Path::new("/run/systemd/system").is_dir() {
        return Some("systemd is not this machine's service manager".to_owned());
    }
    if std::env::var_os("OPENSEAT_HOST_CONFIG").is_none() {
        return Some("OPENSEAT_HOST_CONFIG names no test configuration".to_owned());
    }
    let socket = common::host_helper_socket();
    if !socket.exists() {
        return Some(format!(
            "openseat-helper is not listening on {}",
            socket.display()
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

fn my_user_id() -> u32 {
    std::fs::metadata("/proc/self").unwrap().uid()
}

/// The helper's configuration when the host tests run here, `None` when
/// they are skipped by name, and a failure otherwise.
fn host_or_skip() -> Option<HubConfig> {
    let skip = std::env::var(SKIP_VARIABLE).ok();
    match host_tests_can_run(missing(), skip.as_deref()) {
        Ok(true) => {}
        Ok(false) => return None,
        Err(why) => panic!("{why}"),
    }
    let host = host_config();
    let owner = std::fs::metadata(&host.server.data_dir)
        .expect("the helper's data directory")
        .uid();
    assert_eq!(
        my_user_id(),
        owner,
        "this test runs as the Hub's user, the owner of the data directory (user id {owner}); \
         use `scripts/host-tests.sh`"
    );
    Some(host)
}

/// Makes the first administrator while the Hub is stopped and returns the
/// one-time password. `None` when an earlier test of this run made the
/// account: the tests share the helper's data directory.
fn first_administrator(hub: &Hub) -> Option<String> {
    let made = hub.operator(&["init-admin"]);
    if made.code == 0 {
        return Some(made.stdout.trim().to_owned());
    }
    assert!(
        made.all().contains("already has an administrator"),
        "{}",
        made.all()
    );
    None
}

/// Signs the administrator in with the CLI: with the one-time password,
/// which is replaced on the way, or with the password an earlier test set.
fn sign_in_administrator(hub: &Hub, one_time_password: Option<&str>) {
    match one_time_password {
        Some(otp) => hub.login("admin", "admin", otp, Some(ADMIN_PASSWORD), true),
        None => hub.login("admin", "admin", ADMIN_PASSWORD, None, true),
    }
    .ok();
}

/// A started Hub on the systemd backend that deploys, with the
/// administrator signed in. It requires all six protections where the
/// host has them, and all but resource limits where the host's control
/// groups cannot enforce those; the FastAPI test shows what `check` and a
/// deployment say there.
fn serving_hub(host: &HubConfig) -> Hub {
    serving_hub_with(host, "")
}

/// As [`serving_hub`], with `more` added to the configuration.
fn serving_hub_with(host: &HubConfig, more: &str) -> Hub {
    let controllers = missing_controllers();
    let five = [
        "fs_isolation",
        "distinct_identity",
        "survives_hub_restart",
        "network_policy",
        "peer_isolation",
    ];
    let require = if controllers.is_empty() {
        None
    } else {
        eprintln!(
            "NOT VERIFIED HERE: resource limits of the units: this host's control groups have \
             no {} controller. Deploying with the other five protections required.",
            controllers.join(", ")
        );
        Some(&five[..])
    };
    if common::on_postgres() {
        // Each Hub has a new database there, and a data directory belongs to
        // the installation of one (`storage.installation_mismatch`).
        common::empty_host_data(&host.server.data_dir);
    }
    let mut hub = Hub::with_config(|_, port| format!("{}{more}", hub_config(host, port, require)));
    let check = hub.operator(&["check"]);
    assert_eq!(check.code, 0, "{}", check.all());
    let otp = first_administrator(&hub);
    hub.start();
    sign_in_administrator(&hub, otp.as_deref());
    hub
}

/// `openseat init` in a copy of a fixture; the type must be detected.
fn init(hub: &Hub, fixture: &str, space: &str) -> PathBuf {
    let dir = project(hub, fixture, space);
    let ran = hub.cli("admin", Some(&dir), &["init"], None).ok();
    let project_file = std::fs::read_to_string(dir.join("openseat.toml")).unwrap();
    assert!(
        project_file.contains(&format!("type = \"{fixture}\"")),
        "{project_file}\n{}",
        ran.all()
    );
    dir
}

/// Deploys a project. A failure shows the build's output, which the CLI
/// prints, and the Hub's log.
fn deploy(hub: &Hub, dir: &Path) -> common::Ran {
    let started = Instant::now();
    let deployed = hub.cli("admin", Some(dir), &["deploy"], None);
    assert_eq!(
        deployed.code,
        0,
        "{}\n--- the Hub's log ---\n{}",
        deployed.all(),
        hub.log()
    );
    eprintln!(
        "{}: the deployment took {:.1}s",
        dir.file_name().unwrap().to_string_lossy(),
        started.elapsed().as_secs_f64()
    );
    deployed
}

/// The space's one ready instance.
fn ready_instance(hub: &Hub, space: &str) -> String {
    let token = hub.token("admin");
    hub.wait_for("a ready instance", Duration::from_secs(60), || {
        let instances = hub
            .api(
                "GET",
                &format!("/api/v1/spaces/{space}/instances"),
                Some(&token),
                None,
            )
            .json();
        let ready: Vec<String> = instances["items"]
            .as_array()?
            .iter()
            .filter(|i| i["state"] == "ready")
            .filter_map(|i| i["id"].as_str().map(str::to_owned))
            .collect();
        (ready.len() == 1).then(|| ready[0].clone())
    })
}

/// What every instance on this backend must be, whatever it runs: a
/// running unit of systemd, as a user of the range that is neither the
/// Hub's nor root, in the network namespace its own network unit holds.
/// Returns the unit's user.
fn assert_sandboxed_unit(host: &HubConfig, instance: &str) -> u32 {
    let unit = common::host_unit('i', instance);
    let shown = systemctl(&[
        "show",
        &unit,
        "-p",
        "ActiveState",
        "-p",
        "User",
        "-p",
        "UMask",
        "-p",
        "NetworkNamespacePath",
        "-p",
        "BindsTo",
    ]);
    assert!(shown.contains("ActiveState=active"), "{shown}");
    let user: u32 = shown
        .lines()
        .find_map(|l| l.strip_prefix("User="))
        .and_then(|u| u.parse().ok())
        .unwrap_or_else(|| panic!("the unit has no numeric user: {shown}"));
    let [first, last] = host.isolation.uid_range;
    assert!((first..=last).contains(&user), "{shown}");
    assert_ne!(user, my_user_id());
    assert!(shown.contains("UMask=0007"), "{shown}");
    assert!(
        shown.contains(&format!(
            "NetworkNamespacePath={}/i-{instance}",
            common::host_prefix().netns_dir().display()
        )),
        "{shown}"
    );
    let network_unit = common::host_unit('n', &format!("i-{instance}"));
    assert!(shown.contains(&network_unit), "{shown}");
    assert!(
        systemctl(&["show", &network_unit, "-p", "ActiveState"]).contains("ActiveState=active"),
        "the instance's network unit is not running"
    );
    user
}

/// Deletes the space and waits until its instance's unit is gone, so
/// that the next test finds the host as this one found it.
fn delete_space(hub: &Hub, space: &str, instance: &str) {
    hub.cli("admin", None, &["delete", "--space", space, "--yes"], None)
        .ok();
    let unit = common::host_unit('i', instance);
    hub.wait_for(
        "the deleted space's unit to stop",
        Duration::from_secs(60),
        || {
            let state = systemctl(&["show", &unit, "-p", "ActiveState", "-p", "LoadState"]);
            (state.contains("ActiveState=inactive") || state.contains("LoadState=not-found"))
                .then_some(())
        },
    );
    // An instance that was stopped left at most its socket behind (R's
    // httpuv and Streamlit do not remove theirs). The helper removes it
    // and must not call that suspicious.
    match helper_log() {
        Some(log) => {
            let alarms: Vec<&str> = log
                .lines()
                .filter(|line| line.contains("\"suspicious\"") && line.contains(&unit))
                .collect();
            assert!(alarms.is_empty(), "{alarms:?}");
            assert!(log.contains(&unit), "the helper's log does not name {unit}");
        }
        None => eprintln!(
            "NOT VERIFIED HERE: that the helper logged nothing suspicious when {unit} stopped: \
             there is no helper.log beside the helper's configuration"
        ),
    }
}

/// The log of the helper `scripts/host-tests.sh` started: `helper.log`
/// beside its configuration.
fn helper_log() -> Option<String> {
    let config = std::env::var_os("OPENSEAT_HOST_CONFIG")?;
    std::fs::read_to_string(Path::new(&config).with_file_name("helper.log")).ok()
}

/// The environments in the helper's data directory that hold `marker`.
fn environments_with(host: &HubConfig, marker: &str) -> Vec<PathBuf> {
    std::fs::read_dir(host.server.data_dir.join("envs"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|env| env.join(marker).exists())
        .collect()
}

/// A finished environment is the Hub's and read-only, whoever built it.
fn assert_handed_over(env: &Path) {
    let meta = env.metadata().unwrap();
    assert_eq!(
        meta.uid(),
        my_user_id(),
        "a finished environment is the Hub's"
    );
    assert_eq!(
        meta.mode() & 0o222,
        0,
        "a finished environment is read-only"
    );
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
    let Some(host) = host_or_skip() else { return };
    let me = my_user_id();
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
    assert!(!report.contains("PENDING"), "{report}");

    let otp = first_administrator(&hub);
    let dir;
    let alice;
    let users = |hub: &mut Hub| -> (String, PathBuf) {
        sign_in_administrator(hub, otp.as_deref());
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
            systemctl(&["list-units", "--no-legend", &common::host_pattern('i')])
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
    let unit = common::host_unit('i', &instance);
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
            "NetworkNamespacePath={}/i-{instance}",
            common::host_prefix().netns_dir().display()
        )),
        "{network}"
    );
    let network_unit = common::host_unit('n', &format!("i-{instance}"));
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

const REBUILT: &str = "rebuilt-on-systemd";

/// Rewrites the platform an environment's record says it was built for,
/// as a host upgrade leaves it. A finished environment is read-only: its
/// directory and its record are opened for the write and closed again.
fn record_another_platform(env: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let record = env.join(".openseat-env.json");
    let mode = |path: &Path| path.metadata().unwrap().permissions().mode();
    let (dir_mode, file_mode) = (mode(env), mode(&record));
    let set = |path: &Path, mode: u32| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    set(env, dir_mode | 0o200);
    set(&record, file_mode | 0o200);
    let mut value: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&record).unwrap()).unwrap();
    value["platform"]["os_version"] = "0-before-the-upgrade".into();
    std::fs::write(&record, serde_json::to_vec(&value).unwrap()).unwrap();
    set(&record, file_mode);
    set(env, dir_mode);
}

#[test]
fn a_space_whose_platform_changed_serves_from_a_new_version_after_a_rebuild() {
    let Some(host) = host_or_skip() else { return };
    let mut hub = serving_hub(&host);
    let dir = init(&hub, "fastapi", REBUILT);
    let deployed = deploy(&hub, &dir);
    // The deployment's log names its environment by the start of its key.
    let prefix = deployed
        .all()
        .lines()
        .find_map(|line| {
            let rest = &line[line.find("environment ")? + "environment ".len()..];
            let word = rest.split_whitespace().next()?;
            (word.len() == 12 && word.chars().all(|c| c.is_ascii_hexdigit()))
                .then(|| word.to_owned())
        })
        .unwrap_or_else(|| panic!("no environment in the log:\n{}", deployed.all()));
    let env = std::fs::read_dir(host.server.data_dir.join("envs"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(&prefix)
        })
        .expect("the environment's directory");
    let token = hub.token("admin");
    let state = |hub: &Hub| {
        hub.api(
            "GET",
            &format!("/api/v1/spaces/{REBUILT}"),
            Some(&token),
            None,
        )
        .json()["state"]
            .clone()
    };

    // The host "was upgraded": the Hub finds the space's environment built
    // for another platform at its start.
    hub.stop();
    record_another_platform(&env);
    hub.start();
    assert_eq!(state(&hub), "platform_changed");

    let rebuilt = hub.cli("admin", None, &["admin", "rebuild", REBUILT], None);
    assert_eq!(
        rebuilt.code,
        0,
        "{}\n--- the Hub's log ---\n{}",
        rebuilt.all(),
        hub.log()
    );
    assert!(
        rebuilt.stdout.contains(&format!("{REBUILT}: succeeded")),
        "{}",
        rebuilt.all()
    );
    assert_ne!(state(&hub), "platform_changed");
    let bearer = format!("Bearer {token}");
    let deadline = Instant::now() + Duration::from_secs(60);
    let page = loop {
        let reply = hub.space(REBUILT, "GET", "/", &[("Authorization", &bearer)]);
        if reply.status == 200 || Instant::now() > deadline {
            break reply;
        }
        std::thread::sleep(Duration::from_millis(250));
    };
    assert_eq!(page.status, 200, "{}", page.text());
    assert_eq!(page.json()["version"], "2");
    let instance = ready_instance(&hub, REBUILT);
    assert_sandboxed_unit(&host, &instance);
    delete_space(&hub, REBUILT, &instance);
}

const SHINY_PYTHON: &str = "shiny-on-systemd";
const STREAMLIT: &str = "streamlit-on-systemd";
const SHINY_R: &str = "shiny-r-on-systemd";
const PLUMBER: &str = "plumber-on-systemd";

/// The headers of a WebSocket handshake a page of another site would send.
fn foreign_websocket(cookie: &str) -> [(&'static str, &str); 6] {
    [
        ("Cookie", cookie),
        ("Origin", "https://evil.example.com"),
        ("Connection", "Upgrade"),
        ("Upgrade", "websocket"),
        ("Sec-WebSocket-Version", "13"),
        ("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ=="),
    ]
}

/// Whether a version such as `3.13.1` is at least `major.minor`.
fn python_is_at_least(version: &str, major: u32, minor: u32) -> bool {
    let mut parts = version.split('.').map(|part| part.parse::<u32>().ok());
    match (parts.next().flatten(), parts.next().flatten()) {
        (Some(have_major), Some(have_minor)) => (have_major, have_minor) >= (major, minor),
        _ => false,
    }
}

/// An instance's socket, as the Hub's user sees it.
fn socket_of(instance: &str) -> std::fs::Metadata {
    let path = common::host_prefix()
        .run_dir()
        .join("i")
        .join(instance)
        .join(openseat_types::paths::SOCKET_NAME);
    std::fs::metadata(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

#[test]
fn a_shiny_for_python_space_serves_its_page_and_a_websocket_from_a_unit_in_its_own_network() {
    let Some(host) = host_or_skip() else { return };
    let mut hub = serving_hub(&host);
    let hub_jar = hub.browser_sign_in("admin", ADMIN_PASSWORD);

    let dir = init(&hub, "shiny-python", SHINY_PYTHON);
    deploy(&hub, &dir);
    let (page, jar) = hub.open_space(SHINY_PYTHON, "/", &hub_jar);
    assert_eq!(page.status, 200, "{}", page.text());
    assert!(page.text().contains("shiny"), "{}", page.text());
    assert!(jar.has("openseat_route"), "{:?}", page.headers);
    // A value the application computed, over a WebSocket that crosses the
    // Hub's proxy and the instance's Unix socket.
    assert_eq!(
        computed_by_shiny(&hub, SHINY_PYTHON, &jar, 6),
        "computed:42"
    );
    let cookie = jar.header();
    let foreign = hub.space(
        SHINY_PYTHON,
        "GET",
        "/websocket/",
        &foreign_websocket(&cookie),
    );
    assert_eq!(foreign.status, 403, "{}", foreign.text());

    let instance = ready_instance(&hub, SHINY_PYTHON);
    assert_sandboxed_unit(&host, &instance);
    assert!(socket_of(&instance).file_type().is_socket());

    // --- G-6 with a session: the Hub is killed, the unit is not, and the
    // returning browser is served by the same instance ---
    hub.kill();
    hub.start();
    assert_eq!(ready_instance(&hub, SHINY_PYTHON), instance);
    let returned = hub.space(
        SHINY_PYTHON,
        "GET",
        "/",
        &[("Accept", "text/html"), ("Cookie", &cookie)],
    );
    assert_eq!(returned.status, 200, "{}", returned.text());
    assert_eq!(
        computed_by_shiny(&hub, SHINY_PYTHON, &jar, 3),
        "computed:21"
    );
    delete_space(&hub, SHINY_PYTHON, &instance);
}

#[test]
fn a_streamlit_space_serves_its_page_and_health_through_the_socket_wrapper_in_a_unit() {
    let Some(host) = host_or_skip() else { return };
    // The fixture's lockfile was made for Python 3.13.
    let python = &host.interpreters.python[0];
    assert!(
        python_is_at_least(&python.version, 3, 13),
        "the Streamlit fixture needs Python 3.13 or newer, and the helper's configuration lists \
         {} at {}. Install one under /usr or /opt and name it in OPENSEAT_TEST_PYTHON for \
         `scripts/host-tests.sh`",
        python.version,
        python.path.display()
    );
    let hub = serving_hub(&host);
    let hub_jar = hub.browser_sign_in("admin", ADMIN_PASSWORD);

    let dir = init(&hub, "streamlit", STREAMLIT);
    deploy(&hub, &dir);
    let (page, jar) = hub.open_space(STREAMLIT, "/", &hub_jar);
    assert_eq!(page.status, 200, "{}", page.text());
    assert!(
        page.text().to_lowercase().contains("streamlit"),
        "{}",
        page.text()
    );
    let cookie = jar.header();
    let health = hub.space(STREAMLIT, "GET", "/_stcore/health", &[("Cookie", &cookie)]);
    assert_eq!(health.status, 200, "{}", health.text());
    assert_eq!(health.text().trim(), "ok");

    let instance = ready_instance(&hub, STREAMLIT);
    assert_sandboxed_unit(&host, &instance);
    // The wrapper binds the socket itself, under the unit's file mode
    // mask: nobody outside the space's group and the Hub may connect.
    let socket = socket_of(&instance);
    assert!(socket.file_type().is_socket());
    assert_eq!(socket.mode() & 0o007, 0, "{:o}", socket.mode());
    // The build unit's environment holds the wrapper, written by the Hub.
    let envs = environments_with(&host, "openseat/run-streamlit.py");
    assert!(!envs.is_empty(), "no environment holds the wrapper");
    for env in &envs {
        assert_handed_over(env);
        assert_eq!(
            std::fs::read_to_string(env.join("openseat/run-streamlit.py")).unwrap(),
            openseat_content::RUN_STREAMLIT.text
        );
    }
    delete_space(&hub, STREAMLIT, &instance);
}

/// Whether the R tests run: yes when the helper's configuration lists an
/// R, no with the skip variable, and otherwise a failure that names it.
fn r_tests_can_run(host: &HubConfig, skip: Option<&str>) -> Result<bool, String> {
    let why = if host.interpreters.r.is_empty() {
        "the helper's configuration lists no R (`[[interpreters.r]]`)"
    } else if host.repositories.r.is_none() {
        "the helper's configuration names no R package repository (`repositories.r`)"
    } else {
        return Ok(true);
    };
    if skip == Some("1") {
        eprintln!(
            "SKIPPED: the R tests on the systemd backend did not run: {why} ({SKIP_R_VARIABLE}=1)"
        );
        return Ok(false);
    }
    Err(format!(
        "the R tests on the systemd backend cannot run here: {why}. Install R (on Ubuntu: \
         `apt-get install r-base-core r-base-dev`) and run `scripts/host-tests.sh`, which \
         then lists it, or set {SKIP_R_VARIABLE}=1 where it is acceptable and visible that R \
         content is not tested in the sandbox"
    ))
}

/// The host for an R test, or `None` when the test is skipped by name.
fn host_with_r_or_skip() -> Option<HubConfig> {
    let host = host_or_skip()?;
    let skip = std::env::var(SKIP_R_VARIABLE).ok();
    match r_tests_can_run(&host, skip.as_deref()) {
        Ok(true) => Some(host),
        Ok(false) => None,
        Err(why) => panic!("{why}"),
    }
}

/// `init` for an R fixture. The project asks for the R that is installed,
/// whatever version the lockfile was written with.
fn init_r(hub: &Hub, host: &HubConfig, fixture: &str, space: &str) -> PathBuf {
    let dir = init(hub, fixture, space);
    assert!(dir.join(".Rprofile").is_file(), "the fixture has a profile");
    let path = dir.join("openseat.toml");
    let mut file: toml::Table = std::fs::read_to_string(&path).unwrap().parse().unwrap();
    file["runtime"].as_table_mut().unwrap().insert(
        "r".to_owned(),
        host.interpreters.r[0].version.clone().into(),
    );
    std::fs::write(&path, file.to_string()).unwrap();
    dir
}

/// Deploys an R project. When the build fails, the reason is most often
/// the repository, so the message says how one is chosen.
fn deploy_r(hub: &Hub, host: &HubConfig, dir: &Path) {
    let deployed = hub.cli("admin", Some(dir), &["deploy"], None);
    assert_eq!(
        deployed.code,
        0,
        "the deployment failed. R packages come from {} through the build proxy; set \
         OPENSEAT_TEST_R_REPOSITORY to an https repository that holds the versions in the \
         fixture's renv.lock, and OPENSEAT_TEST_RENV_VERSION to the renv version it holds, \
         for `scripts/host-tests.sh`:\n{}\n--- the Hub's log ---\n{}",
        host.repositories.r.as_deref().unwrap_or("nowhere"),
        deployed.all(),
        hub.log()
    );
    assert!(
        deployed.all().contains("building environment")
            || deployed.all().contains("the environment exists already"),
        "{}",
        deployed.all()
    );
}

/// The one R library a build unit restored from the fixture's `renv.lock`
/// (the library holds exactly the packages the lockfile names, beside
/// renv's own records), with `package`: complete, with both launch
/// scripts, the Hub's and read-only.
/// Other R libraries may hold the same package: the lockfiles of the
/// document fixtures list `shiny` too.
fn assert_r_environment(host: &HubConfig, fixture: &str, package: &str, others: &[&str]) {
    let lock: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(common::fixture(fixture).join("renv.lock")).unwrap(),
    )
    .unwrap();
    let locked: std::collections::BTreeSet<String> = lock["Packages"]
        .as_object()
        .expect("the lockfile lists packages")
        .keys()
        .cloned()
        .collect();
    let envs: Vec<PathBuf> = environments_with(host, &format!("library/{package}/DESCRIPTION"))
        .into_iter()
        .filter(|env| {
            let installed: std::collections::BTreeSet<String> =
                std::fs::read_dir(env.join("library"))
                    .unwrap()
                    .flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    // renv's own records, such as `.renv`.
                    .filter(|name| !name.starts_with('.'))
                    .collect();
            installed == locked
        })
        .collect();
    assert_eq!(envs.len(), 1, "{envs:?}");
    let env = &envs[0];
    assert_handed_over(env);
    for other in others {
        assert!(
            env.join("library")
                .join(other)
                .join("DESCRIPTION")
                .is_file(),
            "{other} is not in {}",
            env.display()
        );
    }
    for script in [openseat_content::RUN_SHINY_R, openseat_content::RUN_PLUMBER] {
        let path = env.join("openseat").join(script.file_name);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), script.text);
    }
}

#[test]
fn a_shiny_for_r_space_is_restored_in_a_build_unit_and_served_with_its_websocket_from_a_unit() {
    let Some(host) = host_with_r_or_skip() else {
        return;
    };
    let hub = serving_hub(&host);
    let hub_jar = hub.browser_sign_in("admin", ADMIN_PASSWORD);

    let dir = init_r(&hub, &host, "shiny-r", SHINY_R);
    let started = Instant::now();
    deploy_r(&hub, &host, &dir);
    eprintln!(
        "shiny-r on systemd: the deployment took {:.1}s",
        started.elapsed().as_secs_f64()
    );

    let (page, jar) = hub.open_space(SHINY_R, "/", &hub_jar);
    assert_eq!(page.status, 200, "{}", page.text());
    assert!(page.text().contains("shiny"), "{}", page.text());
    assert!(jar.has("openseat_route"), "{:?}", page.headers);
    let cookie = jar.header();
    let script = hub.space(
        SHINY_R,
        "GET",
        "/shared/shiny.min.js",
        &[("Cookie", &cookie)],
    );
    assert_eq!(script.status, 200);
    // The bundle carries a `.Rprofile`. It did not run when R started.
    assert_eq!(
        computed_by_shiny(&hub, SHINY_R, &jar, 6),
        "computed:42 profile:not run"
    );
    let foreign = hub.space(SHINY_R, "GET", "/websocket/", &foreign_websocket(&cookie));
    assert_eq!(foreign.status, 403, "{}", foreign.text());

    let instance = ready_instance(&hub, SHINY_R);
    assert_sandboxed_unit(&host, &instance);
    // httpuv made the socket with the unit's file mode mask.
    let socket = socket_of(&instance);
    assert!(socket.file_type().is_socket());
    assert_eq!(socket.mode() & 0o007, 0, "{:o}", socket.mode());
    assert_r_environment(&host, "shiny-r", "shiny", &["httpuv", "later", "Rcpp"]);
    delete_space(&hub, SHINY_R, &instance);
}

#[test]
fn a_plumber_space_is_restored_in_a_build_unit_and_answers_with_json_from_a_unit() {
    let Some(host) = host_with_r_or_skip() else {
        return;
    };
    let hub = serving_hub(&host);
    let bearer = format!("Bearer {}", hub.token("admin"));
    let get = |path: &str| hub.space(PLUMBER, "GET", path, &[("Authorization", &bearer)]);

    let dir = init_r(&hub, &host, "plumber", PLUMBER);
    let started = Instant::now();
    deploy_r(&hub, &host, &dir);
    eprintln!(
        "plumber on systemd: the deployment took {:.1}s",
        started.elapsed().as_secs_f64()
    );

    let root = get("/");
    assert_eq!(root.status, 200, "{}", root.text());
    assert_eq!(
        root.json(),
        serde_json::json!({"fixture": "plumber", "answer": 42, "profile": "not run"})
    );
    let sum = get("/sum?a=2&b=40");
    assert_eq!(sum.json(), serde_json::json!({"sum": 42}), "{}", sum.text());
    assert_eq!(get("/nothing-here").status, 404);

    let instance = ready_instance(&hub, PLUMBER);
    assert_sandboxed_unit(&host, &instance);
    let socket = socket_of(&instance);
    assert!(socket.file_type().is_socket());
    assert_eq!(socket.mode() & 0o007, 0, "{:o}", socket.mode());
    assert_r_environment(&host, "plumber", "plumber", &["httpuv", "jsonlite"]);
    delete_space(&hub, PLUMBER, &instance);
}

// ------------------------------------------------------------- jobs

/// A fixture of the repository's `tests/fixtures`, copied whole into a
/// project directory named after the space.
fn job_project(hub: &Hub, fixture: &str, space: &str) -> PathBuf {
    fn copy(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let target = to.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy(&entry.path(), &target);
            } else {
                std::fs::copy(entry.path(), target).unwrap();
            }
        }
    }
    let dir = hub.dir.path().join("projects").join(space);
    copy(
        &Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures")
            .join(fixture),
        &dir,
    );
    dir
}

/// Sets `[table] key = value` in the project file.
fn set_in_project(dir: &Path, table: &str, key: &str, value: impl Into<toml::Value>) {
    let path = dir.join("openseat.toml");
    let mut file: toml::Table = std::fs::read_to_string(&path).unwrap().parse().unwrap();
    file.entry(table.to_owned())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut()
        .unwrap()
        .insert(key.to_owned(), value.into());
    std::fs::write(&path, file.to_string()).unwrap();
}

fn admin_api(hub: &Hub, method: &str, path: &str) -> common::Reply {
    hub.api(method, path, Some(&hub.token("admin")), None)
}

fn run_record(hub: &Hub, id: &str) -> serde_json::Value {
    let reply = admin_api(hub, "GET", &format!("/api/v1/runs/{id}"));
    assert_eq!(reply.status, 200, "{}", reply.text());
    reply.json()
}

/// Asks for a run and waits until its unit runs.
fn start_run(hub: &Hub, space: &str) -> String {
    let reply = admin_api(hub, "POST", &format!("/api/v1/spaces/{space}/runs"));
    assert_eq!(reply.status, 202, "{}", reply.text());
    let id = reply.json()["id"].as_str().unwrap().to_owned();
    hub.wait_for("the run to start", Duration::from_secs(60), || {
        (run_record(hub, &id)["state"] == "running").then_some(())
    });
    // A run is `running` in the database before its unit is asked for. A
    // Hub that is stopped between the two never starts the unit, and the
    // run ends as `lost`. The tests here stop the Hub while a unit runs,
    // so they wait for the unit, or for a run that is already over.
    hub.wait_for("the run's unit", Duration::from_secs(60), || {
        let active = systemctl(&[
            "list-units",
            "--no-legend",
            "--state=active",
            &common::host_pattern('r'),
        ]);
        (!active.trim().is_empty() || run_record(hub, &id)["state"] != "running").then_some(())
    });
    id
}

fn run_over(hub: &Hub, id: &str) -> serde_json::Value {
    hub.wait_for("the run to end", Duration::from_secs(120), || {
        let run = run_record(hub, id);
        (!matches!(run["state"].as_str(), Some("queued" | "running"))).then_some(run)
    })
}

fn delete_job_space(hub: &Hub, space: &str) {
    hub.cli("admin", None, &["delete", "--space", space, "--yes"], None)
        .ok();
}

#[test]
fn a_script_runs_in_a_unit_and_its_end_is_recorded_also_when_the_hub_was_stopped() {
    let Some(host) = host_or_skip() else {
        return;
    };
    let mut hub = serving_hub(&host);
    let space = "script-on-systemd";
    let dir = hub.dir.path().join("projects").join(space);
    std::fs::create_dir_all(&dir).unwrap();
    let write = |text: &str| std::fs::write(dir.join("main.sh"), text).unwrap();

    // --- a run in a unit of the space's user ---
    write("echo \"MARK as $(id -u) home $HOME\"\nls /home 2>&1 | head -3\n");
    let ran = hub.cli("admin", Some(&dir), &["init"], None).ok();
    let project_file = std::fs::read_to_string(dir.join("openseat.toml")).unwrap();
    assert!(
        project_file.contains("type = \"script-bash\""),
        "{project_file}\n{}",
        ran.all()
    );
    deploy(&hub, &dir);
    let ran = hub
        .cli("admin", Some(&dir), &["run", "--follow"], None)
        .ok();
    let line = ran
        .stdout
        .lines()
        .find(|line| line.starts_with("MARK as "))
        .unwrap_or_else(|| panic!("{}", ran.all()));
    let uid: u32 = line.split_whitespace().nth(2).unwrap().parse().unwrap();
    assert!(
        (host.isolation.uid_range[0]..=host.isolation.uid_range[1]).contains(&uid),
        "the run was user {uid}"
    );
    assert_ne!(uid, my_user_id());
    assert!(line.ends_with("home /tmp/home"), "{line}");

    // --- G-3: the Hub is stopped during a run and started after it ended ---
    write("echo going\nsleep 5\necho gone\nexit 3\n");
    deploy(&hub, &dir);
    let id = start_run(&hub, space);
    hub.stop();
    std::thread::sleep(Duration::from_secs(9));
    hub.start();
    let run = run_over(&hub, &id);
    assert_eq!(run["state"], "failed", "{run}");
    assert_eq!(run["exit_code"], 3, "{run}");
    assert_eq!(run["reason"], "run.failed", "{run}");
    let log = hub.cli("admin", None, &["runs", "log", &id], None).ok();
    assert!(log.stdout.contains("gone"), "{}", log.stdout);

    // --- G-3: the time limit holds while the Hub is stopped ---
    write("echo going\nsleep 300\n");
    set_in_project(&dir, "job", "run_timeout", "4s");
    deploy(&hub, &dir);
    let id = start_run(&hub, space);
    hub.stop();
    std::thread::sleep(Duration::from_secs(8));
    // systemd ended the unit; nobody was there to ask it to.
    let units = systemctl(&[
        "list-units",
        "--no-legend",
        "--state=active",
        &common::host_pattern('r'),
    ]);
    assert!(units.trim().is_empty(), "{units}");
    hub.start();
    let run = run_over(&hub, &id);
    assert_eq!(run["state"], "timed_out", "{run}");
    assert_eq!(run["reason"], "run.timed_out", "{run}");

    delete_job_space(&hub, space);
}

/// [5.2d2, C141] "Runs have no moving deadline" on SQLite: an installation
/// with one node has no janitor and no deadline. A job goes on while the
/// Hub is stopped for longer than the default grace of a cluster
/// (5 minutes), the Hub started again records the job's own end, and the
/// run's unit has no timer of a deadline. Runs on a booted host only.
#[test]
fn on_sqlite_a_run_has_no_moving_deadline_and_goes_on_while_the_hub_is_stopped_beyond_the_grace() {
    let Some(host) = host_or_skip() else {
        return;
    };
    if common::on_postgres() {
        eprintln!("skipped: this test is for SQLite; the database is PostgreSQL");
        return;
    }
    let mut hub = serving_hub(&host);
    let space = "no-deadline-on-sqlite";
    let dir = hub.dir.path().join("projects").join(space);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("main.sh"),
        "echo going\nsleep 320\necho gone\nexit 4\n",
    )
    .unwrap();
    hub.cli("admin", Some(&dir), &["init"], None).ok();
    deploy(&hub, &dir);
    let id = start_run(&hub, space);
    // The first deadline is armed right after the unit starts, if it is
    // armed at all: give it the time it would need.
    std::thread::sleep(Duration::from_secs(5));
    let timers = systemctl(&["list-timers", "--all", "--no-legend", "dl-*"]);
    assert!(timers.trim().is_empty(), "a timer of a deadline: {timers}");
    hub.stop();
    std::thread::sleep(Duration::from_secs(310));
    // The job is still going: nothing stopped it.
    let units = systemctl(&[
        "list-units",
        "--no-legend",
        "--state=active",
        &common::host_pattern('r'),
    ]);
    assert!(!units.trim().is_empty(), "the run's unit was stopped");
    let timers = systemctl(&["list-timers", "--all", "--no-legend", "dl-*"]);
    assert!(timers.trim().is_empty(), "a timer of a deadline: {timers}");
    hub.start();
    let run = run_over(&hub, &id);
    assert_eq!(run["state"], "failed", "{run}");
    assert_eq!(run["exit_code"], 4, "{run}");
    assert_eq!(run["reason"], "run.failed", "{run}");
    delete_job_space(&hub, space);
}

/// [5.2d2, C141, C91] On PostgreSQL with the shortest grace (2 minutes),
/// the Hub of a node is killed alone while a job runs, and the unit goes
/// on without it. Nobody extends the deadline, so the host stops the unit
/// at the last deadline: within 2 minutes of the last heartbeat plus the
/// stop. The Hub started again finds the run ended with the mark
/// `deadline` and records it `lost` with the detail `deadline`; `retries`
/// does not apply to a run of a Hub that was never silent for the whole
/// wait, so no second run is looked for here. Runs on a booted host
/// only; the same line on two nodes (the retry on the other node) needs
/// a cluster of units, which the harness does not make.
#[test]
fn on_postgres_a_run_whose_hub_was_killed_is_stopped_at_its_deadline_and_recorded_with_it() {
    let Some(host) = host_or_skip() else {
        return;
    };
    if !common::on_postgres() {
        eprintln!("skipped: this test needs PostgreSQL");
        return;
    }
    let mut hub = serving_hub_with(
        &host,
        "\n[cluster]\nnode_timeout = \"25s\"\nrun_grace = \"2m\"\n",
    );
    let space = "deadline-on-systemd";
    let dir = hub.dir.path().join("projects").join(space);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("main.sh"), "echo going\nsleep 600\n").unwrap();
    hub.cli("admin", Some(&dir), &["init"], None).ok();
    deploy(&hub, &dir);
    let id = start_run(&hub, space);
    std::thread::sleep(Duration::from_secs(5));
    let timers = systemctl(&["list-timers", "--all", "--no-legend", "dl-*"]);
    assert!(!timers.trim().is_empty(), "no timer of a deadline");

    hub.kill();
    let killed = Instant::now();
    // The last deadline is at most the grace after the last heartbeat,
    // and the stop takes a moment.
    let mut ended = false;
    while killed.elapsed() < Duration::from_secs(150) {
        let units = systemctl(&[
            "list-units",
            "--no-legend",
            "--state=active",
            &common::host_pattern('r'),
        ]);
        if units.trim().is_empty() {
            ended = true;
            break;
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    assert!(ended, "the unit was not stopped at its deadline");
    hub.start();
    let run = run_over(&hub, &id);
    assert_eq!(run["state"], "lost", "{run}");
    assert_eq!(run["reason"], "run.lost", "{run}");
    delete_job_space(&hub, space);
}

/// The timers of deadlines bound to the unit of an instance.
fn instance_timers(instance: &str) -> String {
    systemctl(&[
        "list-timers",
        "--all",
        "--no-legend",
        &format!("dl-{}-i-{instance}-*", common::host_prefix().name()),
    ])
}

/// [5.2d3, C75, C91] On PostgreSQL an instance of a space whose project
/// says `nodes = "one"` has a timer of a deadline in the service manager
/// as soon as it is ready, and an instance of another space has none. A
/// version deployed after the space was set to one node has one too.
/// Runs on a booted host only.
#[test]
fn on_postgres_an_instance_of_a_space_on_one_node_has_a_deadline_and_another_has_none() {
    let Some(host) = host_or_skip() else {
        return;
    };
    if !common::on_postgres() {
        eprintln!("skipped: this test needs PostgreSQL");
        return;
    }
    let hub = serving_hub_with(
        &host,
        "\n[cluster]\nnode_timeout = \"25s\"\nrun_grace = \"2m\"\n",
    );
    let single = init(&hub, "fastapi", "single-on-systemd");
    set_in_project(&single, "capacity", "nodes", "one");
    deploy(&hub, &single);
    let plain = init(&hub, "fastapi", "plain-on-systemd");
    deploy(&hub, &plain);
    let one = ready_instance(&hub, "single-on-systemd");
    let any = ready_instance(&hub, "plain-on-systemd");
    // The first deadline is armed as the instance starts; the Hub's next
    // round, at most a minute later, moves it.
    hub.wait_for("a timer of a deadline", Duration::from_secs(70), || {
        (!instance_timers(&one).trim().is_empty()).then_some(())
    });
    assert!(
        instance_timers(&any).trim().is_empty(),
        "a timer for an instance of a space on any node: {}",
        instance_timers(&any)
    );
    // A space that was on any node and is set to one has a timer for the
    // instance of the version deployed after.
    set_in_project(&plain, "capacity", "nodes", "one");
    deploy(&hub, &plain);
    let later = ready_instance(&hub, "plain-on-systemd");
    hub.wait_for("a timer of a deadline", Duration::from_secs(70), || {
        (!instance_timers(&later).trim().is_empty()).then_some(())
    });
    delete_job_space(&hub, "single-on-systemd");
    delete_job_space(&hub, "plain-on-systemd");
}

/// [5.2d3, C75, C91, C95] On PostgreSQL with the shortest grace the Hub of
/// a node that holds a space on one node is killed alone. Nobody extends
/// the deadline of the instance, so the host stops its unit within the
/// grace and the stop, and the Hub started again finds it gone. Runs on a
/// booted host only. The
/// line with a second node, where the other node's instance starts only
/// after the unit is gone, needs units of two nodes on one host, which
/// this harness does not make: the harness's `cluster_limits` has the
/// timing with the process backend, and this test the unit.
#[test]
fn on_postgres_the_instance_of_a_space_on_one_node_whose_hub_was_killed_is_stopped_at_its_deadline()
{
    let Some(host) = host_or_skip() else {
        return;
    };
    if !common::on_postgres() {
        eprintln!("skipped: this test needs PostgreSQL");
        return;
    }
    let mut hub = serving_hub_with(
        &host,
        "\n[cluster]\nnode_timeout = \"25s\"\nrun_grace = \"2m\"\n",
    );
    let space = "single-killed-on-systemd";
    let dir = init(&hub, "fastapi", space);
    set_in_project(&dir, "capacity", "nodes", "one");
    deploy(&hub, &dir);
    let instance = ready_instance(&hub, space);
    hub.wait_for("a timer of a deadline", Duration::from_secs(70), || {
        (!instance_timers(&instance).trim().is_empty()).then_some(())
    });
    let unit = common::host_unit('i', &instance);

    hub.kill();
    let killed = Instant::now();
    let mut ended = false;
    while killed.elapsed() < Duration::from_secs(150) {
        if !systemctl(&["is-active", &unit]).trim().eq("active") {
            ended = true;
            break;
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    assert!(ended, "the unit was not stopped at its deadline");
    hub.start();
    delete_job_space(&hub, space);
}

#[test]
fn a_document_is_rendered_in_a_unit_and_served_and_hostile_output_is_refused() {
    let Some(host) = host_or_skip() else {
        return;
    };
    if !host
        .tools
        .installed
        .iter()
        .any(|tool| tool.name == "quarto")
    {
        eprintln!(
            "SKIPPED: the document test on systemd did not run: the helper's configuration \
             lists no tool `quarto`. Set OPENSEAT_TEST_QUARTO for scripts/host-tests.sh."
        );
        return;
    }
    let hub = serving_hub(&host);
    let bearer = format!("Bearer {}", hub.token("admin"));
    let get =
        |space: &str, path: &str| hub.space(space, "GET", path, &[("Authorization", &bearer)]);

    // --- G-4: rendered by the deployment, in the run sandbox, and served ---
    let space = "document-on-systemd";
    let dir = job_project(&hub, "quarto-markdown", space);
    hub.cli("admin", Some(&dir), &["init"], None).ok();
    deploy(&hub, &dir);
    let page = get(space, "/");
    assert_eq!(page.status, 200, "{}", page.text());
    assert!(page.text().contains("OPENSEAT_FIXTURE quarto-markdown"));
    assert_eq!(page.header("x-content-type-options"), Some("nosniff"));
    assert_eq!(page.header("cache-control"), Some("private, no-cache"));
    assert_eq!(get(space, "/extra/").status, 200);
    for path in ["/../../etc/passwd", "/%2e%2e/%2e%2e/etc/passwd"] {
        let reply = get(space, path);
        assert!(
            matches!(reply.status, 400 | 404),
            "{path}: {}",
            reply.status
        );
        assert!(!reply.text().contains("root:"));
    }
    // The published files are the Hub's and nobody writes them.
    let output = admin_api(&hub, "GET", &format!("/api/v1/spaces/{space}/outputs")).json();
    let id = output["items"][0]["id"].as_str().unwrap().to_owned();
    let mut found = Vec::new();
    fn find(dir: &Path, name: &str, found: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            if entry.file_name().to_string_lossy() == name {
                found.push(entry.path());
            } else if entry.file_type().is_ok_and(|t| t.is_dir()) {
                find(&entry.path(), name, found);
            }
        }
    }
    find(&host.server.data_dir.join("outputs"), &id, &mut found);
    let tree = found.first().expect("the output is on disk");
    let report = std::fs::metadata(tree.join("report.html")).unwrap();
    assert_eq!(report.uid(), my_user_id());
    assert_eq!(report.mode() & 0o222, 0, "{:o}", report.mode());

    // --- G-5: hostile output ---
    let hostile = "hostile-on-systemd";
    let hostile_dir = job_project(&hub, "hostile-output", hostile);
    hub.cli("admin", Some(&hostile_dir), &["init"], None).ok();
    let plant = |what: &str| {
        let mut env = toml::Table::new();
        env.insert("HOSTILE".to_owned(), what.into());
        set_in_project(&hostile_dir, "launch", "env", env);
    };
    plant("nothing");
    deploy(&hub, &hostile_dir);
    assert!(
        get(hostile, "/")
            .text()
            .contains("OPENSEAT_FIXTURE hostile-output")
    );
    let passwd = std::fs::read("/etc/passwd").unwrap();
    for what in ["link", "pipe"] {
        plant(what);
        let failed = hub.cli("admin", Some(&hostile_dir), &["deploy"], None);
        assert_eq!(failed.code, 1, "{what}: {}", failed.all());
        let runs = admin_api(&hub, "GET", &format!("/api/v1/spaces/{hostile}/runs")).json();
        let run = &runs["items"][0];
        assert_eq!(run["state"], "failed", "{what}: {run}");
        assert_eq!(run["reason"], "run.output_refused", "{what}: {run}");
        assert_eq!(get(hostile, "/passwd").status, 404);
        assert_eq!(get(hostile, "/pipe").status, 404);
    }
    assert!(
        get(hostile, "/")
            .text()
            .contains("OPENSEAT_FIXTURE hostile-output")
    );
    assert_eq!(std::fs::read("/etc/passwd").unwrap(), passwd);

    delete_job_space(&hub, hostile);
    delete_job_space(&hub, space);
}

/// One instance per user on this backend: each user's unit is told who
/// its user is, and a restarted Hub finds each user's unit again.
#[test]
fn each_user_is_served_from_a_unit_of_their_own_that_survives_a_restart_of_the_hub() {
    const PER_USER: &str = "per-user-on-systemd";
    let Some(host) = host_or_skip() else { return };
    let mut hub = serving_hub(&host);
    // The tests of one run share the data directory: names of this test.
    let users = [format!("pu-a-{}", hub.port), format!("pu-b-{}", hub.port)];
    for name in &users {
        let made = hub
            .cli(
                "admin",
                None,
                &[
                    "--json", "admin", "users", "create", name, "--role", "viewer",
                ],
                None,
            )
            .ok();
        let user: serde_json::Value = serde_json::from_str(&made.stdout).unwrap();
        let otp = user["one_time_password"].as_str().unwrap();
        hub.login(
            name,
            name,
            otp,
            Some("a long password of a test user"),
            false,
        )
        .ok();
    }

    let dir = project(&hub, "per-user", PER_USER);
    hub.cli("admin", Some(&dir), &["init"], None).ok();
    set_in_project(&dir, "session", "identity", "start");
    deploy(&hub, &dir);
    for name in &users {
        hub.cli(
            "admin",
            None,
            &[
                "access", "grant", "--user", name, "--role", "viewer", "--space", PER_USER,
            ],
            None,
        )
        .ok();
    }

    let seen = |hub: &Hub, user: &str| {
        let bearer = format!("Bearer {}", hub.token(user));
        hub.wait_for("the user's instance", Duration::from_secs(90), || {
            let reply = hub.space(PER_USER, "GET", "/", &[("Authorization", &bearer)]);
            (reply.status == 200).then(|| reply.json())
        })
    };
    let mut instances = Vec::new();
    for name in &users {
        let said = seen(&hub, name);
        assert_eq!(said["user"], name.as_str(), "{said}");
        let instance = said["instance"].as_str().unwrap().to_owned();
        assert_sandboxed_unit(&host, &instance);
        instances.push(instance);
    }
    assert_ne!(instances[0], instances[1]);

    // --- a restarted Hub gives each user the unit they had ---
    hub.stop();
    hub.start();
    for (name, instance) in users.iter().zip(&instances) {
        let said = seen(&hub, name);
        assert_eq!(said["user"], name.as_str(), "{said}");
        assert_eq!(said["instance"], instance.as_str(), "{said}");
        assert_sandboxed_unit(&host, instance);
    }

    hub.cli(
        "admin",
        None,
        &["delete", "--space", PER_USER, "--yes"],
        None,
    )
    .ok();
    for instance in &instances {
        let unit = common::host_unit('i', instance);
        hub.wait_for("the units to stop", Duration::from_secs(60), || {
            let state = systemctl(&["show", &unit, "-p", "ActiveState", "-p", "LoadState"]);
            (state.contains("ActiveState=inactive") || state.contains("LoadState=not-found"))
                .then_some(())
        });
    }
}

#[test]
fn the_streamlit_fixture_is_refused_a_python_older_than_its_lockfile() {
    assert!(python_is_at_least("3.13.18", 3, 13));
    assert!(python_is_at_least("3.14", 3, 13));
    assert!(python_is_at_least("4.0.0", 3, 13));
    for older in ["3.12.3", "3.9", "2.7.18", "", "3", "three.13"] {
        assert!(!python_is_at_least(older, 3, 13), "{older}");
    }
}

#[test]
fn a_host_without_r_fails_the_r_tests_unless_the_skip_is_said_aloud() {
    let mut host = HubConfig::parse(
        "[server]\nhub_host = \"hub.example\"\n[content]\nmode = \"subdomain\"\n\
         domain = \"apps.example\"\n\
         [[interpreters.python]]\nversion = \"3.13\"\npath = \"/usr/bin/python3.13\"\n",
    )
    .unwrap_or_else(|e| panic!("{}", e.message));
    let without = |host: &HubConfig, part: &str| {
        assert_eq!(r_tests_can_run(host, Some("1")), Ok(false));
        for not_asked in [None, Some(""), Some("0"), Some("true")] {
            let why = r_tests_can_run(host, not_asked).unwrap_err();
            assert!(why.contains(part), "{why}");
            assert!(why.contains("OPENSEAT_SKIP_R_TESTS=1"), "{why}");
        }
    };
    without(&host, "lists no R");
    host.interpreters
        .r
        .push(openseat_types::config::Interpreter {
            version: "4.3.3".into(),
            path: "/usr/bin/R".into(),
        });
    without(&host, "names no R package repository");
    host.repositories.r = Some("https://packages.example/cran".into());
    // With R and a repository the tests run, whatever the variable says.
    assert_eq!(r_tests_can_run(&host, None), Ok(true));
    assert_eq!(r_tests_can_run(&host, Some("1")), Ok(true));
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

const FLASK: &str = "flask-on-systemd";
const TYPES_DIR: &str = "/run/openseat-test-types";

/// G-9 on the systemd backend: a type the operator defined runs in the
/// same sandbox as a built-in one, and a reload does not disturb its unit.
#[test]
fn a_flask_space_of_an_operator_type_runs_in_a_sandboxed_unit_and_a_reload_leaves_it_running() {
    use std::os::unix::fs::PermissionsExt;
    let Some(host) = host_or_skip() else { return };
    let controllers = missing_controllers();
    let five = [
        "fs_isolation",
        "distinct_identity",
        "survives_hub_restart",
        "network_policy",
        "peer_isolation",
    ];
    let require = (!controllers.is_empty()).then_some(&five[..]);
    // The fixture is the repository's, beside the definition it is for.
    let flask = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/flask");
    let definition = std::fs::read_to_string(flask.join("flask.star")).unwrap();
    // The directory of types is the Hub's user's, as the files in it are.
    // `scripts/host-tests.sh` makes it, in a place where no directory on
    // the way can be written by another user.
    let types = PathBuf::from(TYPES_DIR);
    assert!(
        types.is_dir(),
        "{TYPES_DIR} is missing; `scripts/host-tests.sh` makes it for the Hub's user"
    );
    let _ = std::fs::remove_file(types.join("flask.star"));
    let mut hub = Hub::with_config(|_, port| {
        format!(
            "{}\n[content_types]\ndir = \"{TYPES_DIR}\"\n",
            hub_config(&host, port, require),
        )
    });
    let check = hub.operator(&["check"]);
    assert_eq!(check.code, 0, "{}", check.all());
    let otp = first_administrator(&hub);
    hub.start();
    sign_in_administrator(&hub, otp.as_deref());

    // Installed while the Hub runs, and loaded without a restart.
    let install = |text: &str| {
        let path = types.join("flask.star");
        std::fs::write(&path, text).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    };
    install(&definition);
    let reloaded = hub
        .cli("admin", None, &["content-types", "reload"], None)
        .ok();
    assert!(
        reloaded.stdout.contains("flask.star: loaded (flask)"),
        "{}",
        reloaded.all()
    );

    let dir = hub.dir.path().join("projects").join(FLASK);
    std::fs::create_dir_all(&dir).unwrap();
    for name in ["app.py", "pyproject.toml", "uv.lock"] {
        std::fs::copy(flask.join(name), dir.join(name)).unwrap();
    }
    std::fs::write(
        dir.join("openseat.toml"),
        format!("schema_version = 1\n\n[space]\nname = \"{FLASK}\"\ntype = \"flask\"\n"),
    )
    .unwrap();
    deploy(&hub, &dir);

    let hub_jar = hub.browser_sign_in("admin", ADMIN_PASSWORD);
    let (page, jar) = hub.open_space(FLASK, "/", &hub_jar);
    assert_eq!(page.status, 200, "{}", page.text());
    assert!(
        page.text().contains("openseat-fixture-flask"),
        "{}",
        page.text()
    );
    let instance = ready_instance(&hub, FLASK);
    // The same sandbox as a built-in type's: the definition chose a
    // command and nothing else.
    assert_sandboxed_unit(&host, &instance);
    assert!(socket_of(&instance).file_type().is_socket());

    // A changed definition is loaded; the unit that runs is the one that
    // was started, and it still answers.
    install(&definition.replace("1.0.0", "1.0.1"));
    let reloaded = hub
        .cli("admin", None, &["content-types", "reload"], None)
        .ok();
    assert!(
        reloaded.stdout.contains("flask.star: loaded (flask)"),
        "{}",
        reloaded.all()
    );
    assert_eq!(ready_instance(&hub, FLASK), instance);
    let cookie = jar.header();
    let again = hub.space(
        FLASK,
        "GET",
        "/",
        &[("Accept", "text/html"), ("Cookie", &cookie)],
    );
    assert_eq!(again.status, 200, "{}", again.text());
    assert!(
        again.text().contains("openseat-fixture-flask"),
        "{}",
        again.text()
    );

    // The Hub is killed and started again: it loads the directory at
    // start and takes the running unit back.
    hub.kill();
    hub.start();
    assert_eq!(ready_instance(&hub, FLASK), instance);
    delete_space(&hub, FLASK, &instance);
    let _ = std::fs::remove_file(types.join("flask.star"));
}

const BUILT: &str = "flask-built-on-systemd";

/// An extra build step of an operator type (an unstable part of the
/// content-type interface) on the systemd backend: the helper adds it to
/// the build unit, so it runs as the build's user in the build's sandbox,
/// reads the bundle, cannot write it, and reaches nothing but the build's
/// proxy.
#[test]
fn a_build_step_of_an_operator_type_runs_in_the_build_unit_and_sees_only_what_a_build_sees() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let Some(host) = host_or_skip() else { return };
    let controllers = missing_controllers();
    let five = [
        "fs_isolation",
        "distinct_identity",
        "survives_hub_restart",
        "network_policy",
        "peer_isolation",
    ];
    let require = (!controllers.is_empty()).then_some(&five[..]);
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures");
    let types = PathBuf::from(TYPES_DIR);
    assert!(
        types.is_dir(),
        "{TYPES_DIR} is missing; `scripts/host-tests.sh` makes it for the Hub's user"
    );
    let installed = types.join("flask-built.star");
    std::fs::copy(fixtures.join("flask-checked/flask-built.star"), &installed).unwrap();
    std::fs::set_permissions(&installed, std::fs::Permissions::from_mode(0o644)).unwrap();
    let mut hub = Hub::with_config(|_, port| {
        format!(
            "{}\n[content_types]\ndir = \"{TYPES_DIR}\"\n",
            hub_config(&host, port, require),
        )
    });
    let check = hub.operator(&["check"]);
    assert_eq!(check.code, 0, "{}", check.all());
    let otp = first_administrator(&hub);
    hub.start();
    sign_in_administrator(&hub, otp.as_deref());

    let dir = hub.dir.path().join("projects").join(BUILT);
    std::fs::create_dir_all(&dir).unwrap();
    for name in ["pyproject.toml", "uv.lock"] {
        std::fs::copy(fixtures.join("flask").join(name), dir.join(name)).unwrap();
    }
    for name in ["app.py", "build_step.py", "seed.txt"] {
        std::fs::copy(fixtures.join("flask-checked").join(name), dir.join(name)).unwrap();
    }
    std::fs::write(
        dir.join("openseat.toml"),
        format!("schema_version = 1\n\n[space]\nname = \"{BUILT}\"\ntype = \"flask-built\"\n"),
    )
    .unwrap();
    deploy(&hub, &dir);

    let hub_jar = hub.browser_sign_in("admin", ADMIN_PASSWORD);
    let (page, _jar) = hub.open_space(BUILT, "/info", &hub_jar);
    assert_eq!(page.status, 200, "{}", page.text());
    let info = page.json();
    // The step ran, read the bundle's file and its own variable, and what
    // it wrote into the environment is there for the instance.
    assert_eq!(info["built"], "built-by-step:seed-1", "{info}");
    let facts = &info["facts"];
    // As a user of the helper's range: not root, not the Hub, and not the
    // user the instance runs as.
    let step_uid = facts["uid"].as_u64().unwrap();
    let hub_uid = u64::from(std::fs::metadata(&host.server.data_dir).unwrap().uid());
    assert_ne!(step_uid, 0, "{facts}");
    assert_ne!(step_uid, hub_uid, "{facts}");
    assert_ne!(Some(step_uid), info["uid"].as_u64(), "{info}");
    // The bundle was readable and not writable; of the space's bundles it
    // saw this one alone.
    assert_eq!(facts["bundle_writable"], false, "{facts}");
    assert_eq!(
        facts["bundles_of_the_space"].as_array().map(Vec::len),
        Some(1),
        "{facts}"
    );
    // An empty root with the system's directories and what leads to the
    // few paths of a build. Where the data directory lies under `/home` or
    // `/srv` (the tests' data directory is in the checkout, which is under
    // `/home` on the hosted machines and may be under `/srv` elsewhere),
    // that directory is there and holds the way to it alone.
    let top: Vec<&str> = facts["top"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    let mut leading = host
        .server
        .data_dir
        .components()
        .skip(1)
        .filter_map(|c| match c {
            std::path::Component::Normal(name) => name.to_str(),
            _ => None,
        });
    let (first, second) = (leading.next().unwrap(), leading.next().unwrap());
    if ["home", "srv"].contains(&first) {
        assert!(top.contains(&first), "{first} not in {top:?}");
        assert_eq!(
            facts["below"][first],
            serde_json::json!([second]),
            "{facts}"
        );
    }
    for absent in ["boot", "srv", "mnt", "media", "lost+found"] {
        assert!(
            absent == first || !top.contains(&absent),
            "{absent} in {top:?}"
        );
    }
    // No network of its own: the build's proxy is the only way out.
    assert_eq!(facts["connects_directly"], false, "{facts}");
    assert!(
        facts["proxy"]
            .as_str()
            .is_some_and(|p| p.starts_with("http://127.0.0.1:")),
        "{facts}"
    );
    // Its home and its working directory are the build's scratch
    // directory, which is gone.
    let home = facts["home"].as_str().unwrap();
    assert!(home.contains("/builds/"), "{facts}");
    assert!(!Path::new(home).exists());
    // The finished environment is read-only and the Hub's, the step's
    // file included.
    let envs = host.server.data_dir.join("envs");
    let built: Vec<PathBuf> = std::fs::read_dir(&envs)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path().join("built.txt"))
        .filter(|p| p.exists())
        .collect();
    assert!(!built.is_empty());
    for file in &built {
        let meta = std::fs::metadata(file).unwrap();
        assert_eq!(u64::from(meta.uid()), hub_uid);
        assert_eq!(meta.mode() & 0o222, 0, "{:o}", meta.mode());
    }

    // A step that fails ends the build unit and the deployment, and the
    // error names the step.
    std::fs::write(dir.join("seed.txt"), "fail\n").unwrap();
    let failed = hub.cli("admin", Some(&dir), &["deploy"], None);
    assert_ne!(failed.code, 0, "{}", failed.all());
    assert!(
        failed.all().contains("build step 1 of the content type"),
        "{}",
        failed.all()
    );
    // Which step failed is known from the build unit's status, and the
    // step's own status is in the log. The command, which is text of
    // the operator's definition, is in neither.
    assert!(
        failed.all().contains("build step 1 ended with status 3"),
        "{}",
        failed.all()
    );
    assert!(!failed.all().contains("build_step.py"), "{}", failed.all());
    let instance = ready_instance(&hub, BUILT);
    delete_space(&hub, BUILT, &instance);
    let _ = std::fs::remove_file(&installed);
}

// ------------------------------------------------------- limits of runs

/// The one run unit that is active now. The tests run one at a time, so
/// it is the run the test asked for.
fn active_run_unit() -> Option<String> {
    systemctl(&[
        "list-units",
        "--no-legend",
        "--plain",
        "--state=active",
        &common::host_pattern('r'),
    ])
    .lines()
    .find_map(|line| line.split_whitespace().next().map(str::to_owned))
}

/// What a run prints about its limits: how many of 64 processes it could
/// start, and how much processor time two busy processes got in two
/// seconds. The interpreter is the system's, which a run sees read-only.
const LIMITS_SCRIPT: &str = r#"echo "LIMITS start"
/usr/bin/python3 - <<'PYTHON'
import os, time

children = []
for _ in range(64):
    try:
        pid = os.fork()
    except OSError:
        break
    if pid == 0:
        time.sleep(30)
        os._exit(0)
    children.append(pid)
print("PIDS started", len(children), "of 64", flush=True)
for pid in children:
    os.kill(pid, 9)
    os.waitpid(pid, 0)

before = os.times()
spinners = []
for _ in range(2):
    pid = os.fork()
    if pid == 0:
        end = time.monotonic() + 2.0
        while time.monotonic() < end:
            pass
        os._exit(0)
    spinners.append(pid)
for pid in spinners:
    os.waitpid(pid, 0)
after = os.times()
used = (after.children_user - before.children_user) + (after.children_system - before.children_system)
print(f"CPU {used:.2f} seconds in 2.0", flush=True)
PYTHON
"#;

/// The number after `prefix` on the line of the log that starts with it.
fn number_after(log: &str, prefix: &str) -> f64 {
    log.lines()
        .find_map(|line| line.strip_prefix(prefix))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("no line `{prefix} <number>` in the run's log:\n{log}"))
}

/// The limits of `[resources]` are properties of a run's unit, and where
/// the host's control groups have the controllers the kernel holds the run
/// to them: a run that allocates past its memory ends as `run.oom_killed`,
/// read from the unit's own result, and the space runs again afterwards.
#[test]
fn a_run_that_uses_more_memory_than_its_limit_is_killed_for_it_and_its_processes_and_processor_time_are_limited()
 {
    let Some(host) = host_or_skip() else {
        return;
    };
    let missing = missing_controllers();
    let hub = serving_hub(&host);
    let space = "limits-on-systemd";
    let dir = hub.dir.path().join("projects").join(space);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("main.sh"), LIMITS_SCRIPT).unwrap();
    hub.cli("admin", Some(&dir), &["init"], None).ok();
    set_in_project(&dir, "resources", "memory", "64MiB");
    set_in_project(&dir, "resources", "pids", 32);
    set_in_project(&dir, "resources", "cpu", 0.25);
    set_in_project(&dir, "job", "run_timeout", "2m");
    deploy(&hub, &dir);

    // --- the unit carries the space's limits, without swap ---
    let id = start_run(&hub, space);
    let unit = active_run_unit()
        .unwrap_or_else(|| panic!("no active run unit; the run is {}", run_record(&hub, &id)));
    let shown = systemctl(&[
        "show",
        &unit,
        "-p",
        "MemoryMax",
        "-p",
        "MemorySwapMax",
        "-p",
        "TasksMax",
        "-p",
        "CPUQuotaPerSecUSec",
        "-p",
        "OOMPolicy",
    ]);
    eprintln!("{unit}:\n{shown}");
    for property in [
        "MemoryMax=67108864",
        "MemorySwapMax=0",
        "TasksMax=32",
        "CPUQuotaPerSecUSec=250ms",
        "OOMPolicy=kill",
    ] {
        assert!(shown.lines().any(|l| l == property), "{property}:\n{shown}");
    }
    let run = run_over(&hub, &id);
    assert_eq!(run["state"], "succeeded", "{run}");
    let log = hub
        .cli("admin", None, &["runs", "log", &id], None)
        .ok()
        .stdout;
    let started = number_after(&log, "PIDS started");
    let used = number_after(&log, "CPU");
    eprintln!("the run started {started} of 64 processes and got {used} s of CPU in 2 s");

    // --- processes: the excess fail ---
    if missing.contains(&"pids") {
        eprintln!(
            "NOT VERIFIED HERE: the `pids` limit of a run: this host's control groups have no \
             `pids` controller, so the kernel does not enforce TasksMax. The run started \
             {started} of 64."
        );
    } else {
        assert!(
            started < 32.0,
            "a run under a limit of 32 processes started {started} of 64:\n{log}"
        );
    }
    // --- processor time: a quarter of a CPU, whatever the host has ---
    if missing.contains(&"cpu") {
        eprintln!(
            "NOT VERIFIED HERE: the `cpu` limit of a run: this host's control groups have no \
             `cpu` controller, so the kernel does not enforce CPUQuota. Two busy processes got \
             {used} s of CPU in 2 s."
        );
    } else {
        // The quota allows 0.5 s in the two seconds; unlimited, two busy
        // processes get 2 s on one CPU and 4 s on two.
        assert!(
            used < 1.0,
            "a run limited to a quarter of a CPU got {used} s of CPU time in 2 s:\n{log}"
        );
    }

    // --- memory: past the limit, the kernel ends the run ---
    if missing.contains(&"memory") {
        eprintln!(
            "NOT VERIFIED HERE: a run killed for its memory: this host's control groups have no \
             `memory` controller, so the kernel does not enforce MemoryMax and the run would \
             take the host's memory. Not attempted."
        );
    } else {
        // `tail` keeps the last line, and /dev/zero has no end of line.
        std::fs::write(
            dir.join("main.sh"),
            "echo \"MEMORY start\"\nhead -c 1G /dev/zero | tail > /dev/null\necho \"MEMORY survived\"\n",
        )
        .unwrap();
        deploy(&hub, &dir);
        let id = start_run(&hub, space);
        let run = run_over(&hub, &id);
        assert_eq!(run["state"], "failed", "{run}");
        assert_eq!(run["reason"], "run.oom_killed", "{run}");
        assert!(
            run["message"].as_str().is_some_and(|m| m.contains("64MiB")),
            "{run}"
        );
        let log = hub
            .cli("admin", None, &["runs", "log", &id], None)
            .ok()
            .stdout;
        assert!(log.contains("MEMORY start"), "{log}");
        assert!(!log.contains("MEMORY survived"), "{log}");
        // The unit is gone with its processes.
        assert_eq!(active_run_unit(), None);
        eprintln!("a run that allocated past 64MiB ended as {}", run["reason"]);
    }
    // Nothing was published: a script has no output, and a killed run
    // makes none.
    let outputs = admin_api(&hub, "GET", &format!("/api/v1/spaces/{space}/outputs")).json();
    assert_eq!(outputs["items"], serde_json::json!([]), "{outputs}");

    // --- the space runs again ---
    std::fs::write(dir.join("main.sh"), "echo \"AFTER ran\"\n").unwrap();
    deploy(&hub, &dir);
    let ran = hub
        .cli("admin", Some(&dir), &["run", "--follow"], None)
        .ok();
    assert!(ran.stdout.contains("AFTER ran"), "{}", ran.all());
    delete_job_space(&hub, space);
}

// ------------------------------------- health and warm-up checks on systemd

const CHECKED: &str = "flask-checked-on-systemd";

/// The paths the checked fixture was asked, in order, from its `/info`.
fn asked(info: &serde_json::Value) -> Vec<String> {
    info["order"]
        .as_array()
        .unwrap_or_else(|| panic!("{info}"))
        .iter()
        .filter_map(|p| p.as_str().map(str::to_owned))
        .collect()
}

/// The warm-up and health checks of an operator type (unstable parts of
/// the content-type interface) on the systemd backend, where the Hub asks
/// them of a unit through the helper: the warm-up comes before any
/// visitor's request, and an instance that turns unhealthy is replaced,
/// with the request it is answering at that moment answered to the end.
#[test]
fn a_type_with_a_warm_up_and_a_health_check_is_warmed_first_and_an_unhealthy_unit_is_replaced_after_finishing_its_request()
 {
    use std::os::unix::fs::PermissionsExt;
    let Some(host) = host_or_skip() else { return };
    let controllers = missing_controllers();
    let five = [
        "fs_isolation",
        "distinct_identity",
        "survives_hub_restart",
        "network_policy",
        "peer_isolation",
    ];
    let require = (!controllers.is_empty()).then_some(&five[..]);
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures");
    let types = PathBuf::from(TYPES_DIR);
    assert!(
        types.is_dir(),
        "{TYPES_DIR} is missing; `scripts/host-tests.sh` makes it for the Hub's user"
    );
    let installed = types.join("flask-checked.star");
    std::fs::copy(
        fixtures.join("flask-checked/flask-checked.star"),
        &installed,
    )
    .unwrap();
    std::fs::set_permissions(&installed, std::fs::Permissions::from_mode(0o644)).unwrap();
    let mut hub = Hub::with_config(|_, port| {
        format!(
            "{}\n[content_types]\ndir = \"{TYPES_DIR}\"\n",
            hub_config(&host, port, require),
        )
    });
    let check = hub.operator(&["check"]);
    assert_eq!(check.code, 0, "{}", check.all());
    let otp = first_administrator(&hub);
    hub.start();
    sign_in_administrator(&hub, otp.as_deref());

    let dir = hub.dir.path().join("projects").join(CHECKED);
    std::fs::create_dir_all(&dir).unwrap();
    for name in ["pyproject.toml", "uv.lock"] {
        std::fs::copy(fixtures.join("flask").join(name), dir.join(name)).unwrap();
    }
    std::fs::copy(fixtures.join("flask-checked/app.py"), dir.join("app.py")).unwrap();
    std::fs::write(
        dir.join("openseat.toml"),
        format!("schema_version = 1\n\n[space]\nname = \"{CHECKED}\"\ntype = \"flask-checked\"\n"),
    )
    .unwrap();
    deploy(&hub, &dir);

    let bearer = format!("Bearer {}", hub.token("admin"));
    let info = |hub: &Hub| {
        let reply = hub.space(CHECKED, "GET", "/info", &[("Authorization", &bearer)]);
        (reply.status == 200).then(|| reply.json())
    };

    // --- the readiness check, then the one warm-up request, then the
    // first visitor's request ---
    let first = info(&hub).expect("the space answers");
    let order = asked(&first);
    assert_eq!(order[..2], ["/".to_owned(), "/warm".to_owned()], "{first}");
    assert_eq!(first["counts"]["/warm"], 1, "{first}");
    let instance = first["instance"].as_str().unwrap().to_owned();
    assert_sandboxed_unit(&host, &instance);

    // The health check is repeated while the instance is ready; the
    // warm-up is not.
    let later = hub.wait_for("three health checks", Duration::from_secs(30), || {
        let info = info(&hub)?;
        (info["counts"]["/healthz"].as_u64().unwrap_or(0) >= 3).then_some(info)
    });
    assert_eq!(later["instance"], instance.as_str(), "{later}");
    assert_eq!(later["counts"]["/warm"], 1, "{later}");

    // --- a visitor's request is in hand when the instance turns
    // unhealthy ---
    let host_header = hub.space_host(CHECKED);
    let port = hub.port;
    let slow_bearer = bearer.clone();
    let began = Instant::now();
    let slow = std::thread::spawn(move || {
        common::http(
            port,
            "GET",
            &host_header,
            "/slow?seconds=8",
            &[("Authorization", &slow_bearer)],
            None,
        )
    });
    hub.wait_for(
        "the slow request to arrive",
        Duration::from_secs(30),
        || {
            let info = info(&hub)?;
            (info["counts"]["/slow"] == 1).then_some(())
        },
    );
    let broken = hub.space(CHECKED, "POST", "/break", &[("Authorization", &bearer)]);
    assert_eq!(broken.status, 200, "{}", broken.text());
    // After two failed checks the instance counts as crashed; it is asked
    // to end and given its stop grace, in which it finishes the request.
    let answer = slow.join().unwrap();
    let took = began.elapsed();
    assert_eq!(
        answer.status,
        200,
        "the request the unhealthy instance was answering was cut off: {:?} {}",
        answer.headers,
        answer.text()
    );
    assert_eq!(answer.text(), "slow answer, complete");
    assert!(took >= Duration::from_secs(8), "{took:?}");

    // --- another unit takes its place, warmed up like the first ---
    let replaced = hub.wait_for("another instance", Duration::from_secs(90), || {
        let info = info(&hub)?;
        (info["instance"] != instance.as_str()).then_some(info)
    });
    let order = asked(&replaced);
    assert_eq!(
        order[..2],
        ["/".to_owned(), "/warm".to_owned()],
        "{replaced}"
    );
    assert_eq!(replaced["counts"]["/warm"], 1, "{replaced}");
    let new_instance = replaced["instance"].as_str().unwrap().to_owned();
    assert_sandboxed_unit(&host, &new_instance);
    let old_unit = common::host_unit('i', &instance);
    hub.wait_for(
        "the unhealthy unit to be gone",
        Duration::from_secs(60),
        || {
            let state = systemctl(&["show", &old_unit, "-p", "ActiveState", "-p", "LoadState"]);
            (state.contains("ActiveState=inactive") || state.contains("LoadState=not-found"))
                .then_some(())
        },
    );
    let events = hub
        .cli("admin", Some(&dir), &["--json", "events"], None)
        .ok();
    assert!(
        events.stdout.contains("instance.health_check_failed")
            && events.stdout.contains("unhealthy"),
        "{}",
        events.stdout
    );
    delete_space(&hub, CHECKED, &new_instance);
    let _ = std::fs::remove_file(&installed);
}

// ------------------------------------------------ documents with code

/// Whether the helper's configuration lists the tool; when it does not,
/// the test is skipped and says which variable of `scripts/host-tests.sh`
/// would list it.
fn has_tool(host: &HubConfig, name: &str, variable: &str, what: &str) -> bool {
    if host.tools.installed.iter().any(|tool| tool.name == name) {
        return true;
    }
    eprintln!(
        "SKIPPED: {what} did not run: the helper's configuration lists no tool `{name}`. Set \
         {variable} for scripts/host-tests.sh."
    );
    false
}

/// A chunk of Python that tries the outside and its own loopback address,
/// and writes what happened into the page.
const PYTHON_SANDBOX_CHUNK: &str = r#"

## The sandbox

```{python}
import ctypes, os, platform, socket
def outside():
    try:
        socket.create_connection(("1.1.1.1", 443), timeout=3).close()
        return "reached"
    except OSError as error:
        return "refused (" + type(error).__name__ + ")"
def loopback():
    with socket.socket() as server:
        server.bind(("127.0.0.1", 0))
        server.listen(1)
        with socket.create_connection(server.getsockname(), timeout=3):
            return "works"
def keyring():
    # keyctl(KEYCTL_GET_KEYRING_ID, KEY_SPEC_USER_KEYRING, 0): the id of
    # the user's keyring of the kernel, without making one.
    number = {"x86_64": 250, "aarch64": 219}.get(platform.machine())
    if number is None:
        return "unknown on " + platform.machine()
    libc = ctypes.CDLL(None, use_errno=True)
    if libc.syscall(ctypes.c_long(number), ctypes.c_long(0), ctypes.c_long(-4), ctypes.c_long(0)) >= 0:
        return "allowed"
    return "refused errno " + str(ctypes.get_errno())
# Joined here, so that the code shown in the page does not hold the line.
print("SANDBOX_" + "RESULT outside", outside(), "loopback", loopback(), "uid", os.getuid(), "keyring", keyring())
```
"#;

/// The same in R: R's renderers need no network at all.
const R_SANDBOX_CHUNK: &str = r#"

## The sandbox

```{r}
outside <- tryCatch({
  con <- socketConnection("1.1.1.1", 443, timeout = 3)
  close(con)
  "reached"
}, error = function(e) "refused", warning = function(w) "refused")
# Joined here, so that the code shown in the page does not hold the line.
cat(paste0("SANDBOX_", "RESULT"), "outside", outside, "uid", system("id -u", intern = TRUE), "\n")
```
"#;

/// Appends a chunk to the document of a project.
fn append_to(dir: &Path, document: &str, text: &str) {
    let path = dir.join(document);
    let mut content = std::fs::read_to_string(&path).unwrap();
    content.push_str(text);
    std::fs::write(&path, content).unwrap();
}

/// The `SANDBOX_RESULT ...` line of a rendered page: the outside was refused, and
/// the render ran as a user of the helper's range.
fn assert_sandbox_line(host: &HubConfig, page: &str) -> String {
    let line = page
        .lines()
        .find(|l| l.contains("SANDBOX_RESULT outside"))
        .unwrap_or_else(|| panic!("the page has no SANDBOX_RESULT line:\n{page}"))
        .to_owned();
    assert!(line.contains("SANDBOX_RESULT outside refused"), "{line}");
    // Content does not reach the kernel's keyrings, and the call fails
    // with EPERM as every other denied call does (J3). The R chunk does
    // not try it.
    if line.contains("keyring") {
        assert!(line.contains("keyring refused errno 1"), "{line}");
    }
    let uid: u32 = line
        .split("uid ")
        .nth(1)
        .and_then(|rest| {
            rest.split(|c: char| !c.is_ascii_digit())
                .next()
                .and_then(|n| n.parse().ok())
        })
        .unwrap_or_else(|| panic!("no uid in {line}"));
    let [first, last] = host.isolation.uid_range;
    assert!((first..=last).contains(&uid), "{line}");
    assert_ne!(uid, my_user_id(), "{line}");
    line
}

/// Deploys a document project with `network = "deny"`, and returns the
/// page it serves, which must hold the fixture's marker and the value the
/// code computed.
fn rendered(hub: &Hub, dir: &Path, space: &str, marker: &str) -> String {
    set_in_project(dir, "resources", "network", "deny");
    let deployed = deploy(hub, dir);
    let bearer = format!("Bearer {}", hub.token("admin"));
    let page = hub.space(space, "GET", "/", &[("Authorization", &bearer)]);
    assert_eq!(page.status, 200, "{}\n{}", page.text(), deployed.all());
    let text = page.text();
    assert!(text.contains(marker), "{text}");
    assert!(text.contains("mean 7.5"), "{text}");
    let picture = hub.space(space, "GET", "/dot.png", &[("Authorization", &bearer)]);
    assert_eq!(picture.status, 200);
    text
}

/// Quarto with Python chunks in the run sandbox: Jupyter talks to its
/// kernel over the run's own loopback interface (`run(loopback = true)`),
/// and nothing beyond that interface is reachable.
#[test]
fn a_quarto_document_with_python_is_rendered_in_a_unit_with_a_loopback_of_its_own_and_nothing_more()
{
    let Some(host) = host_or_skip() else {
        return;
    };
    let what = "the Quarto test with Python on systemd";
    if !has_tool(&host, "quarto", "OPENSEAT_TEST_QUARTO", what) {
        return;
    }
    let python = &host.interpreters.python[0];
    assert!(
        python_is_at_least(&python.version, 3, 13),
        "the quarto-python fixture needs Python 3.13 or newer; the helper's configuration lists \
         {} at {}. Name one in OPENSEAT_TEST_PYTHON for `scripts/host-tests.sh`",
        python.version,
        python.path.display()
    );
    let hub = serving_hub(&host);
    let space = "quarto-python-on-systemd";
    let dir = job_project(&hub, "quarto-python", space);
    append_to(&dir, "report.qmd", PYTHON_SANDBOX_CHUNK);
    hub.cli("admin", Some(&dir), &["init"], None).ok();
    set_in_project(&dir, "runtime", "python", python.version.clone());
    let page = rendered(&hub, &dir, space, "OPENSEAT_FIXTURE quarto-python");
    let line = assert_sandbox_line(&host, &page);
    assert!(line.contains("loopback works"), "{line}");
    eprintln!("quarto-python on systemd: {line}");
    delete_job_space(&hub, space);
}

#[test]
fn a_quarto_document_with_r_is_rendered_in_a_unit_that_reaches_no_network() {
    let Some(host) = host_with_r_or_skip() else {
        return;
    };
    if !has_tool(
        &host,
        "quarto",
        "OPENSEAT_TEST_QUARTO",
        "the Quarto test with R on systemd",
    ) {
        return;
    }
    let hub = serving_hub(&host);
    let space = "quarto-r-on-systemd";
    let dir = job_project(&hub, "quarto-r", space);
    append_to(&dir, "report.qmd", R_SANDBOX_CHUNK);
    hub.cli("admin", Some(&dir), &["init"], None).ok();
    set_in_project(&dir, "runtime", "r", host.interpreters.r[0].version.clone());
    let page = rendered(&hub, &dir, space, "OPENSEAT_FIXTURE quarto-r");
    let line = assert_sandbox_line(&host, &page);
    eprintln!("quarto-r on systemd: {line}");
    delete_job_space(&hub, space);
}

#[test]
fn an_r_markdown_document_is_rendered_in_a_unit_that_reaches_no_network() {
    let Some(host) = host_with_r_or_skip() else {
        return;
    };
    if !has_tool(
        &host,
        "pandoc",
        "OPENSEAT_TEST_PANDOC",
        "the R Markdown test on systemd",
    ) {
        return;
    }
    let hub = serving_hub(&host);
    let space = "rmarkdown-on-systemd";
    let dir = job_project(&hub, "rmarkdown", space);
    append_to(&dir, "report.Rmd", R_SANDBOX_CHUNK);
    hub.cli("admin", Some(&dir), &["init"], None).ok();
    set_in_project(&dir, "runtime", "r", host.interpreters.r[0].version.clone());
    let page = rendered(&hub, &dir, space, "OPENSEAT_FIXTURE rmarkdown");
    let line = assert_sandbox_line(&host, &page);
    eprintln!("rmarkdown on systemd: {line}");
    delete_job_space(&hub, space);
}

/// What a space of the `hub-socket` fixture answers the administrator.
fn hub_socket_fixture(hub: &Hub, space: &str, method: &str, path: &str) -> serde_json::Value {
    let bearer = format!("Bearer {}", hub.token("admin"));
    hub.wait_for("the fixture's answer", Duration::from_secs(60), || {
        let reply = common::http(
            hub.port,
            method,
            &hub.space_host(space),
            path,
            &[("Authorization", bearer.as_str())],
            (method == "POST").then_some(b"".as_slice()),
        );
        (reply.status == 200).then(|| reply.json())
    })
}

#[test]
fn each_unit_reaches_its_own_hub_socket_and_no_other_spaces_unit_does() {
    let Some(host) = host_or_skip() else {
        return;
    };
    let mut hub = serving_hub(&host);
    for space in ["socket-a", "socket-b"] {
        let dir = project(&hub, "hub-socket", space);
        hub.cli("admin", Some(&dir), &["init"], None).ok();
        deploy(&hub, &dir);
    }
    hub.cli(
        "admin",
        None,
        &["settings", "-s", "socket-a", "--self-access", "on"],
        None,
    )
    .ok();

    // An instance reaches its socket, named in OPENSEAT_HUB_SOCKET.
    let seen = hub_socket_fixture(&hub, "socket-a", "GET", "/");
    let socket = PathBuf::from(seen["socket"].as_str().unwrap());
    let dir = socket.parent().unwrap().to_owned();
    let own = hub_socket_fixture(&hub, "socket-a", "GET", "/own");
    assert_eq!(own["status"], 200, "{own}");
    assert_eq!(own["body"]["name"], "socket-a");
    let instance = ready_instance(&hub, "socket-a");
    assert!(dir.ends_with(&instance), "{dir:?}");
    // The directory is the Hub's, of the space's group, 0750; the socket
    // in it is open, and the directory decides.
    let unit_user = assert_sandboxed_unit(&host, &instance);
    let meta = std::fs::metadata(&dir).unwrap();
    assert_eq!(
        (meta.uid(), meta.gid(), meta.mode() & 0o7777),
        (my_user_id(), unit_user, 0o750)
    );

    // Another space's unit can neither see nor reach it: not by its
    // path, and not through /proc/<pid>/root of the unit that has it.
    let pid = systemctl(&[
        "show",
        &common::host_unit('i', &instance),
        "-p",
        "MainPID",
        "--value",
    ]);
    let through_proc = format!("/proc/{}/root{}", pid.trim(), socket.display());
    for path in [socket.display().to_string(), through_proc] {
        let probed = hub_socket_fixture(
            &hub,
            "socket-b",
            "GET",
            &format!("/probe?path={}", path.replace('/', "%2F")),
        );
        assert_ne!(probed["stat"], "ok", "{path}: {probed}");
        assert_ne!(probed["connect"], "answered", "{path}: {probed}");
    }
    // A process of another user (this test runs as the Hub's user) is
    // closed on without an answer.
    {
        use std::io::{Read, Write};
        let mut stream = std::os::unix::net::UnixStream::connect(&socket).unwrap();
        let _ = stream.write_all(b"GET /v1/space HTTP/1.1\r\nHost: hub\r\n\r\n");
        let mut answer = Vec::new();
        let _ = stream.read_to_end(&mut answer);
        assert!(answer.is_empty(), "{}", String::from_utf8_lossy(&answer));
    }

    // The socket is bound again in the same place after a restart.
    hub.stop();
    hub.start();
    let own = hub_socket_fixture(&hub, "socket-a", "GET", "/own");
    assert_eq!(own["status"], 200, "{own}\n{}", hub.log());

    // A run reaches its socket too: the job asks for a token it was not
    // given and is told so by the Hub.
    let root = dir.parent().unwrap().to_owned();
    let listed = || {
        let mut names: Vec<String> = std::fs::read_dir(&root)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    };
    // Units of earlier tests of this run may still have theirs.
    let before = listed();
    let dir_job = project(&hub, "hub-socket-job", "socket-job");
    hub.cli("admin", Some(&dir_job), &["init"], None).ok();
    deploy(&hub, &dir_job);
    let ran = hub.cli("admin", None, &["run", "socket-job", "--follow"], None);
    assert!(
        ran.stdout
            .contains("OWNER-TOKEN refused 403 integration.not_attached"),
        "{}\n{}",
        ran.all(),
        hub.log()
    );
    // Its directory is gone once it ended: those left are those of
    // before.
    hub.wait_for("the run's directory to go", Duration::from_secs(30), || {
        (listed() == before).then_some(())
    });
    assert!(listed().contains(&instance));

    // The instance's directory is gone once the instance stopped.
    delete_space(&hub, "socket-a", &instance);
    hub.wait_for("the directory to go", Duration::from_secs(30), || {
        (!dir.exists()).then_some(())
    });
}
