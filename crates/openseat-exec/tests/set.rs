//! The set of backends: two fakes behind one `Backends` over records in
//! memory. Every operation reaches the backend the records name, or the
//! one that started or listed the instance on this node, and nothing ever
//! falls through to another.

use openseat_exec::backend::{
    Backend, BoxFuture, EnvKind, EnvironmentSpec, Established, InstanceRef, Interpreter, LogSink,
    Protection, ReplaceCheck, RunRef, VolumeSupport, VolumeUse,
};
use openseat_exec::conformance::{ready_check, test_spec};
use openseat_exec::env::{BuildCache, CacheScope, ResolveRequest};
use openseat_exec::error::Error as BackendError;
use openseat_exec::fake::{Call, FakeBackend, RunBehaviour};
use openseat_exec::set::{BackendState, Backends, Budget, MemoryRecords, Named, Records};
use openseat_types::config::CacheStrategy;
use openseat_types::error::{Error, ErrorCode};
use openseat_types::id::{BuildId, InstanceId, RunId, SpaceId, VersionId, VolumeId};
use openseat_types::plan::EnvironmentPlan;
use openseat_types::spec::{InstanceSpec, RunEnd, RunSpec, RunStatus};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

struct Two {
    a: FakeBackend,
    b: FakeBackend,
    records: Arc<MemoryRecords>,
    required_b: Vec<Protection>,
}

impl Two {
    fn new() -> Self {
        Self {
            a: FakeBackend::new(),
            b: FakeBackend::new(),
            records: Arc::new(MemoryRecords::new()),
            required_b: Vec::new(),
        }
    }

    /// A new set over the same fakes and records: what a restarted Hub
    /// builds.
    fn set(&self) -> Backends {
        let named = |name: &str, fake: &FakeBackend, required: Vec<Protection>| Named {
            name: name.to_owned(),
            required,
            backend: Arc::new(fake.clone()),
        };
        Backends::new(
            vec![
                named("a", &self.a, Vec::new()),
                named("b", &self.b, self.required_b.clone()),
            ],
            "a",
            self.records.clone(),
        )
        .unwrap()
    }

    /// A space with a version, both on `backend`.
    fn space_on(&self, backend: &str) -> (SpaceId, VersionId) {
        let space = SpaceId::new();
        let version = VersionId::new();
        self.records.set_space(space, backend);
        self.records.set_version(version, backend);
        (space, version)
    }

    fn clear(&self) {
        self.a.clear_calls();
        self.b.clear_calls();
    }
}

fn instance_spec(space: SpaceId, version: VersionId) -> InstanceSpec {
    let mut spec = test_spec(vec!["unused".into()], BTreeMap::new());
    spec.space_id = space;
    spec.version_id = version;
    spec.metadata.space_id = space;
    spec.metadata.version_id = version;
    spec
}

fn run_spec(space: SpaceId, version: VersionId) -> RunSpec {
    RunSpec {
        run_id: RunId::new(),
        instance_id: InstanceId::new(),
        space_id: space,
        version_id: version,
        command: vec!["true".into()],
        env: BTreeMap::new(),
        workdir: "/".into(),
        bundle_path: "/".into(),
        env_path: None,
        interpreter_path: None,
        space_data_path: "/".into(),
        work_path: None,
        output_path: None,
        tool_paths: Vec::new(),
        limits: openseat_types::spec::Limits {
            cpu: 1.0,
            memory: openseat_types::units::ByteSize::from_gib(1),
            pids: 8,
        },
        network: openseat_types::settings::Network::Deny,
        loopback: false,
        timeout: openseat_types::units::Duration::from_secs(60),
        state: None,
        params_file: None,
        image: None,
        volumes: Vec::new(),
    }
}

fn env_spec(space: SpaceId) -> EnvironmentSpec {
    EnvironmentSpec {
        key: "ab".repeat(32),
        kind: EnvKind::PythonUvLock,
        lockfile: "/b/uv.lock".into(),
        interpreter: Interpreter {
            version: "3.13.1".into(),
            path: "/usr/bin/python3".into(),
        },
        build_id: BuildId::new(),
        space_id: space,
        private_space_id: None,
        steps: Vec::new(),
        bundle: None,
        image: None,
        before_replacing: None,
        taking_up: None,
        rust: None,
        prebuilt: None,
        elixir: None,
    }
}

/// Every backend's instances; each backend must have answered.
async fn all_listed(set: &Backends) -> Vec<(String, InstanceId)> {
    let mut all = Vec::new();
    for (name, listed) in set.list().await {
        for l in listed.unwrap() {
            all.push((name.clone(), l.instance.instance_id));
        }
    }
    all
}

/// Every backend's Hub socket directories; each must have answered.
async fn all_dirs(set: &Backends) -> Vec<(String, InstanceId)> {
    let mut all = Vec::new();
    for (name, dirs) in set.hub_socket_dirs().await {
        for id in dirs.unwrap() {
            all.push((name.clone(), id));
        }
    }
    all
}

fn run_ref(spec: &RunSpec) -> RunRef {
    RunRef {
        run_id: spec.run_id,
        instance_id: spec.instance_id.clone(),
    }
}

/// The refusal the set's own error carries.
fn refusal<T: std::fmt::Debug>(result: Result<T, Error>) -> BackendError {
    let err = result.expect_err("refused");
    BackendError::of(&err).unwrap_or_else(|| panic!("not a refusal of the set: {err}"))
}

fn grace() -> Duration {
    Duration::from_secs(1)
}

#[tokio::test]
async fn each_call_reaches_the_backend_the_records_name_or_that_started_the_instance() {
    let two = Two::new();
    let set = two.set();
    let (space_a, version_a) = two.space_on("a");
    let (space_b, version_b) = two.space_on("b");

    // An instance of a version on `b`, and everything about it, on `b`.
    let instance = set.start(instance_spec(space_b, version_b)).await.unwrap();
    two.b.log(&instance, "hello");
    assert!(set.probe(&instance, &ready_check()).await.passed());
    let lines = set.logs(&instance, 0, false).await.unwrap().collect().await;
    assert_eq!(lines[0].text, "hello");
    set.stop(&instance, grace()).await.unwrap();
    let id = instance.instance_id.clone();
    assert!(two.a.calls().is_empty(), "{:?}", two.a.calls());
    assert_eq!(
        two.b.calls(),
        [
            Call::Start {
                instance: id.clone()
            },
            Call::Probe {
                instance: id.clone(),
                path: "/".into(),
                timeout: ready_check().timeout,
            },
            Call::Logs {
                instance: id.clone(),
                from_offset: 0,
            },
            Call::Stop {
                instance: id,
                grace: grace(),
            },
        ]
    );
    two.clear();

    // A run of a version on `a`, started and finished on `a`.
    let run = run_spec(space_a, version_a);
    two.records.set_run(run.run_id, version_a);
    let started = set.start_run(run.clone()).await.unwrap();
    set.finish_run(&started, false).await.unwrap();
    assert!(two.b.calls().is_empty());
    assert_eq!(
        two.a.calls(),
        [
            Call::StartRun { run: run.run_id },
            Call::FinishRun {
                run: run.run_id,
                keep_output: false
            },
        ]
    );
    two.clear();

    // A build for a space on `b`, and the space's directory there.
    set.prepare(env_spec(space_b), LogSink::discard())
        .await
        .unwrap();
    set.prepare_space(space_b).await.unwrap();
    assert!(two.a.calls().is_empty());
    assert_eq!(two.b.prepared().len(), 1);
    assert_eq!(two.b.spaces(), [space_b]);

    // `list` gives both backends' instances, each with its backend.
    let on_a = set.start(instance_spec(space_a, version_a)).await.unwrap();
    let on_b = set.start(instance_spec(space_b, version_b)).await.unwrap();
    let mut listed: Vec<(String, InstanceId)> = set
        .list()
        .await
        .into_iter()
        .flat_map(|(name, l)| {
            l.unwrap()
                .into_iter()
                .map(move |l| (name.clone(), l.instance.instance_id))
        })
        .collect();
    listed.sort();
    let mut want = vec![
        ("a".to_owned(), on_a.instance_id.clone()),
        ("b".to_owned(), on_b.instance_id.clone()),
    ];
    want.sort();
    assert_eq!(listed, want);

    // The capacity each backend declares picks its budget.
    two.b.update_capabilities(|caps| {
        caps.capacity = openseat_exec::Capacity::Own;
    });
    assert_eq!(set.budget_of("a"), Budget::Host);
    assert_eq!(set.budget_of("b"), Budget::Own("b".into()));
    assert_eq!(set.default_name(), "a");
    assert_eq!(set.names(), ["a", "b"]);
}

#[tokio::test]
async fn after_a_restart_runs_go_by_their_version_and_hub_socket_dirs_by_their_backend() {
    let two = Two::new();
    let (space_a, version_a) = two.space_on("a");
    let (space_b, version_b) = two.space_on("b");
    let run = run_spec(space_b, version_b);
    two.records.set_run(run.run_id, version_b);
    two.b.push_run_behaviour(RunBehaviour::Hangs);
    let on_a = InstanceId::new();
    let on_b = InstanceId::new();
    let instance = {
        let first = two.set();
        first.start_run(run.clone()).await.unwrap();
        first
            .hub_socket_dir(version_a, space_a, &on_a)
            .await
            .unwrap();
        first
            .hub_socket_dir(version_b, space_b, &on_b)
            .await
            .unwrap();
        first
            .start(instance_spec(space_b, version_b))
            .await
            .unwrap()
    };
    two.clear();

    // A new set knows no instance until it lists them.
    let second = two.set();
    let r = run_ref(&run);
    assert_eq!(
        second.run_status(&r).await.unwrap(),
        openseat_types::spec::RunStatus::Running
    );
    second.stop_run(&r, grace()).await.unwrap();
    second.remove_run(&r).await.unwrap();
    assert!(two.a.calls().is_empty());
    assert_eq!(
        two.b.calls(),
        [
            Call::StopRun { run: run.run_id },
            Call::RemoveRun { run: run.run_id }
        ]
    );
    assert_eq!(two.b.removed_runs(), [run.run_id]);

    let err = second.stop(&instance, grace()).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::InstanceLost);
    for (_, listed) in second.list().await {
        listed.unwrap();
    }
    second.stop(&instance, grace()).await.unwrap();

    let mut dirs = all_dirs(&second).await;
    dirs.sort();
    let mut want = vec![
        ("a".to_owned(), on_a.clone()),
        ("b".to_owned(), on_b.clone()),
    ];
    want.sort();
    assert_eq!(dirs, want);
    for (_, id) in &dirs {
        second.remove_hub_socket_dir(id).await.unwrap();
    }
    assert!(Backend::hub_socket_dirs(&two.a).await.unwrap().is_empty());
    assert!(Backend::hub_socket_dirs(&two.b).await.unwrap().is_empty());
}

#[tokio::test]
async fn what_is_recorded_nowhere_is_removed_nowhere_and_a_missing_backend_refuses() {
    let two = Two::new();
    let set = two.set();
    let unrecorded = SpaceId::new();
    set.remove_space(unrecorded).await.unwrap();
    let gone = SpaceId::new();
    two.records.set_space(gone, "gone");
    assert_eq!(
        refusal(set.remove_space(gone).await),
        BackendError::Missing("gone".into())
    );
    set.remove_environment("no-record", None).await.unwrap();
    two.records.set_environment("on-b", "b");
    set.remove_environment("on-b", None).await.unwrap();
    assert!(two.a.calls().is_empty());
    assert_eq!(
        two.b.calls(),
        [Call::RemoveEnvironment { key: "on-b".into() }]
    );

    // Once the entry is back the same removal succeeds there.
    two.records.set_space(gone, "b");
    set.remove_space(gone).await.unwrap();
    assert_eq!(two.b.calls()[1], Call::RemoveSpace { space: gone });
}

/// What a cut-off build left under a key is put right before the key is
/// removed, on the backend recorded for it (C121(7)): only its runner can
/// remove what is still a build's. A start puts right nothing of the
/// kind for every key (C145).
#[tokio::test]
async fn cut_off_builds_are_put_right_before_a_removal() {
    let two = Two::new();
    let set = two.set();
    two.records.set_environment("on-b", "b");
    set.remove_environment("on-b", None).await.unwrap();
    assert!(two.a.healed().is_empty());
    assert_eq!(
        two.b.healed(),
        [Some("on-b".to_owned()), Some("removed on-b".to_owned())]
    );
}

