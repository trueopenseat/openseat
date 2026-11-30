//! The systemd backend: each instance is a transient service unit started
//! by the root helper. This module is the Hub's side of it.
//!
//! NOT RUN AGAINST SYSTEMD. The machine this was written on has no systemd
//! and no helper. What is tested is the request format, its validation, and
//! this client against a stand-in helper socket. The unit template, and
//! with it every protection, is the helper's and is unresolved in the
//! specification; until `openseat-hub check` has established them, this
//! backend declares every protection missing.

pub mod helper_client;
pub mod protocol;
pub mod runtime_dir;

use crate::backend::{
    Backend, Capabilities, Check, EnvKind, EnvironmentRef, EnvironmentSpec, Established,
    ExitReason, InstanceRef, ListedInstance, LogSink, ProbeResult, ProtectionReport, Status,
    io_error, unknown_instance,
};
use crate::env::{BuildJob, BuildOutcome, BuildRunner, BuildSettings, EnvBuilder};
use crate::logs::{self, LogStream};
use crate::probe;
use helper_client::{HelperClient, HelperError};
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::id::{InstanceId, SpaceId};
use openseat_types::paths::{Layout, build_unit, instance_unit};
use openseat_types::spec::InstanceSpec;
use protocol::{ENV_FILE_NAME, Operation, Procedure, UnitInfo, UnitState};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::net::UnixStream;

/// The backend over the helper.
#[derive(Debug)]
pub struct SystemdBackend {
    layout: Layout,
    client: Arc<HelperClient>,
    builder: EnvBuilder,
    protections: RwLock<Vec<ProtectionReport>>,
}

impl SystemdBackend {
    pub fn new(layout: Layout, client: HelperClient, mut builds: BuildSettings) -> Self {
        builds.backend = "systemd".to_owned();
        let not_checked = Established::missing(
            "not established yet; `openseat-hub check` tests each protection through the helper",
        );
        Self {
            builder: EnvBuilder::new(layout.clone(), builds),
            layout,
            client: Arc::new(client),
            protections: RwLock::new(Capabilities::uniform("systemd", &not_checked).protections),
        }
    }

    /// Records what `check` established. Until this is called, every
    /// protection is declared missing.
    pub fn set_protections(&self, protections: Vec<ProtectionReport>) {
        *self.protections.write().unwrap_or_else(|e| e.into_inner()) = protections;
    }

    pub fn env_builder(&self) -> &EnvBuilder {
        &self.builder
    }

    fn status_of(&self, instance: &InstanceId, info: &UnitInfo) -> Status {
        match info.state {
            UnitState::Activating => Status::Starting,
            UnitState::Active if self.layout.instance_socket(instance).exists() => Status::Running,
            UnitState::Active => Status::Starting,
            UnitState::Exited | UnitState::Failed => Status::Exited {
                code: info.exit_code,
                reason: if info.oom_killed {
                    ExitReason::OomKilled
                } else if let Some(signal) = info.signal {
                    ExitReason::Signalled(signal)
                } else {
                    ExitReason::Exited
                },
            },
        }
    }
}

/// The id of the instance a unit name belongs to.
fn instance_of_unit(unit: &str) -> Option<InstanceId> {
    let id: InstanceId = unit
        .strip_prefix("openseat-i-")?
        .strip_suffix(".service")?
        .parse()
        .ok()?;
    (instance_unit(&id) == unit).then_some(id)
}

impl Backend for SystemdBackend {
    fn capabilities(&self) -> Capabilities {
        let mut caps = Capabilities::uniform("systemd", &Established::Tested);
        caps.protections = self
            .protections
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        caps
    }

    async fn prepare(&self, spec: EnvironmentSpec, log: LogSink) -> Result<EnvironmentRef> {
        let runner = HelperRunner {
            client: Arc::clone(&self.client),
            layout: self.layout.clone(),
        };
        self.builder.prepare(spec, log, &runner).await
    }

