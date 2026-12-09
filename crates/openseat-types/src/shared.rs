//! Work on the shared data directory (stage 5, piece 5.2b1; C74, C103).
//!
//! A network file system that does not answer makes its users wait, and a
//! call that waits there cannot be interrupted. So the Hub does its work
//! on the data directory in a fixed number of threads of its own, the
//! guarded threads ([`Guarded`]), and gives each call a time limit. A
//! call is one small operation: an open, a read or a write of a bounded
//! size, a rename, a look at a name, a sync. A call that passes its limit
//! is abandoned: its thread is left to the kernel and never joined, and
//! the caller gets [`Stuck`].
//!
//! The threads are [`THREADS`] in total, stuck ones included. When all of
//! them are stuck, a further call fails at once and makes no thread. A
//! stuck thread that returns takes work again.
//!
//! On SQLite, with one node, the calls go through the same threads and no
//! limit is applied (`limit: None`), so that a slow local disk fails
//! nothing that succeeded before.
//!
//! **No guarded call is made while a lock of the caller's own is held,**
//! so that an abandoned thread holds nothing that others wait for.
//!
//! The pool is here, not in the Hub, because the executor, the deployer
//! and the proxy use it and may not depend on the Hub (C117(1)).

use std::any::Any;
use std::collections::VecDeque;
use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

/// How many guarded threads a Hub has at most, stuck ones included
/// (C103).
pub const THREADS: usize = 16;
/// How long one guarded call may take on PostgreSQL (C117(5)).
pub const CALL_LIMIT: Duration = Duration::from_secs(5);
/// After how long without an answer the directory counts as stuck (C74).
pub const STUCK_AFTER: Duration = Duration::from_secs(30);
/// How often a node whose directory is stuck tries one small read.
pub const PROBE_EVERY: Duration = Duration::from_secs(10);
/// How often a node whose directory answers tries one small read, so that
/// a node that does no work on the directory still learns that it stands
/// still.
pub const PROBE_EVERY_WELL: Duration = Duration::from_secs(5);
/// How long a thread without work stays before it ends.
const IDLE_FOR: Duration = Duration::from_secs(30);

/// A guarded call was abandoned: it passed its limit, or every guarded
/// thread is stuck. The work may still happen later, when the directory
/// answers again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stuck {
    /// Whether the call was refused at once because every thread is
    /// stuck.
    pub at_once: bool,
}

impl std::fmt::Display for Stuck {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.at_once {
            f.write_str(
                "the data directory does not answer: every thread that works on it is waiting",
            )
        } else {
            f.write_str("the data directory did not answer in time")
        }
    }
}

impl std::error::Error for Stuck {}

impl From<Stuck> for io::Error {
    fn from(stuck: Stuck) -> io::Error {
        io::Error::new(io::ErrorKind::TimedOut, stuck)
    }
}

/// Whether the data directory answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StorageState {
    Answers,
    /// No call was answered in time for [`STUCK_AFTER`].
    Stuck,
}

impl StorageState {
    pub const fn as_str(self) -> &'static str {
        match self {
            StorageState::Answers => "answers",
            StorageState::Stuck => "stuck",
        }
    }
}

/// The numbers of a pool. [`Guarded::new`] takes the design's; a test
/// takes small ones.
#[derive(Clone, Copy, Debug)]
pub struct Tuning {
    pub threads: usize,
    pub stuck_after: Duration,
    pub idle_for: Duration,
}

impl Default for Tuning {
    fn default() -> Self {
        Tuning {
            threads: THREADS,
            stuck_after: STUCK_AFTER,
            idle_for: IDLE_FOR,
        }
    }
}

type Panic = Box<dyn Any + Send + 'static>;

/// One call's place for its result.
struct Call<T> {
    slot: Mutex<Slot<T>>,
    done: Condvar,
}

struct Slot<T> {
    result: Option<Result<T, Panic>>,
    /// Set by the caller that stopped waiting.
    abandoned: bool,
}

struct Job {
    id: u64,
    /// Runs the work, stores its result, and says in the pool that the
    /// thread is free again.
    run: Box<dyn FnOnce() + Send + 'static>,
}

struct State {
    queue: VecDeque<Job>,
    next: u64,
    /// Threads that live: idle, working and stuck.
    threads: usize,
    /// Threads that are in a call, stuck ones included.
    working: usize,
    /// Threads whose call was abandoned and has not returned.
    stuck: usize,
    /// The most threads that lived at one time.
    most: usize,
    /// When the earliest call began that was not answered in time, since
    /// the last call that was.
    unanswered_since: Option<Instant>,
}

