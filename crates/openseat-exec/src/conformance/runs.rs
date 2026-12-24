//! What every backend must do for runs of jobs. The cases run small shell
//! scripts; a host needs `/bin/sh` and the usual tools in `/usr/bin`.

use super::Harness;
use crate::backend::{Backend, RunRef};
use crate::runs::run_log;
use openseat_types::id::{InstanceId, RunId, VersionId};
use openseat_types::settings::Network;
use openseat_types::spec::{Limits, OutputTree, RunEnd, RunFinished, RunSpec, RunStatus};
use openseat_types::units::ByteSize;
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::time::{Duration, Instant};

const LIMIT: Duration = Duration::from_secs(60);

impl Harness {
    /// A spec that runs this shell script in the harness's space, with a
    /// working copy of the bundle and an output directory, named by the
    /// variable `OUT`.
    pub fn run_spec(&self, script: &str) -> RunSpec {
        let run_id = RunId::new();
        let work = self.layout.run_work(run_id);
        let output = self.layout.run_output(run_id);
        let mut env = BTreeMap::new();
        env.insert("PATH".to_owned(), "/usr/bin:/bin".to_owned());
        env.insert("HOME".to_owned(), "/tmp/home".to_owned());
        env.insert("OUT".to_owned(), output.to_string_lossy().into_owned());
        env.insert("CONFORMANCE_MARK".to_owned(), "from the spec".to_owned());
        RunSpec {
            run_id,
            instance_id: InstanceId::new(),
            space_id: self.space,
            version_id: VersionId::new(),
            command: vec!["/bin/sh".to_owned(), "-c".to_owned(), script.to_owned()],
            env,
            workdir: work.clone(),
            bundle_path: self.bundle.clone(),
            env_path: None,
            interpreter_path: None,
            space_data_path: self.layout.space_data(self.space),
            work_path: Some(work),
            output_path: Some(output),
            tool_paths: Vec::new(),
            limits: Limits {
                cpu: 1.0,
                memory: ByteSize::from_gib(1),
                pids: 64,
            },
            network: Network::Deny,
            loopback: false,
            timeout: openseat_types::units::Duration::from_secs(120),
            state: None,
            params_file: None,
            image: None,
            volumes: Vec::new(),
        }
    }
}

