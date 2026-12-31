//! Foreign bundles (stage 3b): archives made for another program, held
//! until a deployment converts them into a bundle of this Hub.
//!
//! An upload is checked as it arrives with the rules of a bundle upload:
//! sizes, file count, no links leading outside and no special files. The
//! archive is kept as it came, at `<data-dir>/held/<space>/<id>.tar.gz`. A
//! space holds one per uploader: a person's new upload replaces their own,
//! except one that a deployment not yet over names, which is kept beside
//! it. A space holds at most [`MAX_HELD_PER_SPACE`]. A deployment's
//! `convert` phase unpacks it again, asks the converter of its format for
//! a description of the bundle to make, checks the description, assembles
//! the bundle and stores it like an upload. The held archive is deleted
//! once a deployment has used it and recorded the bundle it made, and by
//! the clean-up an hour after its upload unless a deployment still needs
//! it. Files that no row names, left by a crash, are swept at start and by
//! the clean-up.

use crate::bundle::{
    BundleLimits, ChunkReader, TEMP_PREFIX, UnpackedBundle, components, extract_foreign,
};
use crate::deploy_log::DeployLog;
use crate::util::{internal, io_error, remove_tree};
use crate::{Deployer, locked};
use openseat_exec::LogSink;
use openseat_exec::env::ResolveRequest;
use openseat_exec::set::Backends;
use openseat_store::model::{ForeignBundle, Millis, Space};
use openseat_store::repo::{Store, StoreError};
use openseat_types::api::LogStream;
use openseat_types::error::{BundleRejection, Error, ErrorCode, Result};
use openseat_types::foreign::{Conversion, ForeignConverter, Lock};
use openseat_types::id::{BuildId, BundleId, DeploymentId, ForeignBundleId, SpaceId, UserId};
use openseat_types::ports::BundleFacts;
use openseat_types::project::{self, ProjectFile, SpaceTable};
use openseat_types::requirements;
use openseat_types::shared::files as shared_files;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::hash::Hash;
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// How long a held archive is kept for a deployment: one hour.
pub const HELD_FOR_MS: Millis = 60 * 60 * 1000;

/// The most held archives a space holds at once, of all its uploaders.
pub const MAX_HELD_PER_SPACE: usize = 8;

/// How old a file under `held/` that no row names must be before the
/// clean-up's sweep deletes it: an upload names its file a moment after
/// writing it.
pub(crate) const UNNAMED_KEPT: Duration = Duration::from_secs(5 * 60);

/// How old an unfinished upload or conversion under `held/` must be, at
/// least, before the sweep deletes it.
const TEMP_KEPT: Duration = Duration::from_secs(60 * 60);

/// The most a converter may add, in bytes, all files together.
const MAX_ADDED_BYTES: usize = 16 * 1024 * 1024;

/// How many of something are under way, by key. Cheap to clone.
pub(crate) struct Counts<K>(Arc<Mutex<HashMap<K, usize>>>);

impl<K> Default for Counts<K> {
    fn default() -> Self {
        Self(Arc::default())
    }
}

impl<K: Hash + Eq + Copy> Counts<K> {
    /// Counts one more for `key` until the returned value is dropped.
    pub(crate) fn add(&self, key: K) -> Counted<K> {
        *locked(&self.0).entry(key).or_default() += 1;
        Counted {
            counts: Arc::clone(&self.0),
            key,
        }
    }

    pub(crate) fn contains(&self, key: &K) -> bool {
        locked(&self.0).contains_key(key)
    }

    pub(crate) fn keys(&self) -> Vec<K> {
        locked(&self.0).keys().copied().collect()
    }
}

/// One counted by [`Counts::add`], for as long as it lives.
pub(crate) struct Counted<K: Hash + Eq + Copy> {
    counts: Arc<Mutex<HashMap<K, usize>>>,
    key: K,
}

impl<K: Hash + Eq + Copy> Drop for Counted<K> {
    fn drop(&mut self) {
        let mut counts = locked(&self.counts);
        if let Some(n) = counts.get_mut(&self.key) {
            *n -= 1;
            if *n == 0 {
                counts.remove(&self.key);
            }
        }
    }
}

/// Removes a file, while the gate of `hub.lock` is open (C89).
fn remove_file(path: impl AsRef<Path>) -> io::Result<()> {
    openseat_types::shared::files::gate()?;
    fs::remove_file(path.as_ref())
}

/// A file removed when this value is dropped, unless it was renamed into
/// place first.
struct TempFile(Option<PathBuf>);

impl TempFile {
    fn keep_as(mut self, to: &Path) -> io::Result<()> {
        // The gate of `hub.lock` (C89): a file is put in its place only
        // while it is open.
        openseat_types::shared::files::gate()?;
        let from = self.0.take().unwrap_or_default();
        fs::rename(&from, to).inspect_err(|_| self.0 = Some(from))
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = remove_file(path);
        }
    }
}

/// A directory removed when this value is dropped.
struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = remove_tree(&self.0);
    }
}

/// Writes what is read to a file as well.
struct Tee<R> {
    inner: R,
    file: fs::File,
    size: u64,
}

impl<R: Read> Read for Tee<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.file.write_all(&buf[..n])?;
        self.size += n as u64;
        Ok(n)
    }
}

fn too_large(limit: u64) -> Error {
    Error::new(
        ErrorCode::DeployBundleRejected,
        format!(
            "the archive is larger than {limit} bytes, the most this server accepts. Leave \
             files out, or ask the operator to raise `limits.bundle_size`"
        ),
    )
    .with_detail(BundleRejection::TooLarge)
}

pub(crate) fn not_held(id: ForeignBundleId) -> Error {
    Error::new(
        ErrorCode::ForeignNotHeld,
        format!(
            "the space holds no foreign bundle `{id}` that you uploaded. A held archive is \
             deleted when a deployment used it, when your next upload to the space replaced \
             it, and an hour after its upload; upload it again"
        ),
    )
}

/// The name of the Python lockfile a resolution writes.
const PYLOCK: &str = "pylock.toml";

/// The largest `pylock.toml` reused from the active version.
const MAX_PYLOCK_BYTES: u64 = 4 * 1024 * 1024;

/// The most packages the log lists one by one after a resolution.
const MAX_LISTED: usize = 300;

