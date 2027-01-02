//! The Hub's side of the helper's socket: one connection, one request, one
//! response.

use super::protocol::{
    CARGO_CACHE_PROTOCOL_VERSION, CREDENTIALS_PROTOCOL_VERSION, ELIXIR_PROTOCOL_VERSION,
    FrameError, HELPER_SOCKET, HelperErrorCode, MOVE_PROTOCOL_VERSION, Operation, Outcome,
    PROTOCOL_VERSION, ProbeCheck, RUST_PROTOCOL_VERSION, Reply, Request, Response, UnitInfo,
    VOLUMES_PROTOCOL_VERSION, decode_body, decode_len, encode_frame,
};
use crate::backend::VolumeUse;
use openseat_types::error::{Error, ErrorCode};
use openseat_types::helper_protocol::MIN_DEADLINE_GRACE_MS;
use openseat_types::helper_protocol::stop_wait;
use openseat_types::id::{BuildId, InstanceId, RunId, SpaceId, VolumeId};
use openseat_types::paths::Prefix;
use openseat_types::spec::{RunFinished, RunStatus};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

/// How long the helper is given for each operation of a move: it walks a
/// space's whole data tree (C78).
pub const MOVE_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// How long the helper is given to measure or to remove a volume. It walks
/// the volume's tree and ends a walk itself after 300 seconds: its own
/// answer comes first.
const VOLUME_WALK_TIMEOUT: Duration = Duration::from_secs(330);

/// How long the helper is given to make a volume or to set its quota: it
/// asks the file system's own programs, each with a limit of its own.
const VOLUME_TIMEOUT: Duration = Duration::from_secs(120);

/// How long the helper is given to copy crates or to hand over a `target`
/// directory, which can have many thousand files. The helper ends such work
/// itself after five minutes.
const CARGO_CACHE_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// What went wrong with a request to the helper.
#[derive(Debug)]
pub enum HelperError {
    /// The helper cannot be reached or did not answer in time.
    Unavailable(String),
    /// The helper answered with something that is not a valid response to
    /// this request.
    Protocol(String),
    /// The helper speaks an earlier protocol version than the request
    /// needs: it is of an earlier release.
    OlderHelper(String),
    /// The helper answered and refused.
    Refused {
        code: HelperErrorCode,
        message: String,
    },
}

impl HelperError {
    /// Whether the helper is of an earlier release that does not know the
    /// request's protocol version or operation.
    pub fn is_older_helper(&self) -> bool {
        matches!(self, HelperError::OlderHelper(_))
    }

    /// Whether the helper does not speak the request's protocol version:
    /// it answered in an earlier one, or said so with its own code.
    pub fn is_unsupported_version(&self) -> bool {
        matches!(
            self,
            HelperError::OlderHelper(_)
                | HelperError::Refused {
                    code: HelperErrorCode::UnsupportedVersion,
                    ..
                }
        )
    }

    /// Whether the helper answered that another request works on the
    /// same space (C117(4)): the same request asked again later can
    /// succeed. Every other refusal of a move is final.
    pub fn is_busy(&self) -> bool {
        matches!(
            self,
            HelperError::Refused {
                code: HelperErrorCode::Busy,
                ..
            }
        )
    }

    pub fn is_not_found(&self) -> bool {
        matches!(
            self,
            HelperError::Refused {
                code: HelperErrorCode::NotFound,
                ..
            }
        )
    }
}

impl std::fmt::Display for HelperError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HelperError::Unavailable(why) => write!(
                f,
                "cannot reach openseat-helper: {why}. Check that `openseat-helper.service` \
                 is running"
            ),
            HelperError::Protocol(why) => write!(
                f,
                "openseat-helper gave an answer the Hub cannot use: {why}. Check that the \
                 Hub and the helper are of the same release"
            ),
            HelperError::OlderHelper(why) => write!(
                f,
                "openseat-helper is of an earlier release: {why}. Install the helper of the \
                 Hub's release"
            ),
            HelperError::Refused { code, message } => {
                write!(f, "openseat-helper refused ({code:?}): {message}")
            }
        }
    }
}

impl std::error::Error for HelperError {}

impl From<HelperError> for Error {
    fn from(err: HelperError) -> Self {
        // Asked again: a move works on the space, or a unit of it was
        // stopped a moment ago (C117(4)).
        if err.is_busy() {
            return crate::error::busy("the space's data", err.to_string());
        }
        let code = match &err {
            // Without the helper nothing can be started in a sandbox.
            HelperError::Unavailable(_) => ErrorCode::IsolationProtectionMissing,
            HelperError::Protocol(_)
            | HelperError::OlderHelper(_)
            | HelperError::Refused { .. } => ErrorCode::InstanceLost,
        };
        Error::new(code, err.to_string())
    }
}

/// A client of the helper.
#[derive(Debug)]
pub struct HelperClient {
    socket: PathBuf,
    timeout: Duration,
    next_id: AtomicU64,
    /// The names of the installation's units: the stop time of a unit
    /// depends on its kind.
    prefix: Prefix,
    /// Whether the helper has answered a request of version 7.
    reads_rust: std::sync::atomic::AtomicBool,
    /// Whether the helper has answered a request of version 8.
    reads_credentials: std::sync::atomic::AtomicBool,
    /// Whether the helper has answered a request of version 9.
    reads_volumes: std::sync::atomic::AtomicBool,
    /// Whether the helper has answered a request of version 10.
    reads_elixir: std::sync::atomic::AtomicBool,
    /// Whether the helper has answered a request of version 11.
    reads_cargo_cache: std::sync::atomic::AtomicBool,
}

impl Default for HelperClient {
    fn default() -> Self {
        Self::new(HELPER_SOCKET)
    }
}

