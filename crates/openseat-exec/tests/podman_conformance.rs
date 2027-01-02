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
    Backend, DeadlineSet, Established, FoundImage, InstanceRef, LastEstablished, Protection, RunRef,
};
use openseat_exec::conformance::protections::{self, Outcome};
use openseat_exec::conformance::{Harness, lifecycle, volumes};
use openseat_exec::podman::PodmanBackend;
use openseat_exec::podman::establish::Target;
use openseat_exec::podman::kind::{ALLOW_REFUSED, Settings};
use openseat_exec::set::{MemoryRecords, Records, StoredUid};
use openseat_types::config::{BackendKind, HubConfig};
use openseat_types::helper_protocol::ProbeOutcome;
use openseat_types::id::{InstanceId, SpaceId, VolumeId};
use openseat_types::spec::{RunEnd, RunSpec, RunStatus, VolumeMount};

#[path = "support/with_image.rs"]
mod with_image;
use with_image::WithImage;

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
        WithImage::new(
            PodmanBackend::installed(self.settings.clone(), self.records.clone()),
            self.records.clone(),
            &self.settings.images[0].reference,
        )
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
    let backend = WithImage::new(
        PodmanBackend::new(settings.clone(), host, records.clone()),
        records,
        &settings.images[0].reference,
    );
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
    // A host whose configuration has no place for volumes says why.
    match backend.volume_support().await {
        support if support.volumes => volumes::run_all(&backend, &harness, true).await,
        support => eprintln!("skipped: the cases for volumes: {support:?}"),
    }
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
        programs: None,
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
    use openseat_types::spec::OutputTree;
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
        let small = WithImage::new(
            PodmanBackend::installed(settings, real.records.clone()),
            real.records.clone(),
            &real.settings.images[0].reference,
        );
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
    let backend = WithImage::new(
        PodmanBackend::installed(settings.clone(), records.clone()),
        records.clone(),
        &reference,
    );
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

/// A run in `space` on `image` (the first of the configuration without one)
/// that mounts `volumes`, each `(volume, name below /mnt, read-only)`.
fn run_in(
    harness: &Harness,
    space: SpaceId,
    image: Option<&str>,
    volumes: &[(VolumeId, &str, bool)],
    script: &str,
) -> RunSpec {
    let mut spec = harness.run_spec(script);
    let bundle = harness.spec_in(space, &[]);
    spec.space_id = space;
    spec.bundle_path = bundle.bundle_path;
    spec.space_data_path = bundle.space_data_path;
    spec.image = image.map(str::to_owned);
    // `/bin/sh` of the image finds its Python too.
    let path = "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";
    spec.env.insert("PATH".to_owned(), path.to_owned());
    for (volume_id, name, read_only) in volumes {
        spec.volumes.push(VolumeMount {
            volume_id: *volume_id,
            target: format!("/mnt/{name}").into(),
            read_only: *read_only,
        });
    }
    spec
}

/// Waits for the run, removes it, and answers its end and what it printed.
async fn told(
    backend: &WithImage,
    harness: &Harness,
    run: &RunRef,
) -> std::result::Result<(RunStatus, String), String> {
    use openseat_exec::conformance::runs;
    let status = runs::wait_ended(backend, run, Duration::from_secs(90)).await;
    // The log is whole once the run is finished.
    let finished = backend.finish_run(run, false).await;
    let log = openseat_exec::runs::run_log(harness.layout(), run.run_id);
    let log = std::fs::read(log).unwrap_or_default();
    let removed = backend.remove_run(run).await;
    let log = String::from_utf8_lossy(&log).into_owned();
    finished.map_err(|e| format!("finish: {e}; {status:?}; {log}"))?;
    removed.map_err(|e| format!("remove: {e}; {status:?}; {log}"))?;
    Ok((status, log))
}

/// Runs the script to its end and answers what it printed; an end that is
/// no success is an error.
async fn said(
    backend: &WithImage,
    harness: &Harness,
    spec: RunSpec,
) -> std::result::Result<String, String> {
    let run = backend.start_run(spec).await;
    let run = run.map_err(|e| format!("the run did not start: {e}"))?;
    let (status, log) = told(backend, harness, &run).await?;
    match status {
        RunStatus::Ended {
            end: RunEnd::Success,
            ..
        } => Ok(log),
        other => Err(format!("the run ended {other:?}; it printed: {log}")),
    }
}