struct Pool {
    limit: Option<Duration>,
    tuning: Tuning,
    state: Mutex<State>,
    work: Condvar,
    /// What runs at the start of every call, in the guarded thread; see
    /// [`Guarded::set_before`].
    before: OnceLock<Before>,
}

type Before = Box<dyn Fn() + Send + Sync + 'static>;

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// The guarded threads of one Hub. Cloning gives the same pool.
#[derive(Clone)]
pub struct Guarded {
    pool: Arc<Pool>,
}

impl std::fmt::Debug for Guarded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = locked(&self.pool.state);
        f.debug_struct("Guarded")
            .field("limit", &self.pool.limit)
            .field("threads", &state.threads)
            .field("stuck", &state.stuck)
            .finish()
    }
}

impl Guarded {
    /// A pool whose calls take `limit` at most: [`CALL_LIMIT`] on
    /// PostgreSQL, `None` on SQLite. No thread is made before the first
    /// call.
    pub fn new(limit: Option<Duration>) -> Guarded {
        Guarded::tuned(limit, Tuning::default())
    }

    /// [`Guarded::new`] with other numbers, for tests.
    pub fn tuned(limit: Option<Duration>, tuning: Tuning) -> Guarded {
        assert!(tuning.threads >= 1, "a pool has a thread");
        Guarded {
            pool: Arc::new(Pool {
                limit,
                tuning,
                state: Mutex::new(State {
                    queue: VecDeque::new(),
                    next: 0,
                    threads: 0,
                    working: 0,
                    stuck: 0,
                    most: 0,
                    unanswered_since: None,
                }),
                work: Condvar::new(),
                before: OnceLock::new(),
            }),
        }
    }

    /// Has `before` run at the start of every call of this pool, in the
    /// guarded thread, whoever makes the call. The Hub's stand-in for a
    /// file system that misbehaves is put here, in a build for tests, so
    /// that the calls of the executor, the deployer and the proxy pass it
    /// as the Hub's own do. Only the first one set is kept.
    pub fn set_before(&self, before: impl Fn() + Send + Sync + 'static) {
        let _ = self.pool.before.set(Box::new(before));
    }

    /// The limit of this pool's calls.
    pub fn limit(&self) -> Option<Duration> {
        self.pool.limit
    }

