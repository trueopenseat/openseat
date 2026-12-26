//! Bundles: receiving an uploaded `tar.gz`, unpacking it safely, its
//! content hash, and what a content type may read of it.
//!
//! An archive comes from a publisher and is treated as hostile. It is
//! unpacked into a new directory that only the Hub writes to, and every
//! entry is checked against what has been unpacked so far before anything
//! is created: an entry never goes through a link, never replaces what an
//! earlier entry made, and never names a place outside the directory.
//! Nothing of the archive is run.

use crate::util::{internal, io_error, remove_tree};
use flate2::read::GzDecoder;
use openseat_store::model::{Bundle, Millis};
use openseat_store::repo::{DeploymentRepo, SpaceRepo, StoreError};
use openseat_types::error::{BundleRejection, Error, ErrorCode, Result};
use openseat_types::id::{BundleId, SpaceId};
use openseat_types::paths::Layout;
use openseat_types::ports::{BundleFacts, FileEntry};
use openseat_types::project;
use openseat_types::shared::files as shared_files;
use sha2::{Digest, Sha256};
use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// The longest name of one file or directory.
const MAX_COMPONENT: usize = 255;
/// The longest path, and the longest target of a link.
const MAX_PATH: usize = 1024;
/// The deepest nesting of directories.
const MAX_DEPTH: usize = 64;
/// How many links a link's target may lead through.
const MAX_LINK_HOPS: usize = 40;
/// The prefix of a directory an upload is unpacked into before it is
/// renamed into place. `recover` removes what a crash left.
pub const TEMP_PREFIX: &str = ".tmp-";

/// What an upload may be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BundleLimits {
    /// The largest archive, in bytes as uploaded: `limits.bundle_size`.
    pub archive_bytes: u64,
    /// The most bytes an archive may unpack to, headers included.
    pub expanded_bytes: u64,
    /// The most files, links and directories: `limits.bundle_files`.
    pub files: u64,
}

/// An unpacked archive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unpacked {
    /// The bundle's identity: SHA-256 of its canonical file list, in
    /// lower-case hexadecimal.
    pub content_hash: String,
    /// The bytes of its files together.
    pub size: u64,
    /// Its files and links.
    pub file_count: u64,
}

fn rejected(detail: BundleRejection, message: impl Into<String>) -> Error {
    Error::new(ErrorCode::DeployBundleRejected, message).with_detail(detail)
}

/// A rejection that none of the five details names: the archive cannot be
/// read, or it lacks the project file.
fn unusable(message: impl Into<String>) -> Error {
    Error::new(ErrorCode::DeployBundleRejected, message)
}

fn bad_path(path: &str, why: &str) -> Error {
    rejected(
        BundleRejection::PathTraversal,
        format!(
            "the archive entry `{}` {why}. Make the archive again with `openseat deploy`",
            path.escape_default()
        ),
    )
}

/// One thing in the unpacked tree.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Node {
    Dir,
    File {
        mode: u32,
        sha256: String,
        size: u64,
    },
    Link {
        target: String,
    },
}

/// Counts what passes through a reader and stops at a limit.
struct Limited<R> {
    inner: R,
    seen: u64,
    limit: u64,
    hit: Rc<Cell<Option<&'static str>>>,
    what: &'static str,
}

impl<R: Read> Read for Limited<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.seen = self.seen.saturating_add(n as u64);
        if self.seen > self.limit {
            self.hit.set(Some(self.what));
            return Err(io::Error::other("the archive is over a size limit"));
        }
        Ok(n)
    }
}

/// The parts of an entry's path, checked. `./` and doubled slashes are
/// dropped; everything that could name a place outside the bundle is an
/// error.
pub(crate) fn components(raw: &[u8]) -> Result<Vec<String>> {
    let shown = String::from_utf8_lossy(raw).into_owned();
    let Ok(text) = std::str::from_utf8(raw) else {
        return Err(bad_path(&shown, "has a name that is not UTF-8"));
    };
    if text.len() > MAX_PATH {
        return Err(bad_path(
            &shown.chars().take(80).collect::<String>(),
            "has a path longer than 1024 bytes",
        ));
    }
    if text.starts_with('/') {
        return Err(bad_path(text, "has an absolute path"));
    }
    let mut parts = Vec::new();
    for part in text.split('/') {
        match part {
            "" | "." => {}
            ".." => return Err(bad_path(text, "has a `..` in its path")),
            _ => {
                if part.len() > MAX_COMPONENT {
                    return Err(bad_path(
                        &shown.chars().take(80).collect::<String>(),
                        "has a name longer than 255 bytes",
                    ));
                }
                if part.chars().any(char::is_control) {
                    return Err(bad_path(text, "has a control character in its name"));
                }
                parts.push(part.to_owned());
            }
        }
    }
    if parts.len() > MAX_DEPTH {
        return Err(bad_path(text, "is nested more than 64 directories deep"));
    }
    Ok(parts)
}

/// The tree being unpacked: what exists on disk under `root`, as this
/// process made it.
struct Tree<'a> {
    root: &'a Path,
    nodes: BTreeMap<String, Node>,
    limits: &'a BundleLimits,
}

