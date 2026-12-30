//! Places among the nodes of a cluster (stage 5, piece 5.2c1; C99,
//! C126): before an instance starts, the dispatcher asks a
//! [`Placement`] for a place, and gives it back when the instance ends.
//!
//! The dispatcher keeps no database code. The Hub of a cluster sets a
//! `Placement` with [`Dispatcher::place_with`]; with none set, as on a
//! database of one Hub, the dispatcher decides alone and nothing in this
//! file runs.
//!
//! Every call is made where the backend calls are made, outside a
//! space's lock, and under a time limit of the dispatcher's own clock. A
//! refusal of any kind, an error and an answer that does not come are
//! one thing here: a host without room. Nothing starts, nothing counts
//! as a crash, and what runs keeps serving.

use crate::api::{Dispatcher, WantedSpec};
use crate::instance::Role;
use crate::space::{Ctx, Effect, Shared, SpaceCore};
use openseat_types::api::instances::InstanceState;
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::id::{InstanceId, SpaceId, UserId, VersionId};
use openseat_types::ports::{
    ClaimReason, Claimed, PlaceLimits, Placement, Restamped, RunningPlaces,
};
use serde_json::json;
use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::OwnedRwLockReadGuard;

/// How long one call of the `Placement` may take.
const CALL_LIMIT: Duration = Duration::from_secs(5);
/// How long the comparison with what runs may take.
const COMPARE_LIMIT: Duration = Duration::from_secs(30);
/// After a start that got no place, no further start for demand is
/// tried for this long.
const PAUSE_MS: u64 = 2_000;
/// A claim that another node holds the space is believed for this long:
/// requests are answered with the holder's name meanwhile, and not asked
/// of the store each (C98).
const HELD_MS: u64 = 2_000;
/// Why a claim for an instance that runs was refused (C155, 52c1b-fix
/// L5, 52c2 L6): only a full space is over its limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Why {
    /// No room: the maximum is a promise of the cluster as a whole.
    Full,
    /// Another node holds the space (C75).
    Held,
    /// The user's own instance is on another node (C131(6)).
    User,
}

impl Why {
    /// What the refusal of a claim was for, if it was one.
    pub(crate) fn of(claimed: &Claimed) -> Option<Self> {
        match claimed {
            Claimed::Full => Some(Self::Full),
            Claimed::HeldBy(_) => Some(Self::Held),
            Claimed::UserElsewhere(_) => Some(Self::User),
            Claimed::Yes | Claimed::Stale { .. } => None,
        }
    }

    /// The cause an instance is stopped with.
    pub(crate) fn cause(self) -> &'static str {
        match self {
            Self::Full => "over_limit",
            Self::Held => "space_elsewhere",
            Self::User => "session_elsewhere",
        }
    }

    /// The event that says instances were stopped for it, with its code.
    fn event(self) -> (&'static str, ErrorCode) {
        match self {
            Self::Full => ("space.over_limit", ErrorCode::NodeAtCapacity),
            Self::Held => ("space.held_elsewhere", ErrorCode::NodeSpaceElsewhere),
            Self::User => ("space.user_elsewhere", ErrorCode::NodeSessionElsewhere),
        }
    }
}

/// Says that instances of `version` were stopped for `why`.
pub(crate) fn stopped_event(core: &SpaceCore, why: Why, ids: &[InstanceId], version: VersionId) {
    let (name, code) = why.event();
    core.event(
        name,
        Some(code),
        json!({
            "instances": ids.iter().map(InstanceId::as_str).collect::<Vec<_>>(),
            "version_id": version,
        }),
    );
}

/// A scaling down that was refused is not asked again before this, or
/// the idle timeout if that is longer (C126(8)).
const SHRINK_AGAIN_MS: u64 = 60_000;
/// A declaration of the minimum that failed is made again after this.
const DECLARE_AGAIN_MS: u64 = 10_000;
/// Places whose stamping anew got no answer are stamped again after this.
const RESTAMP_AGAIN_MS: u64 = 2_000;
/// The row of a user whose instance ended without its place being given
/// back, and whose deletion got no answer, is deleted again after this
/// (piece 5.2c2).
/// Before a node adds an instance for the minimum it waits this long for
/// each instance it has, and up to this long more at random (C126(5)).
const MINIMUM_WAIT_MS: u64 = 500;

/// The most the wait before a start for the minimum counts for the
/// instances a node has, in milliseconds: the spreading between nodes
/// needs no more, and a node that holds many must not miss the minute the
/// cluster has to reach its minimum (C131(4)).
const MINIMUM_WAIT_CAP_MS: u64 = 10_000;

/// The wait before a start for the minimum: half a second for each
/// instance of the space the node has, at most [`MINIMUM_WAIT_CAP_MS`],
/// and `random` more (C126(5), C131(4)).
fn minimum_wait_ms(has: u64, random: u64) -> u64 {
    has.saturating_mul(MINIMUM_WAIT_MS)
        .min(MINIMUM_WAIT_CAP_MS)
        .saturating_add(random)
}

/// Called when a claim was refused as stale, with the space and the
/// number its row has now: the Hub builds the space's spec again and
/// gives it to [`Dispatcher::set_spec`].
pub type StaleSpec = Arc<dyn Fn(SpaceId, i64) + Send + Sync>;

/// What [`Dispatcher::place_with`] sets.
pub(crate) struct Placed {
    pub placement: Arc<dyn Placement>,
    pub stale: StaleSpec,
}

/// The place of one instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Place {
    /// It has none: no `Placement` is set, or it was adopted as an
    /// instance of an earlier spec, or its place was given up.
    None,
    /// A claim for it is under way, or its place is being asked for
    /// again after a scaling down that was answered (C143, L4): nobody
    /// else asks for a place for it meanwhile.
    Asked,
    /// It holds a place, claimed for this `wanted` number.
    Held(i64),
}

/// What [`Dispatcher::below_minimum`] answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Noted {
    /// This node has no spec of the space: it gets one from the deployer
    /// first (C126(6)).
    NoSpec,
    /// This node's spec was built from another number: it builds the
    /// spec again first.
    Stale,
    /// The node will ask for a place, after its wait.
    Waits,
}

/// What [`Dispatcher::compare_places`] found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlacesCompared {
    /// Instances that ran without a place and got one.
    pub claimed: Vec<InstanceId>,
    /// Instances that ran without a place, got none and are stopped.
    pub stopped: Vec<InstanceId>,
}

/// A space is below its minimum: when this node asks for a place.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Short {
    pub wanted: i64,
    pub due: u64,
    /// What the place is asked for.
    pub reason: ClaimReason,
}

