//! Files and environments of the `kubernetes` kind (stage 6, piece
//! 6.1-D3) over the tests' cluster, whose pods are an agent and a
//! launcher as processes of this host: a space's directories and their
//! removal with a maintenance pod, the logs, the directory a node made,
//! and environments built by build pods. What only a cluster can show
//! (another user id's files, the kubelet, a second node) is listed in
//! `tests/cluster/kubernetes/files-tests.sh`.

#![cfg(feature = "host-pod")]

use openseat_exec::backend::{Backend, EnvKind, Environments, Interpreter, LogSink};
use openseat_exec::conformance::{http_get, ready_check, wait_ready};
use openseat_exec::env::BuildSettings;
use openseat_exec::kubernetes::KubernetesBackend;
use openseat_exec::kubernetes::uids::FENCED;
use openseat_exec::remote::cluster::ExpectedMount;
use openseat_types::error::ErrorCode;
use openseat_types::id::SpaceId;
use openseat_types::plan::EnvironmentPlan;
use openseat_types::remote::{RemoteInstance, RemoteKind, RemoteState};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[path = "support/host_pod.rs"]
mod fixture;
use fixture::Fixture;
#[path = "support/stand_in.rs"]
mod stand_in;
use stand_in::{UV_LOCK, builds, bundle, planned, stand_in_uv, until};

const READY: Duration = Duration::from_secs(20);

fn kind(f: &Fixture) -> KubernetesBackend {
    f.kind_with(|_| {})
}

fn rows_of(f: &Fixture, kind: RemoteKind) -> Vec<RemoteInstance> {
    f.records
        .rows()
        .into_iter()
        .filter(|r| r.kind == kind)
        .collect()
}

/// A kind whose builds run the stand-in for uv, its gate, and a bundle
/// with both lockfiles.
fn with_stand_in(f: &Fixture) -> (KubernetesBackend, tempfile::TempDir, PathBuf) {
    let gate = tempfile::Builder::new()
        .prefix("osg")
        .tempdir_in("/tmp")
        .unwrap();
    let backend = f.kind_built(builds(stand_in_uv(gate.path())), |_| {});
    (backend, gate, bundle(f))
}

/// What the Hub keeps beside a finished or removed environment: no note
/// of a build, no project, no log directory of a pod, no pod.
fn assert_nothing_is_left(f: &Fixture) {
    let names = |dir: PathBuf| -> Vec<String> {
        std::fs::read_dir(dir)
            .map(|d| {
                d.map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default()
    };
    let data = f.layout.data_dir();
    let notes: Vec<String> = names(data.join("kubernetes-envs"))
        .into_iter()
        .filter(|n| n.starts_with("building-") || n.starts_with("uid-"))
        .collect();
    assert!(notes.is_empty(), "{notes:?}");
    assert!(names(data.join("kubernetes-builds")).is_empty());
    let logs: Vec<String> = names(f.layout.build_logs())
        .into_iter()
        .filter(|n| !n.ends_with(".log"))
        .collect();
    assert!(logs.is_empty(), "a pod's log directory is left: {logs:?}");
    assert!(f.cluster.pods().is_empty(), "a pod is left");
    for row in f.records.rows() {
        assert_eq!(row.state, RemoteState::Closed, "{row:?}");
    }
}

/// C30: the result is in the row of the pod that finished the tree, the
/// maintenance pod; and that pod was made only after every pod of the
/// build had ended, so that no other pod had the tree mounted.
fn assert_finished_by_maintenance(f: &Fixture) {
    let builds = rows_of(f, RemoteKind::Build);
    assert!(
        builds.iter().all(|r| r.finish.is_none()),
        "the build's pod did not finish the tree"
    );
    let maintenance = rows_of(f, RemoteKind::Maintenance);
    assert_eq!(maintenance.len(), 1);
    let finish = maintenance[0].finish.as_deref().expect("a result");
    assert!(finish.contains("\"by\":\"maintenance\""), "{finish}");
    for build in &builds {
        let ended = build.ended_at.expect("the build's pod ended");
        assert!(
            ended <= maintenance[0].started_at,
            "a build's pod was still there when the maintenance pod was made: {ended} > {}",
            maintenance[0].started_at
        );
    }
}

fn mode_of(path: &Path) -> u32 {
    std::fs::symlink_metadata(path)
        .unwrap()
        .permissions()
        .mode()
        & 0o7777
}

/// §5: the Hub makes a space's data directory itself, mode 2770 with the
/// volume's group, before any pod mounts it; and removes it itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_spaces_directory_is_made_by_the_hub_and_removed_by_it() {
    let f = fixture!();
    let backend = kind(&f);
    let space = SpaceId::new();
    let data = backend.prepare_space(space).await.expect("prepare_space");
    assert_eq!(data, f.layout.space_data(space));
    let meta = std::fs::metadata(&data).unwrap();
    assert!(meta.is_dir());
    assert_eq!(meta.permissions().mode() & 0o7777, 0o2770);
    assert_eq!(
        meta.gid(),
        std::fs::metadata(f.layout.data_dir()).unwrap().gid(),
        "the volume's group"
    );
    // Again: the same directory, nothing changed.
    assert_eq!(backend.prepare_space(space).await.unwrap(), data);
    std::fs::create_dir(data.join("d")).unwrap();
    std::fs::write(data.join("d/f"), b"x").unwrap();
    backend.remove_space(space).await.expect("remove_space");
    assert!(!data.exists());
    assert!(!data.parent().unwrap().exists(), "the space's directory");
    // Safe to repeat.
    backend.remove_space(space).await.expect("again");
    assert!(
        f.records
            .rows()
            .iter()
            .all(|r| r.kind != RemoteKind::Maintenance),
        "the Hub removed it itself: no maintenance pod"
    );
}

/// §5, C40: a file whose writer took the group's rights away is removed
/// by a maintenance pod, and the space's directories go then. The pod is
/// recorded as `maintenance`, runs with nothing pushed to it, and is gone
/// with its row closed when the call returns. (The tests run as one user:
/// the Hub's own removal is answered as denied until the directory is
/// empty.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_the_hub_may_not_remove_is_removed_by_a_maintenance_pod() {
    let f = fixture!();
    let backend = kind(&f);
    let space = SpaceId::new();
    let data = backend.prepare_space(space).await.unwrap();
    std::fs::create_dir(data.join("closed")).unwrap();
    std::fs::write(data.join("closed/f"), b"x").unwrap();
    std::fs::set_permissions(data.join("closed"), std::fs::Permissions::from_mode(0o700)).unwrap();
    backend.work().deny_removal_until_empty(&data);
    backend.remove_space(space).await.expect("remove_space");
    assert!(!data.parent().unwrap().exists());
    let rows: Vec<_> = f
        .records
        .rows()
        .into_iter()
        .filter(|r| r.kind == RemoteKind::Maintenance)
        .collect();
    assert_eq!(rows.len(), 1, "one maintenance pod");
    assert_eq!(rows[0].space_id, space);
    assert_eq!(rows[0].state, RemoteState::Closed);
    assert!(f.cluster.pods().is_empty(), "the pod is deleted");
    assert!(
        backend.list().await.unwrap().is_empty(),
        "it is no instance"
    );
}

/// §2, §5, C30: an environment is built in its tree by one build pod for
/// each command; the Hub writes the project into the tree; the agent of
/// the last pod finishes it; the Hub reads it again and writes the result
/// to the pod's row; and a finished environment is returned without a pod.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_environment_is_built_by_build_pods_and_finished_by_the_agent() {
    let f = fixture!();
    let (backend, _gate, bundle) = with_stand_in(&f);
    let spec = planned(&backend, &bundle, "uv.lock");
    assert_eq!(spec.kind, EnvKind::PythonUvLock);
    assert_eq!(backend.platform_changed(&spec.key), None, "nothing yet");
    let (sink, lines) = LogSink::collect();
    let built = backend.prepare(spec.clone(), sink).await.expect("prepare");
    assert!(!built.reused);
    assert_eq!(built.path, f.layout.environment(&spec.key));

    // One pod for each command, recorded as `build`, none an instance.
    let pods = rows_of(&f, RemoteKind::Build);
    assert_eq!(pods.len(), 2, "{pods:?}");
    assert!(pods.iter().all(|r| r.space_id == spec.space_id));
    let finished: Vec<String> = pods.iter().filter_map(|r| r.finish.clone()).collect();
    assert_eq!(finished.len(), 1, "the last pod's row has the result");
    assert!(finished[0].contains("\"by\":\"agent\""), "{finished:?}");
    assert!(rows_of(&f, RemoteKind::Maintenance).is_empty());
    assert!(backend.list().await.unwrap().is_empty());

    // The tree: the Hub's directory, what the commands made, no scratch.
    assert_eq!(mode_of(&built.path), 0o2770);
    assert!(built.path.join("pyvenv.cfg").is_file());
    assert_eq!(
        std::fs::read_to_string(built.path.join("lib/site/locked")).unwrap(),
        UV_LOCK,
        "the restore ran in the project the Hub wrote"
    );
    assert!(!built.path.join(".openseat-build").exists());
    assert_eq!(mode_of(&built.path.join("lib/site")), 0o770);
    assert_eq!(mode_of(&built.path.join("lib/site/mod.py")), 0o550);
    assert_eq!(mode_of(&built.path.join("pyvenv.cfg")), 0o440);
    assert!(built.path.join("bin/python").is_symlink());

    // The commands' output reached the caller and the build's log.
    let lines = lines.lock().unwrap().clone();
    for said in ["made the environment", "installed into the environment"] {
        assert!(lines.iter().any(|l| l.contains(said)), "{lines:?}");
    }
    let log =
        std::fs::read_to_string(openseat_exec::logs::build_log(&f.layout, spec.build_id)).unwrap();
    assert!(log.contains("installed into the environment"), "{log}");
    assert_eq!(backend.platform_changed(&spec.key), Some(false));
    assert_nothing_is_left(&f);

    // The same key again: returned, and no pod is made.
    let again = planned(&backend, &bundle, "uv.lock");
    assert_eq!(again.key, spec.key);
    let reused = backend.prepare(again, LogSink::discard()).await.unwrap();
    assert!(reused.reused);
    assert_eq!(rows_of(&f, RemoteKind::Build).len(), 2);

    // Removed: the tree and the record.
    backend.remove(&spec.key, None).await.expect("remove");
    assert!(!built.path.exists());
    assert_eq!(backend.platform_changed(&spec.key), None);
    backend.remove(&spec.key, None).await.expect("again");
    assert_nothing_is_left(&f);
}