#[tokio::test]
async fn a_stopped_backend_starts_nothing_and_still_stops_lists_and_removes() {
    let two = Two::new();
    let set = two.set();
    let (space_a, version_a) = two.space_on("a");
    let (space_b, version_b) = two.space_on("b");
    let instance = set.start(instance_spec(space_b, version_b)).await.unwrap();
    let hanging = run_spec(space_b, version_b);
    two.records.set_run(hanging.run_id, version_b);
    two.b.push_run_behaviour(RunBehaviour::Hangs);
    set.start_run(hanging.clone()).await.unwrap();

    two.records.set_state("b", BackendState::Stopped);
    let stopped = BackendError::Stopped("b".into());
    assert_eq!(
        refusal(set.start(instance_spec(space_b, version_b)).await),
        stopped
    );
    assert_eq!(
        refusal(set.start_run(run_spec(space_b, version_b)).await),
        stopped
    );
    assert_eq!(
        refusal(set.prepare(env_spec(space_b), LogSink::discard()).await),
        stopped
    );
    assert_eq!(refusal(set.prepare_space(space_b).await), stopped);
    assert_eq!(refusal(set.take_space("b", space_b).await), stopped);
    assert_eq!(refusal(set.choose_for(SpaceId::new(), "b").await), stopped);

    // What stops, reads, lists and removes still works.
    set.status(&instance).await.unwrap();
    set.logs(&instance, 0, false).await.unwrap();
    assert_eq!(all_listed(&set).await.len(), 1);
    set.stop(&instance, grace()).await.unwrap();
    let r = run_ref(&hanging);
    set.stop_run(&r, grace()).await.unwrap();
    set.finish_run(&r, false).await.unwrap();
    set.remove_run(&r).await.unwrap();
    two.b.write_space_file(space_b, "data", "kept");
    assert!(!set.space_data_empty(space_b).await.unwrap());
    assert!(!set.space_data_empty_on("b", space_b).await.unwrap());
    set.hand_over_space("b", space_b).await.unwrap();
    set.remove_space(space_b).await.unwrap();
    for (_, dirs) in set.hub_socket_dirs().await {
        dirs.unwrap();
    }

    // The other backend is not concerned, and a closed one starts what
    // is already on it.
    set.start(instance_spec(space_a, version_a)).await.unwrap();
    two.records.set_state("b", BackendState::Closed);
    set.start(instance_spec(space_b, version_b)).await.unwrap();
    set.prepare_space(space_b).await.unwrap();
}

#[tokio::test]
async fn a_pending_protection_does_not_refuse_an_instance_and_refuses_a_deployment() {
    let mut two = Two::new();
    two.required_b = vec![Protection::FsIsolation];
    let set = two.set();
    let (space_b, version_b) = two.space_on("b");
    let state = |established: Established| {
        two.b
            .set_protection(Protection::FsIsolation, established.clone(), established);
    };

    state(Established::pending("not probed yet"));
    set.start(instance_spec(space_b, version_b)).await.unwrap();
    let err = set
        .prepare(env_spec(space_b), LogSink::discard())
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::IsolationProtectionMissing);
    assert!(err.message.contains("`b`"), "{}", err.message);
    assert_eq!(
        set.start_run(run_spec(space_b, version_b))
            .await
            .unwrap_err()
            .code,
        ErrorCode::IsolationProtectionMissing
    );
    assert!(set.require_for(space_b).await.is_err());

    for decided in [
        Established::Partial {
            limit: "some paths".into(),
        },
        Established::missing("a file of the Hub was read"),
    ] {
        state(decided.clone());
        let err = set
            .start(instance_spec(space_b, version_b))
            .await
            .unwrap_err();
        assert_eq!(
            err.code,
            ErrorCode::IsolationProtectionMissing,
            "{decided:?}"
        );
        assert!(err.message.contains("fs_isolation"), "{}", err.message);
        assert!(err.message.contains("`b`"), "{}", err.message);
        let err = set
            .prepare(env_spec(space_b), LogSink::discard())
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::IsolationProtectionMissing);
    }

    state(Established::Tested);
    set.prepare(env_spec(space_b), LogSink::discard())
        .await
        .unwrap();
    set.require_for(space_b).await.unwrap();
    assert!(
        set.capabilities_of(space_b)
            .await
            .unwrap()
            .has(Protection::FsIsolation)
    );
}

/// [C139(2)] Each column of the protections gates its own work: a build by
/// the builds' column, a run by the runs', an instance by the instances';
/// a protection missing in one column refuses that work alone, and the
/// refusal names the column. Mutation caught: the runs (or the builds)
/// gated by the instances' column.
#[tokio::test]
async fn each_column_gates_its_own_work() {
    use openseat_exec::Work;
    let mut two = Two::new();
    two.required_b = vec![Protection::FsIsolation];
    let set = two.set();
    let (space_b, version_b) = two.space_on("b");
    for work in Work::ALL {
        two.b.set_protection(
            Protection::FsIsolation,
            Established::Tested,
            Established::Tested,
        );
        two.b.set_protection_for(
            Protection::FsIsolation,
            work,
            Established::missing("written outside"),
        );
        let started = set.start(instance_spec(space_b, version_b)).await;
        let built = set.prepare(env_spec(space_b), LogSink::discard()).await;
        let ran = set.start_run(run_spec(space_b, version_b)).await;
        let refused_for = |result: Result<(), Error>, which: Work| match result {
            Ok(()) => assert_ne!(which, work, "{which} started while missing for {work}"),
            Err(e) if which == work => {
                assert_eq!(e.code, ErrorCode::IsolationProtectionMissing, "{e:?}");
                assert!(e.message.contains("fs_isolation"), "{}", e.message);
                if work != Work::Instances {
                    assert!(e.message.contains(&format!("for {work}")), "{}", e.message);
                }
            }
            Err(e) => panic!("{which} refused while missing for {work} only: {e:?}"),
        };
        refused_for(started.map(|_| ()), Work::Instances);
        refused_for(built.map(|_| ()), Work::Builds);
        refused_for(ran.map(|_| ()), Work::Runs);
        assert_eq!(
            set.require_on_for("b", work).unwrap_err().code,
            ErrorCode::IsolationProtectionMissing
        );
        for other in Work::ALL.into_iter().filter(|w| *w != work) {
            set.require_on_for("b", other).unwrap();
        }
    }
}

#[tokio::test]
async fn a_space_is_recorded_on_its_chosen_backend_once() {
    let two = Two::new();
    let set = two.set();
    let space = SpaceId::new();
    assert_eq!(
        refusal(set.of_space(space).await),
        BackendError::Unassigned(format!("the space `{space}`"))
    );
    assert_eq!(set.choose_for(space, "b").await.unwrap().name, "b");
    assert_eq!(set.of_space(space).await.unwrap().name, "b");
    // Choosing it again is the same; another backend is refused.
    assert_eq!(set.choose_for(space, "b").await.unwrap().name, "b");
    assert_eq!(
        refusal(set.choose_for(space, "a").await),
        BackendError::Mismatch {
            recorded: "b".into(),
            chosen: "a".into()
        }
    );
    assert_eq!(
        refusal(set.choose_for(SpaceId::new(), "gone").await),
        BackendError::Missing("gone".into())
    );
}

/// A closed backend takes no new space, also when the choice reaches the
/// set after its checks; a space already on it is chosen again (C59).
#[tokio::test]
async fn a_closed_backend_is_chosen_only_by_its_own_spaces() {
    let two = Two::new();
    let set = two.set();
    let on_b = SpaceId::new();
    set.choose_for(on_b, "b").await.unwrap();
    two.records.set_state("b", BackendState::Closed);
    let new = SpaceId::new();
    let refused = set.choose_for(new, "b").await.unwrap_err();
    assert_eq!(
        refused.code,
        openseat_types::error::ErrorCode::BackendClosed
    );
    assert!(
        refused.message.contains("`b` is closed"),
        "{}",
        refused.message
    );
    assert_eq!(
        refusal(set.of_space(new).await),
        BackendError::Unassigned(format!("the space `{new}`"))
    );
    assert_eq!(set.choose_for(on_b, "b").await.unwrap().name, "b");
}

#[tokio::test]
async fn establish_and_housekeeping_reach_every_backend() {
    let two = Two::new();
    let set = two.set();
    let names: Vec<String> = set
        .establish_all()
        .await
        .into_iter()
        .map(|(name, result)| {
            result.unwrap();
            name
        })
        .collect();
    assert_eq!(names, ["a", "b"]);
    for (_, result) in set.housekeeping_all().await {
        result.unwrap();
    }
    for fake in [&two.a, &two.b] {
        assert_eq!(fake.calls(), [Call::Establish, Call::Housekeeping]);
    }
    // The clean-up of the named backends alone, which the Hub runs more
    // often for the kinds that have parts due within minutes.
    let named = std::collections::HashSet::from(["b".to_owned()]);
    let done = set.housekeeping_of(&named).await;
    assert_eq!(done.len(), 1);
    assert_eq!(done[0].0, "b");
    assert_eq!(two.a.calls(), [Call::Establish, Call::Housekeeping]);
    assert_eq!(
        two.b.calls(),
        [Call::Establish, Call::Housekeeping, Call::Housekeeping]
    );
}

/// The methods of a trait of `src/backend.rs`, from its source.
fn methods_of(trait_name: &str) -> Vec<String> {
    let source = include_str!("../src/backend.rs");
    let start = source
        .find(&format!("pub trait {trait_name}"))
        .unwrap_or_else(|| panic!("no trait {trait_name}"));
    let body = &source[start..];
    let end = body.find("\n}\n").expect("the trait ends");
    body[..end]
        .lines()
        .filter_map(|line| line.trim_start().strip_prefix("fn "))
        .map(|rest| {
            rest.chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect()
        })
        .collect()
}

/// Where the records point.
struct Route {
    space: SpaceId,
    version: VersionId,
    run: RunId,
    key: &'static str,
    /// The backend a move names.
    named: &'static str,
}

fn resolve_request() -> ResolveRequest {
    ResolveRequest {
        id: BuildId::new(),
        requirements: "idna==3.10\n".into(),
        python: "3.13.1".into(),
    }
}

fn uv_plan() -> EnvironmentPlan {
    EnvironmentPlan::PythonUv {
        lockfile: "uv.lock".into(),
        python: None,
    }
}

fn image_use() -> openseat_exec::ImageUse {
    image_of("a")
}

fn image_of(backend: &str) -> openseat_exec::ImageUse {
    openseat_exec::ImageUse {
        backend: backend.into(),
        id: "ab".repeat(32),
        platform: openseat_exec::env::Platform {
            os: "ubuntu".into(),
            os_version: "24.04".into(),
            arch: "x86_64".into(),
            libc: None,
        },
        interpreters: Default::default(),
        tools: Default::default(),
        r_platform: None,
        programs: None,
    }
}

/// What an operation of the interface answered through the set.
#[derive(Debug, PartialEq)]
enum Answer {
    /// The set's own refusal.
    Refused(BackendError),
    /// The instance is not known on this node.
    UnknownInstance,
    /// The operation spans the configured backends; it is routed to none.
    Every(Vec<String>),
    /// Nothing recorded, nothing removed.
    Nothing,
}

fn answer<T>(result: Result<T, Error>) -> Answer {
    match result {
        Ok(_) => Answer::Nothing,
        Err(e) if e.code == ErrorCode::InstanceLost && BackendError::of(&e).is_none() => {
            Answer::UnknownInstance
        }
        Err(e) => Answer::Refused(
            BackendError::of(&e).unwrap_or_else(|| panic!("not a refusal of the set: {e}")),
        ),
    }
}

