//! One instance per user for real (acceptance gate G-8): the
//! `openseat-hub` binary with the testing-only `process` backend, the
//! `openseat` CLI, and the `per-user` fixture, which reports the
//! `OPENSEAT_USER` and `OPENSEAT_GROUPS` it was started with.
//!
//! Needs uv on the `PATH`, Python at `/usr/local/bin/python3`, and a
//! network that reaches `pypi.org` and `files.pythonhosted.org`.
//!
//! Part of the neutral suite: with `OPENSEAT_TEST_BACKEND=systemd` it runs
//! on the systemd backend (`scripts/host-tests.sh neutral`).

mod common;

use common::{ADMIN_PASSWORD, Hub, Reply, project};
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

const SPACE: &str = "desk";
const LONG: Duration = Duration::from_secs(60);

fn add_user(hub: &Hub, name: &str, role: &str) {
    let made = hub
        .cli(
            "admin",
            None,
            &["--json", "admin", "users", "create", name, "--role", role],
            None,
        )
        .ok();
    let user: Value = serde_json::from_str(&made.stdout).unwrap();
    let otp = user["one_time_password"].as_str().unwrap();
    let password = format!("{name} has a long password");
    hub.login(name, name, otp, Some(&password), false).ok();
}

fn ask(hub: &Hub, user: &str) -> Reply {
    let bearer = format!("Bearer {}", hub.token(user));
    hub.space(SPACE, "GET", "/", &[("Authorization", &bearer)])
}

/// What the user's instance says of itself.
fn seen_by(hub: &Hub, user: &str) -> Value {
    let reply = ask(hub, user);
    assert_eq!(reply.status, 200, "{user}: {}", reply.text());
    reply.json()
}

fn instance_of(hub: &Hub, user: &str) -> String {
    seen_by(hub, user)["instance"].as_str().unwrap().to_owned()
}

/// The time now, in milliseconds since the epoch, as the Hub's events
/// give it.
fn now_millis() -> i64 {
    let since = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    i64::try_from(since.as_millis()).unwrap()
}

