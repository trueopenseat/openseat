//! Assignment of requests and new sessions to instances, and the wait
//! queue (core specification, section 9, "Assignment").

use crate::api::{Acquired, Lease, Refusal, Request, Wait, WantedSpec};
use crate::session::RoutingSessionId;
use crate::space::SpaceCore;
use openseat_types::api::instances::InstanceState;
use openseat_types::error::ErrorCode;
use openseat_types::id::InstanceId;
use openseat_types::plan::SlotUnit;
use openseat_types::settings::Assignment;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::oneshot;

/// A lease that is out, as the space remembers it.
pub(crate) struct LeaseRecord {
    pub instance: InstanceId,
    /// The session the lease belongs to (session unit).
    pub session: Option<RoutingSessionId>,
    /// The lease itself occupies a slot (request unit).
    pub holds_slot: bool,
}

pub(crate) type Answer = std::result::Result<Lease, Refusal>;

/// A request that is held until a slot is free.
/// See [`Core::claim_wait`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClaimWait {
    No,
    Coming,
    Asked,
}

pub(crate) struct Waiter {
    pub id: u64,
    pub request: Request,
    pub tx: oneshot::Sender<Answer>,
}

/// What `SpaceCore::acquire` decided.
pub(crate) enum Attempt {
    Done(Acquired),
    /// The request waits. The answer arrives on `rx`; after `timeout` the
    /// caller leaves the queue.
    Queued {
        rx: oneshot::Receiver<Answer>,
        waiter: u64,
        timeout: Duration,
    },
}

/// One instance that could take a slot: slots in use, start time, id.
pub(crate) type Candidate<'a> = (u32, i64, &'a InstanceId);

/// Chooses among instances that have a free slot. `pack` fills the
/// busiest, so that lightly used instances empty and stop; `spread` uses
/// the emptiest. Ties go to the oldest instance, then to the lower id, so
/// that the choice does not depend on chance.
pub(crate) fn choose<'a>(
    policy: Assignment,
    candidates: impl Iterator<Item = Candidate<'a>>,
) -> Option<&'a InstanceId> {
    match policy {
        Assignment::Pack => candidates
            .min_by_key(|(in_use, started, id)| (std::cmp::Reverse(*in_use), *started, *id)),
        Assignment::Spread => {
            candidates.min_by_key(|(in_use, started, id)| (*in_use, *started, *id))
        }
    }
    .map(|(_, _, id)| id)
}

/// The name under which a browser on the starting page is counted.
fn demand_key(request: &Request) -> String {
    if let Some(user) = request.user {
        format!("u:{user}")
    } else if let Some(session) = request.content_session {
        format!("c:{session}")
    } else if let Some(client) = &request.client {
        format!("a:{client}")
    } else {
        // Visitors that cannot be told apart count as one.
        "anonymous".to_owned()
    }
}

impl SpaceCore {
    pub(crate) fn refusal(&self, code: ErrorCode, message: &str) -> Refusal {
        let retry_after = match code {
            ErrorCode::SpaceCrashLoop => self
                .backoff
                .next_probe()
                .map(|at| Duration::from_millis(at.saturating_sub(self.ctx.clock.now())))
                .filter(|d| !d.is_zero())
                .unwrap_or(self.ctx.options.retry_after),
            _ => self.ctx.options.retry_after,
        };
        Refusal {
            code,
            message: message.to_owned(),
            retry_after,
            holder: None,
        }
    }

    /// What a first page of a one-node space of a cluster waits for
    /// (C158(2), C159): `Asked` when a start's claim is in flight (up to a
    /// second for its answer), `Coming` otherwise while the space has no
    /// place held: a start that is about to claim, and also a space whose
    /// starts are held back and one whose claims erred (no claim is in
    /// flight then). `Coming` waits only the short 150 ms. A start that is
    /// already placed (this node is the holder), a space that is not
    /// one-node, a per-user space (it says where the session is by its
    /// arrivals) and a space without page demand wait for nothing.
    pub(crate) fn claim_wait(&self) -> ClaimWait {
        use crate::place::Place;
        if self.ctx.placement.get().is_none()
            || self.per_user()
            || self.page_demand.is_empty()
            || !self
                .current
                .as_ref()
                .is_some_and(|s| s.settings.nodes == openseat_types::settings::Nodes::One)
        {
            return ClaimWait::No;
        }
        let mut asked = false;
        for i in self.instances.values() {
            if i.generation != self.generation || i.state != InstanceState::Starting {
                continue;
            }
            match i.place {
                Place::Held(_) => return ClaimWait::No,
                Place::Asked => asked = true,
                Place::None => {}
            }
        }
        if asked {
            ClaimWait::Asked
        } else {
            ClaimWait::Coming
        }
    }