impl HelperClient {
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        Self {
            socket: socket.into(),
            // Stopping a unit waits for its grace period; see `stop`.
            timeout: Duration::from_secs(30),
            next_id: AtomicU64::new(1),
            prefix: Prefix::default(),
            reads_rust: std::sync::atomic::AtomicBool::new(false),
            reads_credentials: std::sync::atomic::AtomicBool::new(false),
            reads_volumes: std::sync::atomic::AtomicBool::new(false),
            reads_elixir: std::sync::atomic::AtomicBool::new(false),
            reads_cargo_cache: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// A client of the helper of `prefix`, at that prefix's socket and no
    /// other: the path is derived, never configured (C156(2)).
    pub fn for_prefix(prefix: &Prefix) -> Self {
        let mut client = Self::new(prefix.helper_socket());
        client.prefix = prefix.clone();
        client
    }

    /// The prefix whose helper this client talks to.
    pub fn prefix(&self) -> &Prefix {
        &self.prefix
    }

    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// Sends one operation and returns the helper's reply.
    pub async fn call(&self, operation: Operation) -> std::result::Result<Reply, HelperError> {
        self.call_within(operation, self.timeout).await
    }

    /// Gives the helper a deadline on the clock that counts from boot
    /// and goes on in a suspension (C91). `grace` is `cluster.run_grace`.
    /// The helper reads that clock itself and arms a timer for what is
    /// left.
    pub async fn set_deadline(
        &self,
        unit: String,
        deadline_ms: u64,
        grace: Duration,
    ) -> std::result::Result<Reply, HelperError> {
        let grace_ms = u64::try_from(grace.as_millis()).unwrap_or(u64::MAX);
        self.call(Operation::SetDeadline {
            unit,
            deadline_ms,
            grace_ms,
        })
        .await
    }

    /// Asks whether the helper can arm a deadline at all: sends the
    /// request for a unit of a run that was never there. A helper that
    /// has the request says that there is no such unit going
    /// (`not_found`), and arms nothing; a helper of an earlier release
    /// answers in its own version ([`HelperError::OlderHelper`]) and is
    /// `false`. Any other failure, the helper not answering among them,
    /// says nothing about the helper and is the error (C141(1)).
    pub async fn can_set_deadline(&self) -> std::result::Result<bool, HelperError> {
        let unit = self.prefix.run_unit(&InstanceId::new());
        match self
            .set_deadline(unit, 0, Duration::from_millis(MIN_DEADLINE_GRACE_MS))
            .await
        {
            Err(HelperError::Refused {
                code: HelperErrorCode::NotFound,
                ..
            }) => Ok(true),
            Err(error) if error.is_unsupported_version() => Ok(false),
            // It armed a timer for a unit that was not there: it knows
            // the request, and it is not what this release's helper does.
            Ok(_) => Ok(true),
            Err(other) => Err(other),
        }
    }

    /// Asks whether the helper reads version 7 of the protocol, which a
    /// Rust build, and an instance or a run without an interpreter, need.
    /// A helper of an earlier release cannot parse such a request: it
    /// answers `invalid` with the id 0, not `unsupported_version`, so the
    /// request that says is one of an old operation in version 7. An
    /// earlier helper answers it in its own version ([`HelperError::OlderHelper`])
    /// and is `false`; any other failure says nothing about the helper.
    pub async fn can_build_rust(&self) -> std::result::Result<bool, HelperError> {
        // A helper that answered once keeps its release until it is
        // restarted; the answer is forgotten when any request meets an
        // earlier version.
        if self.reads_rust.load(Ordering::Relaxed) {
            return Ok(true);
        }
        match self
            .call_in(Operation::List, RUST_PROTOCOL_VERSION, self.timeout)
            .await
        {
            Ok(_) => {
                self.reads_rust.store(true, Ordering::Relaxed);
                Ok(true)
            }
            Err(e) if e.is_unsupported_version() => Ok(false),
            Err(other) => Err(other),
        }
    }

    /// Asks whether the helper reads version 8 of the protocol, which a
    /// fetch step given registry tokens needs. As [`Self::can_build_rust`],
    /// by an old operation sent in the newer version.
    pub async fn can_pass_credentials(&self) -> std::result::Result<bool, HelperError> {
        if self.reads_credentials.load(Ordering::Relaxed) {
            return Ok(true);
        }
        match self
            .call_in(Operation::List, CREDENTIALS_PROTOCOL_VERSION, self.timeout)
            .await
        {
            Ok(_) => {
                self.reads_credentials.store(true, Ordering::Relaxed);
                Ok(true)
            }
            Err(e) if e.is_unsupported_version() => Ok(false),
            Err(other) => Err(other),
        }
    }

    /// Asks whether the helper reads version 10 of the protocol, which an
    /// Elixir build needs. As [`Self::can_build_rust`], by an old operation
    /// sent in the newer version.
    pub async fn can_build_elixir(&self) -> std::result::Result<bool, HelperError> {
        if self.reads_elixir.load(Ordering::Relaxed) {
            return Ok(true);
        }
        match self
            .call_in(Operation::List, ELIXIR_PROTOCOL_VERSION, self.timeout)
            .await
        {
            Ok(_) => {
                self.reads_elixir.store(true, Ordering::Relaxed);
                Ok(true)
            }
            Err(e) if e.is_unsupported_version() => Ok(false),
            Err(other) => Err(other),
        }
    }

    /// Asks whether the helper reads version 11 of the protocol, which a Rust
    /// build with a cache needs. As [`Self::can_build_rust`], by an old
    /// operation sent in the newer version.
    pub async fn can_cache_cargo(&self) -> std::result::Result<bool, HelperError> {
        if self.reads_cargo_cache.load(Ordering::Relaxed) {
            return Ok(true);
        }
        match self
            .call_in(Operation::List, CARGO_CACHE_PROTOCOL_VERSION, self.timeout)
            .await
        {
            Ok(_) => {
                self.reads_cargo_cache.store(true, Ordering::Relaxed);
                Ok(true)
            }
            Err(e) if e.is_unsupported_version() => Ok(false),
            Err(other) => Err(other),
        }
    }

    /// Has the helper copy the crates that a build's fetch phase downloaded
    /// to `Layout::cargo_incoming`.
    pub async fn collect_crates(&self, build_id: BuildId) -> std::result::Result<(), HelperError> {
        let operation = Operation::CollectCrates { build_id };
        match self.call_within(operation, CARGO_CACHE_TIMEOUT).await? {
            Reply::Done => Ok(()),
            other => Err(unexpected("collect_crates", &other)),
        }
    }

    /// `TakeTarget` or `KeepTarget`: whether a directory was moved.
    pub async fn move_target(
        &self,
        operation: Operation,
    ) -> std::result::Result<bool, HelperError> {
        let name = operation.name();
        match self.call_within(operation, CARGO_CACHE_TIMEOUT).await? {
            Reply::Target { moved } => Ok(moved),
            other => Err(unexpected(name, &other)),
        }
    }

    /// [`Self::perform`] for a request about a build that keeps its `target`
    /// directory: it walks many files, or waits for one that does.
    pub async fn perform_long(&self, operation: Operation) -> std::result::Result<(), HelperError> {
        let name = operation.name();
        match self.call_within(operation, CARGO_CACHE_TIMEOUT).await? {
            Reply::Done => Ok(()),
            other => Err(unexpected(name, &other)),
        }
    }

    /// Asks whether the helper reads version 9 of the protocol, which
    /// everything about volumes needs. As [`Self::can_build_rust`], by an
    /// old operation sent in the newer version; but the error of an earlier
    /// helper is kept, which names its version.
    pub async fn require_volumes(&self) -> std::result::Result<(), HelperError> {
        if self.reads_volumes.load(Ordering::Relaxed) {
            return Ok(());
        }
        self.call_in(Operation::List, VOLUMES_PROTOCOL_VERSION, self.timeout)
            .await?;
        self.reads_volumes.store(true, Ordering::Relaxed);
        Ok(())
    }

    /// Forgets what a helper was found to read, when one answered in the
    /// version `answered`: it was replaced by one of an earlier release.
    fn forget_newer_than(&self, answered: u32) {
        self.reads_rust.store(false, Ordering::Relaxed);
        if answered < CREDENTIALS_PROTOCOL_VERSION {
            self.reads_credentials.store(false, Ordering::Relaxed);
        }
        if answered < VOLUMES_PROTOCOL_VERSION {
            self.reads_volumes.store(false, Ordering::Relaxed);
        }
        if answered < ELIXIR_PROTOCOL_VERSION {
            self.reads_elixir.store(false, Ordering::Relaxed);
        }
        if answered < CARGO_CACHE_PROTOCOL_VERSION {
            self.reads_cargo_cache.store(false, Ordering::Relaxed);
        }
    }

    async fn call_within(
        &self,
        operation: Operation,
        limit: Duration,
    ) -> std::result::Result<Reply, HelperError> {
        // Each operation is sent in the oldest version that has it, so
        // that a helper of the earlier release still answers all but the
        // new ones. See `call_busy` for the exception.
        let version = operation.version();
        self.call_in(operation, version, limit).await
    }

    /// Sends an operation that a space's move can make wait in protocol
    /// version 4, in which the helper answers "busy" (asked again later,
    /// it can succeed) rather than a refusal (C121 (5)). A helper of an
    /// earlier release, which does not speak version 4, is asked again in
    /// the oldest version that has the operation.
    async fn call_busy(&self, operation: Operation) -> std::result::Result<Reply, HelperError> {
        let oldest = operation.version();
        if oldest >= MOVE_PROTOCOL_VERSION {
            return self.call_in(operation, oldest, self.timeout).await;
        }
        match self
            .call_in(operation.clone(), MOVE_PROTOCOL_VERSION, self.timeout)
            .await
        {
            Err(e) if e.is_unsupported_version() => {
                self.call_in(operation, oldest, self.timeout).await
            }
            answer => answer,
        }
    }

    async fn call_in(
        &self,
        operation: Operation,
        version: u32,
        limit: Duration,
    ) -> std::result::Result<Reply, HelperError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let name = operation.name();
        let request = Request {
            version,
            id,
            operation,
        };
        let frame = encode_frame(&request)
            .map_err(|e| HelperError::Protocol(format!("the `{name}` request: {e}")))?;
        let exchange = async {
            let mut stream = UnixStream::connect(&self.socket)
                .await
                .map_err(|e| HelperError::Unavailable(format!("{}: {e}", self.socket.display())))?;
            let io = |e: std::io::Error| HelperError::Unavailable(format!("during `{name}`: {e}"));
            stream.write_all(&frame).await.map_err(io)?;
            let mut prefix = [0u8; 4];
            stream.read_exact(&mut prefix).await.map_err(io)?;
            let len = decode_len(prefix).map_err(|e| HelperError::Protocol(e.to_string()))?;
            let mut body = vec![0u8; len];
            stream.read_exact(&mut body).await.map_err(io)?;
            decode_body::<Response>(&body)
                .map_err(|e: FrameError| HelperError::Protocol(e.to_string()))
        };
        let response = tokio::time::timeout(limit, exchange).await.map_err(|_| {
            HelperError::Unavailable(format!("no answer to `{name}` within {limit:?}"))
        })??;
        let older = response.version < version;
        if older {
            self.forget_newer_than(response.version);
        }
        // An earlier helper cannot read an operation or a field that a later
        // version added: it answers `invalid` in its own version, with the
        // id 0 too, and what is to report is the version.
        let unread = older
            && matches!(
                response.outcome,
                Outcome::Error {
                    code: HelperErrorCode::Invalid,
                    ..
                }
            );
        // A connection the helper refuses before it has read a request (a
        // caller whose user id is not the Hub's, a request that is not
        // complete) is answered in the helper's own version, with id 0, which
        // no request has. That version can be newer than the request's; the
        // refusal and its reason are what to report, not the version.
        if response.id == 0
            && !unread
            && let Outcome::Error { code, message } = response.outcome
        {
            return Err(HelperError::Refused { code, message });
        }
        if response.version != version {
            // A helper that does not know the request's version, or its
            // operation, answers in its own version.
            if older {
                return Err(HelperError::OlderHelper(format!(
                    "`{name}` needs protocol version {version}, and the helper answered in \
                     version {}",
                    response.version
                )));
            }
            return Err(HelperError::Protocol(format!(
                "the `{name}` request was of protocol version {version} and the answer is of \
                 version {}; the Hub speaks versions up to {PROTOCOL_VERSION}",
                response.version
            )));
        }
        if response.id != id {
            return Err(HelperError::Protocol(format!(
                "the answer is to request {}, not to request {id}",
                response.id
            )));
        }
        match response.outcome {
            Outcome::Ok { reply } => Ok(reply),
            Outcome::Error { code, message } => Err(HelperError::Refused { code, message }),
        }
    }

