//! What every backend must do for the volumes of a galaxy (GX-25 to GX-27),
//! and what one without volumes must refuse.

use super::runs::wait_ended;
use super::{Harness, http_get, wait_ready};
use crate::backend::{Backend, InstanceRef, VolumeUse};
use crate::error::{Error as Marked, refused_before_start};
use openseat_types::error::{ErrorCode, Result};
use openseat_types::id::{SpaceId, VolumeId};
use openseat_types::spec::{InstanceSpec, RunEnd, RunSpec, RunStatus, VolumeMount};
use std::time::{Duration, Instant};

const READY: Duration = Duration::from_secs(20);
const RUN: Duration = Duration::from_secs(60);
const QUOTA: u64 = 64 * 1024 * 1024;

/// Every case of a kind that has volumes, one after the other. Each makes
/// its volumes with a quota that is only measured, which needs nothing of
/// the file system. `keeps_read_only`: whether the kind enforces a mount
/// that is read-only; `process` does not (GX-26).
pub async fn run_all<B: Backend>(backend: &B, harness: &Harness, keeps_read_only: bool) {
    let support = backend.volume_support().await;
    assert!(support.volumes, "this kind has volumes: {support:?}");
    two_instances_share_a_volume(backend, harness, keeps_read_only).await;
    a_volume_is_removed_whole_and_only_it(backend, harness).await;
    refuses_a_volume_that_is_not_there(backend, harness).await;
}

/// The mount of `volume` at `/mnt/<name>`, and the variable that says where
/// it is, as the Hub gives both.
fn mounted(volume: VolumeId, name: &str, read_only: bool) -> (VolumeMount, (String, String)) {
    let target = format!("/mnt/{name}");
    let variable = format!("OPENSEAT_VOLUME_{}", name.to_uppercase());
    let mount = VolumeMount {
        volume_id: volume,
        target: target.clone().into(),
        read_only,
    };
    (mount, (variable, target))
}

fn with_volume(mut spec: InstanceSpec, volume: VolumeId, read_only: bool) -> InstanceSpec {
    let (mount, variable) = mounted(volume, "shared", read_only);
    spec.volumes.push(mount);
    spec.env.extend([variable]);
    spec
}

fn run_with_volume(mut spec: RunSpec, volume: VolumeId, name: &str) -> RunSpec {
    let (mount, variable) = mounted(volume, name, false);
    spec.volumes.push(mount);
    spec.env.extend([variable]);
    spec
}

/// What the instance's variable names as the place of its volume.
async fn place_of<B: Backend>(backend: &B, instance: &InstanceRef) -> String {
    let (_, body) = http_get(backend, instance, "/env").await.expect("/env");
    let env: std::collections::BTreeMap<String, String> =
        serde_json::from_str(&body).expect("the variables");
    env["OPENSEAT_VOLUME_SHARED"].clone()
}

