//! Adoption at Hub start-up: find the instances an earlier Hub process
//! left running and route to them again (core specification, section 8).

use crate::api::{AdoptionReport, Dispatcher, WantedSpec};
use crate::instance::{Asked, Instance, Role};
use openseat_exec::set::BackendState;
use openseat_exec::{Check, InstanceRef, ListedInstance};
use openseat_types::api::instances::InstanceState;
use openseat_types::error::{ErrorCode, Result};
use openseat_types::event::Event;
use openseat_types::id::SpaceId;
use openseat_types::settings::Identity;
use openseat_types::spec::InstanceMetadata;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinSet;

/// The grace given to an instance that is stopped because nothing wants
/// it. Its settings are not known.
const UNWANTED_STOP_GRACE: Duration = Duration::from_secs(10);

/// An instance that is kept.
struct Kept {
    instance: InstanceRef,
    metadata: InstanceMetadata,
    spec: Arc<WantedSpec>,
    /// The backend that listed it, which runs it.
    backend: String,
    /// It runs the spec its space wants, on the backend its version is on.
    current: bool,
    /// It passed the one readiness check.
    ready: bool,
}

impl Dispatcher {
    /// Takes over the instances the backends hold. Call it once, when the
    /// Hub starts, before anything else, with what every deployed space
    /// should run.
    ///
    /// * An instance without readable metadata, of a space not in
    ///   `wanted`, that has exited, or listed by a backend that is
    ///   `stopped`, is stopped.
    /// * An instance of another spec than its space wants, or listed by
    ///   another backend than the one its space's version is on, drains.
    ///   It keeps serving the sessions that return to it, and is stopped
    ///   when it has had none for `idle_timeout`, or after
    ///   `drain_timeout`.
    /// * Any other instance is `ready` again after one readiness check,
    ///   with no sessions counted; they are counted as they return with
    ///   their routing value. If the check fails, the instance is checked
    ///   again like one that is starting.
    ///
    /// Every space in `wanted` then wants its spec, whether or not an
    /// instance of it was found.
    ///
    /// A backend that cannot list its instances, or whose state cannot be
    /// read, is held: nothing starts on it and none of its instances is
    /// taken as gone, so that no second copy starts beside instances that
    /// may still run. Its spaces want their spec all the same. The other
    /// backends' instances are adopted and served. [`Dispatcher::adopt_held`]
    /// lists the held backends again.
    pub async fn adopt(&self, wanted: Vec<(SpaceId, WantedSpec)>) -> Result<AdoptionReport> {
        let wanted: HashMap<SpaceId, Arc<WantedSpec>> = wanted
            .into_iter()
            .map(|(space, spec)| (space, Arc::new(spec)))
            .collect();
        let mut report = AdoptionReport {
            spaces: wanted.len(),
            ..AdoptionReport::default()
        };
        let mut found = Vec::new();
        for (name, listed) in self.ctx.backend.list().await {
            match listed {
                Ok(listed) => found.push((name, listed)),
                Err(e) => self.hold(name, e.message, &mut report),
            }
        }
        let kept = self
            .take_over(found, |space| wanted.get(&space).cloned(), &mut report)
            .await;
        let mut by_space = by_space(kept);
        for (space, spec) in &wanted {
            let shared = self.find_or_create(*space);
            self.place(
                &shared,
                spec,
                by_space.remove(space).unwrap_or_default(),
                &mut report,
            );
        }
        sort(&mut report);
        Ok(report)
    }