/// The id of a deployment's resolution: the deployment's own, so that a
/// restart finds what a resolution left (`Deployer::recover`).
pub(crate) fn resolution_id(deployment: DeploymentId) -> BuildId {
    BuildId::from_uuid(deployment.as_uuid())
}

/// The first line of a `pylock.toml` the Hub resolved: the hash of what
/// it was resolved from (the package file's bytes and any requirements
/// the converter added) and the Python version asked for. Only a lockfile
/// that carries the line of the same input is used again; a hand-written
/// lockfile of an ordinary bundle never is.
pub fn resolution_mark(input: &str, python: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(input.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "# openseat: resolved from requirements sha256:{hex} for Python {}",
        python.escape_default()
    )
}

/// What a resolution reads: the package file, then the requirements the
/// converter added, under a comment that says why.
pub fn resolution_input(package_file: &str, add: &[String]) -> String {
    let mut input = package_file.to_owned();
    if add.is_empty() {
        return input;
    }
    if !input.is_empty() && !input.ends_with('\n') {
        input.push('\n');
    }
    input.push_str("# added by the Hub: the content type needs these and the bundle's format leaves them out\n");
    for line in add {
        input.push_str(line);
        input.push('\n');
    }
    input
}

/// Removes what a deployment's resolution left when the work that runs
/// it is dropped: the deployment was cancelled, its conversion timed out
/// or failed. The removal runs as a task of its own, since a drop cannot
/// wait; [`Deployer::recover`] removes what a stop of the Hub cut off.
struct DiscardOnDrop {
    backends: Option<Arc<Backends>>,
    space: SpaceId,
    id: BuildId,
}

impl DiscardOnDrop {
    fn new(backends: Arc<Backends>, space: SpaceId, id: BuildId) -> Self {
        Self {
            backends: Some(backends),
            space,
            id,
        }
    }

    /// Removes it now and waits for that.
    async fn discard_now(mut self) {
        if let Some(backends) = self.backends.take() {
            discard(backends, self.space, self.id).await;
        }
    }

    /// Nothing is left to remove.
    fn disarm(mut self) {
        self.backends = None;
    }
}

impl Drop for DiscardOnDrop {
    fn drop(&mut self) {
        let Some(backends) = self.backends.take() else {
            return;
        };
        let (space, id) = (self.space, self.id);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(discard(backends, space, id));
        }
    }
}

async fn discard(backends: Arc<Backends>, space: SpaceId, id: BuildId) {
    if let Err(e) = backends.discard_resolution(space, id).await {
        tracing::warn!(resolution = %id, "what a resolution left was not removed: {e}");
    }
}

/// A failed resolution as the publisher is told: `connect.resolve_failed`
/// with uv's message. Faults of the server keep their codes.
fn resolve_failed(error: Error) -> Error {
    match error.code {
        ErrorCode::RestoreTimeout
        | ErrorCode::RestoreRepositoryDenied
        | ErrorCode::RestoreRepositoryUnreachable
        | ErrorCode::RestorePackageBuildFailed
        | ErrorCode::RequestInvalid
        | ErrorCode::PlanLockfileMissing => {
            let mut failed = Error::new(
                ErrorCode::ConnectResolveFailed,
                format!(
                    "choosing package versions for the bundle failed: {}",
                    error.message
                ),
            );
            failed.detail = error.detail;
            failed
        }
        _ => error,
    }
}

/// How many packages a `pylock.toml` lists.
fn listed_count(lockfile: &str) -> usize {
    lockfile
        .parse::<toml::Table>()
        .ok()
        .and_then(|root| root.get("packages")?.as_array().map(Vec::len))
        .unwrap_or(0)
}

/// The packages a `pylock.toml` lists, one line each, for the log.
fn chosen(lockfile: &str) -> Vec<String> {
    let Ok(root) = lockfile.parse::<toml::Table>() else {
        return Vec::new();
    };
    let packages = root
        .get("packages")
        .and_then(toml::Value::as_array)
        .cloned()
        .unwrap_or_default();
    let text = |p: &toml::Value, key: &str| {
        p.get(key)
            .and_then(toml::Value::as_str)
            .unwrap_or("?")
            .chars()
            .take(100)
            .collect::<String>()
            .escape_default()
            .to_string()
    };
    let mut lines: Vec<String> = packages
        .iter()
        .take(MAX_LISTED)
        .map(|p| format!("  {} {}", text(p, "name"), text(p, "version")))
        .collect();
    if packages.len() > MAX_LISTED {
        lines.push(format!("  and {} more", packages.len() - MAX_LISTED));
    }
    lines
}

fn held_full(space: SpaceId) -> Error {
    Error::new(
        ErrorCode::DeployInProgress,
        format!(
            "space `{space}` holds {MAX_HELD_PER_SPACE} uploaded archives already, of other \
             people or waited for by deployments. Wait for those deployments to end, or for \
             the archives to expire an hour after their upload, and upload again"
        ),
    )
}

fn format_unknown(format: &str) -> Error {
    Error::new(
        ErrorCode::ForeignFormatUnknown,
        format!(
            "this Hub has no converter for the format `{}`",
            format.escape_default()
        ),
    )
}

fn temp_name(suffix: &str) -> String {
    format!("{TEMP_PREFIX}{}{suffix}", BundleId::new())
}

type Checked = JoinHandle<Result<(TempFile, u64)>>;

/// An upload of a foreign bundle in progress. Dropping it without
/// [`HeldUpload::finish`] discards what arrived.
pub struct HeldUpload<'a, S> {
    deployer: &'a Deployer<S>,
    space: SpaceId,
    tx: Option<mpsc::Sender<Vec<u8>>>,
    task: Option<Checked>,
    received: u64,
    failed: Option<Error>,
    /// The upload counts as in progress for the clean-up while this lives,
    /// and while its thread runs.
    _uploading: Counted<SpaceId>,
}

impl<S: Store + 'static> HeldUpload<'_, S> {
    async fn outcome(&mut self) -> Result<(TempFile, u64)> {
        self.tx = None;
        match self.task.take() {
            Some(task) => task
                .await
                .unwrap_or_else(|e| Err(internal(format!("checking the archive failed: {e}")))),
            None => Err(internal("the upload has ended already")),
        }
    }

