//! The drain lines behind the supported balancers (stage 5.2, piece 5.2e1;
//! C161(3), C162(4), C163): six browsers holding a WebSocket and sending a
//! request every 0.3 s, a node that drains, 30 new browsers, and the end of
//! the drain, for a space that runs on any node, behind
//!
//! *   the harness's balancer in its ALB-like mode, and
//! *   a real Traefik v3 with the documented files (the binary is the file
//!     `OPENSEAT_TRAEFIK` names, or `traefik` on the `PATH`; see
//!     `common/traefik.rs`).
//!
//! The lines of a space on one node run behind the harness's plain
//! balancer only (`cluster_drain.rs`, C162(4)).
//!
//! **What is asserted, and why it is not what the plain balancer's line
//! asserts.** The plain balancer reads `404` on `/ready` as "keep your
//! browsers, send no new ones", so behind it no browser of a draining node
//! is ever answered by another node. Neither an ALB nor Traefik does that:
//!
//! *   an ALB takes `404` as a failed check (its matcher is `200`), and when
//!     two checks have failed the node is out, and its sticky browsers go to
//!     another node at their next request (the harness's ALB-like mode does
//!     the same);
//! *   Traefik checks `/serving`, which answers `200` while the node drains,
//!     so a drain does not touch it. A node leaves its rotation when the
//!     operator deletes its `url` line from the watched file, and a node that
//!     is not in the file keeps no browser (the documented files say so).
//!
//! So behind both, the lines are, for the six browsers of the draining
//! node and the others:
//!
//! 1.  The node answers `404` on `/ready` and `200` on `/serving` (the Hub's
//!     own answers, asked directly).
//! 2.  Behind Traefik, while the node is still in the file, its health check
//!     stays up and none of its browsers is moved: the drain alone changes
//!     nothing for Traefik (C161(3)).
//! 3.  The node leaves the rotation: the ALB-like balancer takes it out for
//!     its `404`; the test takes its line out of Traefik's file.
//! 4.  New browsers go elsewhere: 30 of 30, each answered `200` at its first
//!     request, none by the draining node.
//! 5.  The browsers of the draining node are moved once the node is out,
//!     and only then: none before (the balancer still holds the node), and
//!     every one at its next request after it (within 2 s of the node's
//!     being out), each to one other node, once, and it stays there. The
//!     browsers of the other nodes are never moved.
//! 6.  Nothing fails: every request of every browser, before, during and
//!     after the move, is answered `200` (no `5xx`), by an instance that is
//!     up (a moved browser meets a node that already runs its instance).
//! 7.  A WebSocket that was open stays open: it is neither closed nor cut by
//!     the node's leaving the rotation, and goes on echoing with the
//!     process number of the instance that opened it, until the test lets it
//!     go. Both balancers carry an upgraded connection to its end. It is the
//!     instance that does not stop before: the draining node's instance
//!     stays while a browser holds a WebSocket on it, and is stopped as idle
//!     once the last is gone. (A WebSocket that was open is closed at the
//!     latest when the node stops, which is what the end of the test does.)
//! 8.  When the browsers are gone the draining node's instance is stopped as
//!     idle, the node reports empty, and, stopped, its row is `left`.
//!
//! The documentation promised more of an ALB than this (`docs/cluster.md`
//! now says what these lines assert): an ALB moves even the sticky
//! browsers of a draining node once the node is out, and what keeps a
//! WebSocket is that an ALB does not close an upgraded connection to a
//! target that fails its checks.
//!
//! They need a build with the feature `cluster-preview`, the database of the
//! harness, and Python at `/usr/local/bin/python3`; the Traefik line also
//! the binary. Without them each test writes one line and passes.

#[path = "common/balanced.rs"]
mod balanced;
#[path = "common/cluster.rs"]
mod cluster;
mod common;
#[path = "common/draining.rs"]
mod draining;
#[path = "common/traefik.rs"]
mod traefik;
#[path = "common/types_dir.rs"]
mod types_dir;

use balanced::{Front, SPACE, Setup, pid_in};
use cluster::balancer::{Browser, Socket, Standing};
use draining::{
    READY, SERVING, drain_command, eventually, instances_by_node, listed_node, rows_of, status,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use traefik::Traefik;

/// Sets the flag when it goes, also when the test panics, so that the
/// browsers' threads end and the test fails instead of hanging.
struct Stops<'a>(&'a AtomicBool);

impl Drop for Stops<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// Slots of an instance: more than the browsers of one node need.
const SLOTS: u32 = 50;

