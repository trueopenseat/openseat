//! Galaxies across the members of a cluster (galaxies design, GX-60): while
//! a node of the release before galaxies is alive, no galaxy is made; a
//! change of a galaxy's members or of a galaxy role on one node counts on
//! the other; and the command line makes, fills and empties a galaxy over a
//! running Hub.
//!
//! Real nodes on the database of the harness. The older node is the same
//! build with the serial of the release before, which the feature
//! `test-serial` gives (`OPENSEAT_TEST_SERIAL`): it stands for that release
//! where serials are compared, and in nothing else. The tests need the
//! features `test-hooks` and `test-serial` and the database programs of the
//! machine; a test that lacks them writes one line and passes, unless
//! `OPENSEAT_REQUIRE_CLUSTER=1`.

#[path = "common/cluster.rs"]
mod cluster;
mod common;

use cluster::{Cluster, ClusterOptions, Needs, NodeOptions, RuntimeDir, StartNodes};
use openseat_types::release::GALAXIES_SERIAL;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

/// `access.cache_ttl` of the nodes: longer than the five seconds in which a
/// changed role counts, so that the two are told apart.
const CACHE_TTL: Duration = Duration::from_secs(15);

const TABLES: &str = "\n[cluster]\nnode_timeout = \"25s\"\nrun_grace = \"2m\"\n\
                      \n[access]\ncache_ttl = \"15s\"\n";

const GALAXIES: &str = "/api/v1/galaxies";
const ANALYTICS: &str = "/api/v1/galaxies/analytics";