    /// The refusal of a space that another node holds (C75, C98), while
    /// the last claim said so.
    pub(crate) fn held_refusal(&self, now: u64) -> Option<Refusal> {
        let (holder, until) = self.held_by.as_ref()?;
        (now < *until).then(|| {
            let mut refusal = self.refusal(
                ErrorCode::NodeSpaceElsewhere,
                &format!("the space is held by the node `{holder}`"),
            );
            refusal.holder = Some(holder.clone());
            refusal
        })
    }

    /// Refuses every request that waits, and every page that waits for
    /// the start, with the holder's name.
    pub(crate) fn refuse_held(&mut self, now: u64) {
        let Some(refusal) = self.held_refusal(now) else {
            return;
        };
        for waiter in self.waiters.drain(..) {
            let _ = waiter.tx.send(Err(refusal.clone()));
        }
        self.page_demand.clear();
    }

    /// The refusal for "no slot and none in sight", with the reason the
    /// space cannot grow.
    pub(crate) fn capacity_refusal(&self) -> Refusal {
        if self.current.is_none() || self.removed {
            return self.refusal(
                ErrorCode::SpaceNotDeployed,
                "the space has no active version; deploy it first",
            );
        }
        if let Some(refused) = &self.refused {
            return self.refusal(refused.code, &refused.message);
        }
        if self.ctx.is_draining() {
            return self.refusal(
                ErrorCode::SpaceAtCapacity,
                "this node is draining and starts no instance; the balancer sends new \
                 visitors to another node",
            );
        }
        if !self.ctx.may_start() {
            // The one fixed text of this code (P5, C47).
            return self.refusal(
                ErrorCode::StorageDatabaseUnavailable,
                openseat_types::error::DATABASE_UNAVAILABLE_MESSAGE,
            );
        }
        if let Some(spec) = &self.current
            && self.ctx.held_back(self.space, spec.version_id)
        {
            return self.refusal(
                ErrorCode::SpaceAtCapacity,
                "the space is being moved to another backend and starts again in a moment; \
                 try again shortly",
            );
        }
        if self.backoff.is_active() {
            return self.refusal(
                ErrorCode::SpaceCrashLoop,
                "the application keeps crashing at start; see its log",
            );
        }
        let below_max = self
            .current
            .as_ref()
            .is_some_and(|s| self.have() < u64::from(s.settings.max_instances));
        // The space's backend could not list its instances at start: the
        // host is not full, the backend is not adopted yet.
        if below_max
            && let Some(spec) = &self.current
            && self.ctx.is_held(&spec.backend)
        {
            return self.refusal(
                ErrorCode::NodeAtCapacity,
                &format!(
                    "the backend `{}` could not list its instances yet, so none is started \
                     for this space; try again later",
                    spec.backend
                ),
            );
        }
        if self.place_paused(self.ctx.clock.now()) {
            // A start got no place among the nodes of the cluster, or
            // the question was not answered: as a host without room.
            return self.refusal(
                ErrorCode::NodeAtCapacity,
                "the space has no place for one more instance on the nodes of the cluster; \
                 try again later",
            );
        }
        if self.node_blocked || (below_max && !self.can_grow()) {
            self.refusal(
                ErrorCode::NodeAtCapacity,
                "the server has reached its limit of instances; ask the operator to raise \
                 `limits.host_instances` or `limits.host_memory`",
            )
        } else {
            self.refusal(
                ErrorCode::SpaceAtCapacity,
                "every slot of the space is in use; try again later or raise `max_instances`",
            )
        }
    }

    /// A ready instance of the wanted spec with a free slot.
    fn free_instance(&self, spec: &WantedSpec) -> Option<InstanceId> {
        let slots = spec.settings.slots_per_instance;
        let policy = match spec.slot_unit {
            SlotUnit::Session => spec.settings.assignment,
            // The instance with the most free slots.
            SlotUnit::Request => Assignment::Spread,
        };
        let candidates = self
            .instances
            .values()
            .filter(|i| {
                i.generation == self.generation
                    && i.user.is_none()
                    && i.state == InstanceState::Ready
                    && i.in_use < slots
            })
            .map(|i| (i.in_use, i.started_wall, &i.id));
        choose(policy, candidates).cloned()
    }

    pub(crate) fn lease(
        &mut self,
        instance: &InstanceId,
        session: Option<RoutingSessionId>,
        holds_slot: bool,
        routing: Option<String>,
    ) -> Lease {
        let id = self.next_id;
        self.next_id += 1;
        self.leases.insert(
            id,
            LeaseRecord {
                instance: instance.clone(),
                session,
                holds_slot,
            },
        );
        let found = &self.instances[instance];
        Lease {
            id,
            space: self.space,
            instance: found.iref.clone(),
            version_id: found.version_id,
            routing,
            home: Some(self.me.clone()),
        }
    }