/// How long the poll for the minimum may be silent about a space before
/// the space is taken as not below it for a while: more than two polls,
/// which are 5 seconds apart. The node's own view of how long the space
/// has been short starts again after it (C166).
const SHORT_GAP_MS: u64 = 12_000;

/// This is the node's own count, from the first poll of its own that found
/// the space short: it can start later than the cluster's real time of
/// the space falling short (a node that has just started, or whose polls
/// were late), and so it only delays a claim a little more (C166).
///
/// Since when the poll has told this node, without a break longer than
/// [`SHORT_GAP_MS`], that a space is below its minimum for the number
/// `wanted`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ShortSeen {
    pub wanted: i64,
    pub since: u64,
    pub last: u64,
}

impl ShortSeen {
    /// What the poll's word at `now` makes of what was seen before.
    fn told(seen: Option<ShortSeen>, wanted: i64, now: u64) -> ShortSeen {
        match seen {
            Some(seen)
                if seen.wanted == wanted && now.saturating_sub(seen.last) <= SHORT_GAP_MS =>
            {
                ShortSeen { last: now, ..seen }
            }
            _ => ShortSeen {
                wanted,
                since: now,
                last: now,
            },
        }
    }
}

/// `call`, or `None` when it took longer than `limit` on the
/// dispatcher's clock.
async fn timed<T>(ctx: &Ctx, limit: Duration, call: impl Future<Output = T>) -> Option<T> {
    tokio::select! {
        biased;
        answer = call => Some(answer),
        () = ctx.clock.sleep(limit) => None,
    }
}

fn limits_of(spec: &WantedSpec) -> PlaceLimits {
    PlaceLimits {
        max: spec.settings.max_instances,
        min: spec.settings.min_instances,
        one: spec.settings.nodes == openseat_types::settings::Nodes::One,
    }
}

fn unavailable() -> Error {
    Error::new(
        ErrorCode::StorageDatabaseUnavailable,
        openseat_types::error::DATABASE_UNAVAILABLE_MESSAGE,
    )
}

/// A call under way holds this shared; the comparison holds it alone, so
/// that it sees no call half applied.
async fn ops(ctx: &Ctx) -> OwnedRwLockReadGuard<()> {
    Arc::clone(&ctx.place_ops).read_owned().await
}

/// While this lives no place is claimed ([`Dispatcher::pause_claims`]).
#[must_use = "the pause ends when this is dropped"]
pub struct ClaimsPaused {
    ctx: Arc<Ctx>,
}

impl Drop for ClaimsPaused {
    fn drop(&mut self) {
        self.ctx.claims_paused.fetch_sub(1, Ordering::SeqCst);
    }
}

/// What the claim of an instance that is about to start came to.
pub(crate) enum StartPlace {
    /// It has its place and may start; the guard of the call is held.
    Placed(OwnedRwLockReadGuard<()>),
    /// It has none: as a host without room.
    None,
    /// The user the instance was started for has their row on another
    /// node of the cluster (piece 5.2c2): that user is told, and nobody
    /// else is affected.
    Elsewhere,
    /// Another node holds the space (C75): its name.
    Held(String),
}

/// Asks for the place of an instance that is about to start. The place
/// of an instance started for a user is claimed with that user: their
/// row among the nodes is bound in the same transaction as the place.
pub(crate) async fn claim_for_start(
    ctx: &Ctx,
    shared: &Shared,
    placed: &Placed,
    instance: &InstanceId,
    spec: &WantedSpec,
    reason: ClaimReason,
) -> StartPlace {
    let (user, short_for) = {
        let core = shared.lock();
        let user = core.instances.get(instance).and_then(|i| i.user);
        // How long this node has been told that the space is below its
        // minimum, for the claim that spreads the minimum (C166).
        let short_for = match core.short_seen {
            Some(seen) if reason == ClaimReason::Minimum && seen.wanted == spec.wanted => {
                ctx.clock.now().saturating_sub(seen.since)
            }
            _ => 0,
        };
        (user, short_for)
    };
    let asked = async {
        let guard = ops(ctx).await;
        if ctx.claims_are_paused() {
            return (Ok(Claimed::Full), guard);
        }
        let answer = placed
            .placement
            .claim_after(
                shared.id,
                spec.version_id,
                spec.wanted,
                limits_of(spec),
                reason,
                user,
                short_for,
            )
            .await;
        (answer, guard)
    };
    let Some((answer, guard)) = timed(ctx, CALL_LIMIT, asked).await else {
        return StartPlace::None;
    };
    match answer {
        Ok(Claimed::Yes) => {
            let known = shared.lock().placed(instance, spec.wanted);
            match known {
                Some(true) => StartPlace::Placed(guard),
                // It was stopped meanwhile: it ends with its place, which
                // is given back as any other.
                Some(false) => StartPlace::None,
                None => {
                    // It is gone: nobody else gives this place back, and
                    // the count of its user's row goes down with it
                    // (C131(6)).
                    let back =
                        placed
                            .placement
                            .give_back(shared.id, spec.version_id, spec.wanted, user);
                    let _ = timed(ctx, CALL_LIMIT, back).await;
                    StartPlace::None
                }
            }
        }
        Ok(Claimed::Stale { wanted }) => {
            drop(guard);
            told_stale(shared, placed, wanted);
            StartPlace::None
        }
        Ok(Claimed::UserElsewhere(_)) if user.is_some() => StartPlace::Elsewhere,
        Ok(Claimed::UserElsewhere(_)) => StartPlace::None,
        Ok(Claimed::HeldBy(holder)) => {
            drop(guard);
            // The name the balancer's cookie carries; the member's id
            // when the Hub knows none (C98).
            let named = placed.placement.name_of(holder.clone());
            let name = match timed(ctx, CALL_LIMIT, named).await {
                Some(Ok(Some(name))) => name,
                _ => holder.to_string(),
            };
            StartPlace::Held(name)
        }
        Ok(Claimed::Full) | Err(_) => StartPlace::None,
    }
}

/// Tells the Hub that the space's number moved on, unless the number the
/// claim was refused for is the one the space already works to: a change
/// under way for it is not stale, and giving the spec again would replace
/// that change (C144(1)).
fn told_stale(shared: &Shared, placed: &Placed, wanted: i64) {
    if shared.lock().number_in_hand() != Some(wanted) {
        (placed.stale)(shared.id, wanted);
    }
}

