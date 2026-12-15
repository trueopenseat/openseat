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
    Backend, BoxStream, Capabilities, Check, DeadlineSet, EnvironmentRef, EnvironmentSpec,
    Established, FoundImage, HubSocketPlace, InstanceRef, LastEstablished, ListedInstance, LogSink,
    ProbeResult, Protection, RunRef, Status,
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
    async fn connect(&self, instance: &InstanceRef) -> Result<BoxStream> {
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
    fn runtime_refusal(&self) -> Option<String> {
        self.inner.runtime_refusal()
    }
    async fn retry_runtime(&self) -> Result<()> {
        self.inner.retry_runtime().await
    }
    fn runtime_test(&self) -> bool {
        self.inner.runtime_test()
    }
    fn start_record_lasts(&self) -> bool {
        self.inner.start_record_lasts()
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
    async fn space_data_size(&self, space: SpaceId) -> Result<Option<u64>> {
        self.inner.space_data_size(space).await
    }
    async fn room_for_move(&self, bytes: u64) -> Result<()> {
        self.inner.room_for_move(bytes).await
    }
    fn move_refusal(
        &self,
        asked: &str,
        space: SpaceId,
        error: openseat_types::error::Error,
    ) -> openseat_types::error::Error {
        self.inner.move_refusal(asked, space, error)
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
    async fn images_listed(&self) -> Result<Vec<FoundImage>> {
        self.inner.images_listed().await
    }
    async fn unreadable_notes(&self) -> Vec<String> {
        self.inner.unreadable_notes().await
    }
    // The trait answers these three for a kind that has no moving
    // deadline; the kind's own answers are what the suite is to judge.
    async fn move_run_deadline(
        &self,
        run: &RunRef,
        deadline: Duration,
        grace: Duration,
    ) -> Result<DeadlineSet> {
        self.inner.move_run_deadline(run, deadline, grace).await
    }
    async fn move_instance_deadline(
        &self,
        instance: &InstanceRef,
        deadline: Duration,
        grace: Duration,
    ) -> Result<DeadlineSet> {
        self.inner
            .move_instance_deadline(instance, deadline, grace)
            .await
    }
    fn deadline_before_start(&self, instance: &InstanceId, deadline: Duration, grace: Duration) {
        self.inner.deadline_before_start(instance, deadline, grace);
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
        let mut podman = entry
            .podman_settings()
            .expect("the `podman` entry has its settings");
        // A test host with a Podman outside 4.9.x names it in this
        // variable; unset, the configuration's own setting stands.
        if let Some(version) = std::env::var("OPENSEAT_TEST_PODMAN_ACCEPT_VERSION")
            .ok()
            .filter(|v| !v.is_empty())
        {
            podman.accept_version = Some(version);
        }
        let settings = settings_of(&config, entry.name.clone(), podman);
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

/// The kind's settings, from a Hub configuration and its `podman` entry.
fn settings_of(
    config: &HubConfig,
    name: String,
    podman: openseat_types::config::PodmanConfig,
) -> Settings {
    Settings {
        name,
        podman,
        images: config.images.clone(),
        layout: openseat_exec::kinds::layout(config),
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
        run_log_limit: openseat_types::spec::RUN_LOG_LIMIT,
    }
}

/// The wrapper passes the moving deadline on to the kind. No Podman is
/// needed: the kind answers from the unit's Hub socket directory alone,
/// which the test makes with the note a start leaves in it. The trait
/// answers `NotGoing` for a kind that does not say otherwise, so a wrapper
/// without these methods says that nothing is armed while the kind's
/// capabilities say that a deadline moves.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_wrapper_passes_a_moving_deadline_on_to_the_kind() {
    const CONFIG: &str = r#"
[server]
hub_host = "hub.example.com"

[content]
mode = "subdomain"
domain = "example-apps.com"

[[interpreters.python]]
version = "3.12"
path = "/usr/bin/python3.12"

[[backends]]
name = "default"
kind = "systemd"
default = true

[[backends]]
name = "containers"
kind = "podman"

[[images]]
name = "default"
reference = "localhost/openseat/python:2026-11"
[[images.python]]
version = "3.12"
path = "/usr/bin/python3.12"
"#;
    let config = HubConfig::parse(CONFIG).expect("the configuration is valid");
    let entry = config
        .backends
        .iter()
        .find(|b| b.kind == BackendKind::Podman)
        .expect("a `podman` entry");
    let settings = settings_of(
        &config,
        entry.name.clone(),
        entry.podman_settings().expect("the entry's settings"),
    );
    let root = tempfile::tempdir().unwrap();
    let mut host = openseat_exec::podman::check::Host::installed();
    host.trees = openseat_types::podman::Trees::at(&root.path().join("d"), &root.path().join("r"));
    let run_h = host.trees.run_h.clone();
    let records = Arc::new(MemoryRecords::new());
    let backend = WithImage {
        inner: PodmanBackend::new(settings.clone(), host, records.clone()),
        records,
        image: settings.images[0].reference.clone(),
    };
    assert!(backend.capabilities().moving_deadline);

    // A unit's Hub socket directory as a start leaves it.
    let unit = || {
        let id = InstanceId::new();
        let dir = run_h.join(id.as_str());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("deadline-read"), b"").unwrap();
        (id, dir)
    };
    let ahead = Duration::from_secs(1_000_000);
    let grace = Duration::from_secs(5);

    let (id, dir) = unit();
    let run = RunRef {
        run_id: openseat_types::id::RunId::new(),
        instance_id: id,
    };
    assert_eq!(
        backend.move_run_deadline(&run, ahead, grace).await.unwrap(),
        DeadlineSet::Armed
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("deadline")).unwrap(),
        "boottime 1000000\n"
    );

    let (id, dir) = unit();
    assert_eq!(
        backend
            .move_instance_deadline(&InstanceRef::new(id), ahead, grace)
            .await
            .unwrap(),
        DeadlineSet::Armed
    );
    assert!(dir.join("deadline").exists());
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
            // Since C140(1) every runs' answer is present on this kind.
            !r.instances.is_present() || !r.runs.is_present()
        })
        .map(|r| format!("{}: {:?}; runs {:?}", r.protection, r.instances, r.runs))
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

