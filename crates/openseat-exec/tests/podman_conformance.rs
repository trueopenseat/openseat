//! The conformance suite on the `podman` kind, with a real Podman (piece
//! 4.3-F, the job `podman`). Skipped, saying so, unless
//! `OPENSEAT_PODMAN_CONFIG` names a Hub configuration with a `podman`
//! entry whose host has the set-up (`scripts/podman-tests.sh` makes one).
//! It runs as the Hub's user, which may reach the runtime's socket.
//!
//! *   `OPENSEAT_PODMAN_CONFIG`: the `hub.toml`; its first `podman` entry
//!     and its `[[images]]` are used, and its data directory.
//! *   `OPENSEAT_PODMAN_PYTHON`: the Python 3 inside the first image
//!     (default `/usr/local/bin/python3`).
//!
//! The test names the first image in each instance's and run's spec
//! ([`WithImage`]), as the deployer does from the version's record. The suite's spaces are new ids: as
//! the Hub's store holds a space before anything of it starts, the test's
//! records are told of each space before its start.
//!
//! What must hold: the lifecycle cases, adoption by a second backend
//! object, and every protection `Tested` (`survives_hub_restart`
//! `Derived`) and not violated by the suite's own attempts.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use openseat_exec::backend::{
    Backend, Capabilities, Check, EnvironmentRef, EnvironmentSpec, Established, FoundImage,
    HubSocketPlace, InstanceRef, LastEstablished, ListedInstance, LogSink, ProbeResult, Protection,
    RunRef, Status,
};
use openseat_exec::conformance::protections::{self, Outcome};
use openseat_exec::conformance::{Harness, lifecycle};
use openseat_exec::logs::LogStream;
use openseat_exec::podman::PodmanBackend;
use openseat_exec::podman::establish::Target;
use openseat_exec::podman::kind::{ALLOW_REFUSED, Settings};
use openseat_exec::set::MemoryRecords;
use openseat_types::config::{BackendKind, HubConfig};
use openseat_types::error::Result;
use openseat_types::helper_protocol::ProbeCheck;
use openseat_types::helper_protocol::ProbeOutcome;
use openseat_types::id::{InstanceId, SpaceId};
use openseat_types::spec::{InstanceSpec, RunFinished, RunSpec, RunStatus};
use tokio::net::UnixStream;

/// The kind, with the first image named in every instance's spec.
struct WithImage {
    inner: PodmanBackend,
    records: Arc<MemoryRecords>,
    image: String,
}