    /// Takes the next bytes of the archive. An error is final.
    pub async fn write(&mut self, chunk: &[u8]) -> Result<()> {
        if let Some(error) = &self.failed {
            return Err(error.clone());
        }
        self.received = self.received.saturating_add(chunk.len() as u64);
        let limit = self.deployer.inner.config.bundle_limits.archive_bytes;
        let error = if self.received > limit {
            self.tx = None;
            too_large(limit)
        } else {
            let sent = match &self.tx {
                Some(tx) => tx.send(chunk.to_vec()).await.is_ok(),
                None => false,
            };
            if sent {
                return Ok(());
            }
            match self.outcome().await {
                Err(error) => error,
                Ok(_) => return Ok(()),
            }
        };
        self.failed = Some(error.clone());
        Err(error)
    }

    /// Ends the upload: the archive is held in place of the one the same
    /// person held in the space, which is deleted unless a deployment not
    /// yet over names it. `deploy.in_progress` when the space holds
    /// [`MAX_HELD_PER_SPACE`] archives that are not the uploader's to
    /// replace.
    pub async fn finish(mut self, format: &str, uploaded_by: UserId) -> Result<ForeignBundle> {
        if let Some(error) = self.failed.take() {
            return Err(error);
        }
        let (file, size) = self.outcome().await?;
        // The deployer's clock, which also judges the expiry.
        let now = self.deployer.now();
        let inner = &self.deployer.inner;
        let held = ForeignBundle {
            id: ForeignBundleId::new(),
            created_at: now,
            space_id: self.space,
            format: format.to_owned(),
            size: i64::try_from(size).unwrap_or(i64::MAX),
            uploaded_by,
            expires_at: now.saturating_add(HELD_FOR_MS),
        };
        let path = inner.layout.held(self.space, held.id);
        file.keep_as(&path)
            .map_err(|e| io_error("cannot put the archive in place", &e))?;
        let _holding = inner.holding.lock().await;
        let put = match self.deployer.needed_held().await {
            Ok(keep) => {
                inner
                    .store
                    .put_foreign_bundle(&held, &keep, MAX_HELD_PER_SPACE)
                    .await
            }
            Err(e) => Err(e),
        };
        match put {
            Ok(replaced) => {
                for old in replaced {
                    let _ = remove_file(inner.layout.held(old.space_id, old.id));
                }
                Ok(held)
            }
            Err(e) => {
                let _ = remove_file(&path);
                Err(match e {
                    StoreError::InProgress => held_full(self.space),
                    other => other.into(),
                })
            }
        }
    }
}

