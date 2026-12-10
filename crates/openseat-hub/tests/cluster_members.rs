//! Members of a cluster that end without saying so (stage 5, piece
//! 5.2a3): the janitor declares a silent node `gone` and cleans what it
//! left, a node that is only slow is not declared, and the commands that
//! need the database alone wait for every node.
//!
//! Three real nodes on a database server of the harness's own, each with
//! the lock in a directory of its own (`node.runtime_dir`). The tests
//! need a build with the feature `cluster-preview`, as a build without
//! admits one member (C90), and the server programs on the machine; a
//! test that lacks them writes one line that says so and passes, unless
//! `OPENSEAT_REQUIRE_CLUSTER=1`.

#[path = "common/cluster.rs"]
mod cluster;
mod common;

use cluster::{Cluster, ClusterOptions, Needs, NodeOptions, RuntimeDir, StartNodes};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// The shortest times `[cluster]` takes: a node silent for 25 s may be
/// declared gone, and a command waits 160 s after a silent node's last
/// heartbeat (C95).
const NODE_TIMEOUT: Duration = Duration::from_secs(25);
const CLUSTER: &str = "\n[cluster]\nnode_timeout = \"25s\"\nrun_grace = \"2m\"\n";

/// Three nodes on a database of the harness's own, none started, each
/// with the short `[cluster]` times; `None` where the test cannot run.
fn three_nodes(test: &str) -> Option<Cluster> {
    if !cfg!(feature = "cluster-preview") {
        eprintln!("skipped: {test}: this build admits one member (C90)");
        return None;
    }
    if !cluster::can_run(
        test,
        Needs {
            own_database: true,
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
        own_database: true,
        node_options: BTreeMap::from([(0, own), (1, own), (2, own)]),
        ..ClusterOptions::default()
    });
    for node in cluster.nodes() {
        // The `[database]` table is the last: `[cluster]` follows it.
        let config = std::fs::read_to_string(node.config_path()).unwrap();
        std::fs::write(node.config_path(), format!("{config}{CLUSTER}")).unwrap();
    }
    Some(cluster)
}