    /// Lists each held backend again. The instances of one that answers
    /// are adopted as [`Dispatcher::adopt`] adopts them, against what each
    /// space wants now, and its spaces may start instances again. One that
    /// still does not answer stays held.
    pub async fn adopt_held(&self) -> AdoptionReport {
        let mut report = AdoptionReport::default();
        let mut found = Vec::new();
        for name in self.held_backends() {
            match self.ctx.backend.list_backend(&name).await {
                Ok(listed) => found.push((name, listed)),
                Err(e) => report.held.push((name, e.message)),
            }
        }
        if found.is_empty() {
            return report;
        }
        let names: Vec<String> = found.iter().map(|(name, _)| name.clone()).collect();
        let kept = self
            .take_over(
                found,
                |space| {
                    self.find(space)
                        .and_then(|shared| shared.lock().current.clone())
                },
                &mut report,
            )
            .await;
        for (space, found) in by_space(kept) {
            if let Some(shared) = self.find(space) {
                let spec = Arc::clone(&found[0].spec);
                self.place(&shared, &spec, found, &mut report);
            }
        }
        {
            let mut budgets = self.ctx.budgets();
            for name in &names {
                // A state that could not be read holds it again.
                if !report.held.iter().any(|(held, _)| held == name) {
                    budgets.release_hold(name);
                }
            }
        }
        self.poke_all();
        sort(&mut report);
        report
    }

    fn hold(&self, name: String, why: String, report: &mut AdoptionReport) {
        self.ctx.budgets().hold(&name);
        report.held.push((name, why));
    }

