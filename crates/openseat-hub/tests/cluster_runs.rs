//! Runs of a job in a cluster (stage 5.2, piece 5.2d1, both rounds):
//! the limits of one space's runs hold when the requests arrive at
//! several nodes at once (line H1 of the Verification Plan).
//!
//! The nodes are real Hubs on one database and one data directory, each
//! with the directory of its lock set by `node.runtime_dir`. They need a
//! build with the feature `cluster-preview`, as a build without it
//! admits one member (C90), and the database of the harness. Without
//! them each test writes one line and passes.
//!
//! The second round of the piece (5.2d1b) follows the run of a node
//! that went silent (lines H2 to H5): a node that comes back before the
//! wait of §4 is over takes its run back, and the run ends once; after
//! the wait the run is recorded `lost`, and the node that comes back
//! stops it and changes nothing of its record. These tests wait out a
//! node timeout of 25 s or the wait of 160 s, so each takes minutes.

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

/// The shortest times `[cluster]` takes: a node silent for 25 s may be
/// declared gone, and what it ran is acted on 160 s after its last
/// heartbeat (C95).
const CLUSTER: &str = "\n[cluster]\nnode_timeout = \"25s\"\nrun_grace = \"2m\"\n";

/// The wait of §4 for `run_grace = "2m"`.
const WAIT: Duration = Duration::from_secs(160);

/// Two nodes with the short `[cluster]` times, both started; `None`
/// where the test cannot run.
fn two_nodes(test: &str) -> Option<(Cluster, String)> {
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
        nodes: 2,
        start: StartNodes::None,
        node_options: BTreeMap::from([(0, own), (1, own)]),
        ..ClusterOptions::default()
    });
    for node in cluster.nodes() {
        let config = std::fs::read_to_string(node.config_path()).unwrap();
        std::fs::write(node.config_path(), format!("{config}{CLUSTER}")).unwrap();
    }
    let token = cluster.first_admin(0);
    cluster.node(1).start();
    Some((cluster, token))
}

/// A bash job deployed through the first node. Each run of it writes
/// the time to the file that is returned, five times a second, while
/// the file `hold` beside it exists, and then the line `end`.
fn steady_job(cluster: &Cluster, space: &str) -> (PathBuf, PathBuf) {
    steady_job_with(cluster, space, None)
}

/// As [`steady_job`], with the job's `retries` set when given.
fn steady_job_with(cluster: &Cluster, space: &str, retries: Option<u32>) -> (PathBuf, PathBuf) {
    let dir = cluster.dir().join("projects").join(space);
    std::fs::create_dir_all(&dir).unwrap();
    let lines = cluster.dir().join(format!("{space}.lines"));
    let hold = cluster.dir().join(format!("{space}.hold"));
    std::fs::write(&lines, "").unwrap();
    std::fs::write(
        dir.join("main.sh"),
        format!(
            "#!/bin/bash\nwhile [ -e '{hold}' ]; do date +%s.%N >> '{lines}'; sleep 0.2; done\n\
             echo end >> '{lines}'\n",
            lines = lines.display(),
            hold = hold.display()
        ),
    )
    .unwrap();
    let init = cluster.cli("admin", Some(&dir), &["init"], None);
    assert_eq!(init.code, 0, "{}", init.all());
    if let Some(retries) = retries {
        let path = dir.join("openseat.toml");
        let mut file: toml::Table = std::fs::read_to_string(&path).unwrap().parse().unwrap();
        file.entry("job")
            .or_insert_with(|| toml::Value::Table(toml::Table::new()))
            .as_table_mut()
            .unwrap()
            .insert("retries".to_owned(), i64::from(retries).into());
        std::fs::write(&path, file.to_string()).unwrap();
    }
    let deployed = cluster.cli("admin", Some(&dir), &["deploy"], None);
    assert_eq!(deployed.code, 0, "{}", deployed.all());
    (lines, hold)
}

/// The row of a run.
fn run_row(cluster: &Cluster, id: &str) -> serde_json::Value {
    let found = cluster.database().sql(&format!(
        "SELECT id, state, node_id, reason, revision, updated_at, finished_at, exit_code \
         FROM runs WHERE id = '{id}'"
    ));
    assert_eq!(found.len(), 1, "run {id}");
    found[0].clone()
}