    /// Runs `work` in a guarded thread with this pool's limit, and waits
    /// for it.
    pub fn call<T, F>(&self, work: F) -> Result<T, Stuck>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        self.run(self.pool.limit, work)
    }

    /// Runs `work` in a guarded thread and waits for it, `limit` at most;
    /// `None` waits without an end. The time a call waits for a free
    /// thread counts. A call that passes its limit is abandoned: `work`
    /// may still run to its end later, and nothing waits for it. `work`
    /// must be one small operation and must hold no lock that others
    /// wait for. A panic in `work` is the caller's.
    pub fn run<T, F>(&self, limit: Option<Duration>, work: F) -> Result<T, Stuck>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        let call = Arc::new(Call {
            slot: Mutex::new(Slot {
                result: None,
                abandoned: false,
            }),
            done: Condvar::new(),
        });
        let began = Instant::now();
        let id = {
            let mut state = locked(&self.pool.state);
            if state.stuck >= self.pool.tuning.threads {
                // Every thread waits on the directory: no thread is made.
                return Err(Stuck { at_once: true });
            }
            let id = state.next;
            state.next += 1;
            let theirs = Arc::clone(&call);
            let pool = Arc::clone(&self.pool);
            state.queue.push_back(Job {
                id,
                run: Box::new(move || {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        if let Some(before) = pool.before.get() {
                            before();
                        }
                        work()
                    }));
                    // The call's lock, then the pool's, as everywhere.
                    // The pool knows that the thread is free before the
                    // caller knows the result.
                    let mut slot = locked(&theirs.slot);
                    slot.result = Some(result);
                    {
                        let mut state = locked(&pool.state);
                        state.working -= 1;
                        if slot.abandoned {
                            // The stuck thread has returned: it takes
                            // work again.
                            state.stuck -= 1;
                        } else {
                            state.unanswered_since = None;
                        }
                    }
                    drop(slot);
                    theirs.done.notify_all();
                }),
            });
            // A thread that is in no call takes one from the queue.
            let free = state.threads - state.working;
            if state.queue.len() > free && state.threads < self.pool.tuning.threads {
                let pool = Arc::clone(&self.pool);
                let made = std::thread::Builder::new()
                    .name("openseat-guarded".to_owned())
                    .spawn(move || worker(&pool));
                match made {
                    // Never joined: a thread that waits on a mount that
                    // does not answer cannot be waited for.
                    Ok(_detached) => {
                        state.threads += 1;
                        state.most = state.most.max(state.threads);
                    }
                    Err(_) if state.threads > 0 => {}
                    Err(_) => {
                        // No thread at all will take it.
                        state.queue.retain(|job| job.id != id);
                        return Err(Stuck { at_once: true });
                    }
                }
            }
            self.pool.work.notify_one();
            id
        };
        let mut slot = locked(&call.slot);
        loop {
            if let Some(result) = slot.result.take() {
                return match result {
                    Ok(value) => Ok(value),
                    Err(panic) => std::panic::resume_unwind(panic),
                };
            }
            match limit {
                None => {
                    slot = call.done.wait(slot).unwrap_or_else(|e| e.into_inner());
                }
                Some(limit) => {
                    let Some(left) = limit.checked_sub(began.elapsed()) else {
                        break;
                    };
                    if left.is_zero() {
                        break;
                    }
                    slot = call
                        .done
                        .wait_timeout(slot, left)
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
                }
            }
        }
        // Past its limit. The order of the two locks is this one
        // everywhere: the call's, then the pool's.
        slot.abandoned = true;
        let mut state = locked(&self.pool.state);
        let before = state.queue.len();
        state.queue.retain(|job| job.id != id);
        if state.queue.len() == before {
            // A thread is in the call, and stays there.
            state.stuck += 1;
        }
        state.unanswered_since.get_or_insert(began);
        Err(Stuck { at_once: false })
    }

    /// How many guarded threads live now: idle, working and stuck.
    pub fn threads(&self) -> usize {
        locked(&self.pool.state).threads
    }

    /// The most guarded threads that lived at one time.
    pub fn most_threads(&self) -> usize {
        locked(&self.pool.state).most
    }

    /// How many threads are in a call that was abandoned and has not
    /// returned.
    pub fn stuck_threads(&self) -> usize {
        locked(&self.pool.state).stuck
    }

    /// For how long no call was answered in time: since the earliest call
    /// that was abandoned after the last one that was answered. `None`
    /// while calls are answered.
    pub fn unanswered_for(&self) -> Option<Duration> {
        locked(&self.pool.state)
            .unanswered_since
            .map(|since| since.elapsed())
    }

    /// Whether the directory answers: stuck once no call was answered in
    /// time for [`STUCK_AFTER`], and answering again from the first call
    /// that is. Reads memory only.
    pub fn state(&self) -> StorageState {
        match self.unanswered_for() {
            Some(since) if since >= self.pool.tuning.stuck_after => StorageState::Stuck,
            _ => StorageState::Answers,
        }
    }
}

fn worker(pool: &Arc<Pool>) {
    loop {
        let job = {
            let mut state = locked(&pool.state);
            loop {
                if let Some(job) = state.queue.pop_front() {
                    state.working += 1;
                    break job;
                }
                let (woken, timeout) = pool
                    .work
                    .wait_timeout(state, pool.tuning.idle_for)
                    .unwrap_or_else(|e| e.into_inner());
                state = woken;
                if timeout.timed_out() && state.queue.is_empty() {
                    state.threads -= 1;
                    return;
                }
            }
        };
        (job.run)();
    }
}

/// When the next small read is tried (C74): every [`PROBE_EVERY`] while
/// the directory is stuck, every [`PROBE_EVERY_WELL`] while it answers,
/// and never while the try before has not returned.
#[derive(Debug, Default)]
pub struct Probing {
    last: Option<Instant>,
    out: Option<Arc<AtomicBool>>,
}

/// One try. The closure of the try holds it, and it says that the try
/// has returned when it is dropped.
#[derive(Debug)]
pub struct ProbeTry {
    returned: Arc<AtomicBool>,
}

impl Drop for ProbeTry {
    fn drop(&mut self) {
        self.returned.store(true, Ordering::SeqCst);
    }
}

impl Probing {
    pub fn new() -> Probing {
        Probing::default()
    }

    /// Whether the try before has not returned.
    pub fn is_out(&self) -> bool {
        self.out
            .as_ref()
            .is_some_and(|returned| !returned.load(Ordering::SeqCst))
    }