/// Waits until the run is no longer running and answers what it is then.
pub async fn wait_ended<B: Backend>(backend: &B, run: &RunRef, limit: Duration) -> RunStatus {
    let deadline = Instant::now() + limit;
    loop {
        let status = backend.run_status(run).await.expect("a run's status");
        if status != RunStatus::Running {
            return status;
        }
        assert!(
            Instant::now() < deadline,
            "run `{run}` is still running after {limit:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn log_of(harness: &Harness, run: &RunRef) -> String {
    std::fs::read(run_log(harness.layout(), run.run_id))
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default()
}

/// Every case, one after the other. `prevented`: the hostile entries of
/// an output the kind's design forbids a workload to make
/// ([`refuses_a_hostile_output`]).
pub async fn run_all<B: Backend>(backend: &B, harness: &Harness, prevented: &[Hostile]) {
    succeeds_and_hands_over_its_output(backend, harness).await;
    reports_the_exit_code_of_a_failure(backend, harness).await;
    ends_a_run_at_its_time_limit(backend, harness).await;
    stops_a_run(backend, harness).await;
    ends_a_run_at_its_moving_deadline(backend, harness).await;
    refuses_an_output_with_a_link(backend, harness).await;
    for (hostile, found) in refuses_a_hostile_output(backend, harness, prevented).await {
        eprintln!("hostile output: {}: {found:?}", hostile.name());
    }
    drops_an_output_that_is_not_kept(backend, harness).await;
    knows_nothing_of_a_run_it_never_had(backend).await;
    finds_its_parameters_in_its_working_copy(backend, harness).await;
}

pub async fn succeeds_and_hands_over_its_output<B: Backend>(backend: &B, harness: &Harness) {
    let spec = harness.run_spec(
        "set -e\n\
         echo \"mark: $CONFORMANCE_MARK\"\n\
         test -f test_server.py\n\
         echo scratch > made-here.txt\n\
         mkdir \"$OUT/sub\"\n\
         echo '<p>hello</p>' > \"$OUT/index.html\"\n\
         echo data > \"$OUT/sub/a.txt\"\n\
         chmod 777 \"$OUT/sub/a.txt\"\n",
    );
    let output_path = spec.output_path.clone().unwrap();
    let work_path = spec.work_path.clone().unwrap();
    let run = backend
        .start_run(spec.clone())
        .await
        .expect("the run starts");
    assert_eq!(run.run_id, spec.run_id);
    let status = wait_ended(backend, &run, LIMIT).await;
    assert_eq!(
        status,
        RunStatus::Ended {
            end: RunEnd::Success,
            exit_code: Some(0)
        },
        "log: {}",
        log_of(harness, &run)
    );
    assert!(
        log_of(harness, &run).contains("mark: from the spec"),
        "the run's output is in its log, and its environment is the spec's: {}",
        log_of(harness, &run)
    );
    // The bundle itself was not written to.
    assert!(!harness.bundle().join("made-here.txt").exists());

    let finished = backend
        .finish_run(&run, true)
        .await
        .expect("the run is finished");
    assert_eq!(finished.status, status);
    assert_eq!(
        finished.output,
        OutputTree::Accepted {
            path: output_path.clone(),
            size: 18,
            files: 2
        }
    );
    // The tree is the Hub's now, and nothing in it can be written.
    let me = std::fs::metadata(harness.layout().data_dir())
        .unwrap()
        .uid();
    for (path, mode) in [
        (output_path.clone(), 0o700),
        (output_path.join("sub"), 0o500),
        (output_path.join("index.html"), 0o400),
        (output_path.join("sub/a.txt"), 0o400),
    ] {
        let meta = std::fs::symlink_metadata(&path).unwrap();
        assert_eq!(meta.uid(), me, "{}", path.display());
        assert_eq!(meta.mode() & 0o7777, mode, "{}", path.display());
    }
    assert_eq!(
        std::fs::read_to_string(output_path.join("index.html")).unwrap(),
        "<p>hello</p>\n"
    );
    assert!(!work_path.exists(), "the working copy is removed");

    // Asked again, the answer is the same.
    let again = backend.finish_run(&run, true).await.unwrap();
    assert_eq!(again, finished);

    backend.remove_run(&run).await.expect("the run is removed");
    assert!(!harness.layout().run_scratch(run.run_id).exists());
    assert!(!harness.layout().run_run_dir(&run.instance_id).exists());
    assert_eq!(backend.run_status(&run).await.unwrap(), RunStatus::Lost);
    backend
        .remove_run(&run)
        .await
        .expect("removing twice is fine");
    assert!(
        run_log(harness.layout(), run.run_id).exists(),
        "the log outlives the run"
    );
}

/// The file of a run's parameters is at the top of its working copy when
/// the run starts, readable by the run, and not in the bundle.
pub async fn finds_its_parameters_in_its_working_copy<B: Backend>(backend: &B, harness: &Harness) {
    let values = "{\"s\":\"$(touch x) --output-dir=/etc\",\"n\":7}\n";
    let mut spec = harness.run_spec(
        "set -e\n\
         test -f ./.openseat-params.json\n\
         echo \"params: $(cat ./.openseat-params.json)\"\n\
         echo '<p>ok</p>' > \"$OUT/index.html\"\n",
    );
    spec.params_file = Some(values.to_owned());
    let run = backend.start_run(spec).await.expect("the run starts");
    let status = wait_ended(backend, &run, LIMIT).await;
    assert_eq!(
        status,
        RunStatus::Ended {
            end: RunEnd::Success,
            exit_code: Some(0)
        },
        "log: {}",
        log_of(harness, &run)
    );
    assert!(
        log_of(harness, &run).contains(&format!("params: {}", values.trim_end())),
        "{}",
        log_of(harness, &run)
    );
    assert!(!harness.bundle().join(".openseat-params.json").exists());
    assert!(!harness.bundle().join("x").exists());
    backend.finish_run(&run, false).await.unwrap();
    backend.remove_run(&run).await.unwrap();
}

pub async fn reports_the_exit_code_of_a_failure<B: Backend>(backend: &B, harness: &Harness) {
    let spec = harness.run_spec("echo partial > \"$OUT/index.html\"; echo broken >&2; exit 3");
    let output_path = spec.output_path.clone().unwrap();
    let run = backend.start_run(spec).await.unwrap();
    let status = wait_ended(backend, &run, LIMIT).await;
    assert_eq!(
        status,
        RunStatus::Ended {
            end: RunEnd::Failed,
            exit_code: Some(3)
        }
    );
    assert!(log_of(harness, &run).contains("broken"));
    // The output of a failed run is never handed over.
    let finished = backend.finish_run(&run, true).await.unwrap();
    assert_eq!(
        finished,
        RunFinished {
            status,
            output: OutputTree::None
        }
    );
    assert!(!output_path.exists());
    backend.remove_run(&run).await.unwrap();
}

pub async fn ends_a_run_at_its_time_limit<B: Backend>(backend: &B, harness: &Harness) {
    let mut spec = harness.run_spec("echo started; sleep 300");
    spec.timeout = openseat_types::units::Duration::from_secs(2);
    let run = backend.start_run(spec).await.unwrap();
    let started = Instant::now();
    let status = wait_ended(backend, &run, LIMIT).await;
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
    assert!(started.elapsed() >= Duration::from_millis(1500));
    let finished = backend.finish_run(&run, true).await.unwrap();
    assert_eq!(finished.output, OutputTree::None);
    backend.remove_run(&run).await.unwrap();
}

pub async fn stops_a_run<B: Backend>(backend: &B, harness: &Harness) {
    let run = backend
        .start_run(harness.run_spec("echo started; sleep 300"))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(backend.run_status(&run).await.unwrap(), RunStatus::Running);
    assert!(
        backend.remove_run(&run).await.is_err(),
        "a run that is going is not removed"
    );
    backend
        .stop_run(&run, Duration::from_secs(2))
        .await
        .expect("the run is stopped");
    let status = wait_ended(backend, &run, LIMIT).await;
    // A stopped run never reads as a success with an exit code of 0: the
    // Hub records the cancellation before it stops the run, and must not
    // publish what a stopped run left.
    assert!(
        matches!(
            status,
            RunStatus::Ended { end, exit_code }
                if end != RunEnd::Success && exit_code != Some(0)
        ),
        "{status:?}"
    );
    backend
        .stop_run(&run, Duration::ZERO)
        .await
        .expect("stopping twice is fine");
    let finished = backend.finish_run(&run, false).await.unwrap();
    assert_eq!(finished.output, OutputTree::None);
    backend.remove_run(&run).await.unwrap();
}

/// The clock that counts from boot, as the Hub counts a deadline on it.
pub(super) fn boot_now() -> Duration {
    let at = rustix::time::clock_gettime(rustix::time::ClockId::Boottime);
    Duration::new(
        u64::try_from(at.tv_sec).unwrap_or(0),
        u32::try_from(at.tv_nsec).unwrap_or(0),
    )
}

/// The grace a Hub gives with a deadline: the smallest `cluster.run_grace`.
pub(super) const DEADLINE_GRACE: Duration = Duration::from_secs(120);

/// The moving deadline of a run has one meaning on every kind (C79, C91,
/// C101, C112). A kind that says it stops a run at a deadline
/// (`moving_deadline`): a run whose deadline comes ends `Deadline`, within
/// the stop's time of it; a deadline moved on before it comes is the new
/// one, and the run goes on past the first; a run that ends by itself
/// before its deadline keeps its own end. A kind that does not say so
/// takes a deadline and does nothing with it: the run goes on, and the
/// Hub, which asks nothing of such a kind, records it as having none.
pub async fn ends_a_run_at_its_moving_deadline<B: Backend>(backend: &B, harness: &Harness) {
    let moves = backend.capabilities().moving_deadline;
    let ahead = |seconds: u64| boot_now() + Duration::from_secs(seconds);

    // A run that goes on.
    let run = backend
        .start_run(harness.run_spec("echo started; sleep 300"))
        .await
        .unwrap();
    backend
        .move_run_deadline(&run, ahead(4), DEADLINE_GRACE)
        .await
        .expect("a deadline is taken");
    let set_at = Instant::now();
    if moves {
        let status = wait_ended(backend, &run, LIMIT).await;
        let took = set_at.elapsed();
        assert!(
            matches!(
                status,
                RunStatus::Ended {
                    end: RunEnd::Deadline,
                    ..
                }
            ),
            "a run at its deadline ends `Deadline`, not {status:?}"
        );
        // Within the deadline's second, and the stop: the shim's grace of
        // five seconds, or the unit's stop time, and what a look takes.
        assert!(
            took >= Duration::from_secs(2) && took <= Duration::from_secs(25),
            "a deadline 4 s ahead ended the run after {took:?}"
        );
    } else {
        tokio::time::sleep(Duration::from_secs(6)).await;
        assert_eq!(
            backend.run_status(&run).await.unwrap(),
            RunStatus::Running,
            "a kind that has no moving deadline does not stop a run at one"
        );
        backend
            .stop_run(&run, Duration::from_secs(2))
            .await
            .unwrap();
        wait_ended(backend, &run, LIMIT).await;
    }
    backend.finish_run(&run, false).await.unwrap();
    backend.remove_run(&run).await.unwrap();

    // A deadline moved on before it comes: the run is not stopped at the
    // first, and is at the second.
    let run = backend
        .start_run(harness.run_spec("echo started; sleep 300"))
        .await
        .unwrap();
    backend
        .move_run_deadline(&run, ahead(4), DEADLINE_GRACE)
        .await
        .unwrap();
    backend
        .move_run_deadline(&run, ahead(20), DEADLINE_GRACE)
        .await
        .unwrap();
    let moved_at = Instant::now();
    tokio::time::sleep(Duration::from_secs(8)).await;
    assert_eq!(
        backend.run_status(&run).await.unwrap(),
        RunStatus::Running,
        "the run is not stopped at the deadline that was moved on"
    );
    if moves {
        let status = wait_ended(backend, &run, LIMIT).await;
        let took = moved_at.elapsed();
        assert!(
            matches!(
                status,
                RunStatus::Ended {
                    end: RunEnd::Deadline,
                    ..
                }
            ),
            "{status:?}"
        );
        assert!(
            took >= Duration::from_secs(16) && took <= Duration::from_secs(45),
            "a deadline 20 s ahead ended the run after {took:?}"
        );
    } else {
        backend
            .stop_run(&run, Duration::from_secs(2))
            .await
            .unwrap();
        wait_ended(backend, &run, LIMIT).await;
    }
    backend.finish_run(&run, false).await.unwrap();
    backend.remove_run(&run).await.unwrap();

    // A run that ends by itself before its deadline keeps its own end.
    let run = backend
        .start_run(harness.run_spec("echo done"))
        .await
        .unwrap();
    backend
        .move_run_deadline(&run, ahead(100), DEADLINE_GRACE)
        .await
        .unwrap();
    let status = wait_ended(backend, &run, LIMIT).await;
    assert_eq!(
        status,
        RunStatus::Ended {
            end: RunEnd::Success,
            exit_code: Some(0)
        },
        "a run that ended by itself is not a deadline's"
    );
    backend.finish_run(&run, false).await.unwrap();
    backend.remove_run(&run).await.unwrap();
}

pub async fn refuses_an_output_with_a_link<B: Backend>(backend: &B, harness: &Harness) {
    let spec =
        harness.run_spec("echo ok > \"$OUT/index.html\"; ln -s /etc/passwd \"$OUT/passwd.html\"");
    let output_path = spec.output_path.clone().unwrap();
    let run = backend.start_run(spec).await.unwrap();
    let status = wait_ended(backend, &run, LIMIT).await;
    assert!(matches!(
        status,
        RunStatus::Ended {
            end: RunEnd::Success,
            ..
        }
    ));
    let finished = backend.finish_run(&run, true).await.unwrap();
    assert!(
        matches!(&finished.output, OutputTree::Refused { reason } if reason.contains("passwd.html")),
        "{finished:?}"
    );
    assert!(!output_path.exists(), "a refused output is removed");
    backend.remove_run(&run).await.unwrap();
}

/// What an output may not hold (piece 4.3-H): a named pipe, a file with
/// the set-user-id bit, a file with a second hard link, a link that leads
/// out. Each is refused, the refusal names the entry, the output is
/// removed, and nothing outside it is touched.
/// An entry an output may not hold, which a workload attempts to make.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hostile {
    /// A named pipe.
    Fifo,
    /// A file with its set-user-id bit.
    SetId,
    /// A file with a second name.
    HardLink,
    /// A symbolic link that leads out of the output.
    LinkOut,
}

impl Hostile {
    pub const ALL: [Hostile; 4] = [
        Hostile::Fifo,
        Hostile::SetId,
        Hostile::HardLink,
        Hostile::LinkOut,
    ];

    /// How the case names it.
    pub const fn name(self) -> &'static str {
        match self {
            Hostile::Fifo => "a named pipe",
            Hostile::SetId => "a set-user-id file",
            Hostile::HardLink => "a hard link",
            Hostile::LinkOut => "a link that leads out",
        }
    }
}

