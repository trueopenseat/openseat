//! Stage 3b, piece C: the `convert` phase of a Python bundle without a
//! lockfile. uv is a stand-in script that writes a recorded
//! `pylock.toml`, fails with uv's own kind of message, or waits; the
//! resolution itself runs as the `process` backend runs it. A resolution
//! that is refused, fails or takes too long fails the deployment with
//! `connect.resolve_failed`; a restart in the middle leaves the archive
//! held and nothing of the resolution; the active version's lockfile is
//! used again when the package file and the Python version are the same.

mod common;

use common::*;
use openseat_deploy::deployment::DeployFrom;
use openseat_exec::env::{BuildSettings, resolve_key};
use openseat_store::model::{Deployment, DeploymentState, Space};
use openseat_store::repo::ForeignBundleRepo;
use openseat_types::api::Phase;
use openseat_types::error::ErrorCode;
use openseat_types::foreign::{Conversion, ForeignConverter, Lock, ReadFile, Refusal};
use openseat_types::id::BuildId;
use openseat_types::ports::FileEntry;
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const FORMAT: &str = "test-python";
const PYLOCK: &str = include_str!("../../openseat-exec/tests/fixtures/pylock/pylock.toml");

/// A `fastapi` bundle of the archive's files that asks for a lockfile
/// from `requirements.txt`.
struct PythonConverter {
    python: String,
}

impl ForeignConverter for PythonConverter {
    fn format(&self) -> &str {
        FORMAT
    }

    fn describe(&self, files: &[FileEntry], _read: ReadFile<'_>) -> Result<Conversion, Refusal> {
        Ok(Conversion {
            content_type: "fastapi".into(),
            type_settings: BTreeMap::new(),
            interpreter: Some(("python".into(), self.python.clone())),
            add_files: Vec::new(),
            keep_files: files.iter().map(|f| f.path.clone()).collect(),
            lock: Lock::ReusePythonOrResolve {
                package_file: "requirements.txt".into(),
                python: self.python.clone(),
            },
            notes: Vec::new(),
        })
    }
}