impl<S: Store + 'static> Deployer<S> {
    /// Adds the converter of a format, in place of one of the same format.
    pub fn add_converter(&self, converter: Arc<dyn ForeignConverter>) {
        let mut converters = locked(&self.inner.converters);
        converters.retain(|c| c.format() != converter.format());
        converters.push(converter);
    }

    /// Whether a converter takes this format.
    pub fn knows_format(&self, format: &str) -> bool {
        self.converter(format).is_some()
    }

    fn converter(&self, format: &str) -> Option<Arc<dyn ForeignConverter>> {
        locked(&self.inner.converters)
            .iter()
            .find(|c| c.format() == format)
            .cloned()
    }

    /// Begins the upload of a foreign bundle to a space. The archive is
    /// checked while it arrives, on a thread of its own. Must be called
    /// inside a tokio runtime.
    pub fn begin_held(&self, space: SpaceId) -> HeldUpload<'_, S> {
        self.begin_held_holding(space, ())
    }

    /// [`Deployer::begin_held`], and `guard` is dropped when the thread
    /// that checks the archive ends, which may be after the upload is
    /// dropped. The upload counts as in progress for the clean-up until
    /// then too, since the thread writes in the space's directory.
    pub fn begin_held_holding<G: Send + 'static>(
        &self,
        space: SpaceId,
        guard: G,
    ) -> HeldUpload<'_, S> {
        let (tx, rx) = mpsc::channel::<Vec<u8>>(16);
        let dir = self.inner.layout.held_dir(space);
        let limits = self.inner.config.bundle_limits;
        let writing = self.inner.held_uploads.add(space);
        let task = tokio::task::spawn_blocking(move || {
            let _guard = guard;
            let _writing = writing;
            // The gate of `hub.lock` (C89): an upload is written only
            // while it is open.
            openseat_types::shared::files::gate()
                .map_err(|e| io_error("an upload is not written", &e))?;
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&dir)
                .map_err(|e| {
                    io_error("cannot create the space's directory of held archives", &e)
                })?;
            let path = dir.join(temp_name(".tar.gz"));
            let file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
                .map_err(|e| io_error("cannot store the archive", &e))?;
            let kept = TempFile(Some(path));
            let mut tee = Tee {
                inner: ChunkReader::new(rx),
                file,
                size: 0,
            };
            let checked = TempDir(dir.join(temp_name("")));
            extract_foreign(&mut tee, &checked.0, &limits)?;
            // What follows the archive is kept too, as it came.
            io::copy(&mut tee, &mut io::sink())
                .map_err(|e| io_error("cannot store the archive", &e))?;
            tee.file
                .sync_all()
                .map_err(|e| io_error("cannot store the archive", &e))?;
            Ok((kept, tee.size))
        });
        HeldUpload {
            deployer: self,
            space,
            tx: Some(tx),
            task: Some(task),
            received: 0,
            failed: None,
            _uploading: self.inner.held_uploads.add(space),
        }
    }

    /// Holds an archive that is already in memory. For tests.
    pub async fn hold_archive(
        &self,
        space: SpaceId,
        format: &str,
        archive: &[u8],
        uploaded_by: UserId,
    ) -> Result<ForeignBundle> {
        if !self.knows_format(format) {
            return Err(format_unknown(format));
        }
        let mut upload = self.begin_held(space);
        for chunk in archive.chunks(64 * 1024) {
            upload.write(chunk).await?;
        }
        upload.finish(format, uploaded_by).await
    }

    /// The held archive a deployment by `user` may convert: the space's,
    /// uploaded by `user`, not expired, with its file in place.
    pub async fn held_for(
        &self,
        space: SpaceId,
        id: ForeignBundleId,
        user: UserId,
    ) -> Result<ForeignBundle> {
        let held = self
            .inner
            .store
            .foreign_bundle(id)
            .await?
            .filter(|h| h.space_id == space && h.uploaded_by == user)
            .filter(|h| h.expires_at > self.now())
            .filter(|h| self.inner.layout.held(space, h.id).is_file());
        held.ok_or_else(|| not_held(id))
    }

    /// Whether a deployment waiting for its space's lock keeps this held
    /// archive.
    pub fn held_claimed(&self, id: ForeignBundleId) -> bool {
        self.inner.claimed.contains(&id)
    }

    /// [`Deployer::held_for`], and the archive is kept for the deployment
    /// while the returned value lives: neither the clean-up nor another
    /// upload deletes it. The caller keeps it until the deployment's row,
    /// which names the archive, is stored.
    pub(crate) async fn claim_held(
        &self,
        space: SpaceId,
        id: ForeignBundleId,
        user: UserId,
    ) -> Result<Counted<ForeignBundleId>> {
        let _holding = self.inner.holding.lock().await;
        self.held_for(space, id, user).await?;
        Ok(self.inner.claimed.add(id))
    }

    /// The held archives that must stay: those a deployment not yet over
    /// names, and those a deployment waiting for its space's lock claimed.
    /// Read under `holding`.
    pub(crate) async fn needed_held(
        &self,
    ) -> std::result::Result<Vec<ForeignBundleId>, StoreError> {
        let mut needed: HashSet<ForeignBundleId> = self
            .inner
            .store
            .list_unfinished_deployments()
            .await?
            .into_iter()
            .filter_map(|d| d.foreign_bundle_id)
            .collect();
        needed.extend(self.inner.claimed.keys());
        Ok(needed.into_iter().collect())
    }

    /// Deletes a held archive: its row, then its file.
    pub(crate) async fn drop_held(&self, held: &ForeignBundle) {
        let _holding = self.inner.holding.lock().await;
        self.drop_held_holding(held).await;
    }

    /// [`Deployer::drop_held`], with `holding` held by the caller. Returns
    /// whether the archive is gone.
    /// One of a space this release does not run is left to the newer one.
    async fn drop_held_holding(&self, held: &ForeignBundle) -> bool {
        match self.left_to_newer(held.space_id).await {
            Ok(false) => {}
            Ok(true) => return false,
            Err(e) => {
                tracing::warn!(space = %held.space_id, "a held archive was not deleted: {e}");
                return false;
            }
        }
        if let Err(e) = self.inner.store.delete_foreign_bundle(held.id).await {
            tracing::warn!(space = %held.space_id, "a held archive was not deleted: {e}");
            return false;
        }
        let _ = remove_file(self.inner.layout.held(held.space_id, held.id));
        true
    }

    /// Deletes the held archives whose time is over, except those a
    /// deployment still needs; that deployment deletes it when done with
    /// it. Returns how many.
    pub(crate) async fn expire_held(&self, now: Millis) -> Result<usize> {
        let _holding = self.inner.holding.lock().await;
        let needed = self.needed_held().await?;
        let mut gone = 0;
        for held in self.inner.store.list_foreign_bundles().await? {
            if held.expires_at <= now
                && !needed.contains(&held.id)
                && self.drop_held_holding(&held).await
            {
                gone += 1;
            }
        }
        Ok(gone)
    }

    /// Deletes what a crash left under `held/`: archives that no row
    /// names, once older than `unnamed_age` (an upload names its file a
    /// moment after writing it), and unfinished uploads and conversions an
    /// hour old, or older than a conversion may last. Returns how many.
    pub(crate) async fn sweep_held(&self, unnamed_age: Duration) -> Result<u64> {
        let _holding = self.inner.holding.lock().await;
        let temp_age = temp_age(&self.inner.config.timeouts);
        let named: HashSet<(String, String)> = self
            .inner
            .store
            .list_foreign_bundles()
            .await?
            .into_iter()
            .map(|h| (h.space_id.to_string(), format!("{}.tar.gz", h.id)))
            .collect();
        let Some(root) = self
            .inner
            .layout
            .held_dir(SpaceId::new())
            .parent()
            .map(Path::to_path_buf)
        else {
            return Ok(0);
        };
        // The directory of a space this release does not run is not looked
        // at, and that of one that cannot be read waits for a later pass.
        let mut elsewhere = HashSet::new();
        let Ok(spaces) = shared_files::names(&root).await else {
            return Ok(0);
        };
        for (name, _) in spaces {
            if let Some(name) = name.to_str()
                && let Ok(space) = name.parse()
                && self.passes_over(space).await
            {
                elsewhere.insert(name.to_owned());
            }
        }
        tokio::task::spawn_blocking(move || {
            sweep(
                &root,
                &named,
                &elsewhere,
                SystemTime::now(),
                unnamed_age,
                temp_age,
            )
        })
        .await
        .map_err(|e| internal(format!("the sweep of held archives failed: {e}")))
    }

    /// The `convert` phase: the held archive becomes a bundle of the
    /// space, which is returned with the archive. The caller records the
    /// bundle on the deployment, then deletes the archive with
    /// [`Deployer::drop_held`], so that a restart at any moment leaves
    /// either the archive or a deployment that names the bundle.
    ///
    /// A description that asks for a Python lockfile gets the active
    /// version's `pylock.toml` when it fits, else a resolution in a build
    /// sandbox named by the deployment's id ([`resolution_id`]).
    pub(crate) async fn convert(
        &self,
        space: &Space,
        id: ForeignBundleId,
        deployment: DeploymentId,
        user: UserId,
        log: &DeployLog,
    ) -> Result<(BundleId, ForeignBundle)> {
        let inner = &self.inner;
        let held = inner
            .store
            .foreign_bundle(id)
            .await?
            .filter(|h| h.space_id == space.id)
            .ok_or_else(|| not_held(id))?;
        let converter = self
            .converter(&held.format)
            .ok_or_else(|| format_unknown(&held.format))?;
        log.hub(&format!("converting the held `{}` archive", held.format));
        let archive = inner.layout.held(space.id, held.id);
        let work = TempDir(inner.layout.held_dir(space.id).join(temp_name("")));
        let limits = inner.config.bundle_limits;
        let registry = inner.registry.clone();
        let (described, work) = tokio::task::spawn_blocking(move || {
            let described = describe(&archive, &work.0, &limits, &*converter, |t| {
                registry.get(t).is_some()
            });
            (described, work)
        })
        .await
        .map_err(|e| internal(format!("the conversion failed: {e}")))?;
        let mut described = described?;
        if let Lock::ReusePythonOrResolve {
            package_file,
            python,
            add_requirements,
        } = described.conversion.lock.clone()
        {
            let lockfile = self
                .python_lock(
                    space,
                    &described,
                    &package_file,
                    &python,
                    &add_requirements,
                    deployment,
                    user,
                    log,
                )
                .await?;
            described
                .conversion
                .add_files
                .push((PYLOCK.to_owned(), lockfile.into_bytes()));
            described.conversion.lock = Lock::Generated;
        }
        let name = space.name.to_string();
        let (assembled, work) = tokio::task::spawn_blocking(move || {
            let assembled = write_bundle(&work.0, &described, &name);
            (assembled, work)
        })
        .await
        .map_err(|e| internal(format!("the conversion failed: {e}")))?;
        let (path, notes) = assembled?;
        for note in notes {
            log.hub(&note);
        }
        let stored = self.store_file(space.id, path).await;
        drop(work);
        let stored = stored?;
        log.hub(&format!(
            "the converted bundle is stored as `{}`",
            stored.bundle.id
        ));
        Ok((stored.bundle.id, held))
    }

    /// The `pylock.toml` of a converted Python bundle: the active
    /// version's when the package file's bytes and the Python version are
    /// those it was made from, else one resolved now. The package file is
    /// checked here before anything reads it: requirement lines and
    /// comments only. `add` are requirements the converter adds, which
    /// are resolved with the package file and must pass the same check.
    #[allow(clippy::too_many_arguments)]
    async fn python_lock(
        &self,
        space: &Space,
        described: &Described,
        package_file: &str,
        python: &str,
        add: &[String],
        deployment: DeploymentId,
        user: UserId,
        log: &DeployLog,
    ) -> Result<String> {
        let package_file = checked_path(package_file)?;
        let unsupported =
            |message: String| Error::new(ErrorCode::ConnectRequirementsUnsupported, message);
        let bytes = described
            .facts
            .read(&package_file, requirements::MAX_FILE_BYTES)
            .ok_or_else(|| {
                unsupported(format!(
                    "the bundle's package file `{}` is missing, or larger than 256 KiB",
                    package_file.escape_default()
                ))
            })?;
        let text = String::from_utf8(bytes)
            .map_err(|_| unsupported(format!("`{package_file}` is not UTF-8 text")))?;
        if let Err((number, line, why)) = requirements::check(&text) {
            let shown: String = line.chars().take(100).collect();
            return Err(unsupported(format!(
                "{package_file} line {number} {why}: `{}`. Only requirement lines such as \
                 `fastapi==0.115.0`, and comments, are accepted; the package index is the \
                 server's",
                shown.escape_default()
            ))
            .with_detail(serde_json::json!({ "line": number })));
        }

        for line in add {
            if line.contains('\n') || requirements::check(line).is_err() || line.trim().is_empty() {
                return Err(internal(format!(
                    "the converter adds `{}`, which is not a requirement line",
                    line.escape_default()
                )));
            }
        }
        let input = resolution_input(&text, add);
        let mark = resolution_mark(&input, python);

        if let Some(lockfile) = self
            .active_python_lock(space, &package_file, text.as_bytes(), python, &mark)
            .await
        {
            log.hub(&format!(
                "the bundle carries no lockfile; {package_file} and Python {python} are those \
                 the active version's {PYLOCK} was chosen for, so it is used again. Change \
                 {package_file}, by a comment if nothing else, to have versions chosen anew"
            ));
            return Ok(lockfile);
        }

        let today = openseat_types::api::Timestamp::from_millis(self.now()).to_string();
        log.hub(&format!(
            "the bundle carries no lockfile: package versions for {package_file} are chosen \
             today ({}) for Python {python}, in the sandbox of a build",
            today.get(..10).unwrap_or(&today)
        ));
        if !add.is_empty() {
            log.hub(&format!(
                "{} added, unpinned, to the packages of {package_file} for this choice; the \
                 bundle's {package_file} is kept as it is",
                add.join(", ")
            ));
        }
        let sink = {
            let log = log.clone();
            LogSink::new(move |line| log.line(LogStream::Stdout, line))
        };
        let id = resolution_id(deployment);
        let request = ResolveRequest {
            id,
            requirements: input,
            python: python.to_owned(),
        };
        // Whatever ends this work, nothing of the resolution stays: a
        // cancelled or timed-out deployment drops it mid-way.
        // The resolution runs in a build sandbox of the space's backend,
        // which is chosen and checked as a deployment's plan does, and
        // recorded first (C54), as its restore does. A foreign bundle names
        // no backend: the space's, or the default for a new space.
        let backend = self.choose_backend_named(space, None, user).await?;
        self.inner.backends.choose_for(space.id, &backend).await?;
        let guard = DiscardOnDrop::new(self.inner.backends.clone(), space.id, id);
        let resolved = self.inner.backends.resolve(space.id, request, sink).await;
        let resolved = match resolved {
            Ok(resolved) => {
                guard.disarm();
                resolved
            }
            Err(e) => {
                guard.discard_now().await;
                return Err(resolve_failed(e));
            }
        };
        let packages = chosen(&resolved.lockfile);
        log.hub(&format!(
            "{} package versions chosen today for Python {python}, with the server's \
             interpreter {} ({}):",
            listed_count(&resolved.lockfile),
            resolved.interpreter.path.display(),
            resolved.interpreter.version
        ));
        for line in packages {
            log.hub(&line);
        }
        Ok(format!("{mark}\n{}", resolved.lockfile))
    }

    /// The active version's `pylock.toml`, if the version was made from a
    /// package file of these bytes for this Python version: the bundle
    /// holds the same package file, and its lockfile is one the Hub
    /// resolved from the same input, which its first line, `mark`, says
    /// ([`resolution_mark`]).
    async fn active_python_lock(
        &self,
        space: &Space,
        package_file: &str,
        package_bytes: &[u8],
        python: &str,
        mark: &str,
    ) -> Option<String> {
        let version_id = space.active_version_id?;
        let version = self.inner.store.version(version_id).await.ok()??;
        let dir = self.inner.layout.bundle(space.id, version.bundle_id);
        let (package_file, package_bytes, python, mark) = (
            package_file.to_owned(),
            package_bytes.to_vec(),
            python.to_owned(),
            mark.to_owned(),
        );
        tokio::task::spawn_blocking(move || {
            let bundle = UnpackedBundle::open(&dir).ok()?;
            if bundle.read(&package_file, requirements::MAX_FILE_BYTES)? != package_bytes {
                return None;
            }
            let project = bundle.read(project::FILE_NAME, 1024 * 1024)?;
            let project = ProjectFile::parse(std::str::from_utf8(&project).ok()?).ok()?;
            if project.runtime.get("python").map(String::as_str) != Some(python.as_str()) {
                return None;
            }
            let lockfile = String::from_utf8(bundle.read(PYLOCK, MAX_PYLOCK_BYTES)?).ok()?;
            (lockfile.lines().next() == Some(mark.as_str())).then_some(lockfile)
        })
        .await
        .ok()?
    }

    /// Stores an archive on disk as an upload of the space.
    async fn store_file(&self, space: SpaceId, path: PathBuf) -> Result<crate::StoredBundle> {
        let (tx, mut rx) = mpsc::channel::<io::Result<Vec<u8>>>(4);
        let reader = tokio::task::spawn_blocking(move || {
            let mut file = match fs::File::open(&path) {
                Ok(file) => file,
                Err(e) => {
                    let _ = tx.blocking_send(Err(e));
                    return;
                }
            };
            loop {
                let mut buf = vec![0u8; 64 * 1024];
                match file.read(&mut buf) {
                    Ok(0) => return,
                    Ok(n) => {
                        buf.truncate(n);
                        if tx.blocking_send(Ok(buf)).is_err() {
                            return;
                        }
                    }
                    Err(e) => {
                        let _ = tx.blocking_send(Err(e));
                        return;
                    }
                }
            }
        });
        let mut upload = self.inner.bundles.begin(space);
        let mut failed = None;
        while let Some(chunk) = rx.recv().await {
            match chunk {
                Ok(chunk) => {
                    if let Err(e) = upload.write(&chunk).await {
                        failed = Some(e);
                        break;
                    }
                }
                Err(e) => {
                    failed = Some(io_error("cannot read the converted bundle", &e));
                    break;
                }
            }
        }
        drop(rx);
        let _ = reader.await;
        if let Some(error) = failed {
            return Err(error);
        }
        upload.finish(self.now()).await
    }
}