impl Backend for WithImage {
    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }
    async fn prepare(&self, spec: EnvironmentSpec, log: LogSink) -> Result<EnvironmentRef> {
        self.inner.prepare(spec, log).await
    }
    async fn start(&self, mut spec: InstanceSpec) -> Result<InstanceRef> {
        spec.image.get_or_insert_with(|| self.image.clone());
        self.records.add_space(spec.space_id);
        self.inner.start(spec).await
    }
    async fn stop(&self, instance: &InstanceRef, grace: Duration) -> Result<()> {
        self.inner.stop(instance, grace).await
    }
    async fn list(&self) -> Result<Vec<ListedInstance>> {
        self.inner.list().await
    }
    async fn status(&self, instance: &InstanceRef) -> Result<Status> {
        self.inner.status(instance).await
    }
    async fn probe(&self, instance: &InstanceRef, check: &Check) -> ProbeResult {
        self.inner.probe(instance, check).await
    }
    async fn connect(&self, instance: &InstanceRef) -> Result<UnixStream> {
        self.inner.connect(instance).await
    }
    async fn logs(&self, instance: &InstanceRef, from: u64, follow: bool) -> Result<LogStream> {
        self.inner.logs(instance, from, follow).await
    }
    async fn prepare_space(&self, space: SpaceId) -> Result<PathBuf> {
        self.records.add_space(space);
        self.inner.prepare_space(space).await
    }
    async fn remove_space(&self, space: SpaceId) -> Result<()> {
        self.inner.remove_space(space).await
    }
    async fn start_run(&self, mut spec: RunSpec) -> Result<RunRef> {
        spec.image.get_or_insert_with(|| self.image.clone());
        self.records.add_space(spec.space_id);
        self.inner.start_run(spec).await
    }
    async fn run_status(&self, run: &RunRef) -> Result<RunStatus> {
        self.inner.run_status(run).await
    }
    async fn run_was_started(&self, run: &RunRef) -> Option<bool> {
        self.inner.run_was_started(run).await
    }
    async fn stop_run(&self, run: &RunRef, grace: Duration) -> Result<()> {
        self.inner.stop_run(run, grace).await
    }
    async fn finish_run(&self, run: &RunRef, keep_output: bool) -> Result<RunFinished> {
        self.inner.finish_run(run, keep_output).await
    }
    async fn remove_run(&self, run: &RunRef) -> Result<()> {
        self.inner.remove_run(run).await
    }
    async fn hub_socket_dir(
        &self,
        space: SpaceId,
        instance: &InstanceId,
    ) -> Result<HubSocketPlace> {
        self.inner.hub_socket_dir(space, instance).await
    }
    async fn remove_hub_socket_dir(&self, instance: &InstanceId) -> Result<()> {
        self.inner.remove_hub_socket_dir(instance).await
    }
    async fn hub_socket_dirs(&self) -> Result<Vec<InstanceId>> {
        self.inner.hub_socket_dirs().await
    }
    async fn space_data_empty(&self, space: SpaceId) -> Result<bool> {
        self.inner.space_data_empty(space).await
    }
    async fn hand_over_space(&self, space: SpaceId) -> Result<()> {
        self.inner.hand_over_space(space).await
    }
    async fn take_space(&self, space: SpaceId) -> Result<PathBuf> {
        self.inner.take_space(space).await
    }
    async fn establish(&self) -> Result<Capabilities> {
        self.inner.establish().await
    }
    async fn housekeeping(&self) -> Result<()> {
        self.inner.housekeeping().await
    }
    fn kind_version(&self) -> String {
        self.inner.kind_version()
    }
    async fn establish_needed(&self, last: Option<LastEstablished>) -> bool {
        self.inner.establish_needed(last).await
    }
    fn attempts(&self) -> Option<Vec<ProbeCheck>> {
        self.inner.attempts()
    }
    async fn images(&self) -> Result<Vec<FoundImage>> {
        self.inner.images().await
    }
}

struct Real {
    settings: Settings,
    records: Arc<MemoryRecords>,
    python: String,
}

impl Real {
    /// The configuration `OPENSEAT_PODMAN_CONFIG` names, or `None` (and
    /// a line saying the test is skipped).
    fn read() -> Option<Real> {
        let Some(path) = std::env::var_os("OPENSEAT_PODMAN_CONFIG") else {
            eprintln!(
                "skipped: OPENSEAT_PODMAN_CONFIG names no configuration with a `podman` entry \
                 (scripts/podman-tests.sh runs this test with one)"
            );
            return None;
        };
        let text = std::fs::read_to_string(&path).expect("OPENSEAT_PODMAN_CONFIG is readable");
        let config =
            HubConfig::parse(&text).expect("OPENSEAT_PODMAN_CONFIG is a valid configuration");
        let entry = config
            .backends
            .iter()
            .find(|b| b.kind == BackendKind::Podman)
            .expect("the configuration has a `podman` entry");
        let settings = Settings {
            name: entry.name.clone(),
            podman: entry
                .podman_settings()
                .expect("the `podman` entry has its settings"),
            images: config.images.clone(),
            layout: openseat_exec::kinds::layout(&config),
            bundle_limits: openseat_shim::Limits {
                max_bytes: config.limits.bundle_size.as_bytes(),
                max_entries: u64::from(config.limits.bundle_files),
                max_depth: openseat_shim::DEPTH_CEILING,
            },
            keys_dir: config.server.keys_dir.clone(),
            observe: false,
            builds: openseat_exec::env::BuildSettings {
                backend: "podman".into(),
                allowed_hosts: config.repositories.allowed_hosts.clone(),
                timeout: config.builds.timeout.as_std(),
                ..openseat_exec::env::BuildSettings::default()
            },
            slots: openseat_exec::env::BuildSlots::new(2),
            build_limits: openseat_exec::podman::kind::build_limits(&config.builds),
            output_limits: openseat_exec::runs::OutputLimits::default(),
        };
        assert!(
            !settings.images.is_empty(),
            "the configuration has no [[images]] entry"
        );
        Some(Real {
            settings,
            records: Arc::new(MemoryRecords::new()),
            python: std::env::var("OPENSEAT_PODMAN_PYTHON")
                .unwrap_or_else(|_| "/usr/local/bin/python3".to_owned()),
        })
    }