/// Asks for a run of `space` and waits until it is going and has
/// written a line: the run's id, the node that holds it and the id of
/// that node's member.
fn run_going<'a>(
    cluster: &'a Cluster,
    token: &str,
    space: &str,
    lines: &Path,
) -> (String, &'a cluster::Node, String) {
    runs_done(cluster);
    std::fs::write(lines, "").unwrap();
    let reply = cluster.node(0).api().request(
        "POST",
        &format!("/api/v1/spaces/{space}/runs"),
        Some(token),
        None,
    );
    assert_eq!(reply.status, 202, "{:?}", reply.json());
    let mut run = String::new();
    eventually("the run to be going", Duration::from_secs(90), || {
        let going = cluster.database().sql(&format!(
            "SELECT r.id FROM runs r JOIN spaces s ON s.id = r.space_id \
             WHERE s.name = '{space}' AND r.state = 'running'"
        ));
        if let Some(row) = going.first() {
            run = row["id"].as_str().unwrap().to_owned();
        }
        !run.is_empty() && !times_of(lines).is_empty()
    });
    let member = run_row(cluster, &run)["node_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let name = cluster
        .database()
        .sql(&format!("SELECT name FROM nodes WHERE id = '{member}'"));
    let name = name[0]["name"].as_str().unwrap().to_owned();
    let node = cluster
        .nodes()
        .iter()
        .find(|node| node.name() == name)
        .expect("the run's holder is a node");
    (run, node, member)
}

/// The times the job wrote, in the order it wrote them.
fn times_of(lines: &Path) -> Vec<f64> {
    std::fs::read_to_string(lines)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.parse().ok())
        .collect()
}

/// How often the job wrote that it ended.
fn ends_of(lines: &Path) -> usize {
    std::fs::read_to_string(lines)
        .unwrap_or_default()
        .lines()
        .filter(|line| *line == "end")
        .count()
}

/// The longest time between two lines of the job.
fn longest_gap(lines: &Path) -> f64 {
    times_of(lines)
        .windows(2)
        .map(|pair| pair[1] - pair[0])
        .fold(0.0, f64::max)
}

fn state_of_member(cluster: &Cluster, id: &str) -> (String, String) {
    let found = cluster.database().sql(&format!(
        "SELECT state, coalesce(ended_why, '') AS why FROM nodes WHERE id = '{id}'"
    ));
    (
        found[0]["state"].as_str().unwrap().to_owned(),
        found[0]["why"].as_str().unwrap().to_owned(),
    )
}

/// The member of the node `name` that is `active` and is not `earlier`.
fn new_member(cluster: &Cluster, name: &str, earlier: &str) -> Option<String> {
    cluster
        .database()
        .sql(&format!(
            "SELECT id FROM nodes WHERE name = '{name}' AND state = 'active' \
             AND id <> '{earlier}'"
        ))
        .first()
        .map(|row| row["id"].as_str().unwrap().to_owned())
}

fn run_events(cluster: &Cluster, kind: &str, run: &str) -> Vec<serde_json::Value> {
    cluster.database().sql(&format!(
        "SELECT kind, detail FROM events WHERE kind = '{kind}' AND detail LIKE '%{run}%'"
    ))
}

fn now_epoch() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

