//! Per-space state: the unit of dispatch. Plain data behind one mutex,
//! and the task that runs passes over it.

use crate::api::{InstanceStatus, Registry, SpaceStatus, WantedSpec};
use crate::assign::Waiter;
use crate::backoff::Backoff;
use crate::clock::Clock;
use crate::instance::{Bound, Instance};
use crate::rollout::Rollout;
use crate::scaler::Budgets;
use crate::session::{RoutingSessionId, Session};
use openseat_exec::set::Backends;
use openseat_exec::{Check, InstanceRef, ProbeResult, Status};
use openseat_telemetry::Metrics;
use openseat_types::api::instances::InstanceState;
use openseat_types::api::spaces::SpaceState;
use openseat_types::error::{ErrorCode, Result};
use openseat_types::event::{Event, EventSink};
use openseat_types::id::{InstanceId, SpaceId};
use openseat_types::ports::{ClaimReason, Signer};
use openseat_types::spec::InstanceMetadata;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;
use tokio::sync::{Notify, watch};

/// The variables that tell an instance of its own whose it is.
pub(crate) const USER_VARIABLE: &str = "OPENSEAT_USER";
pub(crate) const GROUPS_VARIABLE: &str = "OPENSEAT_GROUPS";

/// How many ended instances a space remembers for its status.
const RECENT: usize = 16;
/// How many lines of a failed instance's output a change reports.
const TAIL_LINES: usize = 40;
/// How long to wait before asking again after a failed stop.
const STOP_RETRY_MS: u64 = 5_000;
/// The longest wait before a missing environment is looked for again.
const MISSING_RETRY_MS: u64 = 30_000;

/// What every space shares.
pub(crate) struct Ctx {
    pub backend: Arc<Backends>,
    pub clock: Arc<dyn Clock>,
    pub events: Arc<dyn EventSink>,
    pub signer: Arc<dyn Signer>,
    pub metrics: Option<Metrics>,
    pub options: crate::api::DispatchOptions,
    budgets: Mutex<Budgets>,
    /// The listed instances of spaces whose spec could not be read when
    /// they were adopted, by space, each with the backend that listed it.
    /// They are left running, untouched and counted against their budget,
    /// until their space gets a spec (see [`crate::api::Dispatcher::adopt_with`]).
    pub held_spaces: Mutex<HashMap<SpaceId, Vec<(String, openseat_exec::ListedInstance)>>>,
    /// The spaces a move holds (C57), each with the hold's token and the
    /// version whose instances may start: the move's own deployment's,
    /// once it has one. No other instance of a held space starts.
    pub holds: Mutex<HashMap<SpaceId, (u64, Option<openseat_types::id::VersionId>)>>,
    /// The token of the next hold.
    pub next_hold: AtomicU64,
    /// Backend calls in flight.
    pub in_flight: AtomicUsize,
    /// The adoptions under way: instances were listed and are not yet
    /// counted with their spaces.
    pub adopting: AtomicUsize,
    /// Set when the first adoption has ended: before it nothing is known of
    /// what runs.
    pub adopted: AtomicBool,
    /// Set by `shutdown`.
    pub stopped: AtomicBool,
    /// Set while the node drains (stage 5, piece 5.2e1): nothing starts,
    /// and an instance that is idle is stopped once the other nodes have
    /// replaced it.
    pub draining: AtomicBool,
    /// Asked before an instance is started: no instance starts while it
    /// answers no, as while a Hub may not work for want of its database's
    /// lease (stage 5, C57(3)). What runs keeps running and is served.
    pub start_gate: std::sync::OnceLock<crate::api::StartGate>,
    /// Where places among the nodes of a cluster are asked for (stage 5,
    /// C126(7)). Not set on a database of one Hub: the dispatcher then
    /// decides alone.
    pub placement: std::sync::OnceLock<crate::place::Placed>,
    /// Where the first moving deadline of an instance of a space that one
    /// node holds comes from (stage 5, piece 5.2d3, C75). Not set where
    /// runs have no moving deadline either: on a database of one Hub.
    pub deadline_source: std::sync::OnceLock<crate::api::DeadlineSource>,
    /// Set by a build for testing clusters: an instance of a space on one
    /// node may then run without a deadline. Never set by a release.
    pub one_without_deadline: AtomicBool,
    /// Held shared by a call of the placement that is under way, and
    /// alone by the comparison with what runs.
    pub place_ops: Arc<tokio::sync::RwLock<()>>,
    /// How many pauses of the claims there are
    /// ([`crate::Dispatcher::pause_claims`]).
    pub claims_paused: AtomicUsize,
    /// The state of the random part of the wait before a start for the
    /// minimum.
    pub jitter: AtomicU64,
}