    /// A try to start at `now`, or `None` when none is due.
    pub fn due(&mut self, now: Instant, state: StorageState) -> Option<ProbeTry> {
        if self.is_out() {
            return None;
        }
        let every = match state {
            StorageState::Answers => PROBE_EVERY_WELL,
            StorageState::Stuck => PROBE_EVERY,
        };
        if self
            .last
            .is_some_and(|last| now.saturating_duration_since(last) < every)
        {
            return None;
        }
        let returned = Arc::new(AtomicBool::new(false));
        self.last = Some(now);
        self.out = Some(Arc::clone(&returned));
        Some(ProbeTry { returned })
    }
}

/// Whether `name` is one name in a directory: not empty, not `.` or `..`,
/// and without a separator.
fn is_one_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains('/') && !name.contains('\0')
}

/// Opens the file `name` in the directory `parent` for reading, the
/// parent directory first (C69). A node that looked for a name before it
/// existed does not see it for a long time afterwards on a network file
/// system; opening the parent first makes the name visible at once. The
/// caller opens a name only after the database says that it exists.
pub fn open_named(parent: &Path, name: &str) -> io::Result<File> {
    open_named_with(parent, name, std::fs::OpenOptions::new().read(true))
}

/// [`open_named`] with the caller's way to open the name.
pub fn open_named_with(
    parent: &Path,
    name: &str,
    options: &std::fs::OpenOptions,
) -> io::Result<File> {
    if !is_one_name(name) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("`{name}` is not one name in a directory"),
        ));
    }
    // The parent first, and held open while the name is opened.
    let held = File::open(parent)?;
    let opened = options.open(parent.join(name));
    drop(held);
    opened
}

/// [`open_named_with`] for a name that need not be UTF-8.
pub fn open_named_os(
    parent: &Path,
    name: &std::ffi::OsStr,
    options: &std::fs::OpenOptions,
) -> io::Result<File> {
    use std::os::unix::ffi::OsStrExt;
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes == b"." || bytes == b".." || bytes.contains(&b'/') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("`{}` is not one name in a directory", name.to_string_lossy()),
        ));
    }
    // The parent first, and held open while the name is opened.
    let held = File::open(parent)?;
    let opened = options.open(parent.join(name));
    drop(held);
    opened
}

// ---------------------------------------------------------------------
// The pool of this process.

static POOL: Mutex<Option<Guarded>> = Mutex::new(None);

/// Makes `guarded` the pool of this process: the one that [`pool`]
/// gives, and so the one that the executor, the deployer and the proxy
/// make their calls on the data directory with ([`files`]). A Hub does
/// this once when it starts, with the limit of its database's kind. A
/// later one takes the place of the one before.
pub fn install(guarded: Guarded) {
    *locked(&POOL) = Some(guarded);
}

/// The pool of this process. Before a Hub has installed its own it is a
/// pool without a time limit, as on SQLite: a command or a test that
/// works on a directory fails nothing that succeeded before.
pub fn pool() -> Guarded {
    locked(&POOL)
        .get_or_insert_with(|| Guarded::new(None))
        .clone()
}

/// Whether the data directory of this process's Hub answers. Reads
/// memory only.
pub fn state() -> StorageState {
    pool().state()
}

/// Calls on the data directory, each one small operation in a guarded
/// thread of this process's pool ([`pool`]).
///
/// The executor, the deployer and the proxy do their work on the data
/// directory with these and with nothing else, so that a directory that
/// stands still makes a call fail with [`Stuck`] (an error of the kind
/// `TimedOut`) after the pool's limit, and never holds a thread that
/// serves requests. A test reads their source for an open made any
/// other way.
///
/// Each function waits in the caller's thread, at most the pool's limit.
/// A task calls them from a thread that may wait
/// (`tokio::task::spawn_blocking`). The caller holds no lock that others
/// wait for.
pub mod files {
    use super::{Stuck, open_named_os, pool};
    use std::ffi::OsString;
    use std::fs::{File, FileType, Metadata, OpenOptions};
    use std::io;
    use std::os::unix::fs::FileExt;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    /// The most bytes one call reads or one listing names.
    pub const CHUNK: usize = 1024 * 1024;

    /// Whether `error` says that the directory did not answer in time.
    pub fn is_stuck(error: &io::Error) -> bool {
        error.kind() == io::ErrorKind::TimedOut
            && error.get_ref().is_some_and(|inner| inner.is::<Stuck>())
    }

    /// One call of the caller's own: `work` must be one small operation.
    pub fn call<T, F>(work: F) -> io::Result<T>
    where
        T: Send + 'static,
        F: FnOnce() -> io::Result<T> + Send + 'static,
    {
        pool().call(work).unwrap_or_else(|stuck| Err(stuck.into()))
    }

