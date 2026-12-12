//! Traefik in front of the harness's nodes (stage 5.2, piece 5.2e1; C161,
//! C162): the documented configuration of `tests/cluster/traefik/`, run
//! with a real Traefik v3, in front of three real nodes with a space that
//! runs on any node.
//!
//! The test needs a `traefik` binary: the file that the variable
//! `OPENSEAT_TRAEFIK` names, or `traefik` on the `PATH`. Without one it
//! writes the line `skipped: ...` and passes (the job `cluster` of the
//! hosted workflow installs it and sets `OPENSEAT_REQUIRE_TRAEFIK=1`,
//! which makes a missing binary a failure). It needs besides what the
//! other cluster tests need: a build with the feature `cluster-preview`,
//! the database of the harness, and Python at `/usr/local/bin/python3`.
//!
//! The configuration is the documented one with the example addresses of
//! the nodes and the entry points' ports replaced. The health check of the
//! documented file names `/.openseat-hub/serving`, and the test fails if the
//! Hub does not answer `200` there: there is no fallback to another address.
//!
//! The documented `web` entry point only redirects to `websecure`, and the
//! sticky cookie is `secure`; the test checks that, and adds for its own use
//! a third entry point, `plain`, with a router, so that its browsers (which
//! do not speak TLS) can reach the nodes.

#[path = "common/balanced.rs"]
mod balanced;
#[path = "common/cluster.rs"]
mod cluster;
mod common;
#[path = "common/types_dir.rs"]
mod types_dir;

use balanced::Front;
use cluster::Freeze;
use cluster::balancer::Browser;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const STATIC: &str = include_str!("../../../tests/cluster/traefik/traefik.yml");
const DYNAMIC: &str = include_str!("../../../tests/cluster/traefik/dynamic.yml");

/// The documented health check's address.
const SERVING: &str = "/.openseat-hub/serving";

/// The Traefik binary: the variable, else the `PATH`.
fn traefik_binary() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("OPENSEAT_TRAEFIK")
        && !path.is_empty()
    {
        return Some(PathBuf::from(path));
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join("traefik"))
        .find(|candidate| candidate.is_file())
}

/// A running Traefik, stopped when this goes.
struct Traefik {
    child: Child,
    /// The documented plain entry point: it only redirects.
    web: u16,
    /// The test's own entry point, with a router, for plain HTTP.
    plain: u16,
    secure: u16,
    /// Traefik's own API, which the test reads the servers' state from.
    api: u16,
    dir: PathBuf,
    nodes: Vec<(String, u16)>,
    health_path: String,
}

/// The documented dynamic file with the nodes' own addresses: the servers
/// named are those of `nodes`, in that order, and the lines of the
/// example servers beyond them go, as an operator's edit takes a node out.
fn dynamic_text(health_path: &str, nodes: &[(String, u16)]) -> String {
    let mut text = DYNAMIC.replace(SERVING, health_path);
    // For the test's own use: a router on its own plain entry point.
    assert!(text.contains("\n  routers:\n"));
    text = text.replace(
        "\n  routers:\n",
        "\n  routers:\n    openseat-plain:\n      rule: \"PathPrefix(`/`)\"\n      entryPoints:\n        \
         - plain\n      service: openseat\n",
    );
    let examples = ["10.0.1.11:8080", "10.0.1.12:8080", "10.0.1.13:8080"];
    for example in examples {
        assert!(text.contains(example), "the file names {example}");
    }
    for (index, example) in examples.iter().enumerate() {
        match nodes.get(index) {
            Some((_, port)) => text = text.replace(example, &format!("127.0.0.1:{port}")),
            None => {
                text = text
                    .lines()
                    .filter(|line| !line.contains(example))
                    .collect::<Vec<_>>()
                    .join("\n")
                    + "\n";
            }
        }
    }
    text
}

/// Written in one step: Traefik watches the file.
fn write_dynamic(dir: &Path, text: &str) {
    let next = dir.join("dynamic.yml.next");
    std::fs::write(&next, text).unwrap();
    std::fs::rename(&next, dir.join("dynamic.yml")).unwrap();
}