/// How old an unfinished conversion is before nothing can still work on it:
/// one has the time of a plan and of a restore.
fn temp_age(timeouts: &crate::config::StepTimeouts) -> Duration {
    TEMP_KEPT.max(timeouts.plan + timeouts.restore + UNNAMED_KEPT)
}

/// The work of [`Deployer::sweep_held`] under `root`. Blocking.
fn sweep(
    root: &Path,
    named: &HashSet<(String, String)>,
    elsewhere: &HashSet<String>,
    now: SystemTime,
    unnamed_age: Duration,
    temp_age: Duration,
) -> u64 {
    let older_than = |meta: &fs::Metadata, age: Duration| {
        meta.modified()
            .ok()
            .and_then(|at| now.duration_since(at).ok())
            .is_some_and(|passed| passed > age)
    };
    let Ok(spaces) = fs::read_dir(root) else {
        return 0;
    };
    let mut removed = 0;
    for space in spaces.flatten() {
        let space_name = space.file_name().to_string_lossy().into_owned();
        if elsewhere.contains(&space_name) {
            continue;
        }
        let Ok(entries) = fs::read_dir(space.path()) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Ok(meta) = fs::symlink_metadata(entry.path()) else {
                continue;
            };
            let gone = if name.starts_with(TEMP_PREFIX) {
                older_than(&meta, temp_age) && remove_tree(&entry.path()).is_ok()
            } else {
                meta.is_file()
                    && !named.contains(&(space_name.clone(), name))
                    && (unnamed_age.is_zero() || older_than(&meta, unnamed_age))
                    && remove_file(entry.path()).is_ok()
            };
            if gone {
                removed += 1;
            }
        }
    }
    removed
}