impl Ctx {
    pub fn new(
        backend: Arc<Backends>,
        clock: Arc<dyn Clock>,
        events: Arc<dyn EventSink>,
        signer: Arc<dyn Signer>,
        metrics: Option<Metrics>,
        options: crate::api::DispatchOptions,
        budgets: Budgets,
    ) -> Self {
        Self {
            backend,
            clock,
            events,
            signer,
            metrics,
            options,
            budgets: Mutex::new(budgets),
            held_spaces: Mutex::new(HashMap::new()),
            holds: Mutex::new(HashMap::new()),
            next_hold: AtomicU64::new(1),
            in_flight: AtomicUsize::new(0),
            adopting: AtomicUsize::new(0),
            adopted: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            draining: AtomicBool::new(false),
            start_gate: std::sync::OnceLock::new(),
            placement: std::sync::OnceLock::new(),
            deadline_source: std::sync::OnceLock::new(),
            one_without_deadline: AtomicBool::new(false),
            place_ops: Arc::new(tokio::sync::RwLock::new(())),
            claims_paused: AtomicUsize::new(0),
            jitter: AtomicU64::new(0),
        }
    }

    /// The budgets. Taken only for a moment, and always after a space's
    /// own lock, never before.
    pub fn budgets(&self) -> MutexGuard<'_, Budgets> {
        self.budgets.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// What one instance of `memory` takes of the backend's memory: its
    /// own limit and what the backend adds to every instance (stage 6,
    /// C50: the agent's container of a pod), which is nothing on most
    /// kinds. Every reservation and every release counts it, here and
    /// nowhere else, so that the two always agree.
    fn counted(&self, backend: &str, memory: u64) -> u64 {
        memory.saturating_add(self.backend.instance_memory(backend))
    }

    /// Whether one more instance of `memory` fits the budget of the
    /// backend: the host's, or the backend's own.
    pub fn has_room(&self, backend: &str, memory: u64) -> bool {
        let budget = self.backend.budget_of(backend);
        let memory = self.counted(backend, memory);
        self.budgets().has_room(backend, &budget, memory)
    }

    /// Takes room for one instance on the backend, if there is any.
    pub fn try_reserve(&self, backend: &str, memory: u64) -> bool {
        let budget = self.backend.budget_of(backend);
        let memory = self.counted(backend, memory);
        self.budgets().try_reserve(backend, &budget, memory)
    }

    /// Counts an instance that exists already, whether or not there is
    /// room for it.
    pub fn reserve(&self, backend: &str, memory: u64) {
        let budget = self.backend.budget_of(backend);
        let memory = self.counted(backend, memory);
        self.budgets().reserve(&budget, memory);
    }

    /// Whether the backend could not list its instances yet: nothing
    /// starts on it until it does.
    pub fn is_held(&self, backend: &str) -> bool {
        self.budgets().is_held(backend)
    }

    pub fn release(&self, backend: &str, memory: u64) {
        let budget = self.backend.budget_of(backend);
        let memory = self.counted(backend, memory);
        self.budgets().release(&budget, memory);
    }

    /// The holds. Taken only for a moment, and after a space's own lock,
    /// never before.
    pub fn holds(
        &self,
    ) -> MutexGuard<'_, HashMap<SpaceId, (u64, Option<openseat_types::id::VersionId>)>> {
        self.holds.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether a move holds the space and an instance of `version` may
    /// not start.
    /// Whether an instance may be started now (stage 5, C57(3)): not
    /// while the node drains (piece 5.2e1).
    pub fn may_start(&self) -> bool {
        !self.is_draining() && self.start_gate.get().is_none_or(|gate| gate())
    }

    /// Whether no place may be claimed now. Asked under
    /// [`Ctx::place_ops`].
    pub fn claims_are_paused(&self) -> bool {
        self.claims_paused.load(Ordering::SeqCst) > 0
    }

    /// Whether the node drains (stage 5, piece 5.2e1).
    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::SeqCst)
    }

    pub fn held_back(&self, space: SpaceId, version: openseat_types::id::VersionId) -> bool {
        self.holds()
            .get(&space)
            .is_some_and(|(_, allowed)| *allowed != Some(version))
    }
}

/// A space as the rest of the crate holds it.
pub(crate) struct Shared {
    pub id: SpaceId,
    core: Mutex<SpaceCore>,
    wake: Notify,
    /// Pokes made, and pokes the task has acted on.
    pokes: AtomicU64,
    handled: AtomicU64,
    /// The passes the space's task has made, for tests.
    passes: AtomicU64,
    /// Becomes true when a removed space has no instance left.
    pub gone: watch::Sender<bool>,
    /// The checks that are under way, by instance: a stop of the
    /// instance ends its check, whose answer nobody waits for any more.
    checks: Mutex<std::collections::HashMap<InstanceId, tokio::task::AbortHandle>>,
}

impl Shared {
    pub fn new(id: SpaceId, ctx: Arc<Ctx>) -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            id,
            core: Mutex::new(SpaceCore::new(id, ctx, me.clone())),
            wake: Notify::new(),
            pokes: AtomicU64::new(0),
            handled: AtomicU64::new(0),
            passes: AtomicU64::new(0),
            gone: watch::channel(false).0,
            checks: Mutex::default(),
        })
    }

    /// The space's data. Never held across an await.
    pub fn lock(&self) -> MutexGuard<'_, SpaceCore> {
        // A panic elsewhere must not stop the space from being served.
        self.core.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Asks the space's task for a pass now.
    pub fn poke(&self) {
        self.pokes.fetch_add(1, Ordering::SeqCst);
        self.wake.notify_one();
    }

    /// The passes the space's task has made.
    #[doc(hidden)]
    pub fn passes(&self) -> u64 {
        self.passes.load(Ordering::SeqCst)
    }

    pub fn is_settled(&self) -> bool {
        self.handled.load(Ordering::SeqCst) == self.pokes.load(Ordering::SeqCst)
    }
}