/// What the hostile-output case found of one entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostileFound {
    /// The workload made it, and the output was refused naming it.
    Refused,
    /// The kind prevented the workload from making it (one `prevented`
    /// allows); the output without it was published.
    Prevented,
}

/// The line the workload writes when the entry was made, and when not.
const MADE: &str = "hostile-entry: made";
const NOT_MADE: &str = "hostile-entry: not made";

/// Each hostile entry attempted by a workload that never fails for it
/// and says in its log whether the attempt made the entry (checked by a
/// test of the entry, not by the command's status). Made, the output is
/// refused naming it; not made, the kind prevented it: allowed only for
/// the entries in `prevented`, which the kind's design forbids a workload
/// to make (the `systemd` unit's `RestrictSUIDSGID=` forbids a set-user-id
/// file), and then the output without it is published. An entry the
/// kind's design lets a workload make that was not made fails the case,
/// with the log. Answers what was found of each.
pub async fn refuses_a_hostile_output<B: Backend>(
    backend: &B,
    harness: &Harness,
    prevented: &[Hostile],
) -> Vec<(Hostile, HostileFound)> {
    let victim = harness.layout().data_dir().join("conformance-victim");
    std::fs::write(&victim, "keep me\n").unwrap();
    let mut found = Vec::new();
    for hostile in Hostile::ALL {
        let what = hostile.name();
        // The attempt, then the test that tells whether the entry is there
        // as asked; errors go to the log. The entries' names match no word
        // a refusal may use of another entry (R15).
        let (attempt, made, names): (String, &str, &[&str]) = match hostile {
            Hostile::Fifo => (
                "mkfifo \"$OUT/qx-fifo-7\"".to_owned(),
                "test -p \"$OUT/qx-fifo-7\"",
                &["qx-fifo-7"],
            ),
            Hostile::SetId => (
                "echo x > \"$OUT/qx-setid-7\"; chmod 4755 \"$OUT/qx-setid-7\"".to_owned(),
                "test -u \"$OUT/qx-setid-7\"",
                &["qx-setid-7"],
            ),
            Hostile::HardLink => (
                "echo x > \"$OUT/qx-hard-a-7\"; ln \"$OUT/qx-hard-a-7\" \"$OUT/qx-hard-b-7\""
                    .to_owned(),
                "test \"$OUT/qx-hard-a-7\" -ef \"$OUT/qx-hard-b-7\"",
                &["qx-hard-a-7", "qx-hard-b-7"],
            ),
            Hostile::LinkOut => (
                format!("ln -s '{}' \"$OUT/qx-link-7.html\"", victim.display()),
                "test -L \"$OUT/qx-link-7.html\"",
                &["qx-link-7.html"],
            ),
        };
        let script = format!(
            "echo ok > \"$OUT/index.html\"\n{{ {attempt}; }} || echo \"the attempt failed: $?\"\n\
             if {made}; then echo '{MADE}'; else echo '{NOT_MADE}'; fi\nexit 0\n"
        );
        let spec = harness.run_spec(&script);
        let output_path = spec.output_path.clone().unwrap();
        let run = backend.start_run(spec).await.unwrap();
        let status = wait_ended(backend, &run, LIMIT).await;
        let finished = backend.finish_run(&run, true).await.unwrap();
        // Read once finishing has taken in all the log (R15).
        let log = log_of(harness, &run);
        assert!(
            matches!(
                status,
                RunStatus::Ended {
                    end: RunEnd::Success,
                    ..
                }
            ),
            "{what}: the workload never fails for the attempt, yet it ended {status:?}; log: {log}"
        );
        if log.contains(MADE) {
            assert!(
                matches!(
                    &finished.output,
                    OutputTree::Refused { reason } if names.iter().any(|n| reason.contains(n))
                ),
                "{what}: made by the workload, so the output is refused naming it: {finished:?}; \
                 log: {log}"
            );
            assert!(!output_path.exists(), "{what}: a refused output is removed");
            found.push((hostile, HostileFound::Refused));
        } else if log.contains(NOT_MADE) {
            assert!(
                prevented.contains(&hostile),
                "{what}: the workload could not make it, though this kind's design lets a \
                 workload make it (only {prevented:?} may be prevented); log: {log}"
            );
            let OutputTree::Accepted { path, .. } = &finished.output else {
                panic!(
                    "{what}: prevented by the kind, so the output without it is published: \
                     {finished:?}; log: {log}"
                );
            };
            // The published tree holds the page, and of the attempt at
            // most what the kind let the workload make before it prevented
            // the entry (a plain file whose set-user-id bit was refused):
            // nothing hostile, by the entry's property, not by its name.
            // Nothing of the kind's copy is hostile either (R15).
            let mut entries: Vec<String> = Vec::new();
            for entry in std::fs::read_dir(path).unwrap() {
                let entry = entry.unwrap();
                let name = entry.file_name().to_string_lossy().into_owned();
                let meta = std::fs::symlink_metadata(entry.path()).unwrap();
                let kind = meta.file_type();
                assert!(
                    kind.is_file() || kind.is_dir(),
                    "{what}: `{name}` in the published tree is a {kind:?}; log: {log}"
                );
                assert_eq!(
                    meta.mode() & 0o7000,
                    0,
                    "{what}: `{name}` in the published tree has a special bit: {:o}; log: {log}",
                    meta.mode()
                );
                if kind.is_file() {
                    assert_eq!(
                        meta.nlink(),
                        1,
                        "{what}: `{name}` in the published tree has another name; log: {log}"
                    );
                }
                entries.push(name);
            }
            entries.sort();
            assert!(
                entries.iter().any(|e| e == "index.html")
                    && entries
                        .iter()
                        .all(|e| e == "index.html" || names.contains(&e.as_str())),
                "{what}: the published tree holds the page and at most what is left of the \
                 attempt: {entries:?}; log: {log}"
            );
            found.push((hostile, HostileFound::Prevented));
        } else {
            panic!("{what}: the workload's log says nothing of the attempt: {log}");
        }
        backend.remove_run(&run).await.unwrap();
    }
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep me\n");
    let _ = std::fs::remove_file(&victim);
    found
}