/// The refusal of a path a converter named that cannot be in a bundle.
/// Such a path comes from the archive's own description of its files.
fn unusable_path(path: &str, detail: Option<serde_json::Value>) -> Error {
    let error = Error::new(
        ErrorCode::DeployBundleRejected,
        format!(
            "the archive's list of files (for Connect, `files` in manifest.json) names `{}`, \
             which cannot be in a bundle: name only files inside the content's directory, \
             without `..` or a leading `/`, and publish again",
            path.escape_default()
        ),
    );
    match detail {
        Some(detail) => error.with_detail(detail),
        None => error.with_detail(BundleRejection::PathTraversal),
    }
}

/// A path a converter named: relative, without `..`, written as the
/// bundle writes it.
fn checked_path(path: &str) -> Result<String> {
    let parts = components(path.as_bytes()).map_err(|e| unusable_path(path, e.detail))?;
    let joined = parts.join("/");
    if joined.is_empty() {
        return Err(unusable_path(path, None));
    }
    Ok(joined)
}

/// The project file of a converted bundle. A converter does not know the
/// space; the file it adds is given the space's name, and without one the
/// Hub writes it from the description.
fn project_text(name: &str, conversion: &Conversion) -> Result<String> {
    let added = conversion
        .add_files
        .iter()
        .find(|(path, _)| path == project::FILE_NAME);
    let mut file = match added {
        Some((_, bytes)) => {
            let text = String::from_utf8(bytes.clone()).map_err(|_| {
                Error::new(
                    ErrorCode::PlanInvalidProjectFile,
                    "the converted project file is not UTF-8",
                )
            })?;
            // A converted bundle names no backend (C28): the space's is
            // kept, or a new space gets the default.
            let mut file = ProjectFile::parse(&text)?;
            file.backend = Default::default();
            file
        }
        None => {
            let mut runtime = conversion.type_settings.clone();
            if let Some((language, version)) = &conversion.interpreter {
                runtime.insert(language.clone(), version.clone());
            }
            ProjectFile {
                schema_version: project::SCHEMA_VERSION,
                space: SpaceTable {
                    name: name.parse().map_err(|_| internal("the space's name"))?,
                    content_type: conversion.content_type.clone(),
                    title: None,
                },
                runtime,
                capacity: Default::default(),
                session: Default::default(),
                launch: Default::default(),
                resources: Default::default(),
                retention: Default::default(),
                job: Default::default(),
                compat: Default::default(),
                access: Default::default(),
                params: Default::default(),
                variants: Default::default(),
                backend: Default::default(),
            }
        }
    };
    file.space.name = name.parse().map_err(|_| internal("the space's name"))?;
    let text = file.to_toml();
    // What is written must be what a deployment reads.
    ProjectFile::parse(&text)?;
    Ok(text)
}

