//! The instance life cycle of the core specification, section 4:
//! starting, ready, draining, stopping, exited; crashed; lost.

use crate::api::WantedSpec;
use crate::place::Place;
use crate::session::RoutingSessionId;
use crate::space::{Effect, Outcome, SpaceCore, missing_retry_ms, stop_retry_ms};
use openseat_exec::{Check, ExitReason, InstanceRef, ProbeResult, Status};
use openseat_types::api::instances::InstanceState;
use openseat_types::error::ErrorCode;
use openseat_types::id::{InstanceId, UserId, VersionId};
use openseat_types::plan::Readiness;
use openseat_types::ports::ClaimReason;
use serde_json::json;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

/// Timings used for an instance whose spec is not known any more.
const FALLBACK_DRAIN_MS: u64 = 30 * 60 * 1000;
const FALLBACK_STOP_GRACE: Duration = Duration::from_secs(10);

/// A start the set of backends refused before any backend was asked, and
/// until when no other start is tried.
#[derive(Debug)]
pub(crate) struct Refused {
    pub until: u64,
    pub code: ErrorCode,
    pub message: String,
}

/// The user an instance is started for, with what the instance is told
/// about them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Bound {
    pub user: UserId,
    pub name: String,
    pub groups: Vec<String>,
}

/// Why an instance was started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Role {
    /// By the scaler, or adopted.
    Normal,
    /// For a change: the handle of the change waits for it.
    Candidate,
    /// As the one probe start of a back-off interval.
    Probe,
}

impl Role {
    /// The cause the event `instance.starting` names.
    pub(crate) fn cause(self) -> &'static str {
        match self {
            Role::Normal => "scaler",
            Role::Candidate => "change",
            Role::Probe => "crash_loop_probe",
        }
    }
}

pub(crate) struct Instance {
    pub id: InstanceId,
    pub iref: InstanceRef,
    /// The spec it was started from. `None` for an adopted instance of a
    /// spec the space no longer wants.
    pub spec: Option<Arc<WantedSpec>>,
    pub version_id: VersionId,
    pub generation: u64,
    pub state: InstanceState,
    pub role: Role,
    /// Sessions (session unit) or requests in flight (request unit).
    pub in_use: u32,
    /// Milliseconds since the Unix epoch.
    pub started_wall: i64,
    /// Clock time from which `startup_timeout` runs.
    pub started: u64,
    /// The backend's `start` has returned. Nothing else is asked of the
    /// backend about the instance before that.
    pub launched: bool,
    /// A check or a stop is in flight.
    pub busy: bool,
    /// A stop was sent and has not been answered. A check that was
    /// under way when it was sent no longer counts.
    pub stop_sent: bool,
    /// What the check in flight asks, beyond the status.
    pub asked: Asked,
    /// The readiness check has passed; the warm-up request, if the plan
    /// has one, has not been answered yet.
    pub readiness_passed: bool,
    /// When the next check, or the next attempt to stop, is due.
    pub next_check: u64,
    pub health_failures: u32,
    /// Since when no slot has been in use, while that is so.
    pub idle_since: Option<u64>,
    pub drain_deadline: u64,
    /// A draining instance is not stopped for being empty before this.
    pub hold_until: u64,
    /// Set for an adopted instance: the wall time of its adoption.
    pub adopted_wall: Option<i64>,
    /// Sessions from before the adoption that have closed since.
    pub forgotten: HashSet<RoutingSessionId>,
    /// Bytes counted against the host budget.
    pub memory: u64,
    /// The backend it runs on, whose budget it is counted against.
    pub backend: String,
    /// Read the instance's output when stopping it.
    pub want_tail: bool,
    /// The instance counts as crashed for its failed health checks while
    /// its process may still run, and it had work in hand then: it is
    /// stopped with the stop grace, so that what it was answering can be
    /// answered to the end.
    pub ends_gently: bool,
    /// Stopped with no grace, as a crash is (C75, piece 5.2d3): the node
    /// that must not run it does not wait for it to end gently.
    pub quick_stop: bool,
    /// The user it was started for (`identity = "start"`). Only this
    /// user's requests are ever sent to it.
    pub user: Option<UserId>,
    /// Its place among the nodes of a cluster (stage 5, piece 5.2c1).
    pub place: Place,
    /// A moving deadline was armed for it by this Hub (piece 5.2d3): the
    /// Hub moves it on until the instance ends, whatever its space says
    /// now, or the host would stop it.
    pub armed: bool,
}