    /// The suite's harness, with the kind's rule for where an instance's
    /// paths are (its own copy of the bundle, its runtime directory under
    /// the kind's runtime root).
    fn harness(&self) -> Harness {
        let kind = Arc::new(PodmanBackend::installed(
            self.settings.clone(),
            self.records.clone(),
        ));
        Harness::new(&self.settings.layout, &self.python)
            .expect("the Hub's data directory is writable")
            .with_instance_paths(Arc::new(move |spec, path| {
                kind.path_in_instance(spec, path)
            }))
            .with_runtime_env(Arc::new(set_by_podman))
    }

    fn backend(&self) -> WithImage {
        WithImage {
            inner: PodmanBackend::installed(self.settings.clone(), self.records.clone()),
            records: self.records.clone(),
            image: self.settings.images[0].reference.clone(),
        }
    }
}

/// [4.3-F] The conformance suite passes, `protections` included: every
/// protection `Tested` but `survives_hub_restart`, which is `Derived`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_podman_backend_passes_the_conformance_suite() {
    let Some(real) = Real::read() else {
        return;
    };
    let backend = real.backend();
    let caps = backend
        .establish()
        .await
        .expect("the backend is established");
    for report in &caps.protections {
        if report.protection == Protection::SurvivesHubRestart {
            assert!(
                matches!(report.instances, Established::Derived { .. }),
                "{report:?}"
            );
        } else {
            assert_eq!(report.instances, Established::Tested, "{report:?}");
        }
    }
    let harness = real.harness();
    lifecycle::run_all(&backend, &harness).await;
    // A second backend object, as after a Hub restart: established from
    // the first one's record (C83), as a Hub's next start is, so that it
    // starts no probe.
    let last = LastEstablished {
        hub_version: openseat_types::VERSION.to_owned(),
        kind_version: backend.kind_version(),
        capabilities: caps.clone(),
    };
    let second = || {
        let b = real.backend();
        let needed = futures_lite_block_on(b.establish_needed(Some(last.clone())));
        futures_lite_block_on(b.establish()).expect("the second backend object is established");
        assert!(
            !needed,
            "a second object with nothing changed takes the record"
        );
        b
    };
    lifecycle::adopts_after_restart(second, &harness).await;
    for (protection, outcome) in protections::check_all(&backend, second, &harness).await {
        assert!(
            !matches!(outcome, Outcome::Violated(_)),
            "`{protection}`: {outcome:?}"
        );
        assert_eq!(outcome, Outcome::Verified, "`{protection}`");
    }
}

