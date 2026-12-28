//! The volumes of the `systemd` kind (GX-65): the root helper makes, resizes,
//! measures and removes them, and mounts them into units.

use super::SystemdBackend;
use super::helper_client::HelperError;
use super::protocol::HelperErrorCode;
use crate::backend::{MadeVolume, VolumeSupport, VolumeUse};
use crate::error::mark_not_started;
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::id::VolumeId;
use openseat_types::shared::volumes::Looks;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::time::Instant;

/// The first pause before a busy helper is asked again, and the longest.
const BUSY_PAUSE: (Duration, Duration) = (Duration::from_millis(200), Duration::from_secs(1));

/// How long a request that the helper answers "busy" is asked again.
pub(crate) const BUSY_FOR: Duration = Duration::from_secs(10);

/// What the configuration says of volumes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VolumeSettings {
    /// `isolation.volume_gids` is set: there are groups for volumes.
    pub volume_gids: bool,
    /// `storage.project_ids` is set: there are projects for hard quotas.
    pub project_ids: bool,
}

#[derive(Debug)]
pub(super) struct Volumes {
    settings: VolumeSettings,
    /// [`BUSY_FOR`], but in tests.
    busy_for: Duration,
}

impl Default for Volumes {
    fn default() -> Self {
        Self {
            settings: VolumeSettings::default(),
            busy_for: BUSY_FOR,
        }
    }
}

impl Volumes {
    pub(super) async fn when_free<T, F>(
        &self,
        ask: impl Fn() -> F,
    ) -> std::result::Result<T, HelperError>
    where
        F: Future<Output = std::result::Result<T, HelperError>>,
    {
        when_free(self.busy_for, ask).await
    }
}

/// Asks until the helper is not busy, for a bounded time. It answers
/// "busy" before it changed anything: another request works on the
/// volume or the unit, or a process that used the volume is ending.
pub(crate) async fn when_free<T, F>(
    busy_for: Duration,
    ask: impl Fn() -> F,
) -> std::result::Result<T, HelperError>
where
    F: Future<Output = std::result::Result<T, HelperError>>,
{
    let until = Instant::now() + busy_for;
    let (mut pause, longest) = BUSY_PAUSE;
    loop {
        let answer = ask().await;
        let busy = answer.as_ref().is_err_and(HelperError::is_busy);
        if !busy || Instant::now() + pause > until {
            return answer;
        }
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(longest);
    }
}

/// The Hub's error for the helper's answer to a request about volumes. A
/// code without one of its own is what it always was, `instance.lost`. The
/// helper's words can name a device or a program of the host: they are for
/// the log, and whoever asked gets a sentence of the Hub's.
pub(crate) fn volume_error(error: HelperError) -> Error {
    tracing::warn!("a request about a volume failed: {error}");
    if error.is_unsupported_version() {
        return Error::new(
            ErrorCode::VolumeUnsupported,
            format!(
                "this backend has no volumes: openseat-helper is of an earlier release that does \
                 not have them ({error}). Upgrade openseat-helper to the Hub's release"
            ),
        );
    }
    let refused = match &error {
        HelperError::Refused { code, .. } => Some(code),
        _ => None,
    };
    let (code, why) = match refused {
        Some(HelperErrorCode::VolumeNoGid) => (
            ErrorCode::VolumeUnsupported,
            "this backend has no group for a volume now; ask an administrator of this Hub, who \
             finds in its log what to set",
        ),
        Some(HelperErrorCode::VolumeQuotaUnavailable) => (
            ErrorCode::VolumeQuotaUnavailable,
            "the hard quota of the volume cannot be set on this backend now; ask an administrator \
             of this Hub, who finds the reason in its log",
        ),
        Some(HelperErrorCode::VolumeTargetInvalid) => (
            ErrorCode::VolumePathInvalid,
            "a volume cannot be mounted at this path; choose another one under `/mnt`",
        ),
        Some(HelperErrorCode::VolumeTooMany) => (
            ErrorCode::VolumeTooMany,
            "the space has too many volumes for one start; unmount one",
        ),
        Some(HelperErrorCode::Busy) => {
            return crate::error::busy(
                "the volume",
                "openseat-helper works on the volume or the app now; try again later",
            );
        }
        Some(HelperErrorCode::VolumeUnknown) => {
            return crate::error::unknown_volume("this backend has no such volume");
        }
        Some(HelperErrorCode::VolumeExists) => {
            return crate::error::refused("the volume", "there is such a volume already");
        }
        _ => {
            let mut other: Error = error.into();
            other.message = "openseat-helper did not do what was asked for a volume; ask an \
                             administrator of this Hub, who finds the reason in its log"
                .to_owned();
            return other;
        }
    };
    Error::new(code, why)
}

