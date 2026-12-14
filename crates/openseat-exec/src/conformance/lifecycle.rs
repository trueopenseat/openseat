//! Life-cycle cases: starting, readiness, connecting, output, stopping,
//! exit, listing and adoption.

use super::{Harness, http_get, ready_check, wait_ready};
use crate::backend::{Backend, DeadlineSet, ExitReason, InstanceRef, Status};
use crate::error::Error as BackendError;
use openseat_types::error::ErrorCode;
use openseat_types::id::{InstanceId, SpaceId};
use std::time::{Duration, Instant};

const READY: Duration = Duration::from_secs(20);

/// Runs every case that needs one backend object. `adopts_after_restart`
/// needs a way to make a second one and is called separately.
pub async fn run_all<B: Backend>(backend: &B, harness: &Harness) {
    starts_and_serves(backend, harness).await;
    gives_only_the_specs_environment(backend, harness).await;
    writes_output_to_its_log(backend, harness).await;
    stops_within_the_grace_period(backend, harness).await;
    kills_after_the_grace_period(backend, harness).await;
    reports_an_exit_at_start(backend, harness).await;
    keeps_the_whole_log_after_an_exit(backend, harness).await;
    refuses_a_command_that_cannot_run(backend, harness).await;
    lists_instances_with_their_metadata(backend, harness).await;
    fails_for_an_instance_it_does_not_hold(backend).await;
    if moves_a_space_or_refuses(backend, SpaceId::new()).await {
        moves_data_unchanged(backend, harness).await;
    }
    never_connects_through_a_link(backend, harness).await;
    ends_an_instance_at_its_moving_deadline(backend, harness).await;
}