async fn new_volume(backend: &WithImage) -> std::result::Result<(VolumeId, u32), String> {
    let id = VolumeId::new();
    let made = backend.create_volume(id, 64 << 20, false, None).await;
    let made = made.map_err(|e| format!("no volume was made: {e}"))?;
    let group = made.group_id.ok_or("the volume has no group")?;
    Ok((id, group))
}

/// What a line `<name> <rest>` of the output says.
fn line<'a>(log: &'a str, name: &str) -> std::result::Result<&'a str, String> {
    log.lines()
        .find_map(|l| l.strip_prefix(name)?.strip_prefix(' '))
        .ok_or_else(|| format!("no line `{name}` in: {log}"))
}

fn expect<T: PartialEq + std::fmt::Debug>(
    what: &str,
    got: T,
    wanted: T,
) -> std::result::Result<(), String> {
    if got == wanted {
        return Ok(());
    }
    Err(format!("{what}: {got:?}, not {wanted:?}"))
}

/// [GX4] Volumes on a real Podman, for the section `VOLUMES` of
/// `tests/research/podman-43f.sh`: each check prints its `F43-CHECK` or
/// `F43-FAILED` line, and the next goes on. They need no limit of a control
/// group, so they are apart from the suite, which wants every protection.
///
/// `OPENSEAT_PODMAN_VOLUME_IMAGES` names three images made from the test
/// image, with spaces between them: one with files in `/mnt`, one where
/// `/mnt` is a link to `/srv/real`, and one whose `/etc/group` has groups
/// *named* like the ids of volumes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn volumes_on_the_real_podman() {
    let Some(real) = Real::read() else {
        return;
    };
    let images = std::env::var("OPENSEAT_PODMAN_VOLUME_IMAGES").unwrap_or_default();
    let images: Vec<&str> = images.split_whitespace().collect();
    let [filled, linked, named] = images[..] else {
        eprintln!(
            "skipped: OPENSEAT_PODMAN_VOLUME_IMAGES does not name three images \
             (tests/research/podman-43f.sh VOLUMES sets it)"
        );
        return;
    };
    let backend = real.backend();
    let established = backend.establish().await;
    established.expect("the backend is established");
    let support = backend.volume_support().await;
    assert!(support.volumes, "this host has volumes: {support:?}");
    let harness = real.harness();
    let (one, other) = (SpaceId::new(), SpaceId::new());
    let mut failed = Vec::new();

    checked("VOL-CASES", &mut failed, async {
        volumes::run_all(&backend, &harness, true).await;
        Ok("the shared cases of volumes passed, read-only enforced".to_owned())
    })
    .await;

    checked("VOL-IDS", &mut failed, async {
        const IDS: &str = "echo ids $(id -u) $(id -g); \
             echo groups $(id -G | tr ' ' '\\n' | sort -n | tr '\\n' ' '); echo umask $(umask); \
             echo top $(stat -c '%u %g %a' /mnt/a)";
        let (a, a_group) = new_volume(&backend).await?;
        let (b, b_group) = new_volume(&backend).await?;
        let both = [(a, "a", false), (b, "deep/er/b", true)];
        let script = format!(
            "{IDS}; echo x > /mnt/a/file; mkdir /mnt/a/dir; \
             echo file $(stat -c '%g %a' /mnt/a/file); echo dir $(stat -c '%g %a' /mnt/a/dir)"
        );
        let log = said(
            &backend,
            &harness,
            run_in(&harness, one, None, &both, &script),
        )
        .await?;
        let own = line(&log, "ids")?.to_owned();
        let (uid, gid) = own.split_once(' ').ok_or("no ids")?;
        expect("its user and group are one id", uid, gid)?;
        let wanted = format!("{gid} {a_group} {b_group}");
        expect("its groups", line(&log, "groups")?.trim(), &wanted)?;
        expect("the umask of a writer", line(&log, "umask")?, "0007")?;
        let top = format!("0 {a_group} 2770");
        expect("the volume", line(&log, "top")?, &top)?;
        let file = format!("{a_group} 660");
        expect("a file made in it", line(&log, "file")?, &file)?;
        let dir = format!("{a_group} 2770");
        expect("a directory made in it", line(&log, "dir")?, &dir)?;
        let only = [(a, "a", true)];
        let log = said(&backend, &harness, run_in(&harness, one, None, &only, IDS)).await?;
        expect("the umask of a reader", line(&log, "umask")?, "0007")?;
        let wanted = format!("{gid} {a_group}");
        expect(
            "the groups of a reader",
            line(&log, "groups")?.trim(),
            &wanted,
        )?;
        for id in [a, b] {
            let removed = backend.remove_volume(id).await;
            removed.map_err(|e| format!("remove: {e}"))?;
        }
        Ok(format!(
            "user and group {own}; groups {wanted} and {b_group} with the second volume; the \
             umask is 0007 for a writer and a reader"
        ))
    })
    .await;

    checked("VOL-READ-ONLY", &mut failed, async {
        let (id, _) = new_volume(&backend).await?;
        const TRY: &str = "t() { n=$1; shift; echo \"$n $(\"$@\" 2>&1 && echo DONE)\"; }; \
             t append sh -c 'echo more >> /mnt/a/open/file'; t create touch /mnt/a/open/new; \
             t mode chmod 700 /mnt/a/open/file; t gone rm /mnt/a/open/file; \
             t again mount -o remount,rw /mnt/a; t away umount /mnt/a; t beside touch /mnt/x; true";
        let open = "umask 0; mkdir /mnt/a/open; echo x > /mnt/a/open/file";
        let writer = run_in(&harness, one, None, &[(id, "a", false)], open);
        said(&backend, &harness, writer).await?;
        let reader = run_in(&harness, other, None, &[(id, "a", true)], TRY);
        let log = said(&backend, &harness, reader).await?;
        for what in ["append", "create", "mode", "gone", "beside"] {
            let answer = line(&log, what)?;
            if !answer.contains("Read-only file system") {
                return Err(format!("{what} through a read-only mount: {answer}"));
            }
        }
        for what in ["again", "away"] {
            let answer = line(&log, what)?;
            if answer.contains("DONE") {
                return Err(format!("{what}: a container changed its mount: {answer}"));
            }
        }
        // The same script does it all where it may write.
        let owner = run_in(&harness, one, None, &[(id, "a", false)], TRY);
        let log = said(&backend, &harness, owner).await?;
        for what in ["append", "create", "mode", "gone"] {
            if !line(&log, what)?.contains("DONE") {
                return Err(format!("the control: a writer could not {what}: {log}"));
            }
        }
        backend
            .remove_volume(id)
            .await
            .map_err(|e| format!("remove: {e}"))?;
        Ok("a reader cannot write, create, change a mode, remove, mount again or unmount".into())
    })
    .await;

    checked("VOL-SOCKET", &mut failed, async {
        // Documented, not wanted: a read-only mount is no wall between two
        // programs that both want to talk.
        let (id, _) = new_volume(&backend).await?;
        let serve = "python3 -c 'import os, socket\n\
             os.mkfifo(\"/mnt/a/pipe\")\n\
             s = socket.socket(socket.AF_UNIX); s.bind(\"/mnt/a/socket\"); s.listen()\n\
             print(\"heard\", s.accept()[0].recv(9).decode(), flush=True)\n\
             print(\"piped\", open(\"/mnt/a/pipe\").read(), flush=True)'";
        let writer = run_in(&harness, one, None, &[(id, "a", false)], serve);
        let writer = backend.start_run(writer).await;
        let writer = writer.map_err(|e| format!("the run did not start: {e}"))?;
        let ask = "for i in $(seq 100); do [ -S /mnt/a/socket ] && break; sleep 0.1; done; \
             python3 -c 'import socket\n\
             s = socket.socket(socket.AF_UNIX); s.connect(\"/mnt/a/socket\"); s.sendall(b\"hello\"); s.close()\n\
             open(\"/mnt/a/pipe\", \"w\").write(\"there\")'";
        let reader = run_in(&harness, other, None, &[(id, "a", true)], ask);
        let reader = said(&backend, &harness, reader).await;
        if reader.is_err() {
            let _ = backend.stop_run(&writer, Duration::from_secs(1)).await;
        }
        let (status, log) = told(&backend, &harness, &writer).await?;
        reader.map_err(|e| format!("the reader: {e}; the writer {status:?}: {log}"))?;
        expect("the socket", line(&log, "heard")?, "hello")?;
        expect("the pipe", line(&log, "piped")?, "there")?;
        backend
            .remove_volume(id)
            .await
            .map_err(|e| format!("remove: {e}"))?;
        Ok("a socket and a pipe in a volume join a writer and a reader, as documented; the \
            volume with both was removed"
            .to_owned())
    })
    .await;

    checked("VOL-MNT-HIDDEN", &mut failed, async {
        let (id, _) = new_volume(&backend).await?;
        let list = "echo mnt $(ls -A /mnt | tr '\\n' ' ')";
        let plain = run_in(&harness, one, Some(filled), &[], list);
        let plain = said(&backend, &harness, plain).await?;
        expect(
            "the control: /mnt of the image",
            line(&plain, "mnt")?.trim(),
            "of-the-image",
        )?;
        let with = run_in(&harness, one, Some(filled), &[(id, "a", false)], list);
        let log = said(&backend, &harness, with).await?;
        expect("/mnt with a volume", line(&log, "mnt")?.trim(), "a")?;
        backend
            .remove_volume(id)
            .await
            .map_err(|e| format!("remove: {e}"))?;
        Ok("what the image has in /mnt is not seen by a container with a volume".to_owned())
    })
    .await;

    checked("VOL-MNT-LINK", &mut failed, async {
        // Podman gives the place that the link leads to as the mount's, so
        // the container is not the one that was asked for.
        let (id, _) = new_volume(&backend).await?;
        let script = "echo mnt $(ls -A /mnt/ | tr '\\n' ' ')";
        let plain = run_in(&harness, one, Some(linked), &[], script);
        let plain = said(&backend, &harness, plain).await?;
        let of_the_image = line(&plain, "mnt")?.trim();
        expect("the control: the link", of_the_image, "of-the-image")?;
        let with = run_in(&harness, one, Some(linked), &[(id, "a", false)], script);
        let refused = match backend.start_run(with).await {
            Err(e) => e,
            Ok(run) => {
                let told = told(&backend, &harness, &run).await?;
                return Err(format!("the run started: {told:?}"));
            }
        };
        let code = openseat_types::error::ErrorCode::BackendRuntimeRefused;
        expect("the refusal", refused.code, code)?;
        if !refused.message.contains("deleted before it started") {
            return Err(format!("the refusal: {refused}"));
        }
        let removed = backend.remove_volume(id).await;
        removed.map_err(|e| format!("remove: {e}"))?;
        Ok(format!(
            "an image with a link in place of /mnt starts nothing with a volume: {refused}"
        ))
    })
    .await;

    checked("VOL-GROUP-NAME", &mut failed, async {
        let (id, group) = new_volume(&backend).await?;
        let spec = run_in(
            &harness,
            one,
            Some(named),
            &[(id, "a", false)],
            "echo RAN $(id -G)",
        );
        let run = backend.start_run(spec).await;
        let run = run.map_err(|e| format!("the run did not start: {e}"))?;
        let (status, log) = told(&backend, &harness, &run).await?;
        let refused = matches!(
            status,
            RunStatus::Ended {
                exit_code: Some(126),
                ..
            }
        );
        if !refused || log.contains("RAN") {
            return Err(format!("the program was started: {status:?}: {log}"));
        }
        backend
            .remove_volume(id)
            .await
            .map_err(|e| format!("remove: {e}"))?;
        Ok(format!(
            "an image with a group named `{group}` starts nothing: {}",
            log.trim()
        ))
    })
    .await;

    checked("VOL-DEADLINE", &mut failed, async {
        let (id, _) = new_volume(&backend).await?;
        let script = "echo before > /mnt/a/file; echo started; sleep 300";
        let run = run_in(&harness, one, None, &[(id, "a", false)], script);
        let run = backend.start_run(run).await;
        let run = run.map_err(|e| format!("the run did not start: {e}"))?;
        let boot = rustix::time::clock_gettime(rustix::time::ClockId::Boottime);
        let at = Duration::from_secs(u64::try_from(boot.tv_sec).unwrap_or(0) + 5);
        let set = backend
            .move_run_deadline(&run, at, Duration::from_secs(5))
            .await;
        set.map_err(|e| format!("the deadline was not taken: {e}"))?;
        let (status, log) = told(&backend, &harness, &run).await?;
        let ended = matches!(
            status,
            RunStatus::Ended {
                end: RunEnd::Deadline,
                ..
            }
        );
        if !ended {
            return Err(format!("it ended {status:?}: {log}"));
        }
        let holds = backend.measure_volume(id).await;
        let holds = holds.map_err(|e| format!("measure: {e}"))?;
        expect("the files it left", holds.files, 1)?;
        let removed = backend.remove_volume(id).await;
        expect(
            "the volume was removed",
            removed.map_err(|e| format!("remove: {e}"))?,
            true,
        )?;
        Ok(
            "a run with a volume ended at its deadline, and the volume was free after it"
                .to_owned(),
        )
    })
    .await;

    for space in [one, other] {
        let _ = backend.remove_space(space).await;
    }
    assert!(failed.is_empty(), "failed: {failed:?}");
}