/// A check's future, its panic caught as an `Err` with the panic's text
/// (C139(9)): one check of the runs that fails does not hide the others.
struct Caught<F>(std::pin::Pin<Box<F>>);

impl<F: std::future::Future<Output = std::result::Result<String, String>>> std::future::Future
    for Caught<F>
{
    type Output = std::result::Result<String, String>;

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let inner = self.0.as_mut();
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| inner.poll(cx))) {
            Ok(polled) => polled,
            Err(payload) => {
                let text = payload
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| payload.downcast_ref::<&str>().map(|s| (*s).to_owned()))
                    .unwrap_or_else(|| "a panic without a message".to_owned());
                std::task::Poll::Ready(Err(format!("panicked: {text}")))
            }
        }
    }
}

/// Runs one check of the runs: its line is `F43-CHECK` with what it found,
/// or `F43-FAILED` with why; a failure is kept in `failed` and the next
/// check goes on.
async fn checked<F>(name: &str, failed: &mut Vec<String>, check: F)
where
    F: std::future::Future<Output = std::result::Result<String, String>>,
{
    println!("\nF43-RUN-CASE|{name}");
    match Caught(Box::pin(check)).await {
        Ok(found) => check_line(name, &found),
        Err(why) => {
            println!("\nF43-FAILED|{name}|{}", why.replace('\n', " "));
            failed.push(name.to_owned());
        }
    }
}

