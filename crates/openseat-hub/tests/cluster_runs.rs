//! Runs of a job in a cluster (stage 5.2, piece 5.2d1, first round):
//! the limits of one space's runs hold when the requests arrive at
//! several nodes at once (line H1 of the Verification Plan).
//!
//! The nodes are real Hubs on one database and one data directory, each
//! with the directory of its lock set by `node.runtime_dir`. They need a
//! build with the feature `cluster-preview`, as a build without it
//! admits one member (C90), and the database of the harness. Without
//! them each test writes one line and passes.
//!
//! Left to the second round of the piece (5.2d1b): the runs of a node
//! that is gone, and a node that takes back the runs of its earlier
//! row.

#[path = "common/cluster.rs"]
mod cluster;
mod common;

use cluster::{Cluster, ClusterOptions, Needs, NodeOptions, RuntimeDir, StartNodes};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const NODES: usize = 3;
const REQUESTS: usize = 30;

/// Three nodes, all started, where a space's queue has room for every
/// request of a test; `None` where the test cannot run. Each node runs
/// one run at a time (`limits.concurrent_runs = 1`), so the three could
/// run three of a space at once: that they never run more than two is
/// the limit of the space, which no node can keep alone.
fn three_nodes(test: &str) -> Option<(Cluster, String)> {
    if !cfg!(feature = "cluster-preview") {
        eprintln!("skipped: {test}: this build admits one member (C90)");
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
        nodes: NODES,
        start: StartNodes::None,
        node_options: (0..NODES)
            .map(|index| (index, own))
            .collect::<BTreeMap<_, _>>(),
        ..ClusterOptions::default()
    });
    for node in cluster.nodes() {
        // The `[database]` table is the last: `[limits]` follows it.
        let config = std::fs::read_to_string(node.config_path()).unwrap();
        std::fs::write(
            node.config_path(),
            format!(
                "{config}\n[limits]\nconcurrent_runs = 1\nruns_per_space = 2\nrun_queue = 40\n"
            ),
        )
        .unwrap();
    }
    let token = cluster.first_admin(0);
    for index in 1..NODES {
        cluster.node(index).start();
    }
    Some((cluster, token))
}