impl Tree<'_> {
    fn count_one(&self) -> Result<()> {
        if self.nodes.len() as u64 >= self.limits.files {
            return Err(rejected(
                BundleRejection::TooManyFiles,
                format!(
                    "the archive has more than {} files and directories, the most this server \
                     accepts. Leave files out with `.openseatignore`",
                    self.limits.files
                ),
            ));
        }
        Ok(())
    }

    fn disk(&self, path: &str) -> PathBuf {
        self.root.join(path)
    }

    /// Makes sure every directory above `parts` exists and is a directory
    /// this process made. Returns the entry's own path.
    fn parents(&mut self, parts: &[String]) -> Result<String> {
        let mut path = String::new();
        for part in &parts[..parts.len() - 1] {
            if !path.is_empty() {
                path.push('/');
            }
            path.push_str(part);
            match self.nodes.get(&path) {
                Some(Node::Dir) => {}
                Some(_) => {
                    return Err(bad_path(
                        &parts.join("/"),
                        "lies below something that is not a directory",
                    ));
                }
                None => self.make_dir(&path)?,
            }
        }
        if !path.is_empty() {
            path.push('/');
        }
        path.push_str(&parts[parts.len() - 1]);
        // What is on disk must be what this process made: the directory
        // above is a real directory, never a link.
        let above = self.disk(&path);
        let above = above.parent().unwrap_or(self.root);
        match fs::symlink_metadata(above) {
            Ok(meta) if meta.is_dir() => Ok(path),
            _ => Err(bad_path(
                &path,
                "lies below something that is not a directory",
            )),
        }
    }

    fn make_dir(&mut self, path: &str) -> Result<()> {
        self.count_one()?;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(self.disk(path))
            .map_err(|e| io_error("cannot create a directory of the bundle", &e))?;
        self.nodes.insert(path.to_owned(), Node::Dir);
        Ok(())
    }

    fn taken(&self, path: &str) -> Result<()> {
        if self.nodes.contains_key(path) {
            return Err(bad_path(
                path,
                "appears twice, or replaces an earlier entry of another kind",
            ));
        }
        Ok(())
    }

    /// Where a link's target leads, following the links of the tree. An
    /// error if it leads outside, or through too many links.
    fn check_link(&self, link: &str, target: &str) -> Result<()> {
        let outside = || {
            rejected(
                BundleRejection::OutsideLink,
                format!(
                    "the link `{}` points to `{}`, which is outside the bundle. Remove the \
                     link, or copy what it points to into the project",
                    link.escape_default(),
                    target.escape_default()
                ),
            )
        };
        // The directory the link is in, then its target, part by part.
        let mut at: Vec<String> = link.split('/').map(str::to_owned).collect();
        at.pop();
        let mut todo: Vec<String> = target.split('/').rev().map(str::to_owned).collect();
        let mut hops = 0;
        while let Some(part) = todo.pop() {
            match part.as_str() {
                "" | "." => continue,
                ".." => {
                    if at.pop().is_none() {
                        return Err(outside());
                    }
                    continue;
                }
                _ => {}
            }
            at.push(part);
            if let Some(Node::Link { target }) = self.nodes.get(&at.join("/")) {
                hops += 1;
                if hops > MAX_LINK_HOPS || target.starts_with('/') {
                    return Err(outside());
                }
                at.pop();
                todo.extend(target.split('/').rev().map(str::to_owned));
            }
        }
        Ok(())
    }
}

/// The mode an unpacked file gets: readable by all, executable if its
/// owner could execute it, writable by nobody.
fn file_mode(header_mode: u32) -> u32 {
    if header_mode & 0o100 != 0 {
        0o555
    } else {
        0o444
    }
}

/// Unpacks a `tar.gz` archive into `dest`, which must not exist. Blocking.
///
/// On success the tree under `dest` holds only directories, regular files
/// and links that stay inside it, and nothing in it is writable. On
/// failure `dest` may hold part of the archive; the caller removes it.
pub fn extract<R: Read>(archive: R, dest: &Path, limits: &BundleLimits) -> Result<Unpacked> {
    extract_tree(archive, dest, limits, true)
}

/// [`extract`] for an archive in another program's format (stage 3b): the
/// same checks, without the need for a project file at its root.
pub fn extract_foreign<R: Read>(
    archive: R,
    dest: &Path,
    limits: &BundleLimits,
) -> Result<Unpacked> {
    extract_tree(archive, dest, limits, false)
}

