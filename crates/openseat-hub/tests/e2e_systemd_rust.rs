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

fn started(toolchain: &TestToolchain) -> Hub {
    let mut hub = Hub::on_systemd(&format!(
        "\n[[interpreters.rust]]\nversion = \"{}\"\npath = \"{}\"\n",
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
                    let answer = tokio::time::timeout(Duration::from_secs(20), socket.next()).await;
                    let _ = reply.send(match answer {
                        Ok(Some(Ok(Message::Text(answer)))) => Ok(answer.to_string()),
                        other => Err(format!("no answer: {other:?}")),
                    });
                }
            });
        });
        let held = Held { send, answers };
        assert_eq!(held.say("one"), "echo one");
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
    let Some(toolchain) = on_host("rust_axum_is_served_on_systemd_and_ends_on_sigterm") else {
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
    let stop_grace = Duration::from_secs(5);
    let dir = project(
        &hub,
        "rust-axum",
        space,
        "\n[capacity]\nstop_grace = \"5s\"\n",
    );
    let first = admin(&hub, Some(&dir), &["deploy"]).ok();
    // The fetch goes through the proxy, which names the hosts it carried
    // for; the compile has no network (CUJ-RS1).
    for expected in [
        "fetch    done from",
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
    // The new version answers; the old connection still does.
    assert_eq!(get(&hub, space, "/").text(), "hello again");
    assert_eq!(held.say("two"), "echo two");

    // When the connection ends, the old instance is asked to stop; it
    // ends within `stop_grace` of the SIGTERM.
    held.close();
    let begun = Instant::now();
    let ended = loop {
        let state = property(&old_unit, "ActiveState");
        if state != "active" && state != "deactivating" {
            break state;
        }
        assert!(
            begun.elapsed() < Duration::from_secs(120),
            "the old instance did not stop: {}",
            systemctl(&["status", &old_unit, "--no-pager"])
        );
        std::thread::sleep(Duration::from_millis(250));
    };
    assert!(ended == "inactive" || ended == "failed", "{ended}");
    // `ActiveExitTimestamp` is when the stop began, and the SIGTERM went
    // out with it; `InactiveEnterTimestamp` is when the unit was over.
    let micros = |name: &str| -> u64 {
        property(&old_unit, name)
            .parse()
            .unwrap_or_else(|_| panic!("{name} of {old_unit} is not a number"))
    };
    let stopping = micros("ActiveExitTimestampMonotonic");
    let stopped = micros("InactiveEnterTimestampMonotonic");
    let took = Duration::from_micros(stopped.saturating_sub(stopping));
    assert!(
        took <= stop_grace,
        "the old instance took {took:?} from SIGTERM to its end; stop_grace is {stop_grace:?}"
    );
    assert_eq!(ready_instances(&hub, space).len(), 1);
}

#[test]
fn rust_std_runs_as_the_spaces_user_without_the_toolchain() {
    let Some(toolchain) = on_host("rust_std_runs_as_the_spaces_user_without_the_toolchain") else {
        return;
    };
    let host = common::host_config();
    let hub = started(&toolchain);
    let space = "rust-std-host";
    let dir = project(&hub, "rust-std", space, "");
    admin(&hub, Some(&dir), &["deploy"]).ok();
    assert_eq!(get(&hub, space, "/").text(), "hello");
    let instances = ready_instances(&hub, space);
    assert_eq!(instances.len(), 1, "{instances:?}");
    let unit = common::host_unit('i', &instances[0]);

    // The unit's user is the space's: the owner of the space's directory
    // in the helper's data directory, a user of the range that is neither
    // root nor the Hub's.
    let user: u32 = property(&unit, "User").parse().unwrap_or_else(|_| {
        panic!(
            "the unit has no numeric user: {}",
            systemctl(&["show", &unit])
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
        .metadata()
        .unwrap_or_else(|e| panic!("the space's directory: {e}"))
        .uid();
    assert_eq!(user, owner, "the unit does not run as the space's user");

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
