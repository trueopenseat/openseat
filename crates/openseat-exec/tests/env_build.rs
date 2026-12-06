//! Real environment builds: the real uv, the real package index, and an
//! instance of the `process` backend that imports what was installed.
//!
//! These tests need uv on the `PATH`, Python at `/usr/local/bin/python3`
//! and a network that reaches `pypi.org` and `files.pythonhosted.org`.

use openseat_exec::backend::{Backend, EnvKind, Interpreter, LogSink, ReplaceCheck};
use openseat_exec::conformance::{Harness, http_get, wait_ready};
use openseat_exec::env::{BuildSettings, RECORD_FILE};
use openseat_exec::process::{ProcessBackend, TESTING_ONLY_WARNING};
use openseat_types::error::ErrorCode;
use openseat_types::id::SpaceId;
use openseat_types::paths::Layout;
use openseat_types::plan::EnvironmentPlan;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

const PYTHON: &str = "/usr/local/bin/python3";
const UV_LOCK: &str = include_str!("fixtures/uv/uv.lock");
const PYLOCK: &str = include_str!("fixtures/pylock/pylock.toml");

fn find_uv() -> PathBuf {
    let path = std::env::var_os("PATH").expect("PATH is set");
    std::env::split_paths(&path)
        .map(|dir| dir.join("uv"))
        .find(|candidate| candidate.is_file())
        .expect("uv is on the PATH")
}

fn python_version() -> String {
    let output = std::process::Command::new(PYTHON)
        .args(["-c", "import platform; print(platform.python_version())"])
        .output()
        .expect("python runs");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn settings() -> BuildSettings {
    let mut settings = BuildSettings {
        uv: find_uv(),
        python: vec![Interpreter {
            version: python_version(),
            path: PYTHON.into(),
        }],
        timeout: Duration::from_secs(300),
        ..BuildSettings::default()
    };
    // What an operator behind a TLS-inspecting network would configure:
    // where the certificates are. Nothing else of this process's
    // environment reaches a build.
    for name in ["SSL_CERT_FILE", "UV_NATIVE_TLS", "UV_SYSTEM_CERTS"] {
        if let Ok(value) = std::env::var(name) {
            settings.extra_env.insert(name.to_owned(), value);
        }
    }
    settings
}

/// A `uv` that, but for `--version`, says it is inside (a file `inside`
/// in `gate`) and waits until the file `release` is there (at most 120 s,
/// then fails), before it runs the real one.
fn gated_uv(gate: &Path) -> PathBuf {
    let sleep = ["/bin/sleep", "/usr/bin/sleep"]
        .into_iter()
        .find(|p| Path::new(p).exists())
        .unwrap();
    let script = gate.join("uv");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             case \"$1\" in --version|-V) exec {uv} \"$@\";; esac\n\
             : > {gate}/inside\n\
             n=0\n\
             while [ ! -e {gate}/release ]; do\n\
               n=$((n + 1)); [ $n -gt 2400 ] && exit 1\n\
               {sleep} 0.05\n\
             done\n\
             exec {uv} \"$@\"\n",
            uv = find_uv().display(),
            gate = gate.display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

struct Fixture {
    _dir: tempfile::TempDir,
    layout: Layout,
    bundle: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("ose")
            .tempdir_in("/tmp")
            .unwrap();
        let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
        let bundle = dir.path().join("bundle");
        std::fs::create_dir_all(&bundle).unwrap();
        std::fs::write(bundle.join("uv.lock"), UV_LOCK).unwrap();
        std::fs::write(bundle.join("pylock.toml"), PYLOCK).unwrap();
        // The bundle's own project file asks for more than the lockfile
        // holds. It must have no effect.
        std::fs::write(
            bundle.join("pyproject.toml"),
            "[project]\nname = \"tiny-app\"\nversion = \"0.1.0\"\nrequires-python = \">=3.11\"\n\
             dependencies = [\"idna==3.10\", \"six\"]\n",
        )
        .unwrap();
        Self {
            _dir: dir,
            layout,
            bundle,
        }
    }

    fn backend(&self, settings: BuildSettings) -> ProcessBackend {
        ProcessBackend::new(self.layout.clone(), settings)
    }
}

fn uv_plan() -> EnvironmentPlan {
    EnvironmentPlan::PythonUv {
        lockfile: "uv.lock".into(),
        python: None,
    }
}

/// Every link in the tree, with its target.
fn links(dir: &Path, found: &mut Vec<(PathBuf, PathBuf)>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let meta = std::fs::symlink_metadata(&path).unwrap();
        if meta.file_type().is_symlink() {
            found.push((path.clone(), std::fs::read_link(&path).unwrap()));
        } else if meta.is_dir() {
            links(&path, found);
        }
    }
}

