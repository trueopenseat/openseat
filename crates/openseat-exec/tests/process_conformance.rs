//! The conformance suite on the `process` backend, with real processes.

use openseat_exec::backend::{Backend, Protection, Status};
use openseat_exec::conformance::protections::{self, Outcome};
use openseat_exec::conformance::{Harness, http_get, lifecycle, volumes, wait_ready};
use openseat_exec::env::BuildSettings;
use openseat_exec::process::{ProcessBackend, ProcessOptions, TESTING_ONLY_WARNING};
use openseat_types::error::ErrorCode;
use openseat_types::id::VolumeId;
use openseat_types::paths::Layout;
use std::time::Duration;

const PYTHON: &str = "/usr/local/bin/python3";

struct Fixture {
    // Held for its directory.
    _dir: tempfile::TempDir,
    layout: Layout,
    harness: Harness,
}

impl Fixture {
    fn new() -> Self {
        // Socket paths are limited to 107 bytes, so the runtime directory
        // gets a short path of its own.
        let dir = tempfile::Builder::new()
            .prefix("osx")
            .tempdir_in("/tmp")
            .unwrap();
        let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
        let harness = Harness::new(&layout, PYTHON).unwrap();
        Self {
            _dir: dir,
            layout,
            harness,
        }
    }

    fn backend(&self) -> ProcessBackend {
        ProcessBackend::new(self.layout.clone(), BuildSettings::default())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_process_backend_passes_the_lifecycle_cases() {
    let fixture = Fixture::new();
    let backend = fixture.backend();
    lifecycle::run_all(&backend, &fixture.harness).await;
    assert!(
        backend.list().await.unwrap().is_empty(),
        "nothing is left behind"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_backend_object_adopts_running_instances() {
    let fixture = Fixture::new();
    lifecycle::adopts_after_restart(|| fixture.backend(), &fixture.harness).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_instance_has_no_variable_of_the_hubs_environment() {
    let fixture = Fixture::new();
    let backend = fixture.backend();
    // The test process stands in for the Hub. It certainly has these.
    assert!(std::env::var_os("PATH").is_some());
    assert!(std::env::var_os("HOME").is_some());
    let instance = backend.start(fixture.harness.spec(&[])).await.unwrap();
    wait_ready(&backend, &instance, Duration::from_secs(20)).await;
    let (_, body) = http_get(&backend, &instance, "/env").await.unwrap();
    let env: std::collections::BTreeMap<String, String> = serde_json::from_str(&body).unwrap();
    assert!(!env.contains_key("PATH"), "{env:?}");
    assert!(!env.contains_key("HOME"), "{env:?}");
    let names: Vec<&str> = env
        .keys()
        .map(String::as_str)
        .filter(|n| *n != "LC_CTYPE")
        .collect();
    assert_eq!(names, ["CONFORMANCE_MARK"]);
    backend
        .stop(&instance, Duration::from_secs(5))
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_ends_the_children_of_an_instance_too() {
    let fixture = Fixture::new();
    let backend = fixture.backend();
    let pid_file = fixture.layout.data_dir().join("child.pid");
    let mut spec = fixture.harness.spec(&[]);
    // A shell that starts a child, records its id, and then ignores the
    // stop request, so that the group is ended by force.
    spec.command = vec![
        "/bin/sh".into(),
        "-c".into(),
        format!(
            "/bin/sleep 300 & echo $! > {}; trap '' TERM; while :; do /bin/sleep 1; done",
            pid_file.display()
        ),
    ];
    let instance = backend.start(spec).await.unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let child: u32 = loop {
        if let Some(pid) = std::fs::read_to_string(&pid_file)
            .ok()
            .and_then(|t| t.trim().parse().ok())
        {
            break pid;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the child did not start"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(std::path::Path::new(&format!("/proc/{child}")).exists());
    assert_eq!(backend.status(&instance).await.unwrap(), Status::Starting);
    backend
        .stop(&instance, Duration::from_millis(200))
        .await
        .unwrap();
    // The child is reparented and reaped by init; give that a moment.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while child_is_running(child) {
        assert!(
            std::time::Instant::now() < deadline,
            "the child outlived the stop"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn child_is_running(pid: u32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        // A zombie has ended; it only waits to be collected.
        Ok(stat) => !stat
            .rsplit(')')
            .next()
            .unwrap_or("")
            .trim_start()
            .starts_with('Z'),
        Err(_) => false,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_metadata_file_that_cannot_be_read_is_listed_without_metadata() {
    let fixture = Fixture::new();
    let backend = fixture.backend();
    let spec = fixture.harness.spec(&[]);
    let run_dir = fixture.layout.instance_run_dir(&spec.instance_id);
    let instance = backend.start(spec).await.unwrap();
    wait_ready(&backend, &instance, Duration::from_secs(20)).await;
    let meta = run_dir.join("meta.json");
    let saved = std::fs::read(&meta).unwrap();
    std::fs::write(&meta, b"{ damaged").unwrap();
    let listed = backend.list().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert!(listed[0].metadata.is_none());
    assert!(
        listed[0].status.is_exited(),
        "nothing is believed without metadata"
    );
    // A directory that is not named like an instance is not listed.
    std::fs::create_dir(run_dir.parent().unwrap().join("not-an-instance")).unwrap();
    assert_eq!(backend.list().await.unwrap().len(), 1);
    std::fs::write(&meta, saved).unwrap();
    backend
        .stop(&instance, Duration::from_secs(5))
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recorded_process_id_that_now_belongs_to_another_process_is_not_signalled() {
    let fixture = Fixture::new();
    let backend = fixture.backend();
    let spec = fixture.harness.spec(&[]);
    let run_dir = fixture.layout.instance_run_dir(&spec.instance_id);
    let instance = backend.start(spec).await.unwrap();
    wait_ready(&backend, &instance, Duration::from_secs(20)).await;
    // Rewrite the record so that it names a bystander's process id with the
    // instance's start time: the id of a process that is not the instance.
    let mut bystander = std::process::Command::new("/bin/sleep")
        .arg("300")
        .spawn()
        .unwrap();
    let meta = run_dir.join("meta.json");
    let original = std::fs::read_to_string(&meta).unwrap();
    let mut state: serde_json::Value = serde_json::from_str(&original).unwrap();
    let real_pid = state["pid"].as_i64().unwrap();
    state["pid"] = serde_json::json!(bystander.id());
    std::fs::write(&meta, state.to_string()).unwrap();

    assert!(
        backend.status(&instance).await.unwrap().is_exited(),
        "the start time does not match"
    );
    backend
        .stop(&instance, Duration::from_millis(100))
        .await
        .unwrap();
    assert!(
        bystander.try_wait().unwrap().is_none(),
        "the bystander was signalled"
    );
    bystander.kill().unwrap();
    bystander.wait().unwrap();
    // The real instance was left running by that stop; end it here.
    let real = rustix::process::Pid::from_raw(i32::try_from(real_pid).unwrap()).unwrap();
    rustix::process::kill_process_group(real, rustix::process::Signal::KILL).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_protection_is_declared_and_the_attempts_show_why() {
    let fixture = Fixture::new();
    let backend = fixture.backend();
    let caps = backend.capabilities();
    assert!(
        caps.warning
            .as_deref()
            .unwrap()
            .starts_with(TESTING_ONLY_WARNING)
    );

    // As declared: nothing is attempted, and nothing can be required.
    let outcomes = protections::check_all(&backend, || fixture.backend(), &fixture.harness).await;
    assert_eq!(outcomes.len(), 6);
    assert!(
        outcomes.iter().all(|(_, o)| *o == Outcome::NotDeclared),
        "{outcomes:?}"
    );
    protections::assert_protections(&backend, || fixture.backend(), &fixture.harness, &[]).await;

    // The attempts themselves find the holes, which shows that the cases
    // can fail.
    let make = || fixture.backend();
    for protection in [
        Protection::FsIsolation,
        Protection::DistinctIdentity,
        Protection::PeerIsolation,
        Protection::NetworkPolicy,
        Protection::ResourceLimits,
    ] {
        let outcome = protections::attempt(protection, &backend, &make, &fixture.harness).await;
        assert!(
            matches!(outcome, Outcome::Violated(_)),
            "`{protection}` is not provided, yet the attempt was {outcome:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[should_panic(expected = "`fs_isolation` is required and the backend does not declare it")]
async fn requiring_a_protection_of_the_process_backend_fails() {
    let fixture = Fixture::new();
    let backend = fixture.backend();
    protections::assert_protections(
        &backend,
        || fixture.backend(),
        &fixture.harness,
        &[Protection::FsIsolation],
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_optional_address_space_limit_stops_a_large_allocation() {
    let fixture = Fixture::new();
    let backend = ProcessBackend::with_options(
        fixture.layout.clone(),
        BuildSettings::default(),
        ProcessOptions {
            limit_address_space: true,
        },
    );
    let mut spec = fixture.harness.spec(&[]);
    spec.limits.memory = openseat_types::units::ByteSize::from_mib(512);
    let instance = backend.start(spec).await.unwrap();
    wait_ready(&backend, &instance, Duration::from_secs(20)).await;
    let (status, body) = http_get(&backend, &instance, "/alloc?mb=2048")
        .await
        .unwrap();
    assert_eq!(status, 500, "{body}");
    assert!(body.contains("MemoryError"), "{body}");
    // Still declared missing: one process's address space is not a limit
    // on a space.
    assert!(!backend.capabilities().has(Protection::ResourceLimits));
    backend
        .stop(&instance, Duration::from_secs(5))
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn space_data_directories_are_made_and_removed() {
    let fixture = Fixture::new();
    let backend = fixture.backend();
    let space = openseat_types::id::SpaceId::new();
    let path = backend.prepare_space(space).await.unwrap();
    assert_eq!(path, fixture.layout.space_data(space));
    assert!(path.is_dir());
    backend.prepare_space(space).await.unwrap();
    std::fs::write(path.join("kept.txt"), "x").unwrap();
    backend.remove_space(space).await.unwrap();
    assert!(!path.exists());
    backend.remove_space(space).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn instance_logs_are_rotated_by_size() {
    let fixture = Fixture::new();
    let backend = fixture.backend();
    let instance = backend.start(fixture.harness.spec(&[])).await.unwrap();
    wait_ready(&backend, &instance, Duration::from_secs(20)).await;
    assert_eq!(
        backend.rotate_logs(1024 * 1024, 2).unwrap(),
        0,
        "a small log is left alone"
    );
    assert_eq!(backend.rotate_logs(4, 2).unwrap(), 1);
    // The instance keeps writing to the emptied file.
    http_get(&backend, &instance, "/stderr").await.unwrap();
    let mut lines = backend.logs(&instance, 0, true).await.unwrap();
    let mut seen = Vec::new();
    while !seen
        .iter()
        .any(|l: &String| l == "a line on standard error")
    {
        let line = tokio::time::timeout(Duration::from_secs(10), lines.next())
            .await
            .expect("output after rotation")
            .unwrap();
        seen.push(line.text);
    }
    assert!(
        !seen.iter().any(|l| l == "listening"),
        "the old content moved away"
    );
    backend
        .stop(&instance, Duration::from_secs(5))
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_process_backend_passes_the_run_cases() {
    use openseat_exec::conformance::runs;
    let fixture = Fixture::new();
    let backend = fixture.backend();
    // The process kind has no sandbox: every hostile entry is made.
    runs::run_all(&backend, &fixture.harness, &[]).await;
    runs::outlives_the_backend_object(|| fixture.backend(), &fixture.harness, None).await;
    let left: Vec<_> = std::fs::read_dir(fixture.layout.data_dir().join("runs"))
        .unwrap()
        .collect();
    assert!(left.is_empty(), "nothing is left behind: {left:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_past_its_time_limit_is_ended_by_the_next_hub_that_looks() {
    use openseat_exec::conformance::runs;
    use openseat_types::spec::{RunEnd, RunStatus};
    let fixture = Fixture::new();
    // The first "Hub" runs on a runtime of its own, which ends with it:
    // nobody is left to apply the time limit.
    let mut spec = fixture.harness.run_spec("sleep 300");
    spec.timeout = openseat_types::units::Duration::from_secs(1);
    let first = fixture.backend();
    let run = std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                runtime.block_on(first.start_run(spec)).unwrap()
            })
            .join()
            .unwrap()
    });
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let second = fixture.backend();
    let status = runs::wait_ended(&second, &run, Duration::from_secs(20)).await;
    assert!(
        matches!(
            status,
            RunStatus::Ended {
                end: RunEnd::TimedOut,
                ..
            }
        ),
        "{status:?}"
    );
    second.remove_run(&run).await.unwrap();
}

/// A run past its time limit is asked to end, and has the stop time of a
/// run to do so before it is ended by force, as on the other backends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_past_its_time_limit_is_asked_to_end_first() {
    use openseat_exec::conformance::runs;
    use openseat_types::spec::{RunEnd, RunStatus};
    let fixture = Fixture::new();
    let mut spec = fixture
        .harness
        .run_spec("trap 'echo asked; exit 0' TERM; while :; do sleep 0.1; done");
    spec.timeout = openseat_types::units::Duration::from_secs(1);
    let backend = fixture.backend();
    let run = backend.start_run(spec).await.unwrap();
    let status = runs::wait_ended(&backend, &run, Duration::from_secs(8)).await;
    assert!(
        matches!(
            status,
            RunStatus::Ended {
                end: RunEnd::TimedOut,
                ..
            }
        ),
        "{status:?}"
    );
    let log = fixture
        .layout
        .run_logs()
        .join(format!("{}.log", run.run_id));
    let log = std::fs::read_to_string(log).unwrap();
    assert!(log.contains("asked"), "{log}");
    backend.remove_run(&run).await.unwrap();
}

/// The next Hub ends a run past its time limit. When the record of that
/// end cannot be written, the end is still the answer, at the first look
/// and at every later one (C123(5)): a later look finds the process gone
/// and no result, and without the backend's own mark would say lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_ended_at_its_time_limit_is_timed_out_also_when_its_result_cannot_be_written() {
    use openseat_exec::conformance::runs;
    use openseat_types::spec::{RunEnd, RunStatus};
    let fixture = Fixture::new();
    let mut spec = fixture.harness.run_spec("sleep 300");
    spec.timeout = openseat_types::units::Duration::from_secs(1);
    let first = fixture.backend();
    let run = std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                runtime.block_on(first.start_run(spec)).unwrap()
            })
            .join()
            .unwrap()
    });
    // The result is written under this name and then renamed: a directory
    // there makes the write fail, also for root.
    let blocked = fixture
        .layout
        .run_run_dir(&run.instance_id)
        .join("result.tmp");
    std::fs::create_dir(&blocked).unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let second = fixture.backend();
    let timed_out = RunStatus::Ended {
        end: RunEnd::TimedOut,
        exit_code: None,
    };
    let status = runs::wait_ended(&second, &run, Duration::from_secs(20)).await;
    assert_eq!(status, timed_out);
    let result = fixture
        .layout
        .run_run_dir(&run.instance_id)
        .join("result.json");
    for look in 0..3 {
        assert!(!result.exists(), "the record was written after all");
        assert_eq!(
            second.run_status(&run).await.unwrap(),
            timed_out,
            "look {look}"
        );
    }
    // The backend was asked to start it: its state file says so.
    assert_eq!(second.run_was_started(&run).await, Some(true));
    std::fs::remove_dir(&blocked).unwrap();
    second.remove_run(&run).await.unwrap();
}

/// The `process` kind records that it was asked to start a run before it
/// starts the run's program (C128(6)): the program finds the record there
/// when it begins. The record is in the runtime directory, so a restart of
/// the host takes it away; without it the run reads as one with no record
/// of its start.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_record_of_a_runs_start_comes_before_its_program() {
    use openseat_exec::conformance::runs;
    use openseat_types::spec::{RunEnd, RunStatus};
    let fixture = Fixture::new();
    let mut spec = fixture.harness.run_spec("");
    let dir = fixture.layout.run_run_dir(&spec.instance_id);
    spec.command[2] = format!("test -e '{}'", dir.join("asked").display());
    let backend = fixture.backend();
    let run = backend.start_run(spec).await.unwrap();
    let status = runs::wait_ended(&backend, &run, Duration::from_secs(20)).await;
    assert_eq!(
        status,
        RunStatus::Ended {
            end: RunEnd::Success,
            exit_code: Some(0)
        },
        "the program did not find the record"
    );
    assert_eq!(backend.run_was_started(&run).await, Some(true));
    // A restart of the host empties the runtime directory.
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(backend.run_was_started(&run).await, Some(false));
    backend.remove_run(&run).await.unwrap();
}

/// A run past its time limit whose process does not end at SIGKILL gets
/// no record of an end while the process lives: the look is an error.
/// Once the process is gone, the next look records the end at the time
/// limit. Here the process does not lead a process group, so the signal
/// to its group reaches nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_end_is_recorded_for_a_run_whose_process_outlived_its_kill() {
    use openseat_exec::backend::RunRef;
    use openseat_types::id::{InstanceId, RunId};
    use openseat_types::spec::{RunEnd, RunStatus};
    let fixture = Fixture::new();
    let backend = fixture.backend();
    let run = RunRef {
        run_id: RunId::new(),
        instance_id: InstanceId::new(),
    };
    // Never asked to start: nothing of it is there.
    assert_eq!(backend.run_was_started(&run).await, Some(false));
    let mut child = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let pid = child.id();
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let start_time: u64 = stat[stat.rfind(')').unwrap() + 1..]
        .split_ascii_whitespace()
        .nth(19)
        .unwrap()
        .parse()
        .unwrap();
    let dir = fixture.layout.run_run_dir(&run.instance_id);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("run.json"),
        format!(r#"{{"pid":{pid},"start_time":{start_time},"deadline_ms":1}}"#),
    )
    .unwrap();
    assert_eq!(backend.run_was_started(&run).await, Some(true));
    let error = backend.run_status(&run).await.unwrap_err();
    assert!(
        error.message.contains("did not end after SIGKILL"),
        "{}",
        error.message
    );
    assert!(child.try_wait().unwrap().is_none(), "the process lives");
    assert!(!dir.join("result.json").exists(), "an end was recorded");
    // Gone now; the next look records the end at the time limit.
    child.kill().unwrap();
    child.wait().unwrap();
    let timed_out = RunStatus::Ended {
        end: RunEnd::TimedOut,
        exit_code: None,
    };
    assert_eq!(backend.run_status(&run).await.unwrap(), timed_out);
    assert!(dir.join("result.json").exists());
    assert_eq!(fixture.backend().run_status(&run).await.unwrap(), timed_out);
    backend.remove_run(&run).await.unwrap();
}

/// GX-26: the kind for tests has volumes, each a directory of the Hub's
/// user, and its programs find one by the variable (DL-23).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_process_backend_passes_the_volume_cases() {
    let fixture = Fixture::new();
    volumes::run_all(&fixture.backend(), &fixture.harness, false).await;
}

/// GX-26: this kind only measures. It says so, refuses a hard quota and
/// leaves nothing of it. A volume's directory is the Hub's user's alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_process_volume_is_private_and_has_no_hard_quota() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new();
    let backend = fixture.backend();
    let reason = backend.volume_support().await.reason.expect("a reason");
    assert!(reason.contains("read-only"), "{reason}");
    let id = VolumeId::new();
    let dir = fixture.layout.process_volume(id);
    let e = backend.create_volume(id, 1 << 20, true, None).await;
    assert_eq!(e.unwrap_err().code, ErrorCode::VolumeQuotaUnavailable);
    assert!(!dir.exists());
    backend
        .create_volume(id, 1 << 20, false, None)
        .await
        .unwrap();
    let e = backend.resize_volume(id, 1 << 21, true).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::VolumeQuotaUnavailable);
    for dir in [dir.as_path(), dir.parent().unwrap()] {
        let mode = std::fs::metadata(dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o7777, 0o700, "{}", dir.display());
    }
}

/// DL-23: only the variable that names a mount's target is changed, and
/// only one of a volume.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_variable_of_a_mount_names_the_directory() {
    let fixture = Fixture::new();
    let backend = fixture.backend();
    let id = VolumeId::new();
    backend
        .create_volume(id, 1 << 20, false, None)
        .await
        .unwrap();
    let mut spec = fixture.harness.spec(&[]);
    spec.volumes = vec![openseat_types::spec::VolumeMount {
        volume_id: id,
        target: "/mnt/shared".into(),
        read_only: false,
    }];
    for (name, value) in [
        ("OPENSEAT_VOLUME_SHARED", "/mnt/shared"),
        ("OPENSEAT_VOLUME_OTHER", "/mnt/shared/inside"),
        ("MY_PLACE", "/mnt/shared"),
    ] {
        spec.env.insert(name.to_owned(), value.to_owned());
    }
    let instance = backend.start(spec).await.unwrap();
    wait_ready(&backend, &instance, Duration::from_secs(20)).await;
    let (_, body) = http_get(&backend, &instance, "/env").await.unwrap();
    let env: std::collections::BTreeMap<String, String> = serde_json::from_str(&body).unwrap();
    let dir = fixture.layout.process_volume(id).display().to_string();
    assert_eq!(env["OPENSEAT_VOLUME_SHARED"], dir);
    assert_eq!(env["OPENSEAT_VOLUME_OTHER"], "/mnt/shared/inside");
    assert_eq!(env["MY_PLACE"], "/mnt/shared");
    backend
        .stop(&instance, Duration::from_secs(5))
        .await
        .unwrap();
}