/// C30: when the agent of the build's pod does not answer, a maintenance
/// pod does the finishing, and the row says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agent_that_does_not_finish_is_replaced_by_a_maintenance_pod() {
    let f = fixture!();
    let (backend, _gate, bundle) = with_stand_in(&f);
    backend.work().mute_agent(true);
    let spec = planned(&backend, &bundle, "pylock.toml");
    assert_eq!(spec.kind, EnvKind::PythonPylock);
    let built = backend
        .prepare(spec.clone(), LogSink::discard())
        .await
        .expect("prepare");
    assert_finished_by_maintenance(&f);
    assert!(!built.path.join(".openseat-build").exists());
    assert_eq!(mode_of(&built.path.join("lib/site/mod.py")), 0o550);
    assert_nothing_is_left(&f);
}

/// Stage 1's checks: a tree with a set-user-id file is refused, the
/// build fails as the bundle's, and nothing of it is left.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_environment_that_breaks_the_tree_rules_is_refused_and_removed() {
    let f = fixture!();
    let (backend, gate, bundle) = with_stand_in(&f);
    std::fs::write(gate.path().join("setuid"), b"").unwrap();
    let spec = planned(&backend, &bundle, "uv.lock");
    let error = backend
        .prepare(spec.clone(), LogSink::discard())
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::RestorePackageBuildFailed, "{error}");
    assert!(error.message.contains("refused"), "{error}");
    assert!(!f.layout.environment(&spec.key).exists());
    assert_eq!(backend.platform_changed(&spec.key), None);
    assert!(
        rows_of(&f, RemoteKind::Build)
            .iter()
            .all(|r| r.finish.is_none()),
        "no result is recorded for a tree that was refused"
    );
    assert_nothing_is_left(&f);
}

/// A command that fails ends the build with its output, and what it
/// made is removed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_command_that_fails_ends_the_build_and_leaves_nothing() {
    let f = fixture!();
    let (backend, gate, bundle) = with_stand_in(&f);
    std::fs::write(gate.path().join("fail"), b"").unwrap();
    let spec = planned(&backend, &bundle, "uv.lock");
    let (sink, lines) = LogSink::collect();
    let error = backend.prepare(spec.clone(), sink).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::RestorePackageBuildFailed, "{error}");
    let lines = lines.lock().unwrap().clone();
    assert!(
        lines.iter().any(|l| l.contains("could not be installed")),
        "{lines:?}"
    );
    assert!(!f.layout.environment(&spec.key).exists());
    assert_nothing_is_left(&f);
    // The same key builds once the cause is gone.
    std::fs::remove_file(gate.path().join("fail")).unwrap();
    let built = backend
        .prepare(planned(&backend, &bundle, "uv.lock"), LogSink::discard())
        .await
        .expect("prepare");
    assert!(!built.reused);
}

/// `builds.timeout` is counted by the Hub: a command past it is ended
/// with its pod.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_build_past_its_time_limit_is_ended() {
    let f = fixture!();
    let gate = tempfile::Builder::new()
        .prefix("osg")
        .tempdir_in("/tmp")
        .unwrap();
    let mut settings = builds(stand_in_uv(gate.path()));
    settings.timeout = Duration::from_secs(3);
    let backend = f.kind_built(settings, |_| {});
    std::fs::write(gate.path().join("slow"), b"").unwrap();
    let spec = planned(&backend, &bundle(&f), "uv.lock");
    let error = backend
        .prepare(spec.clone(), LogSink::discard())
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::RestoreTimeout, "{error}");
    assert!(!f.layout.environment(&spec.key).exists());
    assert_nothing_is_left(&f);
}

/// A build whose caller went away leaves a note; `heal` ends its pod and
/// removes what it made, and the housekeeping ends a pod nothing holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_a_build_that_was_cut_off_left_is_put_right() {
    let f = fixture!();
    let (backend, gate, bundle) = with_stand_in(&f);
    std::fs::write(gate.path().join("slow"), b"").unwrap();
    let spec = planned(&backend, &bundle, "uv.lock");
    let inside = gate.path().join("inside");
    tokio::select! {
        ended = backend.prepare(spec.clone(), LogSink::discard()) => {
            panic!("the build ended: {ended:?}");
        }
        () = async {
            while !inside.exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        } => {}
    }
    assert_eq!(f.cluster.pods().len(), 1, "the build's pod runs on");
    assert!(f.layout.environment(&spec.key).exists());
    backend.heal(&spec.key).await.expect("heal");
    assert!(!f.layout.environment(&spec.key).exists());
    assert_nothing_is_left(&f);
    backend.heal(&spec.key).await.expect("nothing to heal");

    // Again, and this time the housekeeping finds the pod.
    std::fs::remove_file(&inside).unwrap();
    let spec = planned(&backend, &bundle, "pylock.toml");
    tokio::select! {
        ended = backend.prepare(spec.clone(), LogSink::discard()) => {
            panic!("the build ended: {ended:?}");
        }
        () = async {
            while !inside.exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        } => {}
    }
    assert_eq!(f.cluster.pods().len(), 1);
    let _ = backend.housekeeping().await;
    assert!(f.cluster.pods().is_empty(), "the sweep ended the pod");
    backend.remove(&spec.key, None).await.expect("remove");
    assert!(!f.layout.environment(&spec.key).exists());
    assert_nothing_is_left(&f);
}

/// An environment's tree that the Hub may not remove is emptied by a
/// maintenance pod as the build's user, and removed then.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_environment_the_hub_may_not_remove_is_emptied_by_a_maintenance_pod() {
    let f = fixture!();
    let (backend, _gate, bundle) = with_stand_in(&f);
    let spec = planned(&backend, &bundle, "uv.lock");
    let built = backend
        .prepare(spec.clone(), LogSink::discard())
        .await
        .unwrap();
    backend.work().deny_removal_until_empty(&built.path);
    backend.remove(&spec.key, None).await.expect("remove");
    assert!(!built.path.exists());
    let pods = rows_of(&f, RemoteKind::Maintenance);
    assert_eq!(pods.len(), 1);
    assert_eq!(
        pods[0].space_id, spec.space_id,
        "the space the build was for"
    );
    assert_nothing_is_left(&f);
}

/// What a `kubernetes` backend refuses of a build before it makes any
/// pod: a hold for replacing, and a content type's own build steps.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_build_with_steps_of_the_content_type_is_refused() {
    let f = fixture!();
    let (backend, _gate, bundle) = with_stand_in(&f);
    let mut spec = planned(&backend, &bundle, "uv.lock");
    spec.steps = vec![openseat_types::plan::PlanStep {
        command: vec!["/usr/bin/true".to_owned()],
        env: Default::default(),
    }];
    let error = backend.prepare(spec, LogSink::discard()).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::PlanToolUnavailable, "{error}");
    assert!(f.records.rows().is_empty(), "no pod was made");
    let error = backend.heal("not a key").await.unwrap_err();
    assert_eq!(error.code, ErrorCode::RequestInvalid);
}

/// Rust is refused on a `kubernetes` backend at plan, in each of the ways
/// a plan is asked for, before any pod is made (E8).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rust_plan_is_refused_on_kubernetes_at_plan() {
    let f = fixture!();
    let backend = kind(&f);
    let bundle = tempfile::tempdir().unwrap();
    let space = SpaceId::new();
    let rust = EnvironmentPlan::RustCargo {
        lockfile: "Cargo.lock".into(),
        package: None,
        bin: "app".into(),
        features: Vec::new(),
        default_features: true,
        profile: "release".into(),
        rust: None,
        vendor: None,
    };
    let image = openseat_exec::ImageUse {
        backend: "k".into(),
        id: "a".repeat(64),
        platform: openseat_exec::env::Platform {
            os: "debian".into(),
            os_version: "12".into(),
            arch: std::env::consts::ARCH.into(),
            libc: None,
        },
        interpreters: Default::default(),
        tools: Default::default(),
        r_platform: None,
        programs: None,
    };
    let said = |e: openseat_types::error::Error| {
        assert_eq!(e.code, ErrorCode::PlanToolUnavailable, "{e}");
        assert!(e.message.contains("`kubernetes`"), "{e}");
        assert!(e.message.contains("`systemd`"), "{e}");
    };
    said(backend.plan(&rust, bundle.path(), space).unwrap_err());
    said(
        backend
            .plan_on_image(&rust, bundle.path(), space, &[], "b", &image)
            .unwrap_err(),
    );
    said(backend.refused_on_image(&rust, &[]).unwrap_err());
    said(
        backend
            .plan_with_steps(&rust, bundle.path(), space, &[], "b")
            .unwrap_err(),
    );
    // Elixir is refused in the same ways (EL-20).
    let elixir = EnvironmentPlan::ElixirMix {
        lockfile: "mix.lock".into(),
        elixir: None,
        tool_versions: None,
        release: None,
        assets: None,
    };
    for e in [
        backend.plan(&elixir, bundle.path(), space).unwrap_err(),
        backend
            .plan_on_image(&elixir, bundle.path(), space, &[], "b", &image)
            .unwrap_err(),
        backend
            .plan_with_steps(&elixir, bundle.path(), space, &[], "b")
            .unwrap_err(),
        backend.refused_on_image(&elixir, &[]).unwrap_err(),
    ] {
        assert!(e.message.contains("Elixir content"), "{e}");
        said(e);
    }
    // An uploaded program is refused in the same ways (RS6).
    let uploaded = EnvironmentPlan::PrebuiltBinary {
        path: "dist/hello".into(),
        checked: None,
    };
    for e in [
        backend.plan(&uploaded, bundle.path(), space).unwrap_err(),
        backend
            .plan_on_image(&uploaded, bundle.path(), space, &[], "b", &image)
            .unwrap_err(),
        backend.refused_on_image(&uploaded, &[]).unwrap_err(),
        backend
            .plan_with_steps(&uploaded, bundle.path(), space, &[], "b")
            .unwrap_err(),
    ] {
        assert_eq!(e.code, ErrorCode::PlanToolUnavailable, "{e}");
        assert!(e.message.contains("an uploaded program"), "{e}");
    }
    assert!(f.records.rows().is_empty(), "no pod was made");
}

/// C29: an instance's log is read by opening it again, and a link put in
/// its place is not followed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_log_replaced_by_a_link_is_not_followed() {
    let f = fixture!();
    let backend = kind(&f);
    let instance = backend.start(f.harness.spec(&[])).await.expect("start");
    wait_ready(&backend, &instance, READY).await;
    let log = openseat_exec::host_pod::log_dir(&f.layout, &instance.instance_id)
        .join(openseat_agent::logs::LOG_NAME);
    let mut read = Vec::new();
    for _ in 0..100 {
        let mut stream = backend.logs(&instance, 0, false).await.unwrap();
        while let Some(line) = stream.next().await {
            read.push(line.text);
        }
        if !read.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!read.is_empty(), "the log is read where it is a file");
    // What a pod could do with its log's directory: a link to a file of
    // the Hub's in the place of the log.
    let secret = f.layout.data_dir().join("the-hubs-own-file");
    std::fs::write(&secret, "a line of the Hub's own\n").unwrap();
    std::fs::remove_file(&log).unwrap();
    std::os::unix::fs::symlink(&secret, &log).unwrap();
    for follow in [false, true] {
        let mut stream = backend.logs(&instance, 0, follow).await.unwrap();
        let got = tokio::time::timeout(Duration::from_millis(700), stream.next()).await;
        assert!(
            matches!(got, Ok(None) | Err(_)),
            "the link was followed: {got:?}"
        );
    }
    backend
        .stop(&instance, Duration::from_secs(5))
        .await
        .unwrap();
}