fn extract_tree<R: Read>(
    archive: R,
    dest: &Path,
    limits: &BundleLimits,
    needs_project: bool,
) -> Result<Unpacked> {
    let hit = Rc::new(Cell::new(None));
    let raw = Limited {
        inner: archive,
        seen: 0,
        limit: limits.archive_bytes,
        hit: Rc::clone(&hit),
        what: "archive",
    };
    let decoded = Limited {
        inner: GzDecoder::new(raw),
        seen: 0,
        limit: limits.expanded_bytes,
        hit: Rc::clone(&hit),
        what: "expanded",
    };
    // An error of the reader is a size limit if one was hit, and otherwise
    // an archive that cannot be read.
    let read_error = |e: io::Error| match hit.get() {
        Some("archive") => rejected(
            BundleRejection::TooLarge,
            format!(
                "the archive is larger than {} bytes, the most this server accepts. Leave \
                 files out with `.openseatignore`, or ask the operator to raise \
                 `limits.bundle_size`",
                limits.archive_bytes
            ),
        ),
        Some(_) => rejected(
            BundleRejection::TooLarge,
            format!(
                "the archive unpacks to more than {} bytes, the most this server accepts. \
                 Leave files out with `.openseatignore`",
                limits.expanded_bytes
            ),
        ),
        None => unusable(format!(
            "the upload is not a `tar.gz` archive that can be read ({e}). Upload it again \
             with `openseat deploy`"
        )),
    };

    fs::DirBuilder::new()
        .mode(0o700)
        .create(dest)
        .map_err(|e| io_error("cannot create the directory for the bundle", &e))?;
    let mut tree = Tree {
        root: dest,
        nodes: BTreeMap::new(),
        limits,
    };
    let mut reader = tar::Archive::new(decoded);
    let entries = reader.entries().map_err(&read_error)?;
    for entry in entries {
        let mut entry = entry.map_err(&read_error)?;
        let kind = entry.header().entry_type();
        if kind == tar::EntryType::XGlobalHeader {
            continue;
        }
        let parts = components(&entry.path_bytes())?;
        let shown = parts.join("/");
        let header_mode = entry.header().mode().map_err(&read_error)?;
        if kind.is_dir() {
            if parts.is_empty() {
                continue;
            }
            let path = tree.parents(&parts)?;
            match tree.nodes.get(&path) {
                Some(Node::Dir) => {}
                Some(_) => tree.taken(&path)?,
                None => tree.make_dir(&path)?,
            }
            continue;
        }
        if parts.is_empty() {
            return Err(bad_path("", "has an empty path"));
        }
        match kind {
            tar::EntryType::Regular | tar::EntryType::Continuous => {
                if header_mode & 0o6000 != 0 {
                    return Err(rejected(
                        BundleRejection::DeviceFile,
                        format!(
                            "the file `{shown}` has the set-user-id or set-group-id bit. \
                             Remove the bit with `chmod ug-s` and deploy again"
                        ),
                    ));
                }
                let path = tree.parents(&parts)?;
                tree.taken(&path)?;
                tree.count_one()?;
                let mut file = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
                    .open(tree.disk(&path))
                    .map_err(|e| io_error("cannot create a file of the bundle", &e))?;
                let mut hasher = Sha256::new();
                let mut size = 0u64;
                let mut buf = vec![0u8; 64 * 1024];
                loop {
                    let n = entry.read(&mut buf).map_err(&read_error)?;
                    if n == 0 {
                        break;
                    }
                    hasher.update(&buf[..n]);
                    size += n as u64;
                    file.write_all(&buf[..n])
                        .map_err(|e| io_error("cannot write a file of the bundle", &e))?;
                }
                tree.nodes.insert(
                    path,
                    Node::File {
                        mode: file_mode(header_mode),
                        sha256: hex(&hasher.finalize()),
                        size,
                    },
                );
            }
            tar::EntryType::Symlink => {
                let target = entry
                    .link_name_bytes()
                    .map(|t| t.into_owned())
                    .unwrap_or_default();
                let target = String::from_utf8(target)
                    .ok()
                    .filter(|t| !t.is_empty() && t.len() <= MAX_PATH)
                    .filter(|t| !t.chars().any(char::is_control))
                    .ok_or_else(|| bad_path(&shown, "is a link with an unusable target"))?;
                if target.starts_with('/') {
                    return Err(rejected(
                        BundleRejection::OutsideLink,
                        format!(
                            "the link `{shown}` points to the absolute path `{}`. A bundle \
                             may only link to its own files",
                            target.escape_default()
                        ),
                    ));
                }
                let path = tree.parents(&parts)?;
                tree.taken(&path)?;
                tree.count_one()?;
                std::os::unix::fs::symlink(&target, tree.disk(&path))
                    .map_err(|e| io_error("cannot create a link of the bundle", &e))?;
                tree.nodes.insert(path, Node::Link { target });
            }
            tar::EntryType::Link => {
                return Err(rejected(
                    BundleRejection::OutsideLink,
                    format!(
                        "`{shown}` is a hard link, which a bundle may not contain. Make the \
                         archive with `openseat deploy`, which stores a copy"
                    ),
                ));
            }
            _ => {
                return Err(rejected(
                    BundleRejection::DeviceFile,
                    format!(
                        "`{shown}` is a device, a pipe or another special file. A bundle \
                         holds only files, directories and links"
                    ),
                ));
            }
        }
    }
    // Read to the end, so that what follows the archive counts too.
    let mut rest = reader.into_inner();
    io::copy(&mut rest, &mut io::sink()).map_err(&read_error)?;

    // Links are checked last: where one leads depends on every other.
    for (path, node) in &tree.nodes {
        if let Node::Link { target } = node {
            tree.check_link(path, target)?;
        }
    }
    if needs_project && !matches!(tree.nodes.get(project::FILE_NAME), Some(Node::File { .. })) {
        return Err(unusable(format!(
            "the archive has no `{}` at its root. Run `openseat init` in the project \
             directory, then deploy again",
            project::FILE_NAME
        )));
    }

    let mut hasher = Sha256::new();
    hasher.update(b"openseat-bundle-v1\n");
    let mut size = 0u64;
    let mut file_count = 0u64;
    for (path, node) in &tree.nodes {
        let read_only = |mode: u32| {
            fs::set_permissions(tree.disk(path), fs::Permissions::from_mode(mode))
                .map_err(|e| io_error("cannot set the mode of a file of the bundle", &e))
        };
        match node {
            Node::Dir => read_only(0o555)?,
            Node::File {
                mode,
                sha256,
                size: bytes,
            } => {
                read_only(*mode)?;
                hasher.update(format!("f\0{path}\0{mode:o}\0{sha256}\n"));
                size += bytes;
                file_count += 1;
            }
            Node::Link { target } => {
                hasher.update(format!("l\0{path}\0{target}\n"));
                file_count += 1;
            }
        }
    }
    fs::set_permissions(dest, fs::Permissions::from_mode(0o555))
        .map_err(|e| io_error("cannot set the mode of the bundle's directory", &e))?;
    Ok(Unpacked {
        content_hash: hex(&hasher.finalize()),
        size,
        file_count,
    })
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// What a content type may read of an unpacked bundle: its regular files.
/// Links are not listed and never followed.
#[derive(Clone, Debug)]
pub struct UnpackedBundle {
    root: PathBuf,
    files: Vec<FileEntry>,
    /// Set when nobody waits for an answer about the bundle any more.
    given_up: Option<Arc<AtomicBool>>,
}

impl UnpackedBundle {
    /// Lists the files under `root`. Blocking.
    pub fn open(root: &Path) -> Result<Self> {
        let mut files = Vec::new();
        let mut dirs = vec![(root.to_path_buf(), String::new())];
        while let Some((dir, prefix)) = dirs.pop() {
            let entries = fs::read_dir(&dir).map_err(|e| {
                Error::new(
                    ErrorCode::RequestNotFound,
                    format!("the bundle's files cannot be read ({e}); upload the bundle again"),
                )
            })?;
            for entry in entries {
                let entry = entry.map_err(|e| io_error("cannot list the bundle", &e))?;
                let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                let meta = entry
                    .metadata()
                    .map_err(|e| io_error("cannot read a file of the bundle", &e))?;
                let path = format!("{prefix}{name}");
                if meta.is_dir() {
                    dirs.push((entry.path(), format!("{path}/")));
                } else if meta.is_file() {
                    files.push(FileEntry {
                        path,
                        size: meta.len(),
                        mode: meta.permissions().mode() & 0o777,
                    });
                }
            }
        }
        files.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(Self {
            root: root.to_path_buf(),
            files,
            given_up: None,
        })
    }

    /// The same bundle, given up when `flag` is set: see
    /// `BundleFacts::given_up`.
    #[must_use]
    pub fn given_up_when(mut self, flag: Arc<AtomicBool>) -> Self {
        self.given_up = Some(flag);
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
}

impl BundleFacts for UnpackedBundle {
    fn files(&self) -> &[FileEntry] {
        &self.files
    }

    fn directory(&self) -> Option<&Path> {
        Some(&self.root)
    }

    fn given_up(&self) -> bool {
        self.given_up
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::SeqCst))
    }

    fn read(&self, path: &str, max_bytes: u64) -> Option<Vec<u8>> {
        // Only what was listed: a listed path has no link in it.
        let at = self
            .files
            .binary_search_by(|f| f.path.as_str().cmp(path))
            .ok()?;
        if self.files[at].size > max_bytes {
            return None;
        }
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(self.root.join(path))
            .ok()?;
        let mut content = Vec::new();
        file.take(max_bytes.saturating_add(1))
            .read_to_end(&mut content)
            .ok()?;
        (content.len() as u64 <= max_bytes).then_some(content)
    }
}

/// A directory that is removed when this value is dropped, unless it was
/// renamed into place first.
struct TempTree {
    path: Option<PathBuf>,
}

