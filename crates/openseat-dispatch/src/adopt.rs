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
use openseat_types::ports::Unseen;
use openseat_types::settings::Identity;
use openseat_types::spec::InstanceMetadata;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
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

/// An adoption under way, in [`crate::space::Ctx::adopting`].
struct Adopting<'a>(&'a AtomicUsize);

impl<'a> Adopting<'a> {
    fn begin(count: &'a AtomicUsize) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        Self(count)
    }
}

impl Drop for Adopting<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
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
        self.adopt_with(wanted, Vec::new()).await
    }

    /// [`Dispatcher::adopt`], and the instances of the spaces in `held`
    /// are left running and untouched: spaces whose spec could not be read
    /// (their version is recorded on no backend, as rows of an upgraded
    /// installation are until they are assigned, or on one that is not
    /// configured). Nothing is stopped because a record is missing. Each
    /// such instance is counted against its backend's budget.
    ///
    /// They are taken over when their space gets a spec: by
    /// [`Dispatcher::adopt_spaces`] once the records are there, or by a
    /// change of the space ([`Dispatcher::set_spec`]), which drains them as
    /// instances of an earlier spec.
    pub async fn adopt_with(
        &self,
        wanted: Vec<(SpaceId, WantedSpec)>,
        held: Vec<SpaceId>,
    ) -> Result<AdoptionReport> {
        let _adopting = Adopting::begin(&self.ctx.adopting);
        {
            let mut spaces = self.held_spaces();
            for space in held {
                spaces.entry(space).or_default();
            }
        }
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
                Err(e) => self.hold_backend(name, e.message, &mut report),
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
                true,
                &mut report,
            );
        }
        self.nothing_to_adopt();
        sort(&mut report);
        Ok(report)
    }

    /// Says that nothing of an earlier start is left to adopt, as is known
    /// after [`Dispatcher::adopt_with`]. For a caller that knows it without.
    pub fn nothing_to_adopt(&self) {
        self.ctx.adopted.store(true, Ordering::SeqCst);
    }

    /// Takes over the instances of held spaces (see
    /// [`Dispatcher::adopt_with`]) that now have a spec, as
    /// [`Dispatcher::adopt`] would have at start: for a caller that has
    /// recorded what was missing, such as the assignment of an upgraded
    /// installation's rows. Spaces not held are left as they are.
    pub async fn adopt_spaces(&self, wanted: Vec<(SpaceId, WantedSpec)>) -> AdoptionReport {
        let _adopting = Adopting::begin(&self.ctx.adopting);
        let mut report = AdoptionReport::default();
        let mut found: HashMap<String, Vec<ListedInstance>> = HashMap::new();
        let mut specs: HashMap<SpaceId, Arc<WantedSpec>> = HashMap::new();
        for (space, spec) in wanted {
            let Some(listed) = self.held_spaces().remove(&space) else {
                continue;
            };
            specs.insert(space, Arc::new(spec));
            for (backend, instance) in listed {
                self.ctx.release(&backend, 0);
                found.entry(backend).or_default().push(instance);
            }
        }
        report.spaces = specs.len();
        let kept = self
            .take_over(
                found.into_iter().collect(),
                |space| specs.get(&space).cloned(),
                &mut report,
            )
            .await;
        let mut by_space = by_space(kept);
        for (space, spec) in &specs {
            let shared = self.find_or_create(*space);
            self.place(
                &shared,
                spec,
                by_space.remove(space).unwrap_or_default(),
                true,
                &mut report,
            );
        }
        sort(&mut report);
        report
    }

    /// A change of a held space: its instances, of no spec it wants, drain
    /// and are then stopped on the backend that listed them.
    pub(crate) fn place_held(&self, shared: &Arc<crate::space::Shared>, spec: &Arc<WantedSpec>) {
        // Until they are placed they are neither held nor counted.
        let _adopting = Adopting::begin(&self.ctx.adopting);
        let Some(listed) = self.held_spaces().remove(&shared.id) else {
            return;
        };
        let mut found = Vec::new();
        for (
            backend,
            ListedInstance {
                instance, metadata, ..
            },
        ) in listed
        {
            self.ctx.release(&backend, 0);
            if let Some(metadata) = metadata {
                found.push(Kept {
                    instance,
                    metadata,
                    spec: Arc::clone(spec),
                    backend,
                    current: false,
                    ready: false,
                });
            }
        }
        let mut report = AdoptionReport::default();
        self.place(shared, spec, found, false, &mut report);
    }

    /// Whether instances of a space that `of` names were listed and wait for
    /// its spec.
    pub(crate) fn keeps_unread(&self, of: impl Fn(SpaceId) -> bool) -> bool {
        self.held_spaces()
            .iter()
            .any(|(space, listed)| of(*space) && !listed.is_empty())
    }

    /// Where this node may run instances that it does not count. Of a backend
    /// that has not listed its instances the dispatcher knows the spaces
    /// that want it now; which others have been on it the store knows.
    pub(crate) fn unseen(&self) -> Unseen {
        let backends = self.held_backends();
        let mut spaces: Vec<SpaceId> = {
            let held = self.held_spaces();
            let listed = held.iter().filter(|(_, listed)| !listed.is_empty());
            listed.map(|(space, _)| *space).collect()
        };
        if !backends.is_empty() {
            for shared in self.all_spaces() {
                let core = shared.lock();
                let on = core.current.as_ref().map(|spec| &spec.backend);
                if on.is_some_and(|on| backends.contains(on)) {
                    spaces.push(shared.id);
                }
            }
        }
        Unseen { spaces, backends }
    }

    pub(crate) fn held_spaces(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<SpaceId, Vec<(String, ListedInstance)>>> {
        self.ctx
            .held_spaces
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Lists each held backend again. The instances of one that answers
    /// are adopted as [`Dispatcher::adopt`] adopts them, against what each
    /// space wants now, and its spaces may start instances again. One that
    /// still does not answer stays held.
    pub async fn adopt_held(&self) -> AdoptionReport {
        self.adopt_held_paused().await.0
    }

    /// [`Dispatcher::adopt_held`], and no place is claimed for what was
    /// adopted, nor for anything else, until the second answer is dropped
    /// ([`Dispatcher::pause_claims`]). `None` when no backend answered. A
    /// listing may take long, so the pause begins after it.
    pub async fn adopt_held_paused(&self) -> (AdoptionReport, Option<crate::place::ClaimsPaused>) {
        let mut report = AdoptionReport::default();
        let mut found = Vec::new();
        for name in self.held_backends() {
            match self.ctx.backend.list_backend(&name).await {
                Ok(listed) => found.push((name, listed)),
                Err(e) => report.held.push((name, e.message)),
            }
        }
        if found.is_empty() {
            return (report, None);
        }
        let paused = self.pause_claims().await;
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
                self.place(&shared, &spec, found, true, &mut report);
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
        (report, Some(paused))
    }

    /// Adopts, while the Hub runs, the instances among `given` that
    /// `backends` list now and this node did not know: the pods a gone
    /// member left once its cleaning gave their rows to this node (stage
    /// 6, piece 6.3-A, C34). Nothing else listed is adopted, so that an
    /// instance this node removed while its pod still ends, or one a start
    /// makes meanwhile, is not taken for a given one.
    /// They are taken over as [`Dispatcher::adopt`] takes them, against
    /// what each space wants in `wanted` (or, for a space not in it, what
    /// it wants now here), and are given their places by the next
    /// comparison ([`Dispatcher::compare_places`]): one that finds no room
    /// is stopped, newest first, with `space.over_limit`, as a rejoin's
    /// are. An instance this node knows is left as it is. A backend that
    /// cannot list is named in the report and changes nothing.
    pub async fn adopt_given(
        &self,
        backends: &[String],
        wanted: Vec<(SpaceId, WantedSpec)>,
        given: &HashSet<openseat_types::id::InstanceId>,
    ) -> AdoptionReport {
        let mut report = AdoptionReport::default();
        let wanted: HashMap<SpaceId, Arc<WantedSpec>> = wanted
            .into_iter()
            .map(|(space, spec)| (space, Arc::new(spec)))
            .collect();
        let known: HashSet<openseat_types::id::InstanceId> = self
            .all_spaces()
            .iter()
            .flat_map(|shared| shared.lock().instances.keys().cloned().collect::<Vec<_>>())
            .collect();
        let held: HashSet<openseat_types::id::InstanceId> = self
            .held_spaces()
            .values()
            .flatten()
            .map(|(_, listed)| listed.instance.instance_id.clone())
            .collect();
        let mut found = Vec::new();
        for name in backends {
            match self.ctx.backend.list_backend(name).await {
                Ok(listed) => found.push((
                    name.clone(),
                    listed
                        .into_iter()
                        .filter(|l| {
                            given.contains(&l.instance.instance_id)
                                && !known.contains(&l.instance.instance_id)
                                && !held.contains(&l.instance.instance_id)
                        })
                        .collect::<Vec<_>>(),
                )),
                Err(e) => report.held.push((name.clone(), e.message)),
            }
        }
        let kept = self
            .take_over(
                found,
                |space| {
                    wanted.get(&space).cloned().or_else(|| {
                        self.find(space)
                            .and_then(|shared| shared.lock().current.clone())
                    })
                },
                &mut report,
            )
            .await;
        report.spaces = wanted.len();
        for (space, found) in by_space(kept) {
            let shared = self.find_or_create(space);
            let spec = Arc::clone(&found[0].spec);
            self.place(&shared, &spec, found, true, &mut report);
        }
        self.poke_all();
        sort(&mut report);
        report
    }

    fn hold_backend(&self, name: String, why: String, report: &mut AdoptionReport) {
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
                    self.hold_backend(name, e.message, report);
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
                let space = metadata.space_id;
                if !status.is_exited()
                    && let Some(listed) = self.held_spaces().get_mut(&space)
                {
                    // Its space's spec could not be read: it is left
                    // running, counted against the budget of its backend.
                    self.ctx.reserve(&name, 0);
                    report.kept.push(instance.instance_id.clone());
                    listed.push((
                        name.clone(),
                        ListedInstance {
                            instance,
                            metadata: Some(metadata),
                            status,
                        },
                    ));
                    continue;
                }
                let Some(spec) = wanted(space) else {
                    unwanted.push((instance, Some(space), "space_unknown"));
                    continue;
                };
                if status.is_exited() {
                    unwanted.push((instance, Some(space), "exited"));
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
    ///
    /// `wants` is false for the instances of a held space that a change
    /// takes over: the change sets what the space wants.
    fn place(
        &self,
        shared: &Arc<crate::space::Shared>,
        spec: &Arc<WantedSpec>,
        found: Vec<Kept>,
        wants: bool,
        report: &mut AdoptionReport,
    ) {
        {
            let mut core = shared.lock();
            let now = self.ctx.clock.now();
            let wall = self.ctx.clock.wall_ms();
            let places = core.places();
            if wants && core.current.is_none() {
                core.name = Some(spec.space_name.clone());
                core.current = Some(Arc::clone(spec));
                core.generation += 1;
                // What was adopted as current has shown that it starts.
                core.proven = core.generation;
                core.spec_placed(spec, None);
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
                    quick_stop: false,
                    // The binding is what the instance itself carries.
                    user: found.metadata.user_id,
                    // An instance of the spec the space wants has, or
                    // asks for, a place at the spec's number: the
                    // comparison with what runs finds out which. One of
                    // an earlier spec drains without one.
                    place: if places && found.current {
                        crate::place::Place::Held(spec.wanted)
                    } else {
                        crate::place::Place::None
                    },
                    // Whether a deadline was armed for it before the Hub
                    // stopped is not known: the Hub's rounds give one to an
                    // instance of a space that one node holds (piece 5.2d3).
                    armed: false,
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
    report.kept.sort();
}