/// Drives one operation of `DynBackend` or `Environments` through the set.
/// Every operation of those traits must be here: an operation added to the
/// interface fails this test until the set routes it.
async fn drive(op: &str, set: &Backends, route: &Route) -> Answer {
    let instance = InstanceRef::new(InstanceId::new());
    let run = RunRef {
        run_id: route.run,
        instance_id: InstanceId::new(),
    };
    let mut spec = instance_spec(route.space, route.version);
    spec.instance_id = instance.instance_id.clone();
    let mut run_start = run_spec(route.space, route.version);
    run_start.run_id = route.run;
    let names = |pairs: Vec<String>| Answer::Every(pairs);
    match op {
        // Spanning every configured backend.
        "capabilities" => names(set.names().iter().map(|n| (*n).to_owned()).collect()),
        "kind_version" | "attempts" | "caches_rust" | "plan_with_cache" => names(
            set.names()
                .iter()
                .map(|n| {
                    let backend = &set.get(n).unwrap().backend;
                    match op {
                        "attempts" => drop(backend.attempts()),
                        "caches_rust" => assert!(!backend.caches_rust()),
                        "plan_with_cache" => {
                            let scope = CacheScope::of(CacheStrategy::Curated, None, 0);
                            let cache = BuildCache::of(scope).unwrap();
                            let (plan, space) = (uv_plan(), route.space);
                            drop(backend.plan_with_cache(&plan, Path::new("/b"), space, cache));
                        }
                        _ => drop(backend.kind_version()),
                    }
                    (*n).to_owned()
                })
                .collect(),
        ),
        // `check` asks each configured backend by its name, after its
        // `establish` (6.1-F).
        "check_report" => {
            let mut asked = Vec::new();
            for n in set.names() {
                let _ = set.get(n).unwrap().backend.check_report().await;
                asked.push((*n).to_owned());
            }
            names(asked)
        }
        // Asked of every configured backend; each note is prefixed with
        // its name (the fake has no notes: the calls show who was asked).
        "unreadable_notes" => {
            let _ = set.unreadable_notes().await;
            names(set.names().iter().map(|n| (*n).to_owned()).collect())
        }
        // Each entry comes with a configured backend's name.
        "list" | "hub_socket_dirs" | "images" | "images_listed" => {
            let found: Vec<String> = if op == "list" {
                let listed = set.list().await;
                listed.into_iter().map(|(n, _)| n).collect()
            } else if op == "images" {
                let found = set.images().await;
                found.into_iter().map(|(n, _)| n).collect()
            } else if op == "images_listed" {
                let found = set.images_listed().await;
                found.into_iter().map(|(n, _)| n).collect()
            } else {
                let dirs = set.hub_socket_dirs().await;
                dirs.into_iter().map(|(n, _)| n).collect()
            };
            names(found)
        }
        // Asked of each named backend by the Hub's start (C83).
        "establish_needed" => {
            let mut asked = Vec::new();
            for n in set.names() {
                let _ = set.get(n).unwrap().backend.establish_needed(None).await;
                asked.push((*n).to_owned());
            }
            names(asked)
        }
        "establish" => names(
            set.establish_all()
                .await
                .into_iter()
                .map(|(n, _)| n)
                .collect(),
        ),
        "heal_bare" => names(
            set.heal_bare_environments()
                .await
                .into_iter()
                .map(|(n, _)| n)
                .collect(),
        ),
        "housekeeping" => names(
            set.housekeeping_all()
                .await
                .into_iter()
                .map(|(n, _)| n)
                .collect(),
        ),
        // By the version.
        "start" => answer(set.start(spec).await),
        "start_run" => answer(set.start_run(run_start).await),
        // By the run's version.
        "run_status" => answer(set.run_status(&run).await),
        "run_was_started" => answer(set.run_was_started(&run).await),
        "stop_run" => answer(set.stop_run(&run, grace()).await),
        "finish_run" => answer(set.finish_run(&run, false).await),
        "remove_run" => answer(set.remove_run(&run).await),
        // By the space.
        "prepare" => answer(set.prepare(env_spec(route.space), LogSink::discard()).await),
        "prepare_space" => answer(set.prepare_space(route.space).await),
        "remove_space" => answer(set.remove_space(route.space).await),
        "space_data_empty" => answer(set.space_data_empty(route.space).await),
        // By the backend a move names.
        "hand_over_space" => answer(set.hand_over_space(route.named, route.space).await),
        "take_space" => answer(set.take_space(route.named, route.space).await),
        "space_data_size" => answer(set.space_data_size_on(route.named, route.space).await),
        "room_for_move" => answer(set.room_for_move_on(route.named, 1).await),
        "refused_on_image" => answer(set.refused_on_image(route.named, &uv_plan(), &[])),
        "able_to_build" => answer(set.able_to_build(route.named, &uv_plan()).await),
        // By the version, as the unit it is for.
        "hub_socket_dir" => answer(
            set.hub_socket_dir(route.version, route.space, &instance.instance_id)
                .await,
        ),
        // By the instance's backend on this node.
        "stop" => answer(set.stop(&instance, grace()).await),
        "status" => answer(set.status(&instance).await),
        "connect" => answer(set.connect(&instance).await),
        "logs" => answer(set.logs(&instance, 0, false).await),
        "remove_hub_socket_dir" => answer(set.remove_hub_socket_dir(&instance.instance_id).await),
        "probe" => match set.probe(&instance, &ready_check()).await {
            openseat_exec::ProbeResult::Failed(why) if why.contains("holds no instance") => {
                Answer::UnknownInstance
            }
            other => panic!("probe: {other:?}"),
        },
        // `Environments`: checking and removal by the environment's
        // record; the rest by the space's backend.
        "remove" => answer(set.remove_environment(route.key, None).await),
        // Put right as the first step of a removal, by the record.
        "heal" => answer(set.remove_environment(route.key, None).await),
        "platform_changed" => answer(set.platform_changed(route.key).await),
        // Asked by the name of the backend a start or a count is for.
        "environment_missing" => {
            answer(set.environment_missing(route.named, Path::new("/b")).await)
        }
        "plan" => answer(set.plan(route.space, &uv_plan(), Path::new("/b")).await),
        "check_binary" => answer(
            set.check_binary(route.named, Path::new("/b"), "dist/app", 1)
                .await,
        ),
        "plan_with_steps" => answer(
            set.plan_with_steps(route.space, &uv_plan(), Path::new("/b"), &[], "bundle")
                .await,
        ),
        "plan_on_image" => answer(
            set.plan_on_image(
                route.space,
                &uv_plan(),
                Path::new("/b"),
                &[],
                "bundle",
                &image_use(),
            )
            .await,
        ),
        "resolve" => answer(
            set.resolve(route.space, resolve_request(), LogSink::discard())
                .await,
        ),
        "discard_resolution" => answer(set.discard_resolution(route.space, BuildId::new()).await),
        // Asked by the backend's name, of the backend of a retry (C146(4)).
        "runtime_refusal" => answer(set.runtime_refusal(route.named)),
        // Asked by the backend's name, of a backend that refuses (C148(2)).
        "retry_runtime" => answer(set.retry_runtime(route.named).await),
        // Asked by the backend's name, of a backend that refuses (C149(1)).
        "runtime_test" => answer(set.runtime_test(route.named)),
        // Asked of the backend a move names, with the error of its
        // preparation of a space (C160(1)).
        "move_refusal" => answer(set.prepare_space_for_move(route.named, route.space).await),
        // Asked by the backend's name, of the backend of the space of a run
        // that has a deadline (C91).
        "move_run_deadline" => answer(
            set.move_run_deadline(
                route.named,
                &run,
                std::time::Duration::from_secs(10),
                std::time::Duration::from_secs(120),
            )
            .await,
        ),
        // As a run's, for an instance of a space on one node (C75).
        "move_instance_deadline" => answer(
            set.move_instance_deadline(
                route.named,
                &instance,
                std::time::Duration::from_secs(10),
                std::time::Duration::from_secs(120),
            )
            .await,
        ),
        // Told to the backend of the space before an instance's start
        // (C75); a backend this Hub does not have is told nothing.
        "deadline_before_start" => {
            set.deadline_before_start(
                route.named,
                &instance.instance_id,
                std::time::Duration::from_secs(10),
                std::time::Duration::from_secs(120),
            );
            Answer::Nothing
        }
        // Asked of the backend of a run found gone (C151(3)).
        "start_record_lasts" => answer(set.start_record_lasts(&run).await),
        // Asked whether the backend of the space arms the deadline of an
        // instance it starts (6.3-B); a backend this Hub does not have
        // arms nothing.
        "arms_new_instances" => {
            assert!(!set.arms_new_instances(route.named));
            Answer::Nothing
        }
        // A volume is on the backend the caller has recorded for it.
        "volume_support" => answer(set.volume_support(route.named).await),
        "create_volume" => answer(
            set.create_volume(route.named, VolumeId::new(), 1, false, None)
                .await,
        ),
        "resize_volume" => answer(
            set.resize_volume(route.named, VolumeId::new(), 1, false)
                .await,
        ),
        "measure_volume" => answer(set.measure_volume(route.named, VolumeId::new()).await),
        "remove_volume" => answer(set.remove_volume(route.named, VolumeId::new()).await),
        other => panic!(
            "the operation `{other}` of the backend interface is not driven through `Backends`: \
             route it in `set.rs` and add it here"
        ),
    }
}

/// The set hands the check to the backend named, whichever one a space is
/// on: here only `b` can check a program, `a` refuses each.
#[tokio::test]
async fn an_uploaded_program_is_checked_by_the_backend_named() {
    let two = Two::new();
    let set = two.set();
    let bundle = tempfile::tempdir().unwrap();
    let layout = openseat_types::paths::Layout::new(bundle.path().join("data"), "/run/x");
    two.b
        .set_environments(Arc::new(openseat_exec::env::EnvBuilder::new(
            layout,
            openseat_exec::env::BuildSettings::default(),
        )));
    std::fs::write(bundle.path().join("app"), "\u{7f}ELF").unwrap();
    for (backend, code) in [
        ("a", ErrorCode::PlanToolUnavailable),
        ("b", ErrorCode::BinaryTooLarge),
    ] {
        let refused = set.check_binary(backend, bundle.path(), "app", 1).await;
        assert_eq!(refused.unwrap_err().code, code, "{backend}");
    }
}

#[tokio::test]
async fn no_operation_of_the_interface_falls_through_to_another_backend() {
    let two = Two::new();
    let set = two.set();
    let mut operations = methods_of("DynBackend");
    operations.extend(methods_of("Environments"));
    assert!(operations.len() > 25, "{operations:?}");
    let spanning = [
        "capabilities",
        "kind_version",
        "attempts",
        // Both asked of the backend of a deployment, by its name.
        "caches_rust",
        "plan_with_cache",
        "list",
        "hub_socket_dirs",
        "images",
        // `admin images`: of every backend, never starting a container.
        "images_listed",
        "establish",
        // Asked of each backend at the Hub's start, before `establish`.
        "establish_needed",
        "housekeeping",
        "heal_bare",
        // Read by admin status and check, of every backend (C139(5)).
        "unreadable_notes",
        // Asked by `check` of each backend by its name (6.1-F).
        "check_report",
    ];
    let by_instance = [
        "stop",
        "status",
        "probe",
        "connect",
        "logs",
        "remove_hub_socket_dir",
    ];

    // Every record names a backend that is not configured.
    let missing = Route {
        space: SpaceId::new(),
        version: VersionId::new(),
        run: RunId::new(),
        key: "on-gone",
        named: "gone",
    };
    two.records.set_space(missing.space, "gone");
    two.records.set_version(missing.version, "gone");
    two.records.set_run(missing.run, missing.version);
    two.records.set_environment(missing.key, "gone");
    // Nothing is recorded at all.
    let unrecorded = Route {
        space: SpaceId::new(),
        version: VersionId::new(),
        run: RunId::new(),
        key: "on-nothing",
        named: "gone",
    };

    for op in &operations {
        let op = op.as_str();
        two.clear();
        let got = drive(op, &set, &missing).await;
        let routed_calls = |fake: &FakeBackend| {
            fake.calls()
                .into_iter()
                .filter(|c| !matches!(c, Call::List | Call::Establish | Call::Housekeeping))
                .count()
        };
        assert_eq!(
            routed_calls(&two.a),
            0,
            "{op} reached `a`: {:?}",
            two.a.calls()
        );
        assert_eq!(
            routed_calls(&two.b),
            0,
            "{op} reached `b`: {:?}",
            two.b.calls()
        );
        if spanning.contains(&op) {
            assert_eq!(got, Answer::Every(vec!["a".into(), "b".into()]), "{op}");
            continue;
        }
        if by_instance.contains(&op) {
            assert_eq!(got, Answer::UnknownInstance, "{op}");
            continue;
        }
        // A deadline is moved for a backend this Hub has; one it does not
        // have is skipped, and nothing is asked of any other (C91).
        if op == "move_run_deadline"
            || op == "move_instance_deadline"
            || op == "deadline_before_start"
            || op == "arms_new_instances"
        {
            assert_eq!(got, Answer::Nothing, "{op}");
            continue;
        }
        assert_eq!(
            got,
            Answer::Refused(BackendError::Missing("gone".into())),
            "{op}"
        );

        two.clear();
        let got = drive(op, &set, &unrecorded).await;
        assert!(two.a.calls().is_empty(), "{op} reached `a`");
        assert!(two.b.calls().is_empty(), "{op} reached `b`");
        match op {
            // What is recorded nowhere is removed nowhere, and was built
            // for no platform.
            "remove_space" | "remove" | "heal" | "platform_changed" => {
                assert_eq!(got, Answer::Nothing, "{op}")
            }
            // A move names its backend, not a record; so does the caller of
            // an operation on a volume, and the plan that has an uploaded
            // program checked.
            "hand_over_space"
            | "take_space"
            | "refused_on_image"
            | "able_to_build"
            | "check_binary"
            | "space_data_size"
            | "room_for_move"
            | "move_refusal"
            | "runtime_refusal"
            | "retry_runtime"
            | "runtime_test"
            | "volume_support"
            | "create_volume"
            | "resize_volume"
            | "measure_volume"
            | "remove_volume"
            | "environment_missing" => assert_eq!(
                got,
                Answer::Refused(BackendError::Missing("gone".into())),
                "{op}"
            ),
            _ => assert!(
                matches!(got, Answer::Refused(BackendError::Unassigned(_))),
                "{op}: {got:?}"
            ),
        }
    }
}