impl TempTree {
    fn path(&self) -> &Path {
        self.path.as_deref().unwrap_or(Path::new(""))
    }

    /// Renames the directory to `to` and keeps it.
    fn keep_as(mut self, to: &Path) -> io::Result<()> {
        // The gate of `hub.lock` (C89): a bundle is put in its place only
        // while it is open.
        openseat_types::shared::files::gate()?;
        let from = self.path.take().unwrap_or_default();
        fs::rename(&from, to).inspect_err(|_| self.path = Some(from))
    }
}

impl Drop for TempTree {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = remove_tree(&path);
        }
    }
}

/// Feeds the chunks of an upload to the thread that unpacks them.
pub(crate) struct ChunkReader {
    rx: mpsc::Receiver<Vec<u8>>,
    chunk: Vec<u8>,
    at: usize,
}

impl ChunkReader {
    pub(crate) fn new(rx: mpsc::Receiver<Vec<u8>>) -> Self {
        Self {
            rx,
            chunk: Vec::new(),
            at: 0,
        }
    }
}

impl Read for ChunkReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.at == self.chunk.len() {
            match self.rx.blocking_recv() {
                Some(chunk) => {
                    self.chunk = chunk;
                    self.at = 0;
                }
                None => return Ok(0),
            }
        }
        let n = buf.len().min(self.chunk.len() - self.at);
        buf[..n].copy_from_slice(&self.chunk[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

/// The result of an upload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredBundle {
    pub bundle: Bundle,
    /// The space had a bundle with this content before the upload.
    pub existing: bool,
}

/// The bundles of every space: uploads and where they are on disk.
pub struct Bundles<S> {
    store: Arc<S>,
    layout: Layout,
    limits: BundleLimits,
    /// When each bundle was last uploaded, so that retention leaves alone
    /// a bundle that is about to be deployed.
    recent: Mutex<HashMap<BundleId, Millis>>,
}

impl<S: DeploymentRepo + SpaceRepo + 'static> Bundles<S> {
    pub fn new(store: Arc<S>, layout: Layout, limits: BundleLimits) -> Self {
        Self {
            store,
            layout,
            limits,
            recent: Mutex::new(HashMap::new()),
        }
    }

    pub fn limits(&self) -> &BundleLimits {
        &self.limits
    }

    /// The directory of an unpacked bundle.
    pub fn path(&self, space: SpaceId, bundle: BundleId) -> PathBuf {
        self.layout.bundle(space, bundle)
    }

    pub(crate) fn uploaded_at(&self, bundle: BundleId) -> Option<Millis> {
        self.recent
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&bundle)
            .copied()
    }

    pub(crate) fn forget_uploads_before(&self, cutoff: Millis) {
        self.recent
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|_, at| *at >= cutoff);
    }

    /// Removes a bundle that nothing uses: its record, then its files. A
    /// bundle a version or deployment refers to is left as it is, and so
    /// is one of a space whose owner is not known, which a newer release cleans up
    /// after.
    pub async fn discard(&self, space: SpaceId, bundle: BundleId) -> Result<()> {
        if let Some(row) = self.store.space(space).await?
            && !crate::owner_runs_here(&row.owner)
        {
            return Ok(());
        }
        match self.store.delete_bundle(bundle).await {
            Ok(()) => {}
            Err(StoreError::InUse) => return Ok(()),
            Err(e) => return Err(e.into()),
        }
        let dir = self.layout.bundle(space, bundle);
        shared_files::long(move || remove_tree(&dir))
            .await
            .map_err(|e| io_error("cannot remove a bundle", &e))
    }

    /// Begins an upload to a space. The archive is unpacked while it
    /// arrives, on a thread of its own. Must be called inside a tokio
    /// runtime.
    ///
    /// That thread is one of the runtime's threads for blocking work,
    /// not a guarded one: it waits for the client's bytes, and a guarded
    /// thread must never wait for anything but the data directory. Its
    /// writes of the unpacked files are therefore not guarded calls
    /// (stage 5, C74): on a data directory that stands still an upload
    /// in progress holds its thread, and the bound on uploads in
    /// progress bounds how many.
    pub fn begin(&self, space: SpaceId) -> Upload<'_, S> {
        self.begin_holding(space, ())
    }

    /// [`Bundles::begin`], and `guard` is dropped when the thread that
    /// unpacks the archive ends, which may be after the upload is dropped:
    /// a place among the uploads in progress is held as long as the
    /// thread it bounds.
    pub fn begin_holding<G: Send + 'static>(&self, space: SpaceId, guard: G) -> Upload<'_, S> {
        let (tx, rx) = mpsc::channel::<Vec<u8>>(16);
        let parent = self.layout.bundle(space, BundleId::new());
        let parent = parent.parent().map(Path::to_path_buf).unwrap_or_default();
        let limits = self.limits;
        let task = tokio::task::spawn_blocking(move || {
            let _guard = guard;
            // The gate of `hub.lock` (C89): an upload is unpacked only
            // while it is open.
            openseat_types::shared::files::gate()
                .map_err(|e| io_error("an upload is not unpacked", &e))?;
            fs::create_dir_all(&parent)
                .map_err(|e| io_error("cannot create the space's bundle directory", &e))?;
            let tmp = TempTree {
                path: Some(parent.join(format!("{TEMP_PREFIX}{}", BundleId::new()))),
            };
            let mut reader = ChunkReader {
                rx,
                chunk: Vec::new(),
                at: 0,
            };
            let unpacked = extract(&mut reader, tmp.path(), &limits)?;
            Ok((tmp, unpacked))
        });
        Upload {
            bundles: self,
            space,
            tx: Some(tx),
            task: Some(task),
            received: 0,
            failed: None,
        }
    }

    /// Stores an archive that is already in memory. For tests and small
    /// callers; the API feeds an [`Upload`] as the body arrives.
    pub async fn store_archive(
        &self,
        space: SpaceId,
        archive: &[u8],
        now: Millis,
    ) -> Result<StoredBundle> {
        let mut upload = self.begin(space);
        for chunk in archive.chunks(64 * 1024) {
            upload.write(chunk).await?;
        }
        upload.finish(now).await
    }
}

type Extraction = JoinHandle<Result<(TempTree, Unpacked)>>;

/// An upload in progress. Dropping it without [`Upload::finish`] discards
/// what arrived.
pub struct Upload<'a, S> {
    bundles: &'a Bundles<S>,
    space: SpaceId,
    tx: Option<mpsc::Sender<Vec<u8>>>,
    task: Option<Extraction>,
    received: u64,
    failed: Option<Error>,
}