/// The node that each process number of the space's instances belongs to,
/// asked of every node in turn.
fn pids_of(setup: &Setup) -> HashMap<u32, usize> {
    let bearer = format!("Bearer {}", setup.token);
    let mut pids = HashMap::new();
    for (index, node) in setup.cluster.nodes().iter().enumerate() {
        let reply = common::http(
            node.port(),
            "GET",
            &node.space_host(SPACE),
            "/",
            &[("Authorization", bearer.as_str())],
            None,
        );
        assert_eq!(reply.status, 200, "node {index}: {}", reply.text());
        let pid = pid_in(&reply.text()).expect("the answer names its instance");
        pids.insert(pid, index);
    }
    assert_eq!(pids.len(), setup.cluster.nodes().len(), "{pids:?}");
    pids
}

/// One request of a browser's life.
struct Round {
    /// Before the request.
    at: Instant,
    status: u16,
    /// The node of the instance that answered.
    node: Option<usize>,
}

/// What one browser saw.
struct Saw {
    home: usize,
    rounds: Vec<Round>,
    /// What went wrong with its WebSocket, and when.
    socket: Vec<(Instant, String)>,
}

/// One browser's life: a request and a message on its WebSocket every
/// 0.3 s until `stop`.
fn browse(
    mut browser: Browser,
    mut socket: Socket,
    home: usize,
    pids: &HashMap<u32, usize>,
    token: &str,
    stop: &AtomicBool,
) -> Saw {
    let bearer = format!("Bearer {token}");
    let mut saw = Saw {
        home,
        rounds: Vec::new(),
        socket: Vec::new(),
    };
    let mut number = 0;
    while !stop.load(Ordering::SeqCst) {
        let at = Instant::now();
        let reply = browser.request("GET", "/", &[("Authorization", bearer.as_str())], None);
        saw.rounds.push(Round {
            at,
            status: reply.status,
            node: pid_in(&reply.text()).and_then(|pid| pids.get(&pid).copied()),
        });
        let message = format!("m{number}");
        match socket
            .try_send(&message)
            .and_then(|()| socket.try_receive(Duration::from_secs(5)))
        {
            Ok(echo) => {
                let node = pid_in(&echo).and_then(|pid| pids.get(&pid).copied());
                if node != Some(home) || !echo.ends_with(&format!(": {message}")) {
                    saw.socket
                        .push((Instant::now(), format!("echo {echo} (node {node:?})")));
                }
            }
            Err(why) => {
                saw.socket.push((Instant::now(), why));
                break;
            }
        }
        number += 1;
        std::thread::sleep(Duration::from_millis(300));
    }
    saw
}

/// The lines 5, 6 and 7 for one browser. A browser of the draining node
/// is not moved before `not_moved_before`, and is moved at every request
/// from `moved_by` on.
fn check(saw: &Saw, drained: usize, began: Instant, not_moved_before: Instant, moved_by: Instant) {
    let home = saw.home;
    let at = |round: &Round| round.at.duration_since(began).as_secs_f32();
    // 6: nothing fails.
    let failed: Vec<String> = saw
        .rounds
        .iter()
        .filter(|round| round.status != 200 || round.node.is_none())
        .map(|round| format!("at {:.1}s: {} by {:?}", at(round), round.status, round.node))
        .collect();
    assert!(
        failed.is_empty(),
        "a browser of node {home} was not answered 200 by an instance: {failed:?}"
    );
    // 7: its WebSocket stayed open and answered from its own instance.
    assert!(
        saw.socket.is_empty(),
        "the WebSocket of a browser of node {home} was closed or answered wrong: {:?}",
        saw.socket
            .iter()
            .map(|(when, why)| format!(
                "at {:.1}s: {why}",
                when.duration_since(began).as_secs_f32()
            ))
            .collect::<Vec<_>>()
    );
    if home != drained {
        // The browsers of the other nodes are never moved.
        assert!(
            saw.rounds.iter().all(|round| round.node == Some(home)),
            "a browser of node {home} was moved though node {drained} drained"
        );
        return;
    }
    // 5: moved once the node is out, and only then.
    let nodes: Vec<usize> = saw.rounds.iter().map(|round| round.node.unwrap()).collect();
    let moves = nodes.windows(2).filter(|pair| pair[0] != pair[1]).count();
    assert!(
        moves <= 1,
        "a browser of node {home} was moved {moves} times: {nodes:?}"
    );
    for round in &saw.rounds {
        if round.at < not_moved_before {
            assert_eq!(
                round.node,
                Some(home),
                "a browser of node {home} was moved at {:.1}s, before the node was out",
                at(round)
            );
        }
        if round.at >= moved_by {
            assert_ne!(
                round.node,
                Some(home),
                "a browser of node {home} was not moved by {:.1}s",
                at(round)
            );
        }
    }
    let after = saw
        .rounds
        .iter()
        .filter(|round| round.at >= moved_by)
        .count();
    assert!(
        after >= 5,
        "a browser of node {home} made {after} rounds after the move"
    );
}