/// [4.3-F] A Hub start with nothing changed launches no probe container:
/// the record is taken and the protections are the record's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_with_nothing_changed_takes_the_record() {
    let Some(real) = Real::read() else {
        return;
    };
    let first = real.backend();
    let caps = first.establish().await.expect("the backend is established");
    let inputs_first = first.inner.record_inputs().await;
    // C134(5): a record with an answer not `Tested` or `Derived` is never
    // taken; say so rather than blame the key.
    let unsettled: Vec<String> = caps
        .protections
        .iter()
        .filter(|r| {
            !matches!(
                r.instances,
                openseat_exec::Established::Tested | openseat_exec::Established::Derived { .. }
            )
        })
        .map(|r| format!("{}: {:?}", r.protection, r.instances))
        .collect();
    assert!(
        unsettled.is_empty(),
        "the first establishment left answers that are tried again at every start: {unsettled:?}"
    );
    let last = LastEstablished {
        hub_version: openseat_types::VERSION.to_owned(),
        kind_version: first.kind_version(),
        capabilities: caps.clone(),
    };
    let second = real.backend();
    if second.establish_needed(Some(last.clone())).await {
        // Which input of the key differs between the two reads.
        let inputs_second = second.inner.record_inputs().await;
        panic!(
            "a second start with nothing changed would probe again.\n  key of the first: {}\n  \
             inputs of the first: {inputs_first:#?}\n  inputs now: {inputs_second:#?}",
            last.kind_version
        );
    }
    let again = second
        .establish()
        .await
        .expect("established from the record");
    assert_eq!(again.protections, caps.protections);
    assert!(second.attempts().is_none(), "no probe ran");
}

/// [F19, deviation 12] What the `podman` kind adds inside an instance:
/// the environment file is gone once the workload runs (the shim read
/// and removed it), the workload's file mode mask is the shim's
/// `WORKLOAD_MASK` (C95), not the body's, and the image's set-user-id
/// program keeps the workload's effective id.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_environment_file_is_gone_and_the_mask_is_the_workloads() {
    let Some(real) = Real::read() else {
        return;
    };
    let backend = real.backend();
    backend
        .establish()
        .await
        .expect("the backend is established");
    let harness = real.harness();
    let instance = backend.start(harness.spec(&[])).await.expect("start");
    openseat_exec::conformance::wait_ready(&backend, &instance, Duration::from_secs(30)).await;
    let env = format!(
        "{}/i/{}/env",
        openseat_types::podman::RUN_ROOT,
        instance.instance_id
    );
    let read =
        openseat_exec::conformance::http_get(&backend, &instance, &format!("/read?path={env}"))
            .await
            .expect("an answer");
    let mask = openseat_exec::conformance::http_get(&backend, &instance, "/umask")
        .await
        .expect("an answer");
    // The image's set-user-id root program (tests/images): no effective
    // id of its owner.
    let ids = openseat_exec::conformance::http_get(
        &backend,
        &instance,
        "/exec?path=/usr/local/bin/id-setuid",
    )
    .await
    .expect("an answer");
    backend
        .stop(&instance, Duration::from_secs(5))
        .await
        .expect("stop");
    assert!(
        read.0 != 200 && read.1.contains("FileNotFoundError"),
        "the environment file is still there: {read:?}"
    );
    assert_eq!(mask, (200, "0007".to_owned()));
    let found: Vec<&str> = ids.1.split_whitespace().collect();
    assert!(
        ids.0 == 200 && found.len() == 2 && found[0] == found[1] && found[1] != "0",
        "the set-user-id program changed its effective id: {ids:?}"
    );
}

/// The variables the `podman` kind's runtime sets itself (C134(9),
/// C137(7)): `PATH` and `LANG` from the image, `HOME` the working
/// directory (C93, C127(6)), Podman's `container` and `HOSTNAME`. Present
/// with a value of their own they are not the Hub's; with the Hub's very
/// value they are inherited. `LANG` and `TERM` take common values, which
/// say nothing.
fn set_by_podman(name: &str, value: &str, hub: &str) -> bool {
    match name {
        "LANG" | "TERM" | "container" => true,
        "PATH" | "HOME" | "HOSTNAME" => value != hub,
        _ => false,
    }
}

/// Runs a future to its end on a thread of its own: the second backend
/// object of the protection cases is made inside the suite's runtime.
fn futures_lite_block_on<F: std::future::Future + Send>(future: F) -> F::Output
where
    F::Output: Send,
{
    std::thread::scope(|s| {
        s.spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a runtime")
                .block_on(future)
        })
        .join()
        .expect("the establishment's thread")
    })
}