impl<S: DeploymentRepo + 'static> Upload<'_, S> {
    async fn outcome(&mut self) -> Result<(TempTree, Unpacked)> {
        self.tx = None;
        match self.task.take() {
            Some(task) => task
                .await
                .unwrap_or_else(|e| Err(internal(format!("unpacking the bundle failed: {e}")))),
            None => Err(internal("the upload has ended already")),
        }
    }

    /// Takes the next bytes of the archive. An error is final: the archive
    /// was rejected, and `finish` returns the same error.
    pub async fn write(&mut self, chunk: &[u8]) -> Result<()> {
        if let Some(error) = &self.failed {
            return Err(error.clone());
        }
        self.received = self.received.saturating_add(chunk.len() as u64);
        let limit = self.bundles.limits.archive_bytes;
        let error = if self.received > limit {
            // Stop reading at once; the thread ends on the cut-off input.
            self.tx = None;
            rejected(
                BundleRejection::TooLarge,
                format!(
                    "the archive is larger than {limit} bytes, the most this server accepts. \
                     Leave files out with `.openseatignore`, or ask the operator to raise \
                     `limits.bundle_size`"
                ),
            )
        } else {
            let sent = match &self.tx {
                Some(tx) => tx.send(chunk.to_vec()).await.is_ok(),
                None => false,
            };
            if sent {
                return Ok(());
            }
            // The thread stopped reading: it rejected the archive.
            match self.outcome().await {
                Err(error) => error,
                Ok(_) => return Ok(()),
            }
        };
        self.failed = Some(error.clone());
        Err(error)
    }

    /// Ends the upload: the bundle is stored, or the space's existing
    /// bundle with the same content is returned.
    pub async fn finish(mut self, now: Millis) -> Result<StoredBundle> {
        if let Some(error) = self.failed.take() {
            return Err(error);
        }
        let (tmp, unpacked) = self.outcome().await?;
        let bundles = self.bundles;
        let space = self.space;
        let size = i64::try_from(unpacked.size).unwrap_or(i64::MAX);
        let file_count = i64::try_from(unpacked.file_count).unwrap_or(i64::MAX);
        let existing = bundles
            .store
            .bundle_by_hash(space, &unpacked.content_hash)
            .await?;
        let stored = match existing {
            Some(bundle) => {
                // Retention may have removed the files of an old bundle
                // that no version used; the upload brings them back.
                let dir = bundles.layout.bundle(space, bundle.id);
                let there = shared_files::is_dir(&dir)
                    .await
                    .map_err(|e| io_error("cannot look for the bundle", &e))?;
                if !there {
                    // The store takes the same record again, and refuses it
                    // for a space given to a galaxy meanwhile: then the
                    // files are not brought back.
                    bundles.store.insert_bundle(&bundle).await?;
                    shared_files::call(move || tmp.keep_as(&dir))
                        .await
                        .map_err(|e| io_error("cannot put the bundle in place", &e))?;
                } else {
                    // What was unpacked is removed in a guarded thread.
                    let _ = shared_files::long(move || {
                        drop(tmp);
                        Ok(())
                    })
                    .await;
                }
                StoredBundle {
                    bundle,
                    existing: true,
                }
            }
            None => {
                let bundle = Bundle {
                    id: BundleId::new(),
                    created_at: now,
                    space_id: space,
                    content_hash: unpacked.content_hash.clone(),
                    size,
                    file_count,
                };
                let dir = bundles.layout.bundle(space, bundle.id);
                {
                    let dir = dir.clone();
                    shared_files::call(move || tmp.keep_as(&dir))
                        .await
                        .map_err(|e| io_error("cannot put the bundle in place", &e))?;
                }
                match bundles.store.insert_bundle(&bundle).await {
                    Ok(()) => StoredBundle {
                        bundle,
                        existing: false,
                    },
                    Err(error) => {
                        let _ = shared_files::long(move || remove_tree(&dir)).await;
                        if error != StoreError::NameTaken {
                            return Err(error.into());
                        }
                        // Another upload of the same content won.
                        let bundle = bundles
                            .store
                            .bundle_by_hash(space, &unpacked.content_hash)
                            .await?
                            .ok_or_else(|| Error::from(StoreError::Conflict))?;
                        StoredBundle {
                            bundle,
                            existing: true,
                        }
                    }
                }
            }
        };
        bundles
            .recent
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(stored.bundle.id, now);
        Ok(stored)
    }
}

/// Archives made by hand, for tests: every field of every entry is what
/// the test says, including what no honest tool would write.
#[cfg(test)]
pub(crate) mod testing {
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::Write;

    #[derive(Default)]
    pub struct Tar {
        bytes: Vec<u8>,
        pub mtime: u64,
    }

    impl Tar {
        pub fn new() -> Self {
            Self::default()
        }

        fn raw(&mut self, kind: u8, name: &[u8], mode: u32, link: &[u8], data: &[u8]) {
            let mut header = [0u8; 512];
            header[..name.len()].copy_from_slice(name);
            let octal = |value: u64, width: usize| format!("{value:0width$o}\0", width = width - 1);
            header[100..108].copy_from_slice(octal(u64::from(mode), 8).as_bytes());
            header[108..116].copy_from_slice(octal(0, 8).as_bytes());
            header[116..124].copy_from_slice(octal(0, 8).as_bytes());
            header[124..136].copy_from_slice(octal(data.len() as u64, 12).as_bytes());
            header[136..148].copy_from_slice(octal(self.mtime, 12).as_bytes());
            header[148..156].copy_from_slice(b"        ");
            header[156] = kind;
            header[157..157 + link.len()].copy_from_slice(link);
            header[257..263].copy_from_slice(b"ustar\0");
            header[263..265].copy_from_slice(b"00");
            let sum: u32 = header.iter().map(|b| u32::from(*b)).sum();
            header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
            self.bytes.extend_from_slice(&header);
            self.bytes.extend_from_slice(data);
            self.bytes
                .resize(self.bytes.len() + (512 - data.len() % 512) % 512, 0);
        }

