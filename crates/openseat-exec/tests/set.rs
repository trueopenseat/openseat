//! The set of backends: two fakes behind one `Backends` over records in
//! memory. Every operation reaches the backend the records name, or the
//! one that started or listed the instance on this node, and nothing ever
//! falls through to another.

use openseat_exec::backend::{
    Backend, EnvKind, EnvironmentSpec, Established, InstanceRef, Interpreter, LogSink, Protection,
    RunRef,
};
use openseat_exec::conformance::{ready_check, test_spec};
use openseat_exec::error::Error as BackendError;
use openseat_exec::fake::{Call, FakeBackend, RunBehaviour};
use openseat_exec::set::{BackendState, Backends, Budget, MemoryRecords, Named};
use openseat_types::error::{Error, ErrorCode};
use openseat_types::id::{BuildId, InstanceId, RunId, SpaceId, VersionId};
use openseat_types::plan::EnvironmentPlan;
use openseat_types::spec::{InstanceSpec, RunSpec};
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
    }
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
        .unwrap()
        .into_iter()
        .map(|(name, l)| (name, l.instance.instance_id))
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
    let (space_a, _) = two.space_on("a");
    let (space_b, version_b) = two.space_on("b");
    let run = run_spec(space_b, version_b);
    two.records.set_run(run.run_id, version_b);
    two.b.push_run_behaviour(RunBehaviour::Hangs);
    let on_a = InstanceId::new();
    let on_b = InstanceId::new();
    let instance = {
        let first = two.set();
        first.start_run(run.clone()).await.unwrap();
        first.hub_socket_dir(space_a, &on_a).await.unwrap();
        first.hub_socket_dir(space_b, &on_b).await.unwrap();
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
    second.list().await.unwrap();
    second.stop(&instance, grace()).await.unwrap();

    let mut dirs = second.hub_socket_dirs().await.unwrap();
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
    set.remove_environment("no-record").await.unwrap();
    two.records.set_environment("on-b", "b");
    set.remove_environment("on-b").await.unwrap();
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
    assert_eq!(refusal(set.take_space(space_b).await), stopped);
    assert_eq!(refusal(set.choose_for(SpaceId::new(), "b").await), stopped);

    // What stops, reads, lists and removes still works.
    set.status(&instance).await.unwrap();
    set.logs(&instance, 0, false).await.unwrap();
    assert_eq!(set.list().await.unwrap().len(), 1);
    set.stop(&instance, grace()).await.unwrap();
    let r = run_ref(&hanging);
    set.stop_run(&r, grace()).await.unwrap();
    set.finish_run(&r, false).await.unwrap();
    set.remove_run(&r).await.unwrap();
    set.remove_space(space_b).await.unwrap();
    set.space_data_empty(space_b).await.unwrap();
    set.hand_over_space(space_b).await.unwrap();
    assert!(set.hub_socket_dirs().await.is_ok());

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
        "kind_version" => names(
            set.names()
                .iter()
                .map(|n| {
                    let _ = set.get(n).unwrap().backend.kind_version();
                    (*n).to_owned()
                })
                .collect(),
        ),
        // Each entry comes with a configured backend's name.
        "list" | "hub_socket_dirs" => {
            let found: Vec<String> = if op == "list" {
                let listed = set.list().await.unwrap();
                listed.into_iter().map(|(n, _)| n).collect()
            } else {
                let dirs = set.hub_socket_dirs().await.unwrap();
                dirs.into_iter().map(|(n, _)| n).collect()
            };
            assert!(
                found.iter().all(|n| set.get(n).is_some()),
                "{op}: {found:?}"
            );
            names(set.names().iter().map(|n| (*n).to_owned()).collect())
        }
        "establish" => names(
            set.establish_all()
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
        "stop_run" => answer(set.stop_run(&run, grace()).await),
        "finish_run" => answer(set.finish_run(&run, false).await),
        "remove_run" => answer(set.remove_run(&run).await),
        // By the space.
        "prepare" => answer(set.prepare(env_spec(route.space), LogSink::discard()).await),
        "prepare_space" => answer(set.prepare_space(route.space).await),
        "remove_space" => answer(set.remove_space(route.space).await),
        "space_data_empty" => answer(set.space_data_empty(route.space).await),
        "hand_over_space" => answer(set.hand_over_space(route.space).await),
        "take_space" => answer(set.take_space(route.space).await),
        "hub_socket_dir" => answer(set.hub_socket_dir(route.space, &instance.instance_id).await),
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
        // `Environments`: removal by the environment's record; the rest
        // through the space's backend.
        "remove" => answer(set.remove_environment(route.key).await),
        "plan" | "plan_with_steps" | "platform_changed" | "resolve" | "discard_resolution" => {
            match set.of_space(route.space).await {
                Ok(named) => {
                    let plan = EnvironmentPlan::PythonUv {
                        lockfile: "uv.lock".into(),
                        python: None,
                    };
                    let _ = named.backend.plan(&plan, Path::new("/b"), route.space);
                    Answer::Nothing
                }
                Err(e) => answer::<()>(Err(e)),
            }
        }
        other => panic!(
            "the operation `{other}` of the backend interface is not driven through `Backends`: \
             route it in `set.rs` and add it here"
        ),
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
        "list",
        "hub_socket_dirs",
        "establish",
        "housekeeping",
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
            // What is recorded nowhere is removed nowhere.
            "remove_space" | "remove" => assert_eq!(got, Answer::Nothing, "{op}"),
            _ => assert!(
                matches!(got, Answer::Refused(BackendError::Unassigned(_))),
                "{op}: {got:?}"
            ),
        }
    }
}