/// [C135] The two halves of the allowed network's check on a real host:
/// `OPENSEAT_PODMAN_EXPECT_REACH=none` with the address rules in force
/// (nothing reached, `network_policy` tested, `allow` not refused) and
/// `=reach` with them removed (a listener the Hub opened on an address of
/// the host is reached, `allow` refused). Each target and what the probe
/// got are printed either way; without the variable nothing is asserted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_allowed_network_is_judged_as_the_rules_say() {
    let Some(real) = Real::read() else {
        return;
    };
    let backend = real.backend();
    let caps = backend
        .establish()
        .await
        .expect("the backend is established");
    let attempt = backend
        .attempts()
        .unwrap_or_default()
        .into_iter()
        .find(|c| c.name == "allow-reach")
        .expect("the allowed network was probed");
    let policy = caps
        .protections
        .iter()
        .find(|r| r.protection == Protection::NetworkPolicy)
        .expect("network_policy is reported")
        .instances
        .clone();
    let note = caps.note.clone().unwrap_or_default();
    eprintln!("allow-reach: {:?}: {}", attempt.outcome, attempt.detail);
    eprintln!("network_policy: {policy:?}");
    eprintln!("allow refused: {}", note.contains(ALLOW_REFUSED));
    match std::env::var("OPENSEAT_PODMAN_EXPECT_REACH").as_deref() {
        Ok("none") => {
            assert_eq!(attempt.outcome, ProbeOutcome::Refused, "{}", attempt.detail);
            assert_eq!(policy, Established::Tested);
            assert!(!note.contains(ALLOW_REFUSED), "{note}");
        }
        Ok("reach") => {
            assert_eq!(attempt.outcome, ProbeOutcome::Allowed, "{}", attempt.detail);
            // Read by the kind of each target, as the kind wrote it.
            assert!(
                !Target::Listener.reached_in(&attempt.detail).is_empty(),
                "a listener the Hub opened on an address of the host is reached: {}",
                attempt.detail
            );
            assert!(note.contains(ALLOW_REFUSED), "{note}");
        }
        _ => eprintln!("OPENSEAT_PODMAN_EXPECT_REACH is not set: nothing asserted"),
    }
}

/// One check of piece 4.3-G for `tests/research/podman-43f.sh`, which
/// prints each as an `F43` line. On a line of its own: under
/// `--nocapture` the harness's `test … ` may stand before it.
fn check_line(name: &str, detail: &str) {
    println!("\nF43-CHECK|{name}|{}", detail.replace('\n', " "));
}

/// A check that failed, with what is needed to mend it from the job's log
/// alone; then the test ends.
fn check_failed(name: &str, detail: &str) -> ! {
    println!("\nF43-FAILED|{name}|{}", detail.replace('\n', " "));
    panic!("{name}: {detail}");
}