pub(crate) fn probe_interval(readiness: &Readiness) -> Duration {
    match readiness {
        Readiness::HttpGet { interval, .. } => interval.as_std().max(Duration::from_millis(10)),
    }
}

fn ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// What a check asks of an instance, beyond its status.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Asked {
    /// Nothing: the status alone.
    #[default]
    Status,
    Readiness,
    /// The one warm-up request.
    Warmup,
    /// The plan's health check.
    Health,
}

/// What a pass decides for one instance.
enum Todo {
    Nothing,
    Crash(Option<ErrorCode>, &'static str),
    Check(Asked, Option<Check>),
    Drain(&'static str),
    Stop(&'static str),
    SendStop,
}

impl SpaceCore {
    /// The spec whose timings govern an instance. Dispatch settings apply
    /// at once, so an instance of the current generation follows the
    /// space's current spec, not the one it was started from.
    pub(crate) fn spec_of<'a>(&'a self, instance: &'a Instance) -> Option<&'a Arc<WantedSpec>> {
        if instance.generation == self.generation {
            self.current.as_ref().or(instance.spec.as_ref())
        } else {
            instance.spec.as_ref().or(self.current.as_ref())
        }
    }

    pub(crate) fn instance_event(
        &self,
        instance: &Instance,
        kind: &str,
        reason: Option<ErrorCode>,
        cause: Option<&str>,
    ) {
        self.event(
            kind,
            reason,
            json!({
                "instance": instance.id.as_str(),
                "version_id": instance.version_id,
                "cause": cause,
            }),
        );
    }

    /// Creates an instance in `starting` and asks the backend to start
    /// it. The caller has taken room in the host budget.
    pub(crate) fn start_instance(
        &mut self,
        spec: &Arc<WantedSpec>,
        generation: u64,
        role: Role,
        now: u64,
    ) -> InstanceId {
        self.start_instance_for(spec, generation, role, None, now)
    }

    /// As `start_instance`, for one user when `bound` names one.
    pub(crate) fn start_instance_for(
        &mut self,
        spec: &Arc<WantedSpec>,
        generation: u64,
        role: Role,
        bound: Option<Bound>,
        now: u64,
    ) -> InstanceId {
        // A change's instance starts before its activation is written:
        // it is held to twice the maximum (C126(2)).
        let reason = match role {
            Role::Candidate => ClaimReason::Candidate,
            Role::Normal | Role::Probe => ClaimReason::Demand,
        };
        self.start_instance_as(spec, generation, role, bound, reason, now)
    }

    /// As `start_instance_for`, with the reason its place is asked for.
    pub(crate) fn start_instance_as(
        &mut self,
        spec: &Arc<WantedSpec>,
        generation: u64,
        role: Role,
        bound: Option<Bound>,
        reason: ClaimReason,
        now: u64,
    ) -> InstanceId {
        let places = self.places();
        let id = InstanceId::new();
        let wall = self.ctx.clock.wall_ms();
        let instance = Instance {
            id: id.clone(),
            iref: InstanceRef::new(id.clone()),
            spec: Some(Arc::clone(spec)),
            version_id: spec.version_id,
            generation,
            state: InstanceState::Starting,
            role,
            in_use: 0,
            started_wall: wall,
            started: now,
            launched: false,
            busy: false,
            stop_sent: false,
            asked: Asked::Status,
            readiness_passed: false,
            next_check: now,
            health_failures: 0,
            idle_since: None,
            drain_deadline: u64::MAX,
            hold_until: 0,
            adopted_wall: None,
            forgotten: HashSet::new(),
            memory: spec.settings.memory.as_bytes(),
            backend: spec.backend.clone(),
            want_tail: false,
            ends_gently: false,
            quick_stop: false,
            user: bound.as_ref().map(|b| b.user),
            place: if places { Place::Asked } else { Place::None },
            armed: false,
        };
        // Where places are asked for, the instance is starting once it
        // has one: the event is written then.
        if !places {
            self.instance_event(&instance, "instance.starting", None, Some(role.cause()));
        }
        self.instances.insert(id.clone(), instance);
        self.effects.push(Effect::Start {
            instance: id.clone(),
            spec: Arc::clone(spec),
            started_at: wall,
            bound,
            reason,
        });
        id
    }

    /// Lets time act on every instance.
    pub(crate) fn advance_instances(&mut self, now: u64) {
        let wall = self.ctx.clock.wall_ms();
        let ids: Vec<InstanceId> = self.instances.keys().cloned().collect();
        for id in ids {
            let Some(instance) = self.instances.get(&id) else {
                continue;
            };
            let spec = self.spec_of(instance);
            let settings = spec.map(|s| &s.settings);
            let due = !instance.busy && now >= instance.next_check;
            let todo = match instance.state {
                // Its place is being asked for: it has not begun to
                // start, and no time runs against it.
                InstanceState::Starting if instance.place == Place::Asked => Todo::Nothing,
                InstanceState::Starting => {
                    let limit = settings.map_or(u64::MAX, |s| s.startup_timeout.as_millis());
                    if now.saturating_sub(instance.started) >= limit {
                        Todo::Crash(Some(ErrorCode::InstanceReadinessTimeout), "startup_timeout")
                    } else if instance.launched && due {
                        // No request outlasts the time the instance has
                        // left to become ready.
                        let left = Duration::from_millis(
                            limit.saturating_sub(now.saturating_sub(instance.started)),
                        );
                        let within = |mut check: Check| {
                            check.timeout = check.timeout.min(left);
                            check
                        };
                        match spec.and_then(|s| s.warmup.as_ref()) {
                            Some(warmup) if instance.readiness_passed => {
                                Todo::Check(Asked::Warmup, Some(within(Check::from_warmup(warmup))))
                            }
                            _ => Todo::Check(
                                Asked::Readiness,
                                spec.map(|s| within(Check::from_readiness(&s.readiness))),
                            ),
                        }
                    } else {
                        Todo::Nothing
                    }
                }
                InstanceState::Ready => {
                    let age =
                        u64::try_from(wall.saturating_sub(instance.started_wall)).unwrap_or(0);
                    let too_old = settings
                        .and_then(|s| s.max_lifetime)
                        .is_some_and(|max| age >= max.as_millis());
                    if too_old {
                        Todo::Drain("max_lifetime")
                    } else if due {
                        // With a health check in the plan, every check of
                        // a ready instance makes it.
                        match spec.and_then(|s| s.health.as_ref()) {
                            Some(health) => {
                                Todo::Check(Asked::Health, Some(Check::from_readiness(health)))
                            }
                            None => Todo::Check(Asked::Status, None),
                        }
                    } else {
                        Todo::Nothing
                    }
                }
                InstanceState::Draining => {
                    if instance.in_use == 0 && now >= instance.hold_until {
                        Todo::Stop("drained")
                    } else if now >= instance.drain_deadline {
                        Todo::Stop("drain_timeout")
                    } else if due {
                        Todo::Check(Asked::Status, None)
                    } else {
                        Todo::Nothing
                    }
                }
                // A stop does not wait for a check that is under way: a
                // warm-up request may take minutes. It waits only for
                // its own retry.
                InstanceState::Stopping | InstanceState::Crashed
                    if instance.launched
                        && !instance.stop_sent
                        && (instance.busy || now >= instance.next_check) =>
                {
                    Todo::SendStop
                }
                _ => Todo::Nothing,
            };
            match todo {
                Todo::Nothing => {}
                Todo::Crash(reason, cause) => self.crash(&id, reason, cause, now),
                Todo::Drain(cause) => self.drain(&id, cause, now),
                Todo::Stop(cause) => {
                    self.stop(&id, cause, now);
                }
                Todo::Check(asked, probe) => {
                    if let Some(instance) = self.instances.get_mut(&id) {
                        instance.busy = true;
                        instance.asked = asked;
                        self.effects.push(Effect::Check {
                            instance: instance.iref.clone(),
                            probe,
                        });
                    }
                }
                Todo::SendStop => self.send_stop(&id),
            }
        }
    }

    fn send_stop(&mut self, id: &InstanceId) {
        let Some(instance) = self.instances.get(id) else {
            return;
        };
        // A crashed instance has nothing left to end gently; the stop
        // only clears what the backend kept for it. One that counts as
        // crashed for its health checks is another matter: its process
        // may run and be half-way through an answer, which a visitor
        // would get cut off. It is asked to end first, like any other.
        let grace = if instance.quick_stop
            || (instance.state == InstanceState::Crashed && !instance.ends_gently)
        {
            Duration::ZERO
        } else {
            self.spec_of(instance)
                .map_or(FALLBACK_STOP_GRACE, |s| s.settings.stop_grace.as_std())
        };
        let effect = Effect::Stop {
            instance: instance.iref.clone(),
            grace,
            tail: instance.want_tail,
        };
        if let Some(instance) = self.instances.get_mut(id) {
            instance.busy = true;
            instance.stop_sent = true;
        }
        self.effects.push(effect);
    }

    /// Applies what the backend answered.
    pub(crate) fn apply(&mut self, outcome: Outcome, now: u64) {
        match outcome {
            Outcome::Started {
                instance,
                result,
                armed,
            } => self.on_started(&instance, result, armed, now),
            Outcome::Checked {
                instance,
                status,
                probe,
            } => self.on_checked(&instance, status, probe, now),
            Outcome::Stopped {
                instance,
                result,
                tail,
            } => self.on_stopped(&instance, result.is_ok(), tail, now),
            Outcome::Unplaced {
                instance,
                reason,
                wanted,
            } => self.on_unplaced(&instance, reason, wanted, now),
            Outcome::Placed(answer) => self.on_place_answer(answer, now),
            Outcome::Elsewhere { instance } => self.on_user_elsewhere(&instance, now),
            Outcome::Held { instance, holder } => self.on_held(&instance, holder, now),
        }
    }

    fn on_started(
        &mut self,
        id: &InstanceId,
        result: openseat_types::Result<()>,
        armed: bool,
        now: u64,
    ) {
        let Some(instance) = self.instances.get_mut(id) else {
            return;
        };
        instance.launched = true;
        instance.armed |= armed;
        instance.next_check = now;
        if result.is_ok() {
            self.missing_in_a_row = 0;
        }
        if let Err(error) = result
            && instance.state == InstanceState::Starting
        {
            if openseat_exec::error::refused_before_start(&error) {
                self.refuse_start(id, &error, false, now);
                return;
            }
            // A start that failed for a reason that is not the
            // application's (stage 6, §6: the cluster could not be
            // reached, a node refused the pod) is no crash either, but
            // something of it may be left: it is stopped as an instance
            // that started is.
            if openseat_exec::error::start_failed_without_crash(&error) {
                self.refuse_start(id, &error, true, now);
                return;
            }
            self.event(
                "instance.start_failed",
                Some(error.code),
                json!({ "instance": id.as_str(), "message": error.message }),
            );
            self.crash(
                id,
                Some(ErrorCode::InstanceExitedAtStart),
                "start_failed",
                now,
            );
        }
    }

    /// The set of backends refused the start before any backend was asked
    /// (C52, C59): nothing runs, so nothing is stopped, and the budget's
    /// room is given back at once. It is no crash: the space does not back
    /// off. Those waiting are told the refusal's own code, and the next
    /// start waits a moment, so that a backend that stays stopped is not
    /// asked again without pause.
    ///
    /// With `may_remain` a backend was asked and failed the start for a
    /// reason that is not the application's, and may have left something
    /// of it: the same holds, except that the instance is stopped, and
    /// keeps its room in the budget until the backend has answered the
    /// stop.
    fn refuse_start(
        &mut self,
        id: &InstanceId,
        error: &openseat_types::Error,
        may_remain: bool,
        now: u64,
    ) {
        let Some(instance) = self.instances.get(id) else {
            return;
        };
        let role = instance.role;
        let user = instance.user;
        self.event(
            "instance.start_failed",
            Some(error.code),
            if may_remain {
                json!({ "instance": id.as_str(), "message": error.message, "crash": false })
            } else {
                json!({ "instance": id.as_str(), "message": error.message, "refused": true })
            },
        );
        self.detach(id);
        let asked_again = match role {
            Role::Candidate => self.candidate_refused(id, error),
            Role::Probe => {
                self.backoff.probe_refused();
                false
            }
            Role::Normal => false,
        };
        if let Some(theirs) = user.and_then(|u| self.user_backoff.get_mut(&u)) {
            theirs.probe_refused();
        }
        // A change's instance that is asked for once more (C152(5)) is
        // about to start: those who wait keep waiting for it, and the
        // space refuses nothing for this answer (C153).
        if !asked_again {
            let pause = if error.code == ErrorCode::BackendEnvironmentMissing {
                self.missing_in_a_row = self.missing_in_a_row.saturating_add(1);
                missing_retry_ms(self.missing_in_a_row)
            } else {
                stop_retry_ms()
            };
            self.refused = Some(Refused {
                until: now.saturating_add(pause),
                code: error.code,
                message: error.message.clone(),
            });
            self.refuse_waiters(error.code, &error.message);
            self.page_demand.clear();
        }
        if may_remain {
            // The stop is sent at the next look and asked again until the
            // backend answers it; the instance is retired then.
            if let Some(instance) = self.instances.get_mut(id) {
                instance.state = InstanceState::Stopping;
                instance.role = Role::Normal;
                instance.next_check = now;
            }
            return;
        }
        self.rollout_output(id, Vec::new());
        self.retire(id, InstanceState::Exited);
    }

    /// Whether starts wait after a refusal; one whose time is over ends.
    pub(crate) fn start_refused(&mut self, now: u64) -> bool {
        match &self.refused {
            Some(refused) if now < refused.until => true,
            Some(_) => {
                self.refused = None;
                false
            }
            None => false,
        }
    }

    fn on_checked(
        &mut self,
        id: &InstanceId,
        status: openseat_types::Result<Status>,
        probe: Option<ProbeResult>,
        now: u64,
    ) {
        let health_interval = ms(self.ctx.options.health_interval);
        let Some(instance) = self.instances.get(id) else {
            return;
        };
        if instance.stop_sent {
            // The answer of a check that a stop overtook.
            return;
        }
        let spec = self.spec_of(instance);
        let allowed = spec.map_or(3, |s| s.settings.health_failures);
        let interval = match instance.state {
            InstanceState::Starting => {
                spec.map_or(health_interval, |s| ms(probe_interval(&s.readiness)))
            }
            // The plan's health check sets its own pace.
            InstanceState::Ready => spec
                .and_then(|s| s.health.as_ref())
                .map_or(health_interval, |health| ms(probe_interval(health))),
            _ => health_interval,
        };
        let asked = instance.asked;
        let has_warmup = spec.is_some_and(|s| s.warmup.is_some());
        let state = instance.state;
        let serving = matches!(state, InstanceState::Ready | InstanceState::Draining);
        let Some(instance) = self.instances.get_mut(id) else {
            return;
        };
        instance.busy = false;
        instance.next_check = now.saturating_add(interval);
        if !serving && state != InstanceState::Starting {
            // It was stopped or has crashed while the check was under way.
            instance.next_check = now;
            return;
        }
        match status {
            Err(error) if error.code == ErrorCode::InstanceLost => self.lose(id, now),
            Ok(Status::Exited { reason, .. }) => {
                let oom = reason == ExitReason::OomKilled;
                let code = if oom {
                    Some(ErrorCode::InstanceOomKilled)
                } else if state == InstanceState::Starting {
                    Some(ErrorCode::InstanceExitedAtStart)
                } else {
                    // No reason code exists for an exit after start-up.
                    None
                };
                self.crash(id, code, if oom { "oom_killed" } else { "exited" }, now);
            }
            Ok(_) if state == InstanceState::Starting => match (asked, probe) {
                (Asked::Warmup, Some(ProbeResult::Passed)) => self.make_ready(id, now),
                // One request, and it was not answered as the plan
                // expects: the instance did not become ready.
                (Asked::Warmup, Some(ProbeResult::Failed(why))) => {
                    self.event(
                        "instance.warmup_failed",
                        Some(ErrorCode::InstanceReadinessTimeout),
                        json!({ "instance": id.as_str(), "message": why }),
                    );
                    self.crash(
                        id,
                        Some(ErrorCode::InstanceReadinessTimeout),
                        "warmup_failed",
                        now,
                    );
                }
                (_, Some(ProbeResult::Passed)) if has_warmup => {
                    // The warm-up follows at once.
                    instance.readiness_passed = true;
                    instance.next_check = now;
                }
                (_, Some(ProbeResult::Passed)) => self.make_ready(id, now),
                _ => {}
            },
            // The plan's health check did not pass.
            Ok(Status::Running)
                if state == InstanceState::Ready
                    && asked == Asked::Health
                    && !probe.as_ref().is_some_and(ProbeResult::passed) =>
            {
                instance.health_failures += 1;
                let failures = instance.health_failures;
                let why = match probe {
                    Some(ProbeResult::Failed(why)) => why,
                    _ => "the check was not made".to_owned(),
                };
                self.event(
                    "instance.health_check_failed",
                    None,
                    json!({ "instance": id.as_str(), "failures": failures, "message": why }),
                );
                if failures >= allowed {
                    self.crash(id, None, "unhealthy", now);
                }
            }
            Ok(Status::Running) => instance.health_failures = 0,
            // The status cannot be read, or the listener of an instance
            // that was ready is gone: a failed health check.
            Ok(Status::Starting) | Err(_) => {
                if serving {
                    instance.health_failures += 1;
                    if instance.health_failures >= allowed {
                        self.crash(id, None, "unhealthy", now);
                    }
                }
            }
        }
    }

    fn on_stopped(&mut self, id: &InstanceId, ok: bool, tail: Vec<String>, now: u64) {
        let Some(instance) = self.instances.get_mut(id) else {
            return;
        };
        instance.busy = false;
        instance.stop_sent = false;
        self.rollout_output(id, tail);
        let Some(instance) = self.instances.get_mut(id) else {
            return;
        };
        if !ok {
            // The workload may still exist. Ask again later.
            instance.next_check = now.saturating_add(stop_retry_ms());
            return;
        }
        match instance.state {
            InstanceState::Stopping => {
                let instance = &self.instances[id];
                self.instance_event(
                    instance,
                    "instance.exited",
                    Some(ErrorCode::InstanceStopped),
                    None,
                );
                self.retire(id, InstanceState::Exited);
            }
            InstanceState::Crashed => self.retire(id, InstanceState::Crashed),
            _ => {}
        }
    }

    /// `starting` to `ready`.
    pub(crate) fn make_ready(&mut self, id: &InstanceId, now: u64) {
        let Some(instance) = self.instances.get_mut(id) else {
            return;
        };
        instance.state = InstanceState::Ready;
        instance.idle_since = Some(now);
        instance.health_failures = 0;
        let took = now.saturating_sub(instance.started);
        let role = instance.role;
        instance.role = Role::Normal;
        let instance = &self.instances[id];
        self.proven = self.proven.max(instance.generation);
        if let Some(user) = instance.user {
            self.user_instance_ready(user);
        }
        let instance = &self.instances[id];
        self.instance_event(instance, "instance.ready", None, None);
        if let (Some(metrics), Some(name), Some(spec)) =
            (&self.ctx.metrics, &self.name, &instance.spec)
        {
            metrics.instance_start(name, &spec.content_type, Duration::from_millis(took));
        }
        match role {
            Role::Normal => {}
            Role::Candidate => self.candidate_ready(id, now),
            Role::Probe => self.end_backoff("probe_ready"),
        }
    }

    /// Ends the crash back-off, if one is in effect.
    pub(crate) fn end_backoff(&mut self, cause: &str) {
        if self.backoff.clear() {
            self.event("space.crash_loop_ended", None, json!({ "cause": cause }));
        }
        // Instances that were started as probes are ordinary from now on.
        for instance in self.instances.values_mut() {
            if instance.role == Role::Probe {
                instance.role = Role::Normal;
            }
        }
    }

    /// To `crashed`: the process is gone or counts as gone.
    pub(crate) fn crash(
        &mut self,
        id: &InstanceId,
        reason: Option<ErrorCode>,
        cause: &'static str,
        now: u64,
    ) {
        let Some(instance) = self.instances.get_mut(id) else {
            return;
        };
        if instance.state.is_terminal() || instance.state == InstanceState::Stopping {
            return;
        }
        let at_start = instance.state == InstanceState::Starting;
        instance.ends_gently = cause == "unhealthy" && instance.in_use > 0;
        instance.state = InstanceState::Crashed;
        instance.next_check = now;
        let role = instance.role;
        self.detach(id);
        if at_start {
            self.user_start_failed(id, reason, cause, now);
        }
        let instance = &self.instances[id];
        self.instance_event(instance, "instance.crashed", reason, Some(cause));
        if let (Some(metrics), Some(name)) = (&self.ctx.metrics, &self.name) {
            metrics.instance_crash(name, reason.map_or(cause, ErrorCode::as_str));
        }
        let gated = role == Role::Candidate && self.rollout.as_ref().is_some_and(|r| !r.committed);
        match role {
            Role::Candidate => self.candidate_failed(id, reason, cause, now),
            Role::Probe => {
                self.backoff.probe_failed(now);
                self.event(
                    "space.crash_loop",
                    Some(ErrorCode::SpaceCrashLoop),
                    json!({
                        "cause": "probe_failed",
                        "next_probe_in_ms": self.backoff.interval(),
                    }),
                );
            }
            Role::Normal => {}
        }
        // One user's instance of a spec that has been seen to work counts
        // against that user, and not against the others.
        if !gated && role == Role::Normal && self.crash_is_the_user_s(id, now) {
            return;
        }
        // A new spec that never served does not count against the space;
        // what ran before still serves.
        if !gated && role != Role::Probe && self.backoff.record_crash(now) {
            self.event(
                "space.crash_loop",
                Some(ErrorCode::SpaceCrashLoop),
                json!({
                    "cause": "entered",
                    "next_probe_in_ms": self.backoff.interval(),
                }),
            );
            self.refuse_waiters(
                ErrorCode::SpaceCrashLoop,
                "the application keeps crashing at start; see its log",
            );
            self.page_demand.clear();
        }
    }

    /// To `lost`: the backend no longer knows the instance.
    fn lose(&mut self, id: &InstanceId, now: u64) {
        let Some(instance) = self.instances.get(id) else {
            return;
        };
        let role = instance.role;
        let iref = instance.iref.clone();
        self.instance_event(
            instance,
            "instance.lost",
            Some(ErrorCode::InstanceLost),
            None,
        );
        self.detach(id);
        match role {
            Role::Candidate => {
                self.candidate_failed(id, Some(ErrorCode::InstanceLost), "lost", now);
            }
            Role::Probe => self.backoff.probe_failed(now),
            Role::Normal => {}
        }
        self.rollout_output(id, Vec::new());
        self.retire(id, InstanceState::Lost);
        // Clears what the backend may still keep for it. The answer is
        // of no interest.
        self.effects.push(Effect::Stop {
            instance: iref,
            grace: Duration::ZERO,
            tail: false,
        });
    }

    /// `ready` to `draining`: no new sessions, existing ones may finish.
    /// An instance that is still starting is stopped instead.
    pub(crate) fn drain(&mut self, id: &InstanceId, cause: &'static str, now: u64) {
        let Some(instance) = self.instances.get(id) else {
            return;
        };
        match instance.state {
            InstanceState::Ready => {
                let limit = self
                    .spec_of(instance)
                    .map_or(FALLBACK_DRAIN_MS, |s| s.settings.drain_timeout.as_millis());
                let Some(instance) = self.instances.get_mut(id) else {
                    return;
                };
                instance.state = InstanceState::Draining;
                instance.drain_deadline = now.saturating_add(limit);
                let instance = &self.instances[id];
                self.instance_event(instance, "instance.draining", None, Some(cause));
            }
            InstanceState::Starting => {
                self.stop(id, cause, now);
            }
            _ => {}
        }
    }

    /// To `stopping`. Its sessions close. Returns false if there is no
    /// such instance or it is ending already.
    pub(crate) fn stop(&mut self, id: &InstanceId, cause: &'static str, now: u64) -> bool {
        let Some(instance) = self.instances.get_mut(id) else {
            return false;
        };
        if !matches!(
            instance.state,
            InstanceState::Starting | InstanceState::Ready | InstanceState::Draining
        ) {
            return false;
        }
        instance.state = InstanceState::Stopping;
        instance.next_check = now;
        let role = instance.role;
        instance.role = Role::Normal;
        self.detach(id);
        let instance = &self.instances[id];
        self.instance_event(instance, "instance.stopping", None, Some(cause));
        match role {
            Role::Probe => self.backoff.probe_failed(now),
            Role::Candidate => {
                self.candidate_failed(id, Some(ErrorCode::InstanceStopped), cause, now);
            }
            Role::Normal => {}
        }
        true
    }

    /// Closes the sessions and forgets the leases of an instance that
    /// stops serving.
    pub(crate) fn detach(&mut self, id: &InstanceId) {
        self.sessions.retain(|_, s| &s.instance != id);
        self.leases.retain(|_, l| &l.instance != id);
        if let Some(instance) = self.instances.get_mut(id) {
            instance.in_use = 0;
            instance.idle_since = None;
        }
    }
}