/// Gives `dir` a group that is not `volume_group`, as a directory the node
/// made has: root takes any id, another user can give away only to a group
/// it is a member of. `false`, said with the test's name, where the user is
/// in no other group. `OPENSEAT_TEST_UNPRIVILEGED`, which the hosted job
/// `check` sets for its user of several groups, makes that a failure.
fn give_to_another_group(test: &str, dir: &Path, volume_group: u32) -> bool {
    let other = if rustix::process::geteuid().is_root() {
        Some(volume_group + 4242)
    } else {
        rustix::process::getgroups()
            .unwrap()
            .into_iter()
            .map(|g| g.as_raw())
            .find(|g| *g != volume_group)
    };
    let Some(other) = other else {
        assert!(
            std::env::var_os("OPENSEAT_TEST_UNPRIVILEGED").is_none(),
            "{test} needs root or a user of a second group, and OPENSEAT_TEST_UNPRIVILEGED is set"
        );
        eprintln!("skipped: {test}: needs root or a user of a second group");
        return false;
    };
    std::os::unix::fs::chown(dir, None, Some(other)).unwrap();
    true
}

/// C55: a pod that mounted a directory the Hub did not make is deleted,
/// and the directory, which the node made for it, is removed after.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_directory_the_node_made_is_removed_after_its_pod_is_deleted() {
    let f = fixture!();
    let backend = kind(&f);
    let spec = f.harness.spec(&[]);
    let id = spec.instance_id.clone();
    // As the node leaves it: a directory that is not the Hub's (here by
    // its group), with something in it.
    let stray = f.layout.data_dir().join("spaces/the-node-made-it/data");
    std::fs::create_dir_all(&stray).unwrap();
    std::fs::write(stray.join("written-by-the-pod"), b"x").unwrap();
    let group = std::fs::metadata(f.layout.data_dir()).unwrap().gid();
    if !give_to_another_group(
        "a_directory_the_node_made_is_removed_after_its_pod_is_deleted",
        &stray,
        group,
    ) {
        return;
    }
    let mut plan = backend.pod_plan(&spec).await.unwrap();
    plan.expected.mounts = Some(vec![ExpectedMount {
        path: stray.to_string_lossy().into_owned(),
        owner_uid: rustix::process::getuid().as_raw(),
        owner_gid: group,
        mode: 0o2770,
    }]);
    let error = backend.start_planned(spec, plan).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::BackendVolumeMismatch, "{error}");
    let row = f.records.rows().into_iter().find(|r| r.id == id).unwrap();
    assert_eq!(row.state, RemoteState::Closed);
    assert!(f.cluster.pods().is_empty(), "the pod is deleted");
    assert!(!stray.exists(), "the directory the node made is removed");
    assert!(backend.work().strays_left().is_empty());
    // A directory of the Hub's own making at a mount is never removed.
    let own = backend.prepare_space(SpaceId::new()).await.unwrap();
    let spec = f.harness.spec(&[]);
    let mut plan = backend.pod_plan(&spec).await.unwrap();
    plan.expected.mounts = Some(vec![ExpectedMount {
        path: own.to_string_lossy().into_owned(),
        owner_uid: 100_123,
        owner_gid: group,
        mode: 0o2770,
    }]);
    let error = backend.start_planned(spec, plan).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::BackendVolumeMismatch, "{error}");
    assert!(own.is_dir(), "the Hub's own directory stays");
}

/// S5 C74: the content replaces its socket with a link to a socket the
/// Hub could reach. The Hub reaches a pod through its agent only, and
/// the agent opens the socket's name as it is: the probe fails, a
/// connection carries nothing, and the other socket sees no connection.
/// `connect` itself fails: the agent answers the stream's opening with
/// its refusal before any byte flows
/// (`lifecycle::never_connects_through_a_link` is the same case).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_agent_never_connects_through_a_link() {
    let f = fixture!();
    let backend = kind(&f);
    let instance = backend.start(f.harness.spec(&[])).await.expect("start");
    wait_ready(&backend, &instance, READY).await;
    let dir = f.layout.data_dir().join("c74");
    std::fs::create_dir_all(&dir).unwrap();
    let decoy_path = dir.join("d");
    let decoy = std::os::unix::net::UnixListener::bind(&decoy_path).unwrap();
    decoy.set_nonblocking(true).unwrap();
    let (status, body) = http_get(
        &backend,
        &instance,
        // The path holds nothing that a query must escape.
        &format!("/relink?target={}", decoy_path.display()),
    )
    .await
    .expect("a response");
    assert_eq!((status, body.as_str()), (200, "relinked"), "{body}");
    let refused = backend.connect(&instance).await;
    let probed = backend.probe(&instance, &ready_check()).await;
    let answered = http_get(&backend, &instance, "/").await;
    let accepted = decoy.accept().is_ok();
    backend
        .stop(&instance, Duration::from_secs(5))
        .await
        .unwrap();
    assert!(refused.is_err(), "the Hub connected through a link");
    assert!(!probed.passed(), "the probe passed through a link");
    assert!(answered.is_err(), "a request was answered: {answered:?}");
    assert!(
        !accepted,
        "the other socket was connected to through a link"
    );
}

fn on_path(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(program))
        .find(|candidate| candidate.is_file())
}

/// What an operator behind a network that inspects TLS configures: where
/// the certificates are. Nothing else of this process reaches a build.
fn with_certificates(mut settings: BuildSettings) -> BuildSettings {
    for name in ["SSL_CERT_FILE", "UV_NATIVE_TLS", "UV_SYSTEM_CERTS"] {
        if let Ok(value) = std::env::var(name) {
            settings.extra_env.insert(name.to_owned(), value);
        }
    }
    settings.timeout = Duration::from_secs(600);
    settings
}

/// The `python_uv` suite through build pods, with the real uv and the
/// real package index: both lockfiles, each restored by one pod for each
/// command, finished by the agent, and imported by the environment's own
/// interpreter. Needs uv on the `PATH` and a network that reaches
/// `pypi.org` and `files.pythonhosted.org`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn python_uv_environments_are_restored_through_build_pods() {
    let f = fixture!();
    let Some(uv) = on_path("uv") else {
        eprintln!("skipped: uv is not on the PATH");
        return;
    };
    let backend = f.kind_built(with_certificates(builds(uv)), |_| {});
    let bundle = bundle(&f);
    for (lockfile, kind) in [
        ("uv.lock", EnvKind::PythonUvLock),
        ("pylock.toml", EnvKind::PythonPylock),
    ] {
        let spec = planned(&backend, &bundle, lockfile);
        assert_eq!(spec.kind, kind);
        let (sink, lines) = LogSink::collect();
        let built = backend
            .prepare(spec.clone(), sink)
            .await
            .unwrap_or_else(|e| panic!("{lockfile}: {e}\n{:?}", lines.lock().unwrap()));
        assert!(!built.reused);
        assert!(!built.path.join(".openseat-build").exists());
        let said = std::process::Command::new(built.path.join("bin/python"))
            .args(["-I", "-c", "import idna; print(idna.__version__)"])
            .output()
            .expect("the environment's interpreter runs");
        assert_eq!(
            String::from_utf8_lossy(&said.stdout).trim(),
            "3.10",
            "{lockfile}: {}",
            String::from_utf8_lossy(&said.stderr)
        );
        let pods = rows_of(&f, RemoteKind::Build);
        assert!(
            pods.iter()
                .filter(|r| r.finish.as_deref().is_some_and(|x| x.contains("agent")))
                .count()
                >= 1,
            "{pods:?}"
        );
        assert_eq!(backend.platform_changed(&spec.key), Some(false));
        let again = backend
            .prepare(planned(&backend, &bundle, lockfile), LogSink::discard())
            .await
            .unwrap();
        assert!(again.reused, "{lockfile}");
    }
    assert_eq!(rows_of(&f, RemoteKind::Build).len(), 4, "two pods each");
    assert_nothing_is_left(&f);
}

/// The `r_renv` suite through build pods, with the real R, renv and a
/// real repository: the library is restored under the environment's
/// tree and R loads the package from it. Needs `R` on the `PATH` and a
/// network that reaches the repository.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_r_renv_environment_is_restored_through_build_pods() {
    const REPOSITORY: &str = "https://cloud.r-project.org";
    let f = fixture!();
    let Some(r) = on_path("R") else {
        eprintln!("skipped: R is not on the PATH");
        return;
    };
    let rscript = r.with_file_name("Rscript");
    let version = std::process::Command::new(&rscript)
        .args(["--vanilla", "-e", "cat(as.character(getRversion()))"])
        .output()
        .expect("Rscript runs");
    let version = String::from_utf8(version.stdout).unwrap().trim().to_owned();
    let mut settings = with_certificates(BuildSettings {
        r: vec![Interpreter {
            version: version.clone(),
            path: r,
        }],
        r_repository: REPOSITORY.to_owned(),
        // Source packages: the repository serves no other to this name.
        r_platform: String::new(),
        ..BuildSettings::default()
    });
    settings.allowed_hosts = vec!["cloud.r-project.org".to_owned()];
    let backend = f.kind_built(settings, |_| {});
    let bundle = f.layout.data_dir().join("the-r-bundle");
    std::fs::create_dir_all(&bundle).unwrap();
    let lock = serde_json::json!({
        "R": {
            "Version": version,
            "Repositories": [{"Name": "CRAN", "URL": REPOSITORY}],
        },
        "Packages": {
            "R6": {
                "Package": "R6",
                "Version": "2.5.1",
                "Source": "Repository",
                "Repository": "CRAN",
            },
        },
    });
    std::fs::write(bundle.join("renv.lock"), lock.to_string()).unwrap();
    let plan = EnvironmentPlan::RRenv {
        lockfile: "renv.lock".into(),
        r: None,
    };
    let spec = Environments::plan(&backend, &plan, &bundle, SpaceId::new()).expect("plan");
    assert_eq!(spec.kind, EnvKind::RRenv);
    let (sink, lines) = LogSink::collect();
    let built = backend
        .prepare(spec.clone(), sink)
        .await
        .unwrap_or_else(|e| panic!("{e}\n{:?}", lines.lock().unwrap()));
    assert!(!built.reused);
    assert!(!built.path.join(".openseat-build").exists());
    assert!(built.path.join("library/R6/DESCRIPTION").is_file());
    let said = std::process::Command::new(&rscript)
        .args([
            "--vanilla",
            "-e",
            "library(R6, lib.loc = commandArgs(TRUE)[1]); cat(as.character(packageVersion('R6', lib.loc = commandArgs(TRUE)[1])))",
        ])
        .arg(built.path.join("library"))
        .output()
        .expect("Rscript runs");
    assert_eq!(
        String::from_utf8_lossy(&said.stdout).trim(),
        "2.5.1",
        "{}",
        String::from_utf8_lossy(&said.stderr)
    );
    assert_eq!(rows_of(&f, RemoteKind::Build).len(), 2);
    assert_nothing_is_left(&f);
}