#[tokio::test]
async fn an_instance_runs_where_its_version_says_whatever_its_space_and_dirs_say() {
    // The space is recorded on `a`, the version on `b`: the unit runs on
    // `b`, and so does its Hub socket directory.
    let two = Two::new();
    let space = SpaceId::new();
    let version = VersionId::new();
    two.records.set_space(space, "a");
    two.records.set_version(version, "b");
    let spec = instance_spec(space, version);
    let instance = {
        let first = two.set();
        first
            .hub_socket_dir(version, space, &spec.instance_id)
            .await
            .unwrap();
        first.start(spec.clone()).await.unwrap()
    };
    assert!(Backend::hub_socket_dirs(&two.a).await.unwrap().is_empty());
    assert_eq!(
        Backend::hub_socket_dirs(&two.b).await.unwrap(),
        std::slice::from_ref(&spec.instance_id)
    );
    two.clear();

    // A restarted Hub lists, then looks for directories, then stops.
    let second = two.set();
    assert_eq!(
        all_listed(&second).await,
        [("b".to_owned(), spec.instance_id.clone())]
    );
    assert_eq!(
        all_dirs(&second).await,
        [("b".to_owned(), spec.instance_id.clone())]
    );
    second.stop(&instance, grace()).await.unwrap();
    assert!(
        !two.a.calls().iter().any(|c| matches!(c, Call::Stop { .. })),
        "{:?}",
        two.a.calls()
    );
    assert!(
        two.b.calls().iter().any(|c| matches!(c, Call::Stop { .. })),
        "{:?}",
        two.b.calls()
    );

    // Directories alone never say where an instance runs.
    let other = two.b.clone();
    let id = InstanceId::new();
    let third = two.set();
    third.hub_socket_dir(version, space, &id).await.unwrap();
    let fourth = two.set();
    assert_eq!(all_dirs(&fourth).await, [("b".to_owned(), id.clone())]);
    let err = fourth
        .stop(&InstanceRef::new(id.clone()), grace())
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InstanceLost);
    fourth.remove_hub_socket_dir(&id).await.unwrap();
    assert!(Backend::hub_socket_dirs(&other).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_backend_that_fails_to_list_holds_its_own_and_not_the_others() {
    let two = Two::new();
    let (space_a, version_a) = two.space_on("a");
    let (space_b, version_b) = two.space_on("b");
    let (on_a, on_b) = {
        let first = two.set();
        let a = first
            .start(instance_spec(space_a, version_a))
            .await
            .unwrap();
        let b = first
            .start(instance_spec(space_b, version_b))
            .await
            .unwrap();
        (a, b)
    };
    two.b.fail_list(Some(Error::new(
        ErrorCode::InstanceLost,
        "the manager does not answer",
    )));

    let second = two.set();
    let listed = second.list().await;
    assert_eq!(listed.len(), 2);
    let (name, a) = &listed[0];
    assert_eq!(name, "a");
    let a: Vec<InstanceId> = a
        .as_ref()
        .unwrap()
        .iter()
        .map(|l| l.instance.instance_id.clone())
        .collect();
    assert_eq!(a, std::slice::from_ref(&on_a.instance_id));
    let (name, b) = &listed[1];
    assert_eq!(name, "b");
    let err = b.as_ref().unwrap_err();
    assert!(err.message.contains("`b`"), "{}", err.message);
    let dirs = second.hub_socket_dirs().await;
    assert!(dirs[0].1.is_ok());
    assert!(dirs[1].1.is_err());

    // What `b` did not list is not known: nothing is routed by guess.
    second.stop(&on_a, grace()).await.unwrap();
    assert_eq!(
        second.stop(&on_b, grace()).await.unwrap_err().code,
        ErrorCode::InstanceLost
    );
    two.b.fail_list(None);
    for (_, listed) in second.list().await {
        listed.unwrap();
    }
    second.stop(&on_b, grace()).await.unwrap();
}

#[tokio::test]
async fn a_stopped_or_removed_instance_is_forgotten_and_a_second_stop_still_finds_it() {
    let two = Two::new();
    let set = two.set();
    let (space_b, version_b) = two.space_on("b");
    let instance = set.start(instance_spec(space_b, version_b)).await.unwrap();
    set.stop(&instance, grace()).await.unwrap();
    set.stop(&instance, grace()).await.unwrap();
    let stops = |fake: &FakeBackend| {
        fake.calls()
            .iter()
            .filter(|c| matches!(c, Call::Stop { .. }))
            .count()
    };
    assert_eq!(stops(&two.b), 2);
    assert_eq!(stops(&two.a), 0);
    // A listing does not move a forgotten instance elsewhere.
    two.a.insert_existing(&instance, None);
    for (_, listed) in set.list().await {
        listed.unwrap();
    }
    set.stop(&instance, grace()).await.unwrap();
    assert_eq!(stops(&two.b), 3);
    assert_eq!(stops(&two.a), 0);

    // A run's unit, once its run is removed.
    let run = run_spec(space_b, version_b);
    two.records.set_run(run.run_id, version_b);
    let r = set.start_run(run).await.unwrap();
    set.hub_socket_dir(version_b, space_b, &r.instance_id)
        .await
        .unwrap();
    set.remove_run(&r).await.unwrap();
    set.remove_hub_socket_dir(&r.instance_id).await.unwrap();
}

#[tokio::test]
async fn a_set_refuses_two_backends_of_one_name_and_an_unknown_default() {
    let named = |name: &str| Named {
        name: name.to_owned(),
        required: Vec::new(),
        backend: Arc::new(FakeBackend::new()),
    };
    let records: Arc<MemoryRecords> = Arc::new(MemoryRecords::new());
    let err = Backends::new(vec![named("a"), named("a")], "a", records.clone()).unwrap_err();
    assert!(err.contains("two backends are named `a`"), "{err}");
    let err = Backends::new(vec![named("a")], "b", records.clone()).unwrap_err();
    assert!(err.contains("`b` is not configured"), "{err}");
    Backends::new(vec![named("a"), named("b")], "b", records).unwrap();
}

/// Records whose backend `b` is stopped from the second look at its state
/// on: a stop that lands while a start is under way.
struct StoppedDuringStart {
    inner: Arc<MemoryRecords>,
    looks: std::sync::atomic::AtomicUsize,
}

impl Records for StoppedDuringStart {
    fn space(&self, space: SpaceId) -> BoxFuture<'_, Result<Option<String>, Error>> {
        self.inner.space(space)
    }
    fn record_space<'a>(
        &'a self,
        space: SpaceId,
        name: &'a str,
    ) -> BoxFuture<'a, Result<String, Error>> {
        self.inner.record_space(space, name)
    }
    fn version(&self, version: VersionId) -> BoxFuture<'_, Result<Option<String>, Error>> {
        self.inner.version(version)
    }
    fn run(&self, run: RunId) -> BoxFuture<'_, Result<Option<String>, Error>> {
        self.inner.run(run)
    }
    fn environment<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<Option<String>, Error>> {
        self.inner.environment(key)
    }
    fn state<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<Option<BackendState>, Error>> {
        let look = self.looks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if look > 0 {
            self.inner.set_state(name, BackendState::Stopped);
        }
        self.inner.state(name)
    }
}

#[tokio::test]
async fn a_backend_stopped_while_a_start_is_under_way_has_it_stopped_at_once() {
    for run in [false, true] {
        let fake = FakeBackend::new();
        let inner = Arc::new(MemoryRecords::new());
        let space = SpaceId::new();
        let version = VersionId::new();
        inner.set_space(space, "b");
        inner.set_version(version, "b");
        let records = Arc::new(StoppedDuringStart {
            inner: inner.clone(),
            looks: Default::default(),
        });
        let set = Backends::new(
            vec![Named {
                name: "b".into(),
                required: Vec::new(),
                backend: Arc::new(fake.clone()),
            }],
            "b",
            records,
        )
        .unwrap();
        let stopped = BackendError::Stopped("b".into());
        if run {
            fake.push_run_behaviour(RunBehaviour::Hangs);
            let spec = run_spec(space, version);
            inner.set_run(spec.run_id, version);
            // A run that started is stopped, and answered as one that
            // started: its caller stores the end before anything removes
            // it (C136(1), C128(5)).
            let err = set.start_run(spec.clone()).await.unwrap_err();
            assert_eq!(err.code, Error::from(stopped).code, "{err}");
            assert!(openseat_exec::error::started_and_stopped(&err), "{err}");
            assert!(!openseat_exec::error::refused_before_start(&err), "{err}");
            assert!(fake.running_runs().is_empty(), "{:?}", fake.calls());
            assert!(
                fake.removed_runs().is_empty(),
                "nothing is removed before the end is stored: {:?}",
                fake.calls()
            );
        } else {
            let spec = instance_spec(space, version);
            assert_eq!(refusal(set.start(spec).await), stopped);
            assert_eq!(fake.instance_count(), 0, "{:?}", fake.calls());
        }
    }
}

/// Records whose backend state cannot be read from the second look on:
/// a store that fails, or closes as the Hub stops, right after a start.
struct UnreadableAfterStart {
    inner: Arc<MemoryRecords>,
    looks: std::sync::atomic::AtomicUsize,
}

impl Records for UnreadableAfterStart {
    fn space(&self, space: SpaceId) -> BoxFuture<'_, Result<Option<String>, Error>> {
        self.inner.space(space)
    }
    fn record_space<'a>(
        &'a self,
        space: SpaceId,
        name: &'a str,
    ) -> BoxFuture<'a, Result<String, Error>> {
        self.inner.record_space(space, name)
    }
    fn version(&self, version: VersionId) -> BoxFuture<'_, Result<Option<String>, Error>> {
        self.inner.version(version)
    }
    fn run(&self, run: RunId) -> BoxFuture<'_, Result<Option<String>, Error>> {
        self.inner.run(run)
    }
    fn environment<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<Option<String>, Error>> {
        self.inner.environment(key)
    }
    fn state<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<Option<BackendState>, Error>> {
        let look = self.looks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if look > 0 {
            return Box::pin(async {
                Err(Error::new(
                    ErrorCode::StorageDatabaseUnavailable,
                    "the test's store is closed",
                ))
            });
        }
        self.inner.state(name)
    }
}

/// A store error right after a run started does not stop or remove the
/// run: it goes on, and ends by itself with its own result (C136(1)).
#[tokio::test]
async fn a_run_that_started_goes_on_when_the_state_cannot_be_read_after_its_start() {
    let fake = FakeBackend::new();
    let inner = Arc::new(MemoryRecords::new());
    let space = SpaceId::new();
    let version = VersionId::new();
    inner.set_space(space, "b");
    inner.set_version(version, "b");
    let set = Backends::new(
        vec![Named {
            name: "b".into(),
            required: Vec::new(),
            backend: Arc::new(fake.clone()),
        }],
        "b",
        Arc::new(UnreadableAfterStart {
            inner: inner.clone(),
            looks: Default::default(),
        }),
    )
    .unwrap();
    fake.push_run_behaviour(RunBehaviour::Hangs);
    let spec = run_spec(space, version);
    inner.set_run(spec.run_id, version);
    let run = set.start_run(spec.clone()).await.expect("the run started");
    assert_eq!(fake.running_runs(), vec![spec.run_id], "{:?}", fake.calls());
    assert!(
        !fake
            .calls()
            .iter()
            .any(|call| matches!(call, Call::StopRun { .. } | Call::RemoveRun { .. })),
        "{:?}",
        fake.calls()
    );
    // It ends by itself, and its own result is read through the set.
    assert!(fake.end_run(spec.run_id, RunEnd::Failed, Some(3)));
    assert_eq!(
        set.run_status(&run).await.unwrap(),
        RunStatus::Ended {
            end: RunEnd::Failed,
            exit_code: Some(3)
        }
    );
}

/// A set on one fake backend `b`, whose state can be read once and then
/// no more, with a space and a version recorded there.
fn unreadable_after_one_look() -> (FakeBackend, Backends, SpaceId, VersionId) {
    let fake = FakeBackend::new();
    let inner = Arc::new(MemoryRecords::new());
    let space = SpaceId::new();
    let version = VersionId::new();
    inner.set_space(space, "b");
    inner.set_version(version, "b");
    let set = Backends::new(
        vec![Named {
            name: "b".into(),
            required: Vec::new(),
            backend: Arc::new(fake.clone()),
        }],
        "b",
        Arc::new(UnreadableAfterStart {
            inner,
            looks: Default::default(),
        }),
    )
    .unwrap();
    (fake, set, space, version)
}

/// An instance the backend reported started is not stopped or forgotten
/// because the state cannot be read after its start (C137(8)): the start
/// answers it, and a stop later still reaches it.
#[tokio::test]
async fn an_instance_that_started_goes_on_when_the_state_cannot_be_read_after_its_start() {
    let (fake, set, space, version) = unreadable_after_one_look();
    let spec = instance_spec(space, version);
    let started = set.start(spec.clone()).await.expect("the instance started");
    assert!(
        !fake
            .calls()
            .iter()
            .any(|call| matches!(call, Call::Stop { .. })),
        "{:?}",
        fake.calls()
    );
    // Not forgotten: this node still knows where it is.
    set.stop(&started, Duration::ZERO).await.unwrap();
    assert!(
        fake.calls().iter().any(
            |call| matches!(call, Call::Stop { instance, .. } if *instance == spec.instance_id)
        ),
        "{:?}",
        fake.calls()
    );
}

/// A build that ended is not treated as stopped after it because the
/// state cannot be read once it ended (C137(8)): what it built stands and
/// is not removed.
#[tokio::test]
async fn a_build_that_ended_stands_when_the_state_cannot_be_read_after_it() {
    let (fake, set, space, _) = unreadable_after_one_look();
    let built = set
        .prepare(env_spec(space), LogSink::discard())
        .await
        .expect("the build stands");
    assert!(
        !fake
            .calls()
            .iter()
            .any(|call| matches!(call, Call::RemoveEnvironment { .. })),
        "{:?}",
        fake.calls()
    );
    assert_eq!(built.key, env_spec(space).key);
}

/// Open point of 4.1-A: a backend stopped between the check of its state
/// and a start. The state is written while nothing starts on the backend:
/// a start under way ends first and is found by the stop's listing, and a
/// start after it is refused.
#[tokio::test]
async fn a_state_is_written_only_while_nothing_starts_on_the_backend() {
    let two = Two::new();
    let set = Arc::new(two.set());
    let (space, version) = two.space_on("b");
    two.b.hold_run_starts(true);
    let first = run_spec(space, version);
    let starting = {
        let set = Arc::clone(&set);
        let spec = first.clone();
        tokio::spawn(async move { set.start_run(spec).await })
    };
    // The start passes the check and waits inside the backend.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let written = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stopping = {
        let set = Arc::clone(&set);
        let records = two.records.clone();
        let written = Arc::clone(&written);
        tokio::spawn(async move {
            set.change_state("b", async {
                records.set_state("b", BackendState::Stopped);
                written.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            })
            .await
        })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !written.load(std::sync::atomic::Ordering::SeqCst),
        "the state waits for the start under way"
    );
    two.b.hold_run_starts(false);
    starting.await.unwrap().unwrap();
    stopping.await.unwrap().unwrap();
    assert!(written.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(set.state_of("b").await.unwrap(), BackendState::Stopped);
    assert_eq!(set.state_of("a").await.unwrap(), BackendState::Open);
    assert_eq!(set.state_of("gone").await.unwrap(), BackendState::Missing);
    // The run that started is there for the stop's listing; nothing
    // starts after.
    assert!(
        two.b
            .run_specs()
            .iter()
            .any(|spec| spec.run_id == first.run_id)
    );
    assert_eq!(
        refusal(set.start_run(run_spec(space, version)).await),
        BackendError::Stopped("b".into())
    );
    assert_eq!(
        Error::from(BackendError::Stopped("b".into())).code,
        ErrorCode::BackendStopped
    );
}