    async fn start(&self, spec: InstanceSpec) -> Result<InstanceRef> {
        let instance = InstanceRef::new(spec.instance_id.clone());
        if spec.command.is_empty() {
            return Err(Error::new(
                ErrorCode::InstanceExitedAtStart,
                "the launch command is empty; the content type or the space's `[launch]` \
                 must give one",
            ));
        }
        // The secrets go into a file of the Hub, never into the request for
        // a unit, whose properties any local process can read.
        let run_dir = runtime_dir::create(&self.layout, &spec.metadata, &spec.env)
            .map_err(|e| io_error("cannot create the instance's runtime directory", &e))?;
        let operation = Operation::StartInstance {
            instance_id: spec.instance_id.clone(),
            space_id: spec.space_id,
            bundle_path: spec.bundle_path,
            env_path: spec.env_path,
            interpreter_path: spec.interpreter_path,
            command: spec.command,
            workdir: spec.workdir,
            limits: spec.limits,
            network: spec.network,
            env_file: run_dir.join(ENV_FILE_NAME),
        };
        if let Err(e) = self.client.start(operation).await {
            let _ = runtime_dir::remove(&self.layout, &instance.instance_id);
            return Err(e.into());
        }
        Ok(instance)
    }

    async fn stop(&self, instance: &InstanceRef, grace: Duration) -> Result<()> {
        let unit = instance_unit(&instance.instance_id);
        match self.client.stop(&unit, grace).await {
            Ok(()) => {}
            Err(e) if e.is_not_found() => {}
            Err(e) => return Err(e.into()),
        }
        runtime_dir::remove(&self.layout, &instance.instance_id)
            .map_err(|e| io_error("cannot remove the instance's runtime directory", &e))
    }

    async fn list(&self) -> Result<Vec<ListedInstance>> {
        let units = self.client.list().await.map_err(Error::from)?;
        let mut listed = Vec::new();
        for info in &units {
            // Build units and anything else are not instances.
            let Some(id) = instance_of_unit(&info.unit) else {
                continue;
            };
            listed.push(ListedInstance {
                metadata: runtime_dir::read_metadata(&self.layout, &id),
                status: self.status_of(&id, info),
                instance: InstanceRef::new(id),
            });
        }
        // A runtime directory without a unit is removed: its instance is
        // gone, for example since a reboot.
        let dirs = runtime_dir::list(&self.layout)
            .map_err(|e| io_error("cannot read the runtime directory", &e))?;
        for id in dirs {
            if !listed.iter().any(|l| l.instance.instance_id == id) {
                let _ = runtime_dir::remove(&self.layout, &id);
            }
        }
        listed.sort_by(|a, b| a.instance.instance_id.cmp(&b.instance.instance_id));
        Ok(listed)
    }

    async fn status(&self, instance: &InstanceRef) -> Result<Status> {
        let unit = instance_unit(&instance.instance_id);
        match self.client.unit_status(&unit).await {
            Ok(info) => Ok(self.status_of(&instance.instance_id, &info)),
            Err(e) if e.is_not_found() => {
                if self.layout.instance_run_dir(&instance.instance_id).exists() {
                    // Started by this Hub and no longer known to systemd.
                    Ok(Status::Exited {
                        code: None,
                        reason: ExitReason::Lost,
                    })
                } else {
                    Err(unknown_instance(instance))
                }
            }
            Err(e) => Err(e.into()),
        }
    }

    async fn probe(&self, instance: &InstanceRef, check: &Check) -> ProbeResult {
        probe::probe_socket(&self.layout.instance_socket(&instance.instance_id), check).await
    }

    async fn connect(&self, instance: &InstanceRef) -> Result<UnixStream> {
        if !self.layout.instance_run_dir(&instance.instance_id).exists() {
            return Err(unknown_instance(instance));
        }
        UnixStream::connect(self.layout.instance_socket(&instance.instance_id))
            .await
            .map_err(|e| {
                Error::new(
                    ErrorCode::InstanceLost,
                    format!("cannot connect to instance `{instance}`: {e}"),
                )
            })
    }

    async fn logs(
        &self,
        instance: &InstanceRef,
        from_offset: u64,
        follow: bool,
    ) -> Result<LogStream> {
        let path = logs::instance_log(&self.layout, &instance.instance_id);
        if !path.exists() && !self.layout.instance_run_dir(&instance.instance_id).exists() {
            return Err(unknown_instance(instance));
        }
        Ok(logs::read(path, from_offset, follow))
    }

    async fn prepare_space(&self, space: SpaceId) -> Result<PathBuf> {
        let path = self
            .client
            .path(Operation::PrepareSpace { space_id: space })
            .await
            .map_err(Error::from)?;
        // The helper is trusted; a wrong answer is still better caught here
        // than in an instance that writes to the wrong place.
        if path != self.layout.space_data(space) {
            return Err(Error::new(
                ErrorCode::InstanceLost,
                format!(
                    "openseat-helper prepared `{}`, not the space's data directory; the Hub \
                     and the helper disagree about the data directory",
                    path.display()
                ),
            ));
        }
        Ok(path)
    }