/// [4.3-H] Runs on a real Podman, each case of the suite's runs as a check
/// of its own for `tests/research/podman-43f.sh`: each prints its
/// `F43-CHECK` line, or its `F43-FAILED` line with what is needed to mend
/// it, and the next goes on; the test fails at the end, naming those that
/// failed (C139(9)). The checks: a run that ends by itself with its output
/// handed over (RUN-SUCCESS), one that fails (RUN-FAIL), one cut by its
/// time limit (RUN-LIMIT, with Podman's raw state, the claims read and
/// the notes when it fails), one stopped (RUN-CANCEL), one taken up by a
/// new backend object as after a restart of the Hub, waiting on a gate the
/// test opens (RUN-RESTART), outputs that hold what an output may not
/// (RUN-OUTPUT-REFUSED), an output past its limit while the run writes
/// it, ended by the shim's watch (RUN-TREE-WATCH, C140(2)), a log bounded
/// by the Hub (RUN-LOG-BOUND), a
/// published output removed by retention (RUN-RETENTION), and nothing
/// left after removal (RUN-REMOVED).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runs_on_the_real_podman() {
    use openseat_exec::conformance::runs;
    use openseat_types::spec::{OutputTree, RunEnd};
    let Some(real) = Real::read() else {
        return;
    };
    let backend = real.backend();
    let caps = backend
        .establish()
        .await
        .expect("the backend is established");
    let harness = real.harness();
    let mut failed = Vec::new();
    checked("RUN-SUCCESS", &mut failed, async {
        runs::succeeds_and_hands_over_its_output(&backend, &harness).await;
        runs::finds_its_parameters_in_its_working_copy(&backend, &harness).await;
        runs::drops_an_output_that_is_not_kept(&backend, &harness).await;
        runs::knows_nothing_of_a_run_it_never_had(&backend).await;
        Ok(
            "a run ended by itself with 0, its output crossed out and the Hub's, its parameters \
            in its copy"
                .to_owned(),
        )
    })
    .await;
    checked("RUN-FAIL", &mut failed, async {
        runs::reports_the_exit_code_of_a_failure(&backend, &harness).await;
        Ok("a run that exited with 3 failed with 3, no output handed over".to_owned())
    })
    .await;
    checked("RUN-LIMIT", &mut failed, async {
        let mut spec = harness.run_spec("echo started; sleep 300");
        spec.timeout = openseat_types::units::Duration::from_secs(2);
        let run = backend
            .start_run(spec)
            .await
            .map_err(|e| format!("the run did not start: {e}"))?;
        let started = std::time::Instant::now();
        let status = runs::wait_ended(&backend, &run, Duration::from_secs(60)).await;
        let took = started.elapsed();
        let timed_out = matches!(
            status,
            RunStatus::Ended {
                end: RunEnd::TimedOut,
                exit_code: None
            }
        );
        // Ended at its deadline, after the shim's grace at most (TERM is
        // obeyed here at once): not held by the log's copy, whose own bound
        // is 10 s (on 12e27e9 it read 12 s).
        let longest = Duration::from_secs(2) + Duration::from_secs(5) + Duration::from_secs(3);
        if !timed_out || took < Duration::from_millis(1500) || took > longest {
            // What the end was decided from, before anything is removed.
            let evidence = backend.inner.run_evidence(&run).await;
            let _ = backend.finish_run(&run, false).await;
            let _ = backend.remove_run(&run).await;
            return Err(format!(
                "a run past its limit of 2 s ended {status:?} after {took:?}; {evidence}"
            ));
        }
        let finished = backend
            .finish_run(&run, true)
            .await
            .map_err(|e| format!("finish: {e}"))?;
        backend
            .remove_run(&run)
            .await
            .map_err(|e| format!("remove: {e}"))?;
        if finished.output != OutputTree::None {
            return Err(format!("a timed-out run handed over {:?}", finished.output));
        }
        Ok(format!(
            "a run past its limit of 2 s ended as timed out after {took:?}"
        ))
    })
    .await;
    checked("RUN-DEADLINE", &mut failed, async {
        runs::ends_a_run_at_its_moving_deadline(&backend, &harness).await;
        Ok(
            "a run ended `Deadline` when its moving deadline came, not at the one that was moved \
             on, and a run that ended by itself kept its own end"
                .to_owned(),
        )
    })
    .await;
    checked("RUN-CANCEL", &mut failed, async {
        runs::stops_a_run(&backend, &harness).await;
        Ok("a stopped run reads as stopped, never as a success".to_owned())
    })
    .await;
    checked("RUN-OUTPUT-REFUSED", &mut failed, async {
        runs::refuses_an_output_with_a_link(&backend, &harness).await;
        // The kind's design lets a workload make each of them (its own
        // files in its user namespace; the default seccomp profile has
        // `mknodat` and `linkat`): none may be prevented.
        let found = runs::refuses_a_hostile_output(&backend, &harness, &[]).await;
        Ok(format!(
            "a link out, a named pipe, a set-user-id file and a hard link: each made and refused \
             by name ({found:?})"
        ))
    })
    .await;
    checked("RUN-RESTART", &mut failed, async {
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
        // The run's Hub socket directory: the Hub's, searchable by the
        // space's id, mounted read-only in the run.
        let inside = |id: &InstanceId| format!("{}/h/{id}/gate", openseat_types::podman::RUN_ROOT);
        let host = |id: &InstanceId| {
            openseat_types::podman::Trees::default()
                .run_h
                .join(id.as_str())
                .join("gate")
        };
        let gate = runs::Gate {
            inside: &inside,
            host: &host,
        };
        runs::outlives_the_backend_object(again, &harness, Some(&gate)).await;
        Ok(
            "a run went on while its backend object was gone, until the test opened its gate; a \
            new one read its end and output"
                .to_owned(),
        )
    })
    .await;
    checked("RUN-TREE-WATCH", &mut failed, async {
        // A backend object whose output limit is 1 MiB, established from
        // the record the first one took.
        let last = LastEstablished {
            hub_version: openseat_types::VERSION.to_owned(),
            kind_version: backend.kind_version(),
            capabilities: caps.clone(),
        };
        let mut settings = real.settings.clone();
        settings.output_limits = openseat_exec::runs::OutputLimits {
            size: 1 << 20,
            files: 1000,
        };
        let small = WithImage {
            inner: PodmanBackend::installed(settings, real.records.clone()),
            records: real.records.clone(),
            image: real.settings.images[0].reference.clone(),
        };
        small.establish_needed(Some(last)).await;
        small
            .establish()
            .await
            .map_err(|e| format!("a backend of a small output limit: {e}"))?;
        let mut spec =
            harness.run_spec("head -c 4000000 /dev/zero > \"$OUT/big\"; echo written; sleep 300");
        spec.timeout = openseat_types::units::Duration::from_secs(240);
        let run = small
            .start_run(spec)
            .await
            .map_err(|e| format!("the run did not start: {e}"))?;
        let started = std::time::Instant::now();
        let status = runs::wait_ended(&small, &run, Duration::from_secs(120)).await;
        let took = started.elapsed();
        let _ = small.finish_run(&run, false).await;
        let log = std::fs::read_to_string(openseat_exec::runs::run_log(
            &real.settings.layout,
            run.run_id,
        ))
        .unwrap_or_default();
        let evidence = small.inner.run_evidence(&run).await;
        let removed = small.remove_run(&run).await;
        let ended = matches!(
            status,
            RunStatus::Ended {
                end: RunEnd::TreeLimit,
                exit_code: None
            }
        );
        if !ended || took > Duration::from_secs(60) || !log.contains("past its limit") {
            return Err(format!(
                "a run that wrote 4 MB into an output of 1 MiB ended {status:?} after {took:?}; \
                 log: {log:?}; {evidence}"
            ));
        }
        removed.map_err(|e| format!("remove: {e}"))?;
        Ok(format!(
            "a run past its output's limit was ended by the shim's watch after {took:?}"
        ))
    })
    .await;
    checked("RUN-LOG-BOUND", &mut failed, async {
        let mut spec =
            harness.run_spec("head -c 70000000 /dev/zero | tr '\\0' x; echo; echo after the cut");
        spec.timeout = openseat_types::units::Duration::from_secs(300);
        let run = backend
            .start_run(spec)
            .await
            .map_err(|e| format!("the run did not start: {e}"))?;
        let status = runs::wait_ended(&backend, &run, Duration::from_secs(300)).await;
        // Read once finishing has taken in all the log (R15).
        let _ = backend.finish_run(&run, false).await;
        let log = openseat_exec::runs::run_log(&real.settings.layout, run.run_id);
        let size = std::fs::metadata(&log).map(|m| m.len()).unwrap_or(0);
        let cap = openseat_exec::podman::kind::runs::run_log_cap(real.settings.run_log_limit);
        let tail = std::fs::read(&log)
            .map(|b| String::from_utf8_lossy(&b[b.len().saturating_sub(300)..]).into_owned())
            .unwrap_or_default();
        let removed = backend.remove_run(&run).await;
        if size <= cap || size > cap + 4096 || !tail.contains("cut here") {
            return Err(format!(
                "the log has {size} bytes (cap {cap}); its end: {tail:?}; status {status:?}"
            ));
        }
        removed.map_err(|e| format!("remove: {e}"))?;
        Ok(format!(
            "70 MB written, {size} bytes kept with the line that says so; {status:?}"
        ))
    })
    .await;
    checked("RUN-RETENTION", &mut failed, async {
        // A good output, read-only as it is handed over, is the Hub's
        // alone: retention removes it by the runner's own path, after the
        // run is gone.
        let spec = harness.run_spec(
            "mkdir -p \"$OUT/sub/deeper\" && echo ok > \"$OUT/index.html\" && \
             echo x > \"$OUT/sub/deeper/a.txt\" && chmod 0444 \"$OUT/sub/deeper/a.txt\" && \
             chmod 0555 \"$OUT/sub/deeper\" \"$OUT/sub\"",
        );
        let space = spec.space_id;
        let run = backend
            .start_run(spec)
            .await
            .map_err(|e| format!("the run did not start: {e}"))?;
        let status = runs::wait_ended(&backend, &run, Duration::from_secs(60)).await;
        let finished = backend
            .finish_run(&run, true)
            .await
            .map_err(|e| format!("finish: {e}"))?;
        let OutputTree::Accepted {
            path: taken, files, ..
        } = finished.output
        else {
            return Err(format!(
                "the output was not handed over: {:?}; status {status:?}",
                finished.output
            ));
        };
        // Moved to its place before the run is removed, as the runner
        // does: the run's removal removes the run's own directory.
        let path = real
            .settings
            .layout
            .outputs(space)
            .join(run.run_id.to_string());
        std::fs::create_dir_all(real.settings.layout.outputs(space))
            .and_then(|()| std::fs::rename(&taken, &path))
            .map_err(|e| format!("the output cannot be moved to its place: {e}"))?;
        backend
            .remove_run(&run)
            .await
            .map_err(|e| format!("remove: {e}"))?;
        if !path.join("sub/deeper/a.txt").is_file() {
            return Err(format!(
                "{} is not there after the run's removal",
                path.display()
            ));
        }
        openseat_exec::runs::remove_tree(&path)
            .map_err(|e| format!("retention cannot remove {}: {e}", path.display()))?;
        if std::fs::symlink_metadata(&path).is_ok() {
            return Err(format!("{} is still there after retention", path.display()));
        }
        Ok(format!(
            "an output of {files} files, read-only, published and then removed by retention"
        ))
    })
    .await;
    checked("RUN-REMOVED", &mut failed, async {
        let spec = harness.run_spec("echo ok > \"$OUT/index.html\"");
        let space = spec.space_id;
        let run = backend
            .start_run(spec)
            .await
            .map_err(|e| format!("the run did not start: {e}"))?;
        runs::wait_ended(&backend, &run, Duration::from_secs(60)).await;
        let finished = backend
            .finish_run(&run, true)
            .await
            .map_err(|e| format!("finish: {e}"))?;
        // The output handed over lies in the run's own directory, which
        // the removal removes: the Hub moves it to its place first, as the
        // runner does (`store_output`), and the moved copy is what must
        // stay.
        let published = real
            .settings
            .layout
            .outputs(space)
            .join(run.run_id.to_string());
        if let OutputTree::Accepted { path, .. } = &finished.output {
            std::fs::create_dir_all(real.settings.layout.outputs(space))
                .and_then(|()| std::fs::rename(path, &published))
                .map_err(|e| format!("the output cannot be moved to its place: {e}"))?;
        }
        backend
            .remove_run(&run)
            .await
            .map_err(|e| format!("remove: {e}"))?;
        let trees = openseat_types::podman::Trees::default();
        let data = real.settings.layout.data_dir();
        let left: Vec<String> = [
            trees.run_i.join(run.instance_id.as_str()),
            trees.run_h.join(run.instance_id.as_str()),
            real.settings.layout.run_scratch(run.run_id),
            data.join(openseat_exec::podman::kind::runs::RUNS_DIR)
                .join(run.run_id.to_string()),
        ]
        .iter()
        .filter_map(|p| match std::fs::symlink_metadata(p) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Ok(_) => Some(p.display().to_string()),
            // Not seen is not gone.
            Err(e) => Some(format!("{} (cannot be told: {e})", p.display())),
        })
        .collect();
        // The run's own trees, in the runtime's data tree, by maintenance.
        let mut left = left;
        match backend.inner.run_tree_left(run.run_id).await {
            Ok(false) => {}
            Ok(true) => left.push(format!("data/runs/{}", run.run_id)),
            Err(e) => left.push(format!("data/runs/{} (cannot be told: {e})", run.run_id)),
        }
        // The container, by Podman.
        let container = backend.inner.run_evidence(&run).await;
        let status = backend.run_status(&run).await;
        // The Hub's published output stays: the run's removal is not
        // retention.
        let kept = matches!(&finished.output, OutputTree::Accepted { .. })
            && published.join("index.html").is_file();
        if !left.is_empty()
            || !container.contains("(status 404)")
            || !matches!(status, Ok(RunStatus::Lost))
            || !kept
        {
            return Err(format!(
                "left after removal: {left:?}; the container: {container}; status now \
                 {status:?}; the Hub's output kept: {kept}"
            ));
        }
        let _ = openseat_exec::runs::remove_tree(&published);
        Ok(
            "no container (404), runtime or socket directory, tree, scratch or note of the run \
            is left; the Hub's output is"
                .to_owned(),
        )
    })
    .await;
    assert!(failed.is_empty(), "the checks that failed: {failed:?}");
}