/// A stand-in for uv. What `pip compile` does is read from the file
/// `mode` beside it at each call: `ok`, `fail`, or `wait` (until a file
/// `go` appears, at most a minute). Every other command fails, so that a
/// deployment stops at its restore and nothing is installed.
fn fake_uv(dir: &Path) -> PathBuf {
    let lock = dir.join("recorded.pylock.toml");
    std::fs::write(&lock, PYLOCK).unwrap();
    std::fs::write(dir.join("mode"), "ok").unwrap();
    let script = dir.join("uv");
    let text = format!(
        "#!/bin/sh\n\
         if [ \"$1\" = --version ]; then echo 'uv 0.0.0-test'; exit 0; fi\n\
         [ \"$1 $2\" = \"pip compile\" ] || {{ echo \"not in this test: $*\" >&2; exit 3; }}\n\
         [ \"$UV_NO_CONFIG\" = 1 ] || exit 7\n\
         touch {dir}/called\n\
         case $(cat {dir}/mode) in\n\
         fail) echo 'error: No solution found when resolving dependencies: nosuchpkg' >&2; exit 1;;\n\
         wait) i=0; while [ ! -f {dir}/go ] && [ $i -lt 600 ]; do sleep 0.1; i=$((i+1)); done;;\n\
         esac\n\
         for a in \"$@\"; do if [ \"$prev\" = -o ]; then cp {lock} \"$a\"; fi; prev=$a; done\n",
        dir = dir.display(),
        lock = lock.display()
    );
    std::fs::write(&script, text).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

struct World {
    hub: Hub,
    uv_dir: tempfile::TempDir,
}

impl World {
    async fn new(timeout: Duration) -> Self {
        let first = Hub::new().await;
        let uv_dir = tempfile::tempdir().unwrap();
        let settings = BuildSettings {
            uv: fake_uv(uv_dir.path()),
            timeout,
            ..build_settings()
        };
        let hub = Hub::on_with_settings(first.host.clone(), config(), settings);
        hub.deployer.add_converter(Arc::new(PythonConverter {
            python: python_version(),
        }));
        Self { hub, uv_dir }
    }

    fn mode(&self, mode: &str) {
        std::fs::write(self.uv_dir.path().join("mode"), mode).unwrap();
    }

    fn called(&self) -> bool {
        self.uv_dir.path().join("called").exists()
    }

    async fn deploy(&self, space: &Space, requirements: &str) -> Deployment {
        let begun = self.begin(space, requirements).await;
        self.hub.finish(begun.id).await
    }

    async fn begin(&self, space: &Space, requirements: &str) -> Deployment {
        let hub = &self.hub;
        let held = hub
            .deployer
            .hold_archive(
                space.id,
                FORMAT,
                &archive(&[("main.py", MAIN_PY), ("requirements.txt", requirements)]),
                hub.user,
            )
            .await
            .unwrap();
        hub.deployer
            .create_deployment_of(
                space.id,
                DeployFrom::Foreign(held.id),
                hub.user,
                false,
                false,
            )
            .await
            .unwrap()
    }
}

fn nothing_left(hub: &Hub, deployment: &Deployment) {
    let id = BuildId::from_uuid(deployment.id.as_uuid());
    assert!(!hub.layout.build(id).exists(), "the scratch directory");
    assert!(
        !hub.layout.environment(&resolve_key(id)).exists(),
        "the output directory"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resolution_writes_the_lockfile_into_the_converted_bundle_and_the_log() {
    let world = World::new(Duration::from_secs(60)).await;
    let hub = &world.hub;
    let space = hub.space("sales").await;
    let ended = world.deploy(&space, "idna==3.10\n").await;
    // The deployment goes on past the conversion; the stand-in uv
    // installs nothing, so it ends at the restore.
    let error = hub.deployer.deployment_error(&ended);
    assert_ne!(
        error.as_ref().and_then(|e| e.phase),
        Some(Phase::Convert),
        "{error:?}"
    );
    let bundle = ended.bundle_id.expect("a converted bundle");
    let stored = hub.layout.bundle(space.id, bundle);
    assert_eq!(
        std::fs::read_to_string(stored.join("pylock.toml")).unwrap(),
        PYLOCK
    );
    let lines = hub.log_lines(ended.id).join("\n");
    assert!(
        lines.contains(
            "the bundle carries no lockfile: package versions for requirements.txt are chosen today"
        ),
        "{lines}"
    );
    assert!(
        lines.contains("pip compile requirements.txt --format pylock.toml"),
        "{lines}"
    );
    assert!(lines.contains("  idna 3.10"), "{lines}");
    nothing_left(hub, &ended);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_or_refused_resolution_fails_the_deployment_and_keeps_the_archive() {
    let world = World::new(Duration::from_secs(60)).await;
    let hub = &world.hub;
    let space = hub.space("sales").await;

    // A package file with an option never reaches uv.
    let ended = world
        .deploy(
            &space,
            "idna\n--extra-index-url https://evil.example/simple\n",
        )
        .await;
    let error = hub.deployer.deployment_error(&ended).unwrap();
    assert_eq!(
        error.code,
        ErrorCode::ConnectRequirementsUnsupported,
        "{error:?}"
    );
    assert_eq!(error.phase, Some(Phase::Convert));
    assert!(error.message.contains("line 2"), "{}", error.message);
    assert!(!world.called(), "uv was run");

    // uv's own message reaches the publisher.
    world.mode("fail");
    let ended = world.deploy(&space, "nosuchpkg\n").await;
    let error = hub.deployer.deployment_error(&ended).unwrap();
    assert_eq!(error.code, ErrorCode::ConnectResolveFailed, "{error:?}");
    assert_eq!(error.phase, Some(Phase::Convert));
    assert!(
        error.message.contains("No solution found"),
        "{}",
        error.message
    );
    assert_eq!(ended.bundle_id, None);
    // The archive stays for another try.
    let held = ended.foreign_bundle_id.unwrap();
    assert!(hub.store.foreign_bundle(held).await.unwrap().is_some());
    nothing_left(hub, &ended);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resolution_past_the_build_time_limit_fails_the_deployment() {
    let world = World::new(Duration::from_millis(1500)).await;
    let hub = &world.hub;
    let space = hub.space("sales").await;
    world.mode("wait");
    let ended = world.deploy(&space, "idna\n").await;
    let error = hub.deployer.deployment_error(&ended).unwrap();
    assert_eq!(error.code, ErrorCode::ConnectResolveFailed, "{error:?}");
    assert!(
        error.message.contains("did not finish within"),
        "{}",
        error.message
    );
    nothing_left(hub, &ended);
    std::fs::write(world.uv_dir.path().join("go"), "").unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_during_a_resolution_interrupts_it_and_removes_what_it_left() {
    let world = World::new(Duration::from_secs(120)).await;
    let hub = &world.hub;
    let space = hub.space("sales").await;
    world.mode("wait");
    let begun = world.begin(&space, "idna\n").await;
    hub.until("uv to be called", || async { world.called() })
        .await;
    let id = BuildId::from_uuid(begun.id.as_uuid());
    assert!(hub.layout.build(id).exists());

    // The Hub stops while uv works; the next one recovers.
    let next = Hub::on(hub.host.clone(), config());
    let report = next.deployer.recover().await.unwrap();
    assert_eq!(report.deployments, vec![begun.id]);
    let ended = next.deployment(begun.id).await;
    assert_eq!(ended.state, DeploymentState::Failed);
    assert_eq!(ended.error_code, Some(ErrorCode::DeployInterrupted));
    nothing_left(&next, &ended);
    let held = ended.foreign_bundle_id.unwrap();
    next.deployer
        .held_for(space.id, held, next.user)
        .await
        .unwrap();
    std::fs::write(world.uv_dir.path().join("go"), "").unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_active_versions_lockfile_is_used_again_for_the_same_package_file() {
    let world = World::new(Duration::from_secs(60)).await;
    let hub = &world.hub;
    let space = hub.space("sales").await;
    // An active version made from this package file, for this Python,
    // with a lockfile of its own.
    let python = python_version();
    let project = format!(
        "schema_version = 1\n[space]\nname = \"sales\"\ntype = \"fastapi\"\n\
         [runtime]\npython = \"{python}\"\n"
    );
    let bundle = hub
        .upload(
            space.id,
            &[
                ("openseat.toml", &project),
                ("main.py", MAIN_PY),
                ("uv.lock", UV_LOCK),
                ("requirements.txt", "fastapi\n"),
                ("pylock.toml", PYLOCK),
            ],
        )
        .await;
    let first = hub
        .deployer
        .create_deployment_of(space.id, DeployFrom::Bundle(bundle), hub.user, false, false)
        .await
        .unwrap();
    let first = hub.finish(first.id).await;
    assert_eq!(
        first.state,
        DeploymentState::Succeeded,
        "{:?}",
        hub.deployer.deployment_error(&first)
    );

    let space = hub.reload(space.id).await;
    world.mode("fail");
    let ended = world.deploy(&space, "fastapi\n").await;
    let lines = hub.log_lines(ended.id).join("\n");
    assert!(lines.contains("its pylock.toml is used again"), "{lines}");
    assert!(!world.called(), "uv was run");
    let stored = hub.layout.bundle(space.id, ended.bundle_id.unwrap());
    assert_eq!(
        std::fs::read_to_string(stored.join("pylock.toml")).unwrap(),
        PYLOCK
    );

    // Another package file is resolved anew (and here fails).
    let ended = world.deploy(&space, "fastapi  # changed\n").await;
    let error = hub.deployer.deployment_error(&ended).unwrap();
    assert_eq!(error.code, ErrorCode::ConnectResolveFailed);
    assert!(world.called());
}
