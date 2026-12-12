//! What the tests of draining read of a cluster (stage 5.2, piece 5.2e1):
//! the status of a node's readiness addresses, the members as `openseat
//! admin nodes` lists them, the instances and leases each member holds,
//! the rows of a node, and the drain command.

#![allow(dead_code)]

use crate::cluster::Cluster;
use crate::common::Ran;
use serde_json::Value;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

pub const READY: &str = "/.openseat-hub/ready";
pub const SERVING: &str = "/.openseat-hub/serving";

pub fn eventually<T>(what: &str, limit: Duration, mut done: impl FnMut() -> Option<T>) -> T {
    let began = Instant::now();
    loop {
        if let Some(found) = done() {
            return found;
        }
        assert!(began.elapsed() < limit, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(250));
    }
}

pub fn status(cluster: &Cluster, node: usize, path: &str) -> Option<u16> {
    cluster
        .node(node)
        .api()
        .status_within(path, Duration::from_secs(2))
}

/// The members that are not ended, as `openseat admin nodes` lists them.
pub fn listed(cluster: &Cluster) -> Vec<Value> {
    let ran = cluster.cli("admin", None, &["--json", "admin", "nodes"], None);
    assert_eq!(ran.code, 0, "{}", ran.all());
    let all: Value = serde_json::from_str(&ran.stdout).unwrap_or_else(|e| {
        panic!("`admin nodes --json` gave no JSON ({e}): {}", ran.all());
    });
    all["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|node| node["ended"].is_null())
        .cloned()
        .collect()
}

pub fn listed_node(cluster: &Cluster, name: &str) -> Option<Value> {
    listed(cluster)
        .into_iter()
        .find(|node| node["name"] == name)
}

/// The instances each member holds of the space `space`, by node name.
pub fn instances_by_node(cluster: &Cluster, space: &str) -> BTreeMap<String, i64> {
    cluster
        .database()
        .sql(&format!(
            "SELECT n.name AS node, SUM(e.count)::bigint AS instances \
             FROM placement_entries e \
             JOIN nodes n ON n.id = e.owner_id AND n.ended_at IS NULL \
             JOIN spaces s ON s.id = e.space_id \
             WHERE s.name = '{space}' AND e.count > 0 GROUP BY n.name"
        ))
        .into_iter()
        .map(|row| {
            (
                row["node"].as_str().unwrap().to_owned(),
                row["instances"].as_i64().unwrap(),
            )
        })
        .collect()
}

/// The name of the member that holds the lease `name` now, if one does.
pub fn lease_holder(cluster: &Cluster, name: &str) -> Option<String> {
    cluster
        .database()
        .sql(&format!(
            "SELECT n.name AS node FROM leases l JOIN nodes n ON n.id = l.holder \
             WHERE l.name = '{name}' \
             AND l.expires_at > (extract(epoch FROM clock_timestamp()) * 1000)::bigint"
        ))
        .first()
        .and_then(|row| row["node"].as_str().map(str::to_owned))
}

/// The state and the end of every row of the node `name`, oldest first.
pub fn rows_of(cluster: &Cluster, name: &str) -> Vec<(String, Option<String>)> {
    cluster
        .database()
        .sql(&format!(
            "SELECT state, ended_why FROM nodes WHERE name = '{name}' ORDER BY created_at"
        ))
        .into_iter()
        .map(|row| {
            (
                row["state"].as_str().unwrap().to_owned(),
                row["ended_why"].as_str().map(str::to_owned),
            )
        })
        .collect()
}

/// `openseat admin nodes drain <name> [--deadline <deadline>]`.
pub fn drain_command(cluster: &Cluster, name: &str, deadline: Option<&str>) -> Ran {
    let mut args = vec!["admin", "nodes", "drain", name, "--yes"];
    if let Some(deadline) = deadline {
        args.extend(["--deadline", deadline]);
    }
    cluster.cli("admin", None, &args, None)
}
