//! The shared directory with several nodes (stage 5.2, piece 5.2b1,
//! first round): the lines of the Verification Plan that the first round
//! of the piece can show.
//!
//! The nodes are real Hubs on one database and one data directory, each
//! with the directory of its lock set by `node.runtime_dir`. They need a
//! build with the feature `cluster-preview`: a build without it admits
//! one member (C90), and has neither the stand-in layer in front of a
//! Hub's calls on its data directory nor the given mount table
//! (C117(9)). Without the feature each test writes one line and passes;
//! the `cluster` job of CI builds with it.
//!
//! What stands in for a real network file system here:
//!
//! *   a directory that stands still: the layer's word `stand_still`,
//!     which a test sets and takes away while the node runs;
//! *   a storage that squashes root: the layer's word `refuse_chown`;
//! *   mount options: lines given to the node's mount table.
//!
//! Left to the second round of the piece (5.2b1b), with the work of the
//! executor, the deployer and the proxy on the data directory: a request
//! to an instance while the directory stands still, published output
//! that answers `503`, sixteen waiting threads after ten minutes, a
//! space's data moved without the no-replace rename, and a log line read
//! through another node. `/.openseat-hub/serving` is asserted with piece
//! 5.2e1; `/.openseat-hub/live` stands in for it here.

#[path = "common/cluster.rs"]
mod cluster;
mod common;

use cluster::{Cluster, ClusterOptions, Needs, Node, NodeOptions, RuntimeDir, StartNodes};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

/// Whether `test` can run: the build admits several members, and the
/// machine has the database.
fn can_run(test: &str) -> bool {
    if !cfg!(feature = "cluster-preview") {
        eprintln!(
            "skipped: {test}: this build admits one member (C90) and has no stand-in for a \
             shared directory; a build with the feature `cluster-preview` runs it"
        );
        return false;
    }
    cluster::can_run(
        test,
        Needs {
            given_database: true,
            ..Needs::default()
        },
    )
}

/// A cluster of `nodes` nodes, none started, each with the directory of
/// its lock set by `node.runtime_dir` (C116(3)).
fn cluster_of(nodes: usize) -> Cluster {
    let own = NodeOptions {
        pid_namespace: false,
        runtime_dir: RuntimeDir::Own,
    };
    Cluster::start(ClusterOptions {
        nodes,
        start: StartNodes::None,
        node_options: (0..nodes)
            .map(|index| (index, own))
            .collect::<BTreeMap<_, _>>(),
        ..ClusterOptions::default()
    })
}