    async fn remove_space(&self, space: SpaceId) -> Result<()> {
        match self
            .client
            .perform(Operation::RemoveSpace { space_id: space })
            .await
        {
            Err(e) if !e.is_not_found() => Err(e.into()),
            _ => Ok(()),
        }
    }
}

/// Runs a build in a build unit. The helper makes the unit's commands
/// itself from the procedure's name; the commands in the job are what the
/// `process` backend runs and are not sent.
struct HelperRunner {
    client: Arc<HelperClient>,
    layout: Layout,
}

impl BuildRunner for HelperRunner {
    async fn run(&self, job: &BuildJob) -> Result<BuildOutcome> {
        let (procedure, lockfile) = match job.kind {
            EnvKind::PythonUvLock => (Procedure::PythonUvLock, "uv.lock"),
            EnvKind::PythonPylock => (Procedure::PythonPylock, "pylock.toml"),
            EnvKind::RRenv => (Procedure::RRenv, "renv.lock"),
        };
        let build = |make: fn(openseat_types::id::BuildId, String) -> Operation| {
            make(job.build_id, job.environment_key.clone())
        };
        let cleanup = || async {
            let _ = self
                .client
                .perform(build(|build_id, environment_key| Operation::RemoveBuild {
                    build_id,
                    environment_key,
                }))
                .await;
        };
        self.client
            .perform(build(|build_id, environment_key| Operation::PrepareBuild {
                build_id,
                environment_key,
            }))
            .await
            .map_err(Error::from)?;
        let started = self
            .client
            .start(Operation::StartBuild {
                build_id: job.build_id,
                lockfile: self
                    .layout
                    .build(job.build_id)
                    .join("project")
                    .join(lockfile),
                interpreter_path: job.interpreter.clone(),
                environment_key: job.environment_key.clone(),
                procedure,
                proxy_port: job.proxy_port,
            })
            .await;
        if let Err(e) = started {
            cleanup().await;
            return Err(e.into());
        }
        let unit = build_unit(job.build_id);
        let deadline = Instant::now() + job.timeout;
        let outcome = loop {
            match self.client.unit_status(&unit).await {
                Ok(info) => match info.state {
                    UnitState::Exited => break BuildOutcome::Succeeded,
                    UnitState::Failed => {
                        break BuildOutcome::Failed {
                            step: 0,
                            code: info.exit_code,
                        };
                    }
                    UnitState::Activating | UnitState::Active => {}
                },
                Err(e) => {
                    let _ = self.client.stop(&unit, Duration::ZERO).await;
                    cleanup().await;
                    return Err(explain_lost_build(e));
                }
            }
            if Instant::now() >= deadline {
                break BuildOutcome::TimedOut;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        };
        // The unit's record is released in every case.
        let _ = self.client.stop(&unit, Duration::ZERO).await;
        if outcome == BuildOutcome::Succeeded {
            // Hands the environment to the Hub's user and removes the
            // scratch directory.
            self.client
                .perform(build(|build_id, environment_key| Operation::FinishBuild {
                    build_id,
                    environment_key,
                }))
                .await
                .map_err(Error::from)?;
        } else {
            cleanup().await;
        }
        Ok(outcome)
    }
}

fn explain_lost_build(err: HelperError) -> Error {
    Error::new(
        ErrorCode::DeployInterrupted,
        format!("the build's unit could not be followed: {err}. Deploy again"),
    )
}

#[cfg(test)]
mod tests {
    use super::helper_client::fake_helper::FakeHelper;
    use super::protocol::{HelperErrorCode, Outcome, Reply, Request};
    use super::*;
    use crate::backend::Protection;
    use crate::conformance::test_spec;
    use crate::env::{BuildStep, LocalRunner};
    use openseat_types::id::BuildId;
    use std::collections::{BTreeMap, HashMap};
    use std::sync::Mutex;

    // Nothing here ran against systemd. The stand-in helper keeps units in
    // a map and answers as the protocol says a helper would.

    type Units = Arc<Mutex<HashMap<String, UnitInfo>>>;

    fn unit(name: &str, state: UnitState) -> UnitInfo {
        UnitInfo {
            unit: name.to_owned(),
            state,
            exit_code: None,
            signal: None,
            oom_killed: false,
        }
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        layout: Layout,
        helper: FakeHelper,
        units: Units,
        backend: SystemdBackend,
    }