/// Something to ask of the backend, decided under the lock and done
/// outside it.
pub(crate) enum Effect {
    Start {
        instance: InstanceId,
        spec: Arc<WantedSpec>,
        started_at: i64,
        /// The user the instance is for (`identity = "start"`).
        bound: Option<Bound>,
        /// Why a place is asked for it, where places are asked for.
        reason: ClaimReason,
    },
    /// A call of the placement (stage 5, piece 5.2c1).
    Place(crate::place::PlaceCall),
    /// Ask for the status, and with `probe` also make a readiness check.
    Check {
        instance: InstanceRef,
        probe: Option<Check>,
    },
    /// Stop the instance. With `tail`, read its last output first.
    Stop {
        instance: InstanceRef,
        grace: Duration,
        tail: bool,
    },
}

/// What the backend answered.
pub(crate) enum Outcome {
    Started {
        instance: InstanceId,
        result: Result<()>,
        /// A deadline was armed for it as it started (piece 5.2d3).
        armed: bool,
    },
    Checked {
        instance: InstanceId,
        status: Result<Status>,
        probe: Option<ProbeResult>,
    },
    Stopped {
        instance: InstanceId,
        result: Result<()>,
        tail: Vec<String>,
    },
    /// The start got no place: the backend was not asked.
    Unplaced {
        instance: InstanceId,
        reason: ClaimReason,
        /// The number the place was asked for with.
        wanted: i64,
    },
    /// What a call of the placement answered.
    Placed(crate::place::PlaceAnswer),
    /// The start of a user's own instance got no place: that user's row
    /// among the nodes names another one (stage 5, piece 5.2c2).
    Elsewhere { instance: InstanceId },
    /// The start got no place: another node holds the space (C75). The
    /// holder's name, as the balancer's cookie names it.
    Held {
        instance: InstanceId,
        holder: String,
    },
}

/// The data of one space.
pub(crate) struct SpaceCore {
    pub ctx: Arc<Ctx>,
    pub space: SpaceId,
    pub me: Weak<Shared>,
    /// The space's name, once a spec has told it.
    pub name: Option<String>,
    /// What the space wants to run.
    pub current: Option<Arc<WantedSpec>>,
    /// Counts the specs the space has wanted. An instance takes new work
    /// only while its generation is the space's.
    pub generation: u64,
    pub instances: BTreeMap<InstanceId, Instance>,
    pub recent: VecDeque<InstanceStatus>,
    pub sessions: HashMap<RoutingSessionId, Session>,
    pub leases: HashMap<u64, crate::assign::LeaseRecord>,
    pub next_id: u64,
    pub waiters: VecDeque<Waiter>,
    /// Browsers on the starting page, each with the time it stops
    /// counting.
    pub page_demand: HashMap<String, u64>,
    pub rollout: Option<Rollout>,
    pub backoff: Backoff,
    /// The scaler wanted to start an instance and the host budget had no
    /// room.
    pub node_blocked: bool,
    /// The set of backends refused the last start before any backend was
    /// asked (the backend is stopped or missing, or lacks a protection it
    /// requires): no instance starts before `until`, and requests are
    /// answered with that refusal's code meanwhile.
    pub refused: Option<crate::instance::Refused>,
    /// How many starts in a row found the environment missing.
    pub missing_in_a_row: u32,
    pub removed: bool,
    pub halted: bool,
    pub effects: Vec<Effect>,
    /// The newest generation of which an instance has become ready.
    pub proven: u64,
    /// One instance per user: the users that wait for an instance to be
    /// started for them, in the order they arrived.
    pub arrivals: Vec<crate::per_user::Arrival>,
    /// One instance per user: users whose instance did not start, and
    /// what to tell them when they ask again.
    pub start_failures: HashMap<openseat_types::id::UserId, crate::per_user::StartFailure>,
    /// One instance per user: the crashes of each user's own instances,
    /// counted apart once the spec has been seen to work. See
    /// [`SpaceCore::crash_is_the_user_s`].
    pub user_backoff: HashMap<openseat_types::id::UserId, Backoff>,
    /// Places (stage 5, piece 5.2c1). No start for demand is tried
    /// before this, after one that got no place.
    pub unplaced_until: u64,
    /// The name of the node that held the space when this node last
    /// asked for a place, and until when it is believed (C75, C98).
    pub held_by: Option<(String, u64)>,
    /// The instance whose stop for being idle is being asked about.
    pub shrinking: Option<InstanceId>,
    /// That instance ended before the answer came.
    pub shrunk_gone: bool,
    /// The calls under way that stamp places anew. An instance is not
    /// asked about meanwhile: the store would look for its place at a
    /// number it may have left.
    pub restamping: u32,
    /// The versions and numbers whose places are stamped anew once the
    /// question about `shrinking` is answered, for the same reason.
    pub restamp_after: BTreeSet<(openseat_types::id::VersionId, i64)>,
    /// When places whose stamping anew got no answer are stamped again.
    pub restamp_again: Option<u64>,
    /// The places given up and not yet given back to the store, by version
    /// and number: the comparison counts them as running (C131(2)).
    pub backs_owed: BTreeMap<
        (
            openseat_types::id::VersionId,
            i64,
            Option<openseat_types::id::UserId>,
        ),
        u32,
    >,
    /// A scaling down is not asked about again before this.
    pub shrink_again: u64,
    /// The number and the minimum last declared.
    pub declared: Option<(i64, u32)>,
    /// When a declaration that failed is made again.
    pub declare_again: Option<u64>,
    /// The space was told to be below its minimum.
    pub short: Option<crate::place::Short>,
    /// Since when the poll has told this node, without a break, that the
    /// space is below its minimum (C166).
    pub short_seen: Option<crate::place::ShortSeen>,
    /// Counts the events written, which is to say the transitions made.
    transitions: std::cell::Cell<u64>,
}