// ----- what the piece's review found (6.1-D3) ------------------------------

use openseat_exec::host_pod::Faults;
use openseat_exec::kubernetes::tasks::{Crash, PausePoint, PodRoom};
use openseat_exec::remote::cluster::pod_name;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const BUILD_UIDS: (u32, u32) = (170_000, 170_001);

fn kept(f: &Fixture) -> PathBuf {
    f.layout.data_dir().join("kubernetes-envs")
}

fn claim_of(f: &Fixture, uid: u32) -> PathBuf {
    kept(f).join(format!("uid-{uid}"))
}

fn note_of(f: &Fixture, key: &str) -> PathBuf {
    kept(f).join(format!("building-{key}.json"))
}

/// A kind whose builds take their ids from `BUILD_UIDS` by claims, as on
/// a cluster, with the stand-in for uv.
fn ranged(
    f: &Fixture,
    tune: impl FnOnce(&mut BuildSettings),
) -> (KubernetesBackend, tempfile::TempDir) {
    let gate = tempfile::Builder::new()
        .prefix("osg")
        .tempdir_in("/tmp")
        .unwrap();
    let mut settings = builds(stand_in_uv(gate.path()));
    tune(&mut settings);
    (f.kind_ranged(settings, BUILD_UIDS, |_| {}), gate)
}

/// H1 (C18): a pod is gone when a fresh `get` shows it gone, not when its
/// delete call returned. A build fails while the cluster keeps its pod
/// (a pod in its grace, a node that does not answer): the tree the pod
/// has mounted stays, the build's id stays claimed, the note stays, and
/// the caller gets the build's error. Once the pod is gone the
/// housekeeping removes all of it, with no call for the key.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_deleted_pod_that_is_still_there_keeps_its_tree_and_its_user_id() {
    let f = fixture!();
    let (backend, gate) = ranged(&f, |_| {});
    backend.work().set_waits(|w| {
        w.gone = Duration::from_millis(600);
        w.claim_settle = Duration::ZERO;
    });
    std::fs::write(gate.path().join("fail"), b"").unwrap();
    std::fs::write(gate.path().join("hold"), b"").unwrap();
    let inside = gate.path().join("inside");
    let spec = planned(&backend, &bundle(&f), "pylock.toml");
    let build = backend.prepare(spec.clone(), LogSink::discard());
    tokio::pin!(build);
    tokio::select! {
        ended = &mut build => panic!("the build ended: {ended:?}"),
        () = until("the build's command", || inside.exists()) => {}
    }
    // From here the cluster accepts a delete and keeps the pod.
    f.cluster.set_faults(Faults {
        linger_deleted: Some(Duration::from_secs(600)),
        ..Faults::default()
    });
    std::fs::remove_file(gate.path().join("hold")).unwrap();
    let error = build.await.unwrap_err();
    assert_eq!(error.code, ErrorCode::RestorePackageBuildFailed, "{error}");
    let tree = f.layout.environment(&spec.key);
    let left = f.cluster.pods();
    assert_eq!(left.len(), 1, "the cluster still has the pod");
    assert!(left[0].deleting);
    assert_eq!(left[0].shape.uid, BUILD_UIDS.0, "the pod's user id");
    assert!(tree.exists(), "the tree a pod may still write is removed");
    assert!(note_of(&f, &spec.key).exists(), "the note is gone");
    assert_eq!(
        std::fs::read_to_string(claim_of(&f, BUILD_UIDS.0)).unwrap(),
        spec.key,
        "the id of a pod that is still there is free"
    );
    // The housekeeping, and a call for the key, change nothing while the
    // pod is there.
    backend.housekeeping().await.expect("housekeeping");
    let again = backend.heal(&spec.key).await.unwrap_err();
    assert!(
        again.message.contains("not shown gone") || again.message.contains("still has it"),
        "{again}"
    );
    assert!(tree.exists() && claim_of(&f, BUILD_UIDS.0).exists());
    // Another build takes another id.
    f.cluster.set_faults(Faults::default());
    std::fs::remove_file(gate.path().join("fail")).unwrap();
    let other = planned(&backend, &bundle(&f), "uv.lock");
    backend
        .prepare(other.clone(), LogSink::discard())
        .await
        .expect("another build");
    let uids: Vec<i64> = rows_of(&f, RemoteKind::Build)
        .iter()
        .map(|r| r.uid)
        .collect();
    assert!(
        uids.contains(&i64::from(BUILD_UIDS.1)),
        "the second build ran as the next id: {uids:?}"
    );
    assert!(claim_of(&f, BUILD_UIDS.0).exists());
    assert!(!claim_of(&f, BUILD_UIDS.1).exists(), "its id is given back");
    // The pod goes: the housekeeping finishes the job.
    f.cluster.vanish(&left[0].name);
    backend.housekeeping().await.expect("housekeeping");
    assert!(!tree.exists());
    backend.remove(&other.key, None).await.expect("remove");
    assert_nothing_is_left(&f);
}

/// H1: `remove_space` removes nothing while a pod of the space is still
/// there, also one whose row an earlier stop closed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_spaces_directory_stays_while_a_pod_of_it_is_not_shown_gone() {
    let f = fixture!();
    let backend = kind(&f);
    backend
        .work()
        .set_waits(|w| w.gone = Duration::from_millis(600));
    let spec = f.harness.spec(&[]);
    let space = spec.space_id;
    let data = backend.prepare_space(space).await.unwrap();
    std::fs::write(data.join("kept"), b"x").unwrap();
    let instance = backend.start(spec).await.expect("start");
    wait_ready(&backend, &instance, READY).await;
    f.cluster.set_faults(Faults {
        linger_deleted: Some(Duration::from_secs(600)),
        ..Faults::default()
    });
    // The instance is stopped: its delete is accepted and its row
    // closed, and the cluster still has the pod.
    backend.stop(&instance, Duration::ZERO).await.expect("stop");
    assert!(
        f.records
            .rows()
            .iter()
            .all(|r| r.state == RemoteState::Closed)
    );
    assert_eq!(f.cluster.pods().len(), 1);
    let error = backend.remove_space(space).await.unwrap_err();
    assert!(error.message.contains("not shown gone"), "{error}");
    assert!(data.join("kept").exists(), "the data went under a pod");
    f.cluster.vanish(&pod_name(instance.instance_id.as_str()));
    backend.remove_space(space).await.expect("remove_space");
    assert!(!data.exists());
}

/// M1: what a build that was cut off left is found by the housekeeping,
/// with no call for its key: its pod, its tree, its logs' directories,
/// its project, its id and its note.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_housekeeping_puts_right_what_a_build_left_without_a_call_for_its_key() {
    let f = fixture!();
    let (backend, gate) = ranged(&f, |_| {});
    backend
        .work()
        .set_waits(|w| w.claim_settle = Duration::ZERO);
    std::fs::write(gate.path().join("hold"), b"").unwrap();
    let spec = planned(&backend, &bundle(&f), "uv.lock");
    let inside = gate.path().join("inside");
    tokio::select! {
        ended = backend.prepare(spec.clone(), LogSink::discard()) => {
            panic!("the build ended: {ended:?}");
        }
        () = until("the build's command", || inside.exists()) => {}
    }
    assert!(f.layout.environment(&spec.key).exists());
    assert!(claim_of(&f, BUILD_UIDS.0).exists() && note_of(&f, &spec.key).exists());
    backend.housekeeping().await.expect("housekeeping");
    assert!(!f.layout.environment(&spec.key).exists());
    assert_nothing_is_left(&f);
}

/// M1, C18: a Hub that stops between its claim of a build's id and the
/// note that names it leaves a claim no note names. The next Hub's
/// housekeeping gives the id back: not while the claim is as young as
/// one whose note is being written, and not while a pod runs as it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_claim_that_no_note_names_is_given_back_by_the_next_hub() {
    let f = fixture!();
    let (backend, gate) = ranged(&f, |_| {});
    backend.work().crash_at(Some(Crash::AfterUidClaimed));
    let spec = planned(&backend, &bundle(&f), "uv.lock");
    backend
        .prepare(spec.clone(), LogSink::discard())
        .await
        .unwrap_err();
    assert_eq!(
        std::fs::read_to_string(claim_of(&f, BUILD_UIDS.0)).unwrap(),
        spec.key
    );
    assert!(!note_of(&f, &spec.key).exists());
    drop(backend);
    // The next Hub. A young claim may be another Hub's whose note is not
    // written yet: it stays.
    let (backend, _gate2) = ranged(&f, |_| {});
    backend.housekeeping().await.expect("housekeeping");
    assert!(
        claim_of(&f, BUILD_UIDS.0).exists(),
        "a young claim was taken"
    );
    backend
        .work()
        .set_waits(|w| w.claim_settle = Duration::ZERO);
    backend.housekeeping().await.expect("housekeeping");
    assert!(
        !claim_of(&f, BUILD_UIDS.0).exists(),
        "the id is lost for good"
    );

    // What a Hub of an earlier version left when it stopped while it
    // wrote a claim: a claim that names nobody.
    std::fs::write(claim_of(&f, BUILD_UIDS.0), b"").unwrap();
    backend.housekeeping().await.expect("housekeeping");
    assert!(!claim_of(&f, BUILD_UIDS.0).exists());

    // A claim no note names whose pod the cluster still has stays. The
    // pod is a build's that was cut off, its note lost.
    drop(backend);
    let (backend, gate3) = ranged(&f, |_| {});
    backend.work().set_waits(|w| {
        w.claim_settle = Duration::ZERO;
        w.gone = Duration::from_millis(300);
    });
    std::fs::write(gate3.path().join("hold"), b"").unwrap();
    let inside = gate3.path().join("inside");
    let spec = planned(&backend, &bundle(&f), "pylock.toml");
    tokio::select! {
        ended = backend.prepare(spec.clone(), LogSink::discard()) => {
            panic!("the build ended: {ended:?}");
        }
        () = until("the build's command", || inside.exists()) => {}
    }
    let pods = f.cluster.pods();
    assert_eq!(pods.len(), 1);
    std::fs::remove_file(note_of(&f, &spec.key)).unwrap();
    f.cluster.set_faults(Faults {
        linger_deleted: Some(Duration::from_secs(600)),
        ..Faults::default()
    });
    backend.housekeeping().await.expect("housekeeping");
    assert!(
        claim_of(&f, BUILD_UIDS.0).exists(),
        "an id was given back while a pod ran as it"
    );
    f.cluster.vanish(&pods[0].name);
    backend.housekeeping().await.expect("housekeeping");
    assert!(!claim_of(&f, BUILD_UIDS.0).exists());
    drop(gate);
}