/// Makes one call that changes no instance at once: its answer is
/// applied by the caller, under the guard this returns.
pub(crate) async fn call(
    ctx: &Ctx,
    shared: &Shared,
    placed: &Placed,
    effect: PlaceCall,
) -> (PlaceAnswer, Option<OwnedRwLockReadGuard<()>>) {
    let space = shared.id;
    let made = async {
        let guard = ops(ctx).await;
        let answer: Result<Answered> = match &effect {
            PlaceCall::GiveBack {
                version,
                wanted,
                user,
            } => placed
                .placement
                .give_back(space, *version, *wanted, *user)
                .await
                .map(|()| Answered::Done),
            PlaceCall::Shrink {
                version,
                wanted,
                min,
                user,
                ..
            } => placed
                .placement
                .shrink(space, *version, *wanted, *min, *user)
                .await
                .map(Answered::of),
            PlaceCall::Restamp {
                version,
                from,
                to,
                max,
            } => placed
                .placement
                .restamp(space, *version, *from, *to, *max)
                .await
                .map(|restamped| match restamped {
                    Restamped::Stale => Answered::Refused,
                    Restamped::Moved { left: 0 } => Answered::Done,
                    Restamped::Moved { left } => Answered::Over(left),
                }),
            // Not now: it runs on without a place, and the comparison
            // after the pause asks for one.
            PlaceCall::Reclaim { .. } if ctx.claims_are_paused() => Ok(Answered::Nothing),
            PlaceCall::Reclaim {
                version,
                wanted,
                limits,
                user,
                ..
            } => placed
                .placement
                .claim(
                    space,
                    *version,
                    *wanted,
                    *limits,
                    ClaimReason::Demand,
                    *user,
                )
                .await
                .map(|claimed| match claimed {
                    Claimed::Yes => Answered::Done,
                    Claimed::Stale { wanted } => {
                        told_stale(shared, placed, wanted);
                        Answered::Stale
                    }
                    Claimed::Full => Answered::Refused,
                    Claimed::HeldBy(_) => Answered::Elsewhere(Why::Held),
                    Claimed::UserElsewhere(_) => Answered::Elsewhere(Why::User),
                }),
            PlaceCall::Declare { wanted, min } => placed
                .placement
                .declare(space, *wanted, *min)
                .await
                .map(|()| Answered::Done),
        };
        (answer, guard)
    };
    let (answer, guard) = match timed(ctx, CALL_LIMIT, made).await {
        Some((Ok(answer), guard)) => (answer, Some(guard)),
        Some((Err(_), guard)) => (Answered::Nothing, Some(guard)),
        None => (Answered::Nothing, None),
    };
    (
        PlaceAnswer {
            call: effect,
            answer,
        },
        guard,
    )
}

/// A call of the `Placement` that a pass decided on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PlaceCall {
    /// An instance ended: its place is free. With `user`, the row of
    /// that user among the nodes is freed with it (piece 5.2c2).
    GiveBack {
        version: VersionId,
        wanted: i64,
        user: Option<UserId>,
    },
    /// May the idle `instance` be stopped? `user` is the user it was
    /// started for, if any: its end is given back with that user.
    Shrink {
        instance: InstanceId,
        version: VersionId,
        wanted: i64,
        min: u32,
        user: Option<UserId>,
    },
    /// The place of an instance that took work while the question whether
    /// it may be stopped was open: the store freed it, and it is asked for
    /// again as a claim for demand (C131(1)), with the user it was started
    /// for.
    Reclaim {
        instance: InstanceId,
        version: VersionId,
        wanted: i64,
        limits: PlaceLimits,
        user: Option<UserId>,
    },
    /// The space's number changed and its spec did not.
    Restamp {
        version: VersionId,
        from: i64,
        to: i64,
        /// The space's maximum: what does not fit under it at the new
        /// number is not moved (C131(5)).
        max: u32,
    },
    /// The minimum of the space's present number.
    Declare { wanted: i64, min: u32 },
}

/// What a call of the `Placement` came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Answered {
    /// It was made.
    Done,
    /// The store refused it.
    Refused,
    /// The space's `wanted` number moved on: the Hub builds the spec
    /// again.
    Stale,
    /// A place stamped anew did not all fit under the maximum: this many
    /// stay at the old number (C131(5)).
    Over(u32),
    /// A claim was refused for a reason that is not the limit: another
    /// node holds the space, or the user's instance is on another node.
    Elsewhere(Why),
    /// An error, or no answer in time.
    Nothing,
}

impl Answered {
    fn of(yes: bool) -> Self {
        if yes { Self::Done } else { Self::Refused }
    }
}

/// A call with its answer.
pub(crate) struct PlaceAnswer {
    pub call: PlaceCall,
    pub answer: Answered,
}

impl Dispatcher {
    /// Sets where places are asked for (stage 5, C126(7)). Without it,
    /// as on a database of one Hub, the dispatcher decides alone. Set
    /// once, before the first spec: a second call changes nothing.
    ///
    /// `stale` is called, outside every lock, when a claim was refused
    /// because the space's `wanted` number moved on.
    pub fn place_with(&self, placement: Arc<dyn Placement>, stale: StaleSpec) {
        // The wait before a start for the minimum has a random part; it
        // starts from the wall clock, so that two nodes differ.
        let seed = u64::from_ne_bytes(self.ctx.clock.wall_ms().to_ne_bytes());
        self.ctx.jitter.store(seed, Ordering::Relaxed);
        let _ = self.ctx.placement.set(Placed { placement, stale });
    }

    /// Mixes `salt`, the node's own, into the random part of the wait, so
    /// that two nodes started in the same millisecond draw different
    /// waits (C131 round b).
    pub fn mix_wait_seed(&self, salt: u64) {
        let seed = self.ctx.jitter.load(Ordering::Relaxed);
        self.ctx.jitter.store(
            seed ^ salt.wrapping_mul(0x9E37_79B9_7F4A_7C15),
            Ordering::Relaxed,
        );
    }

    /// Whether [`Dispatcher::shutdown`] was called.
    pub fn is_shut_down(&self) -> bool {
        self.ctx.stopped.load(Ordering::SeqCst)
    }

    /// Told by the Hub's poll that `space` has `missing` instances less
    /// than its minimum, counted for the number `wanted`. The node waits
    /// half a second for each instance it has and up to half a second
    /// more at random, and then asks for a place if it has room (C126(5)).
    /// Told again before that, it keeps the earlier time.
    pub fn below_minimum(&self, space: SpaceId, wanted: i64, missing: u32) -> Noted {
        if missing == 0 {
            return Noted::Waits;
        }
        self.short_of(space, wanted, ClaimReason::Minimum)
    }

