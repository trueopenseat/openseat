//! The harness of stage 5.2 itself (piece 5.2-H): its lines of the
//! Verification Plan, shown with what a Hub admits today.
//!
//! Nodes outside a namespace share one runtime directory, and every Hub
//! holds a lock there for its life (piece 5.2a2): a second node beside a
//! running one stops at once with `node.name_taken`. So each fault is
//! shown with one node, the balancer with stand-in nodes, and three real
//! nodes one after another on one database and one data directory.
//!
//! What the tests need, and what they do without it:
//!
//! *   The balancer's tests need nothing but this machine.
//! *   The tests that stop the database or shift its clock run a server
//!     of their own from the server programs on the machine (`postgres`,
//!     `initdb`), and the shift needs the library `libfaketime.so.1`.
//! *   The tests of a node's way to the database, and of three nodes in
//!     turn, use the server `OPENSEAT_TEST_POSTGRES` names.
//! *   The test of a node in a process-id namespace of its own needs
//!     root, and `OPENSEAT_TEST_CLUSTER_USER` naming the user its Hub
//!     runs as.
//!
//! A test that lacks what it needs writes one line that says so and
//! passes. `OPENSEAT_REQUIRE_CLUSTER=1` makes that a failure for the
//! database and the library, `OPENSEAT_REQUIRE_CLUSTER_ROOT=1` for root.
//! `OPENSEAT_SKIP_POSTGRES=1` skips the tests with a database on purpose;
//! without it and without a server the first test below fails.

#[path = "common/cluster.rs"]
mod cluster;
mod common;

use cluster::balancer::{Balancer, BalancerOptions, Checked, Event, READY_PATH, StandIn, Standing};
use cluster::{Cluster, ClusterOptions, Freeze, Needs, NodeOptions, RuntimeDir, StartNodes};
use openseat_store::testing_postgres as pg;
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{Duration, Instant};

#[test]
fn the_cluster_tests_have_a_database_unless_the_postgres_tests_are_skipped() {
    if pg::skipped() {
        return;
    }
    assert!(
        pg::server().is_some(),
        "OPENSEAT_TEST_POSTGRES names no server, and OPENSEAT_SKIP_POSTGRES is not 1: the \
         tests of a node's way to the database did not run"
    );
    if let Err(why) = cluster::db::server_programs() {
        panic!(
            "{why}. OPENSEAT_SKIP_POSTGRES is not 1: the tests that stop the database did not run"
        );
    }
}