/// The error of a start with volumes. `tidy`: what the Hub had made for it
/// is removed. The helper looks at the volumes before it makes anything,
/// so such a refusal has started nothing, and is no crash of the content.
/// `volumes` are the ones of the start: an unknown one is named, since the
/// space can have several.
pub(super) fn start_error(error: HelperError, tidy: bool, volumes: &[VolumeId]) -> Error {
    let unknown = match &error {
        HelperError::Refused {
            code: HelperErrorCode::VolumeUnknown,
            message,
        } => volumes.iter().find(|id| message.contains(&id.to_string())),
        _ => None,
    };
    let before = error.is_unsupported_version()
        || matches!(
            &error,
            HelperError::Refused {
                code: HelperErrorCode::Busy
                    | HelperErrorCode::VolumeNoGid
                    | HelperErrorCode::VolumeQuotaUnavailable
                    | HelperErrorCode::VolumeExists
                    | HelperErrorCode::VolumeUnknown
                    | HelperErrorCode::VolumeTargetInvalid
                    | HelperErrorCode::VolumeTooMany,
                ..
            }
        );
    let mut coded = volume_error(error);
    if let Some(id) = unknown {
        coded.message = format!("this backend has no volume {id}");
    }
    if before && tidy {
        mark_not_started(coded)
    } else {
        coded
    }
}

/// Whether the file system `device` has project quotas and enforces them,
/// by its line of `mountinfo`; otherwise what is missing. The helper judges
/// it the same way when it makes a volume.
fn project_quotas(mountinfo: &str, device: u64) -> std::result::Result<(), String> {
    let number = format!(
        "{}:{}",
        rustix::fs::major(device),
        rustix::fs::minor(device)
    );
    let (kind, options) = mountinfo
        .lines()
        .find_map(|line| {
            // `id parent major:minor root point options [fields] - type
            // source options of the file system`
            let (mount, system) = line.split_once(" - ")?;
            if mount.split(' ').nth(2) != Some(number.as_str()) {
                return None;
            }
            let mut fields = system.split(' ');
            Some((fields.next()?, fields.nth(1)?))
        })
        .ok_or("its file system is not among the mounts")?;
    if !matches!(kind, "ext4" | "xfs") {
        return Err(format!("it is on {kind}; project quotas need XFS or ext4"));
    }
    if options
        .split(',')
        .any(|o| matches!(o, "prjquota" | "pquota"))
    {
        Ok(())
    } else {
        Err(format!(
            "its file system ({kind}) is mounted without project quotas; mount it with `prjquota`"
        ))
    }
}

/// The file system that `path` is on, or will be on once it is made.
fn device_of(path: &Path) -> std::io::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    let mut at = path;
    loop {
        match (std::fs::metadata(at), at.parent()) {
            (Ok(meta), _) => return Ok(meta.dev()),
            (Err(e), Some(parent)) if e.kind() == std::io::ErrorKind::NotFound => at = parent,
            (Err(e), _) => return Err(e),
        }
    }
}

