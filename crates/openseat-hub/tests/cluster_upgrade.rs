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
//! added it. The tests need a build with the features `cluster-preview`
//! and `test-serial`, the database of the harness, and Python at
//! `/usr/local/bin/python3`; without them each test writes one line and
//! passes.

#[path = "common/cluster.rs"]
mod cluster;
mod common;

use cluster::{Cluster, ClusterOptions, Needs, NodeOptions, RuntimeDir, StartNodes};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

const CLUSTER: &str = "\n[cluster]\nnode_timeout = \"25s\"\nrun_grace = \"2m\"\n";

/// The serial of the previous release, of this one, and of a release two
/// below this one's (and so two away from it, and one from the previous).
const PREVIOUS: u32 = 10;
const NEW: u32 = 11;
const TWO_AWAY: u32 = NEW - 2;

fn three_nodes(test: &str) -> Option<Cluster> {
    if !cfg!(feature = "cluster-preview") || !cfg!(feature = "test-serial") {
        eprintln!("skipped: {test}: needs the features cluster-preview and test-serial");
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
        nodes: 3,
        start: StartNodes::None,
        node_options: BTreeMap::from([(0, own), (1, own), (2, own)]),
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