    async fn done(&self, operation: Operation) -> std::result::Result<(), HelperError> {
        let name = operation.name();
        match self.call(operation).await? {
            Reply::Done => Ok(()),
            other => Err(unexpected(name, &other)),
        }
    }

    /// Starts a unit: `StartInstance`, `StartBuild`, `StartResolve` or
    /// `StartRun`.
    pub async fn start(&self, operation: Operation) -> std::result::Result<(), HelperError> {
        debug_assert!(matches!(
            operation,
            Operation::StartInstance { .. }
                | Operation::StartBuild { .. }
                | Operation::StartResolve { .. }
                | Operation::StartRun { .. }
        ));
        self.done(operation).await
    }

    /// The time a stop of `unit` is allowed. The helper answers once the
    /// unit is gone: after the grace period, after up to its own wait for
    /// systemd ([`stop_wait`], the longest systemd can take and a margin),
    /// and after what it does then, such as cleaning an instance's runtime
    /// directory and taking its network down. Those last get the time any
    /// other request gets.
    pub fn stop_limit(&self, unit: &str, grace: Duration) -> Duration {
        grace
            .saturating_add(stop_wait(&self.prefix, unit))
            .saturating_add(self.timeout)
    }

    /// Stops a unit. The helper answers once the unit is gone, so the
    /// answer is given [`Self::stop_limit`].
    pub async fn stop(&self, unit: &str, grace: Duration) -> std::result::Result<(), HelperError> {
        let grace_ms = u64::try_from(grace.as_millis()).unwrap_or(u64::MAX);
        let limit = self.stop_limit(unit, grace);
        let operation = Operation::Stop {
            unit: unit.to_owned(),
            grace_ms,
        };
        match self.call_within(operation, limit).await? {
            Reply::Done => Ok(()),
            other => Err(unexpected("stop", &other)),
        }
    }