    /// Told by the Hub's poll which spaces it found below their minimum
    /// this time: the node's count of how long each other space has been
    /// short is forgotten, so that a space that falls short again starts
    /// it anew (C166).
    pub fn minimum_met_except(&self, still_short: &[SpaceId]) {
        for shared in self.all_spaces() {
            if !still_short.contains(&shared.id) {
                shared.lock().short_seen = None;
            }
        }
    }

    /// Told by the Hub's poll that the free slots the nodes of the
    /// cluster publish for `space`, counted for the number `wanted`,
    /// sum to less than its `spare_slots` setting (stage 5, piece
    /// 5.2c2): the node may add one instance, as for a request that
    /// waits. It waits as for the minimum before it asks, so that the
    /// nodes do not all ask at once. A node with no spec of the space, or
    /// one built from another number, gets one from the deployer first.
    pub fn spare_wanted(&self, space: SpaceId, wanted: i64) -> Noted {
        self.short_of(space, wanted, ClaimReason::Demand)
    }

    /// Notes that a place is wanted for `reason`: the node waits half a
    /// second for each instance it has and up to half a second more at
    /// random, and then asks for one if it has room (C126(5)).
    fn short_of(&self, space: SpaceId, wanted: i64, reason: ClaimReason) -> Noted {
        if self.ctx.placement.get().is_none() {
            return Noted::Waits;
        }
        let Some(shared) = self.find(space) else {
            return Noted::NoSpec;
        };
        let noted = {
            let mut core = shared.lock();
            let now = self.ctx.clock.now();
            if reason == ClaimReason::Minimum {
                core.short_seen = Some(ShortSeen::told(core.short_seen, wanted, now));
            }
            // The number the space works to, not of the spec in use: a
            // change under way for this number is not stale, and asking
            // for the spec again would replace it (C144(1)).
            match core.number_in_hand() {
                None => Noted::NoSpec,
                Some(number) if number != wanted => Noted::Stale,
                Some(_) => {
                    if core.short.is_none_or(|short| short.wanted != wanted) {
                        // The instances of this space, not of the node: a
                        // node that holds many of others must not wait
                        // for them (C131(4)).
                        let has = core.instances.len() as u64;
                        let wait = minimum_wait_ms(has, self.ctx.random_below(MINIMUM_WAIT_MS));
                        core.short = Some(Short {
                            wanted,
                            due: now.saturating_add(wait),
                            reason,
                        });
                    }
                    Noted::Waits
                }
            }
        };
        shared.poke();
        noted
    }

    /// Claims no place until the answer is dropped, for a node that joins
    /// again: what it ran before the join must not get a place as the new
    /// member before the Hub has stopped what it may not keep (C75, C95).
    /// Claims under way are waited for, so that none ends later. Meanwhile
    /// nothing is compared, a start is as one on a host without room, and
    /// an instance that lost its place runs on without one until the next
    /// comparison. Pauses may overlap.
    pub async fn pause_claims(&self) -> ClaimsPaused {
        self.ctx.claims_paused.fetch_add(1, Ordering::SeqCst);
        let paused = ClaimsPaused {
            ctx: Arc::clone(&self.ctx),
        };
        // Each claim looks at the pause under this lock: one that did not
        // see it is over when the lock is had alone.
        drop(Arc::clone(&self.ctx.place_ops).write_owned().await);
        paused
    }