impl SpaceCore {
    fn new(space: SpaceId, ctx: Arc<Ctx>, me: Weak<Shared>) -> Self {
        let o = &ctx.options;
        let ms = |d: Duration| u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
        let backoff = Backoff::new(
            o.crash_threshold,
            ms(o.crash_window),
            ms(o.backoff_initial),
            ms(o.backoff_max),
        );
        Self {
            ctx,
            space,
            me,
            name: None,
            current: None,
            generation: 0,
            instances: BTreeMap::new(),
            recent: VecDeque::new(),
            sessions: HashMap::new(),
            leases: HashMap::new(),
            next_id: 1,
            waiters: VecDeque::new(),
            page_demand: HashMap::new(),
            rollout: None,
            backoff,
            node_blocked: false,
            refused: None,
            missing_in_a_row: 0,
            removed: false,
            halted: false,
            effects: Vec::new(),
            proven: 0,
            arrivals: Vec::new(),
            start_failures: HashMap::new(),
            user_backoff: HashMap::new(),
            unplaced_until: 0,
            held_by: None,
            shrinking: None,
            shrunk_gone: false,
            restamping: 0,
            restamp_after: BTreeSet::new(),
            restamp_again: None,
            backs_owed: BTreeMap::new(),
            shrink_again: 0,
            declared: None,
            declare_again: None,
            short: None,
            short_seen: None,
            transitions: std::cell::Cell::new(0),
        }
    }

    /// Says that something moved without an event, so that the pass
    /// looks again.
    pub(crate) fn moved(&self) {
        self.transitions.set(self.transitions.get() + 1);
    }

    /// Forgets an instance that never ran: its start got no place. The
    /// budget's room is given back, and no line is kept for the status.
    pub(crate) fn forget(&mut self, id: &InstanceId) {
        if let Some(instance) = self.instances.remove(id) {
            self.ctx.release(&instance.backend, instance.memory);
            self.moved();
        }
    }

    /// Writes an event about the space.
    pub fn event(&self, kind: &str, reason: Option<ErrorCode>, detail: serde_json::Value) {
        let mut event = Event::new(kind, self.ctx.clock.wall_ms())
            .space(self.space)
            .detail(detail);
        if let Some(reason) = reason {
            event = event.reason(reason);
        }
        self.transitions.set(self.transitions.get() + 1);
        self.ctx.events.record(event);
    }

    /// One pass: let time act on sessions and instances, move a change
    /// along, scale, and hand free slots to those waiting. Returns how
    /// long the space may be left alone, or `None` when only a poke needs
    /// to wake it.
    pub fn step(&mut self, now: u64) -> Option<Duration> {
        if self.halted {
            return None;
        }
        // One transition can make the next one due at once: an idle
        // instance drains, and a drained one stops. Repeat until nothing
        // moves, so that no timeout waits for further ticks.
        for _ in 0..4 {
            let before = self.transitions.get();
            self.prune_waiting(now);
            self.expire_sessions(now);
            self.advance_instances(now);
            self.advance_rollout(now);
            self.advance_places(now);
            if self.ctx.is_draining() {
                // Nothing starts; what is idle goes (piece 5.2e1).
                self.scale_draining(now);
                if self.per_user() {
                    self.grant_user_waiters(now);
                } else {
                    self.grant_waiters(now);
                }
            } else if self.per_user() {
                self.scale_per_user(now);
                self.grant_user_waiters(now);
            } else {
                self.scale(now);
                self.grant_waiters(now);
            }
            if self.transitions.get() == before {
                break;
            }
        }
        self.publish_metrics();
        self.next_wake()
    }

    fn next_wake(&self) -> Option<Duration> {
        let at_rest = self.instances.is_empty()
            && self.sessions.is_empty()
            && self.waiters.is_empty()
            && self.page_demand.is_empty()
            && self.arrivals.is_empty()
            && self.start_failures.is_empty()
            && self.user_backoff.is_empty()
            && self.rollout.is_none()
            && !self.backoff.is_active()
            && !self.node_blocked
            && self.refused.is_none()
            && self.short.is_none()
            && self.declare_again.is_none();
        if at_rest {
            return None;
        }
        // Readiness is checked at the pace the plan asks for, which may
        // be faster than the tick.
        let probe = self
            .instances
            .values()
            .filter(|i| i.state == InstanceState::Starting)
            .filter_map(|i| self.spec_of(i))
            .map(|spec| crate::instance::probe_interval(&spec.readiness))
            .min();
        let tick = self.ctx.options.tick;
        // The wait before a start for the minimum may end before the
        // next tick.
        let tick = self.place_wake().map_or(tick, |at| at.min(tick));
        Some(
            probe
                .map_or(tick, |p| p.min(tick))
                .max(Duration::from_millis(10)),
        )
    }