async fn wait_status<B: Backend>(
    backend: &B,
    instance: &InstanceRef,
    limit: Duration,
    want: impl Fn(&Status) -> bool,
) -> Status {
    let deadline = Instant::now() + limit;
    loop {
        let status = backend.status(instance).await.expect("status");
        if want(&status) {
            return status;
        }
        assert!(
            Instant::now() < deadline,
            "instance {instance} stayed {status:?} for {limit:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// An instance starts, is `starting` or `running` at once, passes its
/// readiness check, is `running`, and answers a request made through
/// `connect`.
pub async fn starts_and_serves<B: Backend>(backend: &B, harness: &Harness) {
    let spec = harness.spec(&["--delay", "0.3"]);
    let id = spec.instance_id.clone();
    let instance = backend.start(spec).await.expect("start");
    assert_eq!(instance.instance_id, id);
    let early = backend.status(&instance).await.expect("status");
    assert!(!early.is_exited(), "a new instance is {early:?}");
    // Not ready before it listens.
    let first = backend.probe(&instance, &ready_check()).await;
    if first.passed() {
        assert_eq!(backend.status(&instance).await.unwrap(), Status::Running);
    }
    wait_ready(backend, &instance, READY).await;
    assert_eq!(backend.status(&instance).await.unwrap(), Status::Running);

    let (status, body) = http_get(backend, &instance, "/").await.expect("a response");
    assert_eq!(status, 200);
    assert_eq!(body, "hello from the test server");
    // A second connection is a new one.
    let (status, _) = http_get(backend, &instance, "/nothing")
        .await
        .expect("a response");
    assert_eq!(status, 404);
    // The working directory is the one the spec names, where the kind
    // places it for the instance (the Hub's own path, or the kind's copy),
    // and it holds the bundle: a file of the bundle is read there.
    let (_, cwd) = http_get(backend, &instance, "/cwd")
        .await
        .expect("a response");
    let workdir = harness
        .working_directory(&id)
        .expect("the harness made the spec");
    assert_eq!(cwd, workdir.to_string_lossy());
    let (status, body) = http_get(backend, &instance, "/read?path=test_server.py")
        .await
        .expect("a response");
    assert_eq!(
        status, 200,
        "the bundle's file at the working directory: {body}"
    );
    assert!(
        body.contains("A tiny HTTP server"),
        "the working directory holds the bundle: {body}"
    );

    backend
        .stop(&instance, Duration::from_secs(5))
        .await
        .expect("stop");
}

/// An instance has the variables of its spec and nothing of the Hub's own
/// environment.
pub async fn gives_only_the_specs_environment<B: Backend>(backend: &B, harness: &Harness) {
    let mut spec = harness.spec(&[]);
    spec.env.insert("SECOND".to_owned(), "two words".to_owned());
    let instance = backend.start(spec).await.expect("start");
    wait_ready(backend, &instance, READY).await;
    let (_, body) = http_get(backend, &instance, "/env")
        .await
        .expect("a response");
    let env: std::collections::BTreeMap<String, String> =
        serde_json::from_str(&body).expect("the environment as JSON");
    assert_eq!(
        env.get("CONFORMANCE_MARK").map(String::as_str),
        Some("from the spec")
    );
    assert_eq!(env.get("SECOND").map(String::as_str), Some("two words"));
    // Everything the Hub's own process has, by name, must be absent unless
    // the spec set it. A backend may add variables of its own making.
    for (name, hub) in std::env::vars() {
        if name != "CONFORMANCE_MARK" && name != "SECOND" {
            let inherited = env.get(&name).is_some_and(|value| {
                !is_harmless(&name) && !harness.set_by_the_runtime(&name, value, &hub)
            });
            assert!(!inherited, "the instance inherited `{name}` from the Hub");
        }
    }
    backend
        .stop(&instance, Duration::from_secs(5))
        .await
        .expect("stop");
}

/// Variables a sandbox may set itself, with values of its own.
fn is_harmless(name: &str) -> bool {
    matches!(
        name,
        "LC_CTYPE" | "PWD" | "SHLVL" | "_" | "INVOCATION_ID" | "SYSTEMD_EXEC_PID"
    )
}

/// Standard output and standard error reach the log, which can be read
/// from an offset, followed, and read after the instance has ended.
pub async fn writes_output_to_its_log<B: Backend>(backend: &B, harness: &Harness) {
    let instance = backend.start(harness.spec(&[])).await.expect("start");
    wait_ready(backend, &instance, READY).await;
    let mut follow = backend.logs(&instance, 0, true).await.expect("logs");
    let first = tokio::time::timeout(Duration::from_secs(10), follow.next())
        .await
        .expect("a line within 10 seconds")
        .expect("the log has a line");
    assert_eq!(first.text, "listening");

    let (status, _) = http_get(backend, &instance, "/stderr")
        .await
        .expect("a response");
    assert_eq!(status, 200);
    let mut seen = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !seen
        .iter()
        .any(|l: &String| l == "a line on standard error")
    {
        let left = deadline.saturating_duration_since(Instant::now());
        let line = tokio::time::timeout(left, follow.next())
            .await
            .unwrap_or_else(|_| panic!("standard error did not reach the log; saw {seen:?}"))
            .expect("a following stream does not end");
        seen.push(line.text);
    }
    drop(follow);

    // From an offset: nothing before it is repeated.
    let rest = backend
        .logs(&instance, first.next_offset, false)
        .await
        .expect("logs")
        .collect()
        .await;
    assert!(!rest.is_empty());
    assert!(rest.iter().all(|l| l.text != "listening"), "{rest:?}");

    backend
        .stop(&instance, Duration::from_secs(5))
        .await
        .expect("stop");
    let after = backend
        .logs(&instance, 0, false)
        .await
        .expect("logs after stop");
    let lines = after.collect().await;
    assert!(
        lines.iter().any(|l| l.text == "stopping on SIGTERM"),
        "the log is kept and shows the stop: {lines:?}"
    );
}

/// An instance that honours the stop request is gone well within the grace
/// period, and afterwards the backend no longer holds it.
pub async fn stops_within_the_grace_period<B: Backend>(backend: &B, harness: &Harness) {
    // The instance leaves files of its own beside its socket, in a
    // directory nobody else may enter. Stopping removes them too.
    let instance = backend
        .start(harness.spec(&["--litter"]))
        .await
        .expect("start");
    wait_ready(backend, &instance, READY).await;
    let litter = harness
        .instance_path(
            &instance.instance_id,
            &harness.layout().instance_run_dir(&instance.instance_id),
        )
        .join("litter");
    assert!(
        litter.is_dir(),
        "the instance wrote into its runtime directory"
    );
    let started = Instant::now();
    backend
        .stop(&instance, Duration::from_secs(20))
        .await
        .expect("stop");
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "stop waited {:?} for an instance that ends on request",
        started.elapsed()
    );
    assert_gone(backend, harness, &instance).await;
    // Stopping again succeeds.
    backend
        .stop(&instance, Duration::ZERO)
        .await
        .expect("a second stop");
}

/// An instance that ignores the stop request is ended by force once the
/// grace period has passed, and not before.
pub async fn kills_after_the_grace_period<B: Backend>(backend: &B, harness: &Harness) {
    let instance = backend
        .start(harness.spec(&["--ignore-term", "--litter"]))
        .await
        .expect("start");
    wait_ready(backend, &instance, READY).await;
    let grace = Duration::from_millis(800);
    let started = Instant::now();
    backend.stop(&instance, grace).await.expect("stop");
    let took = started.elapsed();
    if took < grace {
        // How it ended tells a kill before the grace from a workload that
        // ended by itself: its log, and the status the backend reports.
        let status = backend.status(&instance).await;
        let lines: Vec<String> = match backend.logs(&instance, 0, false).await {
            Ok(stream) => stream.collect().await.into_iter().map(|l| l.text).collect(),
            Err(e) => vec![format!("no log: {e}")],
        };
        panic!(
            "it was ended after {took:?}, before the grace period {grace:?}; status {status:?}; \
             its log: {lines:?}"
        );
    }
    assert!(took < grace + Duration::from_secs(10), "it took {took:?}");
    assert_gone(backend, harness, &instance).await;
    let lines = backend
        .logs(&instance, 0, false)
        .await
        .expect("logs")
        .collect()
        .await;
    assert!(
        lines.iter().any(|l| l.text == "ignoring SIGTERM"),
        "the request came before the force: {lines:?}"
    );
}

async fn assert_gone<B: Backend>(backend: &B, harness: &Harness, instance: &InstanceRef) {
    let listed = backend.list().await.expect("list");
    assert!(
        listed.iter().all(|l| l.instance != *instance),
        "a stopped instance is still listed"
    );
    // Nothing is left behind: not the runtime directory, and so nothing
    // the instance wrote into it.
    let run_dir = harness.instance_path(
        &instance.instance_id,
        &harness.layout().instance_run_dir(&instance.instance_id),
    );
    assert!(
        !run_dir.exists(),
        "stopping left the runtime directory {} behind",
        run_dir.display()
    );
    assert!(backend.connect(instance).await.is_err());
    assert!(!backend.probe(instance, &ready_check()).await.passed());
}

/// A workload that ends by itself is `exited` with its code, never
/// becomes ready, and stays listed until it is stopped.
pub async fn reports_an_exit_at_start<B: Backend>(backend: &B, harness: &Harness) {
    let instance = backend
        .start(harness.spec(&["--exit", "7"]))
        .await
        .expect("start succeeds; the exit is seen afterwards");
    let status = wait_status(backend, &instance, READY, Status::is_exited).await;
    assert_eq!(
        status,
        Status::Exited {
            code: Some(7),
            reason: ExitReason::Exited
        }
    );
    assert!(!backend.probe(&instance, &ready_check()).await.passed());
    let listed = backend.list().await.expect("list");
    let entry = listed
        .iter()
        .find(|l| l.instance == instance)
        .expect("an exited instance is listed until stopped");
    assert!(entry.status.is_exited());
    let lines = backend
        .logs(&instance, 0, false)
        .await
        .expect("logs")
        .collect()
        .await;
    assert!(
        lines.iter().any(|l| l.text == "exiting at start as asked"),
        "{lines:?}"
    );
    backend
        .stop(&instance, Duration::from_secs(1))
        .await
        .expect("stop");
    assert_gone(backend, harness, &instance).await;
}

/// A workload that writes many lines and ends: once it is `exited`, its
/// log holds every line, in order (F19).
pub async fn keeps_the_whole_log_after_an_exit<B: Backend>(backend: &B, harness: &Harness) {
    let instance = backend
        .start(harness.spec(&["--lines", "500", "--exit", "3"]))
        .await
        .expect("start");
    let status = wait_status(backend, &instance, READY, Status::is_exited).await;
    assert_eq!(
        status,
        Status::Exited {
            code: Some(3),
            reason: ExitReason::Exited
        }
    );
    let lines = backend
        .logs(&instance, 0, false)
        .await
        .expect("logs")
        .collect()
        .await;
    let numbered: Vec<&str> = lines
        .iter()
        .map(|l| l.text.as_str())
        .filter(|t| t.starts_with("line "))
        .collect();
    let wanted: Vec<String> = (0..500)
        .map(|n| format!("line {n} of the output before the exit"))
        .collect();
    assert_eq!(numbered, wanted, "the log after the exit is not complete");
    assert!(lines.iter().any(|l| l.text == "exiting at start as asked"));
    backend
        .stop(&instance, Duration::from_secs(1))
        .await
        .expect("stop");
    assert_gone(backend, harness, &instance).await;
}

/// A command that does not exist either fails `start` with
/// `instance.exited_at_start`, or starts and is then `exited`. Either way
/// nothing is left behind after `stop`.
pub async fn refuses_a_command_that_cannot_run<B: Backend>(backend: &B, harness: &Harness) {
    let mut spec = harness.spec(&[]);
    spec.command[0] = "/nonexistent/interpreter".to_owned();
    let instance = InstanceRef::new(spec.instance_id.clone());
    match backend.start(spec).await {
        Err(e) => assert_eq!(e.code, ErrorCode::InstanceExitedAtStart, "{e}"),
        Ok(started) => {
            wait_status(backend, &started, READY, Status::is_exited).await;
            backend
                .stop(&started, Duration::from_secs(1))
                .await
                .expect("stop");
        }
    }
    assert_gone(backend, harness, &instance).await;

    let mut empty = harness.spec(&[]);
    empty.command.clear();
    let err = backend.start(empty).await.expect_err("an empty command");
    assert_eq!(err.code, ErrorCode::InstanceExitedAtStart);
}

/// `list` returns every instance with the metadata of its spec.
pub async fn lists_instances_with_their_metadata<B: Backend>(backend: &B, harness: &Harness) {
    let before = backend.list().await.expect("list").len();
    let a = harness.spec(&[]);
    let b = harness.spec(&[]);
    let (meta_a, meta_b) = (a.metadata.clone(), b.metadata.clone());
    let ref_a = backend.start(a).await.expect("start");
    let ref_b = backend.start(b).await.expect("start");
    wait_ready(backend, &ref_a, READY).await;
    wait_ready(backend, &ref_b, READY).await;
    let listed = backend.list().await.expect("list");
    assert_eq!(listed.len(), before + 2);
    for (instance, metadata) in [(&ref_a, &meta_a), (&ref_b, &meta_b)] {
        let entry = listed
            .iter()
            .find(|l| l.instance == *instance)
            .expect("a running instance is listed");
        assert_eq!(entry.metadata.as_ref(), Some(metadata));
        assert_eq!(entry.status, Status::Running);
    }
    // A second start of the same id is refused and harms nothing.
    let mut again = harness.spec(&[]);
    again.instance_id = ref_a.instance_id.clone();
    again.metadata.instance_id = ref_a.instance_id.clone();
    assert!(backend.start(again).await.is_err(), "an id is used once");
    let (status, _) = http_get(backend, &ref_a, "/")
        .await
        .expect("the first still serves");
    assert_eq!(status, 200);

    backend
        .stop(&ref_a, Duration::from_secs(5))
        .await
        .expect("stop");
    backend
        .stop(&ref_b, Duration::from_secs(5))
        .await
        .expect("stop");
    assert_eq!(backend.list().await.expect("list").len(), before);
}

/// Calls for an instance the backend does not hold fail with
/// `instance.lost`; stopping it succeeds.
pub async fn fails_for_an_instance_it_does_not_hold<B: Backend>(backend: &B) {
    let nobody = InstanceRef::new(InstanceId::new());
    let err = backend.status(&nobody).await.expect_err("status");
    assert_eq!(err.code, ErrorCode::InstanceLost);
    let err = backend.connect(&nobody).await.expect_err("connect");
    assert_eq!(err.code, ErrorCode::InstanceLost);
    assert!(backend.logs(&nobody, 0, false).await.is_err());
    assert!(!backend.probe(&nobody, &ready_check()).await.passed());
    backend
        .stop(&nobody, Duration::ZERO)
        .await
        .expect("stopping nothing succeeds");
}

/// An instance started by one backend object is found, with its metadata,
/// by a second one made the same way, as after a Hub restart: it is
/// listed as running, still serves, and can be stopped by the second.
pub async fn adopts_after_restart<B: Backend>(make: impl Fn() -> B, harness: &Harness) {
    let first = make();
    let spec = harness.spec(&[]);
    let metadata = spec.metadata.clone();
    let instance = first.start(spec).await.expect("start");
    wait_ready(&first, &instance, READY).await;
    // One that ends while nobody holds it.
    let dying = first
        .start(harness.spec(&["--exit", "3"]))
        .await
        .expect("start");
    drop(first);

    let second = make();
    let listed = second.list().await.expect("list");
    let entry = listed
        .iter()
        .find(|l| l.instance == instance)
        .expect("the instance of the earlier backend is listed");
    assert_eq!(entry.metadata.as_ref(), Some(&metadata));
    assert_eq!(entry.status, Status::Running);
    assert!(second.probe(&instance, &ready_check()).await.passed());
    let (status, _) = http_get(&second, &instance, "/")
        .await
        .expect("it still serves");
    assert_eq!(status, 200);

    let gone = wait_status(&second, &dying, READY, Status::is_exited).await;
    assert!(gone.is_exited());
    second
        .stop(&dying, Duration::from_secs(1))
        .await
        .expect("stop");

    second
        .stop(&instance, Duration::from_secs(5))
        .await
        .expect("stop");
    assert_gone(&second, harness, &instance).await;
}

/// The three operations of a move. A kind that does not move spaces
/// answers `Unsupported` to all three and is not asked for anything else.
/// One that does passes a round trip on a new space: its data directory is
/// empty, is handed over to the Hub's user and taken back, and is removed.
/// Returns whether the kind moves spaces.
pub async fn moves_a_space_or_refuses<B: Backend>(backend: &B, space: SpaceId) -> bool {
    let unsupported = |result: Result<(), openseat_types::error::Error>, what: &str| match result {
        Err(e) => assert_eq!(
            BackendError::of(&e),
            Some(BackendError::Unsupported),
            "{what}: {e}"
        ),
        Ok(()) => panic!("{what} succeeded on a kind that does not move spaces"),
    };
    match backend.space_data_empty(space).await {
        Err(e) if BackendError::of(&e) == Some(BackendError::Unsupported) => {
            unsupported(backend.hand_over_space(space).await, "hand_over_space");
            unsupported(backend.take_space(space).await.map(|_| ()), "take_space");
            return false;
        }
        // Asked before the space has a directory: either answer is right,
        // as long as it is not "unsupported".
        _ => {}
    }
    let made = backend.prepare_space(space).await.expect("prepare_space");
    assert!(
        backend
            .space_data_empty(space)
            .await
            .expect("space_data_empty"),
        "a new space's data directory is empty"
    );
    backend
        .hand_over_space(space)
        .await
        .expect("hand_over_space");
    let taken = backend.take_space(space).await.expect("take_space");
    assert_eq!(taken, made, "the space's data is where it was prepared");
    assert!(
        backend
            .space_data_empty(space)
            .await
            .expect("space_data_empty after the round trip")
    );
    backend.remove_space(space).await.expect("remove_space");
    true
}

/// The round trip of a move with data in it (C78): what the Hub's user
/// writes into the neutral form, with modes 0600 and 0755, a link leading
/// out of the tree, an empty directory and a nested file, is taken as the
/// space's data, handed over again and found unchanged, every entry the
/// Hub's user's again and the link's target untouched. For a kind that
/// moves spaces.
pub async fn moves_data_unchanged<B: Backend>(backend: &B, harness: &Harness) {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let space = SpaceId::new();
    let data = backend.prepare_space(space).await.expect("prepare_space");
    backend
        .hand_over_space(space)
        .await
        .expect("hand_over_space of an empty space");
    let moving = harness.layout().moving(space);
    assert!(moving.is_dir(), "the neutral form is at `moving/<space>`");
    let write = |name: &str, content: &[u8], mode: u32| {
        let path = moving.join(name);
        std::fs::write(&path, content).expect("the neutral form is the Hub's");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    write("private", b"only the owner reads this", 0o600);
    write("tool", b"#!/bin/sh\n", 0o755);
    std::fs::create_dir(moving.join("empty")).unwrap();
    std::fs::create_dir_all(moving.join("a/b")).unwrap();
    std::fs::write(moving.join("a/b/deep"), b"deep").unwrap();
    // A link leading out: given as a link, its target never touched.
    let outside = std::path::Path::new("/etc/passwd");
    let outside_before = std::fs::metadata(outside).expect("/etc/passwd");
    std::os::unix::fs::symlink(outside, moving.join("out")).unwrap();
    let before = tree_shape(&moving);

    let taken = backend.take_space(space).await.expect("take_space");
    assert_eq!(taken, data, "the data is taken into the space's directory");
    assert!(!moving.exists(), "the neutral form is gone once taken");
    assert!(
        !backend
            .space_data_empty(space)
            .await
            .expect("space_data_empty"),
        "the taken data is the space's"
    );
    backend
        .hand_over_space(space)
        .await
        .expect("hand_over_space with data");
    assert_eq!(tree_shape(&moving), before, "the data came back unchanged");
    let hub = crate::hub_dir::own_uid();
    for entry in tree_paths(&moving) {
        let meta = std::fs::symlink_metadata(&entry).unwrap();
        assert_eq!(meta.uid(), hub, "`{}` is the Hub's again", entry.display());
    }
    let outside_after = std::fs::metadata(outside).unwrap();
    assert_eq!(
        (
            outside_after.uid(),
            outside_after.gid(),
            outside_after.mode()
        ),
        (
            outside_before.uid(),
            outside_before.gid(),
            outside_before.mode()
        ),
        "the link's target is untouched"
    );
    backend.take_space(space).await.expect("take_space again");
    backend.remove_space(space).await.expect("remove_space");
}

/// Every path of a tree, the top first; links are not followed.
fn tree_paths(top: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = vec![top.to_path_buf()];
    let meta = std::fs::symlink_metadata(top).unwrap();
    if meta.is_dir() {
        for entry in std::fs::read_dir(top).unwrap() {
            out.extend(tree_paths(&entry.unwrap().path()));
        }
    }
    out
}

/// What a tree holds, by relative path: mode, and a file's content or a
/// link's target.
fn tree_shape(top: &std::path::Path) -> Vec<(std::path::PathBuf, u32, Vec<u8>)> {
    use std::os::unix::fs::MetadataExt;
    let mut out: Vec<_> = tree_paths(top)
        .into_iter()
        .map(|path| {
            let meta = std::fs::symlink_metadata(&path).unwrap();
            let what = if meta.file_type().is_symlink() {
                std::fs::read_link(&path)
                    .unwrap()
                    .into_os_string()
                    .into_encoded_bytes()
            } else if meta.is_file() {
                std::fs::read(&path).unwrap()
            } else {
                Vec::new()
            };
            (
                path.strip_prefix(top).unwrap().to_path_buf(),
                meta.mode(),
                what,
            )
        })
        .collect();
    out.sort();
    out
}

/// The content replaces its socket with a link to a socket the test
/// listens on: the Hub's `connect` and `probe` both fail, and the test's
/// socket sees no connection (C74).
pub async fn never_connects_through_a_link<B: Backend>(backend: &B, harness: &Harness) {
    let instance = backend.start(harness.spec(&[])).await.expect("start");
    wait_ready(backend, &instance, READY).await;
    // A socket of the Hub's user, which the Hub could reach by following
    // the link.
    let dir = harness
        .layout()
        .data_dir()
        .join("c74")
        .join(instance.instance_id.as_str());
    std::fs::create_dir_all(&dir).expect("the data directory is writable");
    let decoy_path = dir.join("d");
    let decoy = std::os::unix::net::UnixListener::bind(&decoy_path).expect("bind the decoy");
    decoy.set_nonblocking(true).expect("a non-blocking decoy");
    let (status, body) = http_get(
        backend,
        &instance,
        &format!("/relink?target={}", super::protections::encode(&decoy_path)),
    )
    .await
    .expect("a response");
    assert_eq!((status, body.as_str()), (200, "relinked"), "{body}");
    let refused = backend.connect(&instance).await;
    let probed = backend.probe(&instance, &ready_check()).await;
    let accepted = decoy.accept().is_ok();
    backend
        .stop(&instance, Duration::from_secs(5))
        .await
        .expect("stop");
    let _ = std::fs::remove_dir_all(harness.layout().data_dir().join("c74"));
    assert!(
        refused.is_err(),
        "the Hub connected to instance {instance} through a link"
    );
    assert!(!probed.passed(), "the probe passed through a link");
    assert!(
        !accepted,
        "the decoy socket was connected to through a link"
    );
}

/// The moving deadline of an instance has the meaning of a run's (C75, C79,
/// C91; piece 5.2d3). A kind that says it stops at one
/// (`moving_deadline`): an instance whose deadline comes has ended, within
/// the stop's time of it; a deadline moved on before it comes is the new
/// one, and the instance goes on past the first. A kind that does not say
/// so takes a deadline and does nothing with it: the instance goes on, and
/// the Hub, which asks nothing of such a kind, records none.
pub async fn ends_an_instance_at_its_moving_deadline<B: Backend>(backend: &B, harness: &Harness) {
    let moves = backend.capabilities().moving_deadline;
    let ahead = |seconds: u64| super::runs::boot_now() + Duration::from_secs(seconds);
    let grace = super::runs::DEADLINE_GRACE;
    // The directory of the instance's Hub socket is where a kind that
    // reads a deadline from a file has it; the Hub makes it, and binds the
    // socket in it, before every start (`Backend::hub_socket_dir`). The
    // listener is kept while the instance runs, as the Hub keeps it.
    let start = |flags: &'static [&'static str]| async move {
        let spec = harness.spec(flags);
        let hub_socket = bind_hub_socket(backend, spec.space_id, &spec.instance_id).await;
        let instance = backend.start(spec).await.expect("start");
        wait_ready(backend, &instance, READY).await;
        (instance, hub_socket)
    };

    // A deadline that comes.
    let (instance, _hub_socket) = start(&[]).await;
    let answer = backend
        .move_instance_deadline(&instance, ahead(4), grace)
        .await
        .expect("a deadline is taken");
    let set_at = Instant::now();
    if moves {
        assert_eq!(answer, DeadlineSet::Armed);
        wait_status(
            backend,
            &instance,
            Duration::from_secs(45),
            Status::is_exited,
        )
        .await;
        let took = set_at.elapsed();
        assert!(
            took >= Duration::from_secs(2) && took <= Duration::from_secs(30),
            "a deadline 4 s ahead ended the instance after {took:?}"
        );
    } else {
        assert_eq!(answer, DeadlineSet::NotGoing);
        tokio::time::sleep(Duration::from_secs(6)).await;
        assert_eq!(
            backend.status(&instance).await.unwrap(),
            Status::Running,
            "a kind that has no moving deadline does not stop an instance at one"
        );
    }
    backend
        .stop(&instance, Duration::from_secs(5))
        .await
        .expect("stop");

    // A deadline moved on before it comes: not stopped at the first.
    let (instance, _hub_socket) = start(&[]).await;
    backend
        .move_instance_deadline(&instance, ahead(4), grace)
        .await
        .unwrap();
    backend
        .move_instance_deadline(&instance, ahead(20), grace)
        .await
        .unwrap();
    let moved_at = Instant::now();
    tokio::time::sleep(Duration::from_secs(8)).await;
    assert_eq!(
        backend.status(&instance).await.unwrap(),
        Status::Running,
        "the instance is not stopped at the deadline that was moved on"
    );
    if moves {
        wait_status(
            backend,
            &instance,
            Duration::from_secs(60),
            Status::is_exited,
        )
        .await;
        let took = moved_at.elapsed();
        assert!(
            took >= Duration::from_secs(16) && took <= Duration::from_secs(50),
            "a deadline 20 s ahead ended the instance after {took:?}"
        );
    }
    backend
        .stop(&instance, Duration::from_secs(5))
        .await
        .expect("stop");

    // An instance that is not there has nothing to hold a deadline.
    let gone = InstanceRef::new(InstanceId::new());
    assert_eq!(
        backend
            .move_instance_deadline(&gone, ahead(4), grace)
            .await
            .unwrap(),
        DeadlineSet::NotGoing
    );
}

/// Makes the unit's Hub socket directory and binds the Hub socket in it,
/// as the Hub does before it asks for a unit that has one; a kind may
/// refuse to start a unit whose directory has no socket (the systemd
/// backend's helper does, and so does the `process` kind). A relayed place
/// (C22) has no directory and nothing to bind: `None`.
pub async fn bind_hub_socket<B: Backend>(
    backend: &B,
    space: SpaceId,
    instance: &InstanceId,
) -> Option<std::os::unix::net::UnixListener> {
    let place = backend
        .hub_socket_dir(space, instance)
        .await
        .expect("the Hub socket directory");
    let (dir, _) = place.as_local()?;
    Some(
        std::os::unix::net::UnixListener::bind(dir.join(openseat_types::paths::HUB_SOCKET_NAME))
            .expect("bind the Hub socket"),
    )
}