/// The archive unpacked and described: what [`write_bundle`] needs.
pub(crate) struct Described {
    conversion: Conversion,
    facts: UnpackedBundle,
    source: PathBuf,
}

/// Unpacks the archive under `work` and describes it with the converter.
/// The content type must be one this server has. Blocking.
fn describe(
    archive: &Path,
    work: &Path,
    limits: &BundleLimits,
    converter: &dyn ForeignConverter,
    type_exists: impl Fn(&str) -> bool,
) -> Result<Described> {
    fs::DirBuilder::new()
        .mode(0o700)
        .create(work)
        .map_err(|e| io_error("cannot create the directory of the conversion", &e))?;
    let source = work.join("source");
    let file = fs::File::open(archive).map_err(|e| io_error("cannot read the held archive", &e))?;
    extract_foreign(file, &source, limits)?;
    let facts = UnpackedBundle::open(&source)?;
    let read = |path: &str, max: u64| facts.read(path, max);
    let conversion = converter
        .describe(facts.files(), &read)
        .map_err(|refusal| {
            let error = Error::new(refusal.code, refusal.message);
            match refusal.detail {
                Some(detail) => error.with_detail(detail),
                None => error,
            }
        })?;
    if !type_exists(&conversion.content_type) {
        return Err(Error::new(
            ErrorCode::PlanUnknownType,
            format!(
                "the archive converts to the content type `{}`, which this server does not have",
                conversion.content_type.escape_default()
            ),
        ));
    }
    Ok(Described {
        conversion,
        facts,
        source,
    })
}

/// Unpacks the archive under `work`, describes it with the converter,
/// checks the description and writes the new bundle as a `tar.gz` under
/// `work`. Returns its path and the converter's notes. Blocking. A
/// description that still needs a Python lockfile is refused: the
/// deployment gets one first ([`Deployer::convert`]).
#[cfg(test)]
fn assemble(
    archive: &Path,
    work: &Path,
    limits: &BundleLimits,
    name: &str,
    converter: &dyn ForeignConverter,
    type_exists: impl Fn(&str) -> bool,
) -> Result<(PathBuf, Vec<String>)> {
    let described = describe(archive, work, limits, converter, type_exists)?;
    write_bundle(work, &described, name)
}