    /// Stops everything, for a space that is being deleted.
    pub fn remove(&mut self, now: u64) {
        self.removed = true;
        self.cancel_rollout(ErrorCode::SpaceNotDeployed, "the space was removed", now);
        let ids: Vec<_> = self.instances.keys().cloned().collect();
        for id in ids {
            self.stop(&id, "space_removed", now);
        }
        self.refuse_waiters(ErrorCode::SpaceNotDeployed, "the space was removed");
        self.page_demand.clear();
        self.arrivals.clear();
        self.start_failures.clear();
        self.user_backoff.clear();
    }

    /// Stops dispatching and leaves the instances alone, for a Hub that
    /// is about to exit.
    pub fn halt(&mut self) {
        self.halted = true;
        // Dropping the sender ends the change as interrupted.
        self.rollout = None;
        self.refuse_waiters(
            ErrorCode::SpaceAtCapacity,
            "the Hub is restarting; try again in a moment",
        );
        self.effects.clear();
    }

    pub fn status(&self) -> SpaceStatus {
        let slots = self.slots_per_instance();
        let mut instances: Vec<InstanceStatus> = self
            .instances
            .values()
            .map(|i| self.instance_status(i, slots))
            .collect();
        instances.extend(self.recent.iter().rev().cloned());
        let ready: Vec<_> = self
            .instances
            .values()
            .filter(|i| i.state == InstanceState::Ready && self.takes_new_work(i))
            .collect();
        let slots_total = slots.saturating_mul(u32::try_from(ready.len()).unwrap_or(u32::MAX));
        let in_use: u32 = self.instances.values().map(|i| i.in_use).sum();
        let free = ready.iter().any(|i| i.in_use < slots);
        let starting = self
            .instances
            .values()
            .any(|i| i.state == InstanceState::Starting);
        let state = if self.removed {
            SpaceState::NotDeployed
        } else if self.current.is_none() {
            // A first deployment is under way, or there is nothing.
            if self.rollout.is_some() {
                SpaceState::Starting
            } else {
                SpaceState::NotDeployed
            }
        } else if self.backoff.is_active() {
            SpaceState::CrashLoop
        } else if !ready.is_empty() {
            if free || starting || self.can_grow() {
                SpaceState::Serving
            } else {
                SpaceState::AtCapacity
            }
        } else if starting {
            SpaceState::Starting
        } else {
            SpaceState::Idle
        };
        let wall = self.ctx.clock.wall_ms();
        let now = self.ctx.clock.now();
        SpaceStatus {
            space: self.space,
            state,
            spec_hash: self.current.as_ref().map(|s| s.spec_hash.clone()),
            version_id: self.current.as_ref().map(|s| s.version_id),
            environment_tree: self
                .current
                .as_ref()
                .and_then(|s| s.environment_tree.clone()),
            memory: self.current.as_ref().map(|s| s.settings.memory),
            volumes: self
                .current
                .as_ref()
                .map(|s| s.template.volumes())
                .unwrap_or_default(),
            instances,
            slots_in_use: in_use,
            slots_total,
            waiting: u32::try_from(self.waiting()).unwrap_or(u32::MAX),
            sessions: u32::try_from(self.sessions.len()).unwrap_or(u32::MAX),
            changing: self.rollout.is_some(),
            next_probe_at: self.backoff.next_probe().map(|at| {
                wall.saturating_add(i64::try_from(at.saturating_sub(now)).unwrap_or(i64::MAX))
            }),
        }
    }

    pub fn slots_per_instance(&self) -> u32 {
        self.current
            .as_ref()
            .map_or(0, |s| s.settings.slots_per_instance)
    }

    pub fn instance_status(&self, i: &Instance, slots: u32) -> InstanceStatus {
        InstanceStatus {
            id: i.id.clone(),
            state: i.state,
            version_id: i.version_id,
            version: i.spec.as_ref().map(|s| s.version),
            slots_in_use: i.in_use,
            slots,
            started_at: i.started_wall,
            spec_current: i.generation == self.generation,
            user: i.user,
            environment_tree: i.spec.as_ref().and_then(|s| s.environment_tree.clone()),
            memory: i.spec.as_ref().map(|s| s.settings.memory),
            volumes: i.spec.as_ref().map(|s| s.template.volumes()),
        }
    }

    /// Forgets an instance that has ended, keeping a line for the status.
    pub fn retire(&mut self, id: &InstanceId, state: InstanceState) {
        let Some(mut instance) = self.instances.remove(id) else {
            return;
        };
        instance.state = state;
        instance.in_use = 0;
        self.ctx.release(&instance.backend, instance.memory);
        self.give_back(id, instance.version_id, instance.place, instance.user);
        let status = self.instance_status(&instance, self.slots_per_instance());
        self.recent.push_back(status);
        while self.recent.len() > RECENT {
            self.recent.pop_front();
        }
    }