    pub async fn list(&self) -> std::result::Result<Vec<UnitInfo>, HelperError> {
        match self.call(Operation::List).await? {
            Reply::Units { units } => Ok(units),
            other => Err(unexpected("list", &other)),
        }
    }

    pub async fn unit_status(&self, unit: &str) -> std::result::Result<UnitInfo, HelperError> {
        let operation = Operation::UnitStatus {
            unit: unit.to_owned(),
        };
        match self.call(operation).await? {
            // An answer about another unit is not an answer.
            Reply::Unit { unit: info } if info.unit == unit => Ok(info),
            other => Err(unexpected("unit_status", &other)),
        }
    }

    /// Runs an operation whose reply is a path: `PrepareSpace`, which a
    /// move of the space makes wait ("busy").
    pub async fn path(&self, operation: Operation) -> std::result::Result<PathBuf, HelperError> {
        let name = operation.name();
        match self.call_busy(operation).await? {
            Reply::Path { path } => Ok(path),
            other => Err(unexpected(name, &other)),
        }
    }

    /// `RemoveSpace`, which a move of the space, or a unit of it that is
    /// stopping, makes wait ("busy").
    pub async fn remove_space(&self, space: SpaceId) -> std::result::Result<(), HelperError> {
        match self
            .call_busy(Operation::RemoveSpace { space_id: space })
            .await?
        {
            Reply::Done => Ok(()),
            other => Err(unexpected("remove_space", &other)),
        }
    }

    /// Has the helper attempt every forbidden action in probe units and
    /// returns what happened. This starts and stops several units, so it
    /// is given more time than other requests.
    pub async fn probe(&self) -> std::result::Result<Vec<ProbeCheck>, HelperError> {
        let limit = self.timeout.max(Duration::from_secs(120));
        match self.call_within(Operation::Probe {}, limit).await? {
            Reply::Probes { checks } => Ok(checks),
            other => Err(unexpected("probe", &other)),
        }
    }

    /// Has the helper make the trial "root is root" on the data directory
    /// (stage 5, C68), in a directory of its own that `scratch` names: 1
    /// to 32 lower-case letters and digits. `Ok` when every step of the
    /// trial was done. A helper of an earlier release does not know the
    /// request ([`HelperError::OlderHelper`]): the Hub and the helper
    /// are upgraded together.
    pub async fn probe_shared(&self, scratch: &str) -> std::result::Result<(), HelperError> {
        let operation = Operation::ProbeShared {
            scratch: scratch.to_owned(),
        };
        match self.call(operation).await? {
            Reply::Done => Ok(()),
            other => Err(unexpected("probe_shared", &other)),
        }
    }

    /// Asks what is known about a run.
    pub async fn run_status(
        &self,
        run_id: RunId,
        instance_id: &InstanceId,
    ) -> std::result::Result<RunStatus, HelperError> {
        let operation = Operation::RunStatus {
            run_id,
            instance_id: instance_id.clone(),
        };
        match self.call(operation).await? {
            Reply::Run { status } => Ok(status),
            other => Err(unexpected("run_status", &other)),
        }
    }

    /// Finishes a run. The helper waits for the unit to be gone and walks
    /// the output tree twice, so the answer is given more time.
    pub async fn finish_run(
        &self,
        run_id: RunId,
        instance_id: &InstanceId,
        keep_output: bool,
    ) -> std::result::Result<RunFinished, HelperError> {
        let operation = Operation::FinishRun {
            run_id,
            instance_id: instance_id.clone(),
            keep_output,
        };
        let limit = self.timeout + Duration::from_secs(120);
        match self.call_within(operation, limit).await? {
            Reply::RunFinished { finished } => Ok(finished),
            other => Err(unexpected("finish_run", &other)),
        }
    }

    /// Whether the space's data directory has no entry (protocol 4).
    pub async fn space_data_empty(
        &self,
        space_id: SpaceId,
    ) -> std::result::Result<bool, HelperError> {
        let operation = Operation::SpaceDataEmpty { space_id };
        match self.call_within(operation, MOVE_TIMEOUT).await? {
            Reply::Empty { empty } => Ok(empty),
            other => Err(unexpected("space_data_empty", &other)),
        }
    }

    /// Has the helper hand the space's data to the Hub's user (protocol
    /// 4): `HandOverSpace` or `TakeSpace`, each answered with a path. A
    /// walk of the whole tree, so it is given [`MOVE_TIMEOUT`].
    pub async fn move_space(
        &self,
        operation: Operation,
    ) -> std::result::Result<PathBuf, HelperError> {
        debug_assert!(matches!(
            operation,
            Operation::HandOverSpace { .. } | Operation::TakeSpace { .. }
        ));
        let name = operation.name();
        match self.call_within(operation, MOVE_TIMEOUT).await? {
            Reply::Path { path } => Ok(path),
            other => Err(unexpected(name, &other)),
        }
    }

    /// Makes a volume: its group, and the project of a hard quota.
    pub async fn create_volume(
        &self,
        volume_id: VolumeId,
        quota_bytes: u64,
        hard: bool,
    ) -> std::result::Result<(u32, Option<u32>), HelperError> {
        let operation = Operation::VolumeCreate {
            volume_id,
            quota_bytes,
            hard,
        };
        match self.call_within(operation, VOLUME_TIMEOUT).await? {
            Reply::Volume { gid, project_id } => Ok((gid, project_id)),
            other => Err(unexpected("volume_create", &other)),
        }
    }

    /// Sets the hard quota of a volume that has one.
    pub async fn resize_volume(
        &self,
        volume_id: VolumeId,
        quota_bytes: u64,
    ) -> std::result::Result<(), HelperError> {
        let operation = Operation::VolumeResize {
            volume_id,
            quota_bytes,
        };
        match self.call_within(operation, VOLUME_TIMEOUT).await? {
            Reply::Done => Ok(()),
            other => Err(unexpected("volume_resize", &other)),
        }
    }