/// The start of a deployment and its render: the version is not stored
/// yet, so the caller names the space's backend. A version stored on
/// another backend is refused, and the render's run is found on this node
/// by its unit until its version is stored.
#[tokio::test]
async fn a_version_not_stored_yet_starts_on_the_backend_named_and_never_elsewhere() {
    let two = Two::new();
    let set = two.set();
    let space = SpaceId::new();
    two.records.set_space(space, "b");
    let unstored = VersionId::new();
    set.start_on("b", instance_spec(space, unstored))
        .await
        .unwrap();
    assert!(
        two.b
            .calls()
            .iter()
            .any(|c| matches!(c, Call::Start { .. }))
    );
    assert!(two.a.calls().is_empty());

    let spec = run_spec(space, unstored);
    let run = set.start_run_on("b", spec).await.unwrap();
    two.clear();
    set.run_status(&run).await.unwrap();
    set.finish_run(&run, false).await.unwrap();
    set.remove_run(&run).await.unwrap();
    assert!(two.a.calls().is_empty(), "{:?}", two.a.calls());
    assert_eq!(two.b.calls().len(), 2, "{:?}", two.b.calls());

    // A stored version names its own backend; another name is refused.
    let (_, stored) = two.space_on("a");
    two.clear();
    assert_eq!(
        refusal(set.start_on("b", instance_spec(space, stored)).await),
        BackendError::Mismatch {
            recorded: "a".into(),
            chosen: "b".into()
        }
    );
    assert_eq!(
        refusal(set.start_run_on("b", run_spec(space, stored)).await),
        BackendError::Mismatch {
            recorded: "a".into(),
            chosen: "b".into()
        }
    );
    assert_eq!(
        refusal(set.start_on("gone", instance_spec(space, unstored)).await),
        BackendError::Missing("gone".into())
    );
    assert!(two.a.calls().is_empty() && two.b.calls().is_empty());
    // After a restart, a run nobody recorded is on no backend.
    let restarted = two.set();
    let orphan = run_spec(space, VersionId::new());
    assert!(matches!(
        refusal(restarted.run_status(&run_ref(&orphan)).await),
        BackendError::Unassigned(_)
    ));
}

/// [4.1-B] A start the set refuses before it asks a backend (stopped,
/// missing, another backend than the version's, a required protection
/// established missing) leaves nothing behind: the refusal says so, and a
/// stop of the instance succeeds and reaches no backend. A stop of an
/// instance this node never heard of is still `instance.lost`.
#[tokio::test]
async fn a_start_refused_by_the_set_leaves_nothing_to_stop() {
    let mut two = Two::new();
    two.required_b = vec![Protection::FsIsolation];
    let set = two.set();
    let (space_b, version_b) = two.space_on("b");
    let (space_gone, version_gone) = two.space_on("gone");

    let mut refused = Vec::new();
    // A required protection established missing (C52).
    two.b.set_protection(
        Protection::FsIsolation,
        Established::missing("read a file of the Hub"),
        Established::Tested,
    );
    let spec = instance_spec(space_b, version_b);
    refused.push((spec.instance_id.clone(), set.start(spec).await));
    two.b.set_protection(
        Protection::FsIsolation,
        Established::Tested,
        Established::Tested,
    );
    // A backend that is not configured.
    let spec = instance_spec(space_gone, version_gone);
    refused.push((spec.instance_id.clone(), set.start(spec).await));
    // Another backend than the version's.
    let spec = instance_spec(space_b, version_b);
    refused.push((spec.instance_id.clone(), set.start_on("a", spec).await));
    // A stopped backend.
    two.records.set_state("b", BackendState::Stopped);
    let spec = instance_spec(space_b, version_b);
    refused.push((spec.instance_id.clone(), set.start(spec).await));

    let codes: Vec<ErrorCode> = refused
        .iter()
        .map(|(_, r)| r.as_ref().unwrap_err().code)
        .collect();
    assert_eq!(
        codes,
        [
            ErrorCode::IsolationProtectionMissing,
            ErrorCode::BackendMissing,
            ErrorCode::BackendMismatch,
            ErrorCode::BackendStopped,
        ]
    );
    two.clear();
    for (id, result) in &refused {
        let error = result.as_ref().unwrap_err();
        assert!(openseat_exec::error::refused_before_start(error), "{error}");
        set.stop(&InstanceRef::new(id.clone()), grace())
            .await
            .unwrap_or_else(|e| panic!("{}: {e}", error.code));
    }
    assert!(two.a.calls().is_empty(), "{:?}", two.a.calls());
    assert!(two.b.calls().is_empty(), "{:?}", two.b.calls());
    assert_eq!(two.b.instance_count(), 0);

    let never = set
        .stop(&InstanceRef::new(InstanceId::new()), grace())
        .await
        .unwrap_err();
    assert_eq!(never.code, ErrorCode::InstanceLost);
    // An error of the backend itself is no such refusal.
    assert!(!openseat_exec::error::refused_before_start(&Error::new(
        ErrorCode::BackendStopped,
        "said by someone else"
    )));
}

/// [4.1-B] A run that started just before its backend was found stopped is
/// stopped at once, and not removed: the start answers `Stopped` marked as
/// a run that started, never as a refusal made before the start, so that
/// its caller stores the run's end and only then removes it (C136(1),
/// C128(5)). When it cannot be stopped, the answer is not marked either:
/// the caller must stop it. Either way this node still knows where it is.
#[tokio::test]
async fn a_run_found_stopped_after_its_start_is_stopped_and_left_to_the_caller() {
    for stoppable in [true, false] {
        let fake = FakeBackend::new();
        let inner = Arc::new(MemoryRecords::new());
        let space = SpaceId::new();
        let version = VersionId::new();
        inner.set_space(space, "b");
        inner.set_version(version, "b");
        let records = Arc::new(StoppedDuringStart {
            inner: inner.clone(),
            looks: Default::default(),
        });
        let set = Backends::new(
            vec![Named {
                name: "b".into(),
                required: Vec::new(),
                backend: Arc::new(fake.clone()),
            }],
            "b",
            records,
        )
        .unwrap();
        fake.push_run_behaviour(RunBehaviour::Hangs);
        let spec = run_spec(space, version);
        inner.set_run(spec.run_id, version);
        if !stoppable {
            fake.fail_stops_of(spec.run_id);
        }
        let error = set.start_run(spec.clone()).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::BackendStopped);
        assert!(
            !openseat_exec::error::refused_before_start(&error),
            "{error}"
        );
        if stoppable {
            assert!(openseat_exec::error::started_and_stopped(&error), "{error}");
            assert!(fake.running_runs().is_empty());
            assert!(!fake.removed_runs().contains(&spec.run_id));
            // The caller removes it once it has stored the end.
            set.remove_run(&run_ref(&spec)).await.unwrap();
            assert!(fake.removed_runs().contains(&spec.run_id));
        } else {
            assert!(
                !openseat_exec::error::started_and_stopped(&error),
                "{error}"
            );
            assert_eq!(fake.running_runs(), [spec.run_id]);
            fake.allow_stops_of(spec.run_id);
            set.stop_run(&run_ref(&spec), grace()).await.unwrap();
            set.remove_run(&run_ref(&spec)).await.unwrap();
            assert!(fake.running_runs().is_empty());
        }
    }
}

/// Writes `state` for `name` through `change_state`, as an administrator's
/// change does, and answers how long it took. A change that waits more
/// than two seconds fails the test.
async fn change(
    set: &Backends,
    records: &MemoryRecords,
    name: &str,
    state: BackendState,
) -> Duration {
    let began = std::time::Instant::now();
    tokio::time::timeout(
        Duration::from_secs(2),
        set.change_state(name, async {
            records.set_state(name, state);
            Ok(())
        }),
    )
    .await
    .expect("the change of state waits for nothing")
    .unwrap();
    began.elapsed()
}

/// A prepare of `space`'s environment, held by the fake until released.
fn held_build(
    set: &Arc<Backends>,
    space: SpaceId,
) -> tokio::task::JoinHandle<Result<openseat_exec::EnvironmentRef, Error>> {
    let set = Arc::clone(set);
    tokio::spawn(async move { set.prepare(env_spec(space), LogSink::discard()).await })
}

/// Waits until a held build has passed its check and is building.
async fn building(fake: &FakeBackend) {
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        !fake
            .calls()
            .iter()
            .any(|c| matches!(c, Call::Prepare { .. })),
        "the build is held"
    );
}

/// [4.1-B] C3 of the review of the fixes: a stop of a backend does not
/// wait for a build under way there. It returns at once, the build ends
/// as refused with `Stopped`, having made nothing, and later builds are
/// refused.
#[tokio::test]
async fn a_stop_of_a_backend_cancels_the_build_under_way_and_does_not_wait_for_it() {
    let two = Two::new();
    let set = Arc::new(two.set());
    let (space, _) = two.space_on("b");
    two.b.hold_prepares(true);
    let build = held_build(&set, space);
    building(&two.b).await;
    let took = change(&set, &two.records, "b", BackendState::Stopped).await;
    assert!(took < Duration::from_secs(1), "the stop took {took:?}");
    let ended = tokio::time::timeout(Duration::from_secs(1), build)
        .await
        .expect("the build ends at the stop")
        .unwrap();
    assert_eq!(refusal(ended), BackendError::Stopped("b".into()));
    // The build never got as far as making anything.
    two.b.hold_prepares(false);
    assert!(
        !two.b
            .calls()
            .iter()
            .any(|c| matches!(c, Call::Prepare { .. })),
        "{:?}",
        two.b.calls()
    );
    assert_eq!(
        refusal(set.prepare(env_spec(space), LogSink::discard()).await),
        BackendError::Stopped("b".into())
    );
    assert_eq!(
        refusal(
            set.resolve(space, resolve_request(), LogSink::discard())
                .await
        ),
        BackendError::Stopped("b".into())
    );
}

/// C114(5): the environment of a move's deployment, built on its target
/// by name, is a build like any other: a stop of the target does not wait
/// for it and cancels it.
#[tokio::test]
async fn a_stop_of_a_moves_target_cancels_its_build_and_does_not_wait_for_it() {
    let two = Two::new();
    let set = Arc::new(two.set());
    let (space, _) = two.space_on("a");
    two.b.hold_prepares(true);
    let build = {
        let set = Arc::clone(&set);
        tokio::spawn(async move {
            set.prepare_on("b", env_spec(space), LogSink::discard())
                .await
        })
    };
    building(&two.b).await;
    let took = change(&set, &two.records, "b", BackendState::Stopped).await;
    assert!(took < Duration::from_secs(1), "the stop took {took:?}");
    let ended = tokio::time::timeout(Duration::from_secs(1), build)
        .await
        .expect("the build ends at the stop")
        .unwrap();
    assert_eq!(refusal(ended), BackendError::Stopped("b".into()));
    two.b.hold_prepares(false);
    assert!(
        !two.b
            .calls()
            .iter()
            .any(|c| matches!(c, Call::Prepare { .. })),
        "{:?}",
        two.b.calls()
    );
}

