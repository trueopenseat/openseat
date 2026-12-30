//! The `Placement` port over the store (stage 5, piece 5.2c1): where the
//! dispatcher asks for the places of the instances of this node. Every
//! call is about the member this process is now, written through the
//! handle that follows it; a refusal of the store is the dispatcher's
//! refusal.
//!
//! A Hub that is alone on a SQLite database sets none, and its dispatcher
//! decides alone ([`placement_for`] answers `None`).

use crate::membership::BEAT_EVERY;
use crate::shared::{PUBLISHED_FOR_BEATS, Published};
use openseat_dispatch::{Dispatcher, Noted};
use openseat_store::model::{MemberState, Millis};
use openseat_store::repo::{MemberRepo, PlacementRepo, SpaceRepo, StoreError};
use openseat_store::{DatabaseKind, HubStore, model::PlaceClaim};
use openseat_types::error::Result;
use openseat_types::id::{NodeId, SpaceId, UserId, VersionId};
use openseat_types::ports::{
    ClaimReason, Claimed, Dropped, PlaceLimits, Placement, PortFuture, Restamped, RunningPlaces,
    Unseen,
};
use std::sync::Arc;
use std::time::Duration;

/// The member this process is now: a new one after a rejoin.
pub type NodeOf = Arc<dyn Fn() -> NodeId + Send + Sync>;

/// The places of this node, kept in the store's tables.
pub struct StorePlacement {
    store: HubStore,
    node: NodeOf,
}

/// The `Placement` of a Hub on a database of a cluster, and `None` on
/// SQLite, where the Hub is alone (C126(7)).
pub fn placement_for(
    kind: DatabaseKind,
    store: HubStore,
    node: NodeOf,
) -> Option<Arc<dyn Placement>> {
    (kind != DatabaseKind::Sqlite).then(|| Arc::new(StorePlacement { store, node }) as _)
}

impl StorePlacement {
    /// For the tests of other modules: over any store.
    pub fn new(store: HubStore, node: NodeOf) -> Self {
        Self { store, node }
    }
}

#[allow(clippy::too_many_arguments)]
impl Placement for StorePlacement {
    fn name_of<'a>(&'a self, node: NodeId) -> PortFuture<'a, Result<Option<String>>> {
        Box::pin(async move { Ok(self.store.member(&node).await?.map(|member| member.name)) })
    }

    fn claim<'a>(
        &'a self,
        space: SpaceId,
        version: VersionId,
        wanted: i64,
        limits: PlaceLimits,
        reason: ClaimReason,
        user: Option<UserId>,
    ) -> PortFuture<'a, Result<Claimed>> {
        self.claim_after(space, version, wanted, limits, reason, user, 0)
    }

    fn claim_after<'a>(
        &'a self,
        space: SpaceId,
        version: VersionId,
        wanted: i64,
        limits: PlaceLimits,
        reason: ClaimReason,
        user: Option<UserId>,
        short_for_ms: u64,
    ) -> PortFuture<'a, Result<Claimed>> {
        Box::pin(async move {
            // Read again right before the claim, which the store grants
            // for any space: this release starts nothing of a space no
            // account owns.
            if let Some(row) = self.store.space(space).await?
                && !openseat_deploy::owner_runs_here(&row.owner)
            {
                return Err(StoreError::SpaceElsewhere.into());
            }
            let claim = PlaceClaim {
                node: (self.node)(),
                space,
                version,
                wanted,
                limits,
                reason,
                user,
                short_for_ms,
            };
            Ok(self.store.claim_place(&claim).await?)
        })
    }

    fn give_back<'a>(
        &'a self,
        space: SpaceId,
        version: VersionId,
        wanted: i64,
        user: Option<UserId>,
    ) -> PortFuture<'a, Result<()>> {
        Box::pin(async move {
            let node = (self.node)();
            Ok(self
                .store
                .release_place(&node, space, version, wanted, user)
                .await?)
        })
    }

    fn shrink<'a>(
        &'a self,
        space: SpaceId,
        version: VersionId,
        wanted: i64,
        min: u32,
        user: Option<UserId>,
    ) -> PortFuture<'a, Result<bool>> {
        Box::pin(async move {
            let node = (self.node)();
            Ok(self
                .store
                .shrink_place(&node, space, version, wanted, min, user)
                .await?)
        })
    }

    fn restamp<'a>(
        &'a self,
        space: SpaceId,
        version: VersionId,
        from: i64,
        to: i64,
        max: u32,
    ) -> PortFuture<'a, Result<Restamped>> {
        Box::pin(async move {
            let node = (self.node)();
            Ok(self
                .store
                .restamp_place(&node, space, version, from, to, max)
                .await?)
        })
    }

    fn declare<'a>(&'a self, space: SpaceId, wanted: i64, min: u32) -> PortFuture<'a, Result<()>> {
        Box::pin(async move {
            self.store.declare_place(space, wanted, min).await?;
            Ok(())
        })
    }

    fn compare<'a>(
        &'a self,
        running: &'a [RunningPlaces],
        unseen: &'a Unseen,
    ) -> PortFuture<'a, Result<Vec<Dropped>>> {
        Box::pin(async move {
            let node = (self.node)();
            Ok(self.store.set_own_entries(&node, running, unseen).await?)
        })
    }
}