/// A member's word that it still holds, switched by the test.
struct Holding(Arc<std::sync::atomic::AtomicBool>);

impl openseat_exec::remote::records::Holders for Holding {
    fn is_gone<'a>(&'a self, _: &'a str) -> openseat_exec::backend::BoxFuture<'a, bool> {
        Box::pin(async { true })
    }
    fn holds(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// [6.1-G, M2] C71 (2): a former Hub that runs on beside its successor
/// (a pod deleted by force, its container still running) shares the
/// claims of user ids with it. Once its member no longer holds, its
/// housekeeping leaves the successor's fresh claim alone (one no note
/// names yet, old enough to be given back otherwise), and a build it
/// would start is refused as the start of a fenced member is. Holding
/// again, the same housekeeping gives the claim back: the fence is what
/// kept it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fenced_hub_changes_no_claim_of_its_successor() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let f = fixture!();
    let gate = tempfile::Builder::new()
        .prefix("osg")
        .tempdir_in("/tmp")
        .unwrap();
    let holds = Arc::new(AtomicBool::new(true));
    let backend = f.kind_ranged_held(
        builds(stand_in_uv(gate.path())),
        BUILD_UIDS,
        Arc::new(Holding(holds.clone())),
        |_| {},
    );
    backend
        .work()
        .set_waits(|w| w.claim_settle = Duration::ZERO);
    // The successor's claim, its note not written yet.
    let claim = claim_of(&f, BUILD_UIDS.0);
    std::fs::create_dir_all(claim.parent().unwrap()).unwrap();
    std::fs::write(&claim, b"the-successors-build").unwrap();

    holds.store(false, Ordering::SeqCst);
    backend.housekeeping().await.expect("housekeeping");
    assert!(
        claim.exists(),
        "a fenced Hub gave back its successor's claim"
    );
    let spec = planned(&backend, &bundle(&f), "uv.lock");
    let refused = backend
        .prepare(spec.clone(), LogSink::discard())
        .await
        .unwrap_err();
    assert_eq!(
        refused.code,
        ErrorCode::StorageDatabaseUnavailable,
        "{refused}"
    );
    assert!(refused.message.contains(FENCED), "{refused}");
    assert!(f.cluster.pods().is_empty());
    assert_eq!(
        std::fs::read_to_string(&claim).unwrap(),
        "the-successors-build"
    );
    assert!(!claim_of(&f, BUILD_UIDS.0 + 1).exists());

    holds.store(true, Ordering::SeqCst);
    backend.housekeeping().await.expect("housekeeping");
    assert!(!claim.exists(), "the control: a holding Hub gives it back");
}

/// Holders to which every other member is alive while the test says so.
struct OthersAlive(Arc<std::sync::atomic::AtomicBool>);

impl openseat_exec::remote::records::Holders for OthersAlive {
    fn is_gone<'a>(&'a self, _: &'a str) -> openseat_exec::backend::BoxFuture<'a, bool> {
        let alive = self.0.load(std::sync::atomic::Ordering::SeqCst);
        Box::pin(async move { !alive })
    }
    fn holds(&self) -> bool {
        true
    }
}

/// [6.3-A] A build of another live Hub process is not put right by this
/// Hub's housekeeping: two replicas share the notes of builds, and each
/// knows only its own calls. The cluster run saw a replica remove the
/// tree another had just built (`bin/uvicorn`: ENOENT at the instance's
/// start). While the note is younger than a build may last, its pod, its
/// tree, its id and its note stay, and the build ends as built. The
/// control: a note of another process older than that is put right.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn another_live_processs_build_is_left_alone_by_the_housekeeping() {
    let f = fixture!();
    let (builder, gate) = ranged(&f, |_| {});
    // Another replica: a member of its own, to which the builder's
    // member is alive.
    let alive = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let other = f.kind_ranged_held(
        builds(stand_in_uv(gate.path())),
        BUILD_UIDS,
        Arc::new(OthersAlive(alive.clone())),
        |cfg| cfg.member_id = "the-other-replica".to_owned(),
    );
    other.work().set_waits(|w| w.claim_settle = Duration::ZERO);
    std::fs::write(gate.path().join("hold"), b"").unwrap();
    let spec = planned(&builder, &bundle(&f), "uv.lock");
    let inside = gate.path().join("inside");
    let tree = f.layout.environment(&spec.key);
    let (built, ()) = tokio::join!(builder.prepare(spec.clone(), LogSink::discard()), async {
        until("the build's command", || inside.exists()).await;
        other.housekeeping().await.expect("housekeeping");
        assert!(tree.exists(), "another process removed the tree of a build");
        assert!(note_of(&f, &spec.key).exists());
        assert!(claim_of(&f, BUILD_UIDS.0).exists());
        std::fs::remove_file(gate.path().join("hold")).unwrap();
    });
    let built = built.expect("the build ends as built");
    assert!(built.path.join("pyvenv.cfg").is_file());
    other.housekeeping().await.expect("housekeeping");
    assert!(built.path.join("pyvenv.cfg").is_file());
    assert_nothing_is_left(&f);

    // The control: a build of another process that stopped (its member
    // gone) is put right at once, though its note is far younger than
    // the time any build may take.
    drop(builder);
    let (builder, gate2) = ranged(&f, |_| {});
    std::fs::write(gate2.path().join("hold"), b"").unwrap();
    let inside = gate2.path().join("inside");
    let spec = planned(&builder, &bundle(&f), "pylock.toml");
    tokio::select! {
        ended = builder.prepare(spec.clone(), LogSink::discard()) => {
            panic!("the build ended: {ended:?}");
        }
        () = until("the build's command", || inside.exists()) => {}
    }
    other.housekeeping().await.expect("housekeeping");
    assert!(
        f.layout.environment(&spec.key).exists() && note_of(&f, &spec.key).exists(),
        "a build of a live member was put right"
    );
    alive.store(false, std::sync::atomic::Ordering::SeqCst);
    other.housekeeping().await.expect("housekeeping");
    assert!(!f.layout.environment(&spec.key).exists());
    assert!(!note_of(&f, &spec.key).exists());
    drop(gate);
}

/// Starts a build of `spec` and leaves it cut off in its first command,
/// as a Hub process that stopped there: its pod, tree, id and note stay.
async fn cut_off(
    backend: &KubernetesBackend,
    spec: &openseat_exec::backend::EnvironmentSpec,
    inside: &Path,
) {
    tokio::select! {
        ended = backend.prepare(spec.clone(), LogSink::discard()) => {
            panic!("the build ended: {ended:?}");
        }
        () = until("the build's command", || inside.exists()) => {}
    }
}

/// [6.3-A] A Hub that restarted puts right at once what its earlier
/// process's build left: that process's member is gone, so its note is
/// of a call that ended, though it is far younger than a build may
/// last and names another process. The next call for the key builds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restarted_hub_puts_right_its_earlier_processs_build_at_once() {
    let f = fixture!();
    let (earlier, gate) = ranged(&f, |_| {});
    std::fs::write(gate.path().join("hold"), b"").unwrap();
    let inside = gate.path().join("inside");
    let spec = planned(&earlier, &bundle(&f), "uv.lock");
    cut_off(&earlier, &spec, &inside).await;
    drop(earlier);
    assert!(note_of(&f, &spec.key).exists());
    // The restarted Hub: a process of its own, a member of its own, to
    // which the earlier member is gone.
    let restarted = f.kind_ranged(builds(stand_in_uv(gate.path())), BUILD_UIDS, |cfg| {
        cfg.member_id = "the-restarted-member".to_owned();
    });
    std::fs::remove_file(gate.path().join("hold")).unwrap();
    let built = tokio::time::timeout(
        Duration::from_secs(60),
        restarted.prepare(spec.clone(), LogSink::discard()),
    )
    .await
    .expect("the build ended")
    .expect("the earlier process's build was put right and the environment built");
    assert!(built.path.join("pyvenv.cfg").is_file());
    restarted.remove(&spec.key, None).await.expect("remove");
    assert_nothing_is_left(&f);
}

/// [6.3-A] A note of an earlier release (no process, no member, no
/// time) is put right at once, though it is far younger than a build may
/// last: nothing in it says whose call it is. (The earlier member is
/// gone here only so that the rows of its pods can be taken; the note
/// no longer names it.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_note_of_an_earlier_release_is_put_right_at_once() {
    let f = fixture!();
    let (earlier, gate) = ranged(&f, |_| {});
    std::fs::write(gate.path().join("hold"), b"").unwrap();
    let inside = gate.path().join("inside");
    let spec = planned(&earlier, &bundle(&f), "uv.lock");
    cut_off(&earlier, &spec, &inside).await;
    drop(earlier);
    let path = note_of(&f, &spec.key);
    let mut note: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let fields = note.as_object_mut().unwrap();
    for name in ["process", "member", "written_at"] {
        assert!(fields.remove(name).is_some(), "the note has no {name}");
    }
    std::fs::write(&path, serde_json::to_vec(&note).unwrap()).unwrap();
    let other = f.kind_ranged_held(
        builds(stand_in_uv(gate.path())),
        BUILD_UIDS,
        Arc::new(OthersAlive(Arc::new(std::sync::atomic::AtomicBool::new(
            false,
        )))),
        |cfg| cfg.member_id = "the-other-replica".to_owned(),
    );
    other.work().set_waits(|w| w.claim_settle = Duration::ZERO);
    other.housekeeping().await.expect("housekeeping");
    assert!(!f.layout.environment(&spec.key).exists());
    assert_nothing_is_left(&f);
    drop(gate);
}

/// [6.3-A] A build of another live process that has written its record
/// and not yet removed its leftovers: a call for the key finds the
/// environment there, and neither it nor the housekeeping touches the
/// other process's note.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_recorded_build_of_another_live_process_is_used_and_left_alone() {
    let f = fixture!();
    let (builder, gate) = ranged(&f, |_| {});
    let spec = planned(&builder, &bundle(&f), "uv.lock");
    let built = builder
        .prepare(spec.clone(), LogSink::discard())
        .await
        .expect("built");
    // As between its record and the removal of its leftovers.
    let note = serde_json::json!({
        "key": spec.key,
        "build": "the-other-build",
        "uid": BUILD_UIDS.1,
        "space": spec.space_id,
        "pods": [],
        "process": "0123456789abcdef",
        "member": "the-builders-member",
        "written_at": 1,
    });
    let path = note_of(&f, &spec.key);
    std::fs::write(&path, serde_json::to_vec(&note).unwrap()).unwrap();
    let other = f.kind_ranged_held(
        builds(stand_in_uv(gate.path())),
        BUILD_UIDS,
        Arc::new(OthersAlive(Arc::new(std::sync::atomic::AtomicBool::new(
            true,
        )))),
        |cfg| cfg.member_id = "the-other-replica".to_owned(),
    );
    let found = other
        .prepare(spec.clone(), LogSink::discard())
        .await
        .expect("the environment is there");
    assert!(found.reused && found.path == built.path, "{found:?}");
    other.housekeeping().await.expect("housekeeping");
    assert!(path.exists(), "another live process's note was put right");
    assert!(built.path.join("pyvenv.cfg").is_file());
    std::fs::remove_file(&path).unwrap();
    other.remove(&spec.key, None).await.expect("remove");
    assert_nothing_is_left(&f);
}