    /// Takes a free slot on `instance` for a new session or a request.
    pub(crate) fn grant(
        &mut self,
        request: &Request,
        instance: &InstanceId,
        spec: &WantedSpec,
        now: u64,
    ) -> Lease {
        self.page_demand.remove(&demand_key(request));
        match spec.slot_unit {
            SlotUnit::Session => {
                let (session, routing) = self.begin_session(request, instance, now);
                self.lease(instance, Some(session), false, Some(routing))
            }
            SlotUnit::Request => {
                if let Some(found) = self.instances.get_mut(instance) {
                    found.in_use += 1;
                    found.idle_since = None;
                }
                self.lease(instance, None, true, None)
            }
        }
    }

    /// Steps 1 to 4 of "Assignment", up to the point where the request
    /// has to wait.
    pub(crate) fn acquire(&mut self, request: &Request, now: u64) -> Attempt {
        let done = |answer| Attempt::Done(answer);
        if self.halted {
            return done(Acquired::AtCapacity(self.refusal(
                ErrorCode::SpaceAtCapacity,
                "the Hub is restarting; try again in a moment",
            )));
        }
        let spec = match &self.current {
            Some(spec) if !self.removed => Arc::clone(spec),
            _ => return done(Acquired::AtCapacity(self.capacity_refusal())),
        };
        if self.per_user() {
            if let Some(refusal) = self.held_refusal(now) {
                return done(Acquired::AtCapacity(refusal));
            }
            return self.acquire_for_user(request, &spec, now);
        }
        if spec.slot_unit == SlotUnit::Session {
            if let Some((instance, session)) = self.resume_session(request, now) {
                return done(Acquired::Granted(self.lease(
                    &instance,
                    Some(session),
                    false,
                    None,
                )));
            }
            if !self.user_may_begin(request, &spec) {
                return done(Acquired::AtCapacity(self.refusal(
                    ErrorCode::SpaceAtCapacity,
                    "you have as many sessions open on this space as `max_sessions_per_user` \
                     allows; close one and try again",
                )));
            }
        }
        // Those who wait already come first.
        if self.waiters.is_empty()
            && let Some(instance) = self.free_instance(&spec)
        {
            return done(Acquired::Granted(
                self.grant(request, &instance, &spec, now),
            ));
        }
        // Another node holds the space (C75): nothing here can serve.
        if let Some(refusal) = self.held_refusal(now) {
            return done(Acquired::AtCapacity(refusal));
        }
        if self.backoff.is_active() {
            return done(Acquired::AtCapacity(self.capacity_refusal()));
        }
        // A node that drains starts no instance: with none that serves or
        // starts, nothing is waited for (piece 5.2e1).
        if self.ctx.is_draining()
            && !self.instances.values().any(|i| {
                i.generation == self.generation
                    && matches!(i.state, InstanceState::Starting | InstanceState::Ready)
            })
        {
            return done(Acquired::AtCapacity(self.capacity_refusal()));
        }
        let limit = u64::from(spec.settings.wait_limit);
        if request.page {
            let key = demand_key(request);
            let counted = self.page_demand.contains_key(&key);
            let on_its_way = self
                .instances
                .values()
                .any(|i| i.generation == self.generation && i.state == InstanceState::Starting);
            // A space a move holds starts again in a moment: its page
            // waits as for a start (C57).
            // So does one while the Hub may not work (stage 5, C57(3)).
            let held = self.ctx.held_back(self.space, spec.version_id)
                || (!self.ctx.may_start() && !self.ctx.is_draining());
            if !(on_its_way || held || self.can_grow()) || (!counted && self.waiting() >= limit) {
                self.page_demand.remove(&key);
                return done(Acquired::AtCapacity(self.capacity_refusal()));
            }
            let ttl =
                u64::try_from(self.ctx.options.page_demand_ttl.as_millis()).unwrap_or(u64::MAX);
            self.page_demand.insert(key, now.saturating_add(ttl));
            return done(Acquired::Wait(Wait {
                retry_after: self.ctx.options.page_retry,
            }));
        }
        if self.waiting() >= limit {
            return done(Acquired::AtCapacity(self.capacity_refusal()));
        }
        let (tx, rx) = oneshot::channel();
        let waiter = self.next_id;
        self.next_id += 1;
        self.waiters.push_back(Waiter {
            id: waiter,
            request: request.clone(),
            tx,
        });
        Attempt::Queued {
            rx,
            waiter,
            timeout: spec.settings.wait_timeout.as_std(),
        }
    }