        /// An entry of any kind. Names and targets longer than the
        /// header's fields are written the way GNU tar does.
        pub fn entry(mut self, kind: u8, name: &[u8], mode: u32, link: &[u8], data: &[u8]) -> Self {
            let short = |text: &[u8]| text[..text.len().min(100)].to_vec();
            if link.len() > 100 {
                self.raw(b'K', b"././@LongLink", 0o644, b"", &[link, &[0]].concat());
            }
            if name.len() > 100 {
                self.raw(b'L', b"././@LongLink", 0o644, b"", &[name, &[0]].concat());
            }
            self.raw(kind, &short(name), mode, &short(link), data);
            self
        }

        pub fn file(self, name: &str, data: &[u8]) -> Self {
            self.entry(b'0', name.as_bytes(), 0o644, b"", data)
        }

        pub fn file_mode(self, name: &str, mode: u32, data: &[u8]) -> Self {
            self.entry(b'0', name.as_bytes(), mode, b"", data)
        }

        pub fn dir(self, name: &str) -> Self {
            self.entry(b'5', name.as_bytes(), 0o755, b"", b"")
        }

        pub fn link(self, name: &str, target: &str) -> Self {
            self.entry(b'2', name.as_bytes(), 0o777, target.as_bytes(), b"")
        }

        /// The project file every bundle needs.
        pub fn project(self) -> Self {
            self.file(
                "openseat.toml",
                b"schema_version = 1\n[space]\nname = \"a\"\ntype = \"fastapi\"\n",
            )
        }

        /// The archive without compression.
        pub fn tar(mut self) -> Vec<u8> {
            self.bytes.resize(self.bytes.len() + 1024, 0);
            self.bytes
        }

        pub fn gz(self) -> Vec<u8> {
            gz(&self.tar())
        }
    }

