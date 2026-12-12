//! The scaler rule, the host budget, and draining what is no longer needed.

use crate::instance::Role;
use crate::space::SpaceCore;
use openseat_exec::set::Budget;
use openseat_types::api::instances::InstanceState;
use openseat_types::settings::EffectiveSettings;
use std::collections::{HashMap, HashSet};

/// How many instances a space wants: enough for the slots in use, the
/// waiting requests and the spare slots, within its minimum and maximum.
pub(crate) fn wanted_instances(slots_in_use: u64, waiting: u64, s: &EffectiveSettings) -> u64 {
    let slots = u64::from(s.slots_per_instance.max(1));
    let demand = slots_in_use + waiting + u64::from(s.spare_slots);
    let max = u64::from(s.max_instances);
    // A minimum above the maximum is refused when settings are resolved;
    // should one arrive all the same, the maximum wins.
    demand
        .div_ceil(slots)
        .max(u64::from(s.min_instances))
        .min(max)
}

/// A budget for instances and their memory: the host's, shared by every
/// space on a backend that counts against it, or a backend's own.
#[derive(Debug)]
pub(crate) struct HostBudget {
    max_instances: u64,
    max_memory: Option<u64>,
    instances: u64,
    memory: u64,
}

impl HostBudget {
    pub fn new(max_instances: u32, max_memory: Option<u64>) -> Self {
        Self {
            max_instances: u64::from(max_instances),
            max_memory,
            instances: 0,
            memory: 0,
        }
    }

    pub fn has_room(&self, memory: u64) -> bool {
        self.instances < self.max_instances
            && self
                .max_memory
                .is_none_or(|max| self.memory.saturating_add(memory) <= max)
    }

    /// Takes room for one instance, if there is any.
    pub fn try_reserve(&mut self, memory: u64) -> bool {
        if !self.has_room(memory) {
            return false;
        }
        self.reserve(memory);
        true
    }

    /// Counts an instance that exists already, such as an adopted one,
    /// whether or not the budget has room for it.
    pub fn reserve(&mut self, memory: u64) {
        self.instances += 1;
        self.memory = self.memory.saturating_add(memory);
    }

    pub fn release(&mut self, memory: u64) {
        self.instances = self.instances.saturating_sub(1);
        self.memory = self.memory.saturating_sub(memory);
    }

    pub fn instances(&self) -> u64 {
        self.instances
    }
}

/// Every budget instances are counted against: the host's, shared by the
/// backends that declare `host` capacity, and one per backend that
/// declares its own (C26). A backend whose instances are held, because it
/// could not list them at start, has no room until it lists.
#[derive(Debug)]
pub(crate) struct Budgets {
    host: HostBudget,
    own: HashMap<String, HostBudget>,
    held: HashSet<String>,
}

impl Budgets {
    pub fn new(host: HostBudget, own: HashMap<String, HostBudget>) -> Self {
        Self {
            host,
            own,
            held: HashSet::new(),
        }
    }

    /// The budget of `budget`. A backend of its own that has no limits in
    /// the options has no room: nothing is counted against limits nobody
    /// set.
    fn of(&mut self, budget: &Budget) -> Option<&mut HostBudget> {
        match budget {
            Budget::Host => Some(&mut self.host),
            Budget::Own(name) => self.own.get_mut(name),
        }
    }

    pub fn has_room(&mut self, backend: &str, budget: &Budget, memory: u64) -> bool {
        !self.held.contains(backend) && self.of(budget).is_some_and(|b| b.has_room(memory))
    }

    pub fn try_reserve(&mut self, backend: &str, budget: &Budget, memory: u64) -> bool {
        !self.held.contains(backend) && self.of(budget).is_some_and(|b| b.try_reserve(memory))
    }

    pub fn reserve(&mut self, budget: &Budget, memory: u64) {
        if let Some(b) = self.of(budget) {
            b.reserve(memory);
        }
    }

    pub fn release(&mut self, budget: &Budget, memory: u64) {
        if let Some(b) = self.of(budget) {
            b.release(memory);
        }
    }

    pub fn host_instances(&self) -> u64 {
        self.host.instances()
    }

    /// Whether the host's own budget has room for one more instance,
    /// whatever its memory (stage 5, piece 5.2c2): what a node publishes
    /// as `can_start`.
    pub fn host_has_room(&self) -> bool {
        self.host.has_room(0)
    }

    pub fn hold(&mut self, backend: &str) {
        self.held.insert(backend.to_owned());
    }

    pub fn release_hold(&mut self, backend: &str) {
        self.held.remove(backend);
    }

    /// Whether the backend's instances are held: it could not list them.
    pub fn is_held(&self, backend: &str) -> bool {
        self.held.contains(backend)
    }