fn eventually(what: &str, limit: Duration, mut done: impl FnMut() -> bool) -> Duration {
    let started = Instant::now();
    loop {
        if done() {
            return started.elapsed();
        }
        assert!(started.elapsed() < limit, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The state of the newest row of the node `name`, and its id.
fn newest_row(cluster: &Cluster, name: &str) -> Option<(String, String)> {
    let rows = cluster.database().sql(&format!(
        "SELECT id, state FROM nodes WHERE name = '{name}' ORDER BY created_at DESC LIMIT 1"
    ));
    let row = rows.first()?;
    Some((
        row["state"].as_str()?.to_owned(),
        row["id"].as_str()?.to_owned(),
    ))
}

/// The node `name` as `GET /admin/nodes` of `through` lists it: the
/// newest row of the name that is not ended.
fn listed(through: &Node, token: &str, name: &str) -> Option<serde_json::Value> {
    let reply = through.api().get("/api/v1/admin/nodes", Some(token));
    assert_eq!(reply.status, 200, "{}", reply.text());
    reply.json()["nodes"]
        .as_array()?
        .iter()
        .find(|node| node["name"] == name && node["ended_at"].is_null())
        .cloned()
}

fn status(node: &Node, path: &str) -> Option<u16> {
    node.api().status_within(path, Duration::from_secs(5))
}

const READY: &str = "/.openseat-hub/ready";
const LIVE: &str = "/.openseat-hub/live";

/// The lines of a mount table that show `data` as an NFS 4 mount with
/// `options`, and the runtime directory inside it as a file system of
/// the machine's own, as a node of a real cluster has it.
fn nfs_table(data: &Path, options: &str) -> String {
    format!(
        "{}{}",
        Node::mount_line(data, "nfs4", options),
        Node::mount_line(&data.join("run"), "tmpfs", "rw")
    )
}

const GOOD: &str = "rw,vers=4.2,hard,proto=tcp,local_lock=none";

/// Starts `node`, which must be refused, and gives the refusal: the Hub
/// ends by itself, with the code `node.filesystem` and the check's name
/// in its log, and its row stays `joining`.
fn refused_for(cluster: &Cluster, node: &Node, check: &str) -> String {
    let before = node.log().len();
    node.launch();
    let ended = node.ended_within(Duration::from_secs(90));
    let log = node.log()[before..].to_owned();
    assert!(ended.is_some(), "the node was not refused:\n{log}");
    assert!(!ended.unwrap().success(), "the node ended well:\n{log}");
    assert!(
        log.contains(&format!("the data directory failed the check `{check}`")),
        "the refusal does not name the check `{check}`:\n{log}"
    );
    assert!(log.contains("(node.filesystem)"), "{log}");
    let (state, _) = newest_row(cluster, node.name()).expect("the node has a row");
    assert_eq!(state, "joining", "the node's row after the refusal:\n{log}");
    // What the node last published names the check: `admin nodes` shows
    // it beside the row.
    let published = cluster.database().sql(&format!(
        "SELECT b.published FROM node_beats b JOIN nodes n ON n.id = b.node_id \
         WHERE n.name = '{}' AND n.state = 'joining'",
        node.name()
    ));
    let published = published[0]["published"].as_str().unwrap_or_default();
    assert!(
        published.contains(&format!("the check `{check}`"))
            && published.contains("node.filesystem"),
        "{published}"
    );
    log
}

/// [5.2b1] A node whose data directory fails each check of §3 in turn
/// stays `joining` with `node.filesystem` naming the check: root
/// squashed (a layer that refuses a change of owner); `soft`, `nolock`
/// and read-only (a mount table given to the check); sockets on the same
/// file system; no member's file of the oldest member (another directory
/// with the same installation id). With nothing wrong the same node
/// becomes `active`.
#[test]
fn a_node_whose_data_directory_fails_a_check_stays_joining_with_node_filesystem_naming_the_check() {
    if !can_run("a_node_whose_data_directory_fails_a_check_stays_joining") {
        return;
    }
    let cluster = cluster_of(2);
    let token = cluster.first_admin(0);
    let (first, node) = (cluster.node(0), cluster.node(1));
    let data = cluster.data_dir();

    // Root squashed.
    node.storage_layer(&["refuse_chown"]);
    let log = refused_for(&cluster, node, "root is root");
    assert!(log.contains("squashes root"), "{log}");
    node.storage_layer(&[]);

    // The mount's options.
    for (options, named) in [
        ("rw,vers=4.2,soft,local_lock=none", "`soft`"),
        ("rw,vers=3,hard,nolock,local_lock=all", "`nolock`"),
        ("rw,vers=3,hard,local_lock=flock", "`local_lock=flock`"),
        ("ro,vers=4.2,hard,local_lock=none", "read-only"),
    ] {
        node.mount_table(&nfs_table(&data, options));
        let log = refused_for(&cluster, node, "mount options");
        assert!(log.contains(named), "{options}: {log}");
    }

    // Sockets on the shared file system: the runtime directory of the
    // sockets is inside the data directory, and that is a network mount.
    node.mount_table(&Node::mount_line(&data, "nfs4", GOOD));
    let log = refused_for(&cluster, node, "sockets");
    assert!(log.contains("a socket is of one machine"), "{log}");
    node.mount_table("");

    // Another directory with the same installation id, without the file
    // of the first member.
    let other = cluster.dir().join("other-data");
    copy_tree(&data, &other);
    let theirs = newest_row(&cluster, first.name()).unwrap().1;
    std::fs::remove_file(other.join("members").join(&theirs)).unwrap();
    let config = std::fs::read_to_string(node.config_path()).unwrap();
    let here = format!("data_dir = \"{}\"", data.display());
    assert!(config.contains(&here), "{config}");
    std::fs::write(
        node.config_path(),
        config.replace(&here, &format!("data_dir = \"{}\"", other.display())),
    )
    .unwrap();
    let log = refused_for(&cluster, node, "member's file");
    assert!(log.contains("is not there"), "{log}");
    assert!(log.contains("the node `n0`"), "{log}");
    std::fs::write(node.config_path(), config).unwrap();

    // Nothing wrong: the node joins, and both are active.
    node.start();
    eventually("the node to be active", Duration::from_secs(30), || {
        newest_row(&cluster, node.name()).is_some_and(|(state, _)| state == "active")
    });
    let shown = listed(first, &token, "n1").expect("the node is listed");
    assert_eq!(shown["state"], "active", "{shown}");
}

fn copy_tree(from: &Path, to: &Path) {
    let status = std::process::Command::new("cp")
        .arg("-a")
        .arg(from)
        .arg(to)
        .status()
        .expect("cp runs");
    assert!(status.success(), "the directory is copied");
}

/// [5.2b1] With `actimeo=0` in the mount table the node joins, and its
/// start, `check` and `admin nodes` show the warning.
#[test]
fn with_attribute_times_of_zero_the_node_joins_and_the_warning_is_shown() {
    if !can_run("with_attribute_times_of_zero_the_node_joins") {
        return;
    }
    let cluster = cluster_of(2);
    let token = cluster.first_admin(0);
    let (first, node) = (cluster.node(0), cluster.node(1));
    node.mount_table(&nfs_table(
        &cluster.data_dir(),
        &format!("{GOOD},acregmin=0,acregmax=0,acdirmin=0,acdirmax=0"),
    ));
    node.start();
    eventually("the node to be active", Duration::from_secs(30), || {
        newest_row(&cluster, node.name()).is_some_and(|(state, _)| state == "active")
    });
    // At the start.
    let log = node.log();
    assert!(log.contains("`acregmax=0`"), "{log}");
    assert!(log.contains("not wrong but slow"), "{log}");
    // In `admin nodes`, from another node, with the node's heartbeat.
    eventually(
        "the warning in admin nodes",
        Duration::from_secs(30),
        || {
            listed(first, &token, "n1").is_some_and(|shown| {
                shown["warnings"].as_array().is_some_and(|warnings| {
                    warnings
                        .iter()
                        .any(|w| w.as_str().unwrap_or("").contains("`acregmax=0`"))
                }) && shown["storage"] == "answers"
            })
        },
    );
    let shown = cluster.cli("admin", None, &["admin", "nodes"], None);
    assert_eq!(shown.code, 0, "{}", shown.all());
    assert!(shown.stdout.contains("STORAGE"), "{}", shown.all());
    assert!(
        shown.stdout.contains("warning: node n1:") && shown.stdout.contains("`acregmax=0`"),
        "{}",
        shown.all()
    );
    // The first node has no such mount and no warning.
    assert!(
        !shown.stdout.contains("warning: node n0:"),
        "{}",
        shown.all()
    );
    // In `check`.
    let checked = node.operator(&["check"]);
    let text = checked.all();
    assert!(text.contains("filesystem: data directory"), "{text}");
    assert!(
        text.contains("warning (mount options)") && text.contains("`acregmax=0`"),
        "{text}"
    );
    assert!(!text.contains("PROBLEM (mount options)"), "{text}");
    assert!(
        text.contains("member's file of `n0`: read here, and equal"),
        "{text}"
    );
}

/// How many guarded threads the node's Hub has.
fn guarded_threads(node: &Node) -> usize {
    let Some(pid) = node.pid() else {
        return 0;
    };
    let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return 0;
    };
    tasks
        .flatten()
        .filter(|task| {
            std::fs::read_to_string(task.path().join("comm"))
                .is_ok_and(|name| name.trim().starts_with("openseat-guarde"))
        })
        .count()
}

fn heartbeat_age_ms(cluster: &Cluster, name: &str) -> i64 {
    let rows = cluster.database().sql(&format!(
        "SELECT (extract(epoch FROM clock_timestamp()) * 1000)::bigint - b.beat_at AS age \
         FROM node_beats b JOIN nodes n ON n.id = b.node_id WHERE n.name = '{name}'"
    ));
    rows.first()
        .and_then(|row| row["age"].as_i64())
        .expect("the node has a heartbeat")
}

/// A job that ends at once, deployed through the first node.
fn quick_job(cluster: &Cluster, space: &str) {
    let dir = cluster.dir().join("projects").join(space);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("main.sh"), "#!/bin/bash\necho done\n").unwrap();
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

/// Waits until no run is unfinished: a space runs one job at a time.
fn runs_done(cluster: &Cluster) {
    eventually("the runs to end", Duration::from_secs(120), || {
        cluster
            .database()
            .sql("SELECT id FROM runs WHERE finished_at IS NULL")
            .is_empty()
    });
}

fn ask_for_a_run(node: &Node, token: &str, space: &str) -> common::Reply {
    node.api().request(
        "POST",
        &format!("/api/v1/spaces/{space}/runs"),
        Some(token),
        None,
    )
}

/// [5.2b1] With one node's data directory standing still and another
/// node's answering: the node's heartbeat stays on time; within 40 s
/// `admin nodes` shows it as stuck and `/ready` answers `404`, while
/// `/live` answers `200`; a run asked of it is started by the other node;
/// its Hub has at most sixteen guarded threads. When the directory
/// answers again the node answers `200` within 15 s and takes work.
#[test]
fn a_node_whose_directory_stands_still_is_shown_stuck_and_answers_404() {
    if !can_run("a_node_whose_directory_stands_still") {
        return;
    }
    let cluster = cluster_of(2);
    let (first, node) = (cluster.node(0), cluster.node(1));
    // The layer is in place from the start, with nothing to do.
    node.storage_layer(&[]);
    let token = cluster.first_admin(0);
    node.start();
    quick_job(&cluster, "quick");
    // Both take a run.
    for through in [first, node] {
        runs_done(&cluster);
        let asked = ask_for_a_run(through, &token, "quick");
        assert_eq!(asked.status, 202, "{}: {}", through.name(), asked.text());
    }
    eventually(
        "the node to publish its directory",
        Duration::from_secs(30),
        || {
            listed(first, &token, "n1").is_some_and(|shown| shown["storage"] == "answers")
                && listed(first, &token, "n0").is_some_and(|shown| shown["storage"] == "answers")
        },
    );
    assert_eq!(status(node, READY), Some(200));

    // The node's directory stands still.
    node.storage_layer(&["stand_still"]);
    let stood = Instant::now();
    let mut ready = Vec::new();
    let took = eventually(
        "the node to be shown as stuck",
        Duration::from_secs(60),
        || {
            // On time throughout: a heartbeat every 5 s, never three missed.
            let age = heartbeat_age_ms(&cluster, "n1");
            assert!(
                age < 15_000,
                "the heartbeat of the stuck node is {age} ms old"
            );
            // `/live` answers throughout, and the other node stays ready.
            assert_eq!(status(node, LIVE), Some(200));
            assert_eq!(status(first, READY), Some(200));
            ready.push(status(node, READY));
            listed(first, &token, "n1").is_some_and(|shown| shown["storage"] == "stuck")
        },
    );
    assert!(
        took <= Duration::from_secs(45),
        "shown as stuck after {took:?}"
    );
    // Until then it answered 200 or, once stuck, 404: never 503.
    assert!(
        ready.iter().all(|s| matches!(s, Some(200 | 404))),
        "{ready:?}"
    );
    // A heartbeat of the other node counts when it was written two
    // heartbeats after this node found itself stuck: until then the
    // other may not have found the same outage.
    eventually("404 on /ready", Duration::from_secs(25), || {
        status(node, READY) == Some(404)
    });
    assert!(stood.elapsed() <= Duration::from_secs(70));
    assert_eq!(status(node, LIVE), Some(200));
    let log = node.log();
    assert!(log.contains("has not answered for 30 s"), "{log}");
    // The event is recorded, once.
    let events = cluster
        .database()
        .sql("SELECT kind FROM events WHERE kind = 'node.storage_stuck'");
    assert_eq!(events.len(), 1, "{events:?}");
    // A run asked of it is put in the queue, and the other node, whose
    // directory answers, starts it. (That the stuck node starts none is
    // shown where both are stuck.)
    runs_done(&cluster);
    let asked = ask_for_a_run(node, &token, "quick");
    assert_eq!(asked.status, 202, "{}", asked.text());
    runs_done(&cluster);
    // Its API answers: nothing on the path of a request waits.
    assert!(listed(node, &token, "n1").is_some());
    // The threads that wait there are sixteen at most.
    let threads = guarded_threads(node);
    assert!((1..=16).contains(&threads), "{threads} guarded threads");
    let age = heartbeat_age_ms(&cluster, "n1");
    assert!(
        age < 15_000,
        "the heartbeat of the stuck node is {age} ms old"
    );

    // The directory answers again.
    node.storage_layer(&[]);
    let took = eventually("200 on /ready again", Duration::from_secs(30), || {
        status(node, READY) == Some(200)
    });
    assert!(
        took <= Duration::from_secs(15),
        "ready again after {took:?}"
    );
    runs_done(&cluster);
    eventually(
        "the node to take a run again",
        Duration::from_secs(15),
        || ask_for_a_run(node, &token, "quick").status == 202,
    );
    eventually(
        "the node to be shown as answering",
        Duration::from_secs(15),
        || listed(first, &token, "n1").is_some_and(|shown| shown["storage"] == "answers"),
    );
    assert!(guarded_threads(node) <= 16);
}

/// [5.2b1] With the directory standing still for every node: each
/// answers `200` on `/ready` throughout, and each is shown as stuck. No
/// node takes a run: one asked for waits until a directory answers.
#[test]
fn with_the_directory_standing_still_for_every_node_each_stays_ready_and_takes_no_run() {
    if !can_run("with_the_directory_standing_still_for_every_node") {
        return;
    }
    let cluster = cluster_of(2);
    for node in cluster.nodes() {
        node.storage_layer(&[]);
    }
    let token = cluster.first_admin(0);
    cluster.node(1).start();
    quick_job(&cluster, "quick");
    eventually(
        "the nodes to publish their directories",
        Duration::from_secs(30),
        || {
            ["n0", "n1"].iter().all(|name| {
                listed(cluster.node(0), &token, name)
                    .is_some_and(|shown| shown["storage"] == "answers")
            })
        },
    );
    for node in cluster.nodes() {
        node.storage_layer(&["stand_still"]);
    }
    let stood = Instant::now();
    let mut stuck_since = None;
    // For 30 s after both are shown as stuck: 200 on each, every look.
    while stuck_since.is_none_or(|at: Instant| at.elapsed() < Duration::from_secs(30)) {
        for node in cluster.nodes() {
            assert_eq!(
                status(node, READY),
                Some(200),
                "{} after {:?}",
                node.name(),
                stood.elapsed()
            );
        }
        let both = ["n0", "n1"].iter().all(|name| {
            listed(cluster.node(1), &token, name).is_some_and(|shown| shown["storage"] == "stuck")
        });
        if both && stuck_since.is_none() {
            stuck_since = Some(Instant::now());
        }
        assert!(
            stood.elapsed() < Duration::from_secs(120),
            "the nodes were not shown as stuck"
        );
        std::thread::sleep(Duration::from_millis(500));
    }
    // Neither takes a run: one asked for waits in the queue.
    let asked = ask_for_a_run(cluster.node(0), &token, "quick");
    assert_eq!(asked.status, 202, "{}", asked.text());
    let waited = Instant::now();
    while waited.elapsed() < Duration::from_secs(12) {
        let runs = cluster
            .database()
            .sql("SELECT state FROM runs WHERE finished_at IS NULL");
        assert!(
            runs.len() == 1 && runs[0].to_string().contains("queued"),
            "{runs:?}"
        );
        std::thread::sleep(Duration::from_secs(1));
    }
    // One answers again: it takes the run, and the other, still stuck,
    // answers 404 now.
    cluster.node(0).storage_layer(&[]);
    runs_done(&cluster);
    eventually(
        "404 on the node that is still stuck",
        Duration::from_secs(40),
        || status(cluster.node(1), READY) == Some(404),
    );
    assert_eq!(status(cluster.node(0), READY), Some(200));
    cluster.node(1).storage_layer(&[]);
    eventually("200 on both", Duration::from_secs(30), || {
        cluster
            .nodes()
            .iter()
            .all(|node| status(node, READY) == Some(200))
    });
}

/// [5.2b1] A second node whose data directory is a copy of the first's,
/// made after the first joined: it stays `joining` with `node.filesystem`
/// naming "not seen by another member". With the real directory it is
/// `active` within 10 s.
#[test]
fn a_node_on_a_copy_of_the_data_directory_stays_joining_and_is_active_on_the_real_one() {
    if !can_run("a_node_on_a_copy_of_the_data_directory_stays_joining") {
        return;
    }
    let cluster = cluster_of(2);
    let token = cluster.first_admin(0);
    let (first, node) = (cluster.node(0), cluster.node(1));
    let data = cluster.data_dir();
    // The copy holds the first member's file: reading it proves nothing.
    let copy = cluster.dir().join("copy-data");
    copy_tree(&data, &copy);
    let theirs = newest_row(&cluster, first.name()).unwrap().1;
    assert!(copy.join("members").join(&theirs).exists());
    let config = std::fs::read_to_string(node.config_path()).unwrap();
    let here = format!("data_dir = \"{}\"", data.display());
    std::fs::write(
        node.config_path(),
        config.replace(&here, &format!("data_dir = \"{}\"", copy.display())),
    )
    .unwrap();
    node.launch();
    eventually(
        "the node to say that it was not seen",
        Duration::from_secs(60),
        || {
            assert!(
                node.ended_within(Duration::ZERO).is_none(),
                "the node ended:\n{}",
                node.log()
            );
            node.log().contains("not seen by another member")
        },
    );
    let log = node.log();
    assert!(
        log.contains("the data directory failed the check `not seen by another member`"),
        "{log}"
    );
    assert!(log.contains("(node.filesystem)"), "{log}");
    // It stays `joining`, and serves nothing.
    std::thread::sleep(Duration::from_secs(8));
    assert!(
        node.ended_within(Duration::ZERO).is_none(),
        "{}",
        node.log()
    );
    let (state, joining) = newest_row(&cluster, node.name()).unwrap();
    assert_eq!(state, "joining");
    assert_ne!(status(node, READY), Some(200));
    // The first node lists it as joining, with what it says.
    eventually(
        "the warning in admin nodes",
        Duration::from_secs(20),
        || {
            listed(first, &token, "n1").is_some_and(|shown| {
                shown["state"] == "joining"
                    && shown["warnings"].as_array().is_some_and(|warnings| {
                        warnings.iter().any(|w| {
                            w.as_str()
                                .unwrap_or("")
                                .contains("not seen by another member")
                        })
                    })
            })
        },
    );
    // Its file is in the copy, where no member looks.
    assert!(copy.join("members").join(&joining).exists());
    assert!(!data.join("members").join(&joining).exists());

    // With the real directory: active within 10 s of its row.
    node.kill_hub();
    std::fs::write(node.config_path(), config).unwrap();
    node.launch();
    let mut joined = None;
    eventually("the node to be active", Duration::from_secs(60), || {
        let Some((state, id)) = newest_row(&cluster, node.name()) else {
            return false;
        };
        if id == joining {
            return false;
        }
        let since = *joined.get_or_insert_with(Instant::now);
        assert!(
            state == "active" || since.elapsed() <= Duration::from_secs(10),
            "not active 10 s after it joined:\n{}",
            node.log()
        );
        state == "active"
    });
    eventually("the node to answer", Duration::from_secs(60), || {
        status(node, READY) == Some(200)
    });
    let (_, now) = newest_row(&cluster, node.name()).unwrap();
    assert!(data.join("members").join(&now).exists());
    let seen_by = cluster
        .database()
        .sql(&format!("SELECT seen_by FROM nodes WHERE id = '{now}'"));
    assert_eq!(seen_by[0]["seen_by"], theirs.as_str(), "{seen_by:?}");
}

/// [5.2b1] On SQLite a guarded call that takes 60 s (a test layer that
/// is slow) succeeds: no time limit is applied there. The same call on
/// PostgreSQL is abandoned at its limit of 5 s.
#[cfg(feature = "cluster-preview")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_sqlite_a_guarded_call_that_takes_sixty_seconds_succeeds() {
    use openseat_hub::shared::{Layer, Shared, StorageState};
    use openseat_store::DatabaseKind;
    use openseat_types::paths::Layout;
    let dir = tempfile::tempdir().unwrap();
    let control = dir.path().join("layer");
    std::fs::write(&control, "slow_ms=60000\n").unwrap();
    let layout = Layout::new(dir.path().join("data"), dir.path().join("data/run"));
    let on = |kind| Shared::with_layer(kind, layout.clone(), Layer::at(&control));
    let (sqlite, postgres) = (on(DatabaseKind::Sqlite), on(DatabaseKind::Postgres));
    let began = Instant::now();
    let slow = tokio::spawn(async move {
        let answer = sqlite.call(|| 7).await;
        (answer, sqlite.state(), sqlite.guarded().stuck_threads())
    });
    // On PostgreSQL: abandoned at the limit.
    let limited = postgres.call(|| 7).await;
    let at_limit = began.elapsed();
    assert!(limited.is_err(), "{limited:?}");
    assert!(
        (Duration::from_secs(5)..Duration::from_secs(20)).contains(&at_limit),
        "{at_limit:?}"
    );
    assert_eq!(postgres.guarded().stuck_threads(), 1);
    // On SQLite: it succeeds after its 60 s, and nothing is stuck.
    let (answer, state, stuck) = slow.await.unwrap();
    assert_eq!(answer, Ok(7));
    assert!(
        began.elapsed() >= Duration::from_secs(60),
        "{:?}",
        began.elapsed()
    );
    assert_eq!(state, StorageState::Answers);
    assert_eq!(stuck, 0);
}