    /// Compares the places this node holds with what it runs (C112(4)):
    /// at a join and every minute. What it holds and does not run is
    /// subtracted. An instance that runs without a place asks for one,
    /// the oldest first; one that gets none is stopped, and the event
    /// `space.over_limit` says so. Nothing is added except by a claim.
    ///
    /// Nothing is compared before the first adoption has ended, while
    /// another one is under way or while claims are paused, and a space is
    /// left out while its instances wait for its spec or may be on a backend
    /// that has not listed them: a place of theirs would be taken off, and
    /// another node would hold the space for empty.
    ///
    /// An error when the `Placement` did not answer: nothing was
    /// changed, and the next comparison does the work.
    pub async fn compare_places(&self) -> Result<PlacesCompared> {
        let mut report = PlacesCompared::default();
        let Some(placed) = self.ctx.placement.get() else {
            return Ok(report);
        };
        let ctx = &*self.ctx;
        if ctx.adopting.load(Ordering::SeqCst) > 0 || !ctx.adopted.load(Ordering::SeqCst) {
            return Ok(report);
        }
        // No call is half applied while this is held.
        let _alone = Arc::clone(&ctx.place_ops).write_owned().await;
        if ctx.claims_are_paused() {
            return Ok(report);
        }
        let unseen = self.unseen();
        let spaces: Vec<Arc<Shared>> = self.all_spaces();
        // Places held, and instances of users that run without one.
        type Key = (SpaceId, VersionId, i64, Option<UserId>);
        let mut running: BTreeMap<Key, (u32, u32)> = BTreeMap::new();
        for shared in &spaces {
            let core = shared.lock();
            for instance in core.instances.values() {
                if let Place::Held(wanted) = instance.place {
                    running
                        .entry((shared.id, instance.version_id, wanted, instance.user))
                        .or_default()
                        .0 += 1;
                } else if instance.user.is_some() && !instance.state.is_terminal() {
                    // It runs without a place: its user's row stays
                    // (C155(2)).
                    let wanted = core.spec_of(instance).map_or(0, |spec| spec.wanted);
                    running
                        .entry((shared.id, instance.version_id, wanted, instance.user))
                        .or_default()
                        .1 += 1;
                }
            }
            // A place that was given up and is not yet given back is
            // still in the store's entry: it counts as running, or the
            // comparison would take it off a second time (C131(2)).
            for ((version, wanted, user), owed) in &core.backs_owed {
                running
                    .entry((shared.id, *version, *wanted, *user))
                    .or_default()
                    .0 += *owed;
            }
        }
        let running: Vec<RunningPlaces> = running
            .into_iter()
            .map(
                |((space, version, wanted, user), (count, unplaced))| RunningPlaces {
                    space,
                    version,
                    wanted,
                    user,
                    count,
                    unplaced,
                },
            )
            .collect();
        let dropped = timed(
            ctx,
            COMPARE_LIMIT,
            placed.placement.compare(&running, &unseen),
        )
        .await
        .ok_or_else(unavailable)??;
        for lack in dropped {
            let Some(shared) = self.find(lack.space) else {
                continue;
            };
            // The entry has places for the oldest; the newest are the
            // ones without.
            let without: Vec<(InstanceId, Option<PlaceLimits>, Option<UserId>)> = {
                let core = shared.lock();
                let mut held: Vec<_> = core
                    .instances
                    .values()
                    .filter(|i| {
                        i.version_id == lack.version
                            && i.place == Place::Held(lack.wanted)
                            && !i.state.is_terminal()
                    })
                    .map(|i| {
                        // An instance with no specification has no limits
                        // to claim by (C131 round b): it gets no claim.
                        let limits = core.spec_of(i).map(|spec| limits_of(spec));
                        ((i.started_wall, i.id.clone()), limits, i.user)
                    })
                    .collect();
                held.sort_by(|a, b| a.0.cmp(&b.0));
                let keep = held
                    .len()
                    .saturating_sub(usize::try_from(lack.lacking).unwrap_or(usize::MAX));
                held.into_iter()
                    .skip(keep)
                    .map(|((_, id), limits, user)| (id, limits, user))
                    .collect()
            };
            let mut stopped: BTreeMap<Why, Vec<InstanceId>> = BTreeMap::new();
            for (id, limits, user) in without {
                // A pause that began meanwhile waits for this comparison:
                // the instance runs on, and the next one asks.
                if ctx.claims_are_paused() {
                    break;
                }
                let Some(limits) = limits else {
                    let mut core = shared.lock();
                    let now = ctx.clock.now();
                    if let Some(instance) = core.instances.get_mut(&id) {
                        instance.place = Place::None;
                    }
                    // No limit was reached: the cause says what is
                    // missing (C139(3), L4). It is not over the limit,
                    // and the event says nothing of it (C143, L6).
                    if core.stop(&id, "no_spec", now) {
                        report.stopped.push(id);
                    }
                    continue;
                };
                let claim = placed.placement.claim(
                    lack.space,
                    lack.version,
                    lack.wanted,
                    limits,
                    ClaimReason::Demand,
                    user,
                );
                match timed(ctx, CALL_LIMIT, claim).await {
                    Some(Ok(Claimed::Yes)) => report.claimed.push(id),
                    Some(Ok(
                        refused @ (Claimed::Full | Claimed::HeldBy(_) | Claimed::UserElsewhere(_)),
                    )) => {
                        let why = Why::of(&refused).unwrap_or(Why::Full);
                        let mut core = shared.lock();
                        let now = ctx.clock.now();
                        if let Some(instance) = core.instances.get_mut(&id) {
                            // It has no place to give back.
                            instance.place = Place::None;
                        }
                        if core.stop(&id, why.cause(), now) {
                            stopped.entry(why).or_default().push(id);
                        }
                    }
                    Some(Ok(Claimed::Stale { wanted })) => told_stale(&shared, placed, wanted),
                    // No answer: it runs on, and the next comparison
                    // asks again.
                    Some(Err(_)) | None => {}
                }
            }
            if !stopped.is_empty() {
                let core = shared.lock();
                for (why, ids) in &stopped {
                    stopped_event(&core, *why, ids, lack.version);
                }
                drop(core);
                report.stopped.extend(stopped.into_values().flatten());
            }
            shared.poke();
        }
        // An instance that runs and has no place (one whose claim for demand
        // was refused or not answered, or one adopted from an earlier
        // spec) asks for one, the oldest first; one that gets none is
        // stopped (C139(2)). It is in no entry of the store, so the
        // comparison above does not see it.
        for shared in &spaces {
            let unplaced: Vec<(InstanceId, VersionId, i64, PlaceLimits, Option<UserId>)> = {
                let core = shared.lock();
                let mut found: Vec<_> = core
                    .instances
                    .values()
                    .filter(|i| i.place == Place::None && i.state == InstanceState::Ready)
                    .filter_map(|i| {
                        let spec = core.spec_of(i)?;
                        Some((
                            (i.started_wall, i.id.clone()),
                            i.version_id,
                            spec.wanted,
                            limits_of(spec),
                            i.user,
                        ))
                    })
                    .collect();
                found.sort_by(|a, b| a.0.cmp(&b.0));
                found
                    .into_iter()
                    .map(|((_, id), version, wanted, limits, user)| {
                        (id, version, wanted, limits, user)
                    })
                    .collect()
            };
            // The instances stopped for each version: one event for each
            // version (C143, L7).
            let mut stopped: BTreeMap<(Why, VersionId), Vec<InstanceId>> = BTreeMap::new();
            for (id, version, wanted, limits, user) in unplaced {
                if ctx.claims_are_paused() {
                    break;
                }
                let claim = placed.placement.claim(
                    shared.id,
                    version,
                    wanted,
                    limits,
                    ClaimReason::Demand,
                    user,
                );
                match timed(ctx, CALL_LIMIT, claim).await {
                    Some(Ok(Claimed::Yes)) => {
                        // Only an instance that still has none and still
                        // runs holds what was claimed; any other gives it
                        // back.
                        let kept = {
                            let mut core = shared.lock();
                            match core.instances.get_mut(&id) {
                                Some(instance)
                                    if instance.place == Place::None
                                        && instance.state == InstanceState::Ready =>
                                {
                                    instance.place = Place::Held(wanted);
                                    true
                                }
                                _ => false,
                            }
                        };
                        if kept {
                            report.claimed.push(id);
                        } else {
                            // The count of the user's row goes down
                            // with it (C131(6)).
                            let _ = placed
                                .placement
                                .give_back(shared.id, version, wanted, user)
                                .await;
                        }
                    }
                    Some(Ok(
                        refused @ (Claimed::Full | Claimed::HeldBy(_) | Claimed::UserElsewhere(_)),
                    )) => {
                        let why = Why::of(&refused).unwrap_or(Why::Full);
                        let mut core = shared.lock();
                        let now = ctx.clock.now();
                        if core.stop(&id, why.cause(), now) {
                            stopped.entry((why, version)).or_default().push(id);
                        }
                    }
                    Some(Ok(Claimed::Stale { wanted })) => told_stale(shared, placed, wanted),
                    // No answer: it runs on, and the next comparison asks.
                    Some(Err(_)) | None => {}
                }
            }
            if !stopped.is_empty() {
                let core = shared.lock();
                for ((why, version), ids) in &stopped {
                    stopped_event(&core, *why, ids, *version);
                }
                drop(core);
                report.stopped.extend(stopped.into_values().flatten());
                shared.poke();
            }
        }
        // A number that could not be moved before is moved now.
        for shared in &spaces {
            let mut core = shared.lock();
            if core.restamp_behind() {
                drop(core);
                shared.poke();
            }
        }
        Ok(report)
    }
}