fn site_packages(env: &Path) -> PathBuf {
    let lib = env.join("lib");
    let python = std::fs::read_dir(&lib)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("python")
        })
        .expect("lib/pythonX.Y");
    python.join("site-packages")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_environment_is_built_from_uv_lock_reused_and_imported_by_an_instance() {
    let fixture = Fixture::new();
    let backend = fixture.backend(settings());
    let space = SpaceId::new();
    let spec = backend
        .env_builder()
        .plan(&uv_plan(), &fixture.bundle, space)
        .unwrap();
    assert_eq!(spec.kind, EnvKind::PythonUvLock);
    assert_eq!(spec.private_space_id, None);
    assert_eq!(spec.interpreter.path, Path::new(PYTHON));
    let build_dir = fixture.layout.build(spec.build_id);

    let (sink, lines) = LogSink::collect();
    let built = backend.prepare(spec.clone(), sink).await.unwrap();
    assert!(!built.reused);
    assert_eq!(built.key, spec.key);
    assert_eq!(built.path, fixture.layout.environment(&spec.key));
    assert_eq!(backend.env_builder().builds_run(), 1);

    // The build's output reached the sink. The testing line is not the
    // kind's to write: every deployment begins its plan phase with it
    // (stage 4, C21), so a build no longer repeats it.
    let lines = lines.lock().unwrap().clone();
    assert!(
        !lines.iter().any(|l| l.contains(TESTING_ONLY_WARNING)),
        "{lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.contains("uv") && l.contains("sync --frozen")),
        "{lines:?}"
    );

    // What was built: the locked package and nothing else of the bundle.
    let site = site_packages(&built.path);
    assert!(site.join("idna").is_dir());
    assert!(
        !site.join("six.py").exists(),
        "the bundle's project file was used"
    );
    let installed: Vec<String> = std::fs::read_dir(&site)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".dist-info"))
        .collect();
    assert_eq!(
        installed,
        ["idna-3.10.dist-info"],
        "the project itself is not installed"
    );
    assert!(
        site.join("idna/__pycache__").is_dir(),
        "bytecode was compiled"
    );

    // No link into the cache: the only links are to the interpreter.
    let mut found = Vec::new();
    links(&built.path, &mut found);
    for (link, target) in &found {
        assert!(
            !target.starts_with(&build_dir) && !target.to_string_lossy().contains("cache"),
            "{} links to {}",
            link.display(),
            target.display()
        );
    }
    assert!(found.iter().any(|(link, _)| link.ends_with("bin/python")));

    // Finished: recorded, read-only, the scratch directory gone.
    assert!(built.path.join(RECORD_FILE).is_file());
    assert_eq!(
        backend.env_builder().platform_changed(&spec.key),
        Some(false)
    );
    let mode = std::fs::metadata(site.join("idna/__init__.py"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o222, 0, "files are read-only");
    assert_eq!(
        std::fs::metadata(&built.path).unwrap().permissions().mode() & 0o222,
        0
    );
    assert!(
        !build_dir.exists(),
        "the build directory and its cache are removed"
    );

    // The same lockfile again, for another space: the same key, no build.
    let again = backend
        .env_builder()
        .plan(&uv_plan(), &fixture.bundle, SpaceId::new())
        .unwrap();
    assert_eq!(again.key, spec.key, "equal inputs give one environment");
    assert_ne!(again.build_id, spec.build_id);
    let reused = backend.prepare(again, LogSink::discard()).await.unwrap();
    assert!(reused.reused);
    assert_eq!(reused.path, built.path);
    assert_eq!(
        backend.env_builder().builds_run(),
        1,
        "nothing was built the second time"
    );
    // A new backend object, as after a restart, reuses it too.
    let restarted = fixture.backend(settings());
    let respec = restarted
        .env_builder()
        .plan(&uv_plan(), &fixture.bundle, space)
        .unwrap();
    assert!(
        restarted
            .prepare(respec, LogSink::discard())
            .await
            .unwrap()
            .reused
    );
    assert_eq!(restarted.env_builder().builds_run(), 0);

    // Its record names another platform, as a host upgrade leaves it
    // when the key stays the same: it is not used, but built again in its
    // place for this host's platform.
    let record = built.path.join(RECORD_FILE);
    let open = |path: &Path, mode: u32| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    let (dir_mode, file_mode) = (
        std::fs::metadata(&built.path).unwrap().permissions().mode(),
        std::fs::metadata(&record).unwrap().permissions().mode(),
    );
    open(&built.path, dir_mode | 0o200);
    open(&record, file_mode | 0o200);
    let mut value: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
    value["platform"]["os_version"] = "0-before-the-upgrade".into();
    std::fs::write(&record, serde_json::to_vec(&value).unwrap()).unwrap();
    open(&record, file_mode);
    open(&built.path, dir_mode);
    assert_eq!(
        restarted.env_builder().platform_changed(&spec.key),
        Some(true)
    );
    let mut respec = restarted
        .env_builder()
        .plan(&uv_plan(), &fixture.bundle, space)
        .unwrap();
    // Nothing uses it here.
    respec.before_replacing = Some(ReplaceCheck::new(|| Box::pin(async { Ok(()) })));
    let rebuilt = restarted.prepare(respec, LogSink::discard()).await.unwrap();
    assert!(!rebuilt.reused);
    assert_eq!(rebuilt.path, built.path);
    assert_eq!(restarted.env_builder().builds_run(), 1);
    assert_eq!(
        restarted.env_builder().platform_changed(&spec.key),
        Some(false)
    );

    // An instance runs with the environment's interpreter and imports the
    // package.
    let harness = Harness::new(&fixture.layout, built.path.join("bin/python")).unwrap();
    let mut instance_spec = harness.spec(&[]);
    instance_spec.env_path = built.path.clone();
    let instance = backend.start(instance_spec).await.unwrap();
    wait_ready(&backend, &instance, Duration::from_secs(20)).await;
    let (status, body) = http_get(&backend, &instance, "/import?module=idna")
        .await
        .unwrap();
    assert_eq!((status, body.as_str()), (200, "3.10"));
    let (status, body) = http_get(&backend, &instance, "/import?module=six")
        .await
        .unwrap();
    assert_eq!(status, 500, "{body}");
    assert!(body.contains("ModuleNotFoundError"), "{body}");
    backend
        .stop(&instance, Duration::from_secs(5))
        .await
        .unwrap();

    backend.remove_environment(&spec.key, None).await.unwrap();
    assert!(!built.path.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_environment_is_built_from_pylock() {
    let fixture = Fixture::new();
    let backend = fixture.backend(settings());
    let plan = EnvironmentPlan::PythonUv {
        lockfile: "pylock.toml".into(),
        python: None,
    };
    let spec = backend
        .env_builder()
        .plan(&plan, &fixture.bundle, SpaceId::new())
        .unwrap();
    assert_eq!(spec.kind, EnvKind::PythonPylock);
    let uv_spec = backend
        .env_builder()
        .plan(&uv_plan(), &fixture.bundle, SpaceId::new())
        .unwrap();
    assert_ne!(
        spec.key, uv_spec.key,
        "another lockfile is another environment"
    );
    let built = backend.prepare(spec, LogSink::discard()).await.unwrap();
    assert!(site_packages(&built.path).join("idna").is_dir());
    let output = std::process::Command::new(built.path.join("bin/python"))
        .args(["-c", "import idna; print(idna.__version__)"])
        .env_clear()
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "3.10");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lockfile_that_names_a_host_outside_the_allow_list_is_denied_before_any_build() {
    let fixture = Fixture::new();
    let mut narrow = settings();
    narrow.allowed_hosts = vec!["pypi.org".into()];
    let backend = fixture.backend(narrow);
    let err = backend
        .env_builder()
        .plan(&uv_plan(), &fixture.bundle, SpaceId::new())
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::RestoreRepositoryDenied);
    assert!(
        err.message.contains("`files.pythonhosted.org`"),
        "{}",
        err.message
    );

    // A spec made while the host was still allowed is checked again when
    // it is built.
    let spec = fixture
        .backend(settings())
        .env_builder()
        .plan(&uv_plan(), &fixture.bundle, SpaceId::new())
        .unwrap();
    let env_dir = fixture.layout.environment(&spec.key);
    let err = backend.prepare(spec, LogSink::discard()).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::RestoreRepositoryDenied);
    assert!(!env_dir.exists(), "nothing was built");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_build_that_runs_out_of_time_fails_cleanly_and_can_be_repeated() {
    let fixture = Fixture::new();
    let mut hasty = settings();
    hasty.timeout = Duration::from_millis(1);
    let backend = fixture.backend(hasty);
    let spec = backend
        .env_builder()
        .plan(&uv_plan(), &fixture.bundle, SpaceId::new())
        .unwrap();
    let env_dir = fixture.layout.environment(&spec.key);
    let build_dir = fixture.layout.build(spec.build_id);
    let err = backend
        .prepare(spec.clone(), LogSink::discard())
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::RestoreTimeout);
    assert!(!env_dir.exists(), "a failed build leaves no environment");
    assert!(
        !build_dir.exists(),
        "a failed build leaves no scratch directory"
    );

    // The time limit is not part of the key: the same key now builds.
    let patient = fixture.backend(settings());
    let again = patient
        .env_builder()
        .plan(&uv_plan(), &fixture.bundle, SpaceId::new())
        .unwrap();
    assert_eq!(again.key, spec.key);
    let built = patient.prepare(again, LogSink::discard()).await.unwrap();
    assert!(!built.reused);
    assert!(site_packages(&built.path).join("idna").is_dir());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unfinished_environment_left_by_a_crash_is_replaced() {
    let fixture = Fixture::new();
    let backend = fixture.backend(settings());
    let spec = backend
        .env_builder()
        .plan(&uv_plan(), &fixture.bundle, SpaceId::new())
        .unwrap();
    // What a Hub that died in the middle of a build leaves: a directory
    // without its record, and a scratch directory.
    let env_dir = fixture.layout.environment(&spec.key);
    std::fs::create_dir_all(env_dir.join("lib")).unwrap();
    std::fs::write(env_dir.join("lib/half-written"), "junk").unwrap();
    std::fs::write(env_dir.join(format!("{RECORD_FILE}.tmp")), "{").unwrap();
    std::fs::create_dir_all(fixture.layout.build(spec.build_id).join("cache/old")).unwrap();
    assert_eq!(
        backend.env_builder().platform_changed(&spec.key),
        None,
        "it is not finished"
    );

    let built = backend.prepare(spec, LogSink::discard()).await.unwrap();
    assert!(!built.reused, "an unfinished directory is never reused");
    assert!(!env_dir.join("lib/half-written").exists());
    assert!(!env_dir.join(format!("{RECORD_FILE}.tmp")).exists());
    assert!(site_packages(&env_dir).join("idna").is_dir());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_deployments_of_one_lockfile_at_once_build_once() {
    let fixture = Fixture::new();
    let backend = fixture.backend(settings());
    let plan_one = backend
        .env_builder()
        .plan(&uv_plan(), &fixture.bundle, SpaceId::new())
        .unwrap();
    let plan_two = backend
        .env_builder()
        .plan(&uv_plan(), &fixture.bundle, SpaceId::new())
        .unwrap();
    let (one, two) = tokio::join!(
        backend.prepare(plan_one, LogSink::discard()),
        backend.prepare(plan_two, LogSink::discard())
    );
    let (one, two) = (one.unwrap(), two.unwrap());
    assert_eq!(one.path, two.path);
    assert_ne!(one.reused, two.reused, "exactly one of them built");
    assert_eq!(backend.env_builder().builds_run(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_download_that_does_not_match_its_hash_fails_as_a_package_failure() {
    let fixture = Fixture::new();
    let tampered = UV_LOCK.replace(
        "sha256:946d195a0d259cbba61165e88e65941f16e9b36ea6ddb97f00452bae8b1287d3",
        "sha256:0000000000000000000000000000000000000000000000000000000000000000",
    );
    assert_ne!(tampered, UV_LOCK);
    std::fs::write(fixture.bundle.join("uv.lock"), tampered).unwrap();
    let backend = fixture.backend(settings());
    let spec = backend
        .env_builder()
        .plan(&uv_plan(), &fixture.bundle, SpaceId::new())
        .unwrap();
    let env_dir = fixture.layout.environment(&spec.key);
    let (sink, lines) = LogSink::collect();
    let err = backend.prepare(spec, sink).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::RestorePackageBuildFailed, "{err}");
    assert!(!env_dir.exists());
    let lines = lines.lock().unwrap().join("\n");
    assert!(
        lines.to_lowercase().contains("hash"),
        "the log says why: {lines}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_allowed_host_that_cannot_be_reached_fails_as_unreachable() {
    let fixture = Fixture::new();
    // `.invalid` never resolves.
    let elsewhere = UV_LOCK.replace("files.pythonhosted.org", "files.pythonhosted.invalid");
    std::fs::write(fixture.bundle.join("uv.lock"), elsewhere).unwrap();
    let mut wide = settings();
    wide.allowed_hosts.push("files.pythonhosted.invalid".into());
    let backend = fixture.backend(wide);
    let spec = backend
        .env_builder()
        .plan(&uv_plan(), &fixture.bundle, SpaceId::new())
        .unwrap();
    let build_log = fixture
        .layout
        .build_logs()
        .join(format!("{}.log", spec.build_id));
    let err = backend.prepare(spec, LogSink::discard()).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::RestoreRepositoryUnreachable, "{err}");
    assert!(
        err.message.contains("files.pythonhosted.invalid"),
        "{}",
        err.message
    );
    let log = std::fs::read_to_string(build_log).unwrap();
    assert!(
        log.contains("[proxy] cannot connect to files.pythonhosted.invalid:443"),
        "{log}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn planning_fails_for_what_cannot_be_restored() {
    let fixture = Fixture::new();
    let backend = fixture.backend(settings());
    let builder = backend.env_builder();
    let space = SpaceId::new();

    let missing = EnvironmentPlan::PythonUv {
        lockfile: "nowhere/uv.lock".into(),
        python: None,
    };
    assert_eq!(
        builder
            .plan(&missing, &fixture.bundle, space)
            .unwrap_err()
            .code,
        ErrorCode::PlanLockfileMissing
    );
    let wrong_kind = EnvironmentPlan::RRenv {
        lockfile: "uv.lock".into(),
        r: None,
    };
    assert_eq!(
        builder
            .plan(&wrong_kind, &fixture.bundle, space)
            .unwrap_err()
            .code,
        ErrorCode::PlanLockfileMissing
    );
    let too_new = EnvironmentPlan::PythonUv {
        lockfile: "uv.lock".into(),
        python: Some(">=3.99".into()),
    };
    let err = builder.plan(&too_new, &fixture.bundle, space).unwrap_err();
    assert_eq!(err.code, ErrorCode::RestoreInterpreterUnavailable);
    assert!(
        err.message.contains(&python_version()),
        "it lists what is installed: {}",
        err.message
    );

    std::fs::write(
        fixture.bundle.join("uv.lock"),
        UV_LOCK.replace(
            "source = { registry = \"https://pypi.org/simple\" }",
            "source = { git = \"https://github.com/kjd/idna?rev=v3.10#abc\" }",
        ),
    )
    .unwrap();
    let err = builder
        .plan(&uv_plan(), &fixture.bundle, space)
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::RestoreUnsupportedSource);

    // A uv that is not there is said plainly.
    let mut no_uv = settings();
    no_uv.uv = "/nonexistent/uv".into();
    std::fs::write(fixture.bundle.join("uv.lock"), UV_LOCK).unwrap();
    let err = fixture
        .backend(no_uv)
        .env_builder()
        .plan(&uv_plan(), &fixture.bundle, space)
        .unwrap_err();
    assert!(err.message.contains("tools.uv"), "{}", err.message);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_key_follows_the_interpreter_and_the_allowed_hosts() {
    let fixture = Fixture::new();
    let base = fixture.backend(settings());
    let key = |backend: &ProcessBackend| {
        backend
            .env_builder()
            .plan(&uv_plan(), &fixture.bundle, SpaceId::new())
            .unwrap()
            .key
    };
    let mut other_path = settings();
    // The same interpreter under another path is another identity.
    let link = fixture.bundle.parent().unwrap().join("python3");
    std::os::unix::fs::symlink(PYTHON, &link).unwrap();
    other_path.python[0].path = link;
    assert_ne!(key(&base), key(&fixture.backend(other_path)));
    let mut more_hosts = settings();
    more_hosts.allowed_hosts.push("mirror.example".into());
    assert_ne!(key(&base), key(&fixture.backend(more_hosts)));
    let mut other_backend = settings();
    other_backend.backend = "systemd".into();
    assert_ne!(key(&base), key(&fixture.backend(other_backend)));
    assert_eq!(key(&base), key(&fixture.backend(settings())));
}

/// Gives a finished environment a record that names another platform, as
/// a host upgrade leaves it when the key stays the same.
fn as_built_for_another_platform(env: &Path) {
    let record = env.join(RECORD_FILE);
    let open = |path: &Path, mode: u32| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    let (dir_mode, file_mode) = (
        std::fs::metadata(env).unwrap().permissions().mode(),
        std::fs::metadata(&record).unwrap().permissions().mode(),
    );
    open(env, dir_mode | 0o200);
    open(&record, file_mode | 0o200);
    let mut value: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
    value["platform"]["os_version"] = "0-before-the-upgrade".into();
    std::fs::write(&record, serde_json::to_vec(&value).unwrap()).unwrap();
    open(&record, file_mode);
    open(env, dir_mode);
}

/// The environment's own interpreter imports its package.
fn imports_idna(env: &Path) -> bool {
    std::process::Command::new(env.join("bin/python"))
        .args(["-c", "import idna; print(idna.__version__)"])
        .env_clear()
        .output()
        .is_ok_and(|out| {
            out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == "3.10"
        })
}

/// A build in place of an environment made for another platform that
/// fails, or is cancelled, leaves the earlier environment as it was; also
/// when a crash came in the middle of an earlier build in place.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_build_in_place_that_fails_or_is_cancelled_leaves_the_earlier_environment() {
    let fixture = Fixture::new();
    let backend = fixture.backend(settings());
    let spec = backend
        .env_builder()
        .plan(&uv_plan(), &fixture.bundle, SpaceId::new())
        .unwrap();
    let env_dir = backend
        .prepare(spec.clone(), LogSink::discard())
        .await
        .unwrap()
        .path;
    as_built_for_another_platform(&env_dir);
    let aside = env_dir.with_file_name(format!(".replaced-{}", spec.key));
    let as_before = |backend: &ProcessBackend| {
        assert_eq!(
            backend.env_builder().platform_changed(&spec.key),
            Some(true)
        );
        assert!(imports_idna(&env_dir), "the earlier environment is usable");
        assert!(!aside.exists(), "nothing is left beside it");
    };
    as_before(&backend);

    // A build that fails.
    let mut hasty = settings();
    hasty.timeout = Duration::from_millis(1);
    let failing = fixture.backend(hasty.clone());
    // A build in place goes ahead only with a check of what uses the
    // environment; nothing does here.
    let again = || {
        let mut spec = backend
            .env_builder()
            .plan(&uv_plan(), &fixture.bundle, SpaceId::new())
            .unwrap();
        spec.before_replacing = Some(ReplaceCheck::new(|| Box::pin(async { Ok(()) })));
        spec
    };
    let err = failing
        .prepare(again(), LogSink::discard())
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::RestoreTimeout);
    assert_eq!(
        failing.env_builder().builds_run(),
        1,
        "it was built in place"
    );
    as_before(&failing);

    // A build that is cancelled, as a backend that stops drops it: its uv
    // waits at a gate the test holds, and the build is dropped once the
    // test knows it is inside (never by racing a clock).
    let gate = tempfile::tempdir().unwrap();
    let gated = gated_uv(gate.path());
    let mut held = settings();
    held.uv = gated;
    let cancelled = fixture.backend(held);
    {
        let build = cancelled.prepare(again(), LogSink::discard());
        tokio::pin!(build);
        let inside = gate.path().join("inside");
        loop {
            tokio::select! {
                ended = &mut build => panic!("the build ended at the gate: {ended:?}"),
                () = tokio::time::sleep(Duration::from_millis(20)) => {
                    if inside.exists() {
                        break;
                    }
                }
            }
        }
        // Dropped here, inside the gated step.
    }
    std::fs::write(gate.path().join("release"), "").unwrap();
    as_before(&cancelled);

    // A crash after the earlier environment was moved aside and before the
    // new one was finished: the next call puts it back.
    std::fs::rename(&env_dir, &aside).unwrap();
    std::fs::create_dir_all(env_dir.join("lib")).unwrap();
    std::fs::write(env_dir.join("lib/half-written"), "junk").unwrap();
    assert_eq!(
        backend.env_builder().platform_changed(&spec.key),
        Some(true),
        "a restarted Hub does not take the half-built one for a new one"
    );
    let failing = fixture.backend(hasty.clone());
    let err = failing
        .prepare(again(), LogSink::discard())
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::RestoreTimeout);
    as_before(&failing);
    assert!(!env_dir.join("lib/half-written").exists());

    // A crash after the new one was finished and before the earlier one
    // was removed: the next call removes what is left beside it.
    std::fs::create_dir_all(aside.join("lib")).unwrap();
    std::fs::write(aside.join("lib/left"), "old").unwrap();
    let failing = fixture.backend(hasty);
    failing
        .prepare(again(), LogSink::discard())
        .await
        .unwrap_err();
    as_before(&failing);

    // And a build that succeeds replaces it.
    let rebuilt = backend.prepare(again(), LogSink::discard()).await.unwrap();
    assert!(!rebuilt.reused);
    assert_eq!(rebuilt.path, env_dir);
    assert_eq!(
        backend.env_builder().platform_changed(&spec.key),
        Some(false)
    );
    assert!(imports_idna(&env_dir));
    assert!(!aside.exists());
}
