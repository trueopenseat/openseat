//! Roles across the members of a cluster (roles design, AC-27): while a
//! node of the release before is alive, making or changing a role and
//! giving a group a server role are refused with `role.cluster_mixed`, and
//! they are allowed once that node is gone.
//!
//! Two real nodes on the database of the harness. The older node is the
//! same build with the serial of the release before, which the feature
//! `test-serial` gives (`OPENSEAT_TEST_SERIAL`). The tests need the
//! features `test-hooks` and `test-serial` and the database programs of
//! the machine; a test that lacks them writes one line and passes, unless
//! `OPENSEAT_REQUIRE_CLUSTER=1`.

#[path = "common/cluster.rs"]
mod cluster;
mod common;

use cluster::{Cluster, ClusterOptions, Needs, NodeOptions, RuntimeDir, StartNodes};
use openseat_types::release::ROLES_SERIAL;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

const CLUSTER: &str = "\n[cluster]\nnode_timeout = \"25s\"\nrun_grace = \"2m\"\n";

fn two_nodes(test: &str) -> Option<Cluster> {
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
        nodes: 2,
        start: StartNodes::None,
        own_database: true,
        node_options: BTreeMap::from([(0, own), (1, own)]),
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

#[test]
fn an_older_node_alive_stops_the_writes_of_ac_27() {
    let Some(cluster) = two_nodes("an_older_node_alive_stops_the_writes_of_ac_27") else {
        return;
    };
    // Node 0 is of this release, node 1 of the release before.
    cluster
        .node(0)
        .set_env("OPENSEAT_TEST_SERIAL", &ROLES_SERIAL.to_string());
    cluster
        .node(1)
        .set_env("OPENSEAT_TEST_SERIAL", &(ROLES_SERIAL - 1).to_string());
    let token = cluster.first_admin(0);
    eventually("node 0 active", Duration::from_secs(90), || {
        live_state(&cluster, "n0") == "active"
    });
    cluster.node(1).start();
    eventually("node 1 active", Duration::from_secs(90), || {
        live_state(&cluster, "n1") == "active"
    });

    let api = cluster.node(0).api();
    let body = r#"{"kind":"space","name":"log-reader","permissions":["space.open"]}"#;
    let refused = api.request("POST", "/api/v1/roles", Some(&token), Some(body));
    assert_eq!(refused.status, 409, "{}", refused.text());
    assert_eq!(refused.json()["code"], "role.cluster_mixed");
    assert!(
        refused.json()["message"].as_str().unwrap().contains("n1"),
        "the refusal names the older node: {}",
        refused.text()
    );
    // Reading is not refused.
    let read = api.request("GET", "/api/v1/roles", Some(&token), None);
    assert_eq!(read.status, 200, "{}", read.text());

    // The older node ends (a node that ended cleanly is not alive): the same write is allowed.
    cluster.node(1).stop_clean();
    let made = api.request("POST", "/api/v1/roles", Some(&token), Some(body));
    assert_eq!(made.status, 201, "{}", made.text());
}

#[test]
fn a_role_edited_on_one_node_is_enforced_on_the_other_within_five_seconds() {
    let Some(cluster) = two_nodes("a_role_edited_on_one_node_is_enforced_on_the_other") else {
        return;
    };
    let token = cluster.first_admin(0);
    eventually("node 0 active", Duration::from_secs(90), || {
        live_state(&cluster, "n0") == "active"
    });
    cluster.node(1).start();
    eventually("node 1 active", Duration::from_secs(90), || {
        live_state(&cluster, "n1") == "active"
    });
    let a = cluster.node(0).api();
    let b = cluster.node(1).api();
    let ok = |reply: &common::Reply, status: u16| {
        assert_eq!(reply.status, status, "{}", reply.text());
    };
    // A member of `support` (a publisher, so that the role is not capped),
    // a space, and a role the group holds in it.
    let made = a.request(
        "POST",
        "/api/v1/users",
        Some(&token),
        Some(r#"{"name":"reader","role":"publisher"}"#),
    );
    ok(&made, 201);
    let otp = made.json()["one_time_password"]
        .as_str()
        .unwrap()
        .to_owned();
    cluster
        .login(
            &cluster.node(1).url(),
            "reader",
            "reader",
            &otp,
            Some(common::ADMIN_PASSWORD),
            false,
        )
        .ok();
    let reader = cluster.token("reader");
    ok(
        &a.request(
            "POST",
            "/api/v1/groups",
            Some(&token),
            Some(r#"{"name":"support","members":["reader"]}"#),
        ),
        201,
    );
    ok(
        &a.request(
            "POST",
            "/api/v1/spaces",
            Some(&token),
            Some(r#"{"name":"sales","type":"fastapi"}"#),
        ),
        201,
    );
    let role = a.request(
        "POST",
        "/api/v1/roles",
        Some(&token),
        Some(r#"{"kind":"space","name":"log-reader","permissions":["space.open","space.logs.read"]}"#),
    );
    ok(&role, 201);
    let space = a.request("GET", "/api/v1/spaces/sales", Some(&token), None);
    ok(
        &a.request_with_revision(
            "PUT",
            "/api/v1/spaces/sales/access",
            &token,
            space.json()["revision"].as_i64().unwrap(),
            r#"{"visibility":"private","rules":[{"principal_kind":"group","principal":"support","role":"log-reader"}]}"#,
        ),
        200,
    );
    // Ten times: add the permission on node 0, and node 1 allows the
    // change within five seconds; take it away, and node 1 refuses.
    let mut revision = role.json()["revision"].as_i64().unwrap();
    for round in 0..10 {
        for (permissions, allowed) in [
            (
                r#"["space.open","space.logs.read","space.secrets.edit"]"#,
                true,
            ),
            (r#"["space.open","space.logs.read"]"#, false),
        ] {
            let edited = a.request_with_revision(
                "PATCH",
                "/api/v1/roles/space/log-reader",
                &token,
                revision,
                &format!(r#"{{"permissions":{permissions}}}"#),
            );
            ok(&edited, 200);
            revision = edited.json()["revision"].as_i64().unwrap();
            eventually(
                &format!("node 1 to answer as the role says (round {round}, {allowed})"),
                Duration::from_secs(5),
                || {
                    let put = b.request(
                        "PUT",
                        "/api/v1/spaces/sales/secrets/x",
                        Some(&reader),
                        Some(r#"{"value":"v"}"#),
                    );
                    (put.status != 403) == allowed
                },
            );
        }
    }
}