impl Ctx {
    /// A number below `bound`, from a sequence that differs between
    /// nodes: for the wait before a start for the minimum.
    fn random_below(&self, bound: u64) -> u64 {
        // SplitMix64.
        let state = self
            .jitter
            .fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed)
            .wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (z ^ (z >> 31)) % bound.max(1)
    }
}

impl SpaceCore {
    /// Whether places are asked for.
    pub(crate) fn places(&self) -> bool {
        self.ctx.placement.get().is_some()
    }

    /// Whether a start for demand waits, after one that got no place.
    pub(crate) fn place_paused(&self, now: u64) -> bool {
        self.places() && now < self.unplaced_until
    }

    /// The instance has its place. `None` when it is gone, `false` when
    /// it is not starting any more.
    fn placed(&mut self, id: &InstanceId, wanted: i64) -> Option<bool> {
        let now = self.ctx.clock.now();
        let instance = self.instances.get_mut(id)?;
        instance.place = Place::Held(wanted);
        // What an earlier claim said of the holder is over: a visitor who
        // comes while this instance starts waits for it.
        self.held_by = None;
        if instance.state != InstanceState::Starting {
            return Some(false);
        }
        // The time it has to become ready runs from here.
        instance.started = now;
        instance.next_check = now;
        let cause = instance.role.cause();
        let instance = &self.instances[id];
        self.instance_event(instance, "instance.starting", None, Some(cause));
        Some(true)
    }

    /// A start got no place: the instance never ran. The budget's room
    /// is given back, nothing counts as a crash, and further starts for
    /// demand wait a moment.
    pub(crate) fn on_unplaced(
        &mut self,
        id: &InstanceId,
        reason: ClaimReason,
        wanted: i64,
        now: u64,
    ) {
        let Some(instance) = self.instances.get(id) else {
            return;
        };
        let role = instance.role;
        let user = instance.user;
        let held = matches!(instance.place, Place::Held(_));
        self.detach(id);
        match role {
            Role::Candidate => self.candidate_unplaced(id),
            Role::Probe => self.backoff.probe_refused(),
            Role::Normal => {}
        }
        if let Some(theirs) = user.and_then(|u| self.user_backoff.get_mut(&u)) {
            theirs.probe_refused();
        }
        // A spec with another number came meanwhile: its claim is worth
        // trying at once.
        let behind = self.current.as_ref().is_some_and(|s| s.wanted != wanted);
        if !held && !behind && reason != ClaimReason::Minimum {
            self.unplaced_until = now.saturating_add(PAUSE_MS);
            self.node_blocked = true;
        }
        self.rollout_output(id, Vec::new());
        if held {
            // It was stopped while its claim was under way, and the
            // claim was given: it ends as an instance that was stopped.
            let instance = &self.instances[id];
            self.instance_event(
                instance,
                "instance.exited",
                Some(ErrorCode::InstanceStopped),
                None,
            );
            self.retire(id, InstanceState::Exited);
        } else {
            // It never ran. A claim that was granted in the store
            // without an answer is put right by the next comparison,
            // which also lowers the count of the user's row (C131(6)).
            self.forget(id);
        }
    }

    /// A start got no place: another node holds the space (C75). The
    /// instance never ran and nothing counts as a crash. The requests
    /// that wait are told where the space is, and so is each request for
    /// a moment; the space is not paused for what else it does, and a
    /// start for another spec asks again at once.
    pub(crate) fn on_held(&mut self, id: &InstanceId, holder: String, now: u64) {
        let Some(instance) = self.instances.get(id) else {
            return;
        };
        let role = instance.role;
        self.detach(id);
        match role {
            Role::Candidate => self.candidate_unplaced(id),
            Role::Probe => self.backoff.probe_refused(),
            Role::Normal => {}
        }
        self.held_by = Some((holder, now.saturating_add(HELD_MS)));
        self.refuse_held(now);
        self.rollout_output(id, Vec::new());
        self.forget(id);
        // The space is another node's: what this node still runs of it
        // is stopped, as for any change, and says why (C75). Its places
        // are given back as each instance ends.
        let others: Vec<(InstanceId, VersionId)> = self
            .instances
            .values()
            .filter(|other| !other.state.is_terminal())
            .map(|other| (other.id.clone(), other.version_id))
            .collect();
        let mut stopped: BTreeMap<VersionId, Vec<InstanceId>> = BTreeMap::new();
        for (other, version) in others {
            if self.stop(&other, Why::Held.cause(), now) {
                stopped.entry(version).or_default().push(other);
            }
        }
        for (version, ids) in stopped {
            stopped_event(self, Why::Held, &ids, version);
        }
    }

    /// A user's own instance got no place: the row of that user among
    /// the nodes of the cluster names another one (stage 5, piece 5.2c2).
    /// The instance never ran; that user is told where their session is,
    /// and nobody else is affected.
    pub(crate) fn on_user_elsewhere(&mut self, id: &InstanceId, now: u64) {
        let Some(user) = self.instances.get(id).and_then(|instance| instance.user) else {
            return;
        };
        self.detach(id);
        self.rollout_output(id, Vec::new());
        self.forget(id);
        self.user_elsewhere(user, now);
    }