    /// Sets the hard quota of a volume that the `podman` entry `backend`
    /// made, the first or another one.
    pub async fn volume_quota(
        &self,
        backend: &str,
        volume_id: VolumeId,
        quota_bytes: u64,
    ) -> std::result::Result<(), HelperError> {
        let operation = Operation::VolumeQuota {
            backend: backend.to_owned(),
            volume_id,
            quota_bytes,
        };
        match self.call_within(operation, VOLUME_TIMEOUT).await? {
            Reply::Done => Ok(()),
            other => Err(unexpected("volume_quota", &other)),
        }
    }

    /// Measures a volume.
    pub async fn measure_volume(
        &self,
        volume_id: VolumeId,
    ) -> std::result::Result<VolumeUse, HelperError> {
        let operation = Operation::VolumeMeasure { volume_id };
        match self.call_within(operation, VOLUME_WALK_TIMEOUT).await? {
            Reply::VolumeSize {
                bytes,
                files,
                unshared,
                unshared_paths,
            } => Ok(VolumeUse {
                bytes,
                files,
                unshared,
                unshared_paths,
            }),
            other => Err(unexpected("volume_measure", &other)),
        }
    }

    /// Removes a volume, and says whether there was one.
    pub async fn remove_volume(
        &self,
        volume_id: VolumeId,
    ) -> std::result::Result<bool, HelperError> {
        let operation = Operation::VolumeRemove { volume_id };
        match self.call_within(operation, VOLUME_WALK_TIMEOUT).await? {
            Reply::Removed { removed } => Ok(removed),
            other => Err(unexpected("volume_remove", &other)),
        }
    }

    /// Runs an operation whose reply is only that it was done.
    pub async fn perform(&self, operation: Operation) -> std::result::Result<(), HelperError> {
        self.done(operation).await
    }
}

fn unexpected(name: &str, reply: &Reply) -> HelperError {
    let kind = match reply {
        Reply::Done => "done",
        Reply::Units { .. } => "a list of units",
        Reply::Unit { .. } => "a unit",
        Reply::Path { .. } => "a path",
        Reply::Probes { .. } => "the results of a probe",
        Reply::Run { .. } => "the status of a run",
        Reply::RunFinished { .. } => "the end of a run",
        Reply::Empty { .. } => "whether a directory is empty",
        Reply::Volume { .. } => "a volume's group",
        Reply::VolumeSize { .. } => "the size of a volume",
        Reply::Removed { .. } => "whether a volume was removed",
        Reply::Target { .. } => "whether a directory was moved",
    };
    HelperError::Protocol(format!("`{name}` was answered with {kind}"))
}

#[cfg(test)]
pub(crate) mod fake_helper {
    //! A helper for tests: a real Unix socket that speaks the protocol and
    //! answers from a function.

    use super::super::protocol::{
        Outcome, Request, Response, decode_body, decode_len, encode_frame,
    };
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixListener;

    pub type Answer = Arc<dyn Fn(&Request) -> Outcome + Send + Sync>;

    pub struct FakeHelper {
        pub socket: PathBuf,
        pub requests: Arc<Mutex<Vec<Request>>>,
        _dir: tempfile::TempDir,
    }

    impl FakeHelper {
        pub fn start(answer: Answer) -> Self {
            Self::speaking(answer, u32::MAX)
        }

        /// A helper of the release that speaks protocol versions up to
        /// `newest`: a request of a later version is answered in
        /// `newest`, as a helper does that cannot read it.
        pub fn speaking(answer: Answer, newest: u32) -> Self {
            let dir = tempfile::Builder::new()
                .prefix("osh")
                .tempdir_in("/tmp")
                .unwrap();
            let socket = dir.path().join("helper.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let seen = Arc::clone(&requests);
            tokio::spawn(async move {
                loop {
                    let Ok((mut conn, _)) = listener.accept().await else {
                        return;
                    };
                    let (answer, seen) = (Arc::clone(&answer), Arc::clone(&seen));
                    tokio::spawn(async move {
                        let mut prefix = [0u8; 4];
                        if conn.read_exact(&mut prefix).await.is_err() {
                            return;
                        }
                        let mut body = vec![0u8; decode_len(prefix).unwrap()];
                        conn.read_exact(&mut body).await.unwrap();
                        let request: Request = decode_body(&body).unwrap();
                        let outcome = answer(&request);
                        let response = Response {
                            version: request.version.min(newest),
                            id: request.id,
                            outcome,
                        };
                        seen.lock().unwrap().push(request);
                        let _ = conn.write_all(&encode_frame(&response).unwrap()).await;
                    });
                }
            });
            Self {
                socket,
                requests,
                _dir: dir,
            }
        }

        pub fn operations(&self) -> Vec<&'static str> {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .map(|r| r.operation.name())
                .collect()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake_helper::FakeHelper;
    use super::*;
    use crate::systemd::protocol::UnitState;
    use std::sync::Arc;
    use tokio::net::UnixListener;

    const UNIT: &str = "openseat-i-abcdefghijkl.service";

    fn info(unit: &str) -> UnitInfo {
        UnitInfo {
            unit: unit.to_owned(),
            state: UnitState::Active,
            exit_code: None,
            signal: None,
            oom_killed: false,
        }
    }

    #[tokio::test]
    async fn requests_are_sent_versioned_and_answers_are_returned() {
        let helper = FakeHelper::start(Arc::new(|request| match &request.operation {
            Operation::List => Outcome::Ok {
                reply: Reply::Units {
                    units: vec![info(UNIT)],
                },
            },
            Operation::UnitStatus { unit } => Outcome::Ok {
                reply: Reply::Unit { unit: info(unit) },
            },
            _ => Outcome::Ok { reply: Reply::Done },
        }));
        let client = HelperClient::new(&helper.socket);
        assert_eq!(client.list().await.unwrap(), vec![info(UNIT)]);
        assert_eq!(
            client.unit_status(UNIT).await.unwrap().state,
            UnitState::Active
        );
        client.stop(UNIT, Duration::from_secs(3)).await.unwrap();
        let requests = helper.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 3);
        assert!(requests.iter().all(|r| r.version == r.operation.version()));
        let ids: Vec<u64> = requests.iter().map(|r| r.id).collect();
        assert_eq!(ids, [1, 2, 3], "every request has its own id");
        assert_eq!(
            requests[2].operation,
            Operation::Stop {
                unit: UNIT.into(),
                grace_ms: 3000
            }
        );
    }