/// C114(5): a take of a space's data holds no gate that a state change
/// waits for. A target stopped while it takes has the data handed back to
/// the Hub's user, and the take answers `Stopped`.
#[tokio::test]
async fn a_take_holds_no_gate_and_a_target_stopped_meanwhile_hands_the_data_back() {
    let two = Two::new();
    two.a.share_moving_with(&two.b);
    let set = Arc::new(two.set());
    let (space, _) = two.space_on("a");
    two.a.write_space_file(space, "notes.txt", "kept");
    set.hand_over_space("a", space).await.unwrap();
    two.b.pause_move_operation("take_space_done", space, true);
    let take = {
        let set = Arc::clone(&set);
        tokio::spawn(async move { set.take_space("b", space).await })
    };
    for _ in 0..200 {
        if two.b.waits_in("take_space_done", space) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(two.b.waits_in("take_space_done", space));
    let took = change(&set, &two.records, "b", BackendState::Stopped).await;
    assert!(took < Duration::from_secs(1), "the stop took {took:?}");
    two.b.pause_move_operation("take_space_done", space, false);
    let taken = tokio::time::timeout(Duration::from_secs(1), take)
        .await
        .expect("the take ends")
        .unwrap();
    assert_eq!(refusal(taken), BackendError::Stopped("b".into()));
    assert_eq!(two.b.space_files(space), None);
    assert_eq!(two.a.handed_over_files(space).unwrap()["notes.txt"], "kept");
}

/// [4.1-B] C3: a build does not hold the backend's gate while it builds. A
/// start on the same backend goes on beside it, and once the backend is
/// stopped a start is refused at once.
#[tokio::test]
async fn a_start_beside_a_build_is_not_blocked_and_is_refused_promptly_after_a_stop() {
    let two = Two::new();
    let set = Arc::new(two.set());
    let (space, version) = two.space_on("b");
    two.b.hold_prepares(true);
    let build = held_build(&set, space);
    building(&two.b).await;
    tokio::time::timeout(
        Duration::from_secs(1),
        set.start(instance_spec(space, version)),
    )
    .await
    .expect("a start is not blocked by a build")
    .unwrap();
    let took = change(&set, &two.records, "b", BackendState::Stopped).await;
    assert!(took < Duration::from_secs(1), "the stop took {took:?}");
    let refused = tokio::time::timeout(
        Duration::from_secs(1),
        set.start(instance_spec(space, version)),
    )
    .await
    .expect("a start after the stop is answered at once");
    assert_eq!(refusal(refused), BackendError::Stopped("b".into()));
    two.b.hold_prepares(false);
    assert_eq!(
        refusal(build.await.unwrap()),
        BackendError::Stopped("b".into())
    );
}

/// [4.1-B] C3: a close of the backend during a build does not cancel it
/// (C59: a closed backend takes no new space, and its spaces go on).
#[tokio::test]
async fn a_close_of_a_backend_does_not_cancel_its_build() {
    let two = Two::new();
    let set = Arc::new(two.set());
    let (space, _) = two.space_on("b");
    two.b.hold_prepares(true);
    let build = held_build(&set, space);
    building(&two.b).await;
    let took = change(&set, &two.records, "b", BackendState::Closed).await;
    assert!(took < Duration::from_secs(1), "the close took {took:?}");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!build.is_finished(), "the build goes on");
    two.b.hold_prepares(false);
    let built = build.await.unwrap().unwrap();
    assert!(!built.reused);
    assert!(
        !two.b
            .calls()
            .iter()
            .any(|c| matches!(c, Call::RemoveEnvironment { .. }))
    );
}

/// [4.1-B] C3: a build that ends after its backend was stopped elsewhere
/// (by another node, or written while the build ran) reads the state
/// again: what it built is removed and the build answers `Stopped`, so
/// nothing is recorded as ready.
#[tokio::test]
async fn a_build_that_ends_on_a_stopped_backend_removes_what_it_built() {
    let two = Two::new();
    let set = Arc::new(two.set());
    let (space, _) = two.space_on("b");
    two.b.hold_prepares(true);
    let build = held_build(&set, space);
    building(&two.b).await;
    two.records.set_state("b", BackendState::Stopped);
    two.b.hold_prepares(false);
    assert_eq!(
        refusal(build.await.unwrap()),
        BackendError::Stopped("b".into())
    );
    let key = env_spec(space).key;
    assert!(
        two.b
            .calls()
            .iter()
            .any(|c| matches!(c, Call::RemoveEnvironment { key: k } if *k == key)),
        "{:?}",
        two.b.calls()
    );
}

/// [4.1-B] The clean-up of a run recorded nowhere asks every backend,
/// also after one failed.
#[tokio::test]
async fn the_clean_up_of_a_run_recorded_nowhere_asks_every_backend() {
    let two = Two::new();
    let set = two.set();
    let run = RunRef {
        run_id: RunId::new(),
        instance_id: InstanceId::new(),
    };
    two.a.fail_removals_of(run.run_id);
    let error = set.remove_left_run(&run).await.unwrap_err();
    assert!(!error.message.is_empty());
    assert!(
        two.b
            .calls()
            .iter()
            .any(|c| matches!(c, Call::RemoveRun { run: r } if *r == run.run_id)),
        "{:?}",
        two.b.calls()
    );
}

/// [4.1-B] F10: the log of an instance this node does not know (it ended
/// before a restart) is read on the one backend of a set of one, as
/// before the set; a set of two guesses none and asks neither.
#[tokio::test]
async fn the_log_of_an_unknown_instance_is_read_only_where_there_is_no_other_backend() {
    let fake = FakeBackend::new();
    let one = Backends::new(
        vec![Named {
            name: "a".to_owned(),
            required: Vec::new(),
            backend: Arc::new(fake.clone()),
        }],
        "a",
        Arc::new(MemoryRecords::new()),
    )
    .unwrap();
    let ended = InstanceRef::new(InstanceId::new());
    fake.insert_existing(&ended, None);
    assert!(one.logs(&ended, 0, false).await.is_ok());
    assert!(
        fake.calls()
            .iter()
            .any(|c| matches!(c, Call::Logs { instance, .. } if *instance == ended.instance_id))
    );

    let two = Two::new();
    let set = two.set();
    two.a.insert_existing(&ended, None);
    let refused = set.logs(&ended, 0, false).await.err().unwrap();
    assert_eq!(refused.code, ErrorCode::InstanceLost);
    for fake in [&two.a, &two.b] {
        assert!(
            !fake.calls().iter().any(|c| matches!(c, Call::Logs { .. })),
            "{:?}",
            fake.calls()
        );
    }
}

/// [4.1-B] F11 residue: a Hub socket directory is made for a unit about to
/// start, so a stopped backend refuses it as it refuses the start, and
/// nothing is made there.
#[tokio::test]
async fn a_stopped_backend_makes_no_hub_socket_directory() {
    let two = Two::new();
    let set = two.set();
    let (space, version) = two.space_on("b");
    two.records.set_state("b", BackendState::Stopped);
    let refused = set.hub_socket_dir(version, space, &InstanceId::new()).await;
    assert_eq!(refusal(refused), BackendError::Stopped("b".into()));
    assert!(Backend::hub_socket_dirs(&two.b).await.unwrap().is_empty());
}

/// C156(2): a start of a run that failed with its record kept by the
/// backend (C154(1)) is not forgotten by the set. The stop and the
/// removal that follow reach the backend that holds the record, also
/// for the render of a move's deployment, which runs on the target
/// while the store names the space's source, and however many other
/// starts failed since. A start that failed with nothing kept is
/// forgotten as before: it is found for a while, and then by the store.
/// Mutation caught: the instance forgotten at every failed start (the
/// removal is then asked of the source once the set's memory of
/// forgotten instances has turned over, and the record stays on the
/// target).
#[tokio::test]
async fn a_start_that_failed_with_its_record_kept_is_still_found_on_its_backend() {
    let two = Two::new();
    let set = two.set();
    let (space, _) = two.space_on("a");
    let unstored = VersionId::new();
    let failed = || Error::new(ErrorCode::BackendRuntimeUnavailable, "the start failed");
    two.b
        .set_run_behaviour(openseat_exec::fake::RunBehaviour::StartFailsKept(failed()));
    let spec = run_spec(space, unstored);
    let kept = openseat_exec::RunRef {
        run_id: spec.run_id,
        instance_id: spec.instance_id.clone(),
    };
    set.start_run_on("b", spec).await.unwrap_err();
    // More starts fail, with nothing kept, than the set remembers of
    // forgotten instances.
    two.b
        .set_run_behaviour(openseat_exec::fake::RunBehaviour::StartFails(failed()));
    let mut first = None;
    for _ in 0..4200 {
        let spec = run_spec(space, unstored);
        first.get_or_insert(openseat_exec::RunRef {
            run_id: spec.run_id,
            instance_id: spec.instance_id.clone(),
        });
        set.start_run_on("b", spec).await.unwrap_err();
    }
    two.clear();
    set.stop_run(&kept, std::time::Duration::ZERO)
        .await
        .unwrap();
    set.remove_run(&kept).await.unwrap();
    assert!(two.a.calls().is_empty(), "{:?}", two.a.calls());
    assert!(
        two.b
            .calls()
            .iter()
            .any(|c| matches!(c, Call::RemoveRun { run } if *run == kept.run_id)),
        "{:?}",
        two.b.calls()
    );
    // The oldest of those with nothing kept is no longer found on `b`.
    two.clear();
    let _ = set.remove_run(&first.unwrap()).await;
    assert!(two.b.calls().is_empty(), "{:?}", two.b.calls());
}

#[tokio::test]
async fn a_move_reaches_its_target_by_name_while_the_record_names_the_source() {
    let mut two = Two::new();
    two.required_b = vec![Protection::PeerIsolation];
    let set = two.set();
    let (space, _) = two.space_on("a");
    assert!(set.moves("a").await.unwrap());
    assert!(set.moves("b").await.unwrap());
    assert_eq!(
        refusal(set.moves("gone").await),
        BackendError::Missing("gone".into())
    );
    two.clear();

    // The target's data directory and environment, by name.
    set.prepare_space_on("b", space).await.unwrap();
    set.prepare_on("b", env_spec(space), LogSink::discard())
        .await
        .unwrap();
    assert!(set.space_data_empty_on("b", space).await.unwrap());
    assert!(two.a.calls().is_empty(), "{:?}", two.a.calls());
    assert!(two.b.calls().contains(&Call::PrepareSpace { space }));
    assert!(
        two.b
            .calls()
            .iter()
            .any(|c| matches!(c, Call::Prepare { .. }))
    );
    // The space's own operations still go to its record.
    two.clear();
    set.prepare_space(space).await.unwrap();
    assert!(two.b.calls().is_empty());

    // The target's own requirements, and its state.
    set.require_on("b").unwrap();
    set.require_on("a").unwrap();
    two.b.set_protection(
        Protection::PeerIsolation,
        Established::missing("not here"),
        Established::missing("not here"),
    );
    assert_eq!(
        set.require_on("b").unwrap_err().code,
        ErrorCode::IsolationProtectionMissing
    );
    assert_eq!(
        set.prepare_on("b", env_spec(space), LogSink::discard())
            .await
            .unwrap_err()
            .code,
        ErrorCode::IsolationProtectionMissing
    );
    two.records.set_state("b", BackendState::Stopped);
    assert_eq!(
        refusal(set.prepare_space_on("b", space).await),
        BackendError::Stopped("b".into())
    );

    // A kind that does not move answers so, without being asked about any
    // real space.
    two.a.set_moves(false);
    two.clear();
    assert!(!set.moves("a").await.unwrap());
    assert!(
        !two.a.calls().contains(&Call::SpaceDataEmpty { space }),
        "the probe asks about no real space"
    );
}

/// An image is its backend's: a plan on it for a space on another backend
/// is refused before any backend is asked (C125(8)).
#[tokio::test]
async fn a_plan_on_an_image_of_another_backend_is_refused() {
    let two = Two::new();
    let set = two.set();
    let (space, _) = two.space_on("a");
    let plan = |image| {
        let set = &set;
        async move {
            set.plan_on_image(space, &uv_plan(), Path::new("/b"), &[], "bundle", &image)
                .await
        }
    };
    assert_eq!(
        refusal(plan(image_of("b")).await),
        BackendError::Mismatch {
            recorded: "a".into(),
            chosen: "b".into()
        }
    );
    // On its own backend the plan reaches the kind, which here has no
    // images.
    let own = plan(image_of("a")).await.unwrap_err();
    assert_ne!(own.code, ErrorCode::BackendMismatch, "{own}");
    assert_eq!(refusal::<()>(Err(own)), BackendError::Unsupported);
}

/// The ids in memory answer as the store's do (C125(1), (2), (5)).
#[tokio::test]
async fn memory_records_keep_container_uids_as_the_store_does() {
    let records = MemoryRecords::new();
    let (one, two, three) = (SpaceId::new(), SpaceId::new(), SpaceId::new());
    // A space that does not exist: not found, for a read and an allocation.
    let unknown = records.container_uid(one).await.unwrap_err();
    assert_eq!(unknown.code, ErrorCode::RequestNotFound);
    let unknown = records
        .allocate_container_uid(one, 10, 11)
        .await
        .unwrap_err();
    assert_eq!(unknown.code, ErrorCode::RequestNotFound);
    records.add_space(one);
    records.set_space(two, "a");
    records.add_space(three);
    assert_eq!(records.container_uid(one).await.unwrap(), None);
    // A range the wrong way round is invalid.
    let invalid = records
        .allocate_container_uid(one, 11, 10)
        .await
        .unwrap_err();
    assert_eq!(invalid.code, ErrorCode::RequestInvalid);
    assert_eq!(
        records.allocate_container_uid(one, 10, 11).await.unwrap(),
        Some(10)
    );
    assert_eq!(
        records.allocate_container_uid(two, 10, 11).await.unwrap(),
        Some(11)
    );
    assert_eq!(
        records.allocate_container_uid(three, 10, 11).await.unwrap(),
        None
    );
    // The own id again; outside the range asked for it is refused, naming
    // the space.
    assert_eq!(
        records.allocate_container_uid(one, 10, 11).await.unwrap(),
        Some(10)
    );
    let outside = records
        .allocate_container_uid(one, 20, 30)
        .await
        .unwrap_err();
    assert_eq!(outside.code, ErrorCode::BackendRuntimeRefused);
    assert!(outside.message.contains(&one.to_string()), "{outside}");
    // A space that exists keeps its id.
    records.end_last_data_row(one);
    assert_eq!(records.container_uid(one).await.unwrap(), Some(10));
    // Deleted, its id is being released: still read, given to nobody.
    records.delete_space(one);
    assert_eq!(records.container_uid(one).await.unwrap(), Some(10));
    assert_eq!(
        records.allocate_container_uid(three, 10, 11).await.unwrap(),
        None
    );
    let held = records.container_uids().await.unwrap();
    assert_eq!(
        held,
        vec![
            openseat_exec::set::StoredUid {
                space: one,
                uid: 10,
                releasing: true
            },
            openseat_exec::set::StoredUid {
                space: two,
                uid: 11,
                releasing: false
            },
        ]
    );
    // Released, it is free again, and the deleted space is unknown.
    records.end_last_data_row(one);
    records.end_last_data_row(one);
    assert_eq!(
        records.container_uid(one).await.unwrap_err().code,
        ErrorCode::RequestNotFound
    );
    assert_eq!(
        records.allocate_container_uid(three, 10, 11).await.unwrap(),
        Some(10)
    );
}