/// How often the poll for spaces below their minimum looks (C126).
pub const POLL_EVERY: Duration = Duration::from_secs(5);

/// How often the node's places are compared with what it runs.
pub const COMPARE_EVERY: Duration = Duration::from_secs(60);

/// What the poll does for a space the store says is below its minimum:
/// the dispatcher notes it, and a node that has no spec of the space, or
/// one built from another number, gets the spec again from the deployer.
pub type Respec = Arc<dyn Fn(SpaceId) + Send + Sync>;

/// One look at the spaces below their minimum.
///
/// The `poll` function of the deploy crate's `environment_trees` test
/// copies this loop and the stale callback in `startup.rs`; change them
/// together.
pub async fn poll_once(dispatcher: &Dispatcher, store: &HubStore, respec: &Respec) {
    let below = match store.below_minimum().await {
        Ok(below) => below,
        Err(e) => {
            tracing::debug!("the spaces below their minimum cannot be read now: {e}");
            return;
        }
    };
    let still_short: Vec<SpaceId> = below.iter().map(|space| space.space).collect();
    dispatcher.minimum_met_except(&still_short);
    for space in below {
        match dispatcher.below_minimum(space.space, space.wanted, space.missing) {
            Noted::Waits => {}
            Noted::NoSpec | Noted::Stale => respec(space.space),
        }
    }
}

/// One comparison of the node's places with what it runs: what runs
/// without a place and finds none is stopped, newest first, and
/// `space.over_limit` says so.
pub async fn compare_once(dispatcher: &Dispatcher) {
    match dispatcher.compare_places().await {
        Ok(report) => {
            if !report.stopped.is_empty() {
                tracing::warn!(
                    stopped = report.stopped.len(),
                    "instances without a place were stopped"
                );
            }
        }
        Err(e) => tracing::debug!("the places cannot be compared now: {}", e.message),
    }
}

/// Whether this member keeps its instances of a space after a rejoin
/// (C75, C95, piece 5.2d3), from what the store says. The holder row
/// decides: this member holds it, keep; another does, stop. With no holder
/// the space's own `nodes` setting in the database decides (this node's
/// spec may be old): `"one"` stops, `"any"` keeps, and where the space says
/// nothing of its own the node's spec decides. Whatever cannot be read
/// stops: a node does not guess.
pub fn keeps_after_rejoin<E, F>(
    holder: std::result::Result<Option<openseat_store::model::NodeId>, E>,
    own: impl FnOnce() -> std::result::Result<Option<openseat_types::settings::Nodes>, F>,
    spec_says_one: bool,
    me: &openseat_store::model::NodeId,
) -> bool {
    use openseat_types::settings::Nodes;
    match holder {
        Ok(Some(holder)) => holder == *me,
        Ok(None) => match own() {
            Ok(Some(Nodes::One)) => false,
            Ok(Some(_)) => true,
            Ok(None) => !spec_says_one,
            Err(_) => false,
        },
        Err(_) => false,
    }
}