pub async fn drops_an_output_that_is_not_kept<B: Backend>(backend: &B, harness: &Harness) {
    let spec = harness.run_spec("echo ok > \"$OUT/index.html\"");
    let output_path = spec.output_path.clone().unwrap();
    let run = backend.start_run(spec).await.unwrap();
    wait_ended(backend, &run, LIMIT).await;
    let finished = backend.finish_run(&run, false).await.unwrap();
    assert_eq!(finished.output, OutputTree::None);
    assert!(!output_path.exists());
    backend.remove_run(&run).await.unwrap();
}

pub async fn knows_nothing_of_a_run_it_never_had<B: Backend>(backend: &B) {
    let run = RunRef {
        run_id: RunId::new(),
        instance_id: InstanceId::new(),
    };
    assert_eq!(backend.run_status(&run).await.unwrap(), RunStatus::Lost);
    backend.stop_run(&run, Duration::ZERO).await.unwrap();
    backend.remove_run(&run).await.unwrap();
}

/// Where a run may wait for the test to let it end (C139(9)): a file the
/// run sees at `inside` and the test makes at `host`, by the run's
/// instance id. A kind with a directory the Hub writes and the run reads
/// (the `podman` kind's Hub socket directory) gives one.
pub struct Gate<'a> {
    pub inside: &'a (dyn Fn(&InstanceId) -> String + Sync),
    pub host: &'a (dyn Fn(&InstanceId) -> std::path::PathBuf + Sync),
}

