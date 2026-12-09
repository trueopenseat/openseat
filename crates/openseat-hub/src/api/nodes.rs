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
use openseat_types::api::nodes::{
    NodeDifference, NodeEnded, NodeState, NodeStatus, NodeStorage, NodesResponse,
};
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
    // The values of the cluster are those of the active member that has
    // been one longest (§6).
    let reference = crate::membership::reference_of(&rows, None).cloned();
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
            let differences = match &reference {
                Some(reference) if !member.state.is_ended() && reference.id != member.id => {
                    crate::likeness::differences(&member.fingerprints, &reference.fingerprints)
                        .into_iter()
                        .map(|found| NodeDifference {
                            item: found.item,
                            enforced: found.enforced,
                        })
                        .collect()
                }
                _ => Vec::new(),
            };
            (member, beat, published, differences)
        })
        .map(|(member, beat, published, differences)| NodeStatus {
            differences,
            this: this == Some(member.id.as_str()),
            heartbeat_age_ms: beat
                .map(|beat| u64::try_from(now.saturating_sub(beat.beat_at)).unwrap_or(0)),
            storage: match published.storage {
                PublishedStorage::Answers => Some(NodeStorage::Answers),
                PublishedStorage::Stuck => Some(NodeStorage::Stuck),
                PublishedStorage::Unknown => None,
            },
            warnings: published.warnings,
            id: member.id.as_str().to_owned(),
            name: member.name,
            state: state_of(member.state),
            release: member.release.text,
            platform: member.platform,
            pid: member.host.pid,
            started_at: Timestamp::from_millis(member.created_at),
            ended_at: member.ended_at.map(Timestamp::from_millis),
            ended: member.ended_why.map(ended_of),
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

#[cfg(test)]
mod tests {
    use super::*;
    use openseat_store::model::{HostMark, NodeId, Release};
    use std::collections::BTreeMap;

    fn member(
        name: &str,
        created_at: Millis,
        state: MemberState,
        items: &[(&str, &str)],
    ) -> Member {
        Member {
            id: NodeId(name.into()),
            name: name.into(),
            release: Release {
                text: "1".into(),
                serial: 1,
            },
            platform: "p".into(),
            fingerprints: items
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect::<BTreeMap<_, _>>(),
            host: HostMark {
                boot_id: "b".into(),
                lock_dev: 1,
                lock_ino: 1,
                pid: 1,
                process_started: 1,
            },
            proof: "x".into(),
            seen_by: None,
            state,
            created_at,
            ended_at: None,
            ended_why: None,
            last_beat_at: None,
            cleaned_at: None,
            drain_deadline: None,
        }
    }

    /// [5.2b3] Each node is shown with its differences from the active node
    /// that has been a member longest: an item that must be equal and an item
    /// that is only shown. That node itself, and an ended one, have none.
    #[test]
    fn each_node_is_shown_with_its_differences_from_the_oldest_active_node() {
        let rows = vec![
            (
                member(
                    "old",
                    1,
                    MemberState::Active,
                    &[("data_dir", "a"), ("shown.tools", "t")],
                ),
                None,
            ),
            (
                member(
                    "new",
                    2,
                    MemberState::Active,
                    &[("data_dir", "a"), ("shown.tools", "u")],
                ),
                None,
            ),
            (
                member(
                    "odd",
                    3,
                    MemberState::Joining,
                    &[("data_dir", "b"), ("shown.tools", "t")],
                ),
                None,
            ),
            (
                member("gone", 4, MemberState::Gone, &[("data_dir", "c")]),
                None,
            ),
        ];
        let nodes = listed(rows, 10, None);
        let of = |name: &str| nodes.iter().find(|node| node.name == name).unwrap();
        assert!(of("old").differences.is_empty());
        assert_eq!(
            of("new").differences,
            vec![NodeDifference {
                item: "shown.tools".into(),
                enforced: false
            }]
        );
        assert_eq!(
            of("odd").differences,
            vec![NodeDifference {
                item: "data_dir".into(),
                enforced: true
            }]
        );
        assert!(of("gone").differences.is_empty());
    }
}
