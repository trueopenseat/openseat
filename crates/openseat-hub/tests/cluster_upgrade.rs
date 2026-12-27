//! A rolling upgrade across one release (stage 5.2, piece 5.2e2, C13,
//! C105): a node of the release before that is restarted after the first
//! node of the new release has migrated still starts and serves; a node
//! two serials away is not made a member; and `openseat-hub check
//! --upgrade` says each of these in advance.
//!
//! The nodes are real Hubs on one database. A previous release's binary is
//! not at hand in the harness, so one build stands for each release: the
//! feature `test-serial` lets `OPENSEAT_TEST_SERIAL` set the serial a node
//! compares by (the previous release, this one, one two away), and the
//! migration of "the new release" is a row in `schema_migrations` that
//! this binary does not know, written with the serial of the release that
//! added it. The tests need a build with the features `test-hooks`
//! and `test-serial`, the database of the harness, and Python at
//! `/usr/local/bin/python3`; without them each test writes one line and
//! passes.
//!
//! Three tests are of a space whose owner is of a kind that this release
//! cannot read, as a later one may write it (DL-4): a node leaves such a
//! space alone, also beside a node of the next serial. The store's
//! `testing_galaxies` writes such an owner. That a release before galaxies
//! leaves a galaxy's space alone is not shown here, since this build knows
//! galaxies. One test is of a space that moves into a galaxy while two
//! nodes run it, and one of a cluster upgraded node by node, where galaxies
//! wait for the last node.
//!
//! The last test is of a member of the serial before uploaded programs
//! (RS6), and of the operator's switch for them in a running cluster.

#[path = "common/cluster.rs"]
mod cluster;
mod common;
#[path = "common/cluster_content.rs"]
mod content;
#[path = "common/draining.rs"]
mod draining;
#[path = "common/types_dir.rs"]
mod types_dir;

use cluster::balancer::{Browser, Socket};
use cluster::{Cluster, ClusterOptions, Needs, NodeOptions, RuntimeDir, StartNodes};
use openseat_store::HubStore;
use openseat_store::model::{MoveTo, Principal};
use openseat_store::repo::{GalaxyRepo, SpaceRepo};
use openseat_store::testing_galaxies as newer;
use std::collections::BTreeSet;
use std::time::{Duration, Instant};

const CLUSTER: &str = "\n[cluster]\nnode_timeout = \"25s\"\nrun_grace = \"2m\"\n";

/// The serial of the previous release, of this one, and of a release two
/// below this one's (and so two away from it, and one from the previous).
const PREVIOUS: u32 = 10;
const NEW: u32 = 11;
const TWO_AWAY: u32 = NEW - 2;

fn three_nodes(test: &str) -> Option<Cluster> {
    nodes_of(test, 3)
}

/// `nodes` nodes with the `[cluster]` times, none of them started; `None`
/// where the test cannot run.
fn nodes_of(test: &str, nodes: usize) -> Option<Cluster> {
    if !cfg!(feature = "test-hooks") || !cfg!(feature = "test-serial") {
        eprintln!("skipped: {test}: needs the features test-hooks and test-serial");
        assert!(
            std::env::var("OPENSEAT_REQUIRE_CLUSTER").as_deref() != Ok("1"),
            "{test} cannot run without the features test-hooks and test-serial"
        );
        return None;
    }
    if !cluster::can_run(
        test,
        Needs {
            given_database: true,
            ..Needs::default()
        },
    ) {
        return None;
    }
    let own = NodeOptions {
        pid_namespace: false,
        runtime_dir: RuntimeDir::Own,
    };
    let cluster = Cluster::start(ClusterOptions {
        nodes,
        start: StartNodes::None,
        node_options: (0..nodes).map(|index| (index, own)).collect(),
        ..ClusterOptions::default()
    });
    for node in cluster.nodes() {
        let config = std::fs::read_to_string(node.config_path()).unwrap();
        std::fs::write(node.config_path(), format!("{config}{CLUSTER}")).unwrap();
    }
    Some(cluster)
}

