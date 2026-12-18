//! Instances of a space, and restarting them.

use super::changes::change_out;
use super::{ApiResult, Caller, Query, Role, accepted, ok, page, space_for};
use crate::state::App;
use axum::extract::{Path, State};
use axum::response::Response;
use openseat_exec::remote::machine::PodSeen;
use openseat_types::api::instances::{Instance, PodInfo};
use openseat_types::api::tokens::Needed;
use openseat_types::api::{PageQuery, Timestamp};
use std::sync::Arc;

pub async fn list(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    Query(query): Query<PageQuery>,
) -> ApiResult<Response> {
    let granted = space_for(&app, &caller.p, &name, Role::Collaborator, Needed::Read).await?;
    let items = listed(&app, &granted.space, caller.is_admin());
    Ok(ok(&page(
        items,
        |i| i.id.to_string(),
        query.after.as_deref(),
        query.limit,
    )?))
}

pub async fn restart(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    let granted = space_for(&app, &caller.p, &name, Role::Collaborator, Needed::Deploy).await?;
    let change = app
        .deployer
        .restart(granted.space.id, caller.user_id())
        .await?;
    Ok(accepted(&change_out(&app, change, &granted.space.name)))
}

/// [`instances_of`] for the list: on a `kubernetes` backend each instance
/// has its pod as the Hub last saw it in a complete list of the cluster's
/// pods (nothing is asked of the cluster here); the node is given only
/// when `with_node`, for an administrator.
fn listed(app: &App, space: &openseat_store::model::Space, with_node: bool) -> Vec<Instance> {
    let backend = app.backend_of(space);
    let seen = app
        .sweep_gates
        .pods(&backend)
        .and_then(|seen| Some((seen.at_ms?, seen.pods)));
    let mut items = instances_of(app, space.id);
    if let Some((at, pods)) = seen {
        for item in &mut items {
            let name = openseat_exec::remote::cluster::pod_name(item.id.as_str());
            item.pod = pods.get(&name).map(|seen| pod_info(seen, at, with_node));
        }
    }
    items
}

/// A pod as the API shows it: the node only when `with_node`.
fn pod_info(seen: &PodSeen, at_ms: i64, with_node: bool) -> PodInfo {
    PodInfo {
        name: seen.name.clone(),
        phase: seen.phase.clone(),
        restarts: seen.restarts,
        created_at: Timestamp::from_millis(seen.created_ms),
        seen_at: Timestamp::from_millis(at_ms),
        node: seen.node.clone().filter(|_| with_node),
    }
}

/// The instances of a space, as the API lists them.
pub fn instances_of(app: &App, space: openseat_types::id::SpaceId) -> Vec<Instance> {
    let instances = app
        .dispatcher
        .status(space)
        .map(|status| status.instances)
        .unwrap_or_default();
    instances
        .into_iter()
        .map(|i| Instance {
            id: i.id,
            // Unknown for an adopted instance of a version that is gone.
            version: i.version.unwrap_or(0),
            state: i.state,
            slots_in_use: i.slots_in_use,
            slots: i.slots,
            started_at: Timestamp::from_millis(i.started_at),
            spec_current: i.spec_current,
            pod: None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The node of a pod is the administrator's: everyone else who may
    /// read the instances reads the rest and not where it runs.
    #[test]
    fn a_pod_shows_its_node_to_an_administrator_only() {
        let seen = PodSeen {
            name: "openseat-pod-k3v7abcd2345".into(),
            phase: "Running".into(),
            restarts: 2,
            created_ms: 1_000,
            node: Some("worker-1".into()),
        };
        let admin = pod_info(&seen, 9_000, true);
        assert_eq!(admin.node.as_deref(), Some("worker-1"));
        assert_eq!((admin.restarts, admin.phase.as_str()), (2, "Running"));
        assert_eq!(admin.seen_at, Timestamp::from_millis(9_000));
        let other = pod_info(&seen, 9_000, false);
        assert_eq!(other.node, None);
        assert!(!serde_json::to_string(&other).unwrap().contains("worker-1"));
    }
}
