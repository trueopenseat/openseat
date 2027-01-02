//! Rust content on the `systemd` backend, for a host that
//! `scripts/host-tests.sh` has set up. Run on the build machine:
//!
//! ```text
//! OPENSEAT_TEST_CARGO=<toolchain's cargo> scripts/host-tests.sh e2e_systemd_rust
//! ```
//!
//! `rust-axum` needs crates.io, so `index.crates.io` and `static.crates.io`
//! must be in `allowed_hosts` of the host's configuration. Without a host
//! (`OPENSEAT_SKIP_HOST_TESTS=1`) each test says it is skipped.

mod common;

use common::toolchain::{TestToolchain, toolchain_or_skip};
use common::{ADMIN_PASSWORD, Hub, Ran};
use futures_util::{SinkExt, StreamExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

const CRATES_HOSTS: [&str; 2] = ["index.crates.io", "static.crates.io"];

fn on_host(test: &str) -> Option<TestToolchain> {
    let toolchain = toolchain_or_skip(test)?;
    if std::env::var_os("OPENSEAT_HOST_CONFIG").is_none() {
        if std::env::var("OPENSEAT_SKIP_HOST_TESTS").as_deref() == Ok("1") {
            eprintln!("skipped: not on a prepared host: {test}");
            println!("skipped: not on a prepared host");
            return None;
        }
        panic!("{test}: OPENSEAT_HOST_CONFIG is not set; use `scripts/host-tests.sh`");
    }
    Some(toolchain)
}

/// [`on_host`] for a test whose space the Hub builds: the helper must list
/// a toolchain. Where it lists none the test fails, or is skipped by name
/// with `OPENSEAT_SKIP_RUST_TESTS=1`.
fn builds_on_host(test: &str) -> Option<TestToolchain> {
    let toolchain = on_host(test)?;
    if common::host_config().interpreters.rust.is_empty() {
        if std::env::var("OPENSEAT_SKIP_RUST_TESTS").as_deref() == Ok("1") {
            eprintln!("SKIPPED: the configuration lists no Rust toolchain: {test}");
            println!("SKIPPED: the configuration lists no Rust toolchain: {test}");
            return None;
        }
        panic!(
            "{test}: the helper's configuration lists no Rust toolchain; set OPENSEAT_TEST_CARGO \
             for `scripts/host-tests.sh`, or OPENSEAT_SKIP_RUST_TESTS=1 to skip this test"
        );
    }
    Some(toolchain)
}

fn started(toolchain: &TestToolchain) -> Hub {
    started_with(toolchain, "")
}

fn started_with(toolchain: &TestToolchain, more: &str) -> Hub {
    let mut hub = Hub::on_systemd(&format!(
        "{more}\n[[interpreters.rust]]\nversion = \"{}\"\npath = \"{}\"\n",
        toolchain.release,
        toolchain.cargo.display()
    ));
    let otp = hub.operator(&["init-admin"]).ok().stdout.trim().to_owned();
    hub.start();
    hub.login("admin", "admin", &otp, Some(ADMIN_PASSWORD), true)
        .ok();
    hub
}

fn admin(hub: &Hub, cwd: Option<&Path>, args: &[&str]) -> Ran {
    hub.cli("admin", cwd, args, None)
}

fn project(hub: &Hub, fixture: &str, space: &str, more: &str) -> PathBuf {
    common::typed_project(hub, fixture, space, "rust", more)
}

fn systemctl(args: &[&str]) -> String {
    let output = std::process::Command::new("systemctl")
        .args(args)
        .output()
        .expect("systemctl runs");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// One property of a unit, as `systemctl show` prints it.
fn property(unit: &str, name: &str) -> String {
    systemctl(&["show", unit, "-p", name])
        .trim()
        .strip_prefix(&format!("{name}="))
        .unwrap_or_default()
        .to_owned()
}

/// The ids of the space's instances that are ready.
fn ready_instances(hub: &Hub, space: &str) -> Vec<String> {
    let reply = hub.api(
        "GET",
        &format!("/api/v1/spaces/{space}/instances"),
        Some(&hub.token("admin")),
        None,
    );
    reply.json()["items"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter(|i| i["state"] == "ready")
                .filter_map(|i| i["id"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// What `systemctl show` says of a unit that is stopping or stopped.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Snapshot {
    load: String,
    active: String,
    result: String,
    exit_code: String,
    exit_status: String,
    /// When the stop began, and when the unit was over, in microseconds.
    stopping: u64,
    stopped: u64,
}

fn snapshot(unit: &str) -> Snapshot {
    let shown = systemctl(&[
        "show",
        unit,
        "-p",
        "LoadState",
        "-p",
        "ActiveState",
        "-p",
        "Result",
        "-p",
        "ExecMainCode",
        "-p",
        "ExecMainStatus",
        "-p",
        "ActiveExitTimestampMonotonic",
        "-p",
        "InactiveEnterTimestampMonotonic",
    ]);
    let value = |name: &str| {
        shown
            .lines()
            .find_map(|l| l.strip_prefix(&format!("{name}=")))
            .unwrap_or_default()
            .to_owned()
    };
    Snapshot {
        load: value("LoadState"),
        active: value("ActiveState"),
        result: value("Result"),
        exit_code: value("ExecMainCode"),
        exit_status: value("ExecMainStatus"),
        stopping: value("ActiveExitTimestampMonotonic").parse().unwrap_or(0),
        stopped: value("InactiveEnterTimestampMonotonic")
            .parse()
            .unwrap_or(0),
    }
}

/// Whether the program ended on SIGTERM by itself, within the time a unit
/// is given (`UNIT_STOP_TIME`), after which systemd sends SIGKILL.
///
/// `log` is what the instance wrote: the program says when it had SIGTERM
/// and how long it took to end, and a program that was killed says
/// nothing of the end. `shown` is the last look at the unit while it was
/// loaded; it is judged too when it caught the stop. The test's user
/// cannot read the system journal, so the log is the source.
fn judge_stop(shown: &Snapshot, log: &str) -> Result<(), String> {
    let limit = openseat_types::helper_protocol::UNIT_STOP_TIME;
    if shown.result == "timeout" || shown.exit_status == "9" {
        return Err(format!(
            "the program was killed, not ended by SIGTERM: {shown:?}"
        ));
    }
    if shown.stopping > 0 && shown.stopped >= shown.stopping {
        let by_itself = shown.exit_code == "1" && shown.exit_status == "0";
        let by_term = shown.exit_code == "2" && shown.exit_status == "15";
        if shown.result != "success" || !(by_itself || by_term) {
            return Err(format!(
                "the program did not end cleanly on SIGTERM: {shown:?}"
            ));
        }
        let took = Duration::from_micros(shown.stopped - shown.stopping);
        if took > limit {
            return Err(format!(
                "the unit took {took:?} to stop; a unit is given {limit:?}"
            ));
        }
    }
    if !log.contains("rust-axum: SIGTERM, shutting down") {
        return Err(format!(
            "the program did not say it had SIGTERM; its log:\n{log}"
        ));
    }
    let Some(millis) = log.lines().find_map(|l| {
        l.strip_prefix("rust-axum: ended after ")?
            .strip_suffix(" ms")?
            .parse::<u64>()
            .ok()
    }) else {
        return Err(format!(
            "the program did not say it had ended; its log:\n{log}"
        ));
    };
    if Duration::from_millis(millis) > limit {
        return Err(format!(
            "the program took {millis} ms from SIGTERM to its end; a unit is given {limit:?}"
        ));
    }
    Ok(())
}

/// Whether a program that says nothing of SIGTERM ended on it, and was not
/// killed after the time a unit is given. `took` is the time from the last
/// look at which the unit was active to the first at which it was over.
fn judge_silent_stop(shown: &Snapshot, took: Duration) -> Result<(), String> {
    let limit = openseat_types::helper_protocol::UNIT_STOP_TIME;
    if shown.result == "timeout" || shown.exit_status == "9" {
        return Err(format!(
            "the program was killed, not ended by SIGTERM: {shown:?}"
        ));
    }
    if took >= limit {
        return Err(format!(
            "the unit took {took:?} to stop, and is killed after {limit:?}"
        ));
    }
    Ok(())
}

/// What an instance wrote, from its log file in the helper's data directory.
fn instance_log_of(data_dir: &std::path::Path, instance: &str) -> String {
    std::fs::read_to_string(
        data_dir
            .join("logs/instances")
            .join(format!("{instance}.log")),
    )
    .unwrap_or_default()
}

#[cfg(test)]
mod judging {
    use super::*;

    fn clean() -> Snapshot {
        Snapshot {
            load: "loaded".into(),
            active: "inactive".into(),
            result: "success".into(),
            exit_code: "1".into(),
            exit_status: "0".into(),
            stopping: 1_000_000,
            stopped: 1_400_000,
        }
    }

    const TERM: &str = "rust-axum: SIGTERM, shutting down\n";

    #[test]
    fn a_program_that_ignores_sigterm_does_not_pass() {
        let ended = format!("{TERM}rust-axum: ended after 40 ms\n");
        judge_stop(&Snapshot::default(), &ended).unwrap();
        judge_stop(&clean(), &ended).unwrap();
        let mut term = clean();
        term.exit_code = "2".into();
        term.exit_status = "15".into();
        judge_stop(&term, &ended).unwrap();
        // A program that ignores SIGTERM is killed after the unit's time:
        // its log has no end, or no SIGTERM at all.
        assert!(judge_stop(&Snapshot::default(), "").is_err());
        assert!(judge_stop(&Snapshot::default(), TERM).is_err());
        assert!(judge_stop(&Snapshot::default(), "rust-axum: ended after 40 ms\n").is_err());
        let slow = format!("{TERM}rust-axum: ended after 2500 ms\n");
        assert!(judge_stop(&Snapshot::default(), &slow).is_err());
        let mut killed = clean();
        killed.result = "timeout".into();
        killed.exit_code = "2".into();
        killed.exit_status = "9".into();
        killed.stopped = killed.stopping + 2_000_000;
        assert!(judge_stop(&killed, &ended).is_err());
        let mut late = clean();
        late.stopped = late.stopping + 2_500_000;
        assert!(judge_stop(&late, &ended).is_err());
    }

    #[test]
    fn a_silent_program_that_is_killed_does_not_pass() {
        let limit = openseat_types::helper_protocol::UNIT_STOP_TIME;
        let soon = limit / 4;
        let mut term = clean();
        term.exit_code = "2".into();
        term.exit_status = "15".into();
        for shown in [Snapshot::default(), clean(), term.clone()] {
            judge_silent_stop(&shown, soon).unwrap();
            // Killed, with no look that caught why: the time says it.
            assert!(judge_silent_stop(&shown, limit).is_err());
        }
        let mut killed = term.clone();
        killed.exit_status = "9".into();
        assert!(judge_silent_stop(&killed, soon).is_err());
        let mut timeout = term;
        timeout.result = "timeout".into();
        assert!(judge_silent_stop(&timeout, soon).is_err());
    }
}

fn get(hub: &Hub, space: &str, path: &str) -> common::Reply {
    let bearer = format!("Bearer {}", hub.token("admin"));
    hub.space(space, "GET", path, &[("Authorization", &bearer)])
}

/// A WebSocket held open by a thread of its own, while the test deploys.
struct Held {
    send: mpsc::Sender<String>,
    answers: mpsc::Receiver<Result<String, String>>,
}

impl Held {
    /// Opens `/ws` of the space as the administrator and checks one echo.
    fn open(hub: &Hub, space: &str) -> Held {
        let host = hub.space_host(space);
        let port = hub.port;
        let bearer = format!("Bearer {}", hub.token("admin"));
        let (send, commands) = mpsc::channel::<String>();
        let (reply, answers) = mpsc::channel();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            runtime.block_on(async move {
                let connected = async {
                    let stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
                        .await
                        .map_err(|e| e.to_string())?;
                    let mut request = format!("ws://{host}/ws")
                        .into_client_request()
                        .map_err(|e| e.to_string())?;
                    request
                        .headers_mut()
                        .insert("Authorization", bearer.parse().unwrap());
                    request
                        .headers_mut()
                        .insert("Origin", format!("http://{host}").parse().unwrap());
                    let (socket, response) = tokio_tungstenite::client_async(request, stream)
                        .await
                        .map_err(|e| e.to_string())?;
                    if response.status() != 101 {
                        return Err(format!("status {}", response.status()));
                    }
                    Ok(socket)
                };
                let mut socket = match connected.await {
                    Ok(socket) => socket,
                    Err(why) => {
                        let _ = reply.send(Err(format!("the WebSocket did not open: {why}")));
                        return;
                    }
                };
                // Each text the test sends is answered with `echo <text>`.
                while let Ok(text) = commands.recv() {
                    if text.is_empty() {
                        let _ = socket.close(None).await;
                        let _ = reply.send(Ok("closed".to_owned()));
                        return;
                    }
                    if let Err(e) = socket.send(Message::Text(text.into())).await {
                        let _ = reply.send(Err(format!("cannot send: {e}")));
                        return;
                    }
                    // The proxy sends a Ping now and then: only a Text frame
                    // is the answer. The library answers a Ping itself.
                    let answer = tokio::time::timeout(Duration::from_secs(20), async {
                        loop {
                            match socket.next().await {
                                Some(Ok(Message::Text(answer))) => return Ok(answer.to_string()),
                                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                                other => return Err(format!("no answer: {other:?}")),
                            }
                        }
                    })
                    .await;
                    let _ = reply.send(answer.unwrap_or_else(|_| Err("no answer in time".into())));
                }
            });
        });
        let held = Held { send, answers };
        assert_eq!(held.say("one"), "echo one from hello");
        held
    }

    fn say(&self, text: &str) -> String {
        self.send.send(text.to_owned()).unwrap();
        match self.answers.recv_timeout(Duration::from_secs(40)) {
            Ok(Ok(answer)) => answer,
            Ok(Err(why)) => panic!("{why}"),
            Err(_) => panic!("the held WebSocket gave no answer"),
        }
    }

    fn close(self) {
        assert_eq!(self.say(""), "closed");
    }
}

#[test]
fn rust_axum_is_served_on_systemd_and_ends_on_sigterm() {
    let Some(toolchain) = builds_on_host("rust_axum_is_served_on_systemd_and_ends_on_sigterm")
    else {
        return;
    };
    // The build fetches crates through the proxy, which lets only the
    // listed hosts through.
    let host = common::host_config();
    for name in CRATES_HOSTS {
        assert!(
            host.repositories.allowed_hosts.iter().any(|h| h == name),
            "the host's `repositories.allowed_hosts` must hold `{name}` for this test; \
             `scripts/host-tests.sh` adds it when OPENSEAT_TEST_CARGO is set"
        );
    }
    let hub = started(&toolchain);
    let space = "rust-axum-fixture";
    let dir = project(&hub, "rust-axum", space, "");
    let first = admin(&hub, Some(&dir), &["deploy"]).ok();
    // The fetch goes through the proxy, which names the hosts it carried
    // for; the compile has no network (CUJ-RS1).
    for expected in [
        // The helper counted what was fetched: `fetch    70 crates from ...`.
        " crates from ",
        "index.crates.io",
        "compile  network closed",
        "binary   rust-axum,",
    ] {
        assert!(
            first.all().contains(expected),
            "no `{expected}` in:\n{}",
            first.all()
        );
    }
    assert_eq!(get(&hub, space, "/").text(), "hello");
    // The viewer, as the program reads it from the header.
    assert_eq!(get(&hub, space, "/me").text(), "admin");

    // A WebSocket is open while the version is replaced.
    let before = ready_instances(&hub, space);
    assert_eq!(before.len(), 1, "{before:?}");
    let old_unit = common::host_unit('i', &before[0]);
    assert_eq!(property(&old_unit, "ActiveState"), "active");
    let held = Held::open(&hub, space);

    let main = dir.join("src/main.rs");
    let text = std::fs::read_to_string(&main).unwrap();
    assert!(text.contains("\"hello\""));
    std::fs::write(&main, text.replace("\"hello\"", "\"hello again\"")).unwrap();
    admin(&hub, Some(&dir), &["deploy"]).ok();
    // The new version answers; the old connection is still held by the
    // old version, whose unit is running.
    assert_eq!(get(&hub, space, "/").text(), "hello again");
    assert_eq!(held.say("two"), "echo two from hello");
    assert_eq!(property(&old_unit, "ActiveState"), "active");

    // When the connection ends, the old instance is asked to stop. Its
    // program ends on SIGTERM by itself, within the time a unit is given.
    assert_eq!(property(&old_unit, "ActiveState"), "active");
    held.close();
    let begun = Instant::now();
    let mut last_loaded = snapshot(&old_unit);
    loop {
        let now = snapshot(&old_unit);
        if now.load == "loaded" {
            last_loaded = now.clone();
        }
        if now.load != "loaded" || (now.active != "active" && now.active != "deactivating") {
            break;
        }
        assert!(
            begun.elapsed() < Duration::from_secs(120),
            "the old instance did not stop: {}",
            systemctl(&["status", &old_unit, "--no-pager"])
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    // The program's own words are written before its end: wait for them.
    let host = common::host_config();
    let mut log = String::new();
    let limit = Instant::now() + Duration::from_secs(30);
    while Instant::now() < limit {
        log = instance_log_of(&host.server.data_dir, &before[0]);
        if log.contains("rust-axum: ended after") {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    judge_stop(&last_loaded, &log).unwrap_or_else(|why| panic!("{why}"));
    assert_eq!(ready_instances(&hub, space).len(), 1);
    assert_eq!(get(&hub, space, "/").text(), "hello again");
}

/// Asserts that the unit's user is the space's: the owner of the space's
/// data directory in the helper's data directory, a user of the range that
/// is neither root nor the Hub's.
fn runs_as_the_spaces_user(hub: &Hub, space: &str, unit: &str) {
    let host = common::host_config();
    let user: u32 = property(unit, "User").parse().unwrap_or_else(|_| {
        panic!(
            "the unit has no numeric user: {}",
            systemctl(&["show", unit])
        )
    });
    let [first, last] = host.isolation.uid_range;
    assert!((first..=last).contains(&user), "user {user}");
    let id = hub
        .api(
            "GET",
            &format!("/api/v1/spaces/{space}"),
            Some(&hub.token("admin")),
            None,
        )
        .json()["id"]
        .as_str()
        .expect("the space has an id")
        .to_owned();
    let owner = host
        .server
        .data_dir
        .join("spaces")
        .join(&id)
        .join("data")
        .metadata()
        .unwrap_or_else(|e| panic!("the space's directory: {e}"))
        .uid();
    assert_eq!(user, owner, "the unit does not run as the space's user");
}

#[test]
fn rust_std_runs_as_the_spaces_user_without_the_toolchain() {
    let Some(toolchain) = builds_on_host("rust_std_runs_as_the_spaces_user_without_the_toolchain")
    else {
        return;
    };
    let hub = started(&toolchain);
    let space = "rust-std-host";
    let dir = project(&hub, "rust-std", space, "");
    admin(&hub, Some(&dir), &["deploy"]).ok();
    assert_eq!(get(&hub, space, "/").text(), "hello");
    let instances = ready_instances(&hub, space);
    assert_eq!(instances.len(), 1, "{instances:?}");
    let unit = common::host_unit('i', &instances[0]);
    runs_as_the_spaces_user(&hub, space, &unit);

    // No way of the unit shows it the toolchain.
    let root = toolchain
        .cargo
        .parent()
        .and_then(Path::parent)
        .unwrap()
        .display()
        .to_string();
    for name in [
        "BindPaths",
        "BindReadOnlyPaths",
        "ReadOnlyPaths",
        "ReadWritePaths",
    ] {
        let shown = property(&unit, name);
        assert!(
            !shown.contains(&root),
            "{name} of the instance's unit names the toolchain {root}: {shown}"
        );
    }
}

/// The whole way of the cache (RS9): a second deployment of the same person
/// takes what the first compiled, a clean one and a made token do not, and a
/// clearing removes it.
#[test]
fn a_second_deployment_takes_what_the_first_compiled_until_it_is_cleared() {
    let test = "a_second_deployment_takes_what_the_first_compiled_until_it_is_cleared";
    let Some(toolchain) = builds_on_host(test) else {
        return;
    };
    let hub = started_with(&toolchain, "\n[cache]\nstrategy = \"curated\"\n");
    let space = "rust-cache-host";
    let dir = project(&hub, "rust-std", space, "");
    let main = dir.join("src/main.rs");
    let text = std::fs::read_to_string(&main).unwrap();
    let deploy = |says: &str, args: &[&str]| {
        let new = text.replace("\"hello\"", &format!("\"{says}\""));
        std::fs::write(&main, new).unwrap();
        let args = [&["deploy"], args].concat();
        let ran = admin(&hub, Some(&dir), &args).ok();
        assert_eq!(get(&hub, space, "/").text(), says, "{}", ran.all());
    };
    let data = common::host_config().server.data_dir;
    // The name and the inode of each kept directory. One that was taken and
    // kept again is the same directory.
    let kept = || {
        let path = format!("/api/v1/spaces/{space}");
        let shown = hub.api("GET", &path, Some(&hub.token("admin")), None);
        let id = shown.json()["id"].as_str().unwrap().to_owned();
        let dir = data.join("cache/cargo/targets").join(id);
        let Ok(slots) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        let slots = slots.map(|slot| {
            let slot = slot.unwrap();
            (slot.file_name(), slot.metadata().unwrap().ino())
        });
        slots.collect::<Vec<_>>()
    };
    deploy("one", &[]);
    let first = kept();
    assert_eq!(first.len(), 1, "{first:?}");
    deploy("two", &[]);
    assert_eq!(kept(), first, "the second did not take it");
    // G-3: the same source with other settings is not built at all.
    let settings = dir.join("openseat.toml");
    let mut more = std::fs::read_to_string(&settings).unwrap();
    more.push_str("\n[capacity]\nmax_instances = 2\n");
    std::fs::write(&settings, more).unwrap();
    let same = admin(&hub, Some(&dir), &["deploy"]).ok().all();
    let reused = "the environment exists already; nothing is built";
    assert!(
        same.contains(reused) && !same.contains("Compiling"),
        "{same}"
    );
    assert_eq!(kept(), first);
    deploy("three", &["--clean-build"]);
    assert_eq!(kept(), first, "a clean build touched it");

    let cleared = admin(&hub, Some(&dir), &["cache", "clear"]).ok();
    for says in ["is cleared (", "deploy again to build it anew"] {
        assert!(cleared.all().contains(says), "{}", cleared.all());
    }
    assert_eq!(kept(), []);
    deploy("four", &[]);
    let fourth = kept();
    assert_eq!(fourth.len(), 1, "{fourth:?}");
    assert_ne!(fourth[0].0, first[0].0, "the slot has the generation");
}

/// A finished program that its publisher built, dynamic and then static, is
/// served in a unit as the space's user by a Hub that lists no toolchain,
/// and ends on SIGTERM when another version replaces it (RS-26, RS-27).
#[test]
fn an_uploaded_program_is_served_on_systemd() {
    let Some(toolchain) = on_host("an_uploaded_program_is_served_on_systemd") else {
        return;
    };
    let mut hub = Hub::on_systemd("");
    hub.allow_uploads(true);
    let otp = hub.operator(&["init-admin"]).ok().stdout.trim().to_owned();
    hub.start();
    hub.login("admin", "admin", &otp, Some(ADMIN_PASSWORD), true)
        .ok();
    let space = "finished-host";
    let mut before: Option<String> = None;
    // What the toolchain makes of a static program: rustc links it position
    // independent on x86_64, and at a fixed address on aarch64.
    let static_one = if cfg!(target_arch = "aarch64") {
        "static"
    } else {
        "static-pie"
    };
    for (linking, is_static, says) in [("dynamic", false, "hello"), (static_one, true, "still")] {
        let machine = hub.dir.path().join(format!("publishers-{linking}"));
        let program = common::built_by_its_publisher(&toolchain, &machine, says, is_static);
        let dir = common::finished_project(&hub, space, "rust", &program);
        let ran = admin(&hub, Some(&dir), &["deploy"]).ok();
        for expected in ["this program was not built by the Hub", linking] {
            assert!(ran.all().contains(expected), "{}", ran.all());
        }
        assert!(!ran.all().contains("compile "), "{}", ran.all());
        assert_eq!(get(&hub, space, "/").text(), says);
        assert_eq!(get(&hub, space, "/me").text(), "admin");
        let version = hub.api(
            "GET",
            &format!("/api/v1/spaces/{space}/versions"),
            Some(&hub.token("admin")),
            None,
        );
        let shown = version.json()["items"][0]["program"].clone();
        assert_eq!(shown["linking"], linking, "{shown}");
        assert_eq!(shown["sha256"], common::sha256(&program), "{shown}");

        // The instance of the version before ends on SIGTERM: the program
        // does nothing about it, so it ends at once and is not killed.
        if let Some(old) = &before {
            let (mut active, mut last) = (Instant::now(), snapshot(old));
            let begun = Instant::now();
            loop {
                let now = snapshot(old);
                if now.load == "loaded" {
                    last = now.clone();
                }
                if now.load == "loaded" && now.active == "active" {
                    active = Instant::now();
                } else if now.load != "loaded" || now.active != "deactivating" {
                    break;
                }
                assert!(
                    begun.elapsed() < Duration::from_secs(120),
                    "the instance of before did not stop: {}",
                    systemctl(&["status", old, "--no-pager"])
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            judge_silent_stop(&last, active.elapsed()).unwrap_or_else(|why| panic!("{why}"));
        }
        let unit = hub.wait_for("one instance", Duration::from_secs(60), || {
            let ready = ready_instances(&hub, space);
            let [only] = &ready[..] else { return None };
            Some(common::host_unit('i', only)).filter(|unit| Some(unit) != before.as_ref())
        });
        runs_as_the_spaces_user(&hub, space, &unit);
        before = Some(unit);
    }
}