/// [5.2d1b, H3, C83, C92, C129(1)] A node cut off from the database for
/// 60 s with a job running is declared gone; it reaches the database
/// again before the wait of §4 is over, joins as a new member and takes
/// the run back: the row names its new id, the job wrote its lines
/// without a gap, and it ends `succeeded` once. The run is kept going
/// beyond the wait: the janitor's passes change nothing of a run that
/// was taken back.
#[test]
fn a_node_back_before_the_wait_takes_its_run_back_and_the_run_ends_once() {
    let test = "a_node_back_before_the_wait_takes_its_run_back";
    let Some((cluster, token)) = two_nodes(test) else {
        return;
    };
    let space = "steady";
    let (lines, hold) = steady_job(&cluster, space);
    runs_done(&cluster);
    std::fs::write(&hold, "").unwrap();
    let (run, node, earlier) = run_going(&cluster, &token, space, &lines);

    node.cut_database();
    let cut = Instant::now();
    eventually(
        "the node to be declared gone",
        Duration::from_secs(90),
        || state_of_member(&cluster, &earlier).0 == "gone",
    );
    assert_eq!(state_of_member(&cluster, &earlier).1, "silent");
    std::thread::sleep(Duration::from_secs(60).saturating_sub(cut.elapsed()));
    assert_eq!(run_row(&cluster, &run)["state"], "running");
    node.reconnect_database();
    let mut now = String::new();
    eventually("the node to rejoin", Duration::from_secs(60), || {
        now = new_member(&cluster, node.name(), &earlier).unwrap_or_default();
        !now.is_empty()
    });
    eventually("the run to be taken back", Duration::from_secs(30), || {
        run_row(&cluster, &run)["node_id"] == now.as_str()
    });
    eprintln!("{test}: taken back {:?} after the cut", cut.elapsed());

    // Beyond the wait, on both clocks: the run is not lost.
    std::thread::sleep((WAIT + Duration::from_secs(60)).saturating_sub(cut.elapsed()));
    let row = run_row(&cluster, &run);
    assert_eq!(row["state"], "running", "{row:?}");
    assert_eq!(row["node_id"], now.as_str(), "{row:?}");
    assert!(run_events(&cluster, "run.lost", &run).is_empty());

    std::fs::remove_file(&hold).unwrap();
    runs_done(&cluster);
    let row = run_row(&cluster, &run);
    assert_eq!(row["state"], "succeeded", "{row:?}");
    assert_eq!(row["node_id"], now.as_str(), "{row:?}");
    assert_eq!(ends_of(&lines), 1, "the job ran once");
    let gap = longest_gap(&lines);
    assert!(gap < 3.0, "the job stood still for {gap} s");
    assert_eq!(run_events(&cluster, "run.succeeded", &run).len(), 1);
    assert_eq!(requested(&cluster, space).len(), 1, "no second run");
    // Later passes of the janitor change nothing.
    std::thread::sleep(Duration::from_secs(25));
    assert_eq!(run_row(&cluster, &run), row);
}