fn eventually(what: &str, limit: Duration, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    loop {
        if done() {
            return;
        }
        assert!(started.elapsed() < limit, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// The state of the node's live row; empty when it has none.
fn live_state(cluster: &Cluster, name: &str) -> String {
    cluster
        .database()
        .sql(&format!(
            "SELECT state FROM nodes WHERE name = '{name}' AND ended_at IS NULL"
        ))
        .first()
        .and_then(|row| row["state"].as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// The migration the "new release" added, which this binary does not know.
fn unknown_number() -> i64 {
    openseat_store::postgres::PgStore::SCHEMA_VERSION + 1
}

#[test]
fn a_node_of_the_release_before_restarts_and_serves_and_a_node_two_away_is_refused() {
    let Some(cluster) = three_nodes("a_node_of_the_release_before_restarts") else {
        return;
    };
    cluster
        .node(0)
        .set_env("OPENSEAT_TEST_SERIAL", &PREVIOUS.to_string());
    cluster
        .node(1)
        .set_env("OPENSEAT_TEST_SERIAL", &NEW.to_string());
    cluster
        .node(2)
        .set_env("OPENSEAT_TEST_SERIAL", &TWO_AWAY.to_string());

    // The cluster of the release before: one node.
    let token = cluster.first_admin(0);
    assert!(!token.is_empty());
    eventually("the first node active", Duration::from_secs(90), || {
        live_state(&cluster, "n0") == "active"
    });

    // In advance: a node of the new release can join, and says which
    // migrations it would apply.
    let advance = cluster.node(1).operator(&["check", "--upgrade"]);
    assert_eq!(advance.code, 0, "{}", advance.all());
    assert!(
        advance.stdout.contains("this binary can join the cluster"),
        "{}",
        advance.stdout
    );
    assert!(advance.stdout.contains("`n0`"), "{}", advance.stdout);

    // The first node of the new release joins; it has migrated: the
    // migration of its release is recorded with its serial.
    cluster.node(1).start();
    eventually("the second node active", Duration::from_secs(90), || {
        live_state(&cluster, "n1") == "active"
    });
    let number = unknown_number();
    cluster.database().sql(&format!(
        "INSERT INTO schema_migrations (number, applied_at, release_serial) \
         VALUES ({number}, 1, {NEW}) RETURNING number"
    ));

    // In advance, for the node of the release before that is to restart:
    // the database is one release ahead, it starts, and it can join.
    let advance = cluster.node(0).operator(&["check", "--upgrade"]);
    assert_eq!(advance.code, 0, "{}", advance.all());
    assert!(
        advance
            .stdout
            .contains(&format!("{number} (release serial {NEW})")),
        "{}",
        advance.stdout
    );
    assert!(
        advance.stdout.contains("at most one release ahead"),
        "{}",
        advance.stdout
    );
    assert!(advance.stdout.contains("verdict: OK"), "{}", advance.stdout);

    // It restarts and serves, as its own successor.
    cluster.node(0).restart();
    eventually("the restarted node active", Duration::from_secs(90), || {
        live_state(&cluster, "n0") == "active"
    });
    assert_eq!(
        cluster
            .node(0)
            .api()
            .status_within("/api/v1/meta", Duration::from_secs(5)),
        Some(200)
    );
    let me = cluster
        .node(0)
        .api()
        .request("GET", "/api/v1/users/me", Some(&token), None);
    assert_eq!(me.status, 200, "{}", me.text());

    // A node two serials away: said in advance, and not made a member.
    let advance = cluster.node(2).operator(&["check", "--upgrade"]);
    assert_ne!(advance.code, 0, "{}", advance.all());
    assert!(advance.stdout.contains("AHEAD"), "{}", advance.stdout);
    assert!(
        advance.stdout.contains("would NOT join"),
        "{}",
        advance.stdout
    );
    cluster.node(2).launch();
    let ended = cluster
        .node(2)
        .ended_within(Duration::from_secs(120))
        .expect("a node two serials away is refused at the start");
    assert!(!ended.success(), "ended with {ended}");
    // The database holds a migration of a release two ahead of it, so the
    // database is what it refuses first.
    let log = cluster.node(2).log();
    assert!(log.contains("at most one ahead"), "{log}");
    assert_eq!(live_state(&cluster, "n2"), "", "no member was made");
    // Where the database is no obstacle (the migration is not there), the
    // join rule is: more than one serial from a member, no member is made.
    cluster.database().sql(&format!(
        "DELETE FROM schema_migrations WHERE number = {number} RETURNING number"
    ));
    cluster.node(2).launch();
    let ended = cluster
        .node(2)
        .ended_within(Duration::from_secs(120))
        .expect("a node two serials away is refused at the join");
    assert!(!ended.success(), "ended with {ended}");
    let log = cluster.node(2).log();
    assert!(log.contains("node.mismatch"), "{log}");
    assert!(log.contains("more than one"), "{log}");
    assert_eq!(live_state(&cluster, "n2"), "", "no member was made");
    // The cluster went on serving meanwhile.
    for index in 0..2 {
        assert_eq!(
            cluster
                .node(index)
                .api()
                .status_within("/api/v1/meta", Duration::from_secs(5)),
            Some(200)
        );
    }
}

#[test]
fn a_database_two_releases_ahead_is_refused_and_check_says_so_first() {
    let Some(cluster) = three_nodes("a_database_two_releases_ahead") else {
        return;
    };
    cluster
        .node(0)
        .set_env("OPENSEAT_TEST_SERIAL", &PREVIOUS.to_string());
    let token = cluster.first_admin(0);
    assert!(!token.is_empty());
    eventually("the node active", Duration::from_secs(90), || {
        live_state(&cluster, "n0") == "active"
    });
    // The migration of a release two ahead of this node.
    let number = unknown_number();
    let two_ahead = PREVIOUS + 2;
    cluster.database().sql(&format!(
        "INSERT INTO schema_migrations (number, applied_at, release_serial) \
         VALUES ({number}, 1, {two_ahead}) RETURNING number"
    ));
    let advance = cluster.node(0).operator(&["check", "--upgrade"]);
    assert_ne!(advance.code, 0, "{}", advance.all());
    assert!(advance.stdout.contains("TOO NEW"), "{}", advance.stdout);
    assert!(
        advance.stdout.contains("verdict: NOT OK"),
        "{}",
        advance.stdout
    );
    // And it does refuse.
    cluster.node(0).stop_clean();
    cluster.node(0).launch();
    let ended = cluster
        .node(0)
        .ended_within(Duration::from_secs(120))
        .expect("a Hub on a database two releases ahead ends at the start");
    assert!(!ended.success(), "ended with {ended}");
    let log = cluster.node(0).log();
    assert!(log.contains("at most one ahead"), "{log}");
}

// ---------------------------------------------------------------------
// Beside a release with another kind of owner, and spaces of a galaxy.

/// The serial of this release, and of the next one, which writes a kind of
/// owner that this one cannot read.
const THIS_RELEASE: u32 = openseat_types::release::SERIAL;
const NEXT_RELEASE: u32 = THIS_RELEASE + 1;

/// Two nodes that know the service of [`content`], none of them started.
/// The directory of types is to be kept for the test's length.
fn two_nodes_with_services(test: &str) -> Option<(Cluster, tempfile::TempDir)> {
    let cluster = nodes_of(test, 2)?;
    let types = types_dir::new();
    std::fs::write(types.path().join("plainsocket.star"), content::TYPE).unwrap();
    for node in cluster.nodes() {
        let config = std::fs::read_to_string(node.config_path()).unwrap();
        std::fs::write(
            node.config_path(),
            format!(
                "{config}\n[content_types]\ndir = \"{}\"\n",
                types.path().display()
            ),
        )
        .unwrap();
        node.set_env("OPENSEAT_TEST_SERIAL", &THIS_RELEASE.to_string());
    }
    Some((cluster, types))
}

/// Gives the space to an owner this release cannot read, as a node of the
/// next release does: it writes the owner and raises the space's `wanted`
/// number, by which every node learns that the space changed.
fn give_away(cluster: &Cluster, space: &str) {
    cluster.database().with_store(async |store: &HubStore| {
        newer::add_newer_schema(store).await.unwrap();
        let row = store.space_by_name(space).await.unwrap().unwrap();
        newer::write_owners(store, row.id, None, None)
            .await
            .unwrap();
    });
    cluster.database().sql(&format!(
        "UPDATE space_placement SET wanted = wanted + 1, revision = revision + 1 \
         WHERE space_id = (SELECT id FROM spaces WHERE name = '{space}')"
    ));
}

/// The space goes into the galaxy `analytics`, which `admin` owns, by the
/// move that a node of this release makes in the store.
fn move_to_analytics(cluster: &Cluster, space: &str) {
    cluster.database().with_store(async |store: &HubStore| {
        let row = store.space_by_name(space).await.unwrap().unwrap();
        let analytics = openseat_store::conformance::galaxy("analytics");
        let owner = openseat_store::conformance::galaxy_member(
            &analytics,
            Principal::User(row.owner.user().unwrap()),
            "owner",
        );
        store.insert_galaxy(&analytics, &owner, 10).await.unwrap();
        let to = MoveTo::Galaxy(analytics.id);
        store
            .move_space(
                row.id,
                row.revision,
                to,
                row.updated_at + 1,
                &openseat_store::conformance::galaxies::move_events(row.id),
            )
            .await
            .unwrap();
    });
}

/// What a node answers at the address of a space: the status, and the text
/// of the service or the code of the refusal.
fn open(cluster: &Cluster, node: usize, space: &str, token: &str) -> (u16, String) {
    let node = cluster.node(node);
    let reply = common::http(
        node.port(),
        "GET",
        &node.space_host(space),
        "/",
        &[("Authorization", &format!("Bearer {token}"))],
        None,
    );
    let text = reply.text();
    let code = serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|body| body["code"].as_str().map(str::to_owned));
    (reply.status, code.unwrap_or(text))
}

/// The service's answer when the node serves the space, waited for: the
/// text that names the instance.
fn served(cluster: &Cluster, node: usize, space: &str, token: &str) -> String {
    let mut last = (0, String::new());
    let started = Instant::now();
    while last.0 != 200 {
        assert!(
            started.elapsed() < Duration::from_secs(120),
            "node {node} does not serve {space}: {last:?}"
        );
        last = open(cluster, node, space, token);
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(last.1.starts_with("pid="), "{last:?}");
    last.1
}

fn elsewhere() -> (u16, String) {
    (503, "node.space_elsewhere".to_owned())
}

/// The owner's columns and the revision of a space, as they are stored.
fn owner_row(cluster: &Cluster, space: &str) -> serde_json::Value {
    cluster
        .database()
        .sql(&format!(
            "SELECT owner_id, galaxy_id, revision, active_version_id FROM spaces \
             WHERE name = '{space}'"
        ))
        .remove(0)
}

fn no_node_calls_anything_corrupt(cluster: &Cluster) {
    for node in cluster.nodes() {
        let log = node.log();
        let line = log
            .lines()
            .find(|line| line.to_ascii_lowercase().contains("corrupt"));
        assert_eq!(line, None, "node {}", node.name());
    }
}

/// DL-4: two nodes of this release leave a space whose owner they cannot
/// read to a node of the release that wrote the owner: both answer `503` and
/// run nothing of it. An account's space is served and deployed as before,
/// and a node started again starts.
#[test]
fn two_nodes_leave_a_space_of_an_unknown_owner_to_the_newer() {
    let Some((cluster, _types)) = two_nodes_with_services("two_nodes_one_release_apart") else {
        return;
    };
    let token = cluster.first_admin(0);
    cluster.node(1).start();
    for space in ["ingest", "sales"] {
        content::deploy_on(&cluster, space, 1, 2, "");
        for node in 0..2 {
            served(&cluster, node, space, &token);
        }
    }

    give_away(&cluster, "ingest");
    let given = owner_row(&cluster, "ingest");
    assert!(given["owner_id"].is_null() && given["galaxy_id"].is_null());
    let left_alone = |when: &str| {
        for node in 0..2 {
            eventually("the node to refuse", Duration::from_secs(30), || {
                open(&cluster, node, "ingest", &token) == elsewhere()
            });
            served(&cluster, node, "sales", &token);
        }
        eventually("no instance of the space", Duration::from_secs(30), || {
            draining::instances_by_node(&cluster, "ingest").is_empty()
        });
        assert_eq!(owner_row(&cluster, "ingest"), given, "{when}");
    };
    left_alone("after it was given");

    // A node started again finds the owner at its start.
    cluster.node(0).restart();
    eventually("the restarted node active", Duration::from_secs(90), || {
        live_state(&cluster, "n0") == "active"
    });
    left_alone("after a start beside it");
    // The minimum of `ingest` is 1, and nobody makes it up: some looks of
    // the poll for spaces below their minimum pass.
    std::thread::sleep(Duration::from_secs(12));
    let started = draining::instances_by_node(&cluster, "ingest");
    assert!(started.is_empty(), "{started:?}");
    left_alone("after some polls");
    // An account's space is deployed beside it.
    content::deploy_on(&cluster, "sales", 1, 2, "");
    for node in 0..2 {
        served(&cluster, node, "sales", &token);
        assert_eq!(live_state(&cluster, &format!("n{node}")), "active");
    }
    no_node_calls_anything_corrupt(&cluster);
}

/// GX-17, GX-64: a space that runs on two nodes moves into a galaxy. Each
/// node learns it from the space's number and replaces its instance; the
/// space is served all the time, and a node started again runs it.
#[test]
fn both_nodes_replace_their_instances_when_a_space_moves_into_a_galaxy() {
    let Some((cluster, _types)) = two_nodes_with_services("both_nodes_follow_a_move") else {
        return;
    };
    let token = cluster.first_admin(0);
    cluster.node(1).start();
    content::deploy_on(&cluster, "ingest", 0, 2, "");
    let before: Vec<String> = (0..2)
        .map(|node| served(&cluster, node, "ingest", &token))
        .collect();
    move_to_analytics(&cluster, "ingest");
    let moved = Instant::now();
    let mut now = before.clone();
    while (0..2).any(|node| before.contains(&now[node])) {
        assert!(
            moved.elapsed() < Duration::from_secs(60),
            "an instance of before the move still answers: {now:?}"
        );
        for (node, now) in now.iter_mut().enumerate() {
            let answer = open(&cluster, node, "ingest", &token);
            assert_eq!(answer.0, 200, "node {node}: {answer:?}");
            *now = answer.1;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    cluster.node(0).restart();
    eventually("the restarted node active", Duration::from_secs(90), || {
        live_state(&cluster, "n0") == "active"
    });
    for node in 0..2 {
        served(&cluster, node, "ingest", &token);
    }
    no_node_calls_anything_corrupt(&cluster);
}

/// DL-4: a space is given to an owner no node can read while each node has its route in the
/// cache, an instance of it and an open WebSocket. No node starts another
/// instance; each request is answered by the instance of before or by
/// `node.space_elsewhere`, and soon only so; the WebSockets are closed. The
/// WebSocket of another space stays open.
#[test]
fn a_space_given_away_is_let_go_with_its_cached_route_and_its_websockets() {
    let Some((cluster, _types)) = two_nodes_with_services("a_space_given_away") else {
        return;
    };
    let token = cluster.first_admin(0);
    cluster.node(1).start();
    // A minimum of 0: only the space's number tells a node of the change.
    content::deploy_on(&cluster, "ingest", 0, 2, "");
    content::deploy_on(&cluster, "sales", 0, 2, "");
    let bearer = format!("Bearer {token}");
    let connect = |node: usize, space: &str| -> Socket {
        let node = cluster.node(node);
        Browser::at(node.port(), &node.space_host(space))
            .websocket_with("/ws", &[("Authorization", bearer.as_str())])
    };
    let echo = |socket: &mut Socket, text: &str| {
        socket.send(text);
        let answer = socket.receive(Duration::from_secs(10));
        assert!(answer.ends_with(&format!(":{text}")), "{answer}");
    };
    let mut instances = Vec::new();
    let mut sockets = Vec::new();
    for node in 0..2 {
        instances.push(served(&cluster, node, "ingest", &token));
        let mut socket = connect(node, "ingest");
        echo(&mut socket, "before");
        sockets.push(socket);
    }
    let sales = served(&cluster, 0, "sales", &token);
    let mut kept = connect(0, "sales");
    echo(&mut kept, "before");

    // The route is in each node's cache when the space changes hands.
    for (node, instance) in instances.iter().enumerate() {
        assert_eq!(&served(&cluster, node, "ingest", &token), instance);
    }
    give_away(&cluster, "ingest");
    let given = Instant::now();
    let mut answers = [Vec::new(), Vec::new()];
    while given.elapsed() < Duration::from_secs(20) {
        for (node, seen) in answers.iter_mut().enumerate() {
            seen.push((given.elapsed(), open(&cluster, node, "ingest", &token)));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    for (node, seen) in answers.iter().enumerate() {
        let served_by_the_old = (200, instances[node].clone());
        let first = seen
            .iter()
            .position(|(_, answer)| *answer != served_by_the_old)
            .unwrap_or_else(|| panic!("node {node} still serves the space after 20 s"));
        assert!(
            seen[first].0 < Duration::from_secs(10),
            "node {node} served the space for {:?}",
            seen[first].0
        );
        let others: BTreeSet<_> = seen[first..].iter().map(|(_, answer)| answer).collect();
        assert_eq!(others, BTreeSet::from([&elsewhere()]), "node {node}");
    }
    for (node, socket) in sockets.iter_mut().enumerate() {
        assert!(
            socket.closed_within(Duration::from_secs(5)),
            "the WebSocket at node {node} is still open 20 s after the space was given away"
        );
    }
    // A new WebSocket is refused as a request is.
    for node in cluster.nodes() {
        let refused = common::http(
            node.port(),
            "GET",
            &node.space_host("ingest"),
            "/ws",
            &[
                ("Authorization", bearer.as_str()),
                ("Connection", "Upgrade"),
                ("Upgrade", "websocket"),
                ("Sec-WebSocket-Version", "13"),
                ("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ=="),
            ],
            None,
        );
        assert_eq!(refused.status, 503, "{}", refused.text());
        assert!(
            refused.text().contains("node.space_elsewhere"),
            "{}",
            refused.text()
        );
    }
    eventually("no instance of the space", Duration::from_secs(10), || {
        draining::instances_by_node(&cluster, "ingest").is_empty()
    });
    // The other space went on: the same instance, the same WebSocket.
    echo(&mut kept, "after");
    assert_eq!(served(&cluster, 0, "sales", &token), sales);
    no_node_calls_anything_corrupt(&cluster);
}

/// DL-4, C13: an older node beside a newer one is stopped while its run
/// goes, the run's space gets an owner it cannot read, and the older node joins
/// again. It leaves the run as it is, is empty in a drain that has a
/// deadline, and is upgraded; the run goes on through all of it, for a node
/// that can read the owner.
#[test]
fn an_older_node_drains_and_is_upgraded_beside_a_run_it_left_for_the_newer() {
    let Some((cluster, _types)) = two_nodes_with_services("an_older_node_is_upgraded") else {
        return;
    };
    cluster
        .node(1)
        .set_env("OPENSEAT_TEST_SERIAL", &NEXT_RELEASE.to_string());
    // The older node is alone when the run starts, so the run is its own.
    let token = cluster.first_admin(0);
    let (lines, hold) = content::job(&cluster, "ingest");
    std::fs::write(&hold, "").unwrap();
    let asked =
        cluster
            .node(0)
            .api()
            .request("POST", "/api/v1/spaces/ingest/runs", Some(&token), None);
    assert_eq!(asked.status, 202, "{}", asked.text());
    let (run, _) = draining::eventually("the run to go", Duration::from_secs(120), || {
        content::going(&cluster, "ingest").into_iter().next()
    });
    let row = || {
        cluster
            .database()
            .sql(&format!(
                "SELECT state, reason, exit_code, finished_at FROM runs \
                 WHERE id = '{run}'"
            ))
            .remove(0)
    };
    let before = row();

    // The newer node joins.
    cluster.node(1).start();
    eventually("the newer node active", Duration::from_secs(90), || {
        live_state(&cluster, "n1") == "active"
    });
    let serials = || {
        cluster
            .database()
            .sql("SELECT name, release_serial FROM nodes WHERE ended_at IS NULL ORDER BY name")
            .iter()
            .map(|row| row["release_serial"].as_u64().unwrap())
            .collect::<Vec<_>>()
    };
    let (old, new) = (u64::from(THIS_RELEASE), u64::from(NEXT_RELEASE));
    assert_eq!(serials(), [old, new]);

    // The older node is stopped and joins again: the owner is another.
    cluster.node(0).stop_clean();
    give_away(&cluster, "ingest");
    cluster.node(0).start();
    eventually("the older node active", Duration::from_secs(90), || {
        live_state(&cluster, "n0") == "active"
    });
    assert_eq!(serials(), [old, new]);
    let going = || content::going(&cluster, "ingest");
    assert_eq!(going(), [(run.clone(), "n0".to_owned())]);
    assert_eq!(row(), before, "after the older node's start");

    // It drains, and its deadline does not end the run.
    let ran = draining::drain_command(&cluster, "n0", Some("5s"));
    assert_eq!(ran.code, 0, "{}", ran.all());
    draining::eventually("the node to report empty", Duration::from_secs(60), || {
        draining::listed_node(&cluster, "n0").filter(|node| node["empty"] == true)
    });
    std::thread::sleep(Duration::from_secs(10));
    assert_eq!(row(), before, "after the drain's deadline");

    // It is upgraded: its orderly stop ended the drain, though the run went
    // on. The newer release joins as this node, is active, and has the run
    // as its own.
    cluster.node(0).stop_clean();
    cluster
        .node(0)
        .set_env("OPENSEAT_TEST_SERIAL", &NEXT_RELEASE.to_string());
    cluster.node(0).start();
    eventually("the upgraded node active", Duration::from_secs(90), || {
        live_state(&cluster, "n0") == "active"
    });
    assert_eq!(serials(), [new, new]);
    // Some looks of the janitor and of the runs' own watch pass.
    std::thread::sleep(Duration::from_secs(15));
    assert_eq!(row(), before, "after the upgrade");
    assert_eq!(going(), [(run.clone(), "n0".to_owned())]);
    // One process ran it, and it runs still.
    assert_eq!(std::fs::read_to_string(&lines).unwrap(), "+\n");
    std::fs::remove_file(&hold).unwrap();
    eventually("the run's own end", Duration::from_secs(10), || {
        std::fs::read_to_string(&lines).unwrap() == "+\n-\n"
    });
    no_node_calls_anything_corrupt(&cluster);
}

/// GX-60: a cluster is upgraded node by node. No galaxy is made before the
/// last node is; then each node makes one. A node of the release before that
/// is started again afterwards is not kept out, so an administrator must not
/// start one (`docs/upgrade.md`): the galaxies stay, and no more are made.
#[test]
fn galaxies_wait_for_the_last_node_of_a_rolling_upgrade() {
    const WITH: u32 = openseat_types::release::GALAXIES_SERIAL;
    let Some(cluster) = nodes_of("galaxies_wait_for_the_last_node", 2) else {
        return;
    };
    let release = |node: usize, serial: u32| {
        cluster
            .node(node)
            .set_env("OPENSEAT_TEST_SERIAL", &serial.to_string());
    };
    let active = |index: usize| {
        let name = format!("n{index}");
        eventually(
            &format!("node {name} active"),
            Duration::from_secs(90),
            || live_state(&cluster, &name) == "active",
        );
    };
    let upgrade = |node: usize| {
        cluster.node(node).stop_clean();
        release(node, WITH);
        cluster.node(node).start();
        active(node);
    };
    release(0, WITH - 1);
    release(1, WITH - 1);
    let token = cluster.first_admin(0);
    active(0);
    cluster.node(1).start();
    active(1);
    let make = |node: usize, name: &str| {
        cluster.node(node).api().request(
            "POST",
            "/api/v1/galaxies",
            Some(&token),
            Some(&format!(r#"{{"name":"{name}"}}"#)),
        )
    };
    let waits = |node: usize, older: &str| {
        let refused = make(node, "orbit");
        assert_eq!(refused.status, 409, "{}", refused.text());
        let refused = refused.json();
        assert_eq!(refused["code"], "galaxy.cluster_mixed", "{refused}");
        let why = refused["message"].as_str().unwrap();
        assert!(why.contains(older), "{why}");
    };

    upgrade(1);
    waits(1, "`n0`");
    upgrade(0);
    for (node, name) in [(0, "analytics"), (1, "finance")] {
        let made = make(node, name);
        assert_eq!(made.status, 201, "{}", made.text());
    }

    cluster.node(0).stop_clean();
    release(0, WITH - 1);
    cluster.node(0).start();
    active(0);
    waits(1, "`n0`");
    let listed = cluster
        .node(1)
        .api()
        .request("GET", "/api/v1/galaxies", Some(&token), None);
    assert_eq!(listed.status, 200, "{}", listed.text());
    let names: Vec<String> = listed.json()["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|galaxy| galaxy["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(names, ["analytics", "finance"]);
}

// ---------------------------------------------------------------------
// Beside a release without uploaded programs.

/// The serials of the release before the one that takes uploaded programs,
/// and of that one.
const WITH_UPLOADS: u32 = openseat_types::release::PREBUILT_KINDS_SERIAL;
const WITHOUT_UPLOADS: u32 = WITH_UPLOADS - 1;

/// RS-36, RS-37, D1 and D6. A node of the release with uploaded programs
/// joins the one before while the switch `rust.allow_binary` is at its
/// default. A node with the switch on is refused while the other has it off,
/// so it is turned on with every node stopped (`docs/cluster.md`). While
/// the older node is there, no uploaded program is deployed and no role gets
/// the permission; both are taken once it has left.
#[test]
fn an_older_member_keeps_a_binary_out() {
    let Some(cluster) = nodes_of("an_older_member_keeps_a_binary_out", 2) else {
        return;
    };
    let (older, newer) = (cluster.node(0), cluster.node(1));
    older.set_env("OPENSEAT_TEST_SERIAL", &WITHOUT_UPLOADS.to_string());
    newer.set_env("OPENSEAT_TEST_SERIAL", &WITH_UPLOADS.to_string());
    let active = |index: usize| {
        let name = format!("n{index}");
        eventually(
            &format!("node {name} active"),
            Duration::from_secs(90),
            || live_state(&cluster, &name) == "active",
        );
    };
    let token = cluster.first_admin(0);
    active(0);
    newer.start();
    active(1);

    // The switch cannot be turned on one node after the other.
    let switch_on = |node: &cluster::Node| {
        let config = std::fs::read_to_string(node.config_path()).unwrap();
        let config = format!("{config}\n[rust]\nallow_binary = true\n");
        std::fs::write(node.config_path(), config).unwrap();
    };
    newer.stop_clean();
    switch_on(newer);
    newer.launch();
    let ended = newer
        .ended_within(Duration::from_secs(120))
        .expect("a node with another switch is refused");
    assert!(!ended.success(), "ended with {ended}");
    let log = newer.log();
    assert!(log.contains("node.mismatch"), "{log}");
    assert!(log.contains("rust.binary"), "{log}");
    assert_eq!(live_state(&cluster, "n0"), "active");

    // With every node stopped it can: the first one that starts sets it.
    older.stop_clean();
    switch_on(older);
    older.start();
    active(0);
    newer.start();
    active(1);

    // The administrator works at the newer node.
    cluster
        .login(
            &newer.url(),
            "newer",
            "admin",
            common::ADMIN_PASSWORD,
            None,
            true,
        )
        .ok();
    let dir = content::project_of(&cluster, "finished");
    std::fs::create_dir_all(dir.join("dist")).unwrap();
    std::fs::write(dir.join(common::FINISHED), common::finished_program("")).unwrap();
    std::fs::write(
        dir.join("openseat.toml"),
        common::finished_project_file("finished", "script-rust"),
    )
    .unwrap();
    let deploy = || cluster.cli("newer", Some(&dir), &["deploy"], None);
    let make_role = || {
        newer.api().request(
            "POST",
            "/api/v1/roles",
            Some(&token),
            Some(
                r#"{"kind":"space","name":"binary-deployer",
                    "permissions":["space.open","space.deploy","space.deploy_binary"]}"#,
            ),
        )
    };
    let refused = deploy();
    assert_ne!(refused.code, 0, "{}", refused.all());
    for expected in [
        "plan.cluster_mixed",
        "node `n0` runs a release that does not know uploaded programs",
    ] {
        assert!(refused.all().contains(expected), "{}", refused.all());
    }
    let refused = make_role();
    assert_eq!(refused.status, 409, "{}", refused.text());
    assert_eq!(refused.json()["code"], "role.cluster_mixed");

    // The older node leaves: both are taken.
    older.stop_clean();
    deploy().ok();
    let made = make_role();
    assert_eq!(made.status, 201, "{}", made.text());
    let listed = cluster
        .cli("newer", None, &["admin", "binaries"], None)
        .ok();
    assert!(listed.stdout.contains("finished"), "{}", listed.stdout);
}