/// `nodes` nodes, none of them started; `None` where the test cannot run.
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
        nodes,
        start: StartNodes::None,
        own_database: true,
        node_options: (0..nodes).map(|index| (index, own)).collect(),
        ..ClusterOptions::default()
    });
    for node in cluster.nodes() {
        let config = std::fs::read_to_string(node.config_path()).unwrap();
        std::fs::write(node.config_path(), format!("{config}{TABLES}")).unwrap();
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

fn active(cluster: &Cluster, name: &str) {
    eventually(
        &format!("node {name} active"),
        Duration::from_secs(90),
        || {
            let rows = cluster.database().sql(&format!(
                "SELECT state FROM nodes WHERE name = '{name}' AND ended_at IS NULL"
            ));
            rows.first().is_some_and(|row| row["state"] == "active")
        },
    );
}

/// Both nodes are started and active; the token of the first administrator.
fn two_active(cluster: &Cluster) -> String {
    let token = cluster.first_admin(0);
    active(cluster, "n0");
    cluster.node(1).start();
    active(cluster, "n1");
    token
}

/// A request to the node `node`, answered with `status`: the body.
fn call(
    cluster: &Cluster,
    node: usize,
    token: &str,
    (method, path): (&str, &str),
    body: Option<Value>,
    status: u16,
) -> Value {
    let body = body.map(|body| body.to_string());
    let answer = cluster
        .node(node)
        .api()
        .request(method, path, Some(token), body.as_deref());
    assert_eq!(answer.status, status, "{method} {path}: {}", answer.text());
    if answer.body.is_empty() {
        return Value::Null;
    }
    answer.json()
}

/// An account with a server role, signed in with the command line as the
/// profile of its name, without `--admin`: its token.
fn account(cluster: &Cluster, token: &str, name: &str, role: &str) -> String {
    let body = json!({ "name": name, "role": role });
    let made = call(
        cluster,
        0,
        token,
        ("POST", "/api/v1/users"),
        Some(body),
        201,
    );
    let otp = made["one_time_password"].as_str().unwrap();
    let new = Some(common::ADMIN_PASSWORD);
    cluster
        .login(&cluster.node(0).url(), name, name, otp, new, false)
        .ok();
    cluster.token(name)
}

/// GX-60: a galaxy is made only when every live node knows galaxies.
#[test]
fn an_older_node_alive_refuses_galaxies() {
    let Some(cluster) = nodes_of("an_older_node_alive_refuses_galaxies", 2) else {
        return;
    };
    // Node 0 is of this release, node 1 of the release before.
    for (node, serial) in [(0, GALAXIES_SERIAL), (1, GALAXIES_SERIAL - 1)] {
        cluster
            .node(node)
            .set_env("OPENSEAT_TEST_SERIAL", &serial.to_string());
    }
    let token = two_active(&cluster);
    let make = |status| {
        let body = Some(json!({ "name": "analytics" }));
        call(&cluster, 0, &token, ("POST", GALAXIES), body, status)
    };
    let refused = make(409);
    assert_eq!(refused["code"], "galaxy.cluster_mixed", "{refused}");
    let why = refused["message"].as_str().unwrap();
    assert!(why.contains("`n1`"), "it names the older node: {why}");
    assert!(!why.contains("`n0`"), "it names no other: {why}");
    // Reading is not refused, and nothing was made.
    let listed = call(&cluster, 0, &token, ("GET", GALAXIES), None, 200);
    assert_eq!(listed["items"], json!([]), "{listed}");

    // The older node ends (one that ended cleanly is not alive).
    cluster.node(1).stop_clean();
    let made = make(201);
    assert_eq!(made["name"], "analytics", "{made}");
}

/// What one node writes counts on the other, which holds the account in its
/// cache: a member within `access.cache_ttl`, a galaxy role within five
/// seconds.
#[test]
fn a_member_and_a_role_change_reach_the_other_node() {
    let Some(cluster) = nodes_of("a_member_and_a_role_change_reach_the_other_node", 2) else {
        return;
    };
    let token = two_active(&cluster);
    let gmem = account(&cluster, &token, "gmem", "publisher");
    let on = |node, method: &str, path: &str, body: Value, status| {
        call(&cluster, node, &token, (method, path), Some(body), status)
    };
    on(0, "POST", GALAXIES, json!({ "name": "analytics" }), 201);
    let spaces = format!("{ANALYTICS}/spaces");
    let ingest = json!({ "name": "ingest", "type": "fastapi" });
    on(0, "POST", &spaces, ingest, 201);
    let role = json!({
        "kind": "galaxy", "name": "watcher", "permissions": ["galaxy.open"],
        "space_role": "viewer",
    });
    let role = on(0, "POST", "/api/v1/roles", role, 201);

    // What the other node answers the account: the galaxy, its space, its
    // events.
    let events = format!("{ANALYTICS}/events");
    let paths = [ANALYTICS, "/api/v1/spaces/ingest", events.as_str()];
    let api = cluster.node(1).api();
    let seen = || paths.map(|path| api.get(path, Some(&gmem)).status);
    let member = format!("{ANALYTICS}/members/user/gmem");
    let api_of_first = cluster.node(0).api();
    let put = |role: &str, revision: i64| {
        let body = json!({ "role": role }).to_string();
        let put = api_of_first.request_with_revision("PUT", &member, &token, revision, &body);
        assert_eq!(put.status, 200, "{}", put.text());
        put.json()["revision"].as_i64().unwrap()
    };
    // The entry that node 1 holds is of before the change; it is read again
    // at the latest `cache_ttl` later. One second is for the request itself.
    let member_counts = |what: &str, want: [u16; 3]| {
        eventually(what, CACHE_TTL + Duration::from_secs(1), || seen() == want);
    };
    assert_eq!(seen(), [404, 404, 404]);
    let revision = put("member", 0);
    member_counts("node 1 to know the member", [200, 200, 403]);
    let revision = put("admin", revision);
    member_counts("node 1 to know its new role", [200, 200, 200]);
    let revision = put("watcher", revision);
    member_counts("node 1 to know the role made here", [200, 200, 403]);

    // The role itself: five times wider and narrower again.
    let mut at = role["revision"].as_i64().unwrap();
    for round in 0..5 {
        for (permissions, want) in [
            (
                json!(["galaxy.open", "galaxy.events.read"]),
                [200, 200, 200],
            ),
            (json!(["galaxy.open"]), [200, 200, 403]),
        ] {
            let edited = api_of_first.request_with_revision(
                "PATCH",
                "/api/v1/roles/galaxy/watcher",
                &token,
                at,
                &json!({ "permissions": permissions }).to_string(),
            );
            assert_eq!(edited.status, 200, "{}", edited.text());
            at = edited.json()["revision"].as_i64().unwrap();
            eventually(
                &format!("node 1 to answer as the role says (round {round}, {want:?})"),
                Duration::from_secs(5),
                || seen() == want,
            );
        }
    }

    // The end of the membership ends the access to the galaxy's space too.
    let gone = api_of_first.request_with_revision("DELETE", &member, &token, revision, "");
    assert_eq!(gone.status, 204, "{}", gone.text());
    member_counts("node 1 to forget the member", [404, 404, 404]);
}

/// CUJ-GX1, its first part: an administrator makes a galaxy and names its
/// owner, the owner fills and empties it with an ordinary sign-in.
#[test]
fn the_command_line_makes_and_empties_a_galaxy() {
    let Some(cluster) = nodes_of("the_command_line_makes_and_empties_a_galaxy", 1) else {
        return;
    };
    let token = cluster.first_admin(0);
    active(&cluster, "n0");
    let gown = account(&cluster, &token, "gown", "publisher");
    account(&cluster, &token, "gpub", "publisher");
    let team = json!({ "name": "team", "members": ["gpub"] });
    let groups = ("POST", "/api/v1/groups");
    call(&cluster, 0, &token, groups, Some(team), 201);
    let run = |profile: &str, line: &str| {
        let args: Vec<&str> = line.split_whitespace().collect();
        cluster.cli(profile, None, &args, None)
    };
    let done = |profile: &str, line: &str| run(profile, line).ok().stdout;
    let data = |profile: &str, line: &str| -> Value {
        serde_json::from_str(&done(profile, &format!("--json {line}"))).unwrap()
    };
    let refused = |profile: &str, line: &str, says: &str| {
        let ran = run(profile, line);
        assert_ne!(ran.code, 0, "{line}: {}", ran.all());
        assert!(ran.all().contains(says), "{line}: {}", ran.all());
    };

    // Making one is an administrator's act, with a sign-in that says so.
    refused("gown", "galaxy create analytics", "auth.forbidden");
    let made = done(
        "admin",
        "galaxy create analytics --title Analytics --owner gown",
    );
    assert!(made.contains("spaces:      0 of at most 100"), "{made}");
    assert!(run("gpub", "galaxy list").ok().stdout.lines().count() <= 1);

    // Its members.
    done(
        "gown",
        "galaxy members add analytics --group team --role member",
    );
    let again = "galaxy members add analytics --group team --role publisher";
    refused("gown", again, "already a member");
    done(
        "gown",
        "galaxy members role analytics --group team --role publisher",
    );
    let members = data("gown", "galaxy members list analytics");
    let members: Vec<[&str; 3]> = members
        .as_array()
        .unwrap()
        .iter()
        .map(|m| ["kind", "name", "role"].map(|field| m[field].as_str().unwrap()))
        .collect();
    assert_eq!(
        members,
        [["user", "gown", "owner"], ["group", "team", "publisher"]]
    );
    let shown = done("gpub", "galaxy show analytics");
    for part in [
        "title:       Analytics",
        "galaxy.spaces.create",
        "gown",
        "team",
    ] {
        assert!(shown.contains(part), "{shown}");
    }

    // While it has a space it stays. A command that makes a space in a
    // galaxy comes with a later part.
    let spaces = format!("{ANALYTICS}/spaces");
    let ingest = Some(json!({ "name": "ingest", "type": "fastapi" }));
    call(&cluster, 0, &gown, ("POST", &spaces), ingest, 201);
    let has = data("gown", "galaxy show analytics");
    assert_eq!(has["galaxy"]["counts"]["spaces"], 1, "{has}");
    assert!(done("gpub", "status --space ingest").contains("galaxy:analytics"));
    refused("gown", "galaxy delete analytics -y", "galaxy.not_empty");
    done("gown", "delete --space ingest -y");

    // It is emptied. The last owner stays until the galaxy goes.
    done("gown", "galaxy members remove analytics --group team");
    refused("gpub", "galaxy show analytics", "galaxy.not_found");
    let last = "galaxy members remove analytics --user gown";
    refused("gown", last, "galaxy.last_owner");
    done("gown", "galaxy delete analytics -y");
    refused("gown", "galaxy show analytics", "galaxy.not_found");
    let listed = data("admin", "galaxy list");
    assert_eq!(listed["items"], json!([]), "{listed}");
}