/// [GX4] A host whose set-up is of version 1 (`OPENSEAT_PODMAN_UPGRADE` is
/// `before`): apps run, a volume is refused, and the reason names the
/// command. The instance is left running, its reference in the file that
/// `OPENSEAT_PODMAN_UPGRADE_NOTE` names. After the set-up was run again
/// (`after`) the same instance answers, and the host has volumes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_set_up_of_before_volumes_is_raised_with_an_app_running() {
    use openseat_exec::conformance::{http_get, wait_ready};
    let (Some(real), Ok(step), Some(note)) = (
        Real::read(),
        std::env::var("OPENSEAT_PODMAN_UPGRADE"),
        std::env::var_os("OPENSEAT_PODMAN_UPGRADE_NOTE"),
    ) else {
        eprintln!("skipped: OPENSEAT_PODMAN_UPGRADE is not set");
        return;
    };
    let backend = real.backend();
    let established = backend.establish().await;
    established.expect("the backend is established");
    let support = backend.volume_support().await;
    let harness = real.harness();
    let mut failed = Vec::new();
    if step == "before" {
        checked("VOL-UPGRADE-BEFORE", &mut failed, async {
            let why = support.reason.clone().unwrap_or_default();
            if support.volumes || !why.contains("containers setup --print") {
                return Err(format!("the host has no volumes and says why: {support:?}"));
            }
            let refused = backend
                .create_volume(VolumeId::new(), 1 << 20, false, None)
                .await;
            let code = refused.err().map(|e| e.code);
            let wanted = Some(openseat_types::error::ErrorCode::VolumeUnsupported);
            expect("the refusal", code, wanted)?;
            let spec = harness.spec(&[]);
            let space = spec.space_id;
            let instance = backend.start(spec).await;
            let instance = instance.map_err(|e| format!("an app does not start: {e}"))?;
            wait_ready(&backend, &instance, Duration::from_secs(30)).await;
            // What the Hub's store keeps of the space.
            let uid = real.records.container_uid(space).await;
            let uid = uid.ok().flatten().ok_or("the space has no id")?;
            std::fs::write(&note, format!("{space} {uid} {}", instance.instance_id))
                .map_err(|e| format!("the note: {e}"))?;
            Ok(format!("an app runs, and a volume is refused: {why}"))
        })
        .await;
    } else {
        checked("VOL-UPGRADE-AFTER", &mut failed, async {
            let left = std::fs::read_to_string(&note).map_err(|e| format!("the note: {e}"))?;
            let [space, uid, id] = left.split(' ').collect::<Vec<_>>()[..] else {
                return Err(format!("the note is not whole: {left}"));
            };
            let space: SpaceId = space.parse().map_err(|_| "the note's space")?;
            real.records.add_space(space);
            real.records.set_container_uid(&StoredUid {
                space,
                uid: uid.parse().map_err(|_| "the note's id")?,
                releasing: false,
            });
            let listed = backend.list().await.map_err(|e| format!("list: {e}"))?;
            let found = listed
                .iter()
                .find(|l| l.instance.instance_id.as_str() == id)
                .ok_or_else(|| format!("the app of before is gone: {listed:?}"))?;
            let answer = http_get(&backend, &found.instance, "/").await?;
            expect("the app of before", answer.0, 200)?;
            let (volume, _) = new_volume(&backend).await?;
            let spec = run_in(
                &harness,
                SpaceId::new(),
                None,
                &[(volume, "a", false)],
                "echo x > /mnt/a/file",
            );
            said(&backend, &harness, spec).await?;
            let removed = backend.remove_volume(volume).await;
            removed.map_err(|e| format!("remove: {e}"))?;
            let stopped = backend.stop(&found.instance, Duration::from_secs(5)).await;
            stopped.map_err(|e| format!("stop: {e}"))?;
            Ok("the app of before the set-up still answered, and a run used a volume".to_owned())
        })
        .await;
    }
    assert!(failed.is_empty(), "failed: {failed:?}");
}