    pub fn gz(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{Tar, gz};
    use super::*;

    const LIMITS: BundleLimits = BundleLimits {
        archive_bytes: 8 << 20,
        expanded_bytes: 32 << 20,
        files: 1000,
    };

    struct Case {
        dir: tempfile::TempDir,
    }

    impl Case {
        fn new() -> Self {
            Self {
                dir: tempfile::tempdir().unwrap(),
            }
        }

        fn dest(&self) -> PathBuf {
            self.dir.path().join("bundle")
        }

        fn unpack_with(&self, archive: &[u8], limits: &BundleLimits) -> Result<Unpacked> {
            let _ = remove_tree(&self.dest());
            extract(archive, &self.dest(), limits)
        }

        fn unpack(&self, archive: &[u8]) -> Result<Unpacked> {
            self.unpack_with(archive, &LIMITS)
        }

        /// The rejection's detail; panics if the archive is accepted.
        fn rejection(&self, archive: &[u8]) -> Option<BundleRejection> {
            let error = self.unpack(archive).expect_err("the archive is rejected");
            assert_eq!(error.code, ErrorCode::DeployBundleRejected, "{error}");
            error
                .detail
                .map(|detail| serde_json::from_value(detail).expect("a rejection detail"))
        }

        fn mode(&self, path: &str) -> u32 {
            fs::symlink_metadata(self.dest().join(path))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777
        }
    }

    impl Drop for Case {
        fn drop(&mut self) {
            // The unpacked tree is read-only; a temporary directory is
            // not removed while it holds one.
            let _ = remove_tree(&self.dest());
        }
    }

    #[test]
    fn an_archive_is_unpacked_read_only_with_normalised_modes() {
        let case = Case::new();
        let archive = Tar::new()
            .project()
            .dir("app")
            .file_mode("app/run.sh", 0o7755 & !0o6000, b"#!/bin/sh\n")
            .file_mode("app/data.csv", 0o666, b"a,b\n")
            .file("implied/dir/x.txt", b"x")
            .link("app/latest", "data.csv")
            .gz();
        let unpacked = case.unpack(&archive).unwrap();
        assert_eq!(unpacked.file_count, 5);
        let project = fs::metadata(case.dest().join("openseat.toml"))
            .unwrap()
            .len();
        assert_eq!(unpacked.size, project + 10 + 4 + 1);
        assert_eq!(unpacked.content_hash.len(), 64);
        assert_eq!(case.mode(""), 0o555);
        assert_eq!(case.mode("app"), 0o555);
        assert_eq!(case.mode("implied/dir"), 0o555);
        assert_eq!(case.mode("app/run.sh"), 0o555);
        assert_eq!(case.mode("app/data.csv"), 0o444);
        assert_eq!(
            fs::read_link(case.dest().join("app/latest")).unwrap(),
            Path::new("data.csv")
        );
        assert_eq!(
            fs::read(case.dest().join("app/data.csv")).unwrap(),
            b"a,b\n"
        );
    }

    #[test]
    fn the_hash_is_of_the_files_and_not_of_the_archive() {
        let case = Case::new();
        let one = Tar::new().project().file("a.py", b"1").file("b/c.py", b"2");
        let mut other = Tar::new();
        other.mtime = 1_700_000_000;
        // Another order, another time, an explicit directory and `./`.
        let other = other
            .dir("./b")
            .file("./b/c.py", b"2")
            .file("a.py", b"1")
            .project();
        let first = case.unpack(&one.gz()).unwrap();
        assert_eq!(case.unpack(&other.gz()).unwrap(), first);

        let changes = [
            Tar::new().project().file("a.py", b"1").file("b/c.py", b"3"),
            Tar::new().project().file("a.py", b"1").file("b/d.py", b"2"),
            Tar::new()
                .project()
                .file_mode("a.py", 0o755, b"1")
                .file("b/c.py", b"2"),
            Tar::new()
                .project()
                .file("a.py", b"1")
                .file("b/c.py", b"2")
                .link("l", "a.py"),
        ];
        for changed in changes {
            assert_ne!(
                case.unpack(&changed.gz()).unwrap().content_hash,
                first.content_hash
            );
        }
    }

    #[test]
    fn absolute_paths_and_parent_components_are_rejected() {
        let case = Case::new();
        for name in [
            "/etc/passwd",
            "../outside",
            "a/../../outside",
            "a/b/../c",
            "..",
        ] {
            let archive = Tar::new().project().file(name, b"x").gz();
            assert_eq!(
                case.rejection(&archive),
                Some(BundleRejection::PathTraversal),
                "{name}"
            );
        }
        assert!(!case.dir.path().join("outside").exists());
    }

    #[test]
    fn names_that_are_not_plain_text_are_rejected() {
        let case = Case::new();
        for name in [&b"bad\xff\xfename"[..], b"line\nbreak", b"bell\x07"] {
            let archive = Tar::new()
                .project()
                .entry(b'0', name, 0o644, b"", b"x")
                .gz();
            assert_eq!(
                case.rejection(&archive),
                Some(BundleRejection::PathTraversal)
            );
        }
    }

    #[test]
    fn links_that_point_outside_are_rejected() {
        let case = Case::new();
        for (name, target) in [
            ("l", "/etc/passwd"),
            ("l", "../secret"),
            ("a/l", "../../secret"),
            ("a/b/l", "../../../secret"),
            ("l", "a/../../secret"),
        ] {
            let archive = Tar::new().project().link(name, target).gz();
            assert_eq!(
                case.rejection(&archive),
                Some(BundleRejection::OutsideLink),
                "{name} -> {target}"
            );
        }
        // Links that stay inside are fine, also to something absent.
        let inside = Tar::new()
            .project()
            .file("a/b/x", b"x")
            .link("a/b/up", "../..")
            .link("a/to-x", "b/x")
            .link("dangling", "a/nothing/here")
            .gz();
        assert_eq!(case.unpack(&inside).unwrap().file_count, 5);
    }

    #[test]
    fn a_chain_of_links_cannot_lead_outside() {
        let case = Case::new();
        // Each link alone stays inside; `escape` leaves through `up`.
        let chain = Tar::new()
            .project()
            .dir("deep")
            .link("deep/up", "..")
            .link("escape", "deep/up/..")
            .gz();
        assert_eq!(case.rejection(&chain), Some(BundleRejection::OutsideLink));
        // The same with the links in the other order, and one hop more.
        let chain = Tar::new()
            .project()
            .link("escape", "hop/..")
            .link("hop", "deep/up")
            .link("deep/up", ".")
            .link("deep/out", "up/../..")
            .gz();
        assert_eq!(case.rejection(&chain), Some(BundleRejection::OutsideLink));
        // Links that lead to each other for ever.
        let circle = Tar::new().project().link("a", "b/x").link("b", "a/x").gz();
        assert_eq!(case.rejection(&circle), Some(BundleRejection::OutsideLink));
    }

    #[test]
    fn nothing_is_written_through_a_link() {
        let case = Case::new();
        let victim = case.dir.path().join("victim");
        fs::create_dir(&victim).unwrap();
        // The link alone would be refused at the end; the file below it
        // must be refused before it is written.
        let archive = Tar::new()
            .project()
            .link("evil", "../victim")
            .file("evil/pwned", b"x")
            .gz();
        assert_eq!(
            case.rejection(&archive),
            Some(BundleRejection::PathTraversal)
        );
        assert_eq!(fs::read_dir(&victim).unwrap().count(), 0);
        // Also through a link that stays inside.
        let archive = Tar::new()
            .project()
            .dir("real")
            .link("alias", "real")
            .file("alias/x", b"x")
            .gz();
        assert_eq!(
            case.rejection(&archive),
            Some(BundleRejection::PathTraversal)
        );
        // And a link is never replaced by what a later entry brings.
        let archive = Tar::new()
            .project()
            .link("evil", "../victim")
            .dir("evil")
            .gz();
        assert_eq!(
            case.rejection(&archive),
            Some(BundleRejection::PathTraversal)
        );
    }

    #[test]
    fn hard_links_are_rejected() {
        let case = Case::new();
        let archive = Tar::new()
            .project()
            .entry(b'1', b"copy", 0o644, b"openseat.toml", b"")
            .gz();
        assert_eq!(case.rejection(&archive), Some(BundleRejection::OutsideLink));
        let archive = Tar::new()
            .project()
            .entry(b'1', b"shadow", 0o644, b"/etc/shadow", b"")
            .gz();
        assert_eq!(case.rejection(&archive), Some(BundleRejection::OutsideLink));
    }

    #[test]
    fn devices_pipes_and_set_id_files_are_rejected() {
        let case = Case::new();
        for kind in *b"346" {
            let archive = Tar::new()
                .project()
                .entry(kind, b"dev/null", 0o666, b"", b"")
                .gz();
            assert_eq!(
                case.rejection(&archive),
                Some(BundleRejection::DeviceFile),
                "type {}",
                kind as char
            );
        }
        for mode in [0o4755, 0o2755, 0o6755] {
            let archive = Tar::new().project().file_mode("su", mode, b"x").gz();
            assert_eq!(
                case.rejection(&archive),
                Some(BundleRejection::DeviceFile),
                "mode {mode:o}"
            );
        }
        // The sticky bit and odd permission bits are dropped, not refused.
        let archive = Tar::new().project().file_mode("t", 0o1777, b"x").gz();
        case.unpack(&archive).unwrap();
        assert_eq!(case.mode("t"), 0o555);
    }

    #[test]
    fn an_entry_never_replaces_an_earlier_one() {
        let case = Case::new();
        let twice = Tar::new().project().file("a", b"1").file("a", b"2").gz();
        assert_eq!(case.rejection(&twice), Some(BundleRejection::PathTraversal));
        let file_then_dir = Tar::new().project().file("a", b"1").dir("a").gz();
        assert_eq!(
            case.rejection(&file_then_dir),
            Some(BundleRejection::PathTraversal)
        );
        let file_then_below = Tar::new().project().file("a", b"1").file("a/b", b"2").gz();
        assert_eq!(
            case.rejection(&file_then_below),
            Some(BundleRejection::PathTraversal)
        );
        let dir_then_file = Tar::new().project().dir("a").file("a", b"1").gz();
        assert_eq!(
            case.rejection(&dir_then_file),
            Some(BundleRejection::PathTraversal)
        );
        let file_then_link = Tar::new().project().file("a", b"1").link("a", "b").gz();
        assert_eq!(
            case.rejection(&file_then_link),
            Some(BundleRejection::PathTraversal)
        );
        // A directory may be named again, as archives made in steps do.
        let dir_twice = Tar::new()
            .project()
            .dir("a")
            .file("a/x", b"1")
            .dir("a/")
            .gz();
        assert_eq!(case.unpack(&dir_twice).unwrap().file_count, 2);
    }

    #[test]
    fn long_names_are_accepted_up_to_a_limit() {
        let case = Case::new();
        // Longer than a tar header holds, which is fine.
        let fine = format!("{}/{}/file.txt", "d".repeat(120), "e".repeat(200));
        let archive = Tar::new().project().file(&fine, b"x").gz();
        case.unpack(&archive).unwrap();
        assert!(case.dest().join(&fine).is_file());

        let long_component = "n".repeat(300);
        let archive = Tar::new().project().file(&long_component, b"x").gz();
        assert_eq!(
            case.rejection(&archive),
            Some(BundleRejection::PathTraversal)
        );

        let long_path = vec!["p".repeat(200); 8].join("/");
        let archive = Tar::new().project().file(&long_path, b"x").gz();
        assert_eq!(
            case.rejection(&archive),
            Some(BundleRejection::PathTraversal)
        );

        let deep = vec!["d"; 80].join("/");
        let archive = Tar::new().project().file(&deep, b"x").gz();
        assert_eq!(
            case.rejection(&archive),
            Some(BundleRejection::PathTraversal)
        );

        let long_target = format!("a/{}", "t".repeat(2000));
        let archive = Tar::new().project().link("l", &long_target).gz();
        assert_eq!(
            case.rejection(&archive),
            Some(BundleRejection::PathTraversal)
        );
    }

    #[test]
    fn an_archive_with_too_many_files_is_rejected() {
        let case = Case::new();
        // 50,001 files, one more than the default limit, against a
        // lowered limit: unpacking stops at the limit.
        let mut tar = Tar::new().project();
        for n in 0..50_000 {
            tar = tar.file(&format!("d{}/f{n}", n % 50), b"");
        }
        let archive = tar.gz();
        let error = case.unpack(&archive).unwrap_err();
        assert_eq!(
            error.detail,
            Some(serde_json::json!("too_many_files")),
            "{error}"
        );
        assert!(error.message.contains("1000"), "{}", error.message);
        let made = UnpackedBundle::open(&case.dest()).unwrap().files().len();
        assert!(made <= 1000, "{made} files were made");

        // Directories count: they use the disk too.
        let limits = BundleLimits { files: 4, ..LIMITS };
        let fits = Tar::new().project().file("a/b/c", b"").gz();
        case.unpack_with(&fits, &limits).unwrap();
        let over = Tar::new().project().file("a/b/c/d", b"").gz();
        assert!(case.unpack_with(&over, &limits).is_err());
    }

    #[test]
    fn an_archive_that_expands_beyond_the_limit_is_rejected() {
        let case = Case::new();
        let limits = BundleLimits {
            archive_bytes: 4 << 20,
            expanded_bytes: 8 << 20,
            files: 1000,
        };
        // 256 MiB of zeros in an archive of about one megabyte.
        let bomb = Tar::new()
            .project()
            .file("zeros", &vec![0u8; 256 << 20])
            .gz();
        assert!(bomb.len() < 4 << 20, "the bomb is {} bytes", bomb.len());
        let error = case.unpack_with(&bomb, &limits).unwrap_err();
        assert_eq!(
            error.detail,
            Some(serde_json::json!("too_large")),
            "{error}"
        );
        assert!(error.message.contains("unpacks"), "{}", error.message);
        let written = fs::metadata(case.dest().join("zeros")).map_or(0, |m| m.len());
        assert!(written <= 8 << 20, "{written} bytes were written");

        // What follows the end of the archive counts as well.
        let mut padded = Tar::new().project().tar();
        padded.resize(padded.len() + (16 << 20), 0);
        let error = case.unpack_with(&gz(&padded), &limits).unwrap_err();
        assert_eq!(error.detail, Some(serde_json::json!("too_large")));
    }

    #[test]
    fn an_archive_larger_than_the_upload_limit_is_rejected() {
        let case = Case::new();
        let limits = BundleLimits {
            archive_bytes: 16 * 1024,
            ..LIMITS
        };
        // Bytes that do not compress.
        let mut noise = Vec::new();
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        while noise.len() < 64 * 1024 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            noise.extend_from_slice(&state.to_le_bytes());
        }
        let archive = Tar::new().project().file("noise", &noise).gz();
        let error = case.unpack_with(&archive, &limits).unwrap_err();
        assert_eq!(
            error.detail,
            Some(serde_json::json!("too_large")),
            "{error}"
        );
        assert!(error.message.contains("16384"), "{}", error.message);
    }