/// Waits up to `limit` for `done`, and fails the test with `what`.
fn eventually(what: &str, limit: Duration, mut done: impl FnMut() -> bool) -> Duration {
    let started = Instant::now();
    loop {
        if done() {
            return started.elapsed();
        }
        assert!(started.elapsed() < limit, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn lines(path: &Path) -> usize {
    std::fs::read_to_string(path).map_or(0, |text| text.lines().count())
}

// ---------------------------------------------------------------------
// The balancer, in front of stand-in nodes.

fn stand_ins(count: usize) -> (Vec<StandIn>, Balancer) {
    let nodes: Vec<StandIn> = (0..count)
        .map(|i| StandIn::start(&format!("s{i}")))
        .collect();
    let balancer = Balancer::start(
        nodes.iter().map(StandIn::backend).collect(),
        BalancerOptions::default(),
    );
    assert!(
        balancer.taken_out().is_empty(),
        "every stand-in answered the first check"
    );
    (nodes, balancer)
}

/// [5.2-H] The balancer returns 20 browsers to their node for 10 requests
/// each.
#[test]
fn the_balancer_returns_twenty_browsers_to_their_node_for_ten_requests_each() {
    let (nodes, balancer) = stand_ins(3);
    let mut by_node: BTreeMap<usize, usize> = BTreeMap::new();
    for _ in 0..20 {
        let mut browser = balancer.browser();
        assert_eq!(
            balancer.node_of(&browser),
            None,
            "a new browser has no node"
        );
        let first = browser.get("/who");
        assert_eq!(first.status, 200, "{}", first.text());
        let node = balancer
            .node_of(&browser)
            .expect("the first answer names a node");
        assert_eq!(first.text(), nodes[node].name());
        *by_node.entry(node).or_default() += 1;
        for _ in 0..10 {
            let again = browser.get("/who");
            assert_eq!(again.status, 200);
            assert_eq!(
                again.text(),
                nodes[node].name(),
                "the browser left its node"
            );
            assert_eq!(balancer.node_of(&browser), Some(node));
        }
    }
    assert_eq!(by_node.len(), 3, "new browsers are spread: {by_node:?}");
    // The first request of each and ten more: nothing else reached a node.
    let served: u64 = nodes.iter().map(StandIn::requests).sum();
    assert_eq!(served, 20 * 11);
}

/// [5.2-H] The balancer carries a WebSocket for 60 idle seconds.
#[test]
fn the_balancer_carries_a_websocket_for_sixty_idle_seconds() {
    let (nodes, balancer) = stand_ins(3);
    let mut browser = balancer.browser();
    assert_eq!(browser.get("/who").status, 200);
    let node = balancer.node_of(&browser).unwrap();
    let mut socket = browser.websocket("/ws");
    socket.send("before");
    assert_eq!(
        socket.receive(Duration::from_secs(30)),
        format!("{}: before", nodes[node].name()),
        "the WebSocket is on the browser's node"
    );
    // Idleness is what is shown: nothing passes for a minute.
    std::thread::sleep(Duration::from_secs(60));
    socket.send("after");
    assert_eq!(
        socket.receive(Duration::from_secs(30)),
        format!("{}: after", nodes[node].name())
    );
}

/// [5.2-H] The balancer takes a node out after two failed checks, and not
/// after one. The node's browsers then go elsewhere.
#[test]
fn the_balancer_takes_a_node_out_after_two_failed_checks() {
    let (nodes, balancer) = stand_ins(3);
    let mut browser = balancer.browser();
    browser.get("/who");
    let node = balancer.node_of(&browser).unwrap();
    nodes[node].set_ready(500);
    balancer.wait_for(
        "the node to be taken out",
        Duration::from_secs(60),
        |view| view.standing(node) == Standing::Out,
    );
    assert_eq!(balancer.taken_out(), vec![node]);
    // Of this node: failed twice, then out, and nothing between; it was
    // still in after the first.
    let of_node: Vec<Event> = balancer
        .events()
        .into_iter()
        .filter(|event| match event {
            Event::Check { node: n, .. } | Event::Moved { node: n, .. } => *n == node,
        })
        .collect();
    let failed = Event::Check {
        node,
        found: Checked::Failed,
    };
    assert_eq!(
        of_node[of_node.len() - 3..],
        [
            failed,
            failed,
            Event::Moved {
                node,
                from: Standing::In,
                to: Standing::Out
            },
        ],
        "{of_node:?}"
    );
    assert_eq!(
        of_node.iter().filter(|event| **event == failed).count(),
        2,
        "two failed checks, no more: {of_node:?}"
    );
    assert!(
        of_node.contains(&Event::Check {
            node,
            found: Checked::Ready
        }),
        "{of_node:?}"
    );
    let moved = browser.get("/who");
    assert_eq!(moved.status, 200);
    let now = balancer.node_of(&browser).expect("a new node is named");
    assert_ne!(
        now, node,
        "the browser of a node that is out goes elsewhere"
    );
    assert_eq!(moved.text(), nodes[now].name());
    // One good check brings it back.
    nodes[node].set_ready(200);
    balancer.wait_for("the node to be in again", Duration::from_secs(60), |view| {
        view.standing(node) == Standing::In
    });
}

/// [5.2-H] After a `404` the balancer keeps that node's browsers and
/// sends 30 of 30 new ones elsewhere.
#[test]
fn after_a_404_the_balancer_keeps_the_nodes_browsers_and_sends_thirty_new_ones_elsewhere() {
    let (nodes, balancer) = stand_ins(3);
    let mut browsers: Vec<_> = (0..9).map(|_| balancer.browser()).collect();
    for browser in &mut browsers {
        browser.get("/who");
    }
    let node = 1;
    let mut its_own: Vec<_> = browsers
        .into_iter()
        .filter(|browser| balancer.node_of(browser) == Some(node))
        .collect();
    assert_eq!(
        its_own.len(),
        3,
        "nine browsers are spread over three nodes"
    );
    nodes[node].set_ready(404);
    balancer.wait_for("the node to be kept", Duration::from_secs(60), |view| {
        view.standing(node) == Standing::Kept
    });
    assert!(
        balancer.taken_out().is_empty(),
        "a node that drains is not out"
    );
    assert_eq!(balancer.kept(), vec![node]);
    for browser in &mut its_own {
        for _ in 0..10 {
            assert_eq!(browser.get("/who").text(), nodes[node].name());
            assert_eq!(balancer.node_of(browser), Some(node));
        }
    }
    let before = nodes[node].requests();
    for _ in 0..30 {
        let mut browser = balancer.browser();
        let first = browser.get("/who");
        assert_eq!(first.status, 200);
        assert_ne!(
            balancer.node_of(&browser),
            Some(node),
            "a new browser went there"
        );
        assert_ne!(first.text(), nodes[node].name());
    }
    assert_eq!(nodes[node].requests(), before, "30 of 30 went elsewhere");
    // It stays so for as long as the node answers 404.
    balancer.next_round();
    assert_eq!(balancer.kept(), vec![node]);
}

/// [5.2-H] A response of a node that sets the balancer's cookie to another
/// node's name sends that browser's next request there.
#[test]
fn a_cookie_that_a_node_sets_sends_the_browsers_next_request_to_the_node_it_names() {
    let (nodes, balancer) = stand_ins(3);
    let mut browser = balancer.browser();
    browser.get("/who");
    let first = balancer.node_of(&browser).unwrap();
    let other = (first + 1) % 3;
    let moving = browser.get(&format!("/move/{}", nodes[other].name()));
    assert_eq!(
        moving.text(),
        nodes[first].name(),
        "the browser's node answers"
    );
    assert_eq!(balancer.node_of(&browser), Some(other));
    for _ in 0..3 {
        assert_eq!(browser.get("/who").text(), nodes[other].name());
    }
    // A browser without a cookie, whose first answer sets one: the node's
    // cookie stands, and the balancer adds none of its own.
    let mut new = balancer.browser();
    let reply = new.get(&format!("/move/{}", nodes[2].name()));
    let named: Vec<String> = reply
        .set_cookies()
        .into_iter()
        .filter(|cookie| cookie.starts_with(&format!("{}=", balancer.cookie())))
        .collect();
    assert_eq!(
        named,
        [format!("{}={}", balancer.cookie(), nodes[2].name())]
    );
    assert_eq!(new.get("/who").text(), nodes[2].name());
}

// ---------------------------------------------------------------------
// A job that writes lines, and the calls around it.

/// A bash job space, deployed with the CLI as the profile `admin`: its
/// script writes a line to `ticks` every 0.2 s until `gate` exists.
fn ticking_job(cluster: &Cluster, space: &str, ticks: &Path, gate: &Path) {
    let dir = cluster.dir().join("projects").join(space);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("main.sh"),
        format!(
            "#!/bin/bash\nwhile [ ! -e {gate} ]; do echo tick >> {ticks}; sleep 0.2; done\n\
             echo done\n",
            gate = gate.display(),
            ticks = ticks.display()
        ),
    )
    .unwrap();
    let init = cluster.cli("admin", Some(&dir), &["init"], None);
    assert_eq!(init.code, 0, "{}", init.all());
    let deployed = cluster.cli("admin", Some(&dir), &["deploy"], None);
    assert_eq!(
        deployed.code,
        0,
        "the deployment failed:\n{}",
        deployed.all()
    );
}

/// Asks the node for a run of `space`; its id.
fn run_job(node: &cluster::Node, token: &str, space: &str) -> String {
    let reply = node.api().request(
        "POST",
        &format!("/api/v1/spaces/{space}/runs"),
        Some(token),
        None,
    );
    assert_eq!(reply.status, 202, "{}", reply.text());
    reply.json()["id"].as_str().unwrap().to_owned()
}

fn run_state(node: &cluster::Node, token: &str, id: &str) -> String {
    let reply = node.api().get(&format!("/api/v1/runs/{id}"), Some(token));
    reply.json()["state"].as_str().unwrap_or("").to_owned()
}

/// One node with a first administrator and a ticking job that runs; the
/// token, the file of the job's lines, and the file that ends the job.
fn node_with_a_job(cluster: &Cluster) -> (String, std::path::PathBuf, std::path::PathBuf) {
    let token = cluster.first_admin(0);
    let ticks = cluster.dir().join("ticks");
    let gate = cluster.dir().join("gate");
    ticking_job(cluster, "ticking", &ticks, &gate);
    run_job(cluster.node(0), &token, "ticking");
    eventually("the job's first line", Duration::from_secs(120), || {
        lines(&ticks) > 0
    });
    (token, ticks, gate)
}

/// Whether the file gets lines: it has more of them within `limit`.
fn grows(path: &Path, limit: Duration) -> bool {
    let before = lines(path);
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if lines(path) > before {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

// ---------------------------------------------------------------------
// A node's way to the database.

/// [5.2-H] After "cut off" a statement of that node gets no answer and
/// another connection to the database still does.
#[test]
fn after_cut_off_a_statement_of_the_node_gets_no_answer_and_another_connection_does() {
    let test = "after_cut_off_a_statement_of_the_node_gets_no_answer";
    if !cluster::can_run(
        test,
        Needs {
            given_database: true,
            ..Needs::default()
        },
    ) {
        return;
    }
    let cluster = Cluster::start(ClusterOptions {
        nodes: 1,
        ..ClusterOptions::default()
    });
    let node = cluster.node(0);
    let database = cluster.database();
    // A connection that travels as the node's do, open before the cut.
    let mut beside = database
        .connect_through(node.relay(), Duration::from_secs(30))
        .expect("the relay passes a connection")
        .expect("the role connects");
    let one = beside.sql("SELECT 1 AS one", Duration::from_secs(30));
    assert_eq!(one.unwrap().unwrap()[0]["one"], 1);

    node.cut_database();
    let at_cut = node.relay().counts();
    assert_eq!(
        beside.sql("SELECT 1 AS one", Duration::from_secs(3)),
        None,
        "a statement on the node's way got an answer"
    );
    // The Hub's own statements: the next one it sends arrives at the
    // relay and goes no further.
    eventually(
        "a statement of the Hub at its relay",
        Duration::from_secs(60),
        || {
            // The test's own statement above is a few dozen bytes.
            node.relay().counts().from_node > at_cut.from_node + 200
        },
    );
    let held = node.relay().counts();
    assert_eq!(
        held.to_server, at_cut.to_server,
        "nothing went to the server"
    );
    assert_eq!(
        held.to_node, at_cut.to_node,
        "nothing came back to the node"
    );
    // Another connection to the database still gets its answer.
    assert_eq!(database.sql("SELECT 2 AS two")[0]["two"], 2);
    // And the node is not stopped: it answers what needs no database.
    assert_eq!(
        node.api()
            .status_within("/api/v1/meta", Duration::from_secs(10)),
        Some(200)
    );

    node.reconnect_database();
    eventually(
        "the node's bytes to pass again",
        Duration::from_secs(60),
        || {
            let now = node.relay().counts();
            now.to_server > held.to_server && now.to_node > held.to_node
        },
    );
    eventually(
        "the node to be ready again",
        Duration::from_secs(60),
        || node.api().status_within(READY_PATH, Duration::from_secs(5)) == Some(200),
    );
}

/// [5.2-H] "Slow" delays each statement by the time set, within a tenth.
#[test]
fn slow_delays_each_statement_by_the_time_set_within_a_tenth() {
    let test = "slow_delays_each_statement_by_the_time_set";
    if !cluster::can_run(
        test,
        Needs {
            given_database: true,
            ..Needs::default()
        },
    ) {
        return;
    }
    let cluster = Cluster::start(ClusterOptions {
        nodes: 1,
        start: StartNodes::None,
        ..ClusterOptions::default()
    });
    let node = cluster.node(0);
    let database = cluster.database();
    let token = cluster.first_admin(0);
    let users = || {
        let started = Instant::now();
        let users = node.api().get("/api/v1/users", Some(&token));
        assert_eq!(users.status, 200, "{}", users.text());
        started.elapsed()
    };
    let unslowed_users = users();
    assert!(
        unslowed_users < Duration::from_secs(1),
        "{unslowed_users:?}"
    );
    let mut beside = database
        .connect_through(node.relay(), Duration::from_secs(30))
        .unwrap()
        .unwrap();
    let timed = |beside: &mut cluster::db::Through| {
        let started = Instant::now();
        let answer = beside.sql("SELECT 1 AS one", Duration::from_secs(60));
        assert_eq!(answer.unwrap().unwrap()[0]["one"], 1);
        started.elapsed()
    };
    let unslowed = timed(&mut beside);
    assert!(unslowed < Duration::from_millis(500), "{unslowed:?}");

    let by = Duration::from_secs(2);
    let tenth = by / 10;
    node.slow_database(by);
    let mut took: Vec<Duration> = (0..5).map(|_| timed(&mut beside)).collect();
    for one in &took {
        assert!(*one >= by, "a statement came back early: {took:?}");
    }
    // Every statement is delayed; a runner that stands still for a moment
    // may add to one of them, so the middle one is held to the tenth.
    took.sort();
    assert!(
        took[2] <= by + tenth,
        "the delay is not the time set within a tenth: {took:?}"
    );
    // The Hub's own statements take the same way: a request that it can
    // only answer from the database waits at least as long.
    let slowed_users = users();
    assert!(
        slowed_users >= by,
        "the Hub's statements were not delayed: {slowed_users:?}"
    );

    node.reconnect_database();
    let again = timed(&mut beside);
    assert!(again < Duration::from_millis(500), "{again:?}");

    // The switch for every node does the same, and "stopped" on a server
    // that somebody else runs closes the node's connections.
    database.slow(by);
    let slowed = timed(&mut beside);
    assert!(slowed >= by && slowed <= by + tenth * 5, "{slowed:?}");
    database.slow(Duration::ZERO);
    assert!(timed(&mut beside) < Duration::from_millis(500));
    database.stop();
    let closed = beside.sql("SELECT 1 AS one", Duration::from_secs(30));
    assert!(
        matches!(closed, Some(Err(_))),
        "a stopped database closes the connection: {closed:?}"
    );
    let refused = database.sql_through(node.relay(), "SELECT 1 AS one", Duration::from_secs(30));
    assert!(matches!(refused, Some(Err(_))), "{refused:?}");
    assert_eq!(database.sql("SELECT 3 AS three")[0]["three"], 3);
    database.start();
    let back = database.sql_through(node.relay(), "SELECT 1 AS one", Duration::from_secs(30));
    assert_eq!(back.unwrap().unwrap()[0]["one"], 1);
    eventually(
        "the node to be ready again",
        Duration::from_secs(90),
        || node.api().status_within(READY_PATH, Duration::from_secs(5)) == Some(200),
    );
}

// ---------------------------------------------------------------------
// Stopping a node.

/// [5.2-H] "The Hub alone is killed" leaves its units; "stopped" leaves no
/// process of the node and no unit it started.
#[test]
fn the_hub_alone_killed_leaves_its_units_and_stopped_leaves_no_process_of_the_node() {
    let test = "the_hub_alone_killed_leaves_its_units_and_stopped_leaves_none";
    if !cluster::can_run(
        test,
        Needs {
            own_database: true,
            ..Needs::default()
        },
    ) {
        return;
    }
    let cluster = Cluster::start(ClusterOptions {
        nodes: 1,
        start: StartNodes::None,
        own_database: true,
        ..ClusterOptions::default()
    });
    let node = cluster.node(0);
    let (token, ticks, _gate) = node_with_a_job(&cluster);
    let hub = node.pid().expect("the node runs");
    let units = node.processes();
    assert!(!units.is_empty(), "the job is a process the Hub started");

    // The Hub alone.
    node.kill_hub();
    assert!(!node.runs());
    assert!(
        cluster::Process::read(hub).is_none(),
        "the Hub's process is gone"
    );
    let left = node.processes();
    assert!(
        units
            .iter()
            .any(|unit| left.iter().any(|l| l.pid == unit.pid)),
        "the job's processes are left: {units:?} then {left:?}"
    );
    assert!(grows(&ticks, Duration::from_secs(10)), "the job goes on");

    // The node starts again, after its old lease has run out, and the job
    // of the earlier Hub is still the node's.
    node.start();
    assert!(grows(&ticks, Duration::from_secs(10)));
    let before_stop = node.processes();
    assert!(!before_stop.is_empty());

    // Stopped: the Hub and everything the node's Hubs started.
    node.power_off();
    assert!(!node.runs());
    assert_eq!(node.processes(), vec![], "nothing of the node is left");
    for process in units.iter().chain(&before_stop) {
        assert!(process.now().is_none(), "{process:?} is left");
    }
    assert!(
        !grows(&ticks, Duration::from_secs(2)),
        "the job writes after the node was stopped"
    );

    // A clean stop, for comparison: the node comes back at once.
    node.start();
    let users = node.api().get("/api/v1/users", Some(&token));
    assert_eq!(users.status, 200, "{}", users.text());
    node.stop_clean();
    assert!(!node.runs());
    let started = Instant::now();
    node.restart();
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "after a clean stop the node starts at once: {:?}",
        started.elapsed()
    );
}

// ---------------------------------------------------------------------
// Freezing a node.

/// [5.2-H] A frozen node answers no request and sends no statement for the
/// time it is frozen. Frozen alone, the fixture it started writes its
/// lines throughout; frozen with what it started, the fixture writes none.
/// Woken, both go on without a restart.
#[test]
fn a_frozen_node_answers_nothing_and_sends_nothing_and_goes_on_when_woken() {
    let test = "a_frozen_node_answers_nothing_and_sends_nothing";
    if !cluster::can_run(
        test,
        Needs {
            own_database: true,
            ..Needs::default()
        },
    ) {
        return;
    }
    let cluster = Cluster::start(ClusterOptions {
        nodes: 1,
        start: StartNodes::None,
        own_database: true,
        ..ClusterOptions::default()
    });
    let node = cluster.node(0);
    let (token, ticks, gate) = node_with_a_job(&cluster);
    let run = run_job_id(node, &token);
    let hub = node.pid().unwrap();
    let sends = |limit: Duration| {
        let before = node.relay().counts().from_node;
        let deadline = Instant::now() + limit;
        while Instant::now() < deadline {
            if node.relay().counts().from_node > before {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    };
    // Longer than the time between two renewals of the Hub's lease, so
    // that a Hub that runs sends in it.
    let window = Duration::from_secs(12);
    assert!(
        sends(window * 3),
        "a Hub that runs sends statements by itself"
    );

    for what in [Freeze::HubOnly, Freeze::WithUnits] {
        node.freeze(what);
        let sent = node.relay().counts();
        let written = lines(&ticks);
        let frozen_at = Instant::now();
        assert_eq!(
            node.api()
                .status_within("/api/v1/meta", Duration::from_secs(3)),
            None,
            "{what:?}: a frozen node answered"
        );
        // The time it is frozen is what is shown.
        std::thread::sleep(window.saturating_sub(frozen_at.elapsed()));
        assert_eq!(
            node.relay().counts().from_node,
            sent.from_node,
            "{what:?}: a frozen node sent to the database"
        );
        assert_eq!(
            node.api()
                .status_within("/api/v1/meta", Duration::from_secs(1)),
            None
        );
        let now = lines(&ticks);
        match what {
            Freeze::HubOnly => assert!(
                now >= written + 10,
                "the job wrote {written} then {now} lines while the Hub alone was frozen"
            ),
            Freeze::WithUnits => assert_eq!(
                now, written,
                "the job wrote while it was frozen with the Hub"
            ),
        }

        node.wake();
        eventually("the woken node to answer", Duration::from_secs(60), || {
            node.api()
                .status_within("/api/v1/meta", Duration::from_secs(5))
                == Some(200)
        });
        assert!(sends(window * 3), "{what:?}: the woken Hub sends again");
        assert!(
            grows(&ticks, Duration::from_secs(10)),
            "{what:?}: the job goes on"
        );
        assert_eq!(node.pid(), Some(hub), "the same Hub: no restart");
        assert!(node.runs());
        assert_eq!(run_state(node, &token, &run), "running", "the same run");
    }

    // The run ends as it would have without the freezes.
    std::fs::write(&gate, "").unwrap();
    eventually("the run to end", Duration::from_secs(60), || {
        run_state(node, &token, &run) == "succeeded"
    });
}

/// The id of the one run of the space `ticking`.
fn run_job_id(node: &cluster::Node, token: &str) -> String {
    let reply = node.api().get("/api/v1/spaces/ticking/runs", Some(token));
    assert_eq!(reply.status, 200, "{}", reply.text());
    let body = reply.json();
    let runs = body
        .as_array()
        .or_else(|| body["runs"].as_array())
        .or_else(|| body["items"].as_array())
        .unwrap_or_else(|| panic!("the list of runs: {body}"));
    assert_eq!(runs.len(), 1, "{body}");
    runs[0]["id"].as_str().unwrap().to_owned()
}

// ---------------------------------------------------------------------
// The database itself.

/// [5.2-H] After `restart_shifted` by two minutes the server's own time is
/// two minutes ahead of the test's, within 2 s, and every table has the
/// rows it had.
#[test]
fn after_restart_shifted_the_servers_time_is_two_minutes_ahead_and_every_table_has_its_rows() {
    let test = "after_restart_shifted_the_servers_time_is_two_minutes_ahead";
    if !cluster::can_run(
        test,
        Needs {
            own_database: true,
            shifted_clock: true,
            ..Needs::default()
        },
    ) {
        return;
    }
    let cluster = Cluster::start(ClusterOptions {
        nodes: 1,
        start: StartNodes::None,
        own_database: true,
        ..ClusterOptions::default()
    });
    let node = cluster.node(0);
    let database = cluster.database();
    let token = cluster.first_admin(0);
    let made = node.api().request(
        "POST",
        "/api/v1/users",
        Some(&token),
        Some("{\"name\":\"ada\",\"role\":\"viewer\"}"),
    );
    assert_eq!(made.status, 201, "{}", made.text());
    // A Hub that runs writes; the rows are compared while none does.
    node.stop_clean();
    let unshifted = database.clock_ahead();
    assert!(
        unshifted.abs() < 2.0,
        "the server's clock is the machine's: {unshifted}"
    );
    let before = database.tables();
    assert!(before.len() > 10, "the schema has its tables: {before:?}");
    assert!(
        before.values().filter(|(rows, _)| *rows > 0).count() >= 3,
        "some tables have rows: {before:?}"
    );

    let two_minutes = Duration::from_secs(120);
    // Fails by itself when the shift does not show.
    database.restart_shifted(two_minutes);
    let ahead = database.clock_ahead();
    assert!(
        (ahead - 120.0).abs() <= 2.0,
        "the server's time is {ahead} s ahead of the test's"
    );
    assert_eq!(database.tables(), before, "every table has the rows it had");

    // A node serves from the shifted server, with what it stored before.
    node.start();
    let users = node.api().get("/api/v1/users", Some(&token));
    assert_eq!(users.status, 200, "{}", users.text());
    assert!(users.text().contains("\"ada\""), "{}", users.text());
    node.stop_clean();

    // And back: the machine's clock again, on the same data.
    let shifted_rows = database.tables();
    database.restart_shifted(Duration::ZERO);
    assert!(database.clock_ahead().abs() < 2.0);
    assert_eq!(database.tables(), shifted_rows);
}

/// The database stops for every node and starts again: the node stays,
/// answers "unavailable" for what needs the database, and serves again
/// without a restart.
#[test]
fn the_database_stops_and_starts_and_the_node_stays() {
    let test = "the_database_stops_and_starts_and_the_node_stays";
    if !cluster::can_run(
        test,
        Needs {
            own_database: true,
            ..Needs::default()
        },
    ) {
        return;
    }
    let cluster = Cluster::start(ClusterOptions {
        nodes: 1,
        start: StartNodes::None,
        own_database: true,
        ..ClusterOptions::default()
    });
    let node = cluster.node(0);
    let database = cluster.database();
    assert!(database.owned());
    let token = cluster.first_admin(0);
    let hub = node.pid();
    let users = || node.api().get("/api/v1/users", Some(&token)).status;
    assert_eq!(users(), 200);

    database.stop();
    let refused = database.sql_through(node.relay(), "SELECT 1 AS one", Duration::from_secs(30));
    assert!(
        matches!(refused, Some(Err(_))),
        "a stopped server refuses: {refused:?}"
    );
    eventually(
        "the node to say that its database is unavailable",
        Duration::from_secs(60),
        || users() == 503,
    );
    assert_eq!(
        node.api()
            .status_within("/api/v1/meta", Duration::from_secs(10)),
        Some(200),
        "the node answers what needs no database"
    );

    database.start();
    assert_eq!(database.sql("SELECT 1 AS one")[0]["one"], 1);
    eventually("the node to serve again", Duration::from_secs(90), || {
        users() == 200
    });
    assert_eq!(node.pid(), hub, "the same Hub: no restart");
    assert!(node.runs());
}

// ---------------------------------------------------------------------
// Three nodes, as far as a Hub admits them today.

/// Three nodes on one database and one data directory behind the
/// balancer. They share one runtime directory, and a Hub holds the lock
/// `member.lock` there for its life (C93): a second one beside it stops
/// at once with `node.name_taken`, whatever its name. So the three take
/// turns, and each serves what the others stored, in the database and in
/// the directory. The balancer follows them.
#[test]
fn three_nodes_take_turns_on_one_database_and_one_directory_behind_the_balancer() {
    let test = "three_nodes_take_turns_on_one_database_and_one_directory";
    if !cluster::can_run(
        test,
        Needs {
            given_database: true,
            ..Needs::default()
        },
    ) {
        return;
    }
    let cluster = Cluster::start(ClusterOptions {
        nodes: 3,
        balancer: true,
        start: StartNodes::None,
        ..ClusterOptions::default()
    });
    let balancer = cluster.balancer();
    let token = cluster.first_admin(0);
    let in_turn = |serving: usize| {
        balancer.wait_for(
            "the balancer to follow the nodes",
            Duration::from_secs(60),
            |view| (0..3).all(|i| (view.standing(i) == Standing::In) == (i == serving)),
        );
    };
    in_turn(0);

    // A second node beside the first: it stops, for the lock.
    let second = cluster.node(1);
    second.launch();

    // Meanwhile the first node stores something in the database and
    // something in the data directory, through the balancer.
    let mut browser = balancer.browser();
    let bearer = format!("Bearer {token}");
    let made = browser.request(
        "POST",
        "/api/v1/users",
        &[
            ("Authorization", &bearer),
            ("Content-Type", "application/json"),
        ],
        Some(b"{\"name\":\"ada\",\"role\":\"viewer\"}"),
    );
    assert_eq!(made.status, 201, "{}", made.text());
    assert_eq!(balancer.node_of(&browser), Some(0));
    let ticks = cluster.dir().join("ticks");
    let gate = cluster.dir().join("gate");
    // The gate exists: a run writes nothing and ends.
    std::fs::write(&gate, "").unwrap();
    ticking_job(&cluster, "ticking", &ticks, &gate);

    let status = second
        .ended_within(Duration::from_secs(90))
        .expect("the second node gives up");
    assert!(!status.success());
    let log = second.log();
    assert!(log.contains("node.name_taken"), "{log}");
    assert_eq!(
        cluster
            .database()
            .sql("SELECT count(*) AS n FROM nodes WHERE name = 'n1'")[0]["n"]
            .as_i64(),
        Some(0),
        "the second node wrote no row"
    );
    assert_eq!(
        cluster
            .node(0)
            .api()
            .status_within(READY_PATH, Duration::from_secs(5)),
        Some(200),
        "the first node served throughout"
    );
    assert_eq!(balancer.taken_out(), vec![1, 2]);

    for serving in [1, 2] {
        cluster.node(serving - 1).stop_clean();
        cluster.node(serving).start();
        in_turn(serving);
        // The browser follows: its old node is out.
        let users = browser.request("GET", "/api/v1/users", &[("Authorization", &bearer)], None);
        assert_eq!(users.status, 200, "{}", users.text());
        assert_eq!(balancer.node_of(&browser), Some(serving));
        assert!(users.text().contains("\"ada\""), "{}", users.text());
        // The bundle that the first node stored runs on this one.
        let node = cluster.node(serving);
        let run = run_job(node, &token, "ticking");
        eventually(
            "the run on another node to end",
            Duration::from_secs(120),
            || run_state(node, &token, &run) == "succeeded",
        );
        assert_eq!(node.runtime_dir(), cluster.data_dir().join("run"));
    }
    assert_eq!(lines(&ticks), 0);
}

// ---------------------------------------------------------------------
// A node in a process-id namespace of its own (the `host` job).

/// [5.2-H] A node started in a process-id namespace of its own sees no
/// process of the test, and the test finds its Hub under another number
/// than the node reports for itself.
#[test]
fn a_node_in_a_namespace_of_its_own_sees_no_process_of_the_test() {
    let test = "a_node_in_a_namespace_of_its_own_sees_no_process_of_the_test";
    if !cluster::can_run(
        test,
        Needs {
            own_database: true,
            root: true,
            ..Needs::default()
        },
    ) {
        return;
    }
    for runtime_dir in [RuntimeDir::Own, RuntimeDir::Of(0)] {
        let cluster = Cluster::start(ClusterOptions {
            nodes: 2,
            start: StartNodes::None,
            own_database: true,
            node_options: BTreeMap::from([(
                1,
                NodeOptions {
                    pid_namespace: true,
                    runtime_dir,
                },
            )]),
            ..ClusterOptions::default()
        });
        let node = cluster.node(1);
        node.start();
        let outside = node.pid().expect("the node runs");
        let inside = cluster::ns::number_inside(outside).expect("the Hub's numbers are read");
        assert_eq!(inside, 1, "the Hub is the first process of its namespace");
        assert_ne!(inside, outside);

        // What the node sees: itself and what it started, nothing else.
        let seen = cluster::ns::seen_by(outside);
        let here = cluster::Process::all().len();
        assert!(
            seen.iter()
                .any(|(number, line)| *number == 1 && line.contains("serve")),
            "{seen:?}"
        );
        assert!(
            seen.len() < here,
            "the node sees {} of {here} processes",
            seen.len()
        );
        let this_test = std::env::current_exe().unwrap();
        let this_test = this_test.file_name().unwrap().to_string_lossy();
        for (number, line) in &seen {
            assert!(
                !line.contains(this_test.as_ref()),
                "the node sees the test as its process {number}: {line}"
            );
            assert!(
                *number < 10_000 && *number != std::process::id(),
                "the node sees the process {number}: {line}"
            );
        }

        // What the node reports for itself: its row names the number
        // the Hub has for itself.
        let row = cluster
            .database()
            .sql("SELECT pid FROM nodes WHERE state = 'active'");
        let holder = row[0]["pid"].to_string();
        let reported: u32 = holder
            .parse()
            .unwrap_or_else(|_| panic!("the row names a process: {holder}"));
        assert_eq!(reported, inside, "{holder}");
        assert_ne!(
            reported, outside,
            "the test finds the Hub under another number"
        );

        // Its runtime directory: its own, or the first node's.
        let place = cluster.data_dir().join("run");
        let through_node = format!("/proc/{outside}/root{}", place.display());
        let seen_there = std::fs::metadata(&through_node).unwrap();
        let wanted = std::fs::metadata(node.runtime_dir()).unwrap();
        assert_eq!(
            (seen_there.dev(), seen_there.ino()),
            (wanted.dev(), wanted.ino()),
            "{runtime_dir:?}"
        );
        match runtime_dir {
            RuntimeDir::Own => {
                assert!(node.has_own_runtime_dir());
                assert_ne!(node.runtime_dir(), place);
            }
            RuntimeDir::Of(_) => assert_eq!(node.runtime_dir(), cluster.node(0).runtime_dir()),
        }

        // A clean stop reaches the Hub in its namespace, and a node
        // outside one serves the same database after it.
        node.stop_clean();
        assert!(!node.runs());
        assert!(cluster::Process::read(outside).is_none());
        cluster.node(0).start();
        assert_eq!(
            cluster
                .node(0)
                .api()
                .status_within(READY_PATH, Duration::from_secs(5)),
            Some(200)
        );
    }
}

// ---------------------------------------------------------------------
// Two Hubs with one name on one kernel (piece 5.2a2, the `host` job).

/// [5.2a2, C93] A second Hub with the name of a running one, in a
/// process-id namespace of its own, where the first's process number
/// names nothing. With the first's runtime directory it is refused at
/// once with `node.name_taken`: the first holds the lock. With a
/// runtime directory of its own it cannot have the proof: it waits, and
/// is refused (`node.name_taken` after 45 s in a build with
/// `cluster-preview`; `storage.database_in_use` after 35 s in a build
/// without, by the rule "alone"). In neither case is the first's row
/// ended or any run moved.
#[test]
fn a_second_hub_with_the_name_of_a_running_one_in_a_namespace_of_its_own_is_refused() {
    let test = "a_second_hub_with_the_name_of_a_running_one_in_a_namespace";
    if !cluster::can_run(
        test,
        Needs {
            own_database: true,
            root: true,
            ..Needs::default()
        },
    ) {
        return;
    }
    for runtime_dir in [RuntimeDir::Of(0), RuntimeDir::Own] {
        let cluster = Cluster::start(ClusterOptions {
            nodes: 2,
            start: StartNodes::None,
            own_database: true,
            node_options: BTreeMap::from([(
                1,
                NodeOptions {
                    pid_namespace: true,
                    runtime_dir,
                },
            )]),
            ..ClusterOptions::default()
        });
        let first = cluster.node(0);
        let second = cluster.node(1);
        // A job of the first, writing where the Hubs' user may write.
        let token = cluster.first_admin(0);
        let work = cluster.dir().join("work");
        std::fs::create_dir(&work).unwrap();
        std::fs::set_permissions(&work, std::os::unix::fs::PermissionsExt::from_mode(0o777))
            .unwrap();
        let (ticks, gate) = (work.join("ticks"), work.join("gate"));
        ticking_job(&cluster, "ticking", &ticks, &gate);
        run_job(first, &token, "ticking");
        eventually("the job's first line", Duration::from_secs(120), || {
            lines(&ticks) > 0
        });
        // The second takes the first's name.
        let config = std::fs::read_to_string(second.config_path()).unwrap();
        assert!(config.contains("name = \"n1\""), "{config}");
        std::fs::write(
            second.config_path(),
            config.replace("name = \"n1\"", "name = \"n0\""),
        )
        .unwrap();
        let rows = || {
            (
                cluster
                    .database()
                    .sql("SELECT id, name, state, pid FROM nodes ORDER BY id"),
                cluster
                    .database()
                    .sql("SELECT id, node_id, state FROM runs ORDER BY id"),
            )
        };
        let before = rows();
        assert_eq!(before.0.len(), 1, "{before:?}");
        let launched = Instant::now();
        second.launch();
        let status = second
            .ended_within(Duration::from_secs(90))
            .expect("the second Hub gives up");
        let waited = launched.elapsed();
        assert!(!status.success());
        let log = second.log();
        match runtime_dir {
            RuntimeDir::Of(_) => {
                assert!(log.contains("node.name_taken"), "{log}");
                assert!(waited < Duration::from_secs(20), "{waited:?}");
            }
            RuntimeDir::Own => {
                assert!(waited >= Duration::from_secs(34), "{waited:?}");
                let code = if cfg!(feature = "cluster-preview") {
                    "node.name_taken"
                } else {
                    "storage.database_in_use"
                };
                assert!(log.contains(code), "{log}");
            }
        }
        assert_eq!(rows(), before, "{runtime_dir:?}");
        assert_eq!(
            first
                .api()
                .status_within(READY_PATH, Duration::from_secs(5)),
            Some(200),
            "the first serves on"
        );
        assert!(grows(&ticks, Duration::from_secs(10)), "the job goes on");
        std::fs::write(&gate, "").unwrap();
    }
}

/// [5.2a2] Three nodes on one database and one data directory, each in
/// a namespace of its own with a runtime directory of its own, all
/// become `active`, and each lists the three. Each runs the job of a
/// space that was deployed through the first. Needs a build with the
/// feature `cluster-preview`: a build without admits one member (C90).
#[test]
fn three_nodes_at_once_are_all_active_and_each_runs_a_space_deployed_through_another() {
    let test = "three_nodes_at_once_are_all_active";
    if !cfg!(feature = "cluster-preview") {
        eprintln!("skipped: {test}: this build admits one member (C90)");
        return;
    }
    if !cluster::can_run(
        test,
        Needs {
            own_database: true,
            root: true,
            ..Needs::default()
        },
    ) {
        return;
    }
    let own = NodeOptions {
        pid_namespace: true,
        runtime_dir: RuntimeDir::Own,
    };
    let cluster = Cluster::start(ClusterOptions {
        nodes: 3,
        start: StartNodes::None,
        own_database: true,
        node_options: BTreeMap::from([(0, own), (1, own), (2, own)]),
        ..ClusterOptions::default()
    });
    let token = cluster.first_admin(0);
    cluster.node(1).start();
    cluster.node(2).start();
    let rows = cluster
        .database()
        .sql("SELECT name, state FROM nodes ORDER BY name");
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert!(rows.iter().all(|row| row["state"] == "active"), "{rows:?}");
    for node in cluster.nodes() {
        let listed = node.api().get("/api/v1/admin/nodes", Some(&token));
        assert_eq!(listed.status, 200, "{}", listed.text());
        let listed = listed.json()["nodes"].as_array().unwrap().clone();
        let names: Vec<&str> = listed
            .iter()
            .map(|row| row["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["n0", "n1", "n2"], "{}", node.name());
        assert!(
            listed.iter().all(|row| row["state"] == "active"
                && row["this"].as_bool().unwrap_or(false) == (row["name"] == node.name())),
            "{listed:?}"
        );
    }
    // A job deployed through the first node runs on each.
    let work = cluster.dir().join("work");
    std::fs::create_dir(&work).unwrap();
    std::fs::set_permissions(&work, std::os::unix::fs::PermissionsExt::from_mode(0o777)).unwrap();
    let (ticks, gate) = (work.join("ticks"), work.join("gate"));
    // The gate exists: a run writes nothing and ends.
    std::fs::write(&gate, "").unwrap();
    ticking_job(&cluster, "ticking", &ticks, &gate);
    for node in cluster.nodes() {
        let run = run_job(node, &token, "ticking");
        eventually(
            "the run on a node the space was not deployed through",
            Duration::from_secs(120),
            || run_state(node, &token, &run) == "succeeded",
        );
    }
}

/// [5.2a2] The schedules fire once per firing across three nodes for
/// ten minutes, with the holder of the `scheduler` lease stopped once
/// between two firings: the next firing happens once, from another node.
/// Needs a build with the feature `cluster-preview`.
#[test]
fn the_schedules_fire_once_per_firing_across_three_nodes_for_ten_minutes() {
    let test = "the_schedules_fire_once_per_firing_across_three_nodes";
    if !cfg!(feature = "cluster-preview") {
        eprintln!("skipped: {test}: this build admits one member (C90)");
        return;
    }
    if !cluster::can_run(
        test,
        Needs {
            own_database: true,
            root: true,
            ..Needs::default()
        },
    ) {
        return;
    }
    let own = NodeOptions {
        pid_namespace: true,
        runtime_dir: RuntimeDir::Own,
    };
    let cluster = Cluster::start(ClusterOptions {
        nodes: 3,
        start: StartNodes::None,
        own_database: true,
        node_options: BTreeMap::from([(0, own), (1, own), (2, own)]),
        ..ClusterOptions::default()
    });
    // A schedule may fire every minute here.
    for node in cluster.nodes() {
        let config = std::fs::read_to_string(node.config_path()).unwrap();
        std::fs::write(
            node.config_path(),
            format!("{config}\n[limits]\nschedule_firings_per_day = 1440\n"),
        )
        .unwrap();
    }
    let _token = cluster.first_admin(0);
    cluster.node(1).start();
    cluster.node(2).start();
    // A job that ends at once, every minute.
    let dir = cluster.dir().join("projects").join("minutely");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("main.sh"), "#!/bin/bash\necho done\n").unwrap();
    std::fs::write(
        dir.join("openseat.toml"),
        "schema_version = 1\n\n[space]\nname = \"minutely\"\ntype = \"script-bash\"\n\n\
         [job]\nschedule = \"* * * * *\"\n",
    )
    .unwrap();
    let deployed = cluster.cli("admin", Some(&dir), &["deploy"], None);
    assert_eq!(deployed.code, 0, "{}", deployed.all());
    let firings = || {
        cluster.database().sql(
            "SELECT r.scheduled_for AS at, count(*) AS n, min(r.node_id) AS node \
             FROM runs r JOIN spaces s ON s.id = r.space_id \
             WHERE s.name = 'minutely' AND r.scheduled_for IS NOT NULL \
             GROUP BY r.scheduled_for ORDER BY r.scheduled_for",
        )
    };
    let started = Instant::now();
    eventually("the third firing", Duration::from_secs(240), || {
        firings().len() >= 3
    });
    // The holder of the lease is stopped, between two firings.
    let holder = cluster.database().sql(
        "SELECT n.name AS name FROM leases l JOIN nodes n ON n.id = l.holder \
         WHERE l.name = 'scheduler'",
    );
    let holder = holder[0]["name"].as_str().unwrap().to_owned();
    let stopped = cluster
        .nodes()
        .iter()
        .find(|node| node.name() == holder)
        .expect("the holder is a node");
    let before_stop = firings().len();
    stopped.stop_clean();
    eventually(
        "a firing after the holder stopped",
        Duration::from_secs(150),
        || firings().len() > before_stop,
    );
    let after = cluster.database().sql(
        "SELECT n.name AS name FROM leases l JOIN nodes n ON n.id = l.holder \
         WHERE l.name = 'scheduler'",
    );
    assert_ne!(
        after[0]["name"],
        holder.as_str(),
        "another node holds the lease"
    );
    while started.elapsed() < Duration::from_secs(600) {
        std::thread::sleep(Duration::from_secs(5));
    }
    let fired = firings();
    assert!(
        fired.len() >= 9,
        "ten minutes of a minute's schedule: {fired:?}"
    );
    for firing in &fired {
        assert_eq!(firing["n"], 1, "a firing happened twice: {fired:?}");
    }
    // No minute was left out.
    let times: Vec<i64> = fired.iter().map(|f| f["at"].as_i64().unwrap()).collect();
    for pair in times.windows(2) {
        assert_eq!(pair[1] - pair[0], 60_000, "a firing is missing: {times:?}");
    }
}