/// Allocations of one space at once give it one id, and of several
/// spaces at once distinct ids.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn memory_records_allocated_at_once_agree() {
    let records = Arc::new(MemoryRecords::new());
    let space = SpaceId::new();
    records.add_space(space);
    let others: Vec<SpaceId> = (0..8).map(|_| SpaceId::new()).collect();
    for other in &others {
        records.add_space(*other);
    }
    let mut tasks = Vec::new();
    for _ in 0..16 {
        let records = records.clone();
        tasks.push(tokio::spawn(async move {
            records.allocate_container_uid(space, 100, 199).await
        }));
    }
    for other in others.clone() {
        let records = records.clone();
        tasks.push(tokio::spawn(async move {
            records.allocate_container_uid(other, 100, 199).await
        }));
    }
    let mut given = Vec::new();
    for task in tasks {
        given.push(task.await.unwrap().unwrap().unwrap());
    }
    let own = records.container_uid(space).await.unwrap().unwrap();
    assert!(given[..16].iter().all(|uid| *uid == own), "{given:?}");
    let mut all: Vec<u32> = given[16..].to_vec();
    all.push(own);
    all.sort_unstable();
    all.dedup();
    assert_eq!(all.len(), others.len() + 1, "{given:?}");
}

/// The error a heal fails with while the earlier environment cannot be
/// put back.
fn unknown_note() -> Error {
    Error::new(
        ErrorCode::RestoreBuildNoteUnknown,
        "the note is not understood",
    )
}

fn heal_failure() -> Error {
    Error::new(
        ErrorCode::RestorePackageBuildFailed,
        "the discard of the build was not answered",
    )
}

/// A start of an instance from the environment `key`.
fn instance_from(space: SpaceId, version: VersionId, key: &str) -> InstanceSpec {
    let mut spec = instance_spec(space, version);
    spec.env_path = Path::new("/fake/envs").join(key);
    spec
}

/// The refusal of a start or a deployment of the held key `key`.
fn held<T: std::fmt::Debug>(result: Result<T, Error>, key: &str) {
    let e = result.unwrap_err();
    assert_eq!(e.code, ErrorCode::RestorePackageBuildFailed, "{e}");
    assert!(e.message.contains("is being put right"), "{e}");
    assert!(e.message.contains("was not answered"), "{e}");
    assert_eq!(
        e.detail.as_ref().and_then(|d| d["environment"].as_str()),
        Some(key)
    );
}

/// The refusal of a start of the key `key` that is held for a note no
/// build owns.
fn held_by_a_note<T: std::fmt::Debug>(result: Result<T, Error>, key: &str) {
    let e = result.unwrap_err();
    assert_eq!(e.code, ErrorCode::RestoreBuildNoteUnknown, "{e}");
    assert!(e.message.contains("is being put right"), "{e}");
    assert_eq!(
        e.detail.as_ref().and_then(|d| d["environment"].as_str()),
        Some(key)
    );
}

/// C129(1), (5): when a build in place failed and the earlier environment
/// cannot be put back, the key is held with no time limit: starts and
/// deployments of it are refused, with why, for longer than any earlier
/// bound (about seven seconds), through tries that fail again, and
/// `held_environments` names it with its error and since when. Once it
/// can be put right, the next pass of the housekeeping does, and the key
/// is used again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_heal_that_keeps_failing_holds_the_key_until_a_pass_puts_it_right() {
    let two = Two::new();
    let set = two
        .set()
        .with_held_pauses(Duration::from_millis(100), Duration::from_millis(400));
    let (space, version) = two.space_on("a");
    let key = "cd".repeat(32);
    two.a.fail_heals_of(&key, Some(heal_failure()));
    two.a.set_prepare_error(Some(Error::new(
        ErrorCode::RestorePackageBuildFailed,
        "the build failed",
    )));
    let hold = set.hold_environment("a", &key).await.unwrap();
    let mut spec = env_spec(space);
    spec.key = key.clone();
    spec.before_replacing = Some(ReplaceCheck::new(|| Box::pin(async { Ok(()) })).holding(hold));
    assert_eq!(
        set.prepare(spec, LogSink::discard())
            .await
            .unwrap_err()
            .message,
        "the build failed"
    );
    two.a.set_prepare_error(None);

    let listed = set.held_environments();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].0, key);
    assert_eq!(listed[0].1.backend.as_deref(), Some("a"));
    assert_eq!(listed[0].1.error.code, ErrorCode::RestorePackageBuildFailed);
    let since = listed[0].1.since;
    assert!(since > 0);

    let began = std::time::Instant::now();
    while began.elapsed() < Duration::from_secs(8) {
        held(set.start(instance_from(space, version, &key)).await, &key);
        let mut spec = env_spec(space);
        spec.key = key.clone();
        held(set.prepare(spec, LogSink::discard()).await, &key);
        held(set.hold_environment("a", &key).await, &key);
        assert!(set.heal_held().await.is_empty());
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let listed = set.held_environments();
    assert_eq!(listed[0].1.since, since, "since its first failure");
    assert!(listed[0].1.tries > 2, "tried again: {}", listed[0].1.tries);

    two.a.fail_heals_of(&key, None);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(set.heal_held().await, std::slice::from_ref(&key));
    assert!(set.held_environments().is_empty());
    set.start(instance_from(space, version, &key))
        .await
        .unwrap();
    drop(set.hold_environment("a", &key).await.unwrap());
}

/// C129(1): a key whose note no build owns, found by the heal before its
/// removal, is held; a use of the key once it can be put right tries
/// again and goes on. (No start heals every key, C145.)
#[tokio::test]
async fn a_key_that_could_not_be_put_right_before_its_removal_is_held_and_healed_at_use() {
    let two = Two::new();
    let set = two
        .set()
        .with_held_pauses(Duration::from_millis(50), Duration::from_millis(50));
    let (space, version) = two.space_on("a");
    let key = "ef".repeat(32);
    two.a.fail_heals_of(&key, Some(unknown_note()));
    two.records.set_environment(&key, "a");
    assert!(set.remove_environment(&key, None).await.is_err());
    assert_eq!(set.held_environments().len(), 1);
    held_by_a_note(set.start(instance_from(space, version, &key)).await, &key);

    two.a.fail_heals_of(&key, None);
    tokio::time::sleep(Duration::from_millis(100)).await;
    set.start(instance_from(space, version, &key))
        .await
        .unwrap();
    assert!(set.held_environments().is_empty());
}

/// C129(3): a note no build owns holds its key, named with its own code,
/// until an operator clears it; a removal of the key lets the hold go.
#[tokio::test]
async fn a_note_that_is_not_understood_holds_the_key_with_its_own_code() {
    let two = Two::new();
    let set = two.set();
    let (space, _) = two.space_on("a");
    let key = "01".repeat(32);
    two.a.set_prepare_error(Some(Error::new(
        ErrorCode::RestoreBuildNoteUnknown,
        "the note is not understood",
    )));
    let mut spec = env_spec(space);
    spec.key = key.clone();
    let e = set
        .prepare(spec.clone(), LogSink::discard())
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::RestoreBuildNoteUnknown);
    let listed = set.held_environments();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].1.error.code, ErrorCode::RestoreBuildNoteUnknown);
    two.a.set_prepare_error(None);
    two.a.fail_heals_of(&key, Some(e));
    let e = set
        .prepare(spec.clone(), LogSink::discard())
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::RestoreBuildNoteUnknown);
    assert!(e.message.contains("is being put right"), "{e}");

    // The operator cleared it; the removal of the key ends the hold.
    two.a.fail_heals_of(&key, None);
    two.records.set_environment(&key, "a");
    set.remove_environment(&key, None).await.unwrap();
    assert!(set.held_environments().is_empty());
    set.prepare(spec, LogSink::discard()).await.unwrap();
}

/// C137(10): a key held while its first heal runs is "being put back":
/// a start of it is refused at once with that reason and does not wait
/// for the heal; the housekeeping's pass does not try it, and the heal's
/// beginning is not a try. Once the heal ends without success, it is one
/// try, and the key is due again after the pause.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_whose_heal_is_under_way_is_refused_at_once_and_passed_by() {
    let two = Two::new();
    let set = two
        .set()
        .with_held_pauses(Duration::from_millis(100), Duration::from_millis(400));
    let (space, version) = two.space_on("a");
    let key = "a5".repeat(32);
    let hold = set.hold_environment("a", &key).await.unwrap();
    // What the builder does when its first heal begins.
    let kept = hold
        .keep_until_healed(&Error::new(
            ErrorCode::DeployInterrupted,
            "the earlier environment is being put back after a build in its place ended",
        ))
        .unwrap();
    // Longer than the first pause: before, the key was due by now.
    tokio::time::sleep(Duration::from_millis(300)).await;

    let began = std::time::Instant::now();
    let e = set
        .start(instance_from(space, version, &key))
        .await
        .unwrap_err();
    assert!(
        began.elapsed() < Duration::from_millis(250),
        "refused at once"
    );
    assert!(e.message.contains("being put back"), "{e}");
    assert!(!e.message.contains("cut off"), "{e}");
    assert!(set.heal_held().await.is_empty());
    assert!(
        !two.a.healed().contains(&Some(key.clone())),
        "the heal under way is not tried again: {:?}",
        two.a.healed()
    );
    let listed = set.held_environments();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].0, key);
    assert_eq!(listed[0].1.tries, 0, "its beginning is not a try");
    assert!(listed[0].1.healing);

    // The heal failed: one try, due again after the pause.
    kept.update(heal_failure());
    let listed = set.held_environments();
    assert_eq!(listed[0].1.tries, 1);
    assert!(!listed[0].1.healing);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(set.heal_held().await, std::slice::from_ref(&key));
}

/// A runner whose build fails at once and whose discard of the build
/// never ends: the first heal after a failed build in place is under way
/// until its caller is dropped.
struct DiscardNeverEnds {
    layout: openseat_types::paths::Layout,
}

impl openseat_exec::env::BuildRunner for DiscardNeverEnds {
    async fn run(
        &self,
        job: &openseat_exec::env::BuildJob,
    ) -> Result<openseat_exec::env::BuildOutcome, Error> {
        let env = self.layout.environment(&job.environment_key);
        std::fs::create_dir_all(env.join("lib")).unwrap();
        Ok(openseat_exec::env::BuildOutcome::Failed {
            step: 0,
            code: Some(1),
        })
    }

    fn discard(&self, key: &str, build: BuildId) -> BoxFuture<'static, Result<(), Error>> {
        let _ = (key, build);
        Box::pin(std::future::pending())
    }
}

/// A set whose backend `a` builds through a real builder in `dir` with
/// [`DiscardNeverEnds`], and the key of an environment there built for
/// another platform.
fn building_in_place(two: &Two, dir: &Path) -> (Backends, String) {
    use openseat_exec::env::{BuildSettings, EnvBuilder, EnvRecord, Platform, RECORD_FILE};
    let layout = openseat_types::paths::Layout::new(dir.join("data"), dir.join("run"));
    let here = Platform {
        os: "ubuntu".into(),
        os_version: "24.04".into(),
        arch: "x86_64".into(),
        libc: None,
    };
    let key = "c7".repeat(32);
    let env = layout.environment(&key);
    std::fs::create_dir_all(env.join("lib")).unwrap();
    std::fs::write(env.join("lib/earlier"), "earlier").unwrap();
    let record = EnvRecord {
        key: key.clone(),
        kind: EnvKind::PythonUvLock,
        platform: Platform {
            os_version: "22.04".into(),
            ..here.clone()
        },
        interpreter: Interpreter {
            version: "3.13".into(),
            path: "/usr/bin/python3".into(),
        },
        private_space_id: None,
        built_at: 0,
    };
    std::fs::write(env.join(RECORD_FILE), serde_json::to_vec(&record).unwrap()).unwrap();
    let builder = Arc::new(EnvBuilder::with_platform(
        layout.clone(),
        BuildSettings::default(),
        here,
    ));
    let runner = Arc::new(DiscardNeverEnds { layout });
    two.a.prepare_with(Some(Arc::new(move |spec, log| {
        let (builder, runner) = (Arc::clone(&builder), Arc::clone(&runner));
        Box::pin(async move { builder.prepare(spec, log, &*runner).await })
    })));
    (two.set(), key)
}

/// The spec of a build in place of `key`, holding starts of it.
async fn in_place(set: &Backends, space: SpaceId, key: &str) -> EnvironmentSpec {
    let hold = set.hold_environment("a", key).await.unwrap();
    EnvironmentSpec {
        key: key.to_owned(),
        lockfile: Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/uv/uv.lock"),
        before_replacing: Some(ReplaceCheck::new(|| Box::pin(async { Ok(()) })).holding(hold)),
        ..env_spec(space)
    }
}

