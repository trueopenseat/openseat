//! Files and environments of the `kubernetes` kind (stage 6, piece
//! 6.1-D3) over the tests' cluster, whose pods are an agent and a
//! launcher as processes of this host: a space's directories and their
//! removal with a maintenance pod, the logs, the directory a node made,
//! and environments built by build pods. What only a cluster can show
//! (another user id's files, the kubelet, a second node) is listed in
//! `tests/cluster/kubernetes/files-tests.sh`.

#![cfg(feature = "host-pod")]

use openseat_exec::backend::{
    Backend, EnvKind, EnvironmentSpec, Environments, Interpreter, LogSink,
};
use openseat_exec::conformance::{http_get, ready_check, wait_ready};
use openseat_exec::env::BuildSettings;
use openseat_exec::kubernetes::KubernetesBackend;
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
use fixture::{Fixture, PYTHON};

const UV_LOCK: &str = include_str!("fixtures/uv/uv.lock");
const PYLOCK: &str = include_str!("fixtures/pylock/pylock.toml");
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

fn python_version() -> String {
    let output = std::process::Command::new(PYTHON)
        .args(["-c", "import platform; print(platform.python_version())"])
        .output()
        .expect("python runs");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// A stand-in for uv that needs no network. `venv` makes the directory
/// it is given, as uv does (and as uv, refuses one that is not empty).
/// Any other command is the restore: it must find the project the Hub
/// wrote in its working directory, a home and a cache it can write, and
/// then writes into the environment. Files in `gate` change what it
/// does: `fail`, `setuid`, `slow`.
fn stand_in_uv(gate: &Path) -> PathBuf {
    let script = gate.join("uv");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             case \"$1\" in --version|-V) echo 'uv 0.0.0'; exit 0;; esac\n\
             if [ \"$1\" = venv ]; then\n\
               dir=\"$4\"\n\
               [ -z \"$(ls -A \"$dir\")\" ] || {{ echo 'the directory is not empty' >&2; exit 2; }}\n\
               mkdir -p \"$dir/bin\" \"$dir/lib\" || exit 1\n\
               echo made > \"$dir/pyvenv.cfg\"\n\
               ln -s \"$3\" \"$dir/bin/python\"\n\
               echo \"made the environment\"\n\
               exit 0\n\
             fi\n\
             env=\"${{UV_PROJECT_ENVIRONMENT:-$VIRTUAL_ENV}}\"\n\
             [ -f uv.lock ] || [ -f pylock.toml ] || {{ echo 'no project here' >&2; exit 9; }}\n\
             [ -d \"$HOME\" ] && [ -d \"$TMPDIR\" ] || {{ echo 'no home' >&2; exit 8; }}\n\
             echo cached > \"$UV_CACHE_DIR/c\" || exit 7\n\
             mkdir -p \"$env/lib/site\" || exit 6\n\
             cat uv.lock pylock.toml > \"$env/lib/site/locked\" 2>/dev/null\n\
             echo x > \"$env/lib/site/mod.py\"; chmod 755 \"$env/lib/site/mod.py\"\n\
             : > {gate}/inside\n\
             [ -e {gate}/setuid ] && chmod 4755 \"$env/lib/site/mod.py\"\n\
             [ -e {gate}/fail ] && {{ echo 'error: the package could not be installed' >&2; exit 3; }}\n\
             [ -e {gate}/slow ] && sleep 60\n\
             echo \"installed into the environment\"\n\
             exit 0\n",
            gate = gate.display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

fn builds(uv: PathBuf) -> BuildSettings {
    BuildSettings {
        uv,
        python: vec![Interpreter {
            version: python_version(),
            path: PYTHON.into(),
        }],
        timeout: Duration::from_secs(120),
        ..BuildSettings::default()
    }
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

fn bundle(f: &Fixture) -> PathBuf {
    let bundle = f.layout.data_dir().join("the-bundle");
    std::fs::create_dir_all(&bundle).unwrap();
    std::fs::write(bundle.join("uv.lock"), UV_LOCK).unwrap();
    std::fs::write(bundle.join("pylock.toml"), PYLOCK).unwrap();
    bundle
}

fn python_plan(lockfile: &str) -> EnvironmentPlan {
    EnvironmentPlan::PythonUv {
        lockfile: lockfile.into(),
        python: None,
    }
}

fn planned(backend: &KubernetesBackend, bundle: &Path, lockfile: &str) -> EnvironmentSpec {
    Environments::plan(backend, &python_plan(lockfile), bundle, SpaceId::new()).expect("plan")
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
    let finished: Vec<String> = rows_of(&f, RemoteKind::Build)
        .iter()
        .filter_map(|r| r.finish.clone())
        .collect();
    assert_eq!(finished.len(), 1);
    assert!(
        finished[0].contains("\"by\":\"maintenance\""),
        "{finished:?}"
    );
    assert_eq!(rows_of(&f, RemoteKind::Maintenance).len(), 1);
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
    std::os::unix::fs::chown(&stray, None, Some(group + 4242)).unwrap();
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
/// (`lifecycle::never_connects_through_a_link` also wants `connect`
/// itself to fail; on a remote kind `connect` opens a stream to the
/// agent, which ends at once when the agent reaches no application.)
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
    let probed = backend.probe(&instance, &ready_check()).await;
    let answered = http_get(&backend, &instance, "/").await;
    let accepted = decoy.accept().is_ok();
    backend
        .stop(&instance, Duration::from_secs(5))
        .await
        .unwrap();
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