    pub fn held(&self) -> Vec<String> {
        let mut held: Vec<String> = self.held.iter().cloned().collect();
        held.sort();
        held
    }
}

impl SpaceCore {
    /// Slots in use on the instances that take new work.
    pub(crate) fn slots_in_use(&self) -> u64 {
        self.instances
            .values()
            .filter(|i| self.takes_part(i))
            .map(|i| u64::from(i.in_use))
            .sum()
    }

    /// Requests and new sessions waiting for a slot.
    pub(crate) fn waiting(&self) -> u64 {
        (self.waiters.len() + self.page_demand.len()) as u64
    }

    /// Instances the scaler counts as "have": starting or ready, and of
    /// the spec the space wants.
    pub(crate) fn have(&self) -> u64 {
        self.instances
            .values()
            .filter(|i| self.takes_part(i))
            .count() as u64
    }

    fn takes_part(&self, i: &crate::instance::Instance) -> bool {
        self.takes_new_work(i) && matches!(i.state, InstanceState::Starting | InstanceState::Ready)
    }

    /// Whether the instance is of a spec that still takes new work. With
    /// one instance per user, a user's instance of an earlier spec does
    /// until that user has no open session.
    pub(crate) fn takes_new_work(&self, i: &crate::instance::Instance) -> bool {
        i.generation == self.generation || (self.per_user() && i.user.is_some())
    }

    /// Whether a further instance could start now.
    pub(crate) fn can_grow(&self) -> bool {
        let Some(spec) = &self.current else {
            return false;
        };
        if self.removed
            || self.backoff.is_active()
            || self.refused.is_some()
            || self.ctx.held_back(self.space, spec.version_id)
            || !self.ctx.may_start()
        {
            return false;
        }
        self.have() < u64::from(spec.settings.max_instances)
            && self
                .ctx
                .has_room(&spec.backend, spec.settings.memory.as_bytes())
    }

    /// One pass in place of the scaler while the node drains (stage 5,
    /// piece 5.2e1, §7): nothing starts, and each instance that is ready
    /// and has no session is drained, as an idle one is, once the cluster
    /// has its replacement. With a place to ask about, the cluster is
    /// asked, one instance at a time: it refuses while the space's
    /// minimum is not met without this node, and the question is asked
    /// again after [`DRAIN_ASK_AGAIN_MS`].
    pub(crate) fn scale_draining(&mut self, now: u64) {
        if self.removed {
            return;
        }
        let min = self
            .current
            .as_ref()
            .map_or(0, |spec| spec.settings.min_instances);
        let mut idle: Vec<_> = self
            .instances
            .values()
            .filter(|i| i.state == InstanceState::Ready && i.in_use == 0 && now >= i.hold_until)
            .map(|i| (i.idle_since, i.id.clone(), i.user.is_some()))
            .collect();
        // The one that has been idle longest goes first.
        idle.sort();
        for (_, id, own) in idle {
            if self.places() {
                if self.shrinking.is_some() || now < self.shrink_again {
                    break;
                }
                // A user's own instance is no part of the minimum.
                if self.ask_to_shrink(&id, if own { 0 } else { min }) {
                    break;
                }
            }
            self.drain(&id, "node_draining", now);
        }
    }