/// Why a volume in `dir` cannot have a hard quota, as far as the Hub sees.
pub(crate) async fn no_hard_quota(
    looks: &Looks,
    project_ids: bool,
    dir: PathBuf,
) -> Option<String> {
    if !project_ids {
        return Some(
            "`storage.project_ids` is not set, so there are no projects for hard quotas".to_owned(),
        );
    }
    let shown = dir.display().to_string();
    let seen = looks
        .look(move || {
            let device = device_of(&dir)?;
            let mounts = std::fs::read_to_string("/proc/self/mountinfo")?;
            Ok(project_quotas(&mounts, device))
        })
        .await;
    let why = match seen {
        Ok(Ok(())) => return None,
        Ok(Err(why)) => why,
        Err(e) => format!("its file system could not be looked at: {e}"),
    };
    Some(format!("`{shown}` has no hard quotas: {why}"))
}

impl SystemdBackend {
    /// Says what the configuration has for volumes; without it the kind
    /// says that it has none.
    #[must_use]
    pub fn with_volume_settings(mut self, settings: VolumeSettings) -> Self {
        self.volumes.settings = settings;
        self
    }

    /// Refuses when the helper is of a release before volumes, naming its
    /// version. Asked before anything is made.
    pub(super) async fn require_volumes(&self) -> Result<()> {
        self.client.require_volumes().await.map_err(volume_error)
    }

    pub(super) async fn volumes_here(&self) -> VolumeSupport {
        if let Err(e) = self.require_volumes().await {
            return VolumeSupport::none(e.message);
        }
        if !self.volumes.settings.volume_gids {
            return VolumeSupport::none(
                "`isolation.volume_gids` is not set, so there are no groups for volumes; choose a \
                 range nothing on this host uses, for example [70000, 70999]",
            );
        }
        let project_ids = self.volumes.settings.project_ids;
        let looks = Looks::of_process();
        let reason = no_hard_quota(&looks, project_ids, self.layout.volumes_dir()).await;
        VolumeSupport {
            volumes: true,
            hard_quota: reason.is_none(),
            reason,
        }
    }

    pub(super) async fn make_volume(
        &self,
        id: VolumeId,
        quota: u64,
        hard: bool,
    ) -> Result<MadeVolume> {
        self.require_volumes().await?;
        let (gid, project_id) = self
            .volumes
            .when_free(|| self.client.create_volume(id, quota, hard))
            .await
            .map_err(volume_error)?;
        Ok(MadeVolume {
            group_id: Some(gid),
            project_id,
        })
    }

    pub(super) async fn set_volume_quota(
        &self,
        id: VolumeId,
        quota: u64,
        hard: bool,
    ) -> Result<()> {
        self.require_volumes().await?;
        // A quota that is only measured is the Hub's number alone.
        if !hard {
            return Ok(());
        }
        self.volumes
            .when_free(|| self.client.resize_volume(id, quota))
            .await
            .map_err(volume_error)
    }

    pub(super) async fn volume_use(&self, id: VolumeId) -> Result<VolumeUse> {
        self.require_volumes().await?;
        self.volumes
            .when_free(|| self.client.measure_volume(id))
            .await
            .map_err(volume_error)
    }

    pub(super) async fn take_volume_away(&self, id: VolumeId) -> Result<bool> {
        self.require_volumes().await?;
        self.volumes
            .when_free(|| self.client.remove_volume(id))
            .await
            .map_err(volume_error)
    }
}

#[cfg(test)]
mod tests {
    use super::super::SystemdBackend;
    use super::super::protocol::{
        HelperErrorCode, Operation, Outcome, Reply, Request, Response, decode_body, decode_len,
        encode_frame,
    };
    use super::*;
    use crate::backend::{Backend, MadeVolume, VolumeUse};
    use crate::conformance::test_spec;
    use crate::env::BuildSettings;
    use crate::error::{Error as Marked, refused_before_start};
    use crate::systemd::helper_client::HelperClient;
    use openseat_types::error::{Error, ErrorCode, Result};
    use openseat_types::id::{RunId, VolumeId};
    use openseat_types::paths::Layout;
    use openseat_types::spec::{InstanceSpec, RunSpec, VolumeMount};
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    type Answer = Arc<dyn Fn(&Operation) -> Option<Outcome> + Send + Sync>;

