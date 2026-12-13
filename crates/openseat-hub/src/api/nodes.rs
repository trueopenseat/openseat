//! The nodes of the cluster (stage 5, piece 5.2a2): `GET /admin/nodes`.
//! Administrators only, with a token that has the `admin` scope. An
//! installation with one node lists that node.

use super::{ApiResult, Caller, Json, ok};
use crate::shared::{Published, PublishedStorage};
use crate::state::App;
use axum::extract::{Path, State};
use axum::response::Response;
use openseat_store::model::{Beat, EndedWhy, Member, MemberState, Millis};
use openseat_store::repo::MemberRepo;
use openseat_types::api::Timestamp;
use openseat_types::api::nodes::{
    Confirmation, ConfirmationSpace, DrainRequest, NodeDifference, NodeEnded, NodeLikeness,
    NodeState, NodeStatus, NodeStorage, NodesResponse, UnavailableVersion,
};
use openseat_types::error::{Error, ErrorCode};
use openseat_types::id::VersionId;
use std::collections::BTreeMap;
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
    listed_with(rows, now, this, &BTreeMap::new())
}

/// [`listed`], with what is known of the versions the nodes publish as
/// ones they cannot start (DB-38): a version not in `versions` is listed
/// by its id alone.
pub fn listed_with(
    rows: Vec<(Member, Option<Beat>)>,
    now: Millis,
    this: Option<&str>,
    versions: &BTreeMap<VersionId, UnavailableVersion>,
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
            // What the node published of its instances (piece 5.2c2).
            // A count is shown only from a heartbeat that is fresh, and
            // from a node that says what it can start, which one that
            // publishes spaces does (C144 L1): a value that is old, or of
            // a release that publishes none, is no count of 0.
            let instances = beat
                .as_ref()
                .filter(|beat| {
                    now.saturating_sub(beat.beat_at)
                        <= Millis::try_from(
                            (crate::membership::BEAT_EVERY * crate::shared::PUBLISHED_FOR_BEATS)
                                .as_millis(),
                        )
                        .unwrap_or(0)
                })
                .and_then(|beat| beat.published.as_deref())
                .filter(|text| Published::publishes_spaces(text))
                .map(|text| {
                    Published::read(Some(text))
                        .spaces
                        .iter()
                        .flat_map(|space| space.versions.iter())
                        .fold(0_u32, |sum, (_, count)| sum.saturating_add(*count))
                });
            // How the node's likeness to the cluster stands (C136(2)).
            let likeness = if member.state.is_ended() {
                None
            } else if reference
                .as_ref()
                .is_some_and(|reference| reference.id == member.id)
            {
                Some(NodeLikeness::Reference)
            } else if member.fingerprints.is_empty() {
                Some(NodeLikeness::NotRecorded)
            } else if reference.is_none() {
                Some(NodeLikeness::NoReference)
            } else {
                Some(NodeLikeness::Compared)
            };
            let differences = match (&reference, likeness) {
                (Some(reference), Some(NodeLikeness::Compared)) => {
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
            (member, beat, published, likeness, differences, instances)
        })
        .map(
            |(member, beat, published, likeness, differences, instances)| NodeStatus {
                likeness,
                drained_at: member
                    .drained_at
                    .filter(|_| member.state == MemberState::Draining)
                    .map(Timestamp::from_millis),
                unavailable_versions: if member.state.is_ended() {
                    Vec::new()
                } else {
                    published
                        .unavailable
                        .iter()
                        .map(|id| {
                            versions.get(id).cloned().unwrap_or(UnavailableVersion {
                                version_id: *id,
                                space: None,
                                number: None,
                                not_understood: None,
                            })
                        })
                        .collect()
                },
                differences,
                instances,
                drain_deadline: member
                    .drain_deadline
                    .filter(|_| member.state == MemberState::Draining)
                    .map(Timestamp::from_millis),
                empty: published
                    .empty
                    .filter(|_| member.state == MemberState::Draining),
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
            },
        )
        .collect()
}

/// `GET /admin/nodes`.
pub async fn list(State(app): State<Arc<App>>, caller: Caller) -> ApiResult<Response> {
    caller.require_admin()?;
    let rows = app.store.members().await?;
    let now = app.store.database_now().await?;
    let this = app.holding.member().map(|member| member.id());
    let versions = unavailable_of(&app, &rows).await;
    let nodes = listed_with(rows, now, this.as_ref().map(|id| id.as_str()), &versions);
    Ok(ok(&NodesResponse { nodes }))
}