/// [5.2d1b, H2, H4, C95, C92, C124] A node frozen with what it started,
/// with a job running, beyond the wait of §4: the run is recorded
/// `lost` with `may_still_run`, not before the wait, and is not started
/// again by itself. Woken, the node stops the run's unit within 15 s
/// and before its new member is `active`, changes nothing of the run's
/// record, and removes what is left of the run on its host. A request
/// starts the job again. (The words of H4 "its retry starts on another
/// node" wait for the deadline of piece 5.2d2: a run that may still be
/// going is never started again by itself. The late output of H2 is
/// followed in the deployer's tests: this job stores none.)
#[test]
fn a_run_of_a_node_frozen_beyond_the_wait_is_lost_and_stopped_when_the_node_wakes() {
    let test = "a_run_of_a_node_frozen_beyond_the_wait_is_lost";
    let Some((cluster, token)) = two_nodes(test) else {
        return;
    };
    let space = "frozen";
    let (lines, hold) = steady_job(&cluster, space);
    runs_done(&cluster);
    std::fs::write(&hold, "").unwrap();
    let (run, node, earlier) = run_going(&cluster, &token, space, &lines);
    let scratch = cluster.data_dir().join("runs").join(&run);
    assert!(scratch.exists(), "{}", scratch.display());

    node.freeze(cluster::Freeze::WithUnits);
    let frozen = Instant::now();
    let written = times_of(&lines).len();
    eventually("the run to be lost", Duration::from_secs(360), || {
        let row = run_row(&cluster, &run);
        if row["state"] == "running" {
            return false;
        }
        assert_eq!(row["state"], "lost", "{row:?}");
        true
    });
    eprintln!("{test}: lost {:?} after the freeze", frozen.elapsed());
    assert!(
        frozen.elapsed() >= WAIT - Duration::from_secs(6),
        "lost before the wait was over: {:?}",
        frozen.elapsed()
    );
    let lost = run_row(&cluster, &run);
    assert_eq!(lost["reason"], "run.lost", "{lost:?}");
    assert_eq!(lost["node_id"], earlier.as_str(), "{lost:?}");
    let events = run_events(&cluster, "run.lost", &run);
    assert_eq!(events.len(), 1, "{events:?}");
    assert!(
        events[0]["detail"].to_string().contains("may_still_run"),
        "{events:?}"
    );
    assert_eq!(times_of(&lines).len(), written, "the unit is frozen");
    // Not started again by itself.
    std::thread::sleep(Duration::from_secs(15));
    assert_eq!(requested(&cluster, space).len(), 1);
    assert!(
        cluster
            .database()
            .sql(&format!("SELECT id FROM runs WHERE retry_of = '{run}'"))
            .is_empty()
    );

    node.wake();
    let woken = Instant::now();
    let mut active_at = 0.0;
    eventually("the node to rejoin", Duration::from_secs(90), || {
        if new_member(&cluster, node.name(), &earlier).is_some() {
            active_at = now_epoch();
            return true;
        }
        false
    });
    // The unit wrote its last line before the new member was active,
    // and within 15 s of the wake.
    std::thread::sleep(Duration::from_secs(3));
    let after = times_of(&lines);
    let last = after.last().copied().unwrap_or_default();
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(times_of(&lines).len(), after.len(), "the unit is stopped");
    assert!(
        last <= active_at,
        "the unit wrote {} s after the new member was active",
        last - active_at
    );
    let woken_at = now_epoch() - woken.elapsed().as_secs_f64();
    assert!(
        last - woken_at <= 15.0,
        "the unit wrote for {} s after the wake",
        last - woken_at
    );
    assert_eq!(ends_of(&lines), 0, "the job was stopped, it did not end");
    eventually(
        "what is left of the run to be removed",
        Duration::from_secs(60),
        || !scratch.exists(),
    );
    std::thread::sleep(Duration::from_secs(15));
    assert_eq!(run_row(&cluster, &run), lost, "the record is not changed");
    assert_eq!(run_events(&cluster, "run.lost", &run).len(), 1);

    // A request starts the job again.
    std::fs::remove_file(&hold).unwrap();
    let reply = cluster.node(0).api().request(
        "POST",
        &format!("/api/v1/spaces/{space}/runs"),
        Some(&token),
        None,
    );
    assert_eq!(reply.status, 202, "{:?}", reply.json());
    runs_done(&cluster);
    let runs = requested(&cluster, space);
    assert_eq!(runs.len(), 2, "{runs:?}");
    assert_eq!(runs[0]["state"], "lost", "{runs:?}");
    assert_eq!(runs[1]["state"], "succeeded", "{runs:?}");
    assert_eq!(ends_of(&lines), 1);
}