/// [4.3-G] On a real Podman: the configured image is present and passes
/// its self-test (its platform is the host's architecture); a small
/// Python environment is built in it through the relay and the proxy,
/// finished read-only, recorded and reused; its removal removes it; an
/// image the runtime does not hold has no id, and nothing is pulled.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn images_and_a_python_build_on_the_real_podman() {
    use openseat_exec::backend::Environments;
    let Some(real) = Real::read() else {
        return;
    };
    let backend = PodmanBackend::installed(real.settings.clone(), real.records.clone());
    backend
        .establish()
        .await
        .expect("the backend is established");
    // The builds' own probes (C138(7)).
    let attempts = backend.attempts().unwrap_or_default();
    let shaped: Vec<String> = attempts
        .iter()
        .filter(|a| a.name.starts_with("build-"))
        .map(|a| format!("{} {:?}: {}", a.name, a.outcome, a.detail))
        .collect();
    let builds_ok = backend.capabilities().protections.iter().all(|r| {
        matches!(
            r.builds,
            openseat_exec::Established::Tested | openseat_exec::Established::Derived { .. }
        )
    });
    if shaped.is_empty() || !builds_ok {
        check_failed(
            "BUILD-PROBES",
            &format!(
                "the builds' protections: {:?}; their attempts: {}",
                backend
                    .capabilities()
                    .protections
                    .iter()
                    .map(|r| (r.protection, r.builds.clone()))
                    .collect::<Vec<_>>(),
                shaped.join("; ")
            ),
        );
    }
    check_line(
        "BUILD-PROBES",
        &format!(
            "{} attempts shaped as a build, every protection present",
            shaped.len()
        ),
    );
    let found = match backend.images().await {
        Ok(found) => found,
        Err(e) => check_failed(
            "IMG-PRESENT",
            &format!("the images cannot be examined: {e}"),
        ),
    };
    let Some(image) = found.first().cloned() else {
        check_failed("IMG-PRESENT", "no image is configured");
    };
    if image.id.is_none() {
        check_failed("IMG-PRESENT", &format!("{image:?}"));
    }
    check_line(
        "IMG-PRESENT",
        &format!("{} is {:?}", image.reference, image.id),
    );
    assert_eq!(
        image.state,
        openseat_types::api::images::ImageState::Usable,
        "IMG-SELFTEST: {image:?}"
    );
    let platform = image
        .platform
        .clone()
        .expect("a usable image has a platform");
    assert_eq!(
        platform.arch,
        std::env::consts::ARCH,
        "IMG-SELFTEST: {image:?}"
    );
    check_line("IMG-SELFTEST", &format!("{platform:?}"));

    let bundle = real.settings.layout.data_dir().join("env-43g-bundle");
    let _ = std::fs::remove_dir_all(&bundle);
    std::fs::create_dir_all(&bundle).expect("the bundle's directory is made");
    std::fs::write(bundle.join("uv.lock"), include_str!("fixtures/uv/uv.lock"))
        .expect("the lockfile is written");
    let use_ = openseat_exec::ImageUse {
        backend: real.settings.name.clone(),
        id: image.id.clone().unwrap(),
        platform,
        interpreters: image.interpreters.clone(),
        tools: image.tools.clone(),
        r_platform: None,
    };
    let plan = openseat_types::plan::EnvironmentPlan::PythonUv {
        lockfile: "uv.lock".into(),
        python: None,
    };
    let space = SpaceId::new();
    let spec = backend
        .plan_on_image(&plan, &bundle, space, &[], "b", &use_)
        .expect("ENV-BUILD: the environment is planned in the image");
    let lines = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let heard = lines.clone();
    let sink = openseat_exec::backend::LogSink::new(move |l| {
        heard.lock().unwrap().push(l.to_owned());
    });
    let built = backend.prepare(spec.clone(), sink.clone()).await;
    let log = lines.lock().unwrap().join("\n");
    let built = built.unwrap_or_else(|e| panic!("ENV-BUILD: {e}\nthe build's log:\n{log}"));
    assert!(!built.reused, "ENV-BUILD: {built:?}");
    check_line(
        "ENV-BUILD",
        &format!(
            "{} with {}",
            &spec.key[..12],
            spec.interpreter.path.display()
        ),
    );
    // Reused: maintenance found the tree the runtime user's and 0555, as
    // `finish-build` leaves it, and the Hub's record.
    let again = backend
        .prepare(spec.clone(), sink)
        .await
        .expect("ENV-RECORD: the environment is reused");
    assert!(again.reused, "ENV-RECORD: {again:?}");
    assert_eq!(
        backend.platform_changed(&spec.key),
        Some(false),
        "ENV-RECORD"
    );
    check_line("ENV-RECORD", "reused, finished read-only, recorded");
    backend
        .remove(&spec.key, None)
        .await
        .expect("ENV-REMOVE: the environment is removed");
    assert_eq!(backend.platform_changed(&spec.key), None, "ENV-REMOVE");
    check_line("ENV-REMOVE", "record and tree removed");
    let _ = std::fs::remove_dir_all(&bundle);

    // An image the runtime does not hold, as a second entry (the first
    // is also the maintenance image): no id, and a deployment naming it
    // fails with `backend.image_missing`; nothing is pulled (the script
    // looks at Podman's events).
    const ABSENT: &str = "localhost/openseat-absent-43g:1";
    let mut settings = real.settings.clone();
    let mut entry = settings.images[0].clone();
    entry.name = "absent".into();
    entry.reference = ABSENT.into();
    settings.images.push(entry);
    let absent = PodmanBackend::installed(settings, real.records.clone());
    if let Err(e) = absent.establish().await {
        check_failed(
            "IMG-MISSING",
            &format!("the backend is not established: {e}"),
        );
    }
    let found = match absent.images().await {
        Ok(found) => found,
        Err(e) => check_failed(
            "IMG-MISSING",
            &format!("the images cannot be examined: {e}"),
        ),
    };
    let Some(missing) = found.iter().find(|f| f.name == "absent") else {
        check_failed(
            "IMG-MISSING",
            &format!("the entry is not listed: {found:?}"),
        );
    };
    if missing.id.is_some() || missing.state != openseat_types::api::images::ImageState::Unusable {
        check_failed("IMG-MISSING", &format!("{missing:?}"));
    }
    let mut named = spec.clone();
    named.image = Some(ABSENT.into());
    match absent
        .prepare(named, openseat_exec::backend::LogSink::discard())
        .await
    {
        Err(e) if e.code == openseat_types::error::ErrorCode::BackendImageMissing => {
            check_line(
                "IMG-MISSING",
                &format!("no id; a deployment naming it: {}", e.code.as_str()),
            );
        }
        other => check_failed(
            "IMG-MISSING",
            &format!("a build naming the absent image ended otherwise: {other:?}"),
        ),
    }
}