/// [6.3-A] A writer that stands still (a process not scheduled, a volume
/// that stalls) past another process's limit for its note is put right
/// by that process: its tree removed and its id given back. Once it goes
/// on, it records nothing: the note is no longer its own, as it finds
/// under the claims' lock where the take-over was made.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_writer_whose_note_was_put_right_while_it_stood_still_records_nothing() {
    let f = fixture!();
    let (builder, gate) = ranged(&f, |_| {});
    let other = f.kind_ranged_held(
        builds(stand_in_uv(gate.path())),
        BUILD_UIDS,
        Arc::new(OthersAlive(Arc::new(std::sync::atomic::AtomicBool::new(
            true,
        )))),
        |cfg| cfg.member_id = "the-other-replica".to_owned(),
    );
    other.work().set_waits(|w| {
        w.claim_settle = Duration::ZERO;
        w.other_note_life = Some(Duration::ZERO);
    });
    let pause: openseat_exec::kubernetes::tasks::Pause = Arc::new((
        tokio::sync::Semaphore::new(0),
        tokio::sync::Semaphore::new(0),
    ));
    builder
        .work()
        .pause_at(PausePoint::BeforeRecord, pause.clone());
    let spec = planned(&builder, &bundle(&f), "uv.lock");
    let tree = f.layout.environment(&spec.key);
    let record = kept(&f).join(format!("{}.json", spec.key));
    let (built, ()) = tokio::join!(builder.prepare(spec.clone(), LogSink::discard()), async {
        pause.0.acquire().await.unwrap().forget();
        other.housekeeping().await.expect("housekeeping");
        assert!(!tree.exists(), "the stood-still build was not put right");
        assert!(!note_of(&f, &spec.key).exists());
        pause.1.add_permits(1);
    });
    let error = built.expect_err("a build whose note was put right recorded its tree");
    assert_eq!(error.code, ErrorCode::DeployInProgress, "{error}");
    assert!(!record.exists(), "a record of a tree that is gone");
    assert!(!tree.exists());
    assert_nothing_is_left(&f);
}

/// [6.3-A] A writer whose note another process took over writes nothing
/// more into the tree: not its launch scripts, which it writes under the
/// claims' lock only while the note is its own. The tree stays as the
/// other process found it (here it cannot remove it yet: the pod of the
/// writer's member, alive to it, still holds its row) until that process
/// puts it right.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_writer_whose_note_was_taken_over_writes_no_launch_script() {
    let f = fixture!();
    let (builder, gate) = ranged(&f, |settings| {
        settings.python_scripts = vec![("launch.py".to_owned(), "print()\n".to_owned())];
    });
    let alive = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let other = f.kind_ranged_held(
        builds(stand_in_uv(gate.path())),
        BUILD_UIDS,
        Arc::new(OthersAlive(alive.clone())),
        |cfg| cfg.member_id = "the-other-replica".to_owned(),
    );
    other.work().set_waits(|w| {
        w.claim_settle = Duration::ZERO;
        w.other_note_life = Some(Duration::ZERO);
        w.gone = Duration::from_millis(600);
    });
    let pause: openseat_exec::kubernetes::tasks::Pause = Arc::new((
        tokio::sync::Semaphore::new(0),
        tokio::sync::Semaphore::new(0),
    ));
    builder
        .work()
        .pause_at(PausePoint::BeforeScripts, pause.clone());
    let spec = planned(&builder, &bundle(&f), "uv.lock");
    let tree = f.layout.environment(&spec.key);
    let scripts = tree.join(openseat_exec::env::SCRIPT_DIR);
    let (built, ()) = tokio::join!(builder.prepare(spec.clone(), LogSink::discard()), async {
        pause.0.acquire().await.unwrap().forget();
        other.housekeeping().await.expect("housekeeping");
        assert!(tree.exists(), "the control: the tree is not removed yet");
        pause.1.add_permits(1);
    });
    let error = built.expect_err("a build whose note was taken over ended as built");
    assert_eq!(error.code, ErrorCode::DeployInProgress, "{error}");
    assert!(
        !scripts.exists(),
        "the launch scripts were written into a tree another process took over"
    );
    assert!(!kept(&f).join(format!("{}.json", spec.key)).exists());
    // The other process puts it right once the writer's member is gone.
    alive.store(false, std::sync::atomic::Ordering::SeqCst);
    other.housekeeping().await.expect("housekeeping");
    assert!(!tree.exists());
    assert_nothing_is_left(&f);
}

/// [6.3-A] The claims' lock held by another process when a finished build
/// writes its record: the record waits for the lock (within the build's
/// own time) rather than the build being discarded.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_record_waits_for_a_busy_claims_lock() {
    let f = fixture!();
    let (builder, _gate) = ranged(&f, |_| {});
    let pause: openseat_exec::kubernetes::tasks::Pause = Arc::new((
        tokio::sync::Semaphore::new(0),
        tokio::sync::Semaphore::new(0),
    ));
    builder
        .work()
        .pause_at(PausePoint::BeforeRecord, pause.clone());
    let spec = planned(&builder, &bundle(&f), "uv.lock");
    let (built, ()) = tokio::join!(builder.prepare(spec.clone(), LogSink::discard()), async {
        pause.0.acquire().await.unwrap().forget();
        builder
            .work()
            .claims_handle()
            .expect("the claims are made")
            .lock_wait(Duration::from_millis(200));
        // Another process holds the lock for longer than a give waits.
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(kept(&f).join("claims.lock"))
            .unwrap();
        rustix::fs::flock(&lock, rustix::fs::FlockOperation::LockExclusive).unwrap();
        pause.1.add_permits(1);
        tokio::time::sleep(Duration::from_millis(1500)).await;
        drop(lock);
    });
    let built = built.expect("the build waited for the lock and ended as built");
    assert!(built.path.join("pyvenv.cfg").is_file());
    assert!(kept(&f).join(format!("{}.json", spec.key)).exists());
    builder.remove(&spec.key, None).await.expect("remove");
    assert_nothing_is_left(&f);
}

/// [6.3-A] A build under way writes its note again while it waits: the
/// note is a lease, renewed, and another process whose limit is shorter
/// than the wait leaves it alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_build_under_way_renews_its_note() {
    let f = fixture!();
    let (builder, gate) = ranged(&f, |_| {});
    builder
        .work()
        .set_waits(|w| w.note_refresh = Duration::from_millis(100));
    let other = f.kind_ranged_held(
        builds(stand_in_uv(gate.path())),
        BUILD_UIDS,
        Arc::new(OthersAlive(Arc::new(std::sync::atomic::AtomicBool::new(
            true,
        )))),
        |cfg| cfg.member_id = "the-other-replica".to_owned(),
    );
    other.work().set_waits(|w| {
        w.claim_settle = Duration::ZERO;
        w.other_note_life = Some(Duration::from_secs(1));
    });
    std::fs::write(gate.path().join("hold"), b"").unwrap();
    let inside = gate.path().join("inside");
    let spec = planned(&builder, &bundle(&f), "uv.lock");
    let tree = f.layout.environment(&spec.key);
    let written_at = |f: &Fixture| -> i64 {
        let note: serde_json::Value =
            serde_json::from_slice(&std::fs::read(note_of(f, &spec.key)).unwrap()).unwrap();
        note["written_at"].as_i64().unwrap()
    };
    let (built, ()) = tokio::join!(builder.prepare(spec.clone(), LogSink::discard()), async {
        until("the build's command", || inside.exists()).await;
        let first = written_at(&f);
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(written_at(&f) > first, "the note was not written again");
        other.housekeeping().await.expect("housekeeping");
        assert!(tree.exists(), "a renewed note was put right");
        std::fs::remove_file(gate.path().join("hold")).unwrap();
    });
    let built = built.expect("the build ends as built");
    assert!(built.path.join("pyvenv.cfg").is_file());
    builder.remove(&spec.key, None).await.expect("remove");
    assert_nothing_is_left(&f);
}

/// [6.3-A, C71 (2)] An emptying of another live Hub process holds its
/// build id as a check does: this Hub's housekeeping leaves its claim
/// alone, also before its maintenance pod is made and between two tries
/// (no pod runs as the id), until the claim is as old as a check pod may
/// become. A claim of the earlier form, without a process, is collected
/// once it is past the settling time, as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn another_processs_emptying_keeps_its_build_id() {
    let f = fixture!();
    let gate = tempfile::Builder::new()
        .prefix("osg")
        .tempdir_in("/tmp")
        .unwrap();
    let backend = f.kind_ranged(builds(stand_in_uv(gate.path())), BUILD_UIDS, |_| {});
    backend
        .work()
        .set_waits(|w| w.claim_settle = Duration::ZERO);
    let other = claim_of(&f, BUILD_UIDS.0);
    let earlier = claim_of(&f, BUILD_UIDS.0 + 1);
    std::fs::create_dir_all(other.parent().unwrap()).unwrap();
    std::fs::write(&other, b"emptying:0123456789abcdef:data/apps/x").unwrap();
    std::fs::write(&earlier, b"emptying data/apps/y").unwrap();
    backend.housekeeping().await.expect("housekeeping");
    assert!(other.exists(), "another process's emptying lost its id");
    assert!(!earlier.exists(), "the earlier form is collected as before");
    backend.work().set_waits(|w| w.check_life = Duration::ZERO);
    backend.housekeeping().await.expect("housekeeping");
    assert!(
        !other.exists(),
        "the control: once it is old, it is collected"
    );
}

/// C18: every id of `build_uids` held is a build that waits its turn,
/// answered as busy; an id is another build's as soon as it was given
/// back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_range_of_build_ids_that_is_used_up_refuses_the_next_build() {
    let f = fixture!();
    let gate = tempfile::Builder::new()
        .prefix("osg")
        .tempdir_in("/tmp")
        .unwrap();
    let mut settings = builds(stand_in_uv(gate.path()));
    settings.max_concurrent = 2;
    let backend = f.kind_ranged(settings, (170_000, 170_000), |_| {});
    std::fs::write(gate.path().join("hold"), b"").unwrap();
    let inside = gate.path().join("inside");
    let first = planned(&backend, &bundle(&f), "uv.lock");
    let second = planned(&backend, &bundle(&f), "pylock.toml");
    let running = backend.prepare(first.clone(), LogSink::discard());
    tokio::pin!(running);
    tokio::select! {
        ended = &mut running => panic!("the build ended: {ended:?}"),
        () = until("the build's command", || inside.exists()) => {}
    }
    let refused = tokio::select! {
        ended = &mut running => panic!("the build ended: {ended:?}"),
        refused = backend.prepare(second.clone(), LogSink::discard()) => refused.unwrap_err(),
    };
    assert!(refused.message.contains("build_uids"), "{refused}");
    assert!(!f.layout.environment(&second.key).exists());
    std::fs::remove_file(gate.path().join("hold")).unwrap();
    running.await.expect("the first build");
    backend
        .prepare(second.clone(), LogSink::discard())
        .await
        .expect("the second build, with the id the first gave back");
    for key in [&first.key, &second.key] {
        backend.remove(key, None).await.expect("remove");
    }
    assert_nothing_is_left(&f);
}