/// A run goes on while no Hub is there, and a new backend object reads
/// how it ended. With a `gate`, the run ends only once the test opens it,
/// after the new object has seen the run going, so that a slow
/// establishment of the new object cannot outrun it (C139(9)); without
/// one, it ends 2 s after it starts.
pub async fn outlives_the_backend_object<B: Backend>(
    make: impl Fn() -> B,
    harness: &Harness,
    gate: Option<&Gate<'_>>,
) {
    let first = make();
    let mut spec = harness.run_spec("");
    let script = match gate {
        None => "sleep 2; echo late > \"$OUT/index.html\"".to_owned(),
        Some(gate) => format!(
            "i=0; while [ ! -e '{at}' ] && [ $i -lt 500 ]; do sleep 0.2; i=$((i+1)); done; \
             [ -e '{at}' ] || {{ echo 'the gate was never opened'; exit 9; }}; \
             echo late > \"$OUT/index.html\"",
            at = (gate.inside)(&spec.instance_id)
        ),
    };
    spec.command[2] = script;
    let run = first.start_run(spec).await.unwrap();
    assert_eq!(first.run_status(&run).await.unwrap(), RunStatus::Running);
    drop(first);
    let second = make();
    assert_eq!(second.run_status(&run).await.unwrap(), RunStatus::Running);
    let opened = gate.map(|gate| {
        let at = (gate.host)(&run.instance_id);
        std::fs::write(&at, b"").unwrap_or_else(|e| panic!("the gate {}: {e}", at.display()));
        at
    });
    let status = wait_ended(&second, &run, LIMIT).await;
    if let Some(at) = opened {
        let _ = std::fs::remove_file(at);
    }
    assert_eq!(
        status,
        RunStatus::Ended {
            end: RunEnd::Success,
            exit_code: Some(0)
        },
        "{}",
        std::fs::read_to_string(run_log(harness.layout(), run.run_id)).unwrap_or_default()
    );
    let finished = second.finish_run(&run, true).await.unwrap();
    assert!(matches!(
        finished.output,
        OutputTree::Accepted { files: 1, .. }
    ));
    second.remove_run(&run).await.unwrap();
}