/// [5.2d1b, H5, C100, C124(7)] The Hub of a node is killed alone with a
/// job running, and started again after 60 s, when its row is `gone` as
/// `silent`: it joins as a new member and takes the run back before it
/// takes up any other work. The row names its new id, the job wrote its
/// lines throughout, and the run is ended once, by the new member.
///
/// How it ends is the backend's to say. The nodes of the harness run
/// content on the `process` backend, where the result of a run is
/// written by the Hub process that started it: a run whose Hub was
/// killed leaves none, and is recorded `lost` when it is over, as on
/// one node. On `systemd` the unit's own result is read, and the run
/// ends `succeeded`; the harness has no such node.
#[test]
fn a_hub_started_again_after_it_was_declared_gone_takes_its_run_back() {
    let test = "a_hub_started_again_after_it_was_declared_gone";
    let Some((cluster, token)) = two_nodes(test) else {
        return;
    };
    let space = "outlives";
    let (lines, hold) = steady_job(&cluster, space);
    runs_done(&cluster);
    std::fs::write(&hold, "").unwrap();
    let (run, node, earlier) = run_going(&cluster, &token, space, &lines);

    node.kill_hub();
    let killed = Instant::now();
    eventually(
        "the node to be declared gone",
        Duration::from_secs(90),
        || state_of_member(&cluster, &earlier).0 == "gone",
    );
    assert_eq!(state_of_member(&cluster, &earlier).1, "silent");
    std::thread::sleep(Duration::from_secs(60).saturating_sub(killed.elapsed()));
    assert_eq!(run_row(&cluster, &run)["state"], "running");
    node.start();
    let now = new_member(&cluster, node.name(), &earlier).expect("a new member");
    // Taken back before the node listens: the row names the new member
    // as soon as the start is over.
    let row = run_row(&cluster, &run);
    assert_eq!(row["node_id"], now.as_str(), "{row:?}");
    assert_eq!(row["state"], "running", "{row:?}");

    // The run goes on under the new member, well beyond a pass of the
    // janitor and a look of the run's task.
    std::thread::sleep(Duration::from_secs(20));
    let row = run_row(&cluster, &run);
    assert_eq!(row["state"], "running", "{row:?}");
    assert_eq!(row["node_id"], now.as_str(), "{row:?}");
    let written = times_of(&lines).len();
    assert!(written > 300, "the job wrote {written} lines");
    std::fs::remove_file(&hold).unwrap();
    runs_done(&cluster);
    let row = run_row(&cluster, &run);
    assert_eq!(
        row["node_id"],
        now.as_str(),
        "ended by the new member: {row:?}"
    );
    assert_eq!(ends_of(&lines), 1, "the job ran once, to its end");
    let gap = longest_gap(&lines);
    assert!(gap < 3.0, "the job stood still for {gap} s");
    // On the `process` backend: no result was left for the new Hub.
    assert_eq!(row["state"], "lost", "{row:?}");
    assert_eq!(row["reason"], "run.lost", "{row:?}");
    let ends: usize = ["run.lost", "run.succeeded", "run.failed"]
        .iter()
        .map(|kind| run_events(&cluster, kind, &run).len())
        .sum();
    assert_eq!(ends, 1, "the run is ended once");
    let lost = run_events(&cluster, "run.lost", &run);
    assert!(
        !lost[0]["detail"].to_string().contains("may_still_run"),
        "ended by its own member, not by the janitor: {lost:?}"
    );
    assert_eq!(requested(&cluster, space).len(), 1, "no second run");
}

/// [5.2d2, C141, C91] A run that has no deadline, because the node's
/// backend cannot arm one (the `process` backend of the harness), on a
/// node whose Hub is gone: after the wait it is recorded `lost` with
/// `may_still_run`, and `retries` does not start it again, since it may
/// still be going. The lines of the plan that need a deadline (a run
/// stopped at its deadline and retried on the other node) need the
/// `systemd` backend, which the harness does not give a node; they are
/// in `e2e_systemd.rs` and run on a booted host.
#[test]
fn a_run_without_a_deadline_on_a_node_that_is_gone_is_lost_as_may_still_run_and_not_retried() {
    let test = "a_run_without_a_deadline_on_a_node_that_is_gone";
    let Some((cluster, token)) = two_nodes(test) else {
        return;
    };
    let space = "nodeadline";
    let (lines, hold) = steady_job_with(&cluster, space, Some(1));
    runs_done(&cluster);
    std::fs::write(&hold, "").unwrap();
    let (run, node, earlier) = run_going(&cluster, &token, space, &lines);
    assert_eq!(
        cluster
            .database()
            .sql(&format!("SELECT has_deadline FROM runs WHERE id = '{run}'"))[0]["has_deadline"],
        false,
        "the process backend arms no deadline"
    );

    node.kill_hub();
    let killed = Instant::now();
    eventually("the run to be lost", Duration::from_secs(360), || {
        let row = run_row(&cluster, &run);
        if row["state"] == "running" {
            return false;
        }
        assert_eq!(row["state"], "lost", "{row:?}");
        true
    });
    assert!(
        killed.elapsed() >= WAIT - Duration::from_secs(6),
        "lost before the wait was over: {:?}",
        killed.elapsed()
    );
    let lost = run_row(&cluster, &run);
    assert_eq!(lost["node_id"], earlier.as_str(), "{lost:?}");
    let events = run_events(&cluster, "run.lost", &run);
    assert_eq!(events.len(), 1, "{events:?}");
    assert!(
        events[0]["detail"].to_string().contains("may_still_run"),
        "{events:?}"
    );
    std::thread::sleep(Duration::from_secs(20));
    assert_eq!(requested(&cluster, space).len(), 1, "no second run");
    assert!(
        cluster
            .database()
            .sql(&format!("SELECT id FROM runs WHERE retry_of = '{run}'"))
            .is_empty()
    );
    std::fs::remove_file(&hold).unwrap();
}