    fn parts(path: &Path) -> io::Result<(PathBuf, OsString)> {
        match (path.parent(), path.file_name()) {
            (Some(parent), Some(name)) => {
                let parent = if parent.as_os_str().is_empty() {
                    PathBuf::from(".")
                } else {
                    parent.to_owned()
                };
                Ok((parent, name.to_owned()))
            }
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("`{}` names no file in a directory", path.display()),
            )),
        }
    }

    /// Opens `path` for reading, its parent directory first (C69).
    pub fn open(path: &Path) -> io::Result<File> {
        let mut options = OpenOptions::new();
        options.read(true);
        open_with(path, &options)
    }

    /// Opens `path` the caller's way, its parent directory first (C69).
    pub fn open_with(path: &Path, options: &OpenOptions) -> io::Result<File> {
        let (parent, name) = parts(path)?;
        let options = options.clone();
        call(move || open_named_os(&parent, &name, &options))
    }

    pub fn metadata(path: &Path) -> io::Result<Metadata> {
        let path = path.to_owned();
        call(move || std::fs::metadata(path))
    }

    pub fn symlink_metadata(path: &Path) -> io::Result<Metadata> {
        let path = path.to_owned();
        call(move || std::fs::symlink_metadata(path))
    }

    /// Whether `path` is a directory. A directory that does not answer
    /// is an error, not "no".
    pub fn is_dir(path: &Path) -> io::Result<bool> {
        match metadata(path) {
            Ok(meta) => Ok(meta.is_dir()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    pub fn metadata_of(file: &Arc<File>) -> io::Result<Metadata> {
        let file = Arc::clone(file);
        call(move || file.metadata())
    }

    /// Reads at most `max` bytes, and at most [`CHUNK`], of `file` from
    /// `offset`. An empty answer is the end of the file.
    pub fn read_at(file: &Arc<File>, offset: u64, max: usize) -> io::Result<Vec<u8>> {
        let file = Arc::clone(file);
        call(move || {
            let mut chunk = vec![0u8; max.min(CHUNK)];
            let read = file.read_at(&mut chunk, offset)?;
            chunk.truncate(read);
            Ok(chunk)
        })
    }

    /// The whole of the file at `path`, read in calls of [`CHUNK`] at
    /// most; refused when it is longer than `limit`.
    pub fn read(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
        let file = Arc::new(open(path)?);
        let mut all = Vec::new();
        loop {
            let chunk = read_at(&file, all.len() as u64, CHUNK)?;
            if chunk.is_empty() {
                return Ok(all);
            }
            all.extend_from_slice(&chunk);
            if all.len() as u64 > limit {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("`{}` is longer than {limit} bytes", path.display()),
                ));
            }
        }
    }

    /// Writes all of `bytes` to `file` where it stands (at its end, for
    /// a file opened for appending), in one write where the system
    /// takes it in one.
    pub fn write_all(file: &Arc<File>, bytes: Vec<u8>) -> io::Result<()> {
        let file = Arc::clone(file);
        call(move || io::Write::write_all(&mut &*file, &bytes))
    }

    /// Syncs the file's content and its facts to the storage.
    pub fn sync(file: &Arc<File>) -> io::Result<()> {
        let file = Arc::clone(file);
        call(move || file.sync_all())
    }

    pub fn set_len(file: &Arc<File>, len: u64) -> io::Result<()> {
        let file = Arc::clone(file);
        call(move || file.set_len(len))
    }

    pub fn rename(from: &Path, to: &Path) -> io::Result<()> {
        let (from, to) = (from.to_owned(), to.to_owned());
        call(move || std::fs::rename(from, to))
    }

    pub fn remove_file(path: &Path) -> io::Result<()> {
        let path = path.to_owned();
        call(move || std::fs::remove_file(path))
    }

    pub fn remove_dir(path: &Path) -> io::Result<()> {
        let path = path.to_owned();
        call(move || std::fs::remove_dir(path))
    }

    /// Makes the directory `path` and those above it that are missing.
    pub fn create_dir_all(path: &Path) -> io::Result<()> {
        let path = path.to_owned();
        call(move || std::fs::create_dir_all(path))
    }

    /// The names in the directory `path` with what each is, at most
    /// [`CHUNK`] / 256 of them in one call; a longer directory is an
    /// error.
    pub fn names(path: &Path) -> io::Result<Vec<(OsString, FileType)>> {
        let path = path.to_owned();
        call(move || {
            let mut out = Vec::new();
            for entry in std::fs::read_dir(&path)? {
                let entry = entry?;
                out.push((entry.file_name(), entry.file_type()?));
                if out.len() > CHUNK / 256 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("`{}` holds too many names", path.display()),
                    ));
                }
            }
            Ok(out)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;

    fn small(threads: usize) -> Tuning {
        Tuning {
            threads,
            stuck_after: Duration::from_millis(1500),
            idle_for: Duration::from_secs(30),
        }
    }

    const SHORT: Option<Duration> = Some(Duration::from_millis(100));

    fn until(what: impl Fn() -> bool) -> bool {
        let began = Instant::now();
        while began.elapsed() < Duration::from_secs(10) {
            if what() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    #[test]
    fn a_call_gives_its_result_and_a_thread_is_used_again() {
        let pool = Guarded::new(Some(Duration::from_secs(10)));
        assert_eq!(pool.threads(), 0, "no thread before the first call");
        for n in 0..50 {
            assert_eq!(pool.call(move || n * 2), Ok(n * 2));
        }
        assert_eq!(
            pool.most_threads(),
            1,
            "one call at a time needs one thread"
        );
        assert_eq!(pool.state(), StorageState::Answers);
    }

    /// "Sixteen threads and no more": with every thread stuck a further
    /// call fails at once and makes no thread.
    #[test]
    fn sixteen_threads_at_most_and_a_call_is_refused_at_once_when_all_are_stuck() {
        let limit = Duration::from_secs(1);
        let pool = Guarded::tuned(Some(limit), Tuning::default());
        let (release, held) = mpsc::channel::<()>();
        let held = Arc::new(Mutex::new(held));
        let entered = Arc::new(AtomicUsize::new(0));
        let mut callers = Vec::new();
        // More callers than threads, all at one time.
        for _ in 0..40 {
            let pool = pool.clone();
            let held = Arc::clone(&held);
            let entered = Arc::clone(&entered);
            callers.push(std::thread::spawn(move || {
                pool.call(move || {
                    entered.fetch_add(1, Ordering::SeqCst);
                    // Stands still until the test lets go.
                    let _ = locked(&held).recv();
                })
            }));
        }
        for caller in callers {
            assert_eq!(caller.join().unwrap(), Err(Stuck { at_once: false }));
        }
        assert_eq!(pool.threads(), THREADS);
        assert_eq!(pool.most_threads(), THREADS);
        assert_eq!(pool.stuck_threads(), THREADS);
        assert_eq!(entered.load(Ordering::SeqCst), THREADS);
        // A further call: at once, and no thread is made.
        let began = Instant::now();
        let ran = Arc::new(AtomicBool::new(false));
        let theirs = Arc::clone(&ran);
        let answer = pool.call(move || theirs.store(true, Ordering::SeqCst));
        assert_eq!(answer, Err(Stuck { at_once: true }));
        assert!(began.elapsed() < limit / 2, "at once, not at the limit");
        assert_eq!(pool.threads(), THREADS);
        assert!(!ran.load(Ordering::SeqCst));
        // The directory answers again: the threads come back and work.
        drop(release);
        assert!(until(|| pool.stuck_threads() == 0));
        assert_eq!(pool.call(|| 7), Ok(7));
        assert_eq!(pool.most_threads(), THREADS);
    }

    #[test]
    fn an_abandoned_call_is_not_waited_for_and_its_thread_comes_back() {
        let pool = Guarded::tuned(SHORT, small(2));
        let (release, held) = mpsc::channel::<()>();
        let finished = Arc::new(AtomicBool::new(false));
        let theirs = Arc::clone(&finished);
        let began = Instant::now();
        let answer = pool.call(move || {
            let _ = held.recv();
            theirs.store(true, Ordering::SeqCst);
        });
        assert_eq!(answer, Err(Stuck { at_once: false }));
        // The caller got its answer at the limit, not at the call's end.
        assert!(began.elapsed() < Duration::from_secs(5));
        assert!(!finished.load(Ordering::SeqCst));
        assert_eq!(pool.stuck_threads(), 1);
        assert_eq!(pool.threads(), 1);
        // The other thread still works.
        assert_eq!(pool.call(|| 1), Ok(1));
        // The abandoned work ends later, and its thread takes work again.
        drop(release);
        assert!(until(|| finished.load(Ordering::SeqCst)));
        assert!(until(|| pool.stuck_threads() == 0));
        assert_eq!(pool.threads(), 2);
    }

    #[test]
    fn a_call_that_waits_for_a_thread_past_its_limit_never_runs() {
        let pool = Guarded::tuned(None, small(1));
        let (release, held) = mpsc::channel::<()>();
        let long = {
            let pool = pool.clone();
            std::thread::spawn(move || pool.call(move || held.recv().is_ok()))
        };
        assert!(until(|| pool.threads() == 1));
        let ran = Arc::new(AtomicBool::new(false));
        let theirs = Arc::clone(&ran);
        let answer = pool.run(SHORT, move || theirs.store(true, Ordering::SeqCst));
        assert_eq!(answer, Err(Stuck { at_once: false }));
        // It was taken out of the queue: no thread is stuck in it.
        assert_eq!(pool.stuck_threads(), 0);
        release.send(()).unwrap();
        assert_eq!(long.join().unwrap(), Ok(true));
        assert_eq!(pool.call(|| 3), Ok(3));
        assert!(!ran.load(Ordering::SeqCst));
    }

    /// On SQLite: no limit.
    #[test]
    fn without_a_limit_a_slow_call_succeeds_and_nothing_is_stuck() {
        let pool = Guarded::tuned(None, small(2));
        let answer = pool.call(|| {
            // Longer than the limit and the "stuck after" of the tests.
            std::thread::sleep(Duration::from_millis(1800));
            5
        });
        assert_eq!(answer, Ok(5));
        assert_eq!(pool.stuck_threads(), 0);
        assert_eq!(pool.state(), StorageState::Answers);
        assert_eq!(pool.unanswered_for(), None);
    }

    #[test]
    fn the_directory_is_stuck_after_its_time_and_answers_from_the_first_answer() {
        let pool = Guarded::tuned(SHORT, small(4));
        let (release, held) = mpsc::channel::<()>();
        assert_eq!(
            pool.call(move || held.recv().is_ok()),
            Err(Stuck { at_once: false })
        );
        // Abandoned, and not yet stuck for the time.
        assert_eq!(pool.state(), StorageState::Answers);
        assert!(pool.unanswered_for().is_some());
        assert!(until(|| pool.state() == StorageState::Stuck));
        assert!(pool.unanswered_for().unwrap() >= Duration::from_millis(1500));
        // The late return of the abandoned call is not an answer in time.
        drop(release);
        assert!(until(|| pool.stuck_threads() == 0));
        assert_eq!(pool.state(), StorageState::Stuck);
        // The first call that is answered in time: it answers again.
        assert_eq!(pool.call(|| 1), Ok(1));
        assert_eq!(pool.state(), StorageState::Answers);
        assert_eq!(pool.unanswered_for(), None);
    }

    #[test]
    fn a_thread_without_work_ends() {
        let pool = Guarded::tuned(
            SHORT,
            Tuning {
                threads: 4,
                stuck_after: Duration::from_secs(30),
                idle_for: Duration::from_millis(50),
            },
        );
        assert_eq!(pool.call(|| 1), Ok(1));
        assert!(until(|| pool.threads() == 0));
        assert_eq!(pool.call(|| 2), Ok(2));
    }

    #[test]
    fn a_panic_in_the_work_is_the_callers() {
        let pool = Guarded::new(None);
        let theirs = pool.clone();
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            theirs.call(|| panic!("the work failed"))
        }));
        assert!(caught.is_err());
        // The thread lives on.
        assert_eq!(pool.call(|| 4), Ok(4));
        assert_eq!(pool.most_threads(), 1);
    }

    #[test]
    fn a_try_every_ten_seconds_while_stuck_and_never_two_at_once() {
        let mut probing = Probing::new();
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        // While it answers: every five seconds.
        let first = probing
            .due(at(0), StorageState::Answers)
            .expect("due at once");
        assert!(probing.is_out());
        // The try before has not returned: none, however late.
        assert!(probing.due(at(60), StorageState::Answers).is_none());
        assert!(probing.due(at(60), StorageState::Stuck).is_none());
        drop(first);
        assert!(!probing.is_out());
        let second = probing.due(at(61), StorageState::Stuck).expect("due");
        drop(second);
        // While stuck: not before ten seconds have passed.
        assert!(probing.due(at(66), StorageState::Stuck).is_none());
        assert!(probing.due(at(70), StorageState::Stuck).is_none());
        let third = probing.due(at(71), StorageState::Stuck).expect("due");
        drop(third);
        // While it answers: five.
        assert!(probing.due(at(75), StorageState::Answers).is_none());
        assert!(probing.due(at(76), StorageState::Answers).is_some());
    }

    #[test]
    fn open_named_opens_a_name_in_its_parent() {
        let dir = std::env::temp_dir().join(format!(
            "openseat-open-named-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a"), b"content").unwrap();
        let mut text = String::new();
        io::Read::read_to_string(&mut open_named(&dir, "a").unwrap(), &mut text).unwrap();
        assert_eq!(text, "content");
        assert_eq!(
            open_named(&dir, "absent").unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        // Not a path: one name.
        for name in ["", ".", "..", "a/b", "../a"] {
            assert_eq!(
                open_named(&dir, name).unwrap_err().kind(),
                io::ErrorKind::InvalidInput,
                "{name}"
            );
        }
        // A parent that is absent fails at the parent.
        assert!(open_named(&dir.join("none"), "a").is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Read by test (C69): `open_named_with` opens the parent before the
    /// name.
    #[test]
    fn open_named_opens_the_parent_first() {
        let source = include_str!("shared.rs");
        let body = source
            .split("pub fn open_named_with(")
            .nth(1)
            .and_then(|rest| rest.split("\n}\n").next())
            .expect("the function is in this file");
        let parent = body.find("File::open(parent)").expect("opens the parent");
        let name = body
            .find("options.open(parent.join(name))")
            .expect("opens the name");
        assert!(parent < name, "the parent is opened first");
        assert!(
            body.find("drop(held)").expect("the parent is held") > name,
            "the parent stays open until the name is opened"
        );
    }

    #[test]
    fn what_is_set_runs_before_every_call_in_the_guarded_thread() {
        let pool = Guarded::tuned(None, small(2));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let theirs = Arc::clone(&seen);
        pool.set_before(move || {
            locked(&theirs).push(std::thread::current().name().map(str::to_owned));
        });
        // A second one is not taken.
        pool.set_before(|| panic!("only the first is kept"));
        for n in 0..3 {
            assert_eq!(pool.call(move || n), Ok(n));
        }
        let seen = locked(&seen);
        assert_eq!(seen.len(), 3);
        assert!(
            seen.iter()
                .all(|name| name.as_deref() == Some("openseat-guarded"))
        );
    }

    #[test]
    fn the_files_of_a_directory_are_worked_on_in_guarded_calls() {
        let dir = std::env::temp_dir().join(format!(
            "openseat-shared-files-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        files::create_dir_all(&dir.join("a/b")).unwrap();
        assert!(files::is_dir(&dir.join("a/b")).unwrap());
        assert!(!files::is_dir(&dir.join("a/none")).unwrap());
        let path = dir.join("a/file");
        let mut options = std::fs::OpenOptions::new();
        options.append(true).create(true);
        let file = Arc::new(files::open_with(&path, &options).unwrap());
        files::write_all(&file, b"one\n".to_vec()).unwrap();
        files::write_all(&file, b"two\n".to_vec()).unwrap();
        files::sync(&file).unwrap();
        assert_eq!(files::metadata_of(&file).unwrap().len(), 8);
        assert_eq!(files::read(&path, 100).unwrap(), b"one\ntwo\n");
        assert_eq!(
            files::read(&path, 4).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        let read = Arc::new(files::open(&path).unwrap());
        assert_eq!(files::read_at(&read, 4, 2).unwrap(), b"tw");
        assert!(files::read_at(&read, 8, 2).unwrap().is_empty());
        files::rename(&path, &dir.join("a/moved")).unwrap();
        let names: Vec<_> = files::names(&dir.join("a"))
            .unwrap()
            .into_iter()
            .map(|(name, kind)| (name.into_string().unwrap(), kind.is_dir()))
            .collect();
        assert_eq!(names.len(), 2);
        assert!(names.contains(&("b".to_owned(), true)));
        assert!(names.contains(&("moved".to_owned(), false)));
        assert_eq!(
            files::open(&path).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        files::remove_file(&dir.join("a/moved")).unwrap();
        files::remove_dir(&dir.join("a/b")).unwrap();
        // A name that is no name in a directory is refused before any
        // call.
        assert_eq!(
            files::open(Path::new("/")).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_call_on_a_pool_that_is_stuck_is_an_error_that_says_so() {
        let stuck: io::Error = Stuck { at_once: true }.into();
        assert!(files::is_stuck(&stuck));
        assert!(!files::is_stuck(&io::Error::from(io::ErrorKind::TimedOut)));
        assert!(!files::is_stuck(&io::Error::from(io::ErrorKind::NotFound)));
    }
}