/// A room for pods that counts what it is asked for (C37).
#[derive(Default)]
struct Room {
    most: usize,
    held: Arc<AtomicUsize>,
    memory: Arc<AtomicU64>,
}

struct Taken(Arc<AtomicUsize>, Arc<AtomicU64>, u64);

impl Drop for Taken {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
        self.1.fetch_sub(self.2, Ordering::SeqCst);
    }
}

impl PodRoom for Room {
    fn take(&self, backend: &str, memory: u64) -> Option<Box<dyn Send + Sync>> {
        assert_eq!(backend, fixture::BACKEND);
        if self.held.load(Ordering::SeqCst) >= self.most {
            return None;
        }
        Some(self.count(backend, memory))
    }

    fn count(&self, _backend: &str, memory: u64) -> Box<dyn Send + Sync> {
        self.held.fetch_add(1, Ordering::SeqCst);
        self.memory.fetch_add(memory, Ordering::SeqCst);
        Box::new(Taken(self.held.clone(), self.memory.clone(), memory))
    }
}

/// M2 (C25, C37): a build's pod and a maintenance pod count in the
/// backend's `max_instances` and `max_memory`, where its instances and
/// runs are counted. A build is one pod of its size for as long as one
/// of its pods may exist; a backend with no room refuses the next build
/// and a maintenance pod as `node.at_capacity`, and the room is back
/// when the pods are gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_builds_pod_and_a_maintenance_pod_count_in_the_backends_limits() {
    let f = fixture!();
    let gate = tempfile::Builder::new()
        .prefix("osg")
        .tempdir_in("/tmp")
        .unwrap();
    let mut settings = builds(stand_in_uv(gate.path()));
    settings.max_concurrent = 2;
    let backend = f.kind_built(settings, |_| {});
    let room = Room {
        most: 1,
        ..Room::default()
    };
    let (held, memory) = (room.held.clone(), room.memory.clone());
    backend.work().rooms().set(Arc::new(room));
    std::fs::write(gate.path().join("hold"), b"").unwrap();
    let inside = gate.path().join("inside");
    let first = planned(&backend, &bundle(&f), "uv.lock");
    let second = planned(&backend, &bundle(&f), "pylock.toml");
    let running = backend.prepare(first.clone(), LogSink::discard());
    tokio::pin!(running);
    tokio::select! {
        ended = &mut running => panic!("the build ended: {ended:?}"),
        () = until("the build's command", || inside.exists()) => {}
    }
    // One build: one pod at a time, of a build's default size.
    assert_eq!(held.load(Ordering::SeqCst), 1);
    assert_eq!(memory.load(Ordering::SeqCst), 2 << 30);
    let refused = tokio::select! {
        ended = &mut running => panic!("the build ended: {ended:?}"),
        refused = backend.prepare(second.clone(), LogSink::discard()) => refused.unwrap_err(),
    };
    assert_eq!(refused.code, ErrorCode::NodeAtCapacity, "{refused}");
    // A maintenance pod is one more, and has no room either.
    let space = SpaceId::new();
    let data = backend.prepare_space(space).await.unwrap();
    std::fs::write(data.join("f"), b"x").unwrap();
    backend.work().deny_removal_until_empty(&data);
    let refused = tokio::select! {
        ended = &mut running => panic!("the build ended: {ended:?}"),
        refused = backend.remove_space(space) => refused.unwrap_err(),
    };
    assert_eq!(refused.code, ErrorCode::NodeAtCapacity, "{refused}");
    assert!(data.exists());
    std::fs::remove_file(gate.path().join("hold")).unwrap();
    running.await.expect("the first build");
    assert_eq!(held.load(Ordering::SeqCst), 0, "the build's room is back");
    assert_eq!(memory.load(Ordering::SeqCst), 0);
    backend.remove_space(space).await.expect("remove_space");
    assert_eq!(rows_of(&f, RemoteKind::Maintenance).len(), 1);
    assert_eq!(held.load(Ordering::SeqCst), 0, "the pod's room is back");
    backend.remove(&first.key, None).await.expect("remove");
    assert_nothing_is_left(&f);
}

/// M3 (C40): at most one maintenance pod of a space at once, also when
/// two builds of the space fail at the same moment and each leaves a
/// tree only a maintenance pod can empty.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_failing_builds_of_one_space_never_run_two_maintenance_pods() {
    let f = fixture!();
    let gate = tempfile::Builder::new()
        .prefix("osg")
        .tempdir_in("/tmp")
        .unwrap();
    let mut settings = builds(stand_in_uv(gate.path()));
    settings.max_concurrent = 2;
    let backend = f.kind_built(settings, |_| {});
    std::fs::write(gate.path().join("hold"), b"").unwrap();
    std::fs::write(gate.path().join("fail"), b"").unwrap();
    let space = SpaceId::new();
    let mut first = planned(&backend, &bundle(&f), "uv.lock");
    let mut second = planned(&backend, &bundle(&f), "pylock.toml");
    first.space_id = space;
    second.space_id = space;
    let trees = [
        f.layout.environment(&first.key),
        f.layout.environment(&second.key),
    ];
    // The most maintenance pods of the space the cluster had at once.
    let most = Arc::new(AtomicUsize::new(0));
    let watch = {
        let (records, most) = (f.records.clone(), most.clone());
        tokio::spawn(async move {
            loop {
                let now = records
                    .rows()
                    .iter()
                    .filter(|r| {
                        r.kind == RemoteKind::Maintenance
                            && r.space_id == space
                            && r.state != RemoteState::Closed
                    })
                    .count();
                most.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
    };
    let both = async {
        tokio::join!(
            backend.prepare(first.clone(), LogSink::discard()),
            backend.prepare(second.clone(), LogSink::discard()),
        )
    };
    tokio::pin!(both);
    tokio::select! {
        _ = &mut both => panic!("the builds ended"),
        () = until("both builds' commands", || {
            trees.iter().all(|t| t.join("lib/site/mod.py").exists())
        }) => {}
    }
    for tree in &trees {
        backend.work().deny_removal_until_empty(tree);
    }
    std::fs::remove_file(gate.path().join("hold")).unwrap();
    let (one, two) = both.await;
    assert_eq!(one.unwrap_err().code, ErrorCode::RestorePackageBuildFailed);
    assert_eq!(two.unwrap_err().code, ErrorCode::RestorePackageBuildFailed);
    watch.abort();
    assert_eq!(rows_of(&f, RemoteKind::Maintenance).len(), 2);
    assert_eq!(
        most.load(Ordering::SeqCst),
        1,
        "two maintenance pods of one space ran at once"
    );
    assert!(trees.iter().all(|t| !t.exists()));
    assert_nothing_is_left(&f);
}

/// M3: `remove_space` beside a running build of the space ends no pod
/// of work under way. The build is told to end itself, discards what it
/// made under its own locks, and `remove_space` goes on when it has.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn removing_a_space_ends_its_running_build_in_order() {
    let f = fixture!();
    let (backend, gate, bundle) = with_stand_in(&f);
    std::fs::write(gate.path().join("hold"), b"").unwrap();
    let space = SpaceId::new();
    let data = backend.prepare_space(space).await.unwrap();
    let mut spec = planned(&backend, &bundle, "uv.lock");
    spec.space_id = space;
    let inside = gate.path().join("inside");
    let build = backend.prepare(spec.clone(), LogSink::discard());
    tokio::pin!(build);
    tokio::select! {
        ended = &mut build => panic!("the build ended: {ended:?}"),
        () = until("the build's command", || inside.exists()) => {}
    }
    let (built, removed) = tokio::join!(&mut build, backend.remove_space(space));
    let error = built.unwrap_err();
    assert_eq!(error.code, ErrorCode::DeployCancelled, "{error}");
    removed.expect("remove_space");
    assert!(!data.exists());
    assert!(!f.layout.environment(&spec.key).exists());
    assert_nothing_is_left(&f);
    // A build for the space after its removal runs as any other.
    std::fs::remove_file(gate.path().join("hold")).unwrap();
    backend
        .prepare(spec.clone(), LogSink::discard())
        .await
        .expect("a later build");
    backend.remove(&spec.key, None).await.expect("remove");
}

/// C30, M4: an agent that takes the request and never answers. The Hub
/// waits for it within the finishing's time, ends the build's pod, shows
/// it gone, and only then has a maintenance pod finish the tree, whose
/// row takes the result.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_silent_agent_is_waited_for_and_replaced_after_its_pod_is_gone() {
    let f = fixture!();
    let gate = tempfile::Builder::new()
        .prefix("osg")
        .tempdir_in("/tmp")
        .unwrap();
    let backend = f.kind_built(builds(stand_in_uv(gate.path())), |cfg| {
        cfg.stop_extra = Duration::from_secs(1);
    });
    backend
        .work()
        .set_waits(|w| w.finish = Duration::from_secs(2));
    let cluster = f.cluster.clone();
    backend
        .work()
        .before_finish(Some(Arc::new(move |pod, _tree| {
            // Stopped, not ended: it takes the request and says nothing.
            cluster.pause_agent(&pod_name(pod.as_str()));
        })));
    let spec = planned(&backend, &bundle(&f), "pylock.toml");
    let built = backend
        .prepare(spec.clone(), LogSink::discard())
        .await
        .expect("prepare");
    assert_finished_by_maintenance(&f);
    assert!(!built.path.join(".openseat-build").exists());
    assert_eq!(mode_of(&built.path.join("lib/site/mod.py")), 0o550);
    assert_nothing_is_left(&f);
}