/// Waits until the first heal of `key` is under way.
async fn healing(set: &Backends, key: &str) {
    for _ in 0..400 {
        if set
            .held_environments()
            .iter()
            .any(|(k, f)| k == key && f.healing)
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("the heal never began: {:?}", set.held_environments());
}

/// What a key whose first heal was cut off looks like: held, named in
/// `held_environments` (what `admin status` shows) as cut off, one try,
/// and every start of it refused.
async fn cut_off_and_held(set: &Backends, two: &Two, key: &str) {
    let listed = set.held_environments();
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0].0, key);
    let failure = &listed[0].1;
    assert!(!failure.healing);
    assert_eq!(failure.tries, 1);
    assert!(failure.error.message.contains("cut off"), "{failure:?}");
    let (space, version) = two.space_on("a");
    let e = set
        .start(instance_from(space, version, key))
        .await
        .unwrap_err();
    assert!(e.message.contains("cut off"), "{e}");
}

/// C133(1), C137(10): a stop of the backend cancels a build in place
/// during its first heal (`Build::Cancelled` in the set): the key stays
/// held, named as cut off, and its starts are refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_of_the_backend_during_the_first_heal_leaves_the_key_held() {
    let dir = tempfile::tempdir().unwrap();
    let two = Two::new();
    let (set, key) = building_in_place(&two, dir.path());
    let set = Arc::new(set);
    let (space, _) = two.space_on("a");
    let spec = in_place(&set, space, &key).await;
    let build = {
        let set = Arc::clone(&set);
        tokio::spawn(async move { set.prepare(spec, LogSink::discard()).await })
    };
    healing(&set, &key).await;
    change(&set, &two.records, "a", BackendState::Stopped).await;
    let ended = tokio::time::timeout(Duration::from_secs(2), build)
        .await
        .expect("the build ends at the stop")
        .unwrap();
    assert_eq!(refusal(ended), BackendError::Stopped("a".into()));
    two.records.set_state("a", BackendState::Open);
    cut_off_and_held(&set, &two, &key).await;
}

/// C133(1), C137(10): a deletion of the space, a cancel or a time limit
/// ends the deployment's task, which drops the build during its first
/// heal: the key stays held, named as cut off, and its starts are
/// refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deployment_ended_during_the_first_heal_leaves_the_key_held() {
    let dir = tempfile::tempdir().unwrap();
    let two = Two::new();
    let (set, key) = building_in_place(&two, dir.path());
    let set = Arc::new(set);
    let (space, _) = two.space_on("a");
    let spec = in_place(&set, space, &key).await;
    let build = {
        let set = Arc::clone(&set);
        tokio::spawn(async move { set.prepare(spec, LogSink::discard()).await })
    };
    healing(&set, &key).await;
    build.abort();
    assert!(build.await.unwrap_err().is_cancelled());
    cut_off_and_held(&set, &two, &key).await;
}

/// Stage 5, C58(2): while the Hub may not work, no step that changes
/// something on a backend begins; stops, reads and lists still work, and
/// once the Hub may work again everything begins as before.
#[tokio::test]
async fn while_the_hub_may_not_work_no_step_begins_on_any_backend() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let two = Two::new();
    let set = two.set();
    let may = Arc::new(AtomicBool::new(true));
    let asked = may.clone();
    set.gate_work(Arc::new(move || asked.load(Ordering::SeqCst)));
    let (space, version) = two.space_on("b");
    let instance = set.start(instance_spec(space, version)).await.unwrap();
    let hanging = run_spec(space, version);
    two.records.set_run(hanging.run_id, version);
    two.b.push_run_behaviour(RunBehaviour::Hangs);
    set.start_run(hanging.clone()).await.unwrap();
    two.b.write_space_file(space, "data", "kept");
    two.clear();

    may.store(false, Ordering::SeqCst);
    let unavailable = |result: Result<(), Error>| {
        let e = result.unwrap_err();
        assert_eq!(e.code, ErrorCode::StorageDatabaseUnavailable, "{e:?}");
        assert_eq!(
            e.message,
            openseat_types::error::DATABASE_UNAVAILABLE_MESSAGE
        );
    };
    unavailable(set.start(instance_spec(space, version)).await.map(drop));
    unavailable(set.start_run(run_spec(space, version)).await.map(drop));
    unavailable(
        set.prepare(env_spec(space), LogSink::discard())
            .await
            .map(drop),
    );
    unavailable(set.prepare_space(space).await.map(drop));
    unavailable(set.space_data_empty(space).await.map(drop));
    unavailable(set.space_data_empty_on("b", space).await.map(drop));
    unavailable(set.hand_over_space("b", space).await);
    unavailable(set.take_space("b", space).await.map(drop));
    unavailable(set.space_data_size_on("b", space).await.map(drop));
    unavailable(set.room_for_move_on("b", 1).await);
    unavailable(set.remove_space(space).await);
    unavailable(set.remove_hub_socket_dir(&instance.instance_id).await);
    for (_, result) in set.housekeeping_all().await {
        unavailable(result);
    }
    // Stops, reads and lists begin nothing and still work.
    set.status(&instance).await.unwrap();
    assert_eq!(all_listed(&set).await.len(), 1);
    let r = run_ref(&hanging);
    set.stop_run(&r, grace()).await.unwrap();
    // The finish of a run takes its output and removes its trees: it is a
    // step, and is left for the next holder (merged with 4.3-H, C139(1)).
    unavailable(set.finish_run(&r, true).await.map(drop));
    unavailable(set.finish_run(&r, false).await.map(drop));
    unavailable(set.remove_run(&r).await);
    set.stop(&instance, grace()).await.unwrap();
    let begun = |calls: Vec<Call>| {
        calls
            .into_iter()
            .filter(|call| {
                !matches!(
                    call,
                    Call::Status { .. } | Call::List | Call::Stop { .. } | Call::StopRun { .. }
                )
            })
            .collect::<Vec<_>>()
    };
    assert!(begun(two.a.calls()).is_empty(), "{:?}", two.a.calls());
    assert!(begun(two.b.calls()).is_empty(), "{:?}", two.b.calls());

    // The Hub may work again: the same steps begin.
    may.store(true, Ordering::SeqCst);
    set.finish_run(&r, false).await.unwrap();
    set.remove_run(&r).await.unwrap();
    assert!(!set.space_data_empty(space).await.unwrap());
    set.start(instance_spec(space, version)).await.unwrap();
}

/// C59(3): a held key is not healed while the Hub may not work, also when
/// its pause has passed and a deployment asks to hold it: the heal is a
/// step on the backend. Once the Hub may work, the same ask heals it.
/// Mutation caught: `check_held` heals without asking the work gate.
#[tokio::test]
async fn a_held_key_is_not_healed_while_the_hub_may_not_work() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let two = Two::new();
    let set = two
        .set()
        .with_held_pauses(Duration::from_millis(50), Duration::from_millis(50));
    let may = Arc::new(AtomicBool::new(true));
    let asked = Arc::clone(&may);
    set.gate_work(Arc::new(move || asked.load(Ordering::SeqCst)));
    let key = "ab".repeat(32);
    two.a.fail_heals_of(&key, Some(unknown_note()));
    two.records.set_environment(&key, "a");
    assert!(set.remove_environment(&key, None).await.is_err());
    assert_eq!(set.held_environments().len(), 1);
    two.a.fail_heals_of(&key, None);
    let healed_before = two.a.healed().len();
    tokio::time::sleep(Duration::from_millis(100)).await;

    may.store(false, Ordering::SeqCst);
    let e = set.hold_environment("a", &key).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::StorageDatabaseUnavailable, "{e:?}");
    assert_eq!(two.a.healed().len(), healed_before, "{:?}", two.a.healed());
    assert!(set.heal_held().await.is_empty());
    assert_eq!(set.held_environments().len(), 1);

    may.store(true, Ordering::SeqCst);
    drop(set.hold_environment("a", &key).await.unwrap());
    assert!(set.held_environments().is_empty());
}

/// The calls on a volume go to the backend that is named, and to no other.
/// A stopped backend makes no volume; it still measures and removes.
#[tokio::test]
async fn volumes_are_the_named_backends_and_a_stopped_one_makes_none() {
    let two = Two::new();
    let set = two.set();
    let id = VolumeId::new();
    assert!(set.volume_support("b").await.unwrap().volumes);
    let made = set.create_volume("b", id, 100, true, Some(7)).await;
    assert_eq!(made.unwrap().group_id, Some(7));
    set.resize_volume("b", id, 200, true).await.unwrap();
    assert_eq!(two.b.volume(id), Some((200, true)));
    two.records.set_state("b", BackendState::Stopped);
    let e = set
        .create_volume("b", VolumeId::new(), 100, false, None)
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendStopped, "{e}");
    let used = VolumeUse {
        bytes: 5,
        files: 1,
        ..VolumeUse::default()
    };
    two.b.set_volume_use(id, used.clone());
    assert_eq!(set.measure_volume("b", id).await.unwrap(), used);
    assert!(set.remove_volume("b", id).await.unwrap());
    assert!(!set.remove_volume("b", id).await.unwrap());
    assert_eq!(
        two.b.calls(),
        [
            Call::CreateVolume {
                volume: id,
                quota: 100,
                hard: true,
                group: Some(7)
            },
            Call::ResizeVolume {
                volume: id,
                quota: 200,
                hard: true
            },
            Call::MeasureVolume { volume: id },
            Call::RemoveVolume { volume: id },
            Call::RemoveVolume { volume: id },
        ]
    );
    assert!(two.a.calls().is_empty(), "{:?}", two.a.calls());
    let e = set.measure_volume("gone", id).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::BackendMissing, "{e}");
}

/// The fake answers as the kinds do: what D5 and D6 test over it.
#[tokio::test]
async fn the_fake_backend_has_volumes_in_memory() {
    let fake = FakeBackend::new();
    let id = VolumeId::new();
    let mut spec = test_spec(vec!["x".into()], BTreeMap::new());
    spec.volumes = vec![openseat_types::spec::VolumeMount {
        volume_id: id,
        target: "/mnt/shared".into(),
        read_only: false,
    }];
    let e = Backend::start(&fake, spec.clone()).await.unwrap_err();
    assert!(e.message.contains(&id.to_string()), "{e}");
    assert_eq!(e.code, ErrorCode::VolumeNotFound);
    assert!(openseat_exec::error::refused_before_start(&e));
    // As every kind: only a hard quota is set on the volume itself.
    fake.resize_volume(id, 1, false).await.unwrap();
    let e = fake.resize_volume(id, 1, true).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::VolumeNotFound);
    fake.create_volume(id, 100, false, None).await.unwrap();
    assert!(fake.create_volume(id, 100, false, None).await.is_err());
    let instance = Backend::start(&fake, spec.clone()).await.unwrap();
    let busy = |e: &Error| BackendError::of(e).is_some_and(|e| e.retryable());
    assert!(
        busy(&fake.remove_volume(id).await.unwrap_err()),
        "an instance uses it"
    );
    Backend::stop(&fake, &instance, Duration::ZERO)
        .await
        .unwrap();
    fake.busy_volume("remove_volume", 1);
    assert!(busy(&fake.remove_volume(id).await.unwrap_err()));
    assert!(fake.remove_volume(id).await.unwrap());
    let refused = Error::new(ErrorCode::StorageNoSpace, "full");
    fake.set_volume_error("create_volume", Some(refused.clone()));
    assert_eq!(
        fake.create_volume(id, 1, false, None).await.unwrap_err(),
        refused
    );
    fake.set_volume_error("create_volume", None);

    fake.set_volume_support(VolumeSupport {
        volumes: true,
        hard_quota: false,
        reason: Some("no quotas here".into()),
    });
    let e = fake.create_volume(id, 1, true, None).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::VolumeQuotaUnavailable);
    fake.set_volume_support(VolumeSupport::none("an old helper"));
    let e = fake.create_volume(id, 1, false, None).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::VolumeUnsupported);
    let e = Backend::start(&fake, spec).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::VolumeUnsupported);
}

/// The group that `podman` needs at each start comes from the records.
#[tokio::test]
async fn the_records_have_the_group_of_a_volume() {
    let records = MemoryRecords::new();
    let id = VolumeId::new();
    let e = records.volume_group(id).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::VolumeNotFound);
    records.set_volume_group(id, None);
    assert_eq!(records.volume_group(id).await.unwrap(), None);
    records.set_volume_group(id, Some(70001));
    assert_eq!(records.volume_group(id).await.unwrap(), Some(70001));
}

/// Making a volume can take minutes on a slow helper: a stop of the backend
/// does not wait for it, nor do the starts that would queue behind the stop.
#[tokio::test]
async fn a_stop_does_not_wait_for_a_volume_that_is_being_made() {
    let two = Two::new();
    let set = Arc::new(two.set());
    let id = VolumeId::new();
    two.b.hold_volume_creations(true);
    let making = tokio::spawn({
        let set = Arc::clone(&set);
        async move { set.create_volume("b", id, 1, false, None).await }
    });
    while two.b.calls().is_empty() {
        tokio::task::yield_now().await;
    }
    let stop = set.change_state("b", async {
        two.records.set_state("b", BackendState::Stopped);
        Ok(())
    });
    tokio::time::timeout(Duration::from_secs(5), stop)
        .await
        .expect("the stop waits for the volume")
        .unwrap();
    assert!(!making.is_finished());
    // It was asked for before the stop, and its caller learns of it.
    two.b.hold_volume_creations(false);
    making.await.unwrap().unwrap();
    assert!(two.b.volume(id).is_some());
}