    /// `build_ends` is the state a build unit is in when first asked.
    fn fixture(build_ends: UnitState) -> Fixture {
        let dir = tempfile::Builder::new()
            .prefix("oss")
            .tempdir_in("/tmp")
            .unwrap();
        let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
        let units: Units = Arc::default();
        let (map, data) = (Arc::clone(&units), layout.clone());
        let helper = FakeHelper::start(Arc::new(move |request: &Request| {
            let mut units = map.lock().unwrap();
            let done = Outcome::Ok { reply: Reply::Done };
            let not_found = Outcome::Error {
                code: HelperErrorCode::NotFound,
                message: "no such unit".into(),
            };
            match &request.operation {
                Operation::StartInstance {
                    instance_id,
                    command,
                    ..
                } => {
                    if command[0] == "refuse-me" {
                        return Outcome::Error {
                            code: HelperErrorCode::Invalid,
                            message: "the command is not allowed".into(),
                        };
                    }
                    let name = instance_unit(instance_id);
                    units.insert(name.clone(), unit(&name, UnitState::Active));
                    done
                }
                Operation::StartBuild { build_id, .. } => {
                    let name = build_unit(*build_id);
                    let mut info = unit(&name, build_ends);
                    if build_ends == UnitState::Failed {
                        info.exit_code = Some(2);
                    }
                    units.insert(name, info);
                    done
                }
                Operation::Stop { unit, .. } => match units.remove(unit) {
                    Some(_) => done,
                    None => not_found,
                },
                Operation::List => Outcome::Ok {
                    reply: Reply::Units {
                        units: units.values().cloned().collect(),
                    },
                },
                Operation::UnitStatus { unit } => match units.get(unit) {
                    Some(info) => Outcome::Ok {
                        reply: Reply::Unit { unit: info.clone() },
                    },
                    None => not_found,
                },
                Operation::PrepareSpace { space_id } => Outcome::Ok {
                    reply: Reply::Path {
                        path: data.space_data(*space_id),
                    },
                },
                _ => done,
            }
        }));
        let backend = SystemdBackend::new(
            layout.clone(),
            HelperClient::new(&helper.socket),
            BuildSettings::default(),
        );
        Fixture {
            _dir: dir,
            layout,
            helper,
            units,
            backend,
        }
    }

    fn spec() -> InstanceSpec {
        let mut env = BTreeMap::new();
        env.insert("API_KEY".to_owned(), "s3cret-value".to_owned());
        test_spec(vec!["python".into(), "app.py".into()], env)
    }

    #[tokio::test]
    async fn every_protection_is_missing_until_a_check_has_established_it() {
        let f = fixture(UnitState::Exited);
        let caps = f.backend.capabilities();
        assert_eq!(caps.kind, "systemd");
        assert_eq!(caps.missing(&Protection::ALL).len(), 6);
        let err = caps.require(&[Protection::FsIsolation]).unwrap_err();
        assert_eq!(err.code, ErrorCode::IsolationProtectionMissing);

        let mut established = caps.protections.clone();
        established[0].instances = Established::Tested;
        f.backend.set_protections(established);
        let caps = f.backend.capabilities();
        assert!(caps.has(Protection::FsIsolation));
        assert!(!caps.has(Protection::DistinctIdentity));
    }

    #[tokio::test]
    async fn starting_writes_the_runtime_directory_and_sends_no_secret_to_the_helper() {
        let f = fixture(UnitState::Exited);
        let spec = spec();
        let id = spec.instance_id.clone();
        let instance = f.backend.start(spec.clone()).await.unwrap();
        let run_dir = f.layout.instance_run_dir(&id);
        assert!(run_dir.join("meta.json").is_file());
        let env_file = std::fs::read(run_dir.join(ENV_FILE_NAME)).unwrap();
        assert!(String::from_utf8_lossy(&env_file).contains("API_KEY=s3cret-value"));

        let requests = f.helper.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 1);
        let sent = serde_json::to_string(&requests[0]).unwrap();
        assert!(
            !sent.contains("s3cret-value"),
            "the secret went over the socket: {sent}"
        );
        assert!(!sent.contains("API_KEY"));
        match &requests[0].operation {
            Operation::StartInstance {
                env_file, command, ..
            } => {
                assert_eq!(*env_file, run_dir.join(ENV_FILE_NAME));
                assert_eq!(*command, spec.command);
            }
            other => panic!("unexpected {other:?}"),
        }