/// Waits up to `limit` for `done`, and fails the test with `what`.
fn eventually(what: &str, limit: Duration, mut done: impl FnMut() -> bool) -> Duration {
    let started = Instant::now();
    loop {
        if done() {
            return started.elapsed();
        }
        assert!(started.elapsed() < limit, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// The rows of `nodes`, by name and then by id: name, id, state and why
/// it ended.
fn rows(cluster: &Cluster) -> Vec<serde_json::Value> {
    cluster
        .database()
        .sql("SELECT name, id, state, ended_why, cleaned_at FROM nodes ORDER BY name, id")
}

/// The live row of the node `name`: its id.
fn live_id(cluster: &Cluster, name: &str) -> String {
    let found = cluster.database().sql(&format!(
        "SELECT id FROM nodes WHERE name = '{name}' AND state IN ('joining', 'active')"
    ));
    assert_eq!(found.len(), 1, "{name}: {:?}", rows(cluster));
    found[0]["id"].as_str().unwrap().to_owned()
}

fn state_of(cluster: &Cluster, id: &str) -> (String, String) {
    let found = cluster.database().sql(&format!(
        "SELECT state, coalesce(ended_why, '') AS why FROM nodes WHERE id = '{id}'"
    ));
    (
        found[0]["state"].as_str().unwrap().to_owned(),
        found[0]["why"].as_str().unwrap().to_owned(),
    )
}

fn events(cluster: &Cluster, kind: &str) -> i64 {
    cluster.database().sql(&format!(
        "SELECT count(*) AS n FROM events WHERE kind = '{kind}'"
    ))[0]["n"]
        .as_i64()
        .unwrap()
}

/// A bash job space that ends at once, deployed with the CLI through the
/// first node; the id of its deployment.
fn deploy(cluster: &Cluster, space: &str) -> String {
    deploy_as(cluster, "admin", space)
}

/// As [`deploy`], with the CLI profile `profile`: through the node that
/// the profile was signed in at.
fn deploy_as(cluster: &Cluster, profile: &str, space: &str) -> String {
    let dir = cluster.dir().join("projects").join(space);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("main.sh"), "#!/bin/bash\necho done\n").unwrap();
    if !dir.join("openseat.toml").exists() {
        let init = cluster.cli(profile, Some(&dir), &["init"], None);
        assert_eq!(init.code, 0, "{}", init.all());
    }
    let deployed = cluster.cli(profile, Some(&dir), &["deploy"], None);
    assert_eq!(deployed.code, 0, "{}", deployed.all());
    let last = cluster.database().sql(&format!(
        "SELECT d.id FROM deployments d JOIN spaces s ON s.id = d.space_id \
         WHERE s.name = '{space}' ORDER BY d.created_at DESC, d.id DESC LIMIT 1"
    ));
    last[0]["id"].as_str().unwrap().to_owned()
}

fn keys(cluster: &Cluster) -> usize {
    std::fs::read_dir(cluster.dir().join("keys"))
        .unwrap()
        .count()
}

/// [5.2a3, G-1, G-2, G-6, C100, C106] Of three nodes, the Hub of one is
/// killed and another is powered off with a deployment of it under way.
/// Neither is `gone` while its heartbeat is younger than
/// `cluster.node_timeout`; both are within a minute, each with one
/// `node.gone`. Both times are measured by the database, from each
/// node's last heartbeat to its declaration (C125(3)): the test's own
/// clock does not know when a node last wrote its heartbeat. The
/// deployment ends failed with `deploy.interrupted`, with one event
/// `deployment.failed` and its log's result (C125(2)), and
/// the same space deploys again through the node that lives. The killed
/// node, started again, takes back what its earlier row still runs.
/// Beside live nodes `rotate-keys`, `init-admin` and `db copy` are
/// refused naming them, and write nothing; once every Hub is killed,
/// `rotate-keys` is refused with the time that is left.
#[test]
fn a_silent_node_is_declared_gone_its_deployment_fails_and_commands_wait_for_every_node() {
    let test = "a_silent_node_is_declared_gone";
    let Some(cluster) = three_nodes(test) else {
        return;
    };
    let started = Instant::now();
    let token = cluster.first_admin(0);
    assert!(!token.is_empty());
    cluster.node(1).start();
    cluster.node(2).start();
    let ids: Vec<String> = ["n0", "n1", "n2"]
        .iter()
        .map(|name| live_id(&cluster, name))
        .collect();
    // A deployment of the third node's, left under way: its row as a
    // node that was powered off mid-way leaves it.
    let deployment = deploy(&cluster, "plain");
    assert!(
        cluster
            .database()
            .sql(&format!(
                "UPDATE deployments SET state = 'restoring', finished_at = NULL, \
                 version_id = NULL, node_id = '{}' WHERE id = '{deployment}' RETURNING id",
                ids[2]
            ))
            .len()
            == 1
    );
    // Its log as that node left it: without the result.
    let log = cluster
        .data_dir()
        .join("logs/deployments")
        .join(format!("{deployment}.log"));
    let text = std::fs::read_to_string(&log).unwrap();
    let mut lines: Vec<&str> = text.lines().collect();
    assert!(lines.pop().unwrap().contains("\"result\""), "{text}");
    std::fs::write(&log, lines.join("\n") + "\n").unwrap();
    // The first node has judged for a while: its own heartbeats are on
    // time.
    std::thread::sleep(Duration::from_secs(35).saturating_sub(started.elapsed()));

    cluster.node(1).kill_hub();
    cluster.node(2).power_off();
    let gone_in = eventually("both silent nodes gone", Duration::from_secs(150), || {
        ids[1..]
            .iter()
            .all(|id| state_of(&cluster, id) == ("gone".to_owned(), "silent".to_owned()))
    });
    eprintln!("{test}: both nodes gone {gone_in:?} after they were stopped");
    // From the last heartbeat in the database to the declaration, by
    // the database's clock: longer than the node timeout, and within
    // ninety seconds (C130(6)). One heartbeat of the judging node that
    // is answered late begins its row again, and the declaration then
    // comes a node timeout later; on a loaded host that is no fault.
    for id in &ids[1..] {
        let silent = cluster.database().sql(&format!(
            "SELECT ended_at - last_beat_at AS ms FROM nodes WHERE id = '{id}'"
        ))[0]["ms"]
            .as_i64()
            .unwrap();
        let timeout = i64::try_from(NODE_TIMEOUT.as_millis()).unwrap();
        assert!(
            silent > timeout,
            "declared {silent} ms after its last heartbeat, before the timeout: {:?}",
            rows(&cluster)
        );
        assert!(
            silent <= 90_000,
            "declared {silent} ms after its last heartbeat, not within ninety seconds: {:?}",
            rows(&cluster)
        );
    }
    eventually("the deployment failed", Duration::from_secs(30), || {
        cluster
            .database()
            .sql(&format!(
                "SELECT id FROM deployments WHERE id = '{deployment}' AND state = 'failed' \
                 AND error_code = 'deploy.interrupted' AND finished_at IS NOT NULL"
            ))
            .len()
            == 1
    });
    assert_eq!(events(&cluster, "node.gone"), 2, "{:?}", rows(&cluster));
    // The rest of its end, from the one writer of such ends: one event,
    // and the result in its log, which every node has.
    eventually("the deployment's end", Duration::from_secs(30), || {
        events(&cluster, "deployment.failed") == 1
            && std::fs::read_to_string(&log)
                .unwrap()
                .lines()
                .last()
                .is_some_and(|line| line.contains("\"result\""))
    });
    // The space deploys again, through the node that lives.
    let again = deploy(&cluster, "plain");
    assert_ne!(again, deployment);
    // Later passes add nothing.
    std::thread::sleep(Duration::from_secs(12));
    assert_eq!(events(&cluster, "node.gone"), 2, "{:?}", rows(&cluster));
    assert_eq!(events(&cluster, "deployment.failed"), 1);

    // The killed node, started again, takes back what its earlier row
    // still runs (C100).
    cluster.node(1).start();
    eventually("the second node's start", Duration::from_secs(30), || {
        cluster.node(1).log().contains("taken back")
    });
    assert_ne!(live_id(&cluster, "n1"), ids[1]);

    // Beside live nodes, the commands that need the database alone are
    // refused, naming them, and write nothing.
    let before = keys(&cluster);
    let users = || {
        cluster.database().sql("SELECT count(*) AS n FROM users")[0]["n"]
            .as_i64()
            .unwrap()
    };
    let had = users();
    let sqlite = cluster.dir().join("on-sqlite.toml");
    let text = std::fs::read_to_string(cluster.node(0).config_path()).unwrap();
    let base = text.split("\n[database]\n").next().unwrap();
    std::fs::write(&sqlite, format!("{base}\n[database]\nkind = \"sqlite\"\n")).unwrap();
    for args in [
        &["rotate-keys"][..],
        &["init-admin"],
        &["db", "copy", "--to", sqlite.to_str().unwrap()],
    ] {
        let refused = cluster.node(0).operator(args);
        assert_ne!(refused.code, 0, "{args:?}: {}", refused.all());
        let said = refused.all();
        assert!(said.contains("storage.database_in_use"), "{args:?}: {said}");
        assert!(
            said.contains("`n0`") && said.contains("`n1`"),
            "{args:?}: {said}"
        );
    }
    assert_eq!(keys(&cluster), before, "nothing was resealed");
    assert_eq!(users(), had, "nobody was made");

    // Every Hub killed: refused while the heartbeats are fresh, then
    // with the time left.
    cluster.node(0).kill_hub();
    cluster.node(1).kill_hub();
    let killed = Instant::now();
    let refused = cluster.node(0).operator(&["rotate-keys"]);
    assert_ne!(refused.code, 0, "{}", refused.all());
    assert!(
        refused.all().contains("in use by the nodes"),
        "{}",
        refused.all()
    );
    std::thread::sleep((NODE_TIMEOUT + Duration::from_secs(2)).saturating_sub(killed.elapsed()));
    let refused = cluster.node(0).operator(&["rotate-keys"]);
    assert_ne!(refused.code, 0, "{}", refused.all());
    assert!(
        refused.all().contains("s more must pass"),
        "{}",
        refused.all()
    );
    assert_eq!(keys(&cluster), before, "nothing was resealed");
    eprintln!("{test}: took {:?}", started.elapsed());
}

/// [5.2a3, G-3, C118(1)] Every statement of every node slowed by 20 s
/// for two minutes: no node is declared gone, as no node's own
/// heartbeats are on time and none judges. Then the way of the third
/// node alone is slowed: it alone is declared gone. Its way is whole
/// again: it joins as a new member, and a deployment made through that
/// node, as its new member, succeeds and stays so over later passes
/// (C125(3)). The plan's bound for the rejoin is 15 s; the test allows
/// 30 s, since it measures with the harness's own delays on a machine
/// that runs three Hubs and a database server, and prints the time.
#[test]
fn a_slow_database_declares_nobody_and_a_slow_node_alone_is_declared_and_rejoins() {
    let test = "a_slow_database_declares_nobody";
    let Some(cluster) = three_nodes(test) else {
        return;
    };
    let started = Instant::now();
    cluster.first_admin(0);
    cluster.node(1).start();
    cluster.node(2).start();
    // The administrator, signed in at the third node too.
    cluster
        .login(
            &cluster.node(2).url(),
            "admin-n2",
            "admin",
            common::ADMIN_PASSWORD,
            None,
            true,
        )
        .ok();
    let ids: Vec<String> = ["n0", "n1", "n2"]
        .iter()
        .map(|name| live_id(&cluster, name))
        .collect();
    std::thread::sleep(Duration::from_secs(35).saturating_sub(started.elapsed()));

    // The whole database slow.
    cluster.database().slow_pieces(Duration::from_secs(20));
    let slowed = Instant::now();
    while slowed.elapsed() < Duration::from_secs(120) {
        std::thread::sleep(Duration::from_secs(5));
        let ended = cluster
            .database()
            .sql("SELECT name FROM nodes WHERE state IN ('gone', 'left')");
        assert!(
            ended.is_empty(),
            "a node was declared: {:?}",
            rows(&cluster)
        );
    }
    cluster.database().slow_pieces(Duration::ZERO);
    // The nodes catch up; nobody was declared meanwhile.
    std::thread::sleep(Duration::from_secs(40));
    for id in &ids {
        assert_eq!(state_of(&cluster, id).0, "active", "{:?}", rows(&cluster));
    }
    assert_eq!(events(&cluster, "node.gone"), 0);

    // The third node's way alone slow: it is declared, by another node.
    cluster
        .node(2)
        .slow_database_pieces(Duration::from_secs(20));
    eventually("the third node gone", Duration::from_secs(90), || {
        state_of(&cluster, &ids[2]).0 == "gone"
    });
    for id in &ids[..2] {
        assert_eq!(state_of(&cluster, id).0, "active", "{:?}", rows(&cluster));
    }
    cluster.node(2).reconnect_database();
    let whole = Instant::now();
    eventually("the third node's rejoin", Duration::from_secs(60), || {
        cluster
            .database()
            .sql("SELECT id FROM nodes WHERE name = 'n2' AND state = 'active'")
            .len()
            == 1
    });
    eprintln!(
        "{test}: rejoined {:?} after its way was whole",
        whole.elapsed()
    );
    assert!(
        whole.elapsed() <= Duration::from_secs(30),
        "{:?}",
        rows(&cluster)
    );
    assert_eq!(events(&cluster, "node.gone"), 1);
    // A deployment after the rejoin, through the node that rejoined: it
    // is its new member's. Later passes of the janitor, which has
    // cleaned after the earlier member, fail nothing of the new one.
    let rejoined = live_id(&cluster, "n2");
    assert_ne!(rejoined, ids[2]);
    let deployment = deploy_as(&cluster, "admin-n2", "plain");
    let row = |deployment: &str| {
        cluster.database().sql(&format!(
            "SELECT state, node_id FROM deployments WHERE id = '{deployment}'"
        ))
    };
    let made = row(&deployment);
    assert_eq!(made[0]["node_id"], rejoined.as_str(), "{made:?}");
    assert_eq!(made[0]["state"], "succeeded", "{made:?}");
    std::thread::sleep(Duration::from_secs(25));
    let later = row(&deployment);
    assert_eq!(later[0]["state"], "succeeded", "{later:?}");
    assert_eq!(live_id(&cluster, "n2"), rejoined, "{:?}", rows(&cluster));
    assert_eq!(events(&cluster, "deployment.failed"), 0);
    assert_eq!(events(&cluster, "node.gone"), 1);
    eprintln!("{test}: took {:?}", started.elapsed());
}

/// The state of the row of the node `name`.
fn state_of_name(cluster: &Cluster, name: &str) -> String {
    let found = cluster
        .database()
        .sql(&format!("SELECT state FROM nodes WHERE name = '{name}'"));
    assert_eq!(found.len(), 1, "{name}: {:?}", rows(cluster));
    found[0]["state"].as_str().unwrap().to_owned()
}

/// The mode of a file or a directory.
fn set_mode(path: &std::path::Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let mut permissions = std::fs::metadata(path).unwrap().permissions();
    permissions.set_mode(mode);
    std::fs::set_permissions(path, permissions).unwrap();
}

/// The configuration of the node `index`: the `[cluster]` table the
/// harness wrote is taken out, the name of the node is `name`, the text
/// is changed by `changes`, and `extra` is added at the end. The text
/// is always the one the harness wrote, not the one of an earlier call.
fn config_with(
    cluster: &Cluster,
    index: usize,
    name: &str,
    extra: &str,
    changes: &[(&str, &str)],
) -> String {
    // The first call keeps the configuration the harness wrote, and every
    // call starts from that copy: a node that was refused at the start has
    // the changed file of the call before.
    let path = cluster.node(index).config_path();
    let original = path.with_extension("toml.original");
    if !original.exists() {
        std::fs::copy(&path, &original).unwrap();
    }
    let mut text = std::fs::read_to_string(&original).unwrap();
    text = text.replace(CLUSTER, "");
    text = text.replace(
        &format!("name = \"n{index}\""),
        &format!("name = \"{name}\""),
    );
    for (from, to) in changes {
        text = text.replace(from, to);
    }
    format!("{text}{extra}")
}

/// Starts the node `index` with the configuration `config`, waits for
/// its Hub to end, and gives its log. The Hub of a node that does not
/// match the cluster is refused at the start.
fn refused_at_start(cluster: &Cluster, index: usize, config: &str) -> String {
    std::fs::write(cluster.node(index).config_path(), config).unwrap();
    cluster.node(index).launch();
    let ended = cluster
        .node(index)
        .ended_within(Duration::from_secs(120))
        .expect("the node's Hub ends at the start");
    assert!(!ended.success(), "the node's Hub ended with {ended}");
    cluster.node(index).log()
}

/// [5.2b3] A node with another signing key, another `cluster.run_grace`,
/// another id range of a backend, another data directory path or another
/// NFS major version stays `joining` with `node.mismatch` naming the
/// item. A node with an extra R version joins, and `admin nodes` shows
/// the difference.
///
/// The platform of a node is the platform of its host, and every node of
/// the harness is on this machine: the line about another platform is
/// proved by the unit test of the fingerprints in `likeness.rs`, not
/// here. The images, the deadlines and the rest of the configuration are
/// shown items, and the unit test names them too.
#[test]
fn a_node_that_differs_from_the_cluster_stays_joining_and_the_difference_is_shown() {
    let test = "a_node_that_differs_from_the_cluster";
    let Some(cluster) = three_nodes(test) else {
        return;
    };
    let token = cluster.first_admin(0);
    assert!(!token.is_empty());
    eventually("the first node active", Duration::from_secs(90), || {
        state_of_name(&cluster, "n0") == "active"
    });

    // Another signing key: the node has the keys of the cluster, with
    // another signing key of its own.
    use base64::Engine;
    let own = cluster.dir().join("n1-keys");
    std::fs::create_dir_all(&own).unwrap();
    set_mode(&own, 0o700);
    for name in ["secret-1.key", "signing.key"] {
        std::fs::copy(cluster.dir().join("keys").join(name), own.join(name)).unwrap();
    }
    std::fs::write(
        own.join("signing.key"),
        format!(
            "{}\n",
            base64::engine::general_purpose::STANDARD.encode([0x5a_u8; 32])
        ),
    )
    .unwrap();
    let config = config_with(
        &cluster,
        1,
        "n1-keys",
        CLUSTER,
        &[(
            &format!("keys_dir = \"{}\"", cluster.dir().join("keys").display()),
            &format!("keys_dir = \"{}\"", own.display()),
        )],
    );
    let log = refused_at_start(&cluster, 1, &config);
    assert!(log.contains("node.mismatch"), "{log}");
    assert!(log.contains("signing_key"), "{log}");
    assert_eq!(state_of_name(&cluster, "n1-keys"), "joining");

    // Another `cluster.run_grace`: the janitor of one node counts the
    // wait for what another node gave a deadline.
    let config = config_with(
        &cluster,
        1,
        "n1-grace",
        "\n[cluster]\nnode_timeout = \"25s\"\nrun_grace = \"3m\"\n",
        &[],
    );
    let log = refused_at_start(&cluster, 1, &config);
    assert!(log.contains("node.mismatch"), "{log}");
    assert!(log.contains("cluster.run_grace"), "{log}");
    assert_eq!(state_of_name(&cluster, "n1-grace"), "joining");

    // Another id range is not tried here: the backend of the harness is
    // of kind `process`, which has no id range. The range is part of the
    // item of a `systemd` or a `podman` backend, and the unit tests in
    // `src/likeness.rs` show it.

    // Another data directory path: the environments hold absolute
    // paths. The node's own checks of its directory come first (C146),
    // so the node is on the cluster's real directory and the stand-in
    // layer says that it is mounted at another path, as a shared
    // directory may be on another host.
    let config = config_with(&cluster, 1, "n1-data", CLUSTER, &[]);
    cluster.node(1).storage_layer(&[&format!(
        "data_dir_as={}",
        cluster.dir().join("data-other").display()
    )]);
    let log = refused_at_start(&cluster, 1, &config);
    cluster.node(1).storage_layer(&[]);
    assert!(log.contains("node.mismatch"), "{log}");
    assert!(log.contains("data_dir"), "{log}");
    assert_eq!(state_of_name(&cluster, "n1-data"), "joining");

    // Another NFS major version: the shared file system is the same
    // everywhere.
    let line = cluster::Node::mount_line(
        &cluster.data_dir(),
        "nfs4",
        "rw,vers=4.2,hard,proto=tcp,timeo=600,retrans=2,sec=sys,local_lock=none",
    );
    // The runtime directory is on the machine's own file system, as on a
    // node of a real cluster; the node's own checks come first (C146).
    let line = format!(
        "{line}{}",
        cluster::Node::mount_line(&cluster.data_dir().join("run"), "tmpfs", "rw")
    );
    cluster.node(1).mount_table(&line);
    let config = config_with(&cluster, 1, "n1-nfs", CLUSTER, &[]);
    let log = refused_at_start(&cluster, 1, &config);
    assert!(log.contains("node.mismatch"), "{log}");
    assert!(log.contains("filesystem."), "{log}");
    assert_eq!(state_of_name(&cluster, "n1-nfs"), "joining");

    // An extra R version: the interpreters may differ between the
    // nodes, and the difference is shown.
    let config = config_with(
        &cluster,
        2,
        "n2-r",
        &format!("{CLUSTER}[[interpreters.r]]\nversion = \"4.3\"\npath = \"/opt/R/4.3/bin/R\"\n"),
        &[],
    );
    std::fs::write(cluster.node(2).config_path(), &config).unwrap();
    cluster.node(2).start();
    eventually("the third node active", Duration::from_secs(90), || {
        state_of_name(&cluster, "n2-r") == "active"
    });
    // The difference is shown by `admin nodes`.
    let listed = cluster
        .node(0)
        .api()
        .get("/api/v1/admin/nodes", Some(&token));
    assert_eq!(listed.status, 200, "{}", listed.text());
    let body = listed.text();
    assert!(body.contains("shown.interpreters"), "{body}");
    assert!(body.contains("n2-r"), "{body}");
}