    /// Applies the answer of a call.
    pub(crate) fn on_place_answer(&mut self, answered: PlaceAnswer, now: u64) {
        let PlaceAnswer { call, answer } = answered;
        if matches!(call, PlaceCall::Restamp { .. }) {
            self.restamping = self.restamping.saturating_sub(1);
            if answer == Answered::Nothing {
                // It may have been made all the same: the store would not
                // find the places at the number this node knows. Made
                // again, it says so.
                self.restamp_again = Some(now.saturating_add(RESTAMP_AGAIN_MS));
            }
        }
        match call {
            PlaceCall::GiveBack {
                version,
                wanted,
                user,
            } => {
                // Answered, or given up on: it counts no longer.
                let key = (version, wanted, user);
                if let Some(owed) = self.backs_owed.get_mut(&key) {
                    *owed = owed.saturating_sub(1);
                    if *owed == 0 {
                        self.backs_owed.remove(&key);
                    }
                }
            }
            PlaceCall::Shrink {
                instance,
                version,
                wanted,
                user,
                ..
            } => {
                self.shrinking = None;
                let gone = std::mem::take(&mut self.shrunk_gone);
                if answer == Answered::Done {
                    // It took work while the question was open (it is not
                    // set aside meanwhile, C131(1)): it is kept, and its
                    // place, which the store freed, is asked for again.
                    let busy = self.instances.get(&instance).is_some_and(|found| {
                        found.state == InstanceState::Ready && found.in_use > 0
                    });
                    let limits = self
                        .instances
                        .get(&instance)
                        .and_then(|found| self.spec_of(found))
                        .map(|spec| limits_of(spec));
                    if let Some(found) = self.instances.get_mut(&instance) {
                        // Its place is given up: it has none to give back.
                        found.place = Place::None;
                    }
                    // A gone instance ended while the question was under
                    // way: the store subtracted its place, and the count
                    // of its user's row with it (C131(6)).
                    if !gone {
                        match (busy, limits) {
                            (true, Some(limits)) => {
                                // Until the reclaim is answered nobody else
                                // asks for a place for it: not the comparison,
                                // which waits for the lock this answer is
                                // applied under (C143, L4).
                                if let Some(found) = self.instances.get_mut(&instance) {
                                    found.place = Place::Asked;
                                }
                                self.effects.push(Effect::Place(PlaceCall::Reclaim {
                                    instance,
                                    version,
                                    wanted,
                                    limits,
                                    user,
                                }));
                            }
                            // Busy, and with no specification to claim by.
                            (true, None) => self.drain(&instance, "no_spec", now),
                            _ => self.drain(&instance, "idle", now),
                        }
                    }
                } else {
                    let idle = self
                        .current
                        .as_ref()
                        .map_or(0, |spec| spec.settings.idle_timeout.as_millis());
                    // A draining node waits for the replacement, and asks
                    // again soon (piece 5.2e1).
                    self.shrink_again = if self.ctx.is_draining() {
                        now.saturating_add(crate::scaler::DRAIN_ASK_AGAIN_MS)
                    } else {
                        now.saturating_add(idle.max(SHRINK_AGAIN_MS))
                    };
                    if gone {
                        // It ended while the question was under way, and
                        // its place was not subtracted: it is given back
                        // with its user.
                        self.effects.push(Effect::Place(PlaceCall::GiveBack {
                            version,
                            wanted,
                            user,
                        }));
                        *self.backs_owed.entry((version, wanted, user)).or_default() += 1;
                    }
                }
                self.restamp_waiting();
                self.moved();
            }
            PlaceCall::Reclaim {
                instance,
                version,
                wanted,
                user,
                ..
            } => match answer {
                Answered::Done => {
                    let kept = match self.instances.get_mut(&instance) {
                        Some(found) if found.place == Place::Asked => {
                            found.place = Place::Held(wanted);
                            true
                        }
                        _ => false,
                    };
                    if !kept {
                        // It ended, or is not the one the place was asked
                        // for any more: nobody else gives this place back.
                        self.effects.push(Effect::Place(PlaceCall::GiveBack {
                            version,
                            wanted,
                            user,
                        }));
                        *self.backs_owed.entry((version, wanted, user)).or_default() += 1;
                    }
                }
                // Refused: there is no room for it, and the maximum is a
                // promise of the cluster as a whole (C139(2)): it is
                // stopped, and the event `space.over_limit` says so.
                Answered::Refused if self.stop(&instance, "over_limit", now) => {
                    self.event(
                        "space.over_limit",
                        Some(ErrorCode::NodeAtCapacity),
                        json!({
                            "instances": [instance.as_str()],
                            "version_id": version,
                        }),
                    );
                }
                // Refused for another reason than the limit: it is
                // stopped, and the event says why (52c1b-fix L5).
                Answered::Elsewhere(why) => {
                    if self.stop(&instance, why.cause(), now) {
                        stopped_event(self, why, std::slice::from_ref(&instance), version);
                    }
                }
                Answered::Refused | Answered::Over(_) => {}
                // The number moved on (C143, L5), or nothing was answered:
                // the instance keeps running, it has no place, and the
                // next comparison asks for one again. The Hub was told
                // that the number moved.
                Answered::Stale | Answered::Nothing => {
                    if let Some(found) = self.instances.get_mut(&instance) {
                        found.place = Place::None;
                    }
                }
            },
            PlaceCall::Restamp {
                version, from, to, ..
            } => match answer {
                Answered::Done => {
                    for instance in self.instances.values_mut() {
                        if instance.version_id == version && instance.place == Place::Held(from) {
                            instance.place = Place::Held(to);
                        }
                    }
                }
                // Not all of them fit under the maximum (C131(5)): the
                // ones that serve more keep their place at the new
                // number, and the others, which stay at the old one, are
                // stopped as for any place the cluster has no room for.
                Answered::Over(left) => {
                    // Give-backs still queued at the old number are
                    // among the places that stay behind: they free
                    // that many of them, and only the rest is stopped
                    // (C155(1)).
                    let owed: u32 = self
                        .backs_owed
                        .iter()
                        .filter(|((v, w, _), _)| *v == version && *w == from)
                        .map(|(_, n)| *n)
                        .sum();
                    let left = left.saturating_sub(owed);
                    let mut behind: Vec<(std::cmp::Reverse<u32>, i64, InstanceId)> = self
                        .instances
                        .values()
                        .filter(|i| i.version_id == version && i.place == Place::Held(from))
                        .map(|i| (std::cmp::Reverse(i.in_use), i.started_wall, i.id.clone()))
                        .collect();
                    behind.sort();
                    let fits = behind
                        .len()
                        .saturating_sub(usize::try_from(left).unwrap_or(usize::MAX));
                    let mut stopped = Vec::new();
                    for (at, (_, _, id)) in behind.into_iter().enumerate() {
                        if at < fits {
                            if let Some(found) = self.instances.get_mut(&id) {
                                found.place = Place::Held(to);
                            }
                        } else if self.stop(&id, "over_limit", now) {
                            stopped.push(id);
                        }
                    }
                    if !stopped.is_empty() {
                        self.event(
                            "space.over_limit",
                            Some(ErrorCode::NodeAtCapacity),
                            json!({
                                "instances": stopped.iter().map(InstanceId::as_str).collect::<Vec<_>>(),
                                "version_id": version,
                            }),
                        );
                    }
                }
                _ => {}
            },
            PlaceCall::Declare { wanted, min } => {
                if answer == Answered::Nothing && self.declared == Some((wanted, min)) {
                    self.declared = None;
                    self.declare_again = Some(now.saturating_add(DECLARE_AGAIN_MS));
                }
            }
        }
    }

    /// The space wants `spec` from now on: what the cluster has to know
    /// of it is told. `earlier` is the number of the spec before, when
    /// the two differ in nothing that restarts an instance.
    pub(crate) fn spec_placed(&mut self, spec: &WantedSpec, earlier: Option<i64>) {
        if !self.places() {
            return;
        }
        // A new number or a new spec: a claim is worth trying again.
        self.unplaced_until = 0;
        if let Some(from) = earlier
            && from != spec.wanted
        {
            self.restamp(spec, from);
        }
        self.declare(spec);
    }