    /// A stop is given the grace, the helper's whole wait for systemd and
    /// the time of any other request besides: the helper's wait always
    /// runs out first, with room left for what it does after it, on the
    /// path of an instance as on that of a run.
    #[test]
    fn a_stop_is_given_more_than_the_helpers_wait() {
        let client = HelperClient::new("/nonexistent");
        let prefix = Prefix::default();
        let run = prefix.run_unit(&InstanceId::new());
        for (unit, wait) in [(UNIT, 13), (run.as_str(), 55)] {
            assert_eq!(stop_wait(&prefix, unit), Duration::from_secs(wait));
            for grace in [Duration::ZERO, Duration::from_secs(10)] {
                let limit = client.stop_limit(unit, grace);
                assert_eq!(
                    limit,
                    grace + stop_wait(&prefix, unit) + Duration::from_secs(30)
                );
            }
        }
    }

    /// C156(2): the client of a prefix connects to that prefix's socket,
    /// and its run units get the run's wait.
    #[test]
    fn a_client_of_a_prefix_has_its_socket_and_its_run_units() {
        let default = HelperClient::default();
        assert_eq!(default.socket, Path::new(HELPER_SOCKET));
        let prefix = Prefix::new(Some("t")).unwrap();
        let client = HelperClient::for_prefix(&prefix);
        assert_eq!(
            client.socket,
            Path::new("/run/openseat-ns-t-helper/helper.sock")
        );
        let run = prefix.run_unit(&InstanceId::new());
        assert_eq!(
            client.stop_limit(&run, Duration::ZERO),
            stop_wait(&prefix, &run) + Duration::from_secs(30)
        );
        assert_eq!(stop_wait(&prefix, &run), Duration::from_secs(55));
    }

    #[tokio::test]
    async fn a_refusal_carries_the_helpers_code_and_message() {
        let helper = FakeHelper::start(Arc::new(|_| Outcome::Error {
            code: HelperErrorCode::NotFound,
            message: "no such unit".into(),
        }));
        let client = HelperClient::new(&helper.socket);
        let err = client.unit_status(UNIT).await.unwrap_err();
        assert!(err.is_not_found());
        assert!(err.to_string().contains("no such unit"));
        let as_error: Error = err.into();
        assert_eq!(as_error.code, ErrorCode::InstanceLost);
    }

    #[tokio::test]
    async fn an_answer_of_the_wrong_kind_or_about_another_unit_is_not_believed() {
        let helper = FakeHelper::start(Arc::new(|request| match &request.operation {
            Operation::UnitStatus { .. } => Outcome::Ok {
                reply: Reply::Unit {
                    unit: info("openseat-i-zzzzzzzzzzzz.service"),
                },
            },
            _ => Outcome::Ok {
                reply: Reply::Path { path: "/x".into() },
            },
        }));
        let client = HelperClient::new(&helper.socket);
        assert!(matches!(
            client.unit_status(UNIT).await,
            Err(HelperError::Protocol(_))
        ));
        assert!(matches!(client.list().await, Err(HelperError::Protocol(_))));
        assert!(matches!(
            client.stop(UNIT, Duration::ZERO).await,
            Err(HelperError::Protocol(_))
        ));
    }

    #[tokio::test]
    async fn a_missing_helper_is_an_operator_error_that_says_what_to_check() {
        let dir = tempfile::tempdir().unwrap();
        let client = HelperClient::new(dir.path().join("none.sock"));
        let err = client.list().await.unwrap_err();
        assert!(matches!(err, HelperError::Unavailable(_)));
        let as_error: Error = err.into();
        assert_eq!(as_error.code, ErrorCode::IsolationProtectionMissing);
        assert!(as_error.message.contains("openseat-helper.service"));
    }