    /// One pass of the scaler: start what is missing, drain what is idle
    /// and not needed.
    pub(crate) fn scale(&mut self, now: u64) {
        let Some(spec) = self.current.clone() else {
            return;
        };
        if self.removed || self.start_refused(now) {
            return;
        }
        // A move holds the space: nothing starts, and requests wait. Nor
        // does anything start while the Hub may not work (stage 5, C57(3)).
        if self.ctx.held_back(self.space, spec.version_id) || !self.ctx.may_start() {
            return;
        }
        let s = &spec.settings;
        let places = self.places();
        let have = self.have();
        let wanted = if places {
            // The minimum is the cluster's, or every node would hold it
            // (C126(4)). Nor does a node that has nothing and is asked
            // for nothing start an instance for the spare slots.
            let mut own = s.clone();
            own.min_instances = 0;
            let asked = self.slots_in_use() + self.waiting();
            if have == 0 && asked == 0 {
                own.spare_slots = 0;
            }
            wanted_instances(self.slots_in_use(), self.waiting(), &own)
        } else {
            wanted_instances(self.slots_in_use(), self.waiting(), s)
        };
        self.node_blocked = false;
        if places && !self.backoff.is_active() {
            self.start_for_minimum(&spec, have, now);
        }
        let have = self.have();

        if self.place_paused(now) {
            // A start got no place a moment ago: as a host without room.
            self.node_blocked = have < wanted;
        } else if self.backoff.is_active() {
            // One probe start per interval and nothing else.
            if self.backoff.probe_due(now) && have < u64::from(s.max_instances) {
                if self.ctx.try_reserve(&spec.backend, s.memory.as_bytes()) {
                    self.backoff.probe_started();
                    self.start_instance(&spec, self.generation, Role::Probe, now);
                } else {
                    self.node_blocked = true;
                }
            }
        } else if have < wanted {
            for _ in have..wanted {
                if !self.ctx.try_reserve(&spec.backend, s.memory.as_bytes()) {
                    // The space behaves as at capacity until room appears.
                    self.node_blocked = true;
                    break;
                }
                self.start_instance(&spec, self.generation, Role::Normal, now);
            }
        }

        if have > wanted {
            let idle_for = s.idle_timeout.as_millis();
            let mut idle: Vec<_> = self
                .instances
                .values()
                .filter(|i| {
                    i.generation == self.generation
                        && i.state == InstanceState::Ready
                        && i.in_use == 0
                        && i.idle_since
                            .is_some_and(|since| now.saturating_sub(since) >= idle_for)
                })
                .map(|i| (i.idle_since, i.id.clone()))
                .collect();
            // The one that has been idle longest goes first.
            idle.sort();
            let excess = usize::try_from(have - wanted).unwrap_or(usize::MAX);
            for (_, id) in idle.into_iter().take(excess) {
                if places {
                    // The cluster is asked first, one instance at a
                    // time: it refuses below the space's minimum.
                    // Not while the database is out of reach (C131(1)): the
                    // question would only wait for its limit.
                    if !self.ctx.may_start() || self.shrinking.is_some() || now < self.shrink_again
                    {
                        break;
                    }
                    if self.ask_to_shrink(&id, s.min_instances) {
                        break;
                    }
                }
                self.drain(&id, "idle", now);
            }
        }
    }
}

/// How long after a refusal a draining node asks again whether an idle
/// instance may go: the others are starting its replacement (piece 5.2e1).
pub(crate) const DRAIN_ASK_AGAIN_MS: u64 = 1_000;

#[cfg(test)]
mod tests {
    use super::*;
    use openseat_types::settings::{OperatorLimits, ServerDefaults, SpaceSettings, resolve};

    fn settings(min: u32, max: u32, slots: u32, spare: u32) -> EffectiveSettings {
        let mut space = SpaceSettings::default();
        space.capacity.min_instances = Some(min);
        space.capacity.max_instances = Some(max);
        space.capacity.slots_per_instance = Some(slots);
        space.capacity.spare_slots = Some(spare);
        resolve(
            &space,
            &SpaceSettings::default(),
            &ServerDefaults::default(),
            &OperatorLimits::default(),
        )
        .unwrap()
    }

    #[test]
    fn the_formula_rounds_up_and_stays_within_the_limits() {
        let s = settings(0, 3, 5, 0);
        assert_eq!(wanted_instances(0, 0, &s), 0);
        assert_eq!(wanted_instances(1, 0, &s), 1);
        assert_eq!(wanted_instances(5, 0, &s), 1);
        assert_eq!(wanted_instances(5, 1, &s), 2);
        assert_eq!(wanted_instances(0, 11, &s), 3);
        assert_eq!(wanted_instances(100, 100, &s), 3, "never above the maximum");
    }

    #[test]
    fn spare_slots_and_the_minimum_keep_instances_ahead_of_demand() {
        let s = settings(0, 20, 1, 2);
        assert_eq!(wanted_instances(0, 0, &s), 2);
        assert_eq!(wanted_instances(3, 0, &s), 5);
        assert_eq!(wanted_instances(19, 0, &s), 20);
        let s = settings(2, 4, 10, 0);
        assert_eq!(wanted_instances(0, 0, &s), 2);
        assert_eq!(wanted_instances(25, 0, &s), 3);
    }

    #[test]
    fn the_host_budget_counts_instances_and_memory() {
        let mut budget = HostBudget::new(2, Some(3_000));
        assert!(budget.try_reserve(1_000));
        assert!(budget.try_reserve(2_000));
        assert!(!budget.try_reserve(0), "two instances are the limit");
        budget.release(2_000);
        assert!(!budget.try_reserve(2_001), "memory would be exceeded");
        assert!(budget.try_reserve(2_000));
        budget.reserve(500);
        assert_eq!(
            budget.instances(),
            3,
            "an existing instance is counted anyway"
        );
        budget.release(500);
        budget.release(1_000);
        budget.release(2_000);
        budget.release(1);
        assert_eq!(budget.instances(), 0);
        assert!(HostBudget::new(1, None).has_room(u64::MAX));
    }
}