    fn publish_metrics(&self) {
        let (Some(metrics), Some(name)) = (&self.ctx.metrics, &self.name) else {
            return;
        };
        const STATES: [(InstanceState, &str); 4] = [
            (InstanceState::Starting, "starting"),
            (InstanceState::Ready, "ready"),
            (InstanceState::Draining, "draining"),
            (InstanceState::Stopping, "stopping"),
        ];
        for (state, text) in STATES {
            let count = self.instances.values().filter(|i| i.state == state).count();
            metrics.set_instances(name, text, count as u64);
        }
        let slots = u64::from(self.slots_per_instance());
        let ready = self
            .instances
            .values()
            .filter(|i| i.state == InstanceState::Ready)
            .count() as u64;
        let in_use: u64 = self.instances.values().map(|i| u64::from(i.in_use)).sum();
        metrics.set_slots(name, in_use, slots * ready, self.waiting());
    }

    /// Checks that the slot counts agree with the sessions and leases
    /// that hold the slots.
    pub fn check_invariants(&self) -> std::result::Result<(), String> {
        let session_unit = self
            .current
            .as_ref()
            .is_some_and(|s| s.slot_unit == openseat_types::plan::SlotUnit::Session);
        let slots = self.slots_per_instance();
        for (id, instance) in &self.instances {
            let held = if session_unit {
                self.sessions.values().filter(|s| &s.instance == id).count()
            } else {
                self.leases
                    .values()
                    .filter(|l| &l.instance == id && l.holds_slot)
                    .count()
            };
            if instance.in_use as usize != held {
                return Err(format!(
                    "instance {id} counts {} slots in use but {held} are held",
                    instance.in_use
                ));
            }
            let serving = matches!(
                instance.state,
                InstanceState::Ready | InstanceState::Draining
            );
            if !serving && instance.in_use != 0 {
                return Err(format!(
                    "instance {id} is {:?} and has {} slots in use",
                    instance.state, instance.in_use
                ));
            }
            if instance.adopted_wall.is_none() && instance.in_use > slots {
                return Err(format!(
                    "instance {id} has {} of {slots} slots in use",
                    instance.in_use
                ));
            }
        }
        for lease in self.leases.values() {
            let serving = self
                .instances
                .get(&lease.instance)
                .is_some_and(|i| matches!(i.state, InstanceState::Ready | InstanceState::Draining));
            if !serving {
                return Err(format!(
                    "a lease names instance {} which does not serve",
                    lease.instance
                ));
            }
        }
        for session in self.sessions.values() {
            if let Some(owner) = self.instances.get(&session.instance).and_then(|i| i.user)
                && session.user != Some(owner)
            {
                return Err(format!(
                    "instance {} was started for one user and holds a session of another",
                    session.instance
                ));
            }
            if !self.instances.contains_key(&session.instance) {
                return Err(format!(
                    "a session names instance {} which is gone",
                    session.instance
                ));
            }
        }
        Ok(())
    }
}

/// The task of one space: a pass whenever it is poked or its time comes.
pub(crate) async fn drive(shared: Arc<Shared>, ctx: Arc<Ctx>, registry: Weak<Registry>) {
    loop {
        let seen = shared.pokes.load(Ordering::SeqCst);
        if ctx.stopped.load(Ordering::SeqCst) {
            shared.handled.store(seen, Ordering::SeqCst);
            break;
        }
        shared.passes.fetch_add(1, Ordering::SeqCst);
        let (effects, wake, gone) = {
            let mut core = shared.lock();
            let wake = core.step(ctx.clock.now());
            let gone = core.removed && core.instances.is_empty();
            (std::mem::take(&mut core.effects), wake, gone)
        };
        for effect in effects {
            ctx.in_flight.fetch_add(1, Ordering::SeqCst);
            let flying = InFlight {
                ctx: Arc::clone(&ctx),
                shared: Arc::clone(&shared),
            };
            let checked = match &effect {
                Effect::Check { instance, .. } => Some(instance.instance_id.clone()),
                Effect::Stop { instance, .. } => {
                    let under_way = shared
                        .checks
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&instance.instance_id);
                    if let Some(check) = under_way {
                        check.abort();
                    }
                    None
                }
                Effect::Start { .. } | Effect::Place(_) => None,
            };
            let task = tokio::spawn(run_effect(flying, effect));
            if let Some(instance) = checked {
                shared
                    .checks
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(instance, task.abort_handle());
            }
        }
        shared.handled.store(seen, Ordering::SeqCst);
        if gone {
            if let Some(registry) = registry.upgrade() {
                let mut registry = registry.lock().unwrap_or_else(|e| e.into_inner());
                if registry
                    .get(&shared.id)
                    .is_some_and(|found| Arc::ptr_eq(found, &shared))
                {
                    registry.remove(&shared.id);
                }
            }
            shared.gone.send_replace(true);
            break;
        }
        match wake {
            Some(after) => {
                tokio::select! {
                    () = shared.wake.notified() => {}
                    () = ctx.clock.sleep(after) => {}
                }
            }
            None => shared.wake.notified().await,
        }
    }
}