    /// A socket that answers every connection with fixed bytes.
    fn raw_helper(dir: &std::path::Path, answer: Vec<u8>) -> PathBuf {
        let socket = dir.join("raw.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut conn, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = [0u8; 4096];
                let _ = conn.read(&mut buf).await;
                let _ = conn.write_all(&answer).await;
            }
        });
        socket
    }

    #[tokio::test]
    async fn hostile_answers_are_errors_not_panics() {
        let dir = tempfile::tempdir().unwrap();
        let response = |version: u32, id: u64| {
            encode_frame(&Response {
                version,
                id,
                outcome: Outcome::Ok { reply: Reply::Done },
            })
            .unwrap()
        };
        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("garbage", b"\x00\x00\x00\x05hello".to_vec()),
            ("an enormous length", vec![0xff, 0xff, 0xff, 0xff]),
            ("a zero length", vec![0, 0, 0, 0]),
            ("another version", response(PROTOCOL_VERSION + 1, 1)),
            ("another request's id", response(PROTOCOL_VERSION, 99)),
        ];
        for (n, (what, bytes)) in cases.into_iter().enumerate() {
            let sub = dir.path().join(n.to_string());
            std::fs::create_dir(&sub).unwrap();
            let client = HelperClient::new(raw_helper(&sub, bytes));
            let err = client.perform(Operation::List).await.unwrap_err();
            assert!(matches!(err, HelperError::Protocol(_)), "{what}: {err}");
        }
        // An answer that stops in the middle.
        let sub = dir.path().join("cut");
        std::fs::create_dir(&sub).unwrap();
        let client = HelperClient::new(raw_helper(&sub, vec![0, 0, 0, 50, b'{']));
        let err = client.list().await.unwrap_err();
        assert!(matches!(err, HelperError::Unavailable(_)), "{err}");
    }

    /// The helper refuses a caller that is not the Hub's user before it
    /// reads the request, in its own version (the newest) with id 0. For
    /// a request of an earlier version that was reported as "it speaks
    /// protocol version 6, the Hub speaks 6".
    #[tokio::test]
    async fn a_refusal_before_the_request_is_read_is_reported_as_the_refusal() {
        let dir = tempfile::tempdir().unwrap();
        let refusal = encode_frame(&Response {
            version: PROTOCOL_VERSION,
            id: 0,
            outcome: Outcome::Error {
                code: HelperErrorCode::Refused,
                message: "user id 0 may not use the helper".to_owned(),
            },
        })
        .unwrap();
        let client = HelperClient::new(raw_helper(dir.path(), refusal));
        // `List` is a request of an earlier version than the newest.
        assert!(Operation::List.version() < PROTOCOL_VERSION);
        let err = client.perform(Operation::List).await.unwrap_err();
        assert!(
            matches!(
                err,
                HelperError::Refused {
                    code: HelperErrorCode::Refused,
                    ..
                }
            ),
            "{err}"
        );
        let text = err.to_string();
        assert!(text.contains("user id 0 may not use the helper"), "{text}");
        assert!(!text.contains("protocol version"), "{text}");
    }

    /// An answer of a newer version than the request, with a request's id,
    /// is still a protocol fault, and its text names both versions, not the
    /// Hub's own twice.
    #[tokio::test]
    async fn an_answer_of_another_version_names_both_versions() {
        let dir = tempfile::tempdir().unwrap();
        let answer = encode_frame(&Response {
            version: PROTOCOL_VERSION,
            id: 1,
            outcome: Outcome::Ok { reply: Reply::Done },
        })
        .unwrap();
        let client = HelperClient::new(raw_helper(dir.path(), answer));
        let err = client.perform(Operation::List).await.unwrap_err();
        let text = err.to_string();
        assert!(matches!(err, HelperError::Protocol(_)), "{text}");
        let asked = Operation::List.version();
        assert!(
            text.contains(&format!(
                "of protocol version {asked} and the answer is of version {PROTOCOL_VERSION}"
            )),
            "{text}"
        );
    }

    #[tokio::test]
    async fn a_helper_that_never_answers_times_out() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("silent.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((conn, _)) = listener.accept().await {
                held.push(conn);
            }
        });
        let client = HelperClient::new(socket).with_timeout(Duration::from_millis(100));
        let err = client.list().await.unwrap_err();
        assert!(
            matches!(&err, HelperError::Unavailable(why) if why.contains("no answer")),
            "{err}"
        );
    }

    #[tokio::test]
    async fn the_operations_of_a_move_are_sent_in_version_four_and_given_more_time() {
        assert_eq!(MOVE_TIMEOUT, Duration::from_secs(30 * 60));
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("slow.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let record = Arc::clone(&seen);
        tokio::spawn(async move {
            while let Ok((mut conn, _)) = listener.accept().await {
                let record = Arc::clone(&record);
                tokio::spawn(async move {
                    let mut prefix = [0u8; 4];
                    conn.read_exact(&mut prefix).await.unwrap();
                    let mut body = vec![0u8; decode_len(prefix).unwrap()];
                    conn.read_exact(&mut body).await.unwrap();
                    let request: Request = decode_body(&body).unwrap();
                    // Slower than the client's ordinary limit.
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    let reply = match &request.operation {
                        Operation::SpaceDataEmpty { .. } => Reply::Empty { empty: false },
                        _ => Reply::Path {
                            path: "/var/lib/openseat/moving/x".into(),
                        },
                    };
                    let response = Response {
                        version: request.version,
                        id: request.id,
                        outcome: Outcome::Ok { reply },
                    };
                    record.lock().unwrap().push(request);
                    let _ = conn.write_all(&encode_frame(&response).unwrap()).await;
                });
            }
        });
        let client = HelperClient::new(&socket).with_timeout(Duration::from_millis(100));
        let space = SpaceId::new();
        assert!(!client.space_data_empty(space).await.unwrap());
        for operation in [
            Operation::HandOverSpace { space_id: space },
            Operation::TakeSpace { space_id: space },
        ] {
            client.move_space(operation).await.unwrap();
        }
        // Any other request still has the ordinary limit.
        assert!(matches!(
            client.list().await,
            Err(HelperError::Unavailable(_))
        ));
        let versions: Vec<u32> = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.operation.is_move())
            .map(|r| r.version)
            .collect();
        assert_eq!(versions, [4, 4, 4]);
        // An answer of the wrong kind is not believed.
        let helper = FakeHelper::start(Arc::new(|_| Outcome::Ok { reply: Reply::Done }));
        let client = HelperClient::new(&helper.socket);
        assert!(matches!(
            client.space_data_empty(space).await,
            Err(HelperError::Protocol(_))
        ));
        assert!(matches!(
            client
                .move_space(Operation::TakeSpace { space_id: space })
                .await,
            Err(HelperError::Protocol(_))
        ));
    }

    /// The trial as root on the data directory is a request of version 5.
    /// A helper of an earlier release answers in its own version, and
    /// the Hub says that the helper is older (stage 5, piece 5.2b1).
    #[tokio::test]
    async fn the_trial_on_the_data_directory_is_sent_in_version_five() {
        let current = FakeHelper::start(Arc::new(|_| Outcome::Ok { reply: Reply::Done }));
        let client = HelperClient::new(&current.socket);
        client.probe_shared("ab12").await.unwrap();
        let sent = current.requests.lock().unwrap().clone();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].version, 5);
        assert_eq!(
            sent[0].operation,
            Operation::ProbeShared {
                scratch: "ab12".into()
            }
        );
        // A trial that failed is the helper's refusal, with its words.
        let failing = FakeHelper::start(Arc::new(|_| Outcome::Error {
            code: HelperErrorCode::Refused,
            message: "could not give a directory to a space's user".into(),
        }));
        match HelperClient::new(&failing.socket)
            .probe_shared("ab12")
            .await
        {
            Err(HelperError::Refused { message, .. }) => {
                assert!(message.contains("space's user"), "{message}");
            }
            other => panic!("{other:?}"),
        }
        let older = FakeHelper::speaking(
            Arc::new(|_| Outcome::Error {
                code: HelperErrorCode::Invalid,
                message: "not a valid message".into(),
            }),
            4,
        );
        let answer = HelperClient::new(&older.socket).probe_shared("ab12").await;
        assert!(
            matches!(answer, Err(HelperError::OlderHelper(_))),
            "{answer:?}"
        );
    }

    /// `prepare_space` and `remove_space` go in version 4, where the
    /// helper can say "busy"; a helper that speaks only an earlier version
    /// is asked again in the oldest one that has them (C121 (5)).
    #[tokio::test]
    async fn the_requests_a_move_makes_wait_are_sent_in_version_four() {
        let answer: fake_helper::Answer = Arc::new(|request| match &request.operation {
            Operation::PrepareSpace { space_id } => Outcome::Ok {
                reply: Reply::Path {
                    path: format!("/var/lib/openseat/spaces/{space_id}/data").into(),
                },
            },
            _ => Outcome::Ok { reply: Reply::Done },
        });
        let space = SpaceId::new();
        let current = FakeHelper::start(Arc::clone(&answer));
        let client = HelperClient::new(&current.socket);
        client
            .path(Operation::PrepareSpace { space_id: space })
            .await
            .unwrap();
        client.remove_space(space).await.unwrap();
        let versions: Vec<u32> = current
            .requests
            .lock()
            .unwrap()
            .iter()
            .map(|r| r.version)
            .collect();
        assert_eq!(versions, [MOVE_PROTOCOL_VERSION, MOVE_PROTOCOL_VERSION]);
        // A helper of an earlier release answers in its own version; one
        // that says so with its code, too.
        for older in [
            FakeHelper::speaking(
                Arc::new(|_| Outcome::Error {
                    code: HelperErrorCode::Invalid,
                    message: "not a valid message".into(),
                }),
                2,
            ),
            FakeHelper::start(Arc::new(|request: &Request| {
                if request.version > 2 {
                    Outcome::Error {
                        code: HelperErrorCode::UnsupportedVersion,
                        message: "no".into(),
                    }
                } else {
                    Outcome::Ok { reply: Reply::Done }
                }
            })),
        ] {
            let client = HelperClient::new(&older.socket);
            let answer = client.remove_space(space).await;
            let versions: Vec<u32> = older
                .requests
                .lock()
                .unwrap()
                .iter()
                .map(|r| r.version)
                .collect();
            assert_eq!(
                versions,
                [
                    MOVE_PROTOCOL_VERSION,
                    Operation::RemoveSpace { space_id: space }.version()
                ]
            );
            // The first answers every request with its refusal; the second
            // does what an earlier version asks.
            if versions.len() == 2 && answer.is_ok() {
                continue;
            }
            assert!(
                matches!(
                    answer,
                    Err(HelperError::Refused {
                        code: HelperErrorCode::Invalid,
                        ..
                    })
                ),
                "{answer:?}"
            );
        }
        // "Busy" is not asked again: it is the answer.
        let busy = FakeHelper::start(Arc::new(|_| Outcome::Error {
            code: HelperErrorCode::Busy,
            message: "held".into(),
        }));
        let err = HelperClient::new(&busy.socket)
            .remove_space(space)
            .await
            .unwrap_err();
        assert!(err.is_busy(), "{err}");
        assert_eq!(busy.requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn an_older_helper_is_told_apart_by_its_version_or_its_code() {
        let older = FakeHelper::speaking(
            Arc::new(|_| Outcome::Error {
                code: HelperErrorCode::Invalid,
                message: "the frame is not a valid message".into(),
            }),
            3,
        );
        let client = HelperClient::new(&older.socket);
        let err = client.space_data_empty(SpaceId::new()).await.unwrap_err();
        assert!(err.is_unsupported_version(), "{err}");
        let says = FakeHelper::start(Arc::new(|_| Outcome::Error {
            code: HelperErrorCode::UnsupportedVersion,
            message: "no".into(),
        }));
        let err = HelperClient::new(&says.socket)
            .space_data_empty(SpaceId::new())
            .await
            .unwrap_err();
        assert!(err.is_unsupported_version(), "{err}");
        let refused = FakeHelper::start(Arc::new(|_| Outcome::Error {
            code: HelperErrorCode::Refused,
            message: "no".into(),
        }));
        let err = HelperClient::new(&refused.socket)
            .space_data_empty(SpaceId::new())
            .await
            .unwrap_err();
        assert!(!err.is_unsupported_version(), "{err}");
        assert!(!err.is_busy(), "{err}");
        let busy = FakeHelper::start(Arc::new(|_| Outcome::Error {
            code: HelperErrorCode::Busy,
            message: "another request is moving this space's data".into(),
        }));
        let err = HelperClient::new(&busy.socket)
            .space_data_empty(SpaceId::new())
            .await
            .unwrap_err();
        assert!(err.is_busy(), "{err}");
        assert!(!err.is_unsupported_version(), "{err}");
    }

    #[tokio::test]
    async fn a_helper_that_reads_version_seven_is_asked_once() {
        let helper = FakeHelper::start(Arc::new(|_| Outcome::Ok { reply: Reply::Done }));
        let client = HelperClient::new(&helper.socket);
        assert!(client.can_build_rust().await.unwrap());
        assert!(client.can_build_rust().await.unwrap());
        assert_eq!(helper.requests.lock().unwrap().len(), 1);
        // An earlier helper is asked every time.
        let old = FakeHelper::speaking(Arc::new(|_| Outcome::Ok { reply: Reply::Done }), 6);
        let client = HelperClient::new(&old.socket);
        assert!(!client.can_build_rust().await.unwrap());
        assert!(!client.can_build_rust().await.unwrap());
        assert_eq!(old.requests.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_helper_that_reads_version_ten_is_asked_once() {
        let helper = FakeHelper::start(Arc::new(|_| Outcome::Ok { reply: Reply::Done }));
        let client = HelperClient::new(&helper.socket);
        assert!(client.can_build_elixir().await.unwrap());
        assert!(client.can_build_elixir().await.unwrap());
        let versions: Vec<u32> = {
            let requests = helper.requests.lock().unwrap();
            requests.iter().map(|r| r.version).collect()
        };
        assert_eq!(versions, [ELIXIR_PROTOCOL_VERSION]);
        // Forgotten once a helper of an earlier release answers.
        client.forget_newer_than(9);
        assert!(client.can_build_elixir().await.unwrap());
        assert_eq!(helper.requests.lock().unwrap().len(), 2);
        // A helper of version 9 builds Rust and not Elixir.
        let old = FakeHelper::speaking(Arc::new(|_| Outcome::Ok { reply: Reply::Done }), 9);
        let client = HelperClient::new(&old.socket);
        assert!(client.can_build_rust().await.unwrap());
        assert!(!client.can_build_elixir().await.unwrap());
        assert!(!client.can_build_elixir().await.unwrap());
    }

    #[tokio::test]
    async fn a_helper_that_reads_version_eight_is_asked_once() {
        let helper = FakeHelper::start(Arc::new(|_| Outcome::Ok { reply: Reply::Done }));
        let client = HelperClient::new(&helper.socket);
        assert!(client.can_pass_credentials().await.unwrap());
        assert!(client.can_pass_credentials().await.unwrap());
        assert_eq!(helper.requests.lock().unwrap().len(), 1);
        assert_eq!(
            helper.requests.lock().unwrap()[0].version,
            CREDENTIALS_PROTOCOL_VERSION
        );
        // A helper of version 7 reads Rust and not tokens.
        let old = FakeHelper::speaking(Arc::new(|_| Outcome::Ok { reply: Reply::Done }), 7);
        let client = HelperClient::new(&old.socket);
        assert!(client.can_build_rust().await.unwrap());
        assert!(!client.can_pass_credentials().await.unwrap());
        assert!(!client.can_pass_credentials().await.unwrap());
    }
}
