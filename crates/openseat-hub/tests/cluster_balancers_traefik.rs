//! Traefik in front of the harness's nodes (stage 5.2, piece 5.2e1; C161,
//! C162): the documented configuration of `tests/cluster/traefik/`, run
//! with a real Traefik v3, in front of three real nodes with a space that
//! runs on any node.
//!
//! The test needs a `traefik` binary (see `common/traefik.rs`, which runs
//! it). It needs besides what the other cluster tests need: a build with
//! the feature `cluster-preview`, the database of the harness, and Python
//! at `/usr/local/bin/python3`.
//!
//! The health check of the documented file names `/.openseat-hub/serving`,
//! and the test fails if the Hub does not answer `200` there: there is no
//! fallback to another address.
//!
//! The documented `web` entry point only redirects to `websecure`, and the
//! sticky cookie is `secure`; the test checks that.

#[path = "common/balanced.rs"]
mod balanced;
#[path = "common/cluster.rs"]
mod cluster;
mod common;
#[path = "common/traefik.rs"]
mod traefik;
#[path = "common/types_dir.rs"]
mod types_dir;

use balanced::Front;
use cluster::Freeze;
use cluster::balancer::Browser;
use std::collections::BTreeSet;
use std::process::Command;
use std::time::{Duration, Instant};
use traefik::{SERVING, Traefik};

/// [C161(3), C162(2, 4)] Behind Traefik with the documented configuration,
/// a space that runs on any node keeps each browser on its node by the
/// sticky cookie, serves a WebSocket from that node, and moves the browsers
/// of a node that fails its health check or that the file no longer names;
/// and the Hub believes the TLS that Traefik ended.
#[test]
fn spaces_on_any_node_behind_traefik_keep_their_browsers_and_move_them_when_a_node_goes() {
    let test = "spaces_on_any_node_behind_traefik";
    let Some(binary) = traefik::binary_or_skip(test) else {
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
    let require = traefik::require();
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