        // Active without a socket is still starting.
        assert_eq!(f.backend.status(&instance).await.unwrap(), Status::Starting);
        std::fs::write(f.layout.instance_socket(&id), b"").unwrap();
        assert_eq!(f.backend.status(&instance).await.unwrap(), Status::Running);
        let listed = f.backend.list().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].metadata.as_ref(), Some(&spec.metadata));
        assert_eq!(listed[0].status, Status::Running);

        f.backend
            .stop(&instance, Duration::from_secs(2))
            .await
            .unwrap();
        assert!(!run_dir.exists(), "stop removes the runtime directory");
        assert_eq!(
            f.helper.operations(),
            [
                "start_instance",
                "unit_status",
                "unit_status",
                "list",
                "stop"
            ]
        );
        // Stopping what is gone succeeds; asking about it does not.
        f.backend.stop(&instance, Duration::ZERO).await.unwrap();
        let err = f.backend.status(&instance).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::InstanceLost);
    }

    #[tokio::test]
    async fn a_start_the_helper_refuses_leaves_no_runtime_directory() {
        let f = fixture(UnitState::Exited);
        let mut refused = spec();
        refused.command = vec!["refuse-me".into()];
        let run_dir = f.layout.instance_run_dir(&refused.instance_id);
        let err = f.backend.start(refused).await.unwrap_err();
        assert!(
            err.message.contains("the command is not allowed"),
            "{}",
            err.message
        );
        assert!(!run_dir.exists());

        let mut empty = spec();
        empty.command.clear();
        let err = f.backend.start(empty).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::InstanceExitedAtStart);
        assert_eq!(
            f.helper.operations(),
            ["start_instance"],
            "an empty command is not sent"
        );
    }

    #[tokio::test]
    async fn listing_reports_how_units_ended_and_tidies_what_has_no_unit() {
        let f = fixture(UnitState::Exited);
        let oom = f.backend.start(spec()).await.unwrap();
        let killed = f.backend.start(spec()).await.unwrap();
        let orphan = f.backend.start(spec()).await.unwrap();
        let no_meta = f.backend.start(spec()).await.unwrap();
        {
            let mut units = f.units.lock().unwrap();
            let entry = units.get_mut(&instance_unit(&oom.instance_id)).unwrap();
            entry.state = UnitState::Failed;
            entry.oom_killed = true;
            let entry = units.get_mut(&instance_unit(&killed.instance_id)).unwrap();
            entry.state = UnitState::Failed;
            entry.signal = Some(9);
            // A unit that vanished, as after a reboot.
            units.remove(&instance_unit(&orphan.instance_id));
            // Units that are not instances are not listed.
            let build = build_unit(BuildId::new());
            units.insert(build.clone(), unit(&build, UnitState::Active));
            units.insert(
                "sshd.service".into(),
                unit("sshd.service", UnitState::Active),
            );
        }
        std::fs::remove_file(
            f.layout
                .instance_run_dir(&no_meta.instance_id)
                .join("meta.json"),
        )
        .unwrap();

        assert_eq!(
            f.backend.status(&orphan).await.unwrap(),
            Status::Exited {
                code: None,
                reason: ExitReason::Lost
            }
        );
        let listed = f.backend.list().await.unwrap();
        assert_eq!(listed.len(), 3);
        let find = |i: &InstanceRef| listed.iter().find(|l| l.instance == *i).unwrap();
        assert_eq!(
            find(&oom).status,
            Status::Exited {
                code: None,
                reason: ExitReason::OomKilled
            }
        );
        assert_eq!(
            find(&killed).status,
            Status::Exited {
                code: None,
                reason: ExitReason::Signalled(9)
            }
        );
        assert!(
            find(&no_meta).metadata.is_none(),
            "unreadable metadata is reported, not invented"
        );
        assert!(
            !f.layout.instance_run_dir(&orphan.instance_id).exists(),
            "a directory without a unit is removed"
        );
    }

    #[tokio::test]
    async fn without_a_helper_nothing_starts_and_the_error_says_so() {
        let dir = tempfile::Builder::new()
            .prefix("oss")
            .tempdir_in("/tmp")
            .unwrap();
        let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
        let backend = SystemdBackend::new(
            layout.clone(),
            HelperClient::new(dir.path().join("no-helper.sock")),
            BuildSettings::default(),
        );
        let spec = spec();
        let run_dir = layout.instance_run_dir(&spec.instance_id);
        let err = backend.start(spec).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::IsolationProtectionMissing);
        assert!(!run_dir.exists());
        assert!(backend.list().await.is_err());
    }

    #[tokio::test]
    async fn space_directories_go_through_the_helper() {
        let f = fixture(UnitState::Exited);
        let space = SpaceId::new();
        assert_eq!(
            f.backend.prepare_space(space).await.unwrap(),
            f.layout.space_data(space)
        );
        f.backend.remove_space(space).await.unwrap();
        assert_eq!(f.helper.operations(), ["prepare_space", "remove_space"]);
    }

    fn job(layout: &Layout) -> BuildJob {
        BuildJob {
            build_id: BuildId::new(),
            kind: EnvKind::PythonUvLock,
            environment_key: "c".repeat(64),
            interpreter: "/opt/python/bin/python3".into(),
            proxy_port: 40000,
            steps: vec![BuildStep {
                program: "/bin/false".into(),
                args: vec![],
            }],
            env: BTreeMap::new(),
            workdir: layout.data_dir().to_path_buf(),
            log: layout.data_dir().join("build.log"),
            timeout: Duration::from_secs(5),
        }
    }

    #[tokio::test]
    async fn a_build_runs_as_a_unit_and_is_handed_over_when_it_succeeds() {
        let f = fixture(UnitState::Exited);
        let runner = HelperRunner {
            client: Arc::new(HelperClient::new(&f.helper.socket)),
            layout: f.layout.clone(),
        };
        let job = job(&f.layout);
        assert_eq!(runner.run(&job).await.unwrap(), BuildOutcome::Succeeded);
        assert_eq!(
            f.helper.operations(),
            [
                "prepare_build",
                "start_build",
                "unit_status",
                "stop",
                "finish_build"
            ]
        );
        let requests = f.helper.requests.lock().unwrap().clone();
        match &requests[1].operation {
            Operation::StartBuild {
                lockfile,
                procedure,
                proxy_port,
                environment_key,
                ..
            } => {
                assert_eq!(
                    *lockfile,
                    f.layout.build(job.build_id).join("project/uv.lock")
                );
                assert_eq!(*procedure, Procedure::PythonUvLock);
                assert_eq!(*proxy_port, 40000);
                assert_eq!(*environment_key, job.environment_key);
            }
            other => panic!("unexpected {other:?}"),
        }
        // The commands of the job are not what the helper is sent.
        let sent = serde_json::to_string(&requests).unwrap();
        assert!(!sent.contains("/bin/false"));
    }

    #[tokio::test]
    async fn a_failed_build_is_removed_not_handed_over() {
        let f = fixture(UnitState::Failed);
        let runner = HelperRunner {
            client: Arc::new(HelperClient::new(&f.helper.socket)),
            layout: f.layout.clone(),
        };
        let outcome = runner.run(&job(&f.layout)).await.unwrap();
        assert_eq!(
            outcome,
            BuildOutcome::Failed {
                step: 0,
                code: Some(2)
            }
        );
        assert_eq!(
            f.helper.operations(),
            [
                "prepare_build",
                "start_build",
                "unit_status",
                "stop",
                "remove_build"
            ]
        );
    }

    #[tokio::test]
    async fn a_build_that_runs_past_its_time_limit_is_stopped() {
        let f = fixture(UnitState::Active);
        let runner = HelperRunner {
            client: Arc::new(HelperClient::new(&f.helper.socket)),
            layout: f.layout.clone(),
        };
        let mut job = job(&f.layout);
        job.timeout = Duration::from_millis(300);
        assert_eq!(runner.run(&job).await.unwrap(), BuildOutcome::TimedOut);
        let operations = f.helper.operations();
        assert_eq!(operations[operations.len() - 2..], ["stop", "remove_build"]);
        assert!(f.units.lock().unwrap().is_empty(), "the unit was stopped");
    }

    #[tokio::test]
    async fn the_same_job_runs_as_plain_commands_on_the_local_runner() {
        // The two runners take one job: this is what lets the `process`
        // backend and this one share the procedures.
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("data"), dir.path().join("run"));
        std::fs::create_dir_all(layout.data_dir()).unwrap();
        let outcome = LocalRunner.run(&job(&layout)).await.unwrap();
        assert_eq!(
            outcome,
            BuildOutcome::Failed {
                step: 0,
                code: Some(1)
            }
        );
    }
}