/// The drain behind `front`, which is [`Front::Alb`] or [`Front::Proxy`]
/// (Traefik).
fn drain_behind(test: &str, front: Front) {
    let binary = match front {
        Front::Proxy => match traefik::binary_or_skip(test) {
            Some(binary) => Some(binary),
            None => return,
        },
        Front::Alb => None,
    };
    let Some(setup) = balanced::start_with_slots(test, 3, front, SLOTS) else {
        return;
    };
    let cluster = &setup.cluster;
    // No instance is kept beyond the traffic: the drained node's instance
    // stops as idle once its browsers are gone, and the others hold theirs
    // for the browsers they take over (an instance is stopped idle only after
    // `idle_timeout`, 5 minutes by default).
    setup.deploy_sized(SPACE, "any", 0, 3);
    setup.wait_until_every_node_serves();
    let pids = pids_of(&setup);
    let nodes: Vec<(String, u16)> = cluster
        .nodes()
        .iter()
        .map(|node| (node.name().to_owned(), node.port()))
        .collect();
    let mut traefik = binary.map(|binary| {
        let mut running = Traefik::start(
            &binary,
            &cluster.dir().join("traefik"),
            &nodes,
            traefik::SERVING,
        );
        running.wait_until_up();
        running.wait_for_servers("every node to be up", Duration::from_secs(60), |servers| {
            servers.len() == 3 && servers.values().all(|state| state == "UP")
        });
        running
    });
    let port = match &traefik {
        Some(running) => running.plain,
        None => cluster.balancer().port(),
    };
    let host = setup.host_at(port);
    let bearer = format!("Bearer {}", setup.token);
    let new_browser = || Browser::at(port, &host);
    if front == Front::Alb {
        cluster
            .balancer()
            .wait_for("every node in", Duration::from_secs(30), |view| {
                (0..3).all(|node| view.standing(node) == Standing::In)
            });
    }

    // Six browsers, each with a WebSocket.
    let mut browsers = Vec::new();
    for number in 0..6 {
        let mut browser = new_browser();
        let reply = browser.request("GET", "/", &[("Authorization", bearer.as_str())], None);
        assert_eq!(reply.status, 200, "browser {number}: {}", reply.text());
        let home = pid_in(&reply.text())
            .and_then(|pid| pids.get(&pid).copied())
            .unwrap_or_else(|| panic!("browser {number}: {}", reply.text()));
        let socket = browser.websocket_with("/ws", &[("Authorization", bearer.as_str())]);
        browsers.push((browser, socket, home));
    }
    let mut at = [0_usize; 3];
    for (_, _, home) in &browsers {
        at[*home] += 1;
    }
    // At least two of six browsers are at one node.
    let drained = (0..3).max_by_key(|node| at[*node]).unwrap();
    assert!(at[drained] >= 2, "the browsers are at {at:?}");
    let name = cluster.node(drained).name().to_owned();
    let others: Vec<usize> = (0..3).filter(|node| *node != drained).collect();

    let stop = AtomicBool::new(false);
    let began = Instant::now();
    let (saws, not_moved_before, moved_by) = std::thread::scope(|scope| {
        let _stops = Stops(&stop);
        let handles: Vec<_> = browsers
            .into_iter()
            .map(|(browser, socket, home)| {
                let (stop, token, pids) = (&stop, setup.token.as_str(), &pids);
                scope.spawn(move || browse(browser, socket, home, pids, token, stop))
            })
            .collect();
        std::thread::sleep(Duration::from_secs(3));
        let ran = drain_command(cluster, &name, None);
        assert_eq!(ran.code, 0, "{}", ran.all());

        // 1: the node's own answers.
        eventually("404 and 200 within 6 s", Duration::from_secs(6), || {
            (status(cluster, drained, READY) == Some(404)
                && status(cluster, drained, SERVING) == Some(200))
            .then_some(())
        });
        for node in &others {
            assert_eq!(status(cluster, *node, READY), Some(200), "node {node}");
        }

        // 2 and 3: the node leaves the rotation.
        let (not_moved_before, out_seen) = match traefik.as_mut() {
            None => {
                let balancer = cluster.balancer();
                balancer.wait_for(
                    "the draining node to be taken out",
                    Duration::from_secs(60),
                    |view| view.standing(drained) == Standing::Out,
                );
                let seen = Instant::now();
                balancer.wait_for("the others to stay in", Duration::from_secs(10), |view| {
                    others
                        .iter()
                        .all(|node| view.standing(*node) == Standing::In)
                });
                // A request that the balancer sent after it held the node
                // out can come before this thread saw it.
                (seen - Duration::from_secs(1), seen)
            }
            Some(running) => {
                let url = format!("http://127.0.0.1:{}", cluster.node(drained).port());
                // The health check reads `/serving`: for ten seconds, five
                // of its intervals, the draining node is up and keeps its
                // browsers.
                let until = Instant::now() + Duration::from_secs(10);
                while Instant::now() < until {
                    assert_eq!(
                        running.servers().get(&url).map(String::as_str),
                        Some("UP"),
                        "Traefik took the draining node out; its log: {}",
                        running.log()
                    );
                    assert_eq!(status(cluster, drained, SERVING), Some(200));
                    std::thread::sleep(Duration::from_millis(500));
                }
                let written = Instant::now();
                running.keep(&others);
                running.wait_for_servers(
                    "the node to leave Traefik's servers",
                    Duration::from_secs(30),
                    |servers| !servers.contains_key(&url),
                );
                (written, Instant::now())
            }
        };
        let moved_by = out_seen + Duration::from_secs(2);
        std::thread::sleep(Duration::from_millis(2500));

        // 4: thirty new browsers, none at the draining node.
        for number in 0..30 {
            let mut browser = new_browser();
            let reply = browser.request("GET", "/", &[("Authorization", bearer.as_str())], None);
            assert_eq!(reply.status, 200, "new browser {number}: {}", reply.text());
            let node = pid_in(&reply.text()).and_then(|pid| pids.get(&pid).copied());
            assert!(
                node.is_some_and(|node| node != drained),
                "new browser {number} went to node {node:?}, the draining node is {drained}"
            );
        }
        // The browsers of the draining node go on for a while longer: its
        // WebSockets are open, its instance is not idle and is not stopped.
        for _ in 0..40 {
            let counts = instances_by_node(cluster, SPACE);
            assert!(
                counts.get(&name).copied().unwrap_or(0) >= 1,
                "the draining node's instance was stopped with its browsers on it: {counts:?}"
            );
            std::thread::sleep(Duration::from_millis(250));
        }
        stop.store(true, Ordering::SeqCst);
        let saws = handles
            .into_iter()
            .map(|handle| handle.join().expect("a browser's thread ends"))
            .collect::<Vec<_>>();
        (saws, not_moved_before, moved_by)
    });
    assert!(saws.iter().any(|saw| saw.home == drained));
    for saw in &saws {
        check(saw, drained, began, not_moved_before, moved_by);
    }

    // 8: the browsers are gone, their WebSockets with them: the instance is
    // idle, is stopped, and the node reports empty; stopped, its row is
    // `left`.
    eventually(
        "the draining node's instance to be stopped as idle",
        Duration::from_secs(90),
        || (!instances_by_node(cluster, SPACE).contains_key(&name)).then_some(()),
    );
    let node = eventually("the node to report empty", Duration::from_secs(30), || {
        listed_node(cluster, &name).filter(|node| node["empty"] == true)
    });
    assert_eq!(node["state"], "draining", "{node}");
    cluster.node(drained).stop_clean();
    let rows = rows_of(cluster, &name);
    assert_eq!(
        rows.last().unwrap(),
        &("left".to_owned(), Some("stopped".to_owned())),
        "{rows:?}"
    );
}

/// [5.2e1, C162(4)] Behind the harness's balancer as an ALB behaves: the
/// draining node's `404` takes it out, new browsers go elsewhere, its
/// browsers are moved once, nothing fails, and its WebSockets stay open
/// until its instance is stopped as idle; then it is empty, and stopped
/// its row is `left`.
#[test]
fn six_browsers_with_a_websocket_behind_the_alb_mode_are_moved_once_the_draining_node_is_out() {
    drain_behind("drain_behind_the_alb_mode", Front::Alb);
}

/// [5.2e1, C162(4)] Behind a real Traefik with the documented files: the
/// drain leaves its health check up, and the browsers where they are; once
/// the node's line is out of the file new browsers go elsewhere, its
/// browsers are moved once, nothing fails, and its WebSockets stay open
/// until its instance is stopped as idle; then it is empty, and stopped its
/// row is `left`.
#[test]
fn six_browsers_with_a_websocket_behind_traefik_are_moved_once_the_draining_node_is_out_of_the_file()
 {
    drain_behind("drain_behind_traefik", Front::Proxy);
}