impl Traefik {
    /// The documented files with this machine's addresses, written to
    /// `dir`, and Traefik started on them.
    fn start(binary: &Path, dir: &Path, nodes: &[(String, u16)], health_path: &str) -> Traefik {
        std::fs::create_dir_all(dir).unwrap();
        let (web, plain, secure, api) = (
            common::free_port(),
            common::free_port(),
            common::free_port(),
            common::free_port(),
        );
        write_dynamic(dir, &dynamic_text(health_path, nodes));
        let fixed = STATIC
            .replace("\":80\"", &format!("\"127.0.0.1:{web}\""))
            .replace("\":443\"", &format!("\"127.0.0.1:{secure}\""))
            .replace(
                "/etc/traefik/dynamic.yml",
                &dir.join("dynamic.yml").display().to_string(),
            );
        assert_ne!(fixed, STATIC, "the documented static file names its ports");
        // Beside the documented entry points, for the test's eyes only: the
        // state of each server on Traefik's own entry point, and no calls
        // out. (A configuration file and flags do not mix, so these go into
        // the file.)
        assert!(fixed.contains("\nentryPoints:\n"));
        let fixed = fixed.replace(
            "\nentryPoints:\n",
            &format!(
                "\nentryPoints:\n  traefik:\n    address: \"127.0.0.1:{api}\"\n  plain:\n    \
                 address: \"127.0.0.1:{plain}\"\n"
            ),
        ) + "\napi:\n  insecure: true\nlog:\n  level: INFO\ncheckNewVersion: false\nglobal:\n  \
              sendAnonymousUsage: false\n";
        std::fs::write(dir.join("traefik.yml"), fixed).unwrap();
        let child = Command::new(binary)
            .arg(format!(
                "--configFile={}",
                dir.join("traefik.yml").display()
            ))
            .env_clear()
            .env("HOME", dir)
            .stdin(Stdio::null())
            .stdout(std::fs::File::create(dir.join("traefik.log")).unwrap())
            .stderr(std::fs::File::create(dir.join("traefik.err")).unwrap())
            .spawn()
            .expect("Traefik starts");
        Traefik {
            child,
            web,
            plain,
            secure,
            api,
            dir: dir.to_owned(),
            nodes: nodes.to_vec(),
            health_path: health_path.to_owned(),
        }
    }

    /// The nodes that stay, by index in the nodes the test started with.
    fn keep(&mut self, keep: &[usize]) {
        let all = self.nodes.clone();
        let kept: Vec<(String, u16)> = keep.iter().map(|&i| all[i].clone()).collect();
        write_dynamic(&self.dir, &dynamic_text(&self.health_path, &kept));
    }