    /// Sorts what the backends listed: what is stopped, what is checked
    /// and kept, and what drains. `wanted` is what a space wants.
    async fn take_over(
        &self,
        found: Vec<(String, Vec<ListedInstance>)>,
        wanted: impl Fn(SpaceId) -> Option<Arc<WantedSpec>>,
        report: &mut AdoptionReport,
    ) -> Vec<Kept> {
        let mut unwanted: Vec<(InstanceRef, Option<SpaceId>, &'static str)> = Vec::new();
        let mut checks = JoinSet::new();
        let mut kept: Vec<Kept> = Vec::new();
        for (name, listed) in found {
            let stopped = match self.ctx.backend.state_of(&name).await {
                Ok(state) => state == BackendState::Stopped,
                Err(e) => {
                    self.hold(name, e.message, report);
                    continue;
                }
            };
            for ListedInstance {
                instance,
                metadata,
                status,
            } in listed
            {
                if stopped {
                    let space = metadata.as_ref().map(|m| m.space_id);
                    unwanted.push((instance, space, "backend_stopped"));
                    continue;
                }
                let Some(metadata) = metadata.filter(|m| m.instance_id == instance.instance_id)
                else {
                    unwanted.push((instance, None, "metadata_unreadable"));
                    continue;
                };
                let Some(spec) = wanted(metadata.space_id) else {
                    unwanted.push((instance, Some(metadata.space_id), "space_unknown"));
                    continue;
                };
                if status.is_exited() {
                    unwanted.push((instance, Some(metadata.space_id), "exited"));
                    continue;
                }
                let per_user = spec.settings.identity == Identity::Start;
                if per_user && metadata.user_id.is_none() {
                    // An instance of nobody cannot serve where each user
                    // has their own.
                    unwanted.push((instance, Some(metadata.space_id), "no_user"));
                    continue;
                }
                // An instance on another backend than its space's version
                // is left there by a move: it drains (C40).
                let current = metadata.spec_hash == spec.spec_hash
                    && metadata.version_id == spec.version_id
                    && (per_user || metadata.user_id.is_none())
                    && name == spec.backend;
                if current {
                    let backend = Arc::clone(&self.ctx.backend);
                    let check = Check::from_readiness(&spec.readiness);
                    let name = name.clone();
                    checks.spawn(async move {
                        let ready = backend.probe(&instance, &check).await.passed();
                        Kept {
                            instance,
                            metadata,
                            spec,
                            backend: name,
                            current: true,
                            ready,
                        }
                    });
                } else {
                    kept.push(Kept {
                        instance,
                        metadata,
                        spec,
                        backend: name.clone(),
                        current: false,
                        ready: false,
                    });
                }
            }
        }

        // The checks and the stops run side by side, so that a Hub with
        // many instances routes again quickly.
        let mut stops = JoinSet::new();
        for (instance, space, why) in unwanted {
            let backend = Arc::clone(&self.ctx.backend);
            stops.spawn(async move {
                let result = backend.stop(&instance, UNWANTED_STOP_GRACE).await;
                (instance, space, why, result)
            });
        }
        while let Some(joined) = checks.join_next().await {
            if let Ok(found) = joined {
                kept.push(found);
            }
        }
        while let Some(joined) = stops.join_next().await {
            let Ok((instance, space, why, result)) = joined else {
                continue;
            };
            let mut event = Event::new("instance.exited", self.ctx.clock.wall_ms())
                .reason(ErrorCode::InstanceStopped)
                .detail(json!({
                    "instance": instance.instance_id.as_str(),
                    "cause": why,
                    "adoption": true,
                    "stop_failed": result.as_ref().err().map(|e| e.message.clone()),
                }));
            if let Some(space) = space {
                event = event.space(space);
            }
            self.ctx.events.record(event);
            report.stopped.push((instance.instance_id, why));
        }
        kept
    }

    /// Gives a space the spec it wants, if it has none yet, and the
    /// instances that were kept for it.
    fn place(
        &self,
        shared: &Arc<crate::space::Shared>,
        spec: &Arc<WantedSpec>,
        found: Vec<Kept>,
        report: &mut AdoptionReport,
    ) {
        {
            let mut core = shared.lock();
            let now = self.ctx.clock.now();
            let wall = self.ctx.clock.wall_ms();
            if core.current.is_none() {
                core.name = Some(spec.space_name.clone());
                core.current = Some(Arc::clone(spec));
                core.generation += 1;
                // What was adopted as current has shown that it starts.
                core.proven = core.generation;
            }
            let s = &spec.settings;
            // Sessions get this long to return before an instance may be
            // stopped for being empty.
            let hold = s.idle_timeout.as_millis().min(s.drain_timeout.as_millis());
            for found in found {
                let id = found.instance.instance_id.clone();
                if core.instances.contains_key(&id) {
                    continue;
                }
                let state = match (found.current, found.ready) {
                    (true, true) => InstanceState::Ready,
                    (true, false) => InstanceState::Starting,
                    (false, _) => InstanceState::Draining,
                };
                let generation = if found.current { core.generation } else { 0 };
                let memory = s.memory.as_bytes();
                let instance = Instance {
                    id: id.clone(),
                    iref: found.instance,
                    spec: found.current.then(|| Arc::clone(&found.spec)),
                    version_id: found.metadata.version_id,
                    generation,
                    state,
                    role: Role::Normal,
                    in_use: 0,
                    started_wall: found.metadata.started_at,
                    started: now,
                    launched: true,
                    busy: false,
                    stop_sent: false,
                    asked: Asked::Status,
                    readiness_passed: false,
                    next_check: now,
                    health_failures: 0,
                    // The idle timer starts at adoption.
                    idle_since: Some(now),
                    drain_deadline: now.saturating_add(s.drain_timeout.as_millis()),
                    hold_until: now.saturating_add(hold),
                    adopted_wall: Some(wall),
                    forgotten: HashSet::new(),
                    memory,
                    backend: found.backend.clone(),
                    want_tail: false,
                    ends_gently: false,
                    // The binding is what the instance itself carries.
                    user: found.metadata.user_id,
                };
                self.ctx.reserve(&found.backend, memory);
                let state_text = match state {
                    InstanceState::Ready => {
                        report.ready.push(id);
                        "ready"
                    }
                    InstanceState::Starting => {
                        report.starting.push(id);
                        "starting"
                    }
                    _ => {
                        report.draining.push(id);
                        "draining"
                    }
                };
                core.instance_event(&instance, "instance.adopted", None, Some(state_text));
                core.instances.insert(instance.id.clone(), instance);
            }
        }
        shared.poke();
    }
}

fn by_space(kept: Vec<Kept>) -> HashMap<SpaceId, Vec<Kept>> {
    let mut by_space: HashMap<SpaceId, Vec<Kept>> = HashMap::new();
    for found in kept {
        by_space
            .entry(found.metadata.space_id)
            .or_default()
            .push(found);
    }
    by_space
}

fn sort(report: &mut AdoptionReport) {
    report.ready.sort();
    report.starting.sort();
    report.draining.sort();
    report.stopped.sort();
    report.held.sort();
}