/// The versions the members publish as ones they cannot start, with the
/// space and number each has and whether this release cannot read it
/// (DB-38). A version that cannot be read is left out: it is listed by
/// its id.
async fn unavailable_of(
    app: &App,
    rows: &[(Member, Option<Beat>)],
) -> BTreeMap<VersionId, UnavailableVersion> {
    use openseat_store::repo::{DeploymentRepo, SpaceRepo};
    let mut ids: Vec<VersionId> = Vec::new();
    for (member, beat) in rows {
        if member.state.is_ended() {
            continue;
        }
        let published = Published::read(beat.as_ref().and_then(|beat| beat.published.as_deref()));
        for id in published.unavailable {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
    }
    let mut found = BTreeMap::new();
    for id in ids {
        let Ok(Some(version)) = app.store.version(id).await else {
            continue;
        };
        let space = match app.store.space(version.space_id).await {
            Ok(Some(space)) => Some(space.name.to_string()),
            _ => None,
        };
        found.insert(
            id,
            UnavailableVersion {
                version_id: id,
                space,
                number: u32::try_from(version.number).ok(),
                not_understood: version.not_understood.map(str::to_owned),
            },
        );
    }
    found
}

fn only_active(name: &str) -> Error {
    Error::new(
        ErrorCode::NodeNotDrainable,
        format!(
            "The node `{name}` is the only active node: draining it would leave nothing \
             to serve. Start another node and wait until `openseat admin nodes` shows it \
             as active, then drain this one."
        ),
    )
}

fn not_active(name: &str) -> Error {
    Error::new(
        ErrorCode::NodeNotDrainable,
        format!(
            "The node `{name}` is not active: only an active node drains. Wait \
             until `openseat admin nodes` shows it as active."
        ),
    )
}

fn changed_since(name: &str) -> Error {
    Error::new(
        ErrorCode::ReviewObjectChanged,
        format!(
            "The node {} changed after this review was prepared, so the review makes nothing \
             of what it shows. Prepare the change again.",
            super::reviews::visible(name)
        ),
    )
}

/// What a drain of a node looks at before it writes (§7): the member of
/// that name that is not ended, and how many other members are active.
pub struct Drainable {
    pub member: Member,
    pub others_active: usize,
}

/// The guards of a drain that need no write, as the route applies them
/// and as a review of a drain applies them when it is prepared (DB-38):
/// an installation on SQLite, a name that is no member and a name whose
/// last start ended are refused as the route refuses them
/// (`node.not_drainable`, `request.not_found`), and so is the last active
/// member. A node that drains is returned as it stands.
pub async fn check_drainable(app: &App, name: &str) -> ApiResult<Drainable> {
    if app.store.kind() == openseat_store::DatabaseKind::Sqlite {
        return Err(Error::new(
            ErrorCode::NodeNotDrainable,
            "An installation on SQLite has one node and no cluster: there is nothing to drain \
             to. Stop the Hub instead.",
        )
        .into());
    }
    let rows = app.store.members_named(name).await?;
    let Some((member, _)) = rows.iter().find(|(member, _)| !member.state.is_ended()) else {
        return if rows.is_empty() {
            Err(super::not_found(&format!("node `{name}`")))
        } else {
            Err(Error::new(
                ErrorCode::NodeNotDrainable,
                format!(
                    "The node `{name}` has no member that is running: its last start ended. \
                     Start it, and drain it then."
                ),
            )
            .into())
        };
    };
    // Only an active member drains; one that drains answers as it stands.
    if !matches!(member.state, MemberState::Active | MemberState::Draining) {
        return Err(not_active(name).into());
    }
    let others_active = app
        .store
        .members()
        .await?
        .iter()
        .filter(|(other, _)| other.id != member.id && other.state == MemberState::Active)
        .count();
    // The last active member is not drained: nothing would serve (piece
    // 5.2e1).
    if member.state != MemberState::Draining && others_active == 0 {
        return Err(only_active(name).into());
    }
    Ok(Drainable {
        member: member.clone(),
        others_active,
    })
}

/// `POST /admin/nodes/{name}/drain` (piece 5.2e1, §7): the member of that
/// name that is not ended goes from `active` to `draining`, with the
/// deadline `body.deadline` after now by the database's clock. The node
/// sees it at its next heartbeat. A member that drains already is
/// answered as it stands: its deadline is not changed, and a drain is not
/// undone (C109).
pub async fn drain(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    Json(body): Json<DrainRequest>,
) -> ApiResult<Response> {
    caller.require_admin()?;
    let node = drain_node(&app, &name, body.deadline, None).await?;
    Ok(ok(&node))
}

/// The drain itself, which the route and the review of a drain (DB-38)
/// both make: the guards of [`check_drainable`], the write, and the
/// member as it stands after.
pub async fn drain_node(
    app: &App,
    name: &str,
    deadline: Option<openseat_types::units::Duration>,
    expect: Option<&openseat_store::model::NodeId>,
) -> ApiResult<NodeStatus> {
    let Drainable { member, .. } = check_drainable(app, name).await?;
    let id = member.id.clone();
    // A review drains the start of the node it noted, and only while that
    // start is still active: another start, or a drain that came first, is
    // a change since (DB-38).
    if let Some(expected) = expect
        && (*expected != id || member.state != MemberState::Active)
    {
        return Err(changed_since(name).into());
    }
    if member.state != MemberState::Draining {
        let now = app.store.database_now().await?;
        let deadline = deadline.map(|after| {
            now.saturating_add(Millis::try_from(after.as_std().as_millis()).unwrap_or(Millis::MAX))
        });
        if !app.store.drain_member(&id, deadline).await? {
            // Not `active`, or it ended or began draining meanwhile.
            let now = app.store.member(&id).await?;
            if now
                .as_ref()
                .is_some_and(|member| member.state == MemberState::Active)
            {
                // The database refused it: another drain came first, and
                // this node is the last that is active now.
                return Err(only_active(name).into());
            }
            if now.is_none_or(|member| member.state != MemberState::Draining) {
                return Err(not_active(name).into());
            }
            // Drained by another between the check and the write: a review
            // did not make the drain it shows (its deadline).
            if expect.is_some() {
                return Err(changed_since(name).into());
            }
        } else {
            let _ = crate::membership::record_node_event(
                &app.store,
                "node.draining",
                id.as_str(),
                name,
            )
            .await;
        }
    }
    let rows = app.store.members().await?;
    let now = app.store.database_now().await?;
    let this = app.holding.member().map(|member| member.id());
    let versions = unavailable_of(app, &rows).await;
    listed_with(rows, now, this.as_ref().map(|id| id.as_str()), &versions)
        .into_iter()
        .find(|node| node.id == id.as_str())
        .ok_or_else(|| super::not_found(&format!("node `{name}`")))
}

/// The spaces that have data and set no `capacity.nodes` (C98).
async fn unset_with_data(app: &App) -> ApiResult<Vec<ConfirmationSpace>> {
    use openseat_store::model::SpaceKind;
    use openseat_store::repo::SpaceRepo;
    let mut found = Vec::new();
    for space in app.store.list_spaces().await? {
        if space.kind != SpaceKind::Service || space.settings.capacity.nodes.is_some() {
            continue;
        }
        // A space whose data cannot be looked at is listed: the
        // administrator is told more rather than less.
        let empty = app
            .backends
            .space_data_empty(space.id)
            .await
            .unwrap_or(false);
        if !empty {
            found.push(ConfirmationSpace {
                name: space.name.to_string(),
                backend: space.backend.clone(),
            });
        }
    }
    found.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(found)
}

async fn confirmation_of(app: &App) -> ApiResult<Response> {
    let confirmed_at = app.store.confirmation().await?.map(Timestamp::from_millis);
    let spaces = if confirmed_at.is_some() {
        Vec::new()
    } else {
        unset_with_data(app).await?
    };
    Ok(ok(&Confirmation {
        confirmed_at,
        spaces,
    }))
}

/// `GET /admin/nodes/confirmation`.
pub async fn confirmation(State(app): State<Arc<App>>, caller: Caller) -> ApiResult<Response> {
    caller.require_admin()?;
    confirmation_of(&app).await
}

/// `POST /admin/nodes/confirmation`: records it, once.
pub async fn confirm(State(app): State<Arc<App>>, caller: Caller) -> ApiResult<Response> {
    caller.require_admin()?;
    if app.store.confirm_several_nodes(caller.user_id()).await? {
        let _ = crate::membership::record_node_event(
            &app.store,
            "node.confirmed",
            "",
            &caller.user_id().to_string(),
        )
        .await;
    }
    confirmation_of(&app).await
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
            drained_at: None,
        }
    }

    /// [C144 L1] The count of instances comes from a fresh heartbeat of a
    /// node that publishes what it runs; it is absent for an old one and
    /// for one of a release that publishes none, and 0 only when the node
    /// says it runs nothing.
    #[test]
    fn the_count_of_instances_is_shown_only_from_a_fresh_beat_that_publishes_spaces() {
        let beat = |at: Millis, text: Option<&str>| {
            Some(Beat {
                node_id: NodeId("n".into()),
                beat_at: at,
                published: text.map(str::to_owned),
            })
        };
        let version = openseat_types::id::VersionId::new();
        let space = openseat_types::id::SpaceId::new();
        let two = serde_json::json!({
            "can_start": true,
            "spaces": [{"space": space, "versions": [[version, 2]], "free_slots": 0}],
        })
        .to_string();
        let none = r#"{"can_start":true}"#;
        let before = r#"{"storage":"answers"}"#;
        let now = 1_000_000;
        let rows = vec![
            (
                member("fresh", 1, MemberState::Active, &[]),
                beat(now - 1_000, Some(&two)),
            ),
            (
                member("idle", 2, MemberState::Active, &[]),
                beat(now - 1_000, Some(none)),
            ),
            (
                member("old", 3, MemberState::Active, &[]),
                beat(now - 600_000, Some(&two)),
            ),
            (
                member("early", 4, MemberState::Active, &[]),
                beat(now - 1_000, Some(before)),
            ),
            (
                member("nothing", 5, MemberState::Active, &[]),
                beat(now - 1_000, None),
            ),
        ];
        let nodes = listed(rows, now, None);
        let of = |name: &str| {
            nodes
                .iter()
                .find(|node| node.name == name)
                .unwrap()
                .instances
        };
        assert_eq!(of("fresh"), Some(2));
        assert_eq!(of("idle"), Some(0));
        assert_eq!(of("old"), None);
        assert_eq!(of("early"), None);
        assert_eq!(of("nothing"), None);
    }

    /// [5.2b3, C136(2)] Each node is shown with its differences from the
    /// active node that has been a member longest among those that record
    /// fingerprints: an item that must be equal and an item that is only
    /// shown. A node of a release before the piece records none and is
    /// said not to be compared. The reference itself, and an ended
    /// member, have no differences.
    #[test]
    fn each_node_is_shown_with_its_differences_from_the_oldest_active_node() {
        let rows = vec![
            // Older than the reference, and of a release before the piece.
            (member("earlier", 0, MemberState::Active, &[]), None),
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
        assert_eq!(of("earlier").likeness, Some(NodeLikeness::NotRecorded));
        assert!(of("earlier").differences.is_empty());
        assert_eq!(of("old").likeness, Some(NodeLikeness::Reference));
        assert!(of("old").differences.is_empty());
        assert_eq!(of("new").likeness, Some(NodeLikeness::Compared));
        assert_eq!(
            of("new").differences,
            vec![NodeDifference {
                item: "shown.tools".into(),
                enforced: false
            }]
        );
        assert_eq!(of("odd").likeness, Some(NodeLikeness::Compared));
        assert_eq!(
            of("odd").differences,
            vec![NodeDifference {
                item: "data_dir".into(),
                enforced: true
            }]
        );
        assert_eq!(of("gone").likeness, None);
        assert!(of("gone").differences.is_empty());
    }

    /// [C136(2)] Where no member records fingerprints, nothing can be
    /// compared, and every node that is not ended says so.
    #[test]
    fn a_cluster_whose_members_record_nothing_is_not_compared() {
        let rows = vec![
            (member("one", 1, MemberState::Active, &[]), None),
            (member("two", 2, MemberState::Active, &[]), None),
            (
                member("three", 3, MemberState::Joining, &[("data_dir", "c")]),
                None,
            ),
        ];
        let nodes = listed(rows, 10, None);
        let of = |name: &str| nodes.iter().find(|node| node.name == name).unwrap();
        assert_eq!(of("one").likeness, Some(NodeLikeness::NotRecorded));
        assert_eq!(of("two").likeness, Some(NodeLikeness::NotRecorded));
        assert_eq!(of("three").likeness, Some(NodeLikeness::NoReference));
        for node in &nodes {
            assert!(node.differences.is_empty(), "{}", node.name);
        }
    }
}