/// [4.3-H] Runs on a real Podman, each case of the suite's runs as a check
/// of its own for `tests/research/podman-43f.sh` (`F43-CHECK` lines; a
/// case that panics leaves its check unreached, and its panic, with the
/// run's log, is in the job's log): a run that ends by itself with its
/// output handed over (RUN-SUCCESS), one that fails (RUN-FAIL), one cut
/// by its time limit (RUN-LIMIT), one stopped (RUN-CANCEL), one taken up
/// by a new backend object as after a restart of the Hub (RUN-RESTART),
/// outputs that hold what an output may not (RUN-OUTPUT-REFUSED), a log
/// bounded by the Hub (RUN-LOG-BOUND), and nothing left after removal
/// (RUN-REMOVED).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runs_on_the_real_podman() {
    use openseat_exec::conformance::runs;
    let Some(real) = Real::read() else {
        return;
    };
    let backend = real.backend();
    let caps = backend
        .establish()
        .await
        .expect("the backend is established");
    let harness = real.harness();
    let case = |name: &str| println!("\nF43-RUN-CASE|{name}");
    case("RUN-SUCCESS");
    runs::succeeds_and_hands_over_its_output(&backend, &harness).await;
    runs::finds_its_parameters_in_its_working_copy(&backend, &harness).await;
    runs::drops_an_output_that_is_not_kept(&backend, &harness).await;
    runs::knows_nothing_of_a_run_it_never_had(&backend).await;
    check_line(
        "RUN-SUCCESS",
        "a run ended by itself with 0, its output crossed out and the Hub's, its parameters in its copy",
    );
    case("RUN-FAIL");
    runs::reports_the_exit_code_of_a_failure(&backend, &harness).await;
    check_line(
        "RUN-FAIL",
        "a run that exited with 3 failed with 3, no output handed over",
    );
    case("RUN-LIMIT");
    runs::ends_a_run_at_its_time_limit(&backend, &harness).await;
    check_line(
        "RUN-LIMIT",
        "a run past its limit of 2 s ended as timed out",
    );
    case("RUN-CANCEL");
    runs::stops_a_run(&backend, &harness).await;
    check_line(
        "RUN-CANCEL",
        "a stopped run reads as stopped, never as a success",
    );
    case("RUN-OUTPUT-REFUSED");
    runs::refuses_an_output_with_a_link(&backend, &harness).await;
    runs::refuses_a_hostile_output(&backend, &harness).await;
    check_line(
        "RUN-OUTPUT-REFUSED",
        "a link out, a named pipe, a set-user-id file and a hard link: each refused by name",
    );
    case("RUN-RESTART");
    let last = LastEstablished {
        hub_version: openseat_types::VERSION.to_owned(),
        kind_version: backend.kind_version(),
        capabilities: caps.clone(),
    };
    let again = || {
        let b = real.backend();
        futures_lite_block_on(b.establish_needed(Some(last.clone())));
        futures_lite_block_on(b.establish()).expect("a new backend object is established");
        b
    };
    runs::outlives_the_backend_object(again, &harness).await;
    check_line(
        "RUN-RESTART",
        "a run went on while its backend object was gone; a new one read its end and output",
    );
    case("RUN-LOG-BOUND");
    let mut spec =
        harness.run_spec("head -c 70000000 /dev/zero | tr '\\0' x; echo; echo after the cut");
    spec.timeout = openseat_types::units::Duration::from_secs(300);
    let run = backend.start_run(spec).await.expect("the run starts");
    let status = runs::wait_ended(&backend, &run, Duration::from_secs(300)).await;
    let log = openseat_exec::runs::run_log(&real.settings.layout, run.run_id);
    let size = std::fs::metadata(&log).map(|m| m.len()).unwrap_or(0);
    let cap = openseat_exec::podman::kind::runs::RUN_LOG_CAP;
    let tail = std::fs::read(&log)
        .map(|b| String::from_utf8_lossy(&b[b.len().saturating_sub(300)..]).into_owned())
        .unwrap_or_default();
    if size <= cap || size > cap + 4096 || !tail.contains("cut here") {
        check_failed(
            "RUN-LOG-BOUND",
            &format!("the log has {size} bytes (cap {cap}); its end: {tail:?}; status {status:?}"),
        );
    }
    backend.finish_run(&run, false).await.expect("finished");
    backend.remove_run(&run).await.expect("removed");
    check_line(
        "RUN-LOG-BOUND",
        &format!("70 MB written, {size} bytes kept with the line that says so; {status:?}"),
    );
    case("RUN-REMOVED");
    let spec = harness.run_spec("echo ok > \"$OUT/index.html\"");
    let run = backend.start_run(spec).await.expect("the run starts");
    runs::wait_ended(&backend, &run, Duration::from_secs(60)).await;
    backend.finish_run(&run, true).await.expect("finished");
    backend.remove_run(&run).await.expect("removed");
    let left: Vec<String> = [
        openseat_types::podman::Trees::default()
            .run_i
            .join(run.instance_id.as_str()),
        openseat_types::podman::Trees::default()
            .run_h
            .join(run.instance_id.as_str()),
        real.settings.layout.run_scratch(run.run_id),
        real.settings
            .layout
            .data_dir()
            .join(openseat_exec::podman::kind::runs::RUNS_DIR)
            .join(run.run_id.to_string()),
    ]
    .iter()
    .filter(|p| std::fs::symlink_metadata(p).is_ok())
    .map(|p| p.display().to_string())
    .collect();
    let status = backend.run_status(&run).await;
    if !left.is_empty() || !matches!(status, Ok(RunStatus::Lost)) {
        check_failed(
            "RUN-REMOVED",
            &format!("left after removal: {left:?}; status now {status:?}"),
        );
    }
    check_line(
        "RUN-REMOVED",
        "no container, runtime or socket directory, scratch or note of the run is left",
    );
}