/// Removes a volume that nothing uses any more, waiting a moment for the
/// last process that used it.
async fn remove<B: Backend>(backend: &B, volume: VolumeId) -> bool {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match backend.remove_volume(volume).await {
            Ok(removed) => return removed,
            Err(e) => {
                let busy = Marked::of(&e).is_some_and(|e| e.retryable());
                assert!(busy && Instant::now() < deadline, "removing a volume: {e}");
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    }
}

async fn end_run<B: Backend>(backend: &B, spec: RunSpec) {
    let run = backend.start_run(spec).await.expect("a run with volumes");
    let status = wait_ended(backend, &run, RUN).await;
    assert!(
        matches!(
            status,
            RunStatus::Ended {
                end: RunEnd::Success,
                ..
            }
        ),
        "{status:?}"
    );
    backend.finish_run(&run, false).await.expect("finish");
    backend.remove_run(&run).await.expect("remove the run");
}

/// Two spaces mount one volume: what an instance of the first writes with
/// mode 0640, an instance and a run of others read. Each finds the volume
/// by its variable. The second mounts it read-only, and cannot write there
/// when the kind enforces that.
pub async fn two_instances_share_a_volume<B: Backend>(
    backend: &B,
    harness: &Harness,
    keeps_read_only: bool,
) {
    let volume = VolumeId::new();
    backend
        .create_volume(volume, QUOTA, false, None)
        .await
        .expect("create a volume");
    let twice = backend.create_volume(volume, QUOTA, false, None).await;
    let twice = twice.expect_err("one id is one volume");
    assert_eq!(
        Marked::of(&twice),
        Some(Marked::Refused("the volume".to_owned())),
        "{twice}"
    );
    let writer = with_volume(harness.spec(&[]), volume, false);
    let reader = with_volume(harness.spec_in(SpaceId::new(), &[]), volume, true);
    let writer = backend.start(writer).await.expect("start with a volume");
    let reader = backend.start(reader).await.expect("start with a volume");
    wait_ready(backend, &writer, READY).await;
    wait_ready(backend, &reader, READY).await;
    let at = place_of(backend, &writer).await;
    let (status, body) = http_get(
        backend,
        &writer,
        &format!("/write?path={at}/from-one&mode=640"),
    )
    .await
    .expect("write");
    assert_eq!(status, 200, "{body}");
    let at = place_of(backend, &reader).await;
    let (status, body) = http_get(backend, &reader, &format!("/read?path={at}/from-one"))
        .await
        .expect("read");
    assert_eq!((status, body.as_str()), (200, "written by an instance"));
    if keeps_read_only {
        let (status, body) = http_get(
            backend,
            &reader,
            &format!("/write?path={at}/from-the-reader"),
        )
        .await
        .expect("an answer");
        assert_ne!(status, 200, "written through a read-only mount");
        assert!(body.contains("Read-only file system"), "{status}: {body}");
    }
    let script = "grep -q 'written by an instance' \"$OPENSEAT_VOLUME_SHARED/from-one\"";
    end_run(
        backend,
        run_with_volume(harness.run_spec(script), volume, "shared"),
    )
    .await;
    let holds = backend.measure_volume(volume).await.expect("measure");
    assert!(holds.bytes > 0, "{holds:?}");
    assert_eq!((holds.files, holds.unshared), (1, 0), "{holds:?}");
    backend
        .resize_volume(volume, 2 * QUOTA, false)
        .await
        .expect("a measured quota is only the Hub's number");
    for instance in [&writer, &reader] {
        backend
            .stop(instance, Duration::from_secs(5))
            .await
            .expect("stop");
    }
    assert!(remove(backend, volume).await, "there was one");
    assert!(!remove(backend, volume).await, "there is none any more");
}

/// A volume goes with all that is in it, a directory without the right to
/// write included, and a link in it is removed, not what it names. Nothing
/// is taken from the volume beside it.
pub async fn a_volume_is_removed_whole_and_only_it<B: Backend>(backend: &B, harness: &Harness) {
    let (gone, kept) = (VolumeId::new(), VolumeId::new());
    for volume in [gone, kept] {
        backend
            .create_volume(volume, QUOTA, false, None)
            .await
            .expect("create a volume");
    }
    // `chmod 500` keeps the set-group-ID bit that a directory of a volume
    // has, and a unit of the `systemd` kind may not set that bit; with five
    // digits the bit goes.
    let script = "set -e; umask 007; echo kept > $OPENSEAT_VOLUME_KEPT/file; \
                  echo too > $OPENSEAT_VOLUME_KEPT/other; \
                  mkdir -p $OPENSEAT_VOLUME_GONE/deep/er; \
                  echo gone > $OPENSEAT_VOLUME_GONE/deep/er/file; \
                  ln -s $OPENSEAT_VOLUME_KEPT $OPENSEAT_VOLUME_GONE/link; \
                  ln -s $OPENSEAT_VOLUME_KEPT/file $OPENSEAT_VOLUME_GONE/deep/link; \
                  chmod 00500 $OPENSEAT_VOLUME_GONE/deep/er";
    let spec = run_with_volume(harness.run_spec(script), gone, "gone");
    end_run(backend, run_with_volume(spec, kept, "kept")).await;
    let before = backend.measure_volume(kept).await.expect("measure");
    assert_eq!(before.files, 2);
    let VolumeUse { files, .. } = backend.measure_volume(gone).await.expect("measure");
    assert_eq!(files, 3, "a file and two links, followed by nobody");
    assert!(remove(backend, gone).await);
    not_there(backend.measure_volume(gone).await);
    assert_eq!(
        backend.measure_volume(kept).await.expect("measure"),
        before,
        "the volume beside it is as it was"
    );
    assert!(remove(backend, kept).await);
}

/// The answer about a volume that is not there, to a call that is no start.
fn not_there<T: std::fmt::Debug>(answer: Result<T>) {
    let e = answer.expect_err("there is no such volume");
    assert_eq!(e.code, ErrorCode::VolumeNotFound, "{e}");
    assert_eq!(
        Marked::of(&e),
        Some(Marked::NotFound("the volume".to_owned())),
        "{e}"
    );
}

/// A spec that names a volume the backend did not make starts nothing.
pub async fn refuses_a_volume_that_is_not_there<B: Backend>(backend: &B, harness: &Harness) {
    let volume = VolumeId::new();
    let spec = with_volume(harness.spec(&[]), volume, false);
    let instance = InstanceRef::new(spec.instance_id.clone());
    let refused = backend.start(spec).await.expect_err("no such volume");
    assert!(
        refused.message.contains(&volume.to_string()),
        "it names the volume: {refused}"
    );
    assert_eq!(refused.code, ErrorCode::VolumeNotFound, "{refused}");
    assert!(refused_before_start(&refused), "{refused:?}");
    assert!(backend.status(&instance).await.is_err(), "nothing started");
    not_there(backend.measure_volume(volume).await);
    backend
        .resize_volume(volume, QUOTA, false)
        .await
        .expect("nothing is asked for a quota that is only measured");
    assert!(!backend.remove_volume(volume).await.expect("none is there"));
}

/// For a kind without volumes: each call on a volume and each start with
/// one is `volume.unsupported`, and nothing is started (carried from D1).
pub async fn a_kind_without_volumes_refuses_the_spec<B: Backend>(backend: &B, harness: &Harness) {
    let support = backend.volume_support().await;
    assert!(!support.volumes && !support.hard_quota, "{support:?}");
    assert!(support.reason.is_some(), "it says why: {support:?}");
    let volume = VolumeId::new();
    fn unsupported<T>(what: &str, answer: Result<T>) -> openseat_types::Error {
        let error = answer.err().unwrap_or_else(|| panic!("{what} was done"));
        assert_eq!(error.code, ErrorCode::VolumeUnsupported, "{what}: {error}");
        error
    }
    unsupported(
        "create",
        backend.create_volume(volume, QUOTA, false, None).await,
    );
    unsupported("resize", backend.resize_volume(volume, QUOTA, false).await);
    unsupported("measure", backend.measure_volume(volume).await);
    unsupported("remove", backend.remove_volume(volume).await);

    let spec = with_volume(harness.spec(&[]), volume, true);
    let instance = InstanceRef::new(spec.instance_id.clone());
    let refused = unsupported("start", backend.start(spec).await);
    assert!(refused_before_start(&refused), "{refused:?}");
    assert!(backend.status(&instance).await.is_err(), "nothing started");
    let spec = run_with_volume(harness.run_spec("true"), volume, "shared");
    let run = crate::backend::RunRef {
        run_id: spec.run_id,
        instance_id: spec.instance_id.clone(),
    };
    let refused = unsupported("start_run", backend.start_run(spec).await);
    assert!(refused_before_start(&refused), "{refused:?}");
    assert_ne!(backend.run_was_started(&run).await, Some(true));
    assert!(!harness.layout().run_scratch(run.run_id).exists());
}