    /// Tells the minimum of the space's number, when it is not known to
    /// be told (C126(1)).
    fn declare(&mut self, spec: &WantedSpec) {
        let now = (spec.wanted, spec.settings.min_instances);
        let told = self.declared.is_some_and(|(_, min)| min > 0);
        if self.declared == Some(now) || (now.1 == 0 && !told) {
            return;
        }
        self.declared = Some(now);
        self.declare_again = None;
        self.effects.push(Effect::Place(PlaceCall::Declare {
            wanted: now.0,
            min: now.1,
        }));
    }

    /// One pass of what placement asks of a space beside its scaler.
    pub(crate) fn advance_places(&mut self, now: u64) {
        if !self.places() || self.removed {
            return;
        }
        if self.declare_again.is_some_and(|at| now >= at)
            && let Some(spec) = self.current.clone()
        {
            self.declare(&spec);
        }
        if self.restamp_again.is_some_and(|at| now >= at) {
            self.restamp_behind();
        }
    }

    /// Moves the instances whose number is behind the spec's, when the
    /// spec is the one they were started from. True when a call was
    /// asked for. It covers every number, so a call that is due again is
    /// made with it; a new number alone ([`Self::spec_placed`]) covers the
    /// one before it, and leaves that call due.
    fn restamp_behind(&mut self) -> bool {
        self.restamp_again = None;
        let Some(spec) = self.current.clone() else {
            return false;
        };
        let mut behind: Vec<i64> = self
            .instances
            .values()
            .filter(|i| i.generation == self.generation && i.version_id == spec.version_id)
            .filter_map(|i| match i.place {
                Place::Held(wanted) if wanted != spec.wanted => Some(wanted),
                _ => None,
            })
            .collect();
        behind.sort_unstable();
        behind.dedup();
        for from in &behind {
            self.restamp(&spec, *from);
        }
        !behind.is_empty()
    }

    /// Stamps the places at `from` with the number of `spec`. The calls of
    /// a space are answered in any order, so this one waits while an
    /// instance is asked about ([`Self::ask_to_shrink`]): the store would
    /// not find that instance's place, and let it go below the minimum.
    fn restamp(&mut self, spec: &WantedSpec, from: i64) {
        if self.shrinking.is_some() {
            self.restamp_after.insert((spec.version_id, from));
            return;
        }
        self.restamping += 1;
        self.effects.push(Effect::Place(PlaceCall::Restamp {
            version: spec.version_id,
            from,
            to: spec.wanted,
            max: spec.settings.max_instances,
        }));
    }

    /// Makes the calls that waited for the answer about an instance, to
    /// the number of the present spec. Places of another version are
    /// being replaced and keep their number.
    fn restamp_waiting(&mut self) {
        let waiting = std::mem::take(&mut self.restamp_after);
        let Some(spec) = self.current.clone() else {
            return;
        };
        for (version, from) in waiting {
            if version == spec.version_id && from != spec.wanted {
                self.restamp(&spec, from);
            }
        }
    }

    /// The place of an instance that ended is given back.
    pub(crate) fn give_back(
        &mut self,
        id: &InstanceId,
        version: VersionId,
        place: Place,
        user: Option<UserId>,
    ) {
        let Place::Held(wanted) = place else {
            // It had no place to give back, and so no count in its
            // user's row (C131(6)).
            return;
        };
        if self.shrinking.as_ref() == Some(id) {
            // The question whether it may be stopped is under way, and
            // may subtract its place: its answer decides.
            self.shrunk_gone = true;
            return;
        }
        self.effects.push(Effect::Place(PlaceCall::GiveBack {
            version,
            wanted,
            user,
        }));
        *self.backs_owed.entry((version, wanted, user)).or_default() += 1;
    }

    /// Asks whether the idle instance `id` may be stopped. False when it
    /// has no place to ask about: it is drained as without a
    /// `Placement`. While places are stamped anew nothing is asked, and
    /// the pass that follows the answer asks ([`Self::restamp`]).
    pub(crate) fn ask_to_shrink(&mut self, id: &InstanceId, min: u32) -> bool {
        let Some(instance) = self.instances.get(id) else {
            return true;
        };
        let Place::Held(wanted) = instance.place else {
            return false;
        };
        if self.restamping > 0 {
            return true;
        }
        self.shrinking = Some(id.clone());
        self.shrunk_gone = false;
        self.effects.push(Effect::Place(PlaceCall::Shrink {
            instance: id.clone(),
            version: instance.version_id,
            wanted,
            min,
            user: instance.user,
        }));
        true
    }

    /// The start for the minimum, when the space was told to be short
    /// and the wait is over.
    pub(crate) fn start_for_minimum(&mut self, spec: &Arc<WantedSpec>, have: u64, now: u64) {
        let Some(short) = self.short else {
            return;
        };
        if short.wanted != spec.wanted {
            self.short = None;
            return;
        }
        if now < short.due {
            return;
        }
        self.short = None;
        let s = &spec.settings;
        // At its host limit the node asks for nothing: another node
        // adds the instance.
        if have >= u64::from(s.max_instances)
            || !self.ctx.try_reserve(&spec.backend, s.memory.as_bytes())
        {
            return;
        }
        self.start_instance_as(spec, self.generation, Role::Normal, None, short.reason, now);
    }

    /// How long until the wait before a start for the minimum is over.
    pub(crate) fn place_wake(&self) -> Option<Duration> {
        let now = self.ctx.clock.now();
        // Only a time in the future wakes the space: a wait that is over
        // and that the space cannot act on (a crash loop, a database that
        // is out of reach) is told again by the poll, and must not make
        // the space pass every 10 ms meanwhile (C131(3)).
        let ahead = |at: u64| (at > now).then_some(at);
        let at = [
            self.short.and_then(|short| ahead(short.due)),
            self.declare_again.and_then(ahead),
            ahead(self.unplaced_until),
        ];
        at.into_iter()
            .flatten()
            .min()
            .map(|at| Duration::from_millis(at.saturating_sub(now)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wait_before_a_start_for_the_minimum_has_a_cap() {
        assert_eq!(minimum_wait_ms(0, 100), 100);
        assert_eq!(minimum_wait_ms(3, 0), 1_500);
        assert_eq!(minimum_wait_ms(200, 0), 10_000);
        assert_eq!(minimum_wait_ms(200, 499), 10_499);
    }
}