    /// Hands free slots to the requests that wait, oldest first.
    pub(crate) fn grant_waiters(&mut self, now: u64) {
        let Some(spec) = self.current.clone() else {
            return;
        };
        while let Some(front) = self.waiters.front() {
            if front.tx.is_closed() {
                self.waiters.pop_front();
                continue;
            }
            if spec.slot_unit == SlotUnit::Session && !self.user_may_begin(&front.request, &spec) {
                let refusal = self.refusal(
                    ErrorCode::SpaceAtCapacity,
                    "you have as many sessions open on this space as `max_sessions_per_user` \
                     allows; close one and try again",
                );
                if let Some(waiter) = self.waiters.pop_front() {
                    let _ = waiter.tx.send(Err(refusal));
                }
                continue;
            }
            let Some(instance) = self.free_instance(&spec) else {
                break;
            };
            let Some(waiter) = self.waiters.pop_front() else {
                break;
            };
            let lease = self.grant(&waiter.request, &instance, &spec, now);
            if let Err(Ok(mut lease)) = waiter.tx.send(Ok(lease)) {
                // Nobody waits any more. Take the slot back here: the
                // lease must not release itself while the lock is held.
                let id = lease.id;
                lease.defuse();
                let session = self.leases.get(&id).and_then(|record| record.session);
                self.release_lease(id, now);
                // The session it began never reached a browser.
                if let Some(session) = session {
                    self.close_session(session, crate::session::Closed::Ended, now);
                }
            }
        }
    }

    /// Drops what no longer waits: requests whose caller has gone and
    /// browsers that stopped reloading the starting page.
    pub(crate) fn prune_waiting(&mut self, now: u64) {
        self.waiters.retain(|w| !w.tx.is_closed());
        self.page_demand.retain(|_, until| *until > now);
    }

    pub(crate) fn leave_queue(&mut self, waiter: u64) {
        self.waiters.retain(|w| w.id != waiter);
    }

    /// Refuses every request that waits.
    pub(crate) fn refuse_waiters(&mut self, code: ErrorCode, message: &str) {
        let refusal = self.refusal(code, message);
        for waiter in self.waiters.drain(..) {
            let _ = waiter.tx.send(Err(refusal.clone()));
        }
    }

    /// Takes a lease back. A lease that is not known any more, because
    /// its instance or session has ended, is ignored.
    pub(crate) fn release_lease(&mut self, id: u64, now: u64) {
        let Some(record) = self.leases.remove(&id) else {
            return;
        };
        if record.holds_slot
            && let Some(instance) = self.instances.get_mut(&record.instance)
        {
            instance.in_use = instance.in_use.saturating_sub(1);
            if instance.in_use == 0 {
                instance.idle_since = Some(now);
            }
        }
        if let Some(session) = record.session.and_then(|s| self.sessions.get_mut(&s)) {
            session.open = session.open.saturating_sub(1);
            session.last_activity = now;
        }
    }

    /// Notes traffic on a lease that stays open.
    pub(crate) fn lease_activity(&mut self, id: u64, now: u64) {
        let session = self.leases.get(&id).and_then(|record| record.session);
        if let Some(session) = session.and_then(|s| self.sessions.get_mut(&s)) {
            session.last_activity = now;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids() -> Vec<InstanceId> {
        ["aaaaaaaaaaaa", "bbbbbbbbbbbb", "cccccccccccc"]
            .iter()
            .map(|s| s.parse().unwrap())
            .collect()
    }

    #[test]
    fn pack_fills_the_busiest_and_spread_the_emptiest() {
        let ids = ids();
        let candidates = || vec![(1, 10, &ids[0]), (3, 20, &ids[1]), (0, 30, &ids[2])].into_iter();
        assert_eq!(choose(Assignment::Pack, candidates()), Some(&ids[1]));
        assert_eq!(choose(Assignment::Spread, candidates()), Some(&ids[2]));
        assert_eq!(choose(Assignment::Pack, std::iter::empty()), None);
    }

    #[test]
    fn ties_go_to_the_oldest_instance_and_then_to_the_lower_id() {
        let ids = ids();
        let by_age = vec![(2, 30, &ids[0]), (2, 10, &ids[1]), (2, 20, &ids[2])];
        assert_eq!(
            choose(Assignment::Pack, by_age.clone().into_iter()),
            Some(&ids[1])
        );
        assert_eq!(
            choose(Assignment::Spread, by_age.into_iter()),
            Some(&ids[1])
        );
        let by_id = vec![(0, 5, &ids[2]), (0, 5, &ids[0])];
        assert_eq!(choose(Assignment::Spread, by_id.into_iter()), Some(&ids[0]));
    }

    #[test]
    fn browsers_on_the_starting_page_are_told_apart_where_possible() {
        let user = openseat_types::id::UserId::new();
        assert_eq!(
            demand_key(&Request::page().user(user)),
            demand_key(&Request::page().user(user).client("10.0.0.1"))
        );
        assert_ne!(
            demand_key(&Request::page().client("10.0.0.1")),
            demand_key(&Request::page().client("10.0.0.2"))
        );
        assert_eq!(demand_key(&Request::page()), "anonymous");
    }
}