/// M4: the finishing is inside the build's time. With a silent agent and
/// no time left for a maintenance pod, the build ends as timed out
/// within `builds.timeout` and the finishing's allowance, and not after
/// the ten minutes an agent has by itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_finishing_that_takes_too_long_ends_the_build_within_its_time() {
    let f = fixture!();
    let gate = tempfile::Builder::new()
        .prefix("osg")
        .tempdir_in("/tmp")
        .unwrap();
    let mut settings = builds(stand_in_uv(gate.path()));
    settings.timeout = Duration::from_secs(6);
    // The agent's stop is waited for longer than the build has left.
    let backend = f.kind_built(settings, |_| {});
    backend
        .work()
        .set_waits(|w| w.finish_allowance = Duration::ZERO);
    let cluster = f.cluster.clone();
    backend
        .work()
        .before_finish(Some(Arc::new(move |pod, _tree| {
            cluster.pause_agent(&pod_name(pod.as_str()));
        })));
    let spec = planned(&backend, &bundle(&f), "pylock.toml");
    let began = std::time::Instant::now();
    let error = backend
        .prepare(spec.clone(), LogSink::discard())
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::RestoreTimeout, "{error}");
    assert!(error.message.contains("not finished"), "{error}");
    assert!(
        began.elapsed() < Duration::from_secs(60),
        "the finishing was waited for beyond the build's time: {:?}",
        began.elapsed()
    );
    assert_eq!(backend.platform_changed(&spec.key), None);
    assert!(!f.layout.environment(&spec.key).exists());
    assert_nothing_is_left(&f);
}

/// C30: the Hub's own reading of the tree decides. An agent that
/// answers `finished` and leaves what the tree rules refuse, or a tree
/// that is not what the agent counted, fails the build; nothing is
/// recorded and the tree is removed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_hubs_own_reading_of_a_finished_tree_decides() {
    let f = fixture!();
    let (backend, _gate, bundle) = with_stand_in(&f);
    // What the tree rules refuse, there after the agent said `finished`.
    backend
        .work()
        .after_agent_finished(Some(Arc::new(|_pod, tree: &Path| {
            let file = tree.join("lib/site/mod.py");
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o4555)).unwrap();
        })));
    let spec = planned(&backend, &bundle, "uv.lock");
    let error = backend
        .prepare(spec.clone(), LogSink::discard())
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::RestorePackageBuildFailed, "{error}");
    assert!(error.message.contains("refused"), "{error}");
    assert_eq!(backend.platform_changed(&spec.key), None);
    assert!(
        rows_of(&f, RemoteKind::Build)
            .iter()
            .all(|r| r.finish.is_none())
    );
    assert_nothing_is_left(&f);

    // A tree that holds more than the agent counted.
    backend
        .work()
        .after_agent_finished(Some(Arc::new(|_pod, tree: &Path| {
            std::fs::write(tree.join("lib/site/added-later"), b"more").unwrap();
        })));
    let error = backend
        .prepare(spec.clone(), LogSink::discard())
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::BackendRuntimeRefused, "{error}");
    assert!(error.message.contains("changed after"), "{error}");
    assert_eq!(backend.platform_changed(&spec.key), None);
    assert!(!f.layout.environment(&spec.key).exists());
    assert!(
        rows_of(&f, RemoteKind::Build)
            .iter()
            .all(|r| r.finish.is_none())
    );
    assert_nothing_is_left(&f);
}

/// L1 (C30): a row that does not take the finishing's result (it holds
/// one, is closed, or is another holder's) fails the build: an
/// environment whose result is not in the database is not finished.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_result_the_row_does_not_take_fails_the_build() {
    let f = fixture!();
    let (backend, _gate, bundle) = with_stand_in(&f);
    let records = f.records.clone();
    let written = Arc::new(Mutex::new(None));
    let seen = written.clone();
    backend
        .work()
        .after_agent_finished(Some(Arc::new(move |pod, _tree: &Path| {
            let mut row = records
                .rows()
                .into_iter()
                .find(|r| &r.id == pod)
                .expect("the pod's row");
            row.finish = Some("another's".to_owned());
            records.put(row);
            *seen.lock().unwrap() = Some(pod.clone());
        })));
    let spec = planned(&backend, &bundle, "uv.lock");
    let error = backend
        .prepare(spec.clone(), LogSink::discard())
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::BackendRuntimeUnavailable, "{error}");
    assert!(error.message.contains("not taken as finished"), "{error}");
    assert_eq!(backend.platform_changed(&spec.key), None, "it is recorded");
    assert!(!f.layout.environment(&spec.key).exists());
    let pod = written.lock().unwrap().clone().expect("the hook ran");
    let row = f.records.rows().into_iter().find(|r| r.id == pod).unwrap();
    assert_eq!(row.finish.as_deref(), Some("another's"));
    assert_nothing_is_left(&f);
}

/// L7 (C55): a directory the node made for a maintenance pod is removed
/// when the pod's start fails as `backend.volume_mismatch`, as it is for
/// an instance's pod.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_directory_the_node_made_for_a_maintenance_pod_is_removed() {
    let f = fixture!();
    let backend = kind(&f);
    let space = SpaceId::new();
    let data = backend.prepare_space(space).await.unwrap();
    std::fs::write(data.join("written-by-the-pod"), b"x").unwrap();
    // As the node leaves it: not the Hub's (here by its group).
    let group = std::fs::metadata(f.layout.data_dir()).unwrap().gid();
    if !give_to_another_group(
        "a_directory_the_node_made_for_a_maintenance_pod_is_removed",
        &data,
        group,
    ) {
        return;
    }
    backend.work().deny_removal_until_empty(&data);
    backend.work().expect_host_mounts(true);
    // The pod's start fails as a mismatch of the volume; the directory,
    // which is not the Hub's, is removed with what the pod wrote, and
    // with it nothing is left for a maintenance pod to empty.
    backend.remove_space(space).await.expect("remove_space");
    let rows = rows_of(&f, RemoteKind::Maintenance);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].reason.as_deref(), Some("backend.volume_mismatch"));
    assert!(f.cluster.pods().is_empty(), "the pod is deleted");
    assert!(!data.exists(), "the directory the node made is removed");
    assert!(backend.work().strays_left().is_empty());
}

/// C37: the room of a maintenance pod that was deleted and is not shown
/// gone (a pod in its grace) is kept, and is given back by the
/// housekeeping once a look shows the pod gone, though its row is closed
/// by then and no call for its space comes again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_room_of_a_maintenance_pod_is_given_back_once_it_is_shown_gone() {
    let f = fixture!();
    let backend = kind(&f);
    backend
        .work()
        .set_waits(|w| w.gone = Duration::from_millis(300));
    let room = Room {
        most: 2,
        ..Room::default()
    };
    let held = room.held.clone();
    backend.work().rooms().set(Arc::new(room));
    let space = SpaceId::new();
    let data = backend.prepare_space(space).await.unwrap();
    std::fs::write(data.join("f"), b"x").unwrap();
    backend.work().deny_removal_until_empty(&data);
    // The cluster accepts a delete and keeps the pod.
    f.cluster.set_faults(Faults {
        linger_deleted: Some(Duration::from_secs(600)),
        ..Faults::default()
    });
    let _ = backend.remove_space(space).await;
    let left = f.cluster.pods();
    assert_eq!(left.len(), 1, "the cluster still has the pod");
    let rows = rows_of(&f, RemoteKind::Maintenance);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, RemoteState::Closed);
    assert_eq!(held.load(Ordering::SeqCst), 1, "a pod that is there counts");
    // While it is there, and while the cluster does not say, it counts.
    backend.housekeeping().await.expect("housekeeping");
    assert_eq!(held.load(Ordering::SeqCst), 1);
    f.cluster.set_faults(Faults {
        unavailable: true,
        ..Faults::default()
    });
    f.cluster.vanish(&left[0].name);
    backend.housekeeping().await.ok();
    assert_eq!(
        held.load(Ordering::SeqCst),
        1,
        "no answer shows nothing gone"
    );
    f.cluster.set_faults(Faults::default());
    backend.housekeeping().await.expect("housekeeping");
    assert_eq!(
        held.load(Ordering::SeqCst),
        0,
        "the room of a pod that is gone"
    );
}

/// C37: a build's room is not kept for what the build left once its
/// pods are shown gone: a tree that cannot be removed yet holds no room
/// on the backend, and is removed by the housekeeping later.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tree_that_cannot_be_removed_yet_keeps_no_room() {
    let f = fixture!();
    let (backend, gate) = ranged(&f, |_| {});
    backend
        .work()
        .set_waits(|w| w.claim_settle = Duration::ZERO);
    let room = Room {
        most: 1,
        ..Room::default()
    };
    let held = room.held.clone();
    backend.work().rooms().set(Arc::new(room));
    std::fs::write(gate.path().join("fail"), b"").unwrap();
    std::fs::write(gate.path().join("hold"), b"").unwrap();
    let inside = gate.path().join("inside");
    let spec = planned(&backend, &bundle(&f), "pylock.toml");
    let tree = f.layout.environment(&spec.key);
    let build = backend.prepare(spec.clone(), LogSink::discard());
    tokio::pin!(build);
    tokio::select! {
        ended = &mut build => panic!("the build ended: {ended:?}"),
        () = until("the build's command", || inside.exists()) => {}
    }
    assert_eq!(held.load(Ordering::SeqCst), 1);
    // The Hub may not remove the tree, and no maintenance pod is made.
    backend.work().deny_removal_until_empty(&tree);
    f.cluster.set_faults(Faults {
        refuse_creates: Some("refused by the test".to_owned()),
        ..Faults::default()
    });
    std::fs::remove_file(gate.path().join("hold")).unwrap();
    let error = build.await.unwrap_err();
    assert_eq!(error.code, ErrorCode::RestorePackageBuildFailed, "{error}");
    assert!(tree.exists() && note_of(&f, &spec.key).exists());
    assert!(f.cluster.pods().is_empty());
    assert_eq!(held.load(Ordering::SeqCst), 0, "no pod is there");
    f.cluster.set_faults(Faults::default());
    backend.housekeeping().await.expect("housekeeping");
    assert!(!tree.exists());
    assert_eq!(held.load(Ordering::SeqCst), 0);
    assert_nothing_is_left(&f);
}

/// C18: a tree is not removed while the maintenance pod that emptied it
/// is not shown gone. `remove_space` answers the error, with the
/// directory still there, and removes it once the pod is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_directory_stays_while_the_maintenance_pod_that_emptied_it_is_not_shown_gone() {
    let f = fixture!();
    let backend = kind(&f);
    backend
        .work()
        .set_waits(|w| w.gone = Duration::from_millis(300));
    let space = SpaceId::new();
    let data = backend.prepare_space(space).await.unwrap();
    std::fs::write(data.join("f"), b"x").unwrap();
    backend.work().deny_removal_until_empty(&data);
    f.cluster.set_faults(Faults {
        linger_deleted: Some(Duration::from_secs(600)),
        ..Faults::default()
    });
    let error = backend.remove_space(space).await.unwrap_err();
    assert!(
        error.message.contains("not shown gone") || error.message.contains("still has it"),
        "{error}"
    );
    let left = f.cluster.pods();
    assert_eq!(left.len(), 1, "the cluster still has the pod");
    assert!(data.exists(), "the directory went under a pod that has it");
    f.cluster.vanish(&left[0].name);
    f.cluster.set_faults(Faults::default());
    backend.remove_space(space).await.expect("remove_space");
    assert!(!data.parent().unwrap().exists());
}
