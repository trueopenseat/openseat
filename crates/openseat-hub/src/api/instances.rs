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
    let mut items = instances_of(&app, granted.space.id);
    attach_pods(&app, &mut items, caller.is_admin(), app.now());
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

/// What the Hub has not read for this long, a pod is shown as stale: ten
/// of the rounds in which it lists the cluster's pods. The round shares its
/// loop with housekeeping, which may wait minutes on what a build left, so
/// a healthy cluster's list can be a few rounds old.
pub const STALE_AFTER_MS: i64 = 10 * crate::startup::PODS_PASS.as_millis() as i64;

/// Gives each instance its pod, as the Hub last saw it in a complete list
/// of the cluster's pods (nothing is asked of the cluster here). A pod's
/// name carries its instance's id, so the pod is looked for on every
/// backend's list: an instance left on the backend its space moved from
/// is found there. The node is given only when `with_node`; `now_ms`
/// is when a list older than [`STALE_AFTER_MS`] is shown stale.
pub fn attach_pods(app: &App, items: &mut [Instance], with_node: bool, now_ms: i64) {
    let names: Vec<String> = items
        .iter()
        .map(|i| openseat_exec::remote::cluster::pod_name(i.id.as_str()))
        .collect();
    let found = app.sweep_gates.find_pods(&names);
    if found.is_empty() {
        return;
    }
    for (item, name) in items.iter_mut().zip(&names) {
        item.pod = found
            .get(name)
            .map(|(at, seen)| pod_info(seen, *at, with_node, now_ms));
    }
}

/// A pod as the API shows it: the node only when `with_node`.
fn pod_info(seen: &PodSeen, at_ms: i64, with_node: bool, now_ms: i64) -> PodInfo {
    PodInfo {
        name: seen.name.clone(),
        phase: seen.phase.clone(),
        restarts: seen.restarts,
        created_at: Timestamp::from_millis(seen.created_ms),
        seen_at: Timestamp::from_millis(at_ms),
        stale: now_ms.saturating_sub(at_ms) > STALE_AFTER_MS,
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

    fn seen(node: Option<&str>) -> PodSeen {
        PodSeen {
            name: "openseat-pod-k3v7abcd2345".into(),
            phase: Some("Running".into()),
            restarts: Some(2),
            created_ms: 1_000,
            node: node.map(str::to_owned),
        }
    }

    /// The node of a pod is the administrator's: everyone else who may
    /// read the instances reads the rest and not where it runs.
    #[test]
    fn a_pod_shows_its_node_to_an_administrator_only() {
        let admin = pod_info(&seen(Some("worker-1")), 9_000, true, 9_000);
        assert_eq!(admin.node.as_deref(), Some("worker-1"));
        assert_eq!(
            (admin.restarts, admin.phase.as_deref()),
            (Some(2), Some("Running"))
        );
        assert_eq!(admin.seen_at, Timestamp::from_millis(9_000));
        let other = pod_info(&seen(Some("worker-1")), 9_000, false, 9_000);
        assert_eq!(other.node, None);
        assert!(!serde_json::to_string(&other).unwrap().contains("worker-1"));
    }

    /// A list read more than ten rounds ago is shown stale; a list read
    /// within them is not.
    #[test]
    fn a_pod_of_a_list_older_than_ten_rounds_is_stale() {
        let round = STALE_AFTER_MS / 10;
        assert!(!pod_info(&seen(None), 0, false, 10 * round).stale);
        assert!(pod_info(&seen(None), 0, false, 10 * round + 1).stale);
    }
}
