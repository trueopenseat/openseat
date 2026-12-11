//! One instance per user (`identity = "start"`; core specification,
//! section 9, and the stage 2a design, section 8).
//!
//! The scaler formula does not apply. An instance is started when a user
//! with none arrives, is told who that user is, and serves nobody else.
//! All of the user's sessions share it. It is stopped when the user has
//! had no session for `idle_timeout`, when another user needs the room and
//! this one has no open session, when the spec has changed and the user
//! has no open session, or when the user loses access.

use crate::api::{Acquired, Request, Wait, WantedSpec};
use crate::assign::{Attempt, Waiter};
use crate::instance::{Bound, Role};
use crate::space::SpaceCore;
use openseat_types::api::instances::InstanceState;
use openseat_types::error::ErrorCode;
use openseat_types::id::{InstanceId, UserId};
use openseat_types::plan::SlotUnit;
use openseat_types::settings::Identity;
use serde_json::json;
use std::sync::Arc;
use tokio::sync::oneshot;

/// A user that waits for an instance to be started for them.
pub(crate) struct Arrival {
    pub bound: Bound,
    /// When the user counts as gone, unless they ask again before.
    pub until: u64,
}

/// What a user is told after their instance did not start.
pub(crate) struct StartFailure {
    pub code: ErrorCode,
    pub message: String,
    /// When this is forgotten if the user never asks again.
    pub until: u64,
}

const USER_CRASH_MESSAGE: &str = "the application keeps crashing when it is started for you; it \
                                   is tried again after a pause. If it goes on, ask the space's \
                                   owner to read the instance's log";
const FULL_MESSAGE: &str = "you have as many sessions open on this space as `slots_per_instance` \
                            allows for one user; close one and try again";
const NO_USER_MESSAGE: &str = "this space starts one instance for each signed-in user; sign in \
                               to open it";
const ELSEWHERE_MESSAGE: &str = "your session of this space runs on another node of the cluster; \
                                 open it there";