fn eventually(what: &str, limit: Duration, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < limit, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// A bash job deployed through the first node, with `[job] concurrency`
/// as given. Each run of it writes a line `+` to the file that is
/// returned, waits while the file `hold` beside it exists and for half
/// a second more, and writes a line `-`.
fn job(cluster: &Cluster, space: &str, concurrency: &str) -> (PathBuf, PathBuf) {
    let dir = cluster.dir().join("projects").join(space);
    std::fs::create_dir_all(&dir).unwrap();
    let lines = cluster.dir().join(format!("{space}.lines"));
    let hold = cluster.dir().join(format!("{space}.hold"));
    std::fs::write(&lines, "").unwrap();
    std::fs::write(
        dir.join("main.sh"),
        format!(
            "#!/bin/bash\necho + >> '{lines}'\n\
             while [ -e '{hold}' ]; do sleep 0.1; done\nsleep 0.5\necho - >> '{lines}'\n",
            lines = lines.display(),
            hold = hold.display()
        ),
    )
    .unwrap();
    let init = cluster.cli("admin", Some(&dir), &["init"], None);
    assert_eq!(init.code, 0, "{}", init.all());
    let path = dir.join("openseat.toml");
    let mut file: toml::Table = std::fs::read_to_string(&path).unwrap().parse().unwrap();
    file.entry("job")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut()
        .unwrap()
        .insert("concurrency".to_owned(), concurrency.into());
    std::fs::write(&path, file.to_string()).unwrap();
    let deployed = cluster.cli("admin", Some(&dir), &["deploy"], None);
    assert_eq!(deployed.code, 0, "{}", deployed.all());
    (lines, hold)
}

/// Waits until no run is unfinished.
fn runs_done(cluster: &Cluster) {
    eventually("the runs to end", Duration::from_secs(240), || {
        cluster
            .database()
            .sql("SELECT id FROM runs WHERE finished_at IS NULL")
            .is_empty()
    });
}

/// The runs of the space that were asked for by a request.
fn requested(cluster: &Cluster, space: &str) -> Vec<serde_json::Value> {
    cluster.database().sql(&format!(
        "SELECT r.id, r.state, r.node_id FROM runs r JOIN spaces s ON s.id = r.space_id \
         WHERE s.name = '{space}' AND r.trigger = 'api' ORDER BY r.id"
    ))
}

/// Thirty requests for a run of `space`, ten through each node, all at
/// once: the status and the error code of each answer.
fn thirty_requests(cluster: &Cluster, token: &str, space: &str) -> Vec<(u16, String)> {
    std::thread::scope(|scope| {
        let asked: Vec<_> = (0..REQUESTS)
            .map(|n| {
                let node = cluster.node(n % NODES);
                scope.spawn(move || {
                    let reply = node.api().request(
                        "POST",
                        &format!("/api/v1/spaces/{space}/runs"),
                        Some(token),
                        None,
                    );
                    let code = reply.json()["code"].as_str().unwrap_or_default().to_owned();
                    (reply.status, code)
                })
            })
            .collect();
        asked.into_iter().map(|a| a.join().unwrap()).collect()
    })
}

/// The most runs that had written `+` and not yet `-`, and the number
/// of runs that wrote `+`.
fn most_at_once(lines: &Path) -> (usize, usize) {
    let (mut now, mut most, mut all) = (0usize, 0, 0);
    for line in std::fs::read_to_string(lines).unwrap().lines() {
        match line {
            "+" => {
                now += 1;
                all += 1;
                most = most.max(now);
            }
            "-" => now = now.checked_sub(1).expect("an end without a start"),
            other => panic!("an unknown line: {other:?}"),
        }
    }
    (most, all)
}

/// [5.2d1a, H1, C124] With `concurrency = "allow"` and
/// `limits.runs_per_space = 2`, thirty requests across three nodes are
/// all accepted, each run is done once, and never more than two of them
/// run at once, though each of the three nodes has room for one.
#[test]
fn of_thirty_runs_asked_of_three_nodes_never_more_than_two_run_at_once() {
    let Some((cluster, token)) = three_nodes("of_thirty_runs_asked_of_three_nodes") else {
        return;
    };
    let space = "allowed";
    let (lines, _hold) = job(&cluster, space, "allow");
    runs_done(&cluster);
    std::fs::write(&lines, "").unwrap();

    let answers = thirty_requests(&cluster, &token, space);
    assert!(
        answers.iter().all(|(status, _)| *status == 202),
        "{answers:?}"
    );
    // While they run, the database never shows more than two running.
    eventually("the runs to end", Duration::from_secs(240), || {
        let unfinished = cluster.database().sql(&format!(
            "SELECT r.state FROM runs r JOIN spaces s ON s.id = r.space_id \
             WHERE s.name = '{space}' AND r.finished_at IS NULL"
        ));
        let running = unfinished
            .iter()
            .filter(|run| run["state"] == "running")
            .count();
        assert!(running <= 2, "{unfinished:?}");
        unfinished.is_empty()
    });
    let runs = requested(&cluster, space);
    assert_eq!(runs.len(), REQUESTS);
    assert!(
        runs.iter().all(|run| run["state"] == "succeeded"),
        "{runs:?}"
    );
    let (most, all) = most_at_once(&lines);
    assert_eq!(all, REQUESTS, "each run is done once");
    assert!(most <= 2, "{most} runs wrote at once");
    assert_eq!(most, 2, "the space's two places were both used");
    let holders: std::collections::BTreeSet<String> =
        runs.iter().map(|run| run["node_id"].to_string()).collect();
    assert!(
        holders.len() >= 2,
        "one node runs one run at a time: two ran at once, so {holders:?} are two nodes"
    );
}

/// [5.2d1a, H1, C124] With `concurrency = "skip"`, of thirty requests
/// across three nodes while no run of the space is under way one is
/// accepted, and twenty-nine are refused with `run.already_active`:
/// there is one run.
#[test]
fn of_thirty_requests_for_a_job_that_skips_one_is_a_run() {
    let Some((cluster, token)) = three_nodes("of_thirty_requests_for_a_job_that_skips") else {
        return;
    };
    let space = "skipped";
    let (lines, hold) = job(&cluster, space, "skip");
    runs_done(&cluster);
    std::fs::write(&lines, "").unwrap();
    // The one run stays under way until every request is answered.
    std::fs::write(&hold, "").unwrap();

    let answers = thirty_requests(&cluster, &token, space);
    let accepted = answers.iter().filter(|(status, _)| *status == 202).count();
    let refused = answers
        .iter()
        .filter(|answer| **answer == (409, "run.already_active".to_owned()))
        .count();
    assert_eq!((accepted, refused), (1, REQUESTS - 1), "{answers:?}");
    assert_eq!(requested(&cluster, space).len(), 1);
    std::fs::remove_file(&hold).unwrap();
    runs_done(&cluster);
    let runs = requested(&cluster, space);
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["state"], "succeeded", "{runs:?}");
    assert_eq!(most_at_once(&lines), (1, 1));
}