/// One backend call that is under way. When it ends, by its answer or
/// because it was given up, the space is poked and the call stops
/// counting.
struct InFlight {
    ctx: Arc<Ctx>,
    shared: Arc<Shared>,
}

impl Drop for InFlight {
    fn drop(&mut self) {
        // Poke before the call stops counting as in flight, so that the
        // dispatcher never looks settled in between.
        self.shared.poke();
        self.ctx.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Arms the first moving deadline of an instance that has just started,
/// when its space is kept on one node and the backend stops at a deadline
/// (C75, piece 5.2d3). Whether a deadline is armed. Nothing is armed for
/// another space's instance, or before the Hub has sent a heartbeat.
async fn first_deadline(ctx: &Ctx, spec: &crate::api::WantedSpec, instance: &InstanceId) -> bool {
    if spec.settings.nodes != openseat_types::settings::Nodes::One
        || !ctx.backend.moves_deadline(&spec.backend)
    {
        return false;
    }
    let Some((deadline, grace)) = ctx.deadline_source.get().and_then(|source| source()) else {
        return false;
    };
    let target = openseat_exec::InstanceRef::new(instance.clone());
    match ctx
        .backend
        .move_instance_deadline(&spec.backend, &target, deadline, grace)
        .await
    {
        Ok(openseat_exec::backend::DeadlineSet::Armed) => true,
        Ok(openseat_exec::backend::DeadlineSet::NotGoing) => false,
        // The next round asks again and says why, if it is refused again.
        Err(_) => false,
    }
}

/// Whether an instance of this space must carry a deadline from its start:
/// a space kept on one node, where places are asked for among the nodes of a
/// cluster (C75, C141(1), piece 5.2d3). Such an instance is never left
/// running without one, because another node may claim the space after the
/// wait.
fn must_be_armed(ctx: &Ctx, spec: &crate::api::WantedSpec) -> bool {
    spec.settings.nodes == openseat_types::settings::Nodes::One
        && ctx.placement.get().is_some()
        && !ctx.one_without_deadline.load(Ordering::SeqCst)
}

/// The refusal of a start that could not carry a deadline: nothing is
/// started and no place is claimed, so the node does not hold the space.
/// A backend that cannot arm one cannot serve a space on one node in a
/// cluster (fails closed).
fn cannot_hold_alone(ctx: &Ctx, spec: &crate::api::WantedSpec) -> Option<openseat_types::Error> {
    if !must_be_armed(ctx, spec) {
        return None;
    }
    let refuse = |message: &str| {
        openseat_exec::error::mark_not_started(openseat_types::Error::new(
            ErrorCode::BackendRuntimeUnavailable,
            message,
        ))
    };
    if !ctx.backend.moves_deadline(&spec.backend) {
        return Some(refuse(
            "the backend cannot stop an instance at a deadline, so it cannot serve a space on \
             one node in a cluster",
        ));
    }
    if !ctx.backend.arms_new_instances(&spec.backend) {
        return Some(refuse(
            "the backend cannot give a new instance a deadline now (its agent image is older \
             than the Hub), so it cannot start a space on one node",
        ));
    }
    if ctx
        .deadline_source
        .get()
        .and_then(|source| source())
        .is_none()
    {
        return Some(refuse(
            "no deadline can be given to the instance of a space on one node yet",
        ));
    }
    None
}

/// Makes one backend call and applies its result.
async fn run_effect(flying: InFlight, effect: Effect) {
    let ctx = Arc::clone(&flying.ctx);
    let shared = Arc::clone(&flying.shared);
    let checked = match &effect {
        Effect::Check { instance, .. } => Some(instance.instance_id.clone()),
        _ => None,
    };
    // A call of the placement is applied under the guard it was made
    // under, so that the comparison with what runs sees none half done.
    let mut place_guard = None;
    let outcome = match effect {
        Effect::Start {
            instance,
            spec,
            started_at,
            bound,
            reason,
        } => 'start: {
            if let Some(error) = cannot_hold_alone(&ctx, &spec) {
                break 'start Outcome::Started {
                    instance,
                    result: Err(error),
                    armed: false,
                };
            }
            // The place first, where places are asked for: the backend
            // is asked only for an instance that has one.
            let mut held = None;
            let (may, elsewhere) = match ctx.placement.get() {
                Some(placed) => {
                    match crate::place::claim_for_start(
                        &ctx, &shared, placed, &instance, &spec, reason,
                    )
                    .await
                    {
                        crate::place::StartPlace::Placed(guard) => {
                            place_guard = Some(guard);
                            (true, false)
                        }
                        crate::place::StartPlace::None => (false, false),
                        crate::place::StartPlace::Elsewhere => (false, true),
                        crate::place::StartPlace::Held(holder) => {
                            held = Some(holder);
                            (false, false)
                        }
                    }
                }
                None => (true, false),
            };
            if may {
                // The place is held from here; the start is not made
                // under the guard.
                place_guard = None;
                // A kind that can makes the first deadline part of the
                // start (podman writes its file before the container is).
                if must_be_armed(&ctx, &spec)
                    && let Some((deadline, grace)) =
                        ctx.deadline_source.get().and_then(|source| source())
                {
                    ctx.backend
                        .deadline_before_start(&spec.backend, &instance, deadline, grace);
                }
                let mut result = match build_spec(&spec, shared.id, &instance, started_at, bound) {
                    Ok(built) => ctx.backend.start_on(&spec.backend, built).await.map(|_| ()),
                    Err(e) => Err(e),
                };
                // An instance of a space that one node holds has its first
                // deadline as soon as it runs (C75). Where the space must be
                // armed, an instance whose arming is not answered `Armed`
                // is stopped at once: it fails closed (C141(1)).
                let armed = result.is_ok() && first_deadline(&ctx, &spec, &instance).await;
                if result.is_ok() && !armed && must_be_armed(&ctx, &spec) {
                    let target = openseat_exec::InstanceRef::new(instance.clone());
                    // The stop's own answer goes into the failure the event
                    // carries. The instance stays on the books, and so does
                    // its place, until a stop is confirmed: the crash path
                    // stops it again.
                    let message = match ctx.backend.stop(&target, std::time::Duration::ZERO).await {
                        Ok(()) => "the instance of a space on one node could not be given a \
                                   deadline, and was stopped"
                            .to_owned(),
                        Err(e) => format!(
                            "the instance of a space on one node could not be given a \
                             deadline, and its stop failed ({}); it is stopped again",
                            e.message
                        ),
                    };
                    result = Err(openseat_types::Error::new(
                        ErrorCode::BackendRuntimeUnavailable,
                        message,
                    ));
                }
                Outcome::Started {
                    instance,
                    result,
                    armed,
                }
            } else if elsewhere {
                Outcome::Elsewhere { instance }
            } else if let Some(holder) = held {
                Outcome::Held { instance, holder }
            } else {
                Outcome::Unplaced {
                    instance,
                    reason,
                    wanted: spec.wanted,
                }
            }
        }
        Effect::Place(call) => match ctx.placement.get() {
            Some(placed) => {
                let (answer, guard) = crate::place::call(&ctx, &shared, placed, call).await;
                place_guard = guard;
                Outcome::Placed(answer)
            }
            None => Outcome::Placed(crate::place::PlaceAnswer {
                call,
                answer: crate::place::Answered::Nothing,
            }),
        },
        Effect::Check { instance, probe } => {
            let status = ctx.backend.status(&instance).await;
            let probe = match (&status, probe) {
                (Ok(status), Some(check)) if !status.is_exited() => {
                    Some(ctx.backend.probe(&instance, &check).await)
                }
                _ => None,
            };
            Outcome::Checked {
                instance: instance.instance_id,
                status,
                probe,
            }
        }
        Effect::Stop {
            instance,
            grace,
            tail,
        } => {
            let tail = if tail {
                last_output(&ctx, &instance).await
            } else {
                Vec::new()
            };
            let result = ctx.backend.stop(&instance, grace).await;
            Outcome::Stopped {
                instance: instance.instance_id,
                result,
                tail,
            }
        }
    };
    if let Some(instance) = checked {
        shared
            .checks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&instance);
    }
    {
        let mut core = shared.lock();
        let now = ctx.clock.now();
        core.apply(outcome, now);
    }
    drop(place_guard);
    drop(flying);
}