/// Waits until `left` says none, up to `limit`. `Err(how many)` when some
/// are still there then.
pub async fn wait_until_gone(
    limit: Duration,
    mut left: impl FnMut() -> usize,
) -> std::result::Result<(), usize> {
    let started = std::time::Instant::now();
    loop {
        let now = left();
        if now == 0 {
            return Ok(());
        }
        if started.elapsed() >= limit {
            return Err(now);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Stops, at once with no grace and without draining, the instances this
/// node runs of a space that this member does not keep (see
/// [`keeps_after_rejoin`]), and waits until they are retired (C75, C95,
/// piece 5.2d3). A node that was declared gone and woke may run what
/// another node took over; it must stop it before it is active, and before
/// the comparison of places, which would claim a space that nobody holds.
/// An instance counts until it is retired, one that crashed included.
/// Answers `Err(how many)` when instances are still there after the limit.
pub async fn stop_held_elsewhere(
    dispatcher: &Dispatcher,
    store: &HubStore,
    me: &openseat_store::model::NodeId,
) -> std::result::Result<(), usize> {
    stop_held_elsewhere_within(dispatcher, store, me, STOP_WAIT).await
}

/// [`stop_held_elsewhere`] with the time it waits.
pub async fn stop_held_elsewhere_within(
    dispatcher: &Dispatcher,
    store: &HubStore,
    me: &openseat_store::model::NodeId,
    limit: Duration,
) -> std::result::Result<(), usize> {
    let mut keeps: std::collections::BTreeMap<SpaceId, bool> = std::collections::BTreeMap::new();
    let mut stopping = Vec::new();
    for (space, instance, one) in dispatcher.live_instances_with_nodes() {
        let keep = match keeps.get(&space) {
            Some(keep) => *keep,
            None => {
                let holder = store.holder_of(space).await;
                if let Err(e) = &holder {
                    tracing::warn!(%space, "the holder of the space cannot be read now: {e}");
                }
                let own = match &holder {
                    Ok(None) => Some(store.own_nodes_of(space).await),
                    _ => None,
                };
                let keep = keeps_after_rejoin(
                    holder,
                    || own.unwrap_or(Ok::<_, openseat_store::StoreError>(None)),
                    one,
                    me,
                );
                keeps.insert(space, keep);
                keep
            }
        };
        if !keep {
            dispatcher.stop_instance_now(space, &instance);
            stopping.push((space, instance));
        }
    }
    if stopping.is_empty() {
        return Ok(());
    }
    tracing::warn!(
        stopped = stopping.len(),
        "instances of spaces this member does not keep were stopped"
    );
    wait_until_gone(limit, || {
        stopping
            .iter()
            .filter(|(space, instance)| dispatcher.instance_present(*space, instance))
            .count()
    })
    .await
}

/// How often [`take_back_spaces`] asks, and how long it waits in between.
const TAKE_BACK_TRIES: u32 = 6;
const TAKE_BACK_AGAIN: Duration = Duration::from_secs(2);

/// Makes `me` the holder of the spaces that `rows`, earlier members of
/// this node which are gone, still hold (C92, C100): those whose last
/// heartbeat is less than `within` old. How many were taken back.
///
/// It is asked twice at a start and at a rejoin. First with the run grace,
/// before it is judged what the node may keep: an instance's deadline is
/// the earlier member's last heartbeat plus the grace (C75), so what is
/// taken back then can be kept. Then with the whole wait, once everything
/// else is over: the deadline of those spaces' instances has passed, none
/// of them is kept, and the space need not wait for its freeing.
pub async fn take_back_spaces(
    store: &HubStore,
    rows: &[openseat_store::model::NodeId],
    me: &openseat_store::model::NodeId,
    within: Duration,
) -> openseat_store::StoreResult<usize> {
    let mut taken = 0;
    for from in rows.iter().filter(|row| *row != me) {
        let mut tries = 0;
        let spaces = loop {
            match store.take_back_spaces(from, me, within).await {
                Ok(spaces) => break spaces,
                Err(e) if tries + 1 >= TAKE_BACK_TRIES => return Err(e),
                Err(_) => tokio::time::sleep(TAKE_BACK_AGAIN).await,
            }
            tries += 1;
        };
        if !spaces.is_empty() {
            tracing::info!(
                spaces = spaces.len(),
                "the spaces that the earlier member `{from}` of this node held were taken back"
            );
        }
        taken += spaces.len();
    }
    Ok(taken)
}

/// The spaces in which a member had a place, or that it held, when it
/// began to work: those its succession gave it, or that it took back from
/// a member that is gone ([`take_back_spaces`]). Read at a start before
/// anything of it can claim a place or take a run.
///
/// This tells an ordinary restart from a start after the spaces were
/// freed. The janitor frees a space only of a member that is cleaned, a
/// member that is cleaned has no entry left and is never succeeded, and a
/// succession moves the entries and the held spaces in its own
/// transaction. Taking back finds only what is not freed. So a space that
/// is not here was not this node's any more, or its instances' deadline
/// has passed.
pub struct HadPlaces {
    member: openseat_store::model::NodeId,
    spaces: std::collections::HashSet<SpaceId>,
}

impl HadPlaces {
    /// Reads them for `member`.
    pub async fn read(
        store: &HubStore,
        member: openseat_store::model::NodeId,
    ) -> openseat_store::StoreResult<Self> {
        let mut spaces: std::collections::HashSet<SpaceId> =
            store.spaces_held_by(&member).await?.into_iter().collect();
        let entries = store.entries_all().await?;
        spaces.extend(
            entries
                .into_iter()
                .filter(|entry| entry.owner == member && entry.count > 0)
                .map(|entry| entry.space),
        );
        Ok(Self { member, spaces })
    }

    /// Whether `now`, the member this process is, had `space`. A process
    /// that rejoined meanwhile is another member, which had none.
    pub fn had(&self, now: &openseat_store::model::NodeId, space: SpaceId) -> bool {
        self.member == *now && self.spaces.contains(&space)
    }
}

/// Stops, at once with no grace, the instances among `adopted` of a space
/// on one node that this member did not have when it began (see
/// [`HadPlaces`]), and waits until they are retired: the rule of a rejoin
/// (C75, C95, [`stop_held_elsewhere`]) at a start. No place may be claimed
/// meanwhile ([`Dispatcher::pause_claims`]).
///
/// The space's own `nodes` setting decides, and where it says nothing the
/// specification, which was built at this start. An error when a setting
/// cannot be read, and then nothing was stopped: a node that restarts does
/// not end what it may keep because the database did not answer once. An
/// error too when instances are still there after 30 seconds.
pub async fn stop_adopted_not_had(
    dispatcher: &Dispatcher,
    store: &HubStore,
    had: &HadPlaces,
    now: &openseat_store::model::NodeId,
    adopted: &std::collections::HashSet<openseat_types::id::InstanceId>,
) -> std::result::Result<(), String> {
    use openseat_types::settings::Nodes;
    let mut on_one: std::collections::BTreeMap<SpaceId, bool> = std::collections::BTreeMap::new();
    let mut stopping = Vec::new();
    for (space, instance, spec_says_one) in dispatcher.live_instances_with_nodes() {
        if !adopted.contains(&instance) || had.had(now, space) {
            continue;
        }
        let one = match on_one.get(&space) {
            Some(one) => *one,
            None => {
                let own = store.own_nodes_of(space).await.map_err(|e| {
                    format!("whether the space {space} is kept on one node cannot be read: {e}")
                })?;
                let one = own.map_or(spec_says_one, |nodes| nodes == Nodes::One);
                on_one.insert(space, one);
                one
            }
        };
        if one {
            stopping.push((space, instance));
        }
    }
    if stopping.is_empty() {
        return Ok(());
    }
    for (space, instance) in &stopping {
        dispatcher.stop_instance_now(*space, instance);
    }
    tracing::warn!(
        stopped = stopping.len(),
        "instances of spaces on one node that this node does not hold any more were stopped"
    );
    wait_until_gone(STOP_WAIT, || {
        stopping
            .iter()
            .filter(|(space, instance)| dispatcher.instance_present(*space, instance))
            .count()
    })
    .await
    .map_err(|left| {
        format!("{left} instances of spaces another member may hold are not stopped yet")
    })
}

/// How long a rejoin, and a start, waits for the instances it stopped to be
/// retired.
const STOP_WAIT: Duration = Duration::from_secs(30);

/// One look at the free slots the nodes publish for the spaces this node
/// has instances of (stage 5, piece 5.2c2): where they sum to less than
/// the space's `spare_slots`, the node may add one. What the nodes
/// publish is a few seconds old, so the cluster may briefly have an
/// instance more than needed; scaling down removes it. A value older
/// than three heartbeats is ignored, and so is a member that is not
/// `active`.
pub async fn spare_once(dispatcher: &Dispatcher, store: &HubStore, respec: &Respec) {
    let spaces = dispatcher.numbered_spaces();
    if spaces.is_empty() {
        return;
    }
    let rows = match store.members().await {
        Ok(rows) => rows,
        Err(e) => {
            tracing::debug!("the members cannot be read now: {e}");
            return;
        }
    };
    let now = match store.database_now().await {
        Ok(now) => now,
        Err(e) => {
            tracing::debug!("the database's time cannot be read now: {e}");
            return;
        }
    };
    let fresh = Millis::try_from((BEAT_EVERY * PUBLISHED_FOR_BEATS).as_millis()).unwrap_or(0);
    let published: Vec<Published> = rows
        .iter()
        .filter(|(member, beat)| {
            member.state == MemberState::Active
                && beat
                    .as_ref()
                    .is_some_and(|beat| now.saturating_sub(beat.beat_at) <= fresh)
        })
        .map(|(_, beat)| Published::read(beat.as_ref().and_then(|beat| beat.published.as_deref())))
        .collect();
    for (space, _) in spaces {
        let Some((wanted, spare)) = dispatcher.spare_of(space) else {
            continue;
        };
        if spare == 0 {
            continue;
        }
        let free = published
            .iter()
            .filter_map(|published| published.spaces.iter().find(|s| s.space == space))
            .map(|s| s.free_slots)
            .fold(0_u32, u32::saturating_add);
        if free < spare {
            match dispatcher.spare_wanted(space, wanted) {
                Noted::Waits => {}
                Noted::NoSpec | Noted::Stale => respec(space),
            }
        }
    }
}

/// Starts the task that polls for spaces below their minimum, looks at
/// the free slots the nodes publish, and compares the places. It ends
/// with the dispatcher.
pub fn start(dispatcher: Dispatcher, store: HubStore, respec: Respec) {
    tokio::spawn(async move {
        let mut compared = Duration::ZERO;
        loop {
            tokio::time::sleep(POLL_EVERY).await;
            if dispatcher.is_shut_down() {
                return;
            }
            poll_once(&dispatcher, &store, &respec).await;
            spare_once(&dispatcher, &store, &respec).await;
            compared += POLL_EVERY;
            if compared >= COMPARE_EVERY {
                compared = Duration::ZERO;
                compare_once(&dispatcher).await;
            }
        }
    });
}

#[cfg(test)]
mod rejoin_tests {
    use super::*;
    use openseat_store::model::NodeId;
    use openseat_types::settings::Nodes;

    fn me() -> NodeId {
        NodeId("me".to_owned())
    }

    fn read_ok(holder: Option<&str>) -> std::result::Result<Option<NodeId>, String> {
        Ok(holder.map(|h| NodeId(h.to_owned())))
    }

    #[test]
    fn another_member_s_space_is_not_kept_and_this_member_s_is() {
        let none = || Ok::<_, String>(None);
        assert!(!keeps_after_rejoin(
            read_ok(Some("other")),
            none,
            false,
            &me()
        ));
        assert!(keeps_after_rejoin(read_ok(Some("me")), none, true, &me()));
    }

    #[test]
    fn a_holder_that_cannot_be_read_is_not_kept() {
        let none = || Ok::<_, String>(None);
        assert!(!keeps_after_rejoin(
            Err("read".to_owned()),
            none,
            false,
            &me()
        ));
    }

    #[test]
    fn with_no_holder_the_database_decides_before_the_nodes_own_spec() {
        // The node's spec says any, the database says one: stopped.
        assert!(!keeps_after_rejoin(
            read_ok(None),
            || Ok::<_, String>(Some(Nodes::One)),
            false,
            &me()
        ));
        // The node's spec says one, the database says any: kept.
        assert!(keeps_after_rejoin(
            read_ok(None),
            || Ok::<_, String>(Some(Nodes::Any)),
            true,
            &me()
        ));
        // The space says nothing of its own: the spec decides.
        assert!(!keeps_after_rejoin(
            read_ok(None),
            || Ok::<_, String>(None),
            true,
            &me()
        ));
        assert!(keeps_after_rejoin(
            read_ok(None),
            || Ok::<_, String>(None),
            false,
            &me()
        ));
        // The setting cannot be read: stopped.
        assert!(!keeps_after_rejoin(
            read_ok(None),
            || Err::<Option<Nodes>, _>("read".to_owned()),
            false,
            &me()
        ));
    }

    #[tokio::test]
    async fn the_wait_ends_when_none_is_left_and_gives_the_count_at_the_limit() {
        assert_eq!(wait_until_gone(Duration::from_secs(1), || 0).await, Ok(()));
        let mut calls = 0;
        let done = wait_until_gone(Duration::from_secs(1), || {
            calls += 1;
            if calls > 2 { 0 } else { 3 }
        })
        .await;
        assert_eq!(done, Ok(()));
        assert_eq!(
            wait_until_gone(Duration::from_millis(120), || 2).await,
            Err(2)
        );
    }
}
