//! The nodes of the cluster (stage 5, piece 5.2a2): `GET /admin/nodes`.
//! Administrators only, with a token that has the `admin` scope. An
//! installation with one node lists that node.

use super::{ApiResult, Caller, ok};
use crate::shared::{Published, PublishedStorage};
use crate::state::App;
use axum::extract::State;
use axum::response::Response;
use openseat_store::model::{Beat, EndedWhy, Member, MemberState, Millis};
use openseat_store::repo::MemberRepo;
use openseat_types::api::Timestamp;
use openseat_types::api::nodes::{NodeEnded, NodeState, NodeStatus, NodeStorage, NodesResponse};
use std::sync::Arc;

/// How long an ended member is still listed.
const LISTED_FOR: Millis = 86_400_000;

fn state_of(state: MemberState) -> NodeState {
    match state {
        MemberState::Joining => NodeState::Joining,
        MemberState::Active => NodeState::Active,
        MemberState::Draining => NodeState::Draining,
        MemberState::Gone => NodeState::Gone,
        MemberState::Left => NodeState::Left,
    }
}

fn ended_of(why: EndedWhy) -> NodeEnded {
    match why {
        EndedWhy::Silent => NodeEnded::Silent,
        EndedWhy::Succeeded => NodeEnded::Succeeded,
        EndedWhy::Stopped => NodeEnded::Stopped,
        EndedWhy::StoppedRunning => NodeEnded::StoppedRunning,
    }
}

/// The members that are not ended, and those that ended within a day
/// before `now`, the database's time: those that are not ended first,
/// then by name, the newest start of a name first.
pub fn listed(
    rows: Vec<(Member, Option<Beat>)>,
    now: Millis,
    this: Option<&str>,
) -> Vec<NodeStatus> {
    let mut rows: Vec<(Member, Option<Beat>)> = rows
        .into_iter()
        .filter(|(member, _)| {
            !member.state.is_ended()
                || member
                    .ended_at
                    .is_none_or(|at| now.saturating_sub(at) <= LISTED_FOR)
        })
        .collect();
    rows.sort_by(|(a, _), (b, _)| {
        a.state
            .is_ended()
            .cmp(&b.state.is_ended())
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| b.created_at.cmp(&a.created_at))
    });
    // The member whose values are the cluster's (§6, piece 5.2b3): the
    // active member that has been one longest. Every other member is
    // compared with it, and each difference is shown.
    let cluster = crate::membership::reference(&rows, None)
        .map(|member| (member.fingerprints.clone(), member.name.clone()));
    rows.into_iter()
        .map(|(member, beat)| {
            let beat = beat.filter(|_| !member.state.is_ended());
            // What the node published with its last heartbeat (piece
            // 5.2b1): the state of its data directory, and its warnings.
            let published = beat
                .as_ref()
                .map(|beat| Published::read(beat.published.as_deref()))
                .unwrap_or_default();
            (member, beat, published)
        })
        .map(|(member, beat, published)| {
            // The differences between this member and the cluster
            // (§6): the item that must be the same, and the ones that
            // are only shown.
            let mut warnings = published.warnings;
            if let Some((fingerprints, name)) = &cluster {
                for difference in crate::membership::differences(&member.fingerprints, fingerprints)
                {
                    warnings.push(difference.text(name));
                }
            }
            NodeStatus {
                this: this == Some(member.id.as_str()),
                heartbeat_age_ms: beat
                    .map(|beat| u64::try_from(now.saturating_sub(beat.beat_at)).unwrap_or(0)),
                storage: match published.storage {
                    PublishedStorage::Answers => Some(NodeStorage::Answers),
                    PublishedStorage::Stuck => Some(NodeStorage::Stuck),
                    PublishedStorage::Unknown => None,
                },
                warnings,
                id: member.id.as_str().to_owned(),
                name: member.name,
                state: state_of(member.state),
                release: member.release.text,
                platform: member.platform,
                pid: member.host.pid,
                started_at: Timestamp::from_millis(member.created_at),
                ended_at: member.ended_at.map(Timestamp::from_millis),
                ended: member.ended_why.map(ended_of),
            }
        })
        .collect()
}

/// `GET /admin/nodes`.
pub async fn list(State(app): State<Arc<App>>, caller: Caller) -> ApiResult<Response> {
    caller.require_admin()?;
    let rows = app.store.members().await?;
    let now = app.store.database_now().await?;
    let this = app.holding.member().map(|member| member.id());
    let nodes = listed(rows, now, this.as_ref().map(|id| id.as_str()));
    Ok(ok(&NodesResponse { nodes }))
}