    #[test]
    fn what_is_not_a_bundle_is_rejected_without_a_detail() {
        let case = Case::new();
        let no_project = Tar::new().file("main.py", b"x").gz();
        let error = case.unpack(&no_project).unwrap_err();
        assert_eq!(error.code, ErrorCode::DeployBundleRejected);
        assert!(error.message.contains("openseat.toml"), "{}", error.message);
        // The project file must be a file at the root, not a link to one.
        let linked = Tar::new()
            .file("real.toml", b"x")
            .link("openseat.toml", "real.toml")
            .gz();
        assert_eq!(case.rejection(&linked), None);
        let nested = Tar::new().file("sub/openseat.toml", b"x").gz();
        assert_eq!(case.rejection(&nested), None);

        assert_eq!(case.rejection(b"this is not gzip"), None);
        assert_eq!(
            case.rejection(&gz(
                b"this is not tar, but it is long enough to be read as a header. "
                    .repeat(10)
                    .as_slice()
            )),
            None
        );
        let whole = Tar::new().project().file("a", &[7u8; 5000]).gz();
        assert_eq!(case.rejection(&whole[..whole.len() / 2]), None);
        assert_eq!(case.rejection(b""), None);
    }

    #[test]
    fn a_content_type_reads_files_and_never_follows_a_link() {
        let case = Case::new();
        fs::write(case.dir.path().join("secret"), b"hub secret").unwrap();
        let archive = Tar::new()
            .project()
            .file("app/main.py", b"print()\n")
            .file("big.bin", &[1u8; 4096])
            .link("alias.py", "app/main.py")
            .gz();
        case.unpack(&archive).unwrap();
        // A link planted after unpacking, as if the tree had been
        // tampered with, is still not followed.
        fs::set_permissions(case.dest(), fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("../secret", case.dest().join("leak")).unwrap();

        let facts = UnpackedBundle::open(&case.dest()).unwrap();
        let names: Vec<&str> = facts.files().iter().map(|f| f.path.as_str()).collect();
        assert_eq!(names, vec!["app/main.py", "big.bin", "openseat.toml"]);
        assert_eq!(facts.files()[0].size, 8);
        assert_eq!(facts.files()[0].mode, 0o444);
        assert_eq!(facts.read("app/main.py", 100).unwrap(), b"print()\n");
        assert_eq!(facts.read("big.bin", 4096).unwrap().len(), 4096);
        assert_eq!(facts.read("big.bin", 4095), None);
        for path in [
            "alias.py",
            "leak",
            "../secret",
            "/etc/passwd",
            "app",
            "absent",
        ] {
            assert_eq!(facts.read(path, 1 << 20), None, "{path}");
        }
    }
}