    /// A helper that can be replaced by one of an earlier release while the
    /// Hub runs, and answers as that one does: a request it cannot parse is
    /// `invalid` with the id 0, one of an old operation in a later version
    /// is `unsupported_version`, both in its own version.
    struct Host {
        _dir: tempfile::TempDir,
        layout: Layout,
        backend: SystemdBackend,
        newest: Arc<AtomicU32>,
        asked: Arc<Mutex<Vec<(u32, &'static str)>>>,
    }

    impl Host {
        fn asked(&self) -> Vec<(u32, &'static str)> {
            std::mem::take(&mut *self.asked.lock().unwrap())
        }
    }

    fn refusal(code: HelperErrorCode) -> Outcome {
        Outcome::Error {
            code,
            message: "the helper's words".into(),
        }
    }

    /// `answer` answers what it wants; the rest succeeds.
    fn host(newest: u32, answer: Answer) -> Host {
        let dir = tempfile::Builder::new()
            .prefix("osv")
            .tempdir_in("/tmp")
            .unwrap();
        let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
        let socket = dir.path().join("helper.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let newest = Arc::new(AtomicU32::new(newest));
        let asked: Arc<Mutex<Vec<(u32, &'static str)>>> = Arc::default();
        let (speaks, seen, data) = (Arc::clone(&newest), Arc::clone(&asked), layout.clone());
        tokio::spawn(async move {
            while let Ok((mut conn, _)) = listener.accept().await {
                let mut prefix = [0u8; 4];
                conn.read_exact(&mut prefix).await.unwrap();
                let mut body = vec![0u8; decode_len(prefix).unwrap()];
                conn.read_exact(&mut body).await.unwrap();
                let request: Request = decode_body(&body).unwrap();
                seen.lock()
                    .unwrap()
                    .push((request.version, request.operation.name()));
                let newest = speaks.load(Ordering::SeqCst);
                let (id, outcome) = if request.operation.version() > newest {
                    (0, refusal(HelperErrorCode::Invalid))
                } else if request.version > newest {
                    (request.id, refusal(HelperErrorCode::UnsupportedVersion))
                } else {
                    let outcome = answer(&request.operation).unwrap_or_else(|| Outcome::Ok {
                        reply: match &request.operation {
                            Operation::List => Reply::Units { units: Vec::new() },
                            Operation::PrepareSpace { space_id } => Reply::Path {
                                path: data.space_data(*space_id),
                            },
                            Operation::VolumeCreate { hard, .. } => Reply::Volume {
                                gid: 70001,
                                project_id: hard.then_some(9),
                            },
                            Operation::VolumeMeasure { .. } => Reply::VolumeSize {
                                bytes: 8192,
                                files: 2,
                                unshared: 1,
                                unshared_paths: vec!["mine".into()],
                            },
                            Operation::VolumeRemove { .. } => Reply::Removed { removed: true },
                            _ => Reply::Done,
                        },
                    });
                    (request.id, outcome)
                };
                let response = Response {
                    version: request.version.min(newest),
                    id,
                    outcome,
                };
                let _ = conn.write_all(&encode_frame(&response).unwrap()).await;
            }
        });
        let mut backend = SystemdBackend::new(
            layout.clone(),
            HelperClient::new(&socket),
            BuildSettings::default(),
        )
        .with_volume_settings(VolumeSettings {
            volume_gids: true,
            project_ids: false,
        });
        backend.volumes.busy_for = Duration::from_millis(500);
        Host {
            _dir: dir,
            layout,
            backend,
            newest,
            asked,
        }
    }

    fn mount() -> VolumeMount {
        VolumeMount {
            volume_id: VolumeId::new(),
            target: "/mnt/shared".into(),
            read_only: false,
        }
    }

    fn spec(volumes: Vec<VolumeMount>) -> InstanceSpec {
        let mut spec = test_spec(vec!["python".into(), "app.py".into()], BTreeMap::new());
        spec.volumes = volumes;
        spec
    }

    fn run_spec(volumes: Vec<VolumeMount>) -> RunSpec {
        let like = spec(Vec::new());
        RunSpec {
            run_id: RunId::new(),
            instance_id: like.instance_id,
            space_id: like.space_id,
            version_id: like.version_id,
            command: like.command,
            env: like.env,
            workdir: like.workdir,
            bundle_path: like.bundle_path,
            env_path: Some(like.env_path),
            interpreter_path: Some(like.interpreter_path),
            space_data_path: like.space_data_path,
            work_path: None,
            output_path: None,
            tool_paths: Vec::new(),
            limits: like.limits,
            network: like.network,
            loopback: false,
            timeout: openseat_types::units::Duration::from_mins(1),
            state: None,
            params_file: None,
            image: None,
            volumes,
        }
    }

    /// Everything that names a volume, by name.
    async fn everything(b: &SystemdBackend) -> Vec<(&'static str, Result<()>)> {
        let id = VolumeId::new();
        vec![
            (
                "volume_create",
                b.create_volume(id, 1 << 20, true, None).await.map(drop),
            ),
            ("volume_resize", b.resize_volume(id, 1 << 21, true).await),
            ("volume_measure", b.measure_volume(id).await.map(drop)),
            ("volume_remove", b.remove_volume(id).await.map(drop)),
            (
                "start_instance",
                b.start(spec(vec![mount()])).await.map(drop),
            ),
            (
                "start_run",
                Backend::start_run(b, run_spec(vec![mount()]))
                    .await
                    .map(drop),
            ),
        ]
    }

    fn is_start(name: &str) -> bool {
        name.starts_with("start_")
    }

    /// GX-65: the kind asks which version the helper speaks before it does
    /// anything for a volume, and a helper of version 8 makes none. A start
    /// without volumes is as it was.
    /// A directory that does not answer is a reason, and soon.
    #[tokio::test]
    async fn a_directory_that_stands_still_has_no_hard_quotas() {
        let looks = Looks::new(Duration::from_millis(100));
        let (stands, ends) = std::sync::mpsc::channel::<()>();
        let ends = std::sync::Mutex::new(ends);
        looks.threads().set_before(move || {
            let _ = ends.lock().unwrap().recv();
        });
        for says in [
            "did not answer in time",
            "did not answer in time",
            "still wait",
        ] {
            let why = no_hard_quota(&looks, true, "/".into()).await.unwrap();
            assert!(why.contains(says), "{why}");
        }
        drop(stands);
    }

    #[tokio::test]
    async fn an_older_helper_makes_no_volume() {
        let host = host(8, Arc::new(|_| None));
        for (name, answer) in everything(&host.backend).await {
            let e = answer.expect_err(name);
            assert_eq!(e.code, ErrorCode::VolumeUnsupported, "{name}: {e}");
            assert!(e.message.contains("version 8"), "{name}: {e}");
            assert!(e.message.contains("Upgrade openseat-helper"), "{name}: {e}");
            assert_eq!(refused_before_start(&e), is_start(name), "{name}");
        }
        assert_eq!(host.asked(), [(9, "list"); 6], "only the version is asked");
        assert!(!host.layout.run_dir().join("i").exists(), "nothing is made");
        let support = host.backend.volume_support().await;
        assert!(!support.volumes && !support.hard_quota);
        assert!(support.reason.unwrap().contains("version 8"));
        host.asked();

        host.backend.start(spec(Vec::new())).await.unwrap();
        assert_eq!(host.asked(), [(4, "prepare_space"), (2, "start_instance")]);
    }

    /// The answer of a helper that has volumes is kept, until one answers
    /// in an earlier version: also when that one cannot read the request
    /// at all, and answers with the id 0.
    #[tokio::test]
    async fn the_kept_answer_is_forgotten_when_the_helper_becomes_older() {
        let host = host(9, Arc::new(|_| None));
        let id = VolumeId::new();
        for _ in 0..2 {
            host.backend.measure_volume(id).await.unwrap();
        }
        assert_eq!(
            host.asked(),
            [(9, "list"), (9, "volume_measure"), (9, "volume_measure")],
            "asked once"
        );
        host.newest.store(8, Ordering::SeqCst);
        for asked in [(9, "volume_measure"), (9, "list")] {
            let e = host.backend.measure_volume(id).await.unwrap_err();
            assert_eq!(e.code, ErrorCode::VolumeUnsupported, "{e}");
            assert!(e.message.contains("version 8"), "{e}");
            assert_eq!(host.asked(), [asked]);
        }
        // The same for a start: the helper read nothing, so nothing is left.
        host.newest.store(9, Ordering::SeqCst);
        host.backend.measure_volume(id).await.unwrap();
        host.newest.store(8, Ordering::SeqCst);
        let started = spec(vec![mount()]);
        let dir = host.layout.instance_run_dir(&started.instance_id);
        let e = host.backend.start(started).await.unwrap_err();
        assert_eq!(e.code, ErrorCode::VolumeUnsupported, "{e}");
        assert!(refused_before_start(&e) && !dir.exists());
    }

    #[tokio::test]
    async fn the_helpers_answers_are_what_the_caller_gets() {
        let host = host(9, Arc::new(|_| None));
        let (b, id) = (&host.backend, VolumeId::new());
        assert_eq!(
            b.create_volume(id, 1 << 20, true, None).await.unwrap(),
            MadeVolume {
                group_id: Some(70001),
                project_id: Some(9)
            }
        );
        assert_eq!(
            b.measure_volume(id).await.unwrap(),
            VolumeUse {
                bytes: 8192,
                files: 2,
                unshared: 1,
                unshared_paths: vec!["mine".into()]
            }
        );
        b.resize_volume(id, 1 << 21, true).await.unwrap();
        assert!(b.remove_volume(id).await.unwrap());
        host.asked();
        // There is nothing to set for a quota that is only measured.
        b.resize_volume(id, 1 << 21, false).await.unwrap();
        assert_eq!(host.asked(), []);
    }

    /// The helper answers "busy" before it changed anything, when another
    /// request works on the volume or the unit: the kind asks again itself.
    #[tokio::test]
    async fn a_busy_helper_is_asked_again() {
        let left = Arc::new(AtomicU32::new(0));
        let times = Arc::clone(&left);
        let host = host(
            9,
            Arc::new(move |operation| {
                let named = operation.name().starts_with("volume_")
                    || operation.name().starts_with("start_");
                (named
                    && times
                        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                        .is_ok())
                .then(|| refusal(HelperErrorCode::Busy))
            }),
        );
        let id = VolumeId::new();
        left.store(1, Ordering::SeqCst);
        host.backend.measure_volume(id).await.unwrap();
        left.store(1, Ordering::SeqCst);
        assert!(host.backend.remove_volume(id).await.unwrap());
        left.store(1, Ordering::SeqCst);
        host.backend.start(spec(vec![mount()])).await.unwrap();
        assert_eq!(left.load(Ordering::SeqCst), 0);

        // One that stays busy is answered as busy, after a while: the
        // caller may ask again, and a start has made nothing.
        left.store(u32::MAX, Ordering::SeqCst);
        for (name, answer) in everything(&host.backend).await {
            let e = answer.expect_err(name);
            assert_eq!(e.code, ErrorCode::DeployInProgress, "{name}: {e}");
            assert!(!e.message.contains("the helper's words"), "{name}: {e}");
            if is_start(name) {
                assert!(refused_before_start(&e), "{name}: {e:?}");
            } else {
                assert!(Marked::of(&e).is_some_and(|m| m.retryable()), "{name}");
            }
        }
    }

    /// The table of codes: what each of the helper's is to the Hub.
    #[tokio::test]
    async fn the_helpers_codes_become_the_hubs() {
        for (code, expected) in [
            (HelperErrorCode::VolumeNoGid, ErrorCode::VolumeUnsupported),
            (
                HelperErrorCode::VolumeQuotaUnavailable,
                ErrorCode::VolumeQuotaUnavailable,
            ),
            (
                HelperErrorCode::VolumeTargetInvalid,
                ErrorCode::VolumePathInvalid,
            ),
            (HelperErrorCode::VolumeTooMany, ErrorCode::VolumeTooMany),
            (HelperErrorCode::VolumeUnknown, ErrorCode::VolumeNotFound),
            (HelperErrorCode::VolumeExists, ErrorCode::InstanceLost),
            (HelperErrorCode::Failed, ErrorCode::InstanceLost),
        ] {
            let host = host(
                9,
                Arc::new(move |operation| {
                    let name = operation.name();
                    (name.starts_with("volume_") || name.starts_with("start_"))
                        .then(|| refusal(code))
                }),
            );
            for (name, answer) in everything(&host.backend).await {
                let e: Error = answer.expect_err(name);
                assert_eq!(e.code, expected, "{name} {code:?}: {e}");
                assert!(!e.message.contains("the helper's words"), "{name}: {e}");
                if code == HelperErrorCode::VolumeUnknown && !is_start(name) {
                    let marked = Some(Marked::NotFound("the volume".into()));
                    assert_eq!(Marked::of(&e), marked, "{name}");
                }
                // `failed` can come from a start that went part of the way.
                assert_eq!(
                    refused_before_start(&e),
                    is_start(name) && code != HelperErrorCode::Failed,
                    "{name} {code:?}"
                );
            }
        }
    }

    /// A start with several volumes says which of them is not there, and
    /// nothing else of the helper's words.
    #[test]
    fn a_start_names_the_volume_that_is_not_there() {
        let ids = [VolumeId::new(), VolumeId::new()];
        let refused = |message: String| {
            let code = HelperErrorCode::VolumeUnknown;
            start_error(HelperError::Refused { code, message }, true, &ids)
        };
        let e = refused(format!("volume {} is unknown: secret words", ids[1]));
        assert!(e.message.contains(&ids[1].to_string()), "{e}");
        assert!(!e.message.contains(&ids[0].to_string()), "{e}");
        assert!(!e.message.contains("secret"), "{e}");
        assert_eq!(e.code, ErrorCode::VolumeNotFound);
        assert!(refused_before_start(&e));
        let other = VolumeId::new();
        let e = refused(format!("volume {other} is unknown"));
        assert!(!e.message.contains(&other.to_string()), "{e}");
    }

    /// The Hub looks for project quotas as the helper does.
    #[test]
    fn project_quotas_are_read_from_the_mounts() {
        let of = |system: &str| {
            let lines = format!(
                "22 1 8:1 / / rw,relatime shared:1 - ext4 /dev/root rw\n\
                 40 22 8:17 / /data rw,relatime shared:2 - {system}\n"
            );
            project_quotas(&lines, rustix::fs::makedev(8, 17))
        };
        for good in [
            "ext4 /dev/sdb1 rw,prjquota",
            "xfs /dev/sdb1 rw,attr2,prjquota",
            "xfs /dev/sdb1 rw,pquota",
        ] {
            assert_eq!(of(good), Ok(()), "{good}");
        }
        for (bad, why) in [
            ("ext4 /dev/sdb1 rw,usrquota", "mount it with `prjquota`"),
            ("xfs /dev/sdb1 rw,noprjquota", "mount it with `prjquota`"),
            ("btrfs /dev/sdb1 rw,prjquota", "need XFS or ext4"),
        ] {
            assert!(of(bad).unwrap_err().contains(why), "{bad}");
        }
        let elsewhere = project_quotas("", rustix::fs::makedev(8, 17));
        assert!(elsewhere.unwrap_err().contains("not among the mounts"));
    }

    #[tokio::test]
    async fn the_kind_says_what_its_configuration_lacks_for_volumes() {
        let mut host = host(9, Arc::new(|_| None));
        let support = host.backend.volume_support().await;
        assert!(support.volumes && !support.hard_quota);
        assert!(support.reason.unwrap().contains("storage.project_ids"));
        host.backend.volumes.settings = VolumeSettings {
            volume_gids: false,
            project_ids: true,
        };
        let support = host.backend.volume_support().await;
        assert!(!support.volumes && !support.hard_quota);
        assert!(support.reason.unwrap().contains("isolation.volume_gids"));
    }
}