    /// What Traefik says of each server of the service: its address and
    /// `UP` or `DOWN`.
    fn servers(&self) -> std::collections::BTreeMap<String, String> {
        let reply = common::http(
            self.api,
            "GET",
            "localhost",
            "/api/http/services/openseat@file",
            &[],
            None,
        );
        if reply.status != 200 {
            return Default::default();
        }
        reply.json()["serverStatus"]
            .as_object()
            .map(|status| {
                status
                    .iter()
                    .map(|(url, state)| (url.clone(), state.as_str().unwrap_or("").to_owned()))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Waits until `done` holds of the servers' states.
    fn wait_for_servers(
        &self,
        what: &str,
        limit: Duration,
        done: impl Fn(&std::collections::BTreeMap<String, String>) -> bool,
    ) {
        let started = Instant::now();
        loop {
            let servers = self.servers();
            if done(&servers) {
                return;
            }
            assert!(
                started.elapsed() < limit,
                "timed out waiting for {what}: {servers:?}; Traefik's log: {}",
                self.log()
            );
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    /// Waits until Traefik answers for the Hub, which it does when a node
    /// passes its health check.
    fn wait_until_up(&mut self) {
        let started = Instant::now();
        loop {
            if let Ok(Some(status)) = self.child.try_wait() {
                panic!(
                    "Traefik ended: {status}; its log: {} {}",
                    self.log(),
                    std::fs::read_to_string(self.dir.join("traefik.err")).unwrap_or_default()
                );
            }
            if std::net::TcpStream::connect(("127.0.0.1", self.plain)).is_ok() {
                let reply = common::http(
                    self.plain,
                    "GET",
                    "localhost",
                    "/.openseat-hub/live",
                    &[],
                    None,
                );
                if reply.status == 200 {
                    return;
                }
            }
            assert!(
                started.elapsed() < Duration::from_secs(60),
                "Traefik is not up: {}",
                self.log()
            );
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.join("traefik.log")).unwrap_or_default()
    }
}

impl Drop for Traefik {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// [C161(3), C162(2, 4)] Behind Traefik with the documented configuration,
/// a space that runs on any node keeps each browser on its node by the
/// sticky cookie, serves a WebSocket from that node, and moves the browsers
/// of a node that fails its health check or that the file no longer names;
/// and the Hub believes the TLS that Traefik ended.
#[test]
fn spaces_on_any_node_behind_traefik_keep_their_browsers_and_move_them_when_a_node_goes() {
    let test = "spaces_on_any_node_behind_traefik";
    let Some(binary) = traefik_binary() else {
        if std::env::var("OPENSEAT_REQUIRE_TRAEFIK").as_deref() == Ok("1") {
            panic!(
                "{test}: no Traefik: OPENSEAT_TRAEFIK names none and `traefik` is not on the PATH"
            );
        }
        eprintln!(
            "skipped: {test}: no Traefik binary: set OPENSEAT_TRAEFIK to one or put `traefik` \
             on the PATH"
        );
        return;
    };
    let Some(setup) = balanced::start(test, 3, Front::Proxy) else {
        return;
    };
    let cluster = &setup.cluster;
    setup.deploy();
    setup.wait_until_every_node_serves();
    // The documented address, where the Hub has it.
    let serving = common::http(
        cluster.node(0).port(),
        "GET",
        "localhost",
        SERVING,
        &[],
        None,
    );
    // The documented health check: there is no fallback to another
    // address, so a Hub that lacks it fails here.
    assert_eq!(
        serving.status,
        200,
        "{test}: the documented health check `{SERVING}` must answer 200 on a node that serves: {}",
        serving.text()
    );
    let health = SERVING;
    let nodes: Vec<(String, u16)> = cluster
        .nodes()
        .iter()
        .map(|node| (node.name().to_owned(), node.port()))
        .collect();
    let mut traefik = Traefik::start(&binary, &cluster.dir().join("traefik"), &nodes, health);
    traefik.wait_until_up();
    traefik.wait_for_servers("every node to be up", Duration::from_secs(60), |servers| {
        servers.len() == 3 && servers.values().all(|state| state == "UP")
    });
    eprintln!("traefik: up");
    let host = setup.host_at(traefik.plain);

    // Each browser stays on its node.
    let mut browsers: Vec<Browser> = (0..12).map(|_| Browser::at(traefik.plain, &host)).collect();
    let mut at = Vec::new();
    let mut used = BTreeSet::new();
    for (number, browser) in browsers.iter_mut().enumerate() {
        let first = setup.page(browser, "/");
        assert_eq!(first.status, 200, "browser {number}: {}", first.text());
        assert!(
            browser.cookie("openseat_lb").is_some(),
            "browser {number}: Traefik sets its sticky cookie: {:?}",
            first.headers
        );
        let node = setup
            .node_in(&first.text())
            .expect("the answer names its node");
        for _ in 0..4 {
            let again = setup.page(browser, "/");
            assert_eq!(again.status, 200, "{}", again.text());
            assert_eq!(
                setup.node_in(&again.text()),
                Some(node),
                "browser {number} left its node"
            );
        }
        used.insert(node);
        at.push(node);
    }
    assert!(used.len() >= 2, "new browsers are spread: {used:?}");

    // A WebSocket is carried to the browser's node.
    let bearer = format!("Bearer {}", setup.token);
    let mut socket = browsers[0].websocket_with("/ws", &[("Authorization", &bearer)]);
    socket.send("hello");
    let echoed = socket.receive(Duration::from_secs(30));
    assert_eq!(setup.node_in(&echoed), Some(at[0]), "{echoed}");
    assert!(echoed.ends_with(": hello"), "{echoed}");
    drop(socket);

    // The Hub believes the TLS that Traefik ended: `Strict-Transport-
    // Security` is its answer to a request it takes to be HTTPS, and
    // none to the plain entry point's.
    let plain = common::http(traefik.plain, "GET", "localhost", "/api/v1/meta", &[], None);
    assert_eq!(plain.status, 200, "{}", plain.text());
    assert!(plain.header("strict-transport-security").is_none());
    // The documented plain entry point sends everything to HTTPS.
    let redirected = common::http(traefik.web, "GET", "localhost", "/api/v1/meta", &[], None);
    assert!(
        (300..400).contains(&redirected.status),
        "the documented `web` entry point redirects: {} {}",
        redirected.status,
        redirected.text()
    );
    assert!(
        redirected
            .header("location")
            .is_some_and(|location| location.starts_with("https://")),
        "{:?}",
        redirected.headers
    );
    let require = std::env::var("OPENSEAT_REQUIRE_TRAEFIK").as_deref() == Ok("1");
    match Command::new("curl")
        .args(["-sk", "-o", "/dev/null", "-D", "-", "-H", "Host: localhost"])
        .arg(format!("https://127.0.0.1:{}/api/v1/meta", traefik.secure))
        .output()
    {
        Ok(out) if out.status.success() => {
            let head = String::from_utf8_lossy(&out.stdout).to_lowercase();
            assert!(head.starts_with("http/"), "{head}");
            assert!(
                head.contains("strict-transport-security"),
                "the Hub took the HTTPS entry point for plain HTTP: {head}"
            );
        }
        other => {
            assert!(
                !require,
                "{test}: curl gave no answer for the HTTPS entry point: {other:?}"
            );
            eprintln!("note: {test}: no answer from curl for the HTTPS entry point: {other:?}")
        }
    }

    // A node that fails its health check is taken out, and its browsers
    // go elsewhere; the others stay.
    let victim = at[0];
    cluster.node(victim).freeze(Freeze::HubOnly);
    let victim_url = format!("http://127.0.0.1:{}", cluster.node(victim).port());
    traefik.wait_for_servers(
        "the node that does not answer to be down",
        Duration::from_secs(60),
        |servers| {
            servers
                .get(&victim_url)
                .is_some_and(|state| state == "DOWN")
        },
    );
    eprintln!("traefik: node {victim} is down");
    let mut moved = at.clone();
    let started = Instant::now();
    loop {
        let mut gone = true;
        for (number, browser) in browsers.iter_mut().enumerate() {
            if at[number] != victim {
                continue;
            }
            let reply = setup.page(browser, "/");
            match setup.node_in(&reply.text()).filter(|_| reply.status == 200) {
                Some(now) if now != victim => moved[number] = now,
                _ => gone = false,
            }
        }
        if gone {
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "the browsers of the node that failed its check did not move; Traefik's log: {}",
            traefik.log()
        );
        std::thread::sleep(Duration::from_millis(500));
    }
    for (number, browser) in browsers.iter_mut().enumerate() {
        let reply = setup.page(browser, "/");
        assert_eq!(reply.status, 200, "browser {number}: {}", reply.text());
        let now = setup.node_in(&reply.text()).unwrap();
        if at[number] == victim {
            assert_eq!(now, moved[number], "browser {number} moved again");
        } else {
            assert_eq!(now, at[number], "browser {number} was moved");
        }
        assert_ne!(now, victim);
    }
    cluster.node(victim).wake();
    traefik.wait_for_servers(
        "the node to be up again",
        Duration::from_secs(60),
        |servers| servers.get(&victim_url).is_some_and(|state| state == "UP"),
    );

    // The operator takes a node out of the file: its browsers go, and
    // nobody else's.
    let current: Vec<usize> = browsers
        .iter_mut()
        .map(|browser| setup.node_in(&setup.page(browser, "/").text()).unwrap())
        .collect();
    let out = (0..3).find(|node| current.contains(node)).unwrap();
    let keep: Vec<usize> = (0..3).filter(|&node| node != out).collect();
    traefik.keep(&keep);
    let out_url = format!("http://127.0.0.1:{}", cluster.node(out).port());
    traefik.wait_for_servers(
        "the node to leave Traefik's servers",
        Duration::from_secs(30),
        |servers| !servers.contains_key(&out_url),
    );
    let started = Instant::now();
    loop {
        let on: Vec<Option<usize>> = browsers
            .iter_mut()
            .map(|browser| {
                let reply = setup.page(browser, "/");
                setup.node_in(&reply.text()).filter(|_| reply.status == 200)
            })
            .collect();
        if on.iter().all(|node| node.is_some_and(|node| node != out)) {
            for (number, node) in on.iter().enumerate() {
                if current[number] != out {
                    assert_eq!(*node, Some(current[number]), "browser {number} was moved");
                }
            }
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "the node taken out of the file still has browsers: {on:?}; Traefik's log: {}",
            traefik.log()
        );
        std::thread::sleep(Duration::from_millis(500));
    }
}