async fn last_output(ctx: &Ctx, instance: &InstanceRef) -> Vec<String> {
    let Ok(stream) = ctx.backend.logs(instance, 0, false).await else {
        return Vec::new();
    };
    let lines = stream.collect().await;
    let skip = lines.len().saturating_sub(TAIL_LINES);
    lines.into_iter().skip(skip).map(|l| l.text).collect()
}

/// The spec of one instance: what the template makes, with the parts the
/// dispatcher is responsible for written over it.
fn build_spec(
    spec: &WantedSpec,
    space: SpaceId,
    instance: &InstanceId,
    started_at: i64,
    bound: Option<Bound>,
) -> Result<openseat_types::spec::InstanceSpec> {
    let mut built = spec.template.instance_spec(instance)?;
    // Nothing but the dispatcher says whose instance this is: a value a
    // template or a publisher put under these names is removed.
    built.env.remove(USER_VARIABLE);
    built.env.remove(GROUPS_VARIABLE);
    if let Some(bound) = &bound {
        built
            .env
            .insert(USER_VARIABLE.to_owned(), bound.name.clone());
        built
            .env
            .insert(GROUPS_VARIABLE.to_owned(), bound.groups.join(","));
    }
    built.instance_id = instance.clone();
    built.space_id = space;
    built.version_id = spec.version_id;
    built.metadata = InstanceMetadata {
        instance_id: instance.clone(),
        space_id: space,
        version_id: spec.version_id,
        spec_hash: spec.spec_hash.clone(),
        started_at,
        user_id: bound.map(|b| b.user),
    };
    Ok(built)
}

pub(crate) const fn stop_retry_ms() -> u64 {
    STOP_RETRY_MS
}

/// How long to wait after `tries` starts in a row found the environment
/// missing: short at first, since a shared directory may only be away for a
/// moment, and longer for one that stays away, since a space with a minimum
/// of instances asks without end.
pub(crate) fn missing_retry_ms(tries: u32) -> u64 {
    let doubled = STOP_RETRY_MS.saturating_mul(1 << tries.saturating_sub(1).min(8));
    doubled.min(MISSING_RETRY_MS)
}