fn ready_instances(hub: &Hub) -> Vec<String> {
    let instances = hub
        .api(
            "GET",
            &format!("/api/v1/spaces/{SPACE}/instances"),
            Some(&hub.token("alice")),
            None,
        )
        .json();
    let mut ready: Vec<String> = instances["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["state"] == "ready")
        .map(|i| i["id"].as_str().unwrap().to_owned())
        .collect();
    ready.sort();
    ready
}

type Stream = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

/// An open tab: a WebSocket to the application.
struct Tab {
    runtime: tokio::runtime::Runtime,
    socket: Stream,
    /// What the instance said of itself when the socket opened.
    hello: Value,
}

impl Tab {
    fn open(hub: &Hub, user: &str) -> Tab {
        let host = hub.space_host(SPACE);
        let port = hub.port;
        let token = hub.token(user);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (socket, hello) = runtime.block_on(async move {
            let stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .unwrap();
            let mut request = format!("ws://{host}/ws").into_client_request().unwrap();
            request
                .headers_mut()
                .insert("Authorization", format!("Bearer {token}").parse().unwrap());
            let (mut socket, response) = tokio_tungstenite::client_async(request, stream)
                .await
                .expect("the WebSocket opens through the proxy");
            assert_eq!(response.status(), 101);
            let first = tokio::time::timeout(Duration::from_secs(30), socket.next())
                .await
                .expect("the application greets")
                .expect("a message")
                .expect("no error");
            let Message::Text(text) = first else {
                panic!("not a text message: {first:?}");
            };
            let hello: Value = serde_json::from_str(text.as_str()).unwrap();
            (socket, hello)
        });
        Tab {
            runtime,
            socket,
            hello,
        }
    }

    /// Whether the application still answers on the socket.
    fn echoes(&mut self, word: &str) -> bool {
        let socket = &mut self.socket;
        self.runtime.block_on(async move {
            if socket
                .send(Message::Text(word.to_owned().into()))
                .await
                .is_err()
            {
                return false;
            }
            // The server's keep-alive pings may come first.
            let answer = async {
                loop {
                    match socket.next().await {
                        Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                        Some(Ok(Message::Text(text))) => return text.as_str() == word,
                        _ => return false,
                    }
                }
            };
            tokio::time::timeout(Duration::from_secs(10), answer)
                .await
                .unwrap_or(false)
        })
    }

    /// Waits until the other side has closed the socket.
    fn closed_within(&mut self, limit: Duration) -> bool {
        let socket = &mut self.socket;
        self.runtime.block_on(async move {
            let ended = async {
                loop {
                    match socket.next().await {
                        None | Some(Err(_)) | Some(Ok(Message::Close(_))) => return,
                        Some(Ok(_)) => {}
                    }
                }
            };
            tokio::time::timeout(limit, ended).await.is_ok()
        })
    }

    fn close(mut self) {
        let socket = &mut self.socket;
        self.runtime.block_on(async move {
            let _ = socket.close(None).await;
            // Until the proxy has seen the end.
            let _ = tokio::time::timeout(Duration::from_secs(5), async {
                while let Some(Ok(_)) = socket.next().await {}
            })
            .await;
        });
    }
}

#[test]
fn each_user_has_an_instance_of_their_own_with_limits_idle_stop_and_adoption() {
    // Access is looked at again within two seconds, so that the test of
    // a disabled user does not wait for the default half minute.
    let mut hub = Hub::new();
    let mut config = std::fs::read_to_string(hub.config_path()).unwrap();
    config.push_str("\n[access]\ncache_ttl = \"2s\"\nmax_stale = \"10s\"\n");
    std::fs::write(hub.config_path(), config).unwrap();
    let otp = hub.operator(&["init-admin"]).ok().stdout.trim().to_owned();
    hub.start();
    hub.login("admin", "admin", &otp, Some(ADMIN_PASSWORD), true)
        .ok();
    add_user(&hub, "alice", "publisher");
    for viewer in ["bob", "cleo"] {
        add_user(&hub, viewer, "viewer");
    }
    hub.cli(
        "admin",
        None,
        &["admin", "groups", "create", "staff", "--member", "bob"],
        None,
    )
    .ok();
    hub.cli(
        "admin",
        None,
        &["admin", "groups", "create", "finance", "--member", "bob"],
        None,
    )
    .ok();

    // --- deploy: nothing starts until a user arrives ---
    let dir = project(&hub, "per-user", SPACE);
    hub.cli("alice", Some(&dir), &["init"], None).ok();
    let mut file = std::fs::read_to_string(dir.join("openseat.toml")).unwrap();
    file.push_str(
        "\n[session]\nidentity = \"start\"\n\n[capacity]\nmax_instances = 2\n\
         idle_timeout = \"20s\"\nwait_timeout = \"60s\"\n",
    );
    std::fs::write(dir.join("openseat.toml"), file).unwrap();
    let deployed = hub.cli("alice", Some(&dir), &["deploy"], None);
    assert_eq!(deployed.code, 0, "{}", deployed.all());
    assert!(ready_instances(&hub).is_empty());
    for viewer in ["bob", "cleo"] {
        hub.cli(
            "alice",
            None,
            &[
                "access", "grant", "--user", viewer, "--role", "viewer", "--space", SPACE,
            ],
            None,
        )
        .ok();
    }

    // --- two users, two instances, each told whose it is ---
    let alice = seen_by(&hub, "alice");
    assert_eq!(alice["user"], "alice");
    assert_eq!(alice["groups"], "");
    let bob = seen_by(&hub, "bob");
    assert_eq!(bob["user"], "bob");
    let mut groups: Vec<&str> = bob["groups"].as_str().unwrap().split(',').collect();
    groups.sort_unstable();
    assert_eq!(groups, ["finance", "staff"]);
    assert_ne!(alice["instance"], bob["instance"]);
    assert_eq!(ready_instances(&hub).len(), 2);
    // A second tab of one user reaches that user's instance.
    let mut alice_tab = Tab::open(&hub, "alice");
    assert_eq!(alice_tab.hello["instance"], alice["instance"]);
    assert_eq!(alice_tab.hello["user"], "alice");
    let alice_second = Tab::open(&hub, "alice");
    assert_eq!(alice_second.hello["instance"], alice["instance"]);
    assert_eq!(instance_of(&hub, "alice"), alice["instance"]);
    alice_second.close();
    let bob_tab = Tab::open(&hub, "bob");
    assert_eq!(bob_tab.hello["instance"], bob["instance"]);
    assert_eq!(bob_tab.hello["user"], "bob");

    // --- at max_instances = 2 with both connected, a third is refused ---
    let refused = ask(&hub, "cleo");
    assert_eq!(refused.status, 503, "{}", refused.text());
    assert!(
        refused.text().contains("space.at_capacity"),
        "{}",
        refused.text()
    );
    assert_eq!(ready_instances(&hub).len(), 2);
    assert!(alice_tab.echoes("still here"));

    // --- after Bob closes his tabs, the third is served and Bob's
    //     idle instance is gone ---
    bob_tab.close();
    let cleo = hub.wait_for("Cleo to be served", LONG, || {
        let reply = ask(&hub, "cleo");
        (reply.status == 200).then(|| reply.json())
    });
    assert_eq!(cleo["user"], "cleo");
    assert_eq!(cleo["groups"], "");
    let bobs = bob["instance"].as_str().unwrap().to_owned();
    hub.wait_for("Bob's instance to be gone", LONG, || {
        (!ready_instances(&hub).contains(&bobs)).then_some(())
    });
    let mut expected = vec![
        alice["instance"].as_str().unwrap().to_owned(),
        cleo["instance"].as_str().unwrap().to_owned(),
    ];
    expected.sort();
    assert_eq!(ready_instances(&hub), expected);

    // --- after a Hub restart each user reaches their own instance, and
    //     none is replaced ---
    drop(alice_tab);
    hub.stop();
    hub.start();
    assert_eq!(instance_of(&hub, "alice"), alice["instance"]);
    assert_eq!(instance_of(&hub, "cleo"), cleo["instance"]);
    assert_eq!(seen_by(&hub, "cleo")["user"], "cleo");
    assert_eq!(ready_instances(&hub), expected);

    // --- a spec change replaces a user's instance once they have no
    //     open session ---
    let mut alice_tab = Tab::open(&hub, "alice");
    hub.cli(
        "alice",
        None,
        &[
            "settings",
            "set",
            "launch.env.GREETING=changed",
            "--space",
            SPACE,
        ],
        None,
    )
    .ok();
    // Cleo has nothing open: her next request is answered by a new
    // instance, still hers.
    let cleo_new = hub.wait_for("Cleo's new instance", LONG, || {
        let reply = ask(&hub, "cleo");
        (reply.status == 200 && reply.json()["instance"] != cleo["instance"]).then(|| reply.json())
    });
    assert_eq!(cleo_new["user"], "cleo");
    // Alice's tab is open: her instance stays, and her requests still
    // reach it.
    assert!(
        alice_tab.echoes("through the change"),
        "Alice's tab did not survive the change:\n{}",
        hub.api(
            "GET",
            &format!("/api/v1/spaces/{SPACE}/events"),
            Some(&hub.token("alice")),
            None
        )
        .text()
    );
    assert_eq!(instance_of(&hub, "alice"), alice["instance"]);
    alice_tab.close();
    let alice_new = hub.wait_for("Alice's new instance", LONG, || {
        let reply = ask(&hub, "alice");
        (reply.status == 200 && reply.json()["instance"] != alice["instance"]).then(|| reply.json())
    });
    assert_eq!(alice_new["user"], "alice");

    // --- a user who may no longer open the space loses their instance,
    //     and its WebSocket closes ---
    let mut cleo_tab = Tab::open(&hub, "cleo");
    assert_eq!(cleo_tab.hello["instance"], cleo_new["instance"]);
    hub.cli(
        "alice",
        None,
        &["access", "revoke", "--user", "cleo", "--space", SPACE],
        None,
    )
    .ok();
    assert!(
        cleo_tab.closed_within(Duration::from_secs(20)),
        "the WebSocket of a user without access stayed open"
    );
    let gone = cleo_new["instance"].as_str().unwrap().to_owned();
    hub.wait_for("Cleo's instance to be gone", LONG, || {
        (!ready_instances(&hub).contains(&gone)).then_some(())
    });
    assert_eq!(ask(&hub, "cleo").status, 403);

    // --- disabling a user stops their instance and closes its WebSocket ---
    let bob_again = seen_by(&hub, "bob");
    assert_eq!(bob_again["user"], "bob");
    let mut bob_tab = Tab::open(&hub, "bob");
    hub.cli(
        "admin",
        None,
        &["admin", "users", "update", "bob", "--disable"],
        None,
    )
    .ok();
    assert!(
        bob_tab.closed_within(Duration::from_secs(20)),
        "the WebSocket of a disabled user stayed open"
    );
    let gone = bob_again["instance"].as_str().unwrap().to_owned();
    hub.wait_for("Bob's instance to be gone", LONG, || {
        (!ready_instances(&hub).contains(&gone)).then_some(())
    });
    assert_eq!(ask(&hub, "bob").status, 401);
    // Alice is not affected. This is the last request her instance
    // serves: it is idle from the moment it has answered.
    let before_last_request = now_millis();
    assert_eq!(instance_of(&hub, "alice"), alice_new["instance"]);

    // --- an instance with no session is stopped after idle_timeout ---
    hub.wait_for("the idle instance to be stopped", LONG, || {
        ready_instances(&hub).is_empty().then_some(())
    });
    // Stopped because it was idle, and not before idle_timeout (20s) had
    // passed since its last request.
    let events = hub
        .api(
            "GET",
            &format!(
                "/api/v1/spaces/{SPACE}/events?limit=200&since={}",
                openseat_types::api::Timestamp::from_millis(before_last_request)
            ),
            Some(&hub.token("alice")),
            None,
        )
        .json();
    let idle_stop = events["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| {
            e["detail"]["instance"] == alice_new["instance"]
                && matches!(
                    e["kind"].as_str(),
                    Some("instance.draining" | "instance.stopping")
                )
        })
        .unwrap_or_else(|| panic!("no stop of Alice's instance among {events}"));
    assert_eq!(idle_stop["detail"]["cause"], "idle", "{idle_stop}");
    let stopped_at: openseat_types::api::Timestamp =
        serde_json::from_value(idle_stop["at"].clone()).unwrap();
    assert!(
        stopped_at.as_millis() >= before_last_request + 20_000,
        "stopped {} ms after its last request, before idle_timeout: {idle_stop}",
        stopped_at.as_millis() - before_last_request
    );
    // And the next arrival starts a new one.
    let again = seen_by(&hub, "alice");
    assert_ne!(again["instance"], alice_new["instance"]);
    assert_eq!(again["user"], "alice");

    // --- the setting is refused where it cannot work ---
    let refused = hub.cli(
        "alice",
        None,
        &[
            "settings",
            "set",
            "capacity.min_instances=1",
            "--space",
            SPACE,
        ],
        None,
    );
    assert_ne!(refused.code, 0);
    assert!(
        refused.all().contains("settings.invalid"),
        "{}",
        refused.all()
    );
    assert!(refused.all().contains("min_instances"), "{}", refused.all());
}