/// The gate directory `tests/research/podman-43f.sh` shares with
/// [`living_with_images_on_the_real_podman`] (`OPENSEAT_PODMAN_GATES`),
/// and the reference of the image it built twice
/// (`OPENSEAT_PODMAN_CUJ_IMAGE`, now on its first id; its second id is
/// tagged `<repository>:next`).
struct Gates {
    dir: PathBuf,
}

impl Gates {
    /// Says that the test reached `step`, with what the script needs:
    /// written whole under another name and renamed, so the script never
    /// reads half of it (C141(6)).
    fn open(&self, step: &str, text: &str) {
        let part = self.dir.join(format!("{step}.tmp"));
        if let Err(e) =
            std::fs::write(&part, text).and_then(|()| std::fs::rename(&part, self.dir.join(step)))
        {
            println!("\nF43-GATE-ERROR|{step}|{e}");
        }
    }

    /// Waits until the script opens `step`, polling the file; `Err` after
    /// ten minutes (the script ends long before). No fixed delay decides
    /// anything: the poll only waits for the file.
    async fn wait(&self, step: &str) -> std::result::Result<String, String> {
        let path = self.dir.join(step);
        let deadline = std::time::Instant::now() + Duration::from_secs(600);
        loop {
            if let Ok(text) = std::fs::read_to_string(&path) {
                return Ok(text);
            }
            if std::time::Instant::now() > deadline {
                return Err(format!(
                    "the script did not open the gate {}",
                    path.display()
                ));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

/// [4.3-I] CUJ-C3 on a real Podman: living with an image whose reference
/// moves. `tests/research/podman-43f.sh` (section LIVE) builds two images
/// in the job, both `FROM` the test image, the first under
/// `OPENSEAT_PODMAN_CUJ_IMAGE` and the second under the tag `next` of the
/// same repository, and takes the steps an operator takes between the
/// test's gates (`OPENSEAT_PODMAN_GATES`):
///
/// 1.  The test: the image's id now is the first (CUJ-OLD-ID). An
///     instance starts on it, answers, and is stopped (CUJ-STARTED): the
///     start alone kept the id with a keep tag (C141(1)); no
///     housekeeping ran, and no container holds the image any more.
///     Gate `kept`, with the id.
/// 2.  The script: the keep tag is on that id (CUJ-KEEP); the reference
///     moves to the second id; no container holds the old id, and
///     `podman image prune` removes nothing a version needs
///     (CUJ-PRUNE): the keep tag alone holds it, so the check fails
///     without the tag. Gate `moved`.
/// 3.  The test: the image's id now is the second (CUJ-NEWID); a new
///     instance of the old version starts on the old id (CUJ-OLD-START).
///     As after `rebuild --image`, only the second id is needed:
///     housekeeping removes the old id's keep tag, which this
///     installation recorded (CUJ-REBUILD). Gate `rebuilt`, with both
///     ids.
/// 4.  The script: the old id's keep tag is gone and the new id has one
///     (CUJ-UNKEPT); the old id is removed. Gate `gone`.
/// 5.  The test: with a version that still needs the old id, housekeeping
///     says it absent and a start on it is `backend.image_missing`
///     (CUJ-GONE). Every keep tag is removed at the end.
///
/// Each check prints its own `F43-CHECK` or `F43-FAILED` line; a check
/// whose step before it failed says so. Every gate is opened, so the
/// script never waits on a test that went away.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn living_with_images_on_the_real_podman() {
    use openseat_exec::set::Records;
    let Some(real) = Real::read() else {
        return;
    };
    let (Some(gates), Some(reference)) = (
        std::env::var_os("OPENSEAT_PODMAN_GATES"),
        std::env::var("OPENSEAT_PODMAN_CUJ_IMAGE").ok(),
    ) else {
        eprintln!(
            "skipped: OPENSEAT_PODMAN_GATES and OPENSEAT_PODMAN_CUJ_IMAGE are not set \
             (tests/research/podman-43f.sh LIVE sets them)"
        );
        return;
    };
    let gates = Gates {
        dir: PathBuf::from(gates),
    };
    let mut failed: Vec<String> = Vec::new();
    fn fail(name: &str, why: String, failed: &mut Vec<String>) {
        println!("\nF43-FAILED|{name}|{}", why.replace('\n', " "));
        failed.push(name.to_owned());
    }
    // The image of the CUJ as a second entry: the first stays the
    // maintenance image.
    let mut settings = real.settings.clone();
    let mut entry = settings.images[0].clone();
    entry.name = "cuj".into();
    entry.reference = reference.clone();
    settings.images.push(entry);
    let records = real.records.clone();
    let backend = WithImage {
        inner: PodmanBackend::installed(settings.clone(), records.clone()),
        records: records.clone(),
        image: reference.clone(),
    };
    let harness = real.harness();
    let found_id = |found: &[FoundImage]| {
        found
            .iter()
            .find(|f| f.name == "cuj")
            .map(|f| (f.id.clone(), f.state, f.reason.clone()))
    };

    // Step 1.
    let mut old_id = None;
    match backend.establish().await {
        Err(e) => fail(
            "CUJ-OLD-ID",
            format!("the backend is not established: {e}"),
            &mut failed,
        ),
        Ok(_) => match backend.images().await {
            Err(e) => fail(
                "CUJ-OLD-ID",
                format!("the images cannot be examined: {e}"),
                &mut failed,
            ),
            Ok(found) => match found_id(&found) {
                Some((Some(id), openseat_types::api::images::ImageState::Usable, _)) => {
                    check_line("CUJ-OLD-ID", &format!("{reference} is {id}"));
                    old_id = Some(id);
                }
                other => fail(
                    "CUJ-OLD-ID",
                    format!("{reference} has no usable id: {other:?}"),
                    &mut failed,
                ),
            },
        },
    }
    // No housekeeping before the gate: the start alone keeps the id.
    match &old_id {
        Some(old) => {
            let mut spec = harness.spec(&[]);
            spec.image = Some(old.clone());
            match backend.start(spec).await {
                Ok(instance) => {
                    openseat_exec::conformance::wait_ready(
                        &backend,
                        &instance,
                        Duration::from_secs(60),
                    )
                    .await;
                    let answer =
                        openseat_exec::conformance::http_get(&backend, &instance, "/").await;
                    // Stopped, so that only the keep tag holds the image
                    // in the prune (C141(1)).
                    let stopped = backend.stop(&instance, Duration::from_secs(5)).await;
                    match (answer, stopped) {
                        (Ok((200, _)), Ok(_)) => check_line(
                            "CUJ-STARTED",
                            &format!("an instance on {old} answered and was stopped"),
                        ),
                        (answer, stopped) => fail(
                            "CUJ-STARTED",
                            format!(
                                "the instance on {old} answers {answer:?}; its stop: {:?}",
                                stopped.map(|_| ())
                            ),
                            &mut failed,
                        ),
                    }
                }
                Err(e) => fail(
                    "CUJ-STARTED",
                    format!("the first instance did not start on {old}: {e}"),
                    &mut failed,
                ),
            }
        }
        None => fail(
            "CUJ-STARTED",
            "not reached: CUJ-OLD-ID failed".into(),
            &mut failed,
        ),
    }
    gates.open("kept", old_id.as_deref().unwrap_or(""));

    // Step 3.
    if let Err(e) = gates.wait("moved").await {
        fail("CUJ-NEWID", e, &mut failed);
    }
    let mut new_id = None;
    match backend.images().await {
        Err(e) => fail(
            "CUJ-NEWID",
            format!("the images cannot be examined: {e}"),
            &mut failed,
        ),
        Ok(found) => match (found_id(&found), &old_id) {
            (Some((Some(id), openseat_types::api::images::ImageState::Usable, _)), Some(old))
                if id != *old =>
            {
                check_line("CUJ-NEWID", &format!("{reference} is now {id}, was {old}"));
                new_id = Some(id);
            }
            (other, old) => fail(
                "CUJ-NEWID",
                format!("{reference} after the move: {other:?}; before: {old:?}"),
                &mut failed,
            ),
        },
    }
    match &old_id {
        Some(old) => {
            let mut spec = harness.spec(&[]);
            spec.image = Some(old.clone());
            match backend.start(spec).await {
                Ok(instance) => {
                    openseat_exec::conformance::wait_ready(
                        &backend,
                        &instance,
                        Duration::from_secs(60),
                    )
                    .await;
                    let answer =
                        openseat_exec::conformance::http_get(&backend, &instance, "/").await;
                    let _ = backend.stop(&instance, Duration::from_secs(5)).await;
                    match answer {
                        Ok((200, _)) => check_line(
                            "CUJ-OLD-START",
                            &format!("a new instance of the old version started on {old}"),
                        ),
                        other => fail(
                            "CUJ-OLD-START",
                            format!("the new instance on {old} answers {other:?}"),
                            &mut failed,
                        ),
                    }
                }
                Err(e) => fail(
                    "CUJ-OLD-START",
                    format!("a new instance on the old id {old} did not start: {e}"),
                    &mut failed,
                ),
            }
        }
        None => fail(
            "CUJ-OLD-START",
            "not reached: CUJ-OLD-ID failed".into(),
            &mut failed,
        ),
    }
    // As after `rebuild --image cuj`: the space runs on the new id and no
    // version needs the old one.
    match &new_id {
        Some(new) => {
            let mut spec = harness.spec(&[]);
            spec.image = Some(new.clone());
            match backend.start(spec).await {
                Ok(instance) => {
                    openseat_exec::conformance::wait_ready(
                        &backend,
                        &instance,
                        Duration::from_secs(60),
                    )
                    .await;
                    let _ = backend.stop(&instance, Duration::from_secs(5)).await;
                    records.set_images_needed(&[new.as_str()]);
                    match backend.housekeeping().await {
                        Ok(()) => check_line(
                            "CUJ-REBUILD",
                            &format!("an instance on {new} started; only it is needed now"),
                        ),
                        Err(e) => fail(
                            "CUJ-REBUILD",
                            format!("housekeeping after the rebuild: {e}"),
                            &mut failed,
                        ),
                    }
                }
                Err(e) => fail(
                    "CUJ-REBUILD",
                    format!("an instance on the new id {new} did not start: {e}"),
                    &mut failed,
                ),
            }
        }
        None => fail(
            "CUJ-REBUILD",
            "not reached: CUJ-NEWID failed".into(),
            &mut failed,
        ),
    }
    gates.open(
        "rebuilt",
        &format!(
            "{} {}",
            old_id.as_deref().unwrap_or("-"),
            new_id.as_deref().unwrap_or("-")
        ),
    );

    // Step 5.
    if let Err(e) = gates.wait("gone").await {
        fail("CUJ-GONE", e, &mut failed);
    }
    match (&old_id, &new_id) {
        (Some(old), Some(new)) => {
            records.set_images_needed(&[old.as_str(), new.as_str()]);
            let housekept = backend.housekeeping().await;
            let absent = records.images_absent(&settings.name);
            let mut spec = harness.spec(&[]);
            spec.image = Some(old.clone());
            let started = backend.start(spec).await;
            match (&absent, started) {
                (absent, Err(e))
                    if absent.contains(old)
                        && e.code == openseat_types::error::ErrorCode::BackendImageMissing =>
                {
                    check_line(
                        "CUJ-GONE",
                        &format!(
                            "housekeeping says {old} absent; a start on it: {}: {}",
                            e.code.as_str(),
                            e.message
                        ),
                    );
                }
                (absent, started) => {
                    if let Ok(instance) = &started {
                        let _ = backend.stop(instance, Duration::from_secs(5)).await;
                    }
                    fail(
                        "CUJ-GONE",
                        format!(
                            "said absent: {absent:?}; housekeeping: {housekept:?}; a start on \
                             {old}: {:?}",
                            started.map(|i| i.instance_id.to_string())
                        ),
                        &mut failed,
                    );
                }
            }
        }
        _ => fail(
            "CUJ-GONE",
            "not reached: CUJ-OLD-ID or CUJ-NEWID failed".into(),
            &mut failed,
        ),
    }
    // No keep tag is left behind.
    records.set_images_needed(&[]);
    let _ = backend.housekeeping().await;
    gates.open("done", "");
    assert!(failed.is_empty(), "the checks that failed: {failed:?}");
}