/// Checks the description and writes the new bundle as a `tar.gz` under
/// `work`. Returns its path and the notes for the log. Blocking.
fn write_bundle(work: &Path, described: &Described, name: &str) -> Result<(PathBuf, Vec<String>)> {
    let Described {
        conversion,
        facts,
        source,
    } = described;
    if let Lock::ReusePythonOrResolve { .. } = &conversion.lock {
        return Err(Error::new(
            ErrorCode::ConnectResolveFailed,
            "the archive has no lockfile, and none was chosen for it",
        ));
    }

    // The files: those added, then those kept that no added one replaces.
    // A generated file wins over a file of the same name in the archive.
    let mut added: BTreeMap<String, &[u8]> = BTreeMap::new();
    let mut added_bytes = 0usize;
    for (path, bytes) in &conversion.add_files {
        let path = checked_path(path)?;
        added_bytes = added_bytes.saturating_add(bytes.len());
        added.insert(path, bytes);
    }
    if added_bytes > MAX_ADDED_BYTES {
        return Err(internal("the converter added more than 16 MiB of files"));
    }
    let project = project_text(name, conversion)?;
    added.insert(project::FILE_NAME.to_owned(), project.as_bytes());
    let mut notes = conversion.notes.clone();
    for path in added.keys() {
        if facts.files().iter().any(|f| &f.path == path) {
            notes.push(format!(
                "the archive's `{}` was replaced by a generated one",
                path.escape_default()
            ));
        }
    }
    let mut kept = BTreeMap::new();
    for path in &conversion.keep_files {
        let path = checked_path(path)?;
        if added.contains_key(&path) {
            continue;
        }
        let Some(entry) = facts.files().iter().find(|f| f.path == path) else {
            // Links are not kept in a converted bundle (nor anything else
            // that is no plain file); naming one refuses the archive.
            let is_link =
                fs::symlink_metadata(source.join(&path)).is_ok_and(|m| m.file_type().is_symlink());
            if is_link {
                return Err(Error::new(
                    ErrorCode::DeployBundleRejected,
                    format!(
                        "the archive's `{}` is a link, and a converted bundle keeps no links. \
                         Put the file itself in its place and publish again",
                        path.escape_default()
                    ),
                ));
            }
            return Err(internal(format!(
                "the converter kept `{}`, which is not a file of the archive",
                path.escape_default()
            )));
        };
        kept.insert(path, entry.mode);
    }
    if let Lock::InBundle(path) = &conversion.lock {
        let path = checked_path(path)?;
        if !kept.contains_key(&path) && !added.contains_key(&path) {
            return Err(Error::new(
                ErrorCode::ConnectLockfileMissing,
                format!(
                    "the lockfile `{}` is not in the converted bundle",
                    path.escape_default()
                ),
            ));
        }
    }

    let out = work.join("bundle.tar.gz");
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&out)
        .map_err(|e| io_error("cannot write the converted bundle", &e))?;
    let gz = flate2::write::GzEncoder::new(file, flate2::Compression::default());
    let mut tar = tar::Builder::new(gz);
    let broken = |e: io::Error| io_error("cannot write the converted bundle", &e);
    let header = |size: u64, mode: u32| {
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(size);
        header.set_mode(mode);
        header.set_mtime(0);
        header
    };
    for (path, mode) in &kept {
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(source.join(path))
            .map_err(broken)?;
        let size = file.metadata().map_err(broken)?.len();
        let mode = if mode & 0o100 != 0 { 0o755 } else { 0o644 };
        let mut header = header(size, mode);
        tar.append_data(&mut header, path, file).map_err(broken)?;
    }
    for (path, bytes) in &added {
        let mut header = header(bytes.len() as u64, 0o644);
        tar.append_data(&mut header, path, *bytes).map_err(broken)?;
    }
    let gz = tar.into_inner().map_err(broken)?;
    gz.finish().map_err(broken)?.sync_all().map_err(broken)?;
    Ok((out, notes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use openseat_types::foreign::Refusal;
    use openseat_types::ports::FileEntry;

    struct Fixed(Conversion);

    impl ForeignConverter for Fixed {
        fn format(&self) -> &str {
            "fixed"
        }

        fn describe(
            &self,
            _files: &[FileEntry],
            _read: openseat_types::foreign::ReadFile<'_>,
        ) -> std::result::Result<Conversion, Refusal> {
            Ok(self.0.clone())
        }
    }

    fn conversion() -> Conversion {
        Conversion {
            content_type: "script-bash".into(),
            type_settings: BTreeMap::from([("entrypoint".into(), "run.sh".into())]),
            interpreter: None,
            add_files: vec![("renv.lock".into(), b"generated".to_vec())],
            keep_files: vec!["./run.sh".into(), "renv.lock".into(), "data/x.csv".into()],
            lock: Lock::None,
            notes: vec!["one note".into()],
        }
    }

    fn archive(dir: &Path) -> PathBuf {
        let bytes = crate::bundle::testing::Tar::new()
            .dir("./")
            .file_mode("./run.sh", 0o755, b"echo hi\n")
            .file("./renv.lock", b"from the archive")
            .file("./openseat.toml", b"not even toml")
            .dir("./data")
            .file("./data/x.csv", b"1,2\n")
            .gz();
        let path = dir.join("held.tar.gz");
        fs::write(&path, bytes).unwrap();
        path
    }

    fn limits() -> BundleLimits {
        BundleLimits {
            archive_bytes: 1 << 20,
            expanded_bytes: 1 << 22,
            files: 100,
        }
    }

    fn unpack(out: &Path, into: &Path) -> BTreeMap<String, Vec<u8>> {
        crate::bundle::extract(fs::File::open(out).unwrap(), into, &limits()).unwrap();
        let facts = UnpackedBundle::open(into).unwrap();
        facts
            .files()
            .iter()
            .map(|f| (f.path.clone(), facts.read(&f.path, 1 << 20).unwrap()))
            .collect()
    }

    #[test]
    fn a_conversion_that_may_still_run_is_not_swept() {
        let mut timeouts = crate::config::StepTimeouts::default();
        assert_eq!(temp_age(&timeouts), TEMP_KEPT);
        timeouts.restore = Duration::from_secs(3 * 60 * 60);
        assert!(temp_age(&timeouts) > timeouts.plan + timeouts.restore);
    }

    #[test]
    fn a_conversion_is_assembled_with_the_hubs_project_file() {
        let dir = tempfile::tempdir().unwrap();
        let held = archive(dir.path());
        let (out, notes) = assemble(
            &held,
            &dir.path().join("work"),
            &limits(),
            "sales",
            &Fixed(conversion()),
            |_| true,
        )
        .unwrap();
        assert_eq!(
            notes,
            [
                "one note",
                "the archive's `openseat.toml` was replaced by a generated one",
                "the archive's `renv.lock` was replaced by a generated one",
            ]
        );
        let files = unpack(&out, &dir.path().join("check"));
        let names: Vec<&str> = files.keys().map(String::as_str).collect();
        assert_eq!(
            names,
            ["data/x.csv", "openseat.toml", "renv.lock", "run.sh"]
        );
        // A generated file wins over the archive's.
        assert_eq!(files["renv.lock"], b"generated");
        let project =
            ProjectFile::parse(std::str::from_utf8(&files["openseat.toml"]).unwrap()).unwrap();
        assert_eq!(project.space.name.as_str(), "sales");
        assert_eq!(project.space.content_type, "script-bash");
        assert_eq!(project.runtime["entrypoint"], "run.sh");
        let mode = UnpackedBundle::open(&dir.path().join("check"))
            .unwrap()
            .files()
            .iter()
            .find(|f| f.path == "run.sh")
            .unwrap()
            .mode;
        assert_ne!(mode & 0o100, 0, "the mode is kept");
    }

    #[test]
    fn keeping_a_link_refuses_the_archive() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = crate::bundle::testing::Tar::new()
            .file_mode("run.sh", 0o755, b"echo hi\n")
            .file("data.csv", b"1,2\n")
            .link("latest.csv", "data.csv")
            .gz();
        let held = dir.path().join("held.tar.gz");
        fs::write(&held, bytes).unwrap();
        let mut keeps_link = conversion();
        keeps_link.add_files = Vec::new();
        keeps_link.keep_files = vec!["run.sh".into(), "latest.csv".into()];
        let error = assemble(
            &held,
            &dir.path().join("work"),
            &limits(),
            "sales",
            &Fixed(keeps_link),
            |_| true,
        )
        .unwrap_err();
        assert_eq!(error.code, ErrorCode::DeployBundleRejected, "{error:?}");
        assert!(error.message.contains("latest.csv"), "{error:?}");
    }

    #[test]
    fn a_description_that_reaches_outside_or_needs_a_resolution_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let held = archive(dir.path());
        let mut n = 0;
        let mut refused = |conversion: Conversion| {
            n += 1;
            assemble(
                &held,
                &dir.path().join(format!("work-{n}")),
                &limits(),
                "sales",
                &Fixed(conversion),
                |t| t == "script-bash",
            )
            .unwrap_err()
        };
        let mut outside = conversion();
        outside.keep_files = vec!["../etc/passwd".into()];
        let error = refused(outside);
        assert_eq!(error.code, ErrorCode::DeployBundleRejected, "{error:?}");
        assert!(error.message.contains(".."));
        let mut empty = conversion();
        empty.add_files = vec![("./".into(), b"x".to_vec())];
        assert_eq!(refused(empty).code, ErrorCode::DeployBundleRejected);
        let mut absent = conversion();
        absent.keep_files = vec!["nowhere.txt".into()];
        assert!(refused(absent).message.contains("nowhere.txt"));
        let mut resolve = conversion();
        resolve.lock = Lock::ReusePythonOrResolve {
            add_requirements: Vec::new(),
            package_file: "requirements.txt".into(),
            python: "3.12".into(),
        };
        assert_eq!(refused(resolve).code, ErrorCode::ConnectResolveFailed);
        let mut unknown = conversion();
        unknown.content_type = "nope".into();
        assert_eq!(refused(unknown).code, ErrorCode::PlanUnknownType);
        let mut no_lock = conversion();
        no_lock.lock = Lock::InBundle("uv.lock".into());
        assert_eq!(refused(no_lock).code, ErrorCode::ConnectLockfileMissing);
    }
}