fn ms(duration: std::time::Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

impl SpaceCore {
    /// Whether the space runs one instance per user.
    pub(crate) fn per_user(&self) -> bool {
        self.current
            .as_ref()
            .is_some_and(|s| s.settings.identity == Identity::Start)
    }

    /// The instance that takes the user's new work, if they have one.
    fn instance_of(&self, user: UserId) -> Option<&crate::instance::Instance> {
        self.instances
            .values()
            .filter(|i| {
                i.user == Some(user)
                    && matches!(i.state, InstanceState::Starting | InstanceState::Ready)
            })
            // Should there ever be two, always the same one.
            .min_by_key(|i| (i.started_wall, &i.id))
    }

    /// The users that have an instance of their own.
    pub(crate) fn bound_users(&self) -> Vec<UserId> {
        self.instances
            .values()
            .filter(|i| {
                matches!(
                    i.state,
                    InstanceState::Starting | InstanceState::Ready | InstanceState::Draining
                )
            })
            .filter_map(|i| i.user)
            .collect()
    }

    /// Stops what was started for `user` and refuses what they wait for.
    pub(crate) fn drop_user(&mut self, user: UserId, now: u64) -> usize {
        let ids: Vec<InstanceId> = self
            .instances
            .values()
            .filter(|i| i.user == Some(user))
            .map(|i| i.id.clone())
            .collect();
        let stopped = ids
            .iter()
            .filter(|id| self.stop(id, "access_lost", now))
            .count();
        self.arrivals.retain(|a| a.bound.user != user);
        self.start_failures.remove(&user);
        let refusal = self.refusal(
            ErrorCode::SpaceAtCapacity,
            "your access to this space has ended",
        );
        let (gone, kept): (Vec<Waiter>, Vec<Waiter>) = std::mem::take(&mut self.waiters)
            .into_iter()
            .partition(|w| w.request.user == Some(user));
        self.waiters = kept.into();
        for waiter in gone {
            let _ = waiter.tx.send(Err(refusal.clone()));
        }
        stopped
    }

    /// An instance that may be stopped to make room: its user has no open
    /// session and has not been served for `eviction_guard`. The one that
    /// has been idle longest.
    fn evictable(&self, now: u64) -> Option<InstanceId> {
        let guard = ms(self.ctx.options.eviction_guard);
        self.instances
            .values()
            .filter(|i| {
                i.state == InstanceState::Ready
                    && i.in_use == 0
                    // Sessions from before a Hub restart get their time
                    // to return first.
                    && now >= i.hold_until
                    // A user between two requests, or one whose instance
                    // became ready while they looked at the starting
                    // page, keeps it: otherwise every arrival would take
                    // the instance of whoever is not in a request at that
                    // moment, and two users could take turns for ever.
                    && i.idle_since
                        .is_some_and(|since| now.saturating_sub(since) >= guard)
            })
            .min_by_key(|i| (i.idle_since.unwrap_or(u64::MAX), i.started_wall, &i.id))
            .map(|i| i.id.clone())
    }

    /// Room in this space is on its way: an instance is ending.
    fn room_coming(&self) -> bool {
        self.instances.values().any(|i| {
            matches!(i.state, InstanceState::Stopping | InstanceState::Crashed)
                || (i.state == InstanceState::Draining && i.in_use == 0)
        })
    }

    /// Holds the request until its user's instance has a free slot.
    /// `wait_limit` is counted for each user: nobody waits behind another
    /// user here, so one user's held requests must not use up the places
    /// of the others. A user is held only once there is, or will be, an
    /// instance of their own, so `max_instances` bounds the users.
    fn queue(&mut self, request: &Request, spec: &WantedSpec) -> Attempt {
        let theirs = self
            .waiters
            .iter()
            .filter(|w| !w.tx.is_closed() && w.request.user == request.user)
            .count();
        if theirs as u64 >= u64::from(spec.settings.wait_limit) {
            return Attempt::Done(Acquired::AtCapacity(self.capacity_refusal()));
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

    /// The starting page for a browser, the queue for anything else.
    fn wait(&mut self, request: &Request, spec: &WantedSpec) -> Attempt {
        if request.page {
            Attempt::Done(Acquired::Wait(Wait {
                retry_after: self.ctx.options.page_retry,
            }))
        } else {
            self.queue(request, spec)
        }
    }

    /// "Assignment" where each user has an instance of their own.
    pub(crate) fn acquire_for_user(
        &mut self,
        request: &Request,
        spec: &Arc<WantedSpec>,
        now: u64,
    ) -> Attempt {
        let done = Attempt::Done;
        let Some(user) = request.user else {
            // The Hub refuses the setting on a public space, so nobody
            // without a user should get here. If somebody does, there is
            // no instance that could be theirs.
            return done(Acquired::AtCapacity(
                self.refusal(ErrorCode::SpaceAtCapacity, NO_USER_MESSAGE),
            ));
        };
        let session_unit = spec.slot_unit == SlotUnit::Session;
        if session_unit && let Some((instance, session)) = self.resume_session(request, now) {
            return done(Acquired::Granted(self.lease(
                &instance,
                Some(session),
                false,
                None,
            )));
        }
        let slots = spec.settings.slots_per_instance;
        let mine = self
            .instance_of(user)
            .map(|i| (i.id.clone(), i.state, i.in_use));
        match mine {
            Some((id, InstanceState::Ready, in_use)) if in_use < slots => {
                if session_unit && !self.user_may_begin(request, spec) {
                    return done(Acquired::AtCapacity(self.refusal(
                        ErrorCode::SpaceAtCapacity,
                        "you have as many sessions open on this space as \
                         `max_sessions_per_user` allows; close one and try again",
                    )));
                }
                done(Acquired::Granted(self.grant(request, &id, spec, now)))
            }
            Some((_, InstanceState::Ready, _)) => {
                if session_unit || request.page {
                    // A session does not end soon, and a page is never
                    // held.
                    done(Acquired::AtCapacity(
                        self.refusal(ErrorCode::SpaceAtCapacity, FULL_MESSAGE),
                    ))
                } else {
                    self.queue(request, spec)
                }
            }
            // Their instance is starting. They still wait for it.
            Some(_) => {
                let until = now.saturating_add(ms(self.ctx.options.page_demand_ttl));
                if let Some(known) = self.arrivals.iter_mut().find(|a| a.bound.user == user) {
                    known.until = known.until.max(until);
                }
                self.wait(request, spec)
            }
            None => self.arrive(request, user, spec, now),
        }
    }

    /// A user with no instance asks. Their instance is started by the
    /// next pass if there is room, or room can be made.
    fn arrive(
        &mut self,
        request: &Request,
        user: UserId,
        spec: &Arc<WantedSpec>,
        now: u64,
    ) -> Attempt {
        let done = Attempt::Done;
        if let Some(failure) = self.start_failures.remove(&user) {
            // Said once. Asking again is a new attempt.
            return done(Acquired::AtCapacity(
                self.refusal(failure.code, &failure.message),
            ));
        }
        if self.backoff.is_active() && !self.backoff.probe_due(now) {
            return done(Acquired::AtCapacity(self.capacity_refusal()));
        }
        if self
            .user_backoff
            .get(&user)
            .is_some_and(|b| b.is_active() && !b.probe_due(now))
        {
            return done(Acquired::AtCapacity(
                self.refusal(ErrorCode::SpaceCrashLoop, USER_CRASH_MESSAGE),
            ));
        }
        let s = &spec.settings;
        // Those that arrived before and whose instance is not counted yet.
        let ahead = self
            .arrivals
            .iter()
            .filter(|a| a.bound.user != user && self.instance_of(a.bound.user).is_none())
            .count() as u64;
        let below_max = self.have() + ahead < u64::from(s.max_instances);
        let host_room = self.ctx.has_room(&spec.backend, s.memory.as_bytes());
        let mut room = below_max && (host_room || self.room_coming());
        if !room && let Some(victim) = self.evictable(now) {
            // Somebody else's instance, and they have no open session.
            self.stop(&victim, "room_for_user", now);
            room = true;
        }
        if !room {
            self.arrivals.retain(|a| a.bound.user != user);
            return done(Acquired::AtCapacity(self.capacity_refusal()));
        }
        let lasts = if request.page {
            ms(self.ctx.options.page_demand_ttl)
        } else {
            s.wait_timeout.as_millis()
        };
        let until = now.saturating_add(lasts);
        // The name and groups are those of the newest request: they are
        // what the instance is told when it starts.
        let bound = Bound {
            user,
            name: request.user_name.clone().unwrap_or_default(),
            groups: request.groups.clone(),
        };
        match self.arrivals.iter_mut().find(|a| a.bound.user == user) {
            Some(known) => {
                known.until = known.until.max(until);
                known.bound = bound;
            }
            None => self.arrivals.push(Arrival { bound, until }),
        }
        self.wait(request, spec)
    }

    /// One pass in place of the scaler: start an instance for each user
    /// that waits for one, and stop the instances that are idle or of an
    /// earlier spec once their user has no open session.
    pub(crate) fn scale_per_user(&mut self, now: u64) {
        let Some(spec) = self.current.clone() else {
            return;
        };
        if self.removed {
            return;
        }
        let s = &spec.settings;
        self.node_blocked = false;
        self.start_failures.retain(|_, f| f.until > now);
        self.user_backoff.retain(|_, b| !b.is_stale(now));
        // Whoever is held in the queue still wants their instance.
        let held: Vec<UserId> = self
            .waiters
            .iter()
            .filter(|w| !w.tx.is_closed())
            .filter_map(|w| w.request.user)
            .collect();
        self.arrivals
            .retain(|a| a.until > now || held.contains(&a.bound.user));

        // Instances of an earlier spec, and instances from before the
        // space had one per user: replaced when nobody is on them.
        let outdated: Vec<InstanceId> = self
            .instances
            .values()
            .filter(|i| {
                // Not the instance a change to another spec is trying.
                i.generation < self.generation
                    && matches!(i.state, InstanceState::Starting | InstanceState::Ready)
                    && i.in_use == 0
                    && now >= i.hold_until
            })
            .map(|i| i.id.clone())
            .collect();
        for id in outdated {
            self.stop(&id, "spec_changed", now);
        }

        let idle_for = s.idle_timeout.as_millis();
        let idle: Vec<InstanceId> = self
            .instances
            .values()
            .filter(|i| {
                i.state == InstanceState::Ready
                    && i.in_use == 0
                    && i.idle_since
                        .is_some_and(|since| now.saturating_sub(since) >= idle_for)
            })
            .map(|i| i.id.clone())
            .collect();
        for id in idle {
            self.drain(&id, "idle", now);
        }

        // Those whose instance is ready wait no longer. One whose instance
        // is still starting stays, in case that instance is stopped.
        let served: Vec<UserId> = self
            .arrivals
            .iter()
            .map(|a| a.bound.user)
            .filter(|user| {
                self.instance_of(*user)
                    .is_some_and(|i| i.state == InstanceState::Ready)
            })
            .collect();
        self.arrivals.retain(|a| !served.contains(&a.bound.user));
        let waiting: Vec<Bound> = self
            .arrivals
            .iter()
            .map(|a| a.bound.clone())
            .filter(|b| self.instance_of(b.user).is_none())
            .collect();
        for bound in waiting {
            if self.start_refused(now)
                || self.ctx.held_back(self.space, spec.version_id)
                || !self.ctx.may_start()
            {
                break;
            }
            let probing = self.backoff.is_active();
            if probing && !self.backoff.probe_due(now) {
                break;
            }
            if self.have() >= u64::from(s.max_instances) {
                break;
            }
            // A user whose own instances keep crashing is started for once
            // per interval. Those behind them are not held up.
            if self
                .user_backoff
                .get(&bound.user)
                .is_some_and(|b| b.is_active() && !b.probe_due(now))
            {
                continue;
            }
            if self.place_paused(now) {
                // A start got no place a moment ago.
                self.node_blocked = true;
                break;
            }
            if !self.ctx.try_reserve(&spec.backend, s.memory.as_bytes()) {
                self.node_blocked = true;
                break;
            }
            let role = if probing {
                self.backoff.probe_started();
                Role::Probe
            } else {
                Role::Normal
            };
            if let Some(theirs) = self.user_backoff.get_mut(&bound.user) {
                // The one start of this interval.
                theirs.probe_started();
            }
            self.start_instance_for(&spec, self.generation, role, Some(bound), now);
        }
    }

    /// Hands each held request to its user's instance once that has a
    /// free slot. Nobody waits behind another user.
    pub(crate) fn grant_user_waiters(&mut self, now: u64) {
        let Some(spec) = self.current.clone() else {
            return;
        };
        let slots = spec.settings.slots_per_instance;
        let session_unit = spec.slot_unit == SlotUnit::Session;
        let mut kept = std::collections::VecDeque::new();
        while let Some(waiter) = self.waiters.pop_front() {
            if waiter.tx.is_closed() {
                continue;
            }
            let mine = waiter
                .request
                .user
                .and_then(|user| self.instance_of(user))
                .map(|i| (i.id.clone(), i.state, i.in_use));
            let Some((instance, InstanceState::Ready, in_use)) = mine else {
                kept.push_back(waiter);
                continue;
            };
            if in_use >= slots {
                if session_unit {
                    let refusal = self.refusal(ErrorCode::SpaceAtCapacity, FULL_MESSAGE);
                    let _ = waiter.tx.send(Err(refusal));
                } else {
                    kept.push_back(waiter);
                }
                continue;
            }
            let lease = self.grant(&waiter.request, &instance, &spec, now);
            if let Err(Ok(mut lease)) = waiter.tx.send(Ok(lease)) {
                // Nobody waits any more. As in `grant_waiters`.
                let id = lease.id;
                lease.defuse();
                let session = self.leases.get(&id).and_then(|record| record.session);
                self.release_lease(id, now);
                if let Some(session) = session {
                    self.close_session(session, crate::session::Closed::Ended, now);
                }
            }
        }
        self.waiters = kept;
    }

    /// Counts the crash of one user's instance against that user alone,
    /// if the spec has been seen to work: an instance of this generation
    /// has become ready. Then the crash says something about this user,
    /// or about what they do to their instance, and not about the
    /// application, and it must not stop the application from being
    /// started for others; a user could otherwise deny the space to
    /// everybody by making their own instance crash. Returns false where
    /// the crash is the space's: no user, or a spec that never worked.
    ///
    /// After `crash_threshold` crashes within `crash_window` the user's
    /// instance is started once per interval, as for a space.
    pub(crate) fn crash_is_the_user_s(&mut self, id: &InstanceId, now: u64) -> bool {
        let Some(instance) = self.instances.get(id) else {
            return false;
        };
        let Some(user) = instance.user else {
            return false;
        };
        if instance.generation > self.proven || !self.per_user() {
            return false;
        }
        let o = &self.ctx.options;
        let fresh = crate::backoff::Backoff::new(
            o.crash_threshold,
            ms(o.crash_window),
            ms(o.backoff_initial),
            ms(o.backoff_max),
        );
        let theirs = self.user_backoff.entry(user).or_insert(fresh);
        let entered = if theirs.is_active() {
            theirs.probe_failed(now);
            false
        } else {
            theirs.record_crash(now)
        };
        if entered {
            let next = theirs.interval();
            self.event(
                "space.crash_loop",
                Some(ErrorCode::SpaceCrashLoop),
                json!({
                    "cause": "entered",
                    "per_user": true,
                    "user": user,
                    "next_probe_in_ms": next,
                }),
            );
            let refusal = self.refusal(ErrorCode::SpaceCrashLoop, USER_CRASH_MESSAGE);
            let (theirs, kept): (Vec<Waiter>, Vec<Waiter>) = std::mem::take(&mut self.waiters)
                .into_iter()
                .partition(|w| w.request.user == Some(user));
            self.waiters = kept.into();
            for waiter in theirs {
                let _ = waiter.tx.send(Err(refusal.clone()));
            }
            self.arrivals.retain(|a| a.bound.user != user);
        }
        true
    }

    /// The user's own instance cannot start on this node: their row
    /// among the nodes of the cluster names another one (stage 5, piece
    /// 5.2c2). That user is told with `node.session_elsewhere`; nobody
    /// else is affected. A browser on the starting page hears it at its
    /// next request.
    pub(crate) fn user_elsewhere(&mut self, user: UserId, now: u64) {
        let refusal = self.refusal(ErrorCode::NodeSessionElsewhere, ELSEWHERE_MESSAGE);
        let (theirs, kept): (Vec<Waiter>, Vec<Waiter>) = std::mem::take(&mut self.waiters)
            .into_iter()
            .partition(|w| w.request.user == Some(user));
        self.waiters = kept.into();
        let told = !theirs.is_empty();
        for waiter in theirs {
            let _ = waiter.tx.send(Err(refusal.clone()));
        }
        self.arrivals.retain(|a| a.bound.user != user);
        if !told {
            let until = now.saturating_add(ms(self.ctx.options.page_demand_ttl));
            self.start_failures.insert(
                user,
                StartFailure {
                    code: ErrorCode::NodeSessionElsewhere,
                    message: ELSEWHERE_MESSAGE.to_owned(),
                    until,
                },
            );
        }
    }

    /// A user's instance became ready: a back-off of theirs is over. The
    /// crashes counted before one began stay counted, as for a space.
    pub(crate) fn user_instance_ready(&mut self, user: UserId) {
        if self.user_backoff.get(&user).is_some_and(|b| b.is_active()) {
            self.user_backoff.remove(&user);
        }
    }

    /// An instance did not get through its start. If it was one user's,
    /// that user is told, and nobody else is affected.
    pub(crate) fn user_start_failed(
        &mut self,
        id: &InstanceId,
        reason: Option<ErrorCode>,
        cause: &str,
        now: u64,
    ) {
        let Some(instance) = self.instances.get(id) else {
            return;
        };
        let Some(user) = instance.user else {
            return;
        };
        let why = reason.map_or(cause, |code| code.as_str());
        // No instance of this spec has ever become ready: the change to
        // it is what failed.
        let untried = instance.generation > self.proven;
        let (code, message) = if untried {
            self.event(
                "settings.new_spec_not_ready",
                Some(ErrorCode::SettingsNewSpecNotReady),
                json!({
                    "instance": id.as_str(),
                    "version_id": instance.version_id,
                    "reason": reason.map(ErrorCode::as_str),
                    "cause": cause,
                    "per_user": true,
                }),
            );
            (
                ErrorCode::SettingsNewSpecNotReady,
                format!(
                    "the application did not start with its new settings or version ({why}); \
                     users whose instance was running keep it. The space's owner can read the \
                     instance's log"
                ),
            )
        } else {
            (
                reason.unwrap_or(ErrorCode::InstanceExitedAtStart),
                format!(
                    "the application did not start for you ({why}); try again, and if it \
                     happens again ask the space's owner to read the instance's log"
                ),
            )
        };
        let refusal = self.refusal(code, &message);
        let (theirs, kept): (Vec<Waiter>, Vec<Waiter>) = std::mem::take(&mut self.waiters)
            .into_iter()
            .partition(|w| w.request.user == Some(user));
        self.waiters = kept.into();
        let told = !theirs.is_empty();
        for waiter in theirs {
            let _ = waiter.tx.send(Err(refusal.clone()));
        }
        self.arrivals.retain(|a| a.bound.user != user);
        if !told {
            // A browser on the starting page hears it at its next request.
            let until = now.saturating_add(ms(self.ctx.options.page_demand_ttl));
            self.start_failures.insert(
                user,
                StartFailure {
                    code,
                    message,
                    until,
                },
            );
        }
    }
}
