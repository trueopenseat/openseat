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
/// The most guarded threads in long work at one time (C128(2)): the
/// others are always there for the small calls.
pub const LONG_THREADS: usize = 8;
pub const CALL_LIMIT: Duration = Duration::from_secs(5);
/// After how long without an answer the directory counts as stuck (C74).
pub const STUCK_AFTER: Duration = Duration::from_secs(30);
/// How often a node whose directory is stuck tries one small write.
pub const PROBE_EVERY: Duration = Duration::from_secs(10);
/// How often a node whose directory answers tries one small write, so that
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
    /// The most threads in long work at one time ([`Guarded::start_long`]).
    pub long: usize,
    pub stuck_after: Duration,
    pub idle_for: Duration,
}

impl Default for Tuning {
    fn default() -> Self {
        Tuning {
            threads: THREADS,
            long: LONG_THREADS,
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
    /// Set when the call passed its limit without an answer: its
    /// thread, if one is in it, is counted as stuck until it returns.
    abandoned: bool,
    /// Set by a caller that dropped the answer before the limit
    /// (C128(1)): nobody waits for it, and that alone says nothing
    /// about the directory.
    dropped: bool,
    /// Set by the guarded thread when the work has returned.
    returned: bool,
    /// Set by the thread that keeps time, when the limit of an awaited
    /// call has passed without an answer.
    expired: bool,
    /// Who to wake with the answer of an awaited call.
    waker: Option<std::task::Waker>,
}

struct Job {
    id: u64,
    /// Long work: taken only while fewer than the tuning's `long`
    /// threads are in long work.
    long: bool,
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
    /// Threads in long work.
    long: usize,
    /// The most threads that lived at one time.
    most: usize,
    /// When the earliest call began that was not answered in time, since
    /// the last call that was.
    unanswered_since: Option<Instant>,
    /// What the guarded threads drop, outside this lock (C123(5)).
    unwanted: Vec<Unwanted>,
}

/// Something nobody wants any more, whose drop may wait on the
/// directory.
enum Unwanted {
    Job(#[allow(dead_code)] Job),
    Value(#[allow(dead_code)] Box<dyn Send + 'static>),
}

/// What the thread that keeps time has to do, and when.
struct Timer {
    due: Vec<(Instant, Box<dyn FnOnce() + Send + 'static>)>,
    running: bool,
}

struct Pool {
    limit: Option<Duration>,
    tuning: Tuning,
    state: Mutex<State>,
    work: Condvar,
    /// What runs at the start of every call, in the guarded thread; see
    /// [`Guarded::set_before`].
    before: OnceLock<Before>,
    timer: Mutex<Timer>,
    tick: Condvar,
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
                    long: 0,
                    most: 0,
                    unanswered_since: None,
                    unwanted: Vec::new(),
                }),
                timer: Mutex::new(Timer {
                    due: Vec::new(),
                    running: false,
                }),
                tick: Condvar::new(),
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

    /// Puts `work` in the queue and makes a thread for it when one is
    /// needed and allowed.
    fn enqueue<T, F>(&self, work: F) -> Result<(Arc<Call<T>>, u64), Stuck>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        self.enqueue_as(false, work)
    }

    /// Whether the threads in long work count as waiting on the
    /// directory (C128(2)): once a call has not been answered for the
    /// pool's limit. Long work has no limit of its own, so by itself it
    /// never shows that the directory stands still; a small call does.
    fn long_counts(&self, state: &State) -> bool {
        match (self.pool.limit, state.unanswered_since) {
            (Some(limit), Some(since)) => since.elapsed() >= limit,
            _ => false,
        }
    }

    fn enqueue_as<T, F>(&self, long: bool, work: F) -> Result<(Arc<Call<T>>, u64), Stuck>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        let call = Arc::new(Call {
            slot: Mutex::new(Slot {
                result: None,
                abandoned: false,
                dropped: false,
                returned: false,
                expired: false,
                waker: None,
            }),
            done: Condvar::new(),
        });
        let mut state = locked(&self.pool.state);
        let unanswered = self.long_counts(&state);
        let waiting = state.stuck + if unanswered { state.long } else { 0 };
        if waiting >= self.pool.tuning.threads || (long && unanswered) {
            // Every thread waits on the directory: no thread is made.
            // And no long work is begun on a directory that does not
            // answer: it would hold its thread for the whole outage.
            return Err(Stuck { at_once: true });
        }
        let id = state.next;
        state.next += 1;
        let theirs = Arc::clone(&call);
        let pool = Arc::clone(&self.pool);
        state.queue.push_back(Job {
            id,
            long,
            run: Box::new(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    if let Some(before) = pool.before.get() {
                        before();
                    }
                    work()
                }));
                // The call's lock, then the pool's, as everywhere. The
                // pool knows that the thread is free before the caller
                // knows the result.
                let mut slot = locked(&theirs.slot);
                let mut unwanted = None;
                {
                    let mut state = locked(&pool.state);
                    state.working -= 1;
                    if long {
                        state.long -= 1;
                        // Long work that waited for this place.
                        pool.work.notify_all();
                    }
                    slot.returned = true;
                    if slot.abandoned {
                        // The stuck thread has returned: it takes work
                        // again.
                        state.stuck -= 1;
                        unwanted = Some(result);
                    } else {
                        // Answered in time, also when its caller has
                        // gone meanwhile.
                        state.unanswered_since = None;
                        if slot.dropped {
                            unwanted = Some(result);
                        } else {
                            slot.result = Some(result);
                        }
                    }
                }
                let waker = slot.waker.take();
                drop(slot);
                // Nobody waits for the answer of a call that was given
                // up: what it holds, an open file perhaps, is closed
                // here, in the guarded thread and under no lock.
                drop(unwanted);
                theirs.done.notify_all();
                if let Some(waker) = waker {
                    waker.wake();
                }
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
                // Never joined: a thread that waits on a mount that does
                // not answer cannot be waited for.
                Ok(_detached) => {
                    state.threads += 1;
                    state.most = state.most.max(state.threads);
                }
                Err(_) if state.threads > 0 => {}
                Err(_) => {
                    // No thread at all will take it. The job is the
                    // caller's own, with nothing opened yet.
                    let own = take_job(&mut state, id);
                    drop(state);
                    drop(own);
                    return Err(Stuck { at_once: true });
                }
            }
        }
        self.pool.work.notify_one();
        Ok((call, id))
    }

    /// Gives up the call `id`, with its slot locked. The order of the
    /// two locks is this one everywhere: the call's, then the pool's.
    ///
    /// A job that still waits in the queue is taken out and handed to
    /// the guarded threads to be dropped (C123(5)): what its closure
    /// owns may be an open file, and closing a file on a mount that does
    /// not answer may never return. So it is dropped neither under the
    /// pool's lock, which every reader of the state takes, nor in the
    /// caller's thread.
    fn abandon<T>(&self, slot: &mut Slot<T>, id: u64, began: Instant) {
        slot.abandoned = true;
        slot.waker = None;
        let mut state = locked(&self.pool.state);
        match take_job(&mut state, id) {
            Some(job) => {
                state.unwanted.push(Unwanted::Job(job));
                self.pool.work.notify_one();
            }
            // A thread is in the call, and stays there.
            None => state.stuck += 1,
        }
        state.unanswered_since.get_or_insert(began);
    }

    /// The caller of the call `id` has gone before the limit, with the
    /// slot locked (C128(1)). That is the caller giving up, not the
    /// directory failing: the time since which the directory has not
    /// answered is not set, and the thread is not counted as stuck. A
    /// call that then passes its limit without returning is counted by
    /// the thread that keeps time ([`Guarded::start`]); a call without
    /// a limit never is. A job that still waits in the queue is taken
    /// out, as in [`Guarded::abandon`].
    fn let_go<T>(&self, slot: &mut Slot<T>, id: u64) {
        slot.dropped = true;
        slot.waker = None;
        let mut state = locked(&self.pool.state);
        if let Some(job) = take_job(&mut state, id) {
            // It never ran and never will: nothing is left to count.
            slot.returned = true;
            state.unwanted.push(Unwanted::Job(job));
            self.pool.work.notify_one();
        }
    }

    /// Runs `work` in a guarded thread and waits for it in the caller's
    /// thread, `limit` at most; `None` waits without an end. The time a
    /// call waits for a free thread counts. A call that passes its limit
    /// is abandoned: `work` may still run to its end later, and nothing
    /// waits for it. `work` must be one small operation and must hold no
    /// lock that others wait for. A panic in `work` is the caller's.
    ///
    /// A task does not call this: it would hold a thread of its runtime.
    /// It awaits [`Guarded::start`].
    pub fn run<T, F>(&self, limit: Option<Duration>, work: F) -> Result<T, Stuck>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        let began = Instant::now();
        let (call, id) = self.enqueue(work)?;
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
        self.abandon(&mut slot, id, began);
        Err(Stuck { at_once: false })
    }

    /// Puts `work` in a guarded thread and gives its answer as a future
    /// (C123(3)). The answer comes from the guarded threads alone: no
    /// thread of the caller's runtime waits for it, so work elsewhere
    /// that fills such threads cannot keep a guarded call from running
    /// or from being given up. `limit` is counted from this call by a
    /// thread of the pool that only keeps time and never touches the
    /// directory. A future that is dropped before its answer lets the
    /// call go: it counts as not answered only if it then passes its
    /// limit without returning (C128(1)).
    pub fn start<T, F>(&self, limit: Option<Duration>, work: F) -> Answer<T>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        let began = Instant::now();
        let Ok((call, id)) = self.enqueue(work) else {
            return Answer {
                pool: self.clone(),
                call: None,
                id: 0,
                began,
            };
        };
        if let Some(limit) = limit {
            let theirs = Arc::downgrade(&call);
            let pool = Arc::downgrade(&self.pool);
            let timed = self.at(
                began + limit,
                Box::new(move || {
                    let Some(call) = theirs.upgrade() else {
                        return;
                    };
                    let mut slot = locked(&call.slot);
                    if slot.returned || slot.abandoned {
                        return;
                    }
                    if slot.dropped {
                        // Its caller went earlier, and the work is
                        // still in its thread past the limit: now the
                        // directory has not answered.
                        slot.abandoned = true;
                        if let Some(pool) = pool.upgrade() {
                            let mut state = locked(&pool.state);
                            state.stuck += 1;
                            state.unanswered_since.get_or_insert(began);
                        }
                        return;
                    }
                    if slot.result.is_none() {
                        slot.expired = true;
                        let waker = slot.waker.take();
                        drop(slot);
                        if let Some(waker) = waker {
                            waker.wake();
                        }
                    }
                }),
            );
            if !timed {
                // Nothing would ever give the call up.
                self.abandon(&mut locked(&call.slot), id, began);
                return Answer {
                    pool: self.clone(),
                    call: None,
                    id: 0,
                    began,
                };
            }
        }
        Answer {
            pool: self.clone(),
            call: Some(call),
            id,
            began,
        }
    }

    /// Puts a piece of long work in a guarded thread: a tree removed
    /// or measured, a whole file read (C128(2)). It has no limit of
    /// time, and so it has a bound of its own: at most the tuning's
    /// `long` threads ([`LONG_THREADS`]) are in long work, and more of
    /// it waits its turn, so that the small calls always find a thread.
    /// While a call has not been answered for the pool's limit, no long
    /// work is begun (the answer is [`Stuck`] at once), and the threads
    /// in long work count as waiting on the directory for the rule that
    /// a call fails at once when every thread waits.
    pub fn start_long<T, F>(&self, work: F) -> Answer<T>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        let began = Instant::now();
        match self.enqueue_as(true, work) {
            Ok((call, id)) => Answer {
                pool: self.clone(),
                call: Some(call),
                id,
                began,
            },
            Err(_) => Answer {
                pool: self.clone(),
                call: None,
                id: 0,
                began,
            },
        }
    }

    /// How many threads are in long work now.
    pub fn long_threads(&self) -> usize {
        locked(&self.pool.state).long
    }

    /// [`Guarded::start`] with this pool's limit.
    pub fn answer<T, F>(&self, work: F) -> Answer<T>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        self.start(self.pool.limit, work)
    }

    /// Has `expire` run at `when`, in the pool's thread that keeps time.
    /// False when there is no such thread and none can be made.
    fn at(&self, when: Instant, expire: Box<dyn FnOnce() + Send + 'static>) -> bool {
        let mut timer = locked(&self.pool.timer);
        if !timer.running {
            let pool = Arc::clone(&self.pool);
            let made = std::thread::Builder::new()
                .name("openseat-timer".to_owned())
                .spawn(move || keep_time(&pool));
            if made.is_err() {
                return false;
            }
            timer.running = true;
        }
        timer.due.push((when, expire));
        drop(timer);
        self.pool.tick.notify_one();
        true
    }

    /// Has `value` dropped in a guarded thread, without waiting for it.
    /// An open file of the data directory is closed this way: a close on
    /// a mount that does not answer may never return, and must not hold
    /// a thread that serves requests.
    pub fn drop_in_pool<V: Send + 'static>(&self, value: V) {
        let mut state = locked(&self.pool.state);
        state.unwanted.push(Unwanted::Value(Box::new(value)));
        if state.threads == state.working && state.threads < self.pool.tuning.threads {
            let pool = Arc::clone(&self.pool);
            let made = std::thread::Builder::new()
                .name("openseat-guarded".to_owned())
                .spawn(move || worker(&pool));
            if made.is_ok() {
                state.threads += 1;
                state.most = state.most.max(state.threads);
            }
        }
        drop(state);
        self.pool.work.notify_one();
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

/// Takes the job `id` out of the queue, if it still waits there.
fn take_job(state: &mut State, id: u64) -> Option<Job> {
    let at = state.queue.iter().position(|job| job.id == id)?;
    state.queue.remove(at)
}

fn worker(pool: &Arc<Pool>) {
    loop {
        let (job, unwanted) = {
            let mut state = locked(&pool.state);
            loop {
                let unwanted = std::mem::take(&mut state.unwanted);
                // The first job that may run now: long work only while
                // it has a place (C128(2)).
                let may_long = state.long < pool.tuning.long;
                let next = state.queue.iter().position(|job| !job.long || may_long);
                if let Some(job) = next.and_then(|at| state.queue.remove(at)) {
                    state.working += 1;
                    if job.long {
                        state.long += 1;
                    }
                    break (Some(job), unwanted);
                }
                if !unwanted.is_empty() {
                    // Dropping may wait on the directory as a call does.
                    state.working += 1;
                    break (None, unwanted);
                }
                let (woken, timeout) = pool
                    .work
                    .wait_timeout(state, pool.tuning.idle_for)
                    .unwrap_or_else(|e| e.into_inner());
                state = woken;
                if timeout.timed_out() && state.queue.is_empty() && state.unwanted.is_empty() {
                    state.threads -= 1;
                    return;
                }
            }
        };
        // Outside the pool's lock.
        drop(unwanted);
        match job {
            Some(job) => (job.run)(),
            None => locked(&pool.state).working -= 1,
        }
    }
}

/// The thread of a pool that keeps time for the calls that are awaited
/// ([`Guarded::start`]). It never touches the directory, so it is not
/// one of the guarded threads and is not counted among them.
fn keep_time(pool: &Arc<Pool>) {
    let mut timer = locked(&pool.timer);
    loop {
        let now = Instant::now();
        let mut due = Vec::new();
        let mut at = 0;
        while at < timer.due.len() {
            if timer.due[at].0 <= now {
                due.push(timer.due.swap_remove(at).1);
            } else {
                at += 1;
            }
        }
        if !due.is_empty() {
            drop(timer);
            for expire in due {
                expire();
            }
            timer = locked(&pool.timer);
            continue;
        }
        let next = timer.due.iter().map(|(when, _)| *when).min();
        let wait = match next {
            Some(when) => when.saturating_duration_since(now),
            None => pool.tuning.idle_for,
        };
        let (woken, timeout) = pool
            .tick
            .wait_timeout(timer, wait)
            .unwrap_or_else(|e| e.into_inner());
        timer = woken;
        if next.is_none() && timeout.timed_out() && timer.due.is_empty() {
            timer.running = false;
            return;
        }
    }
}

/// The answer of a call that [`Guarded::start`] put in a guarded thread.
/// It is a future that needs no runtime of its own kind.
#[must_use = "a call whose answer is dropped is given up"]
pub struct Answer<T: Send + 'static> {
    pool: Guarded,
    /// `None` when the call was refused at once, and after the answer.
    call: Option<Arc<Call<T>>>,
    id: u64,
    began: Instant,
}

impl<T: Send + 'static> Unpin for Answer<T> {}

impl<T: Send + 'static> std::fmt::Debug for Answer<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Answer").field("id", &self.id).finish()
    }
}

impl<T: Send + 'static> std::future::Future for Answer<T> {
    type Output = Result<T, Stuck>;

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        use std::task::Poll;
        let Some(call) = self.call.clone() else {
            return Poll::Ready(Err(Stuck { at_once: true }));
        };
        let mut slot = locked(&call.slot);
        if let Some(result) = slot.result.take() {
            drop(slot);
            self.call = None;
            return match result {
                Ok(value) => Poll::Ready(Ok(value)),
                Err(panic) => std::panic::resume_unwind(panic),
            };
        }
        if slot.expired {
            self.pool.abandon(&mut slot, self.id, self.began);
            drop(slot);
            self.call = None;
            return Poll::Ready(Err(Stuck { at_once: false }));
        }
        slot.waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

impl<T: Send + 'static> Drop for Answer<T> {
    fn drop(&mut self) {
        // Dropped before its answer: nobody waits for the call.
        if let Some(call) = self.call.take() {
            let mut slot = locked(&call.slot);
            match slot.result.take() {
                // Answered, and not read: what it holds is closed by a
                // guarded thread.
                Some(Ok(value)) => {
                    drop(slot);
                    self.pool.drop_in_pool(value);
                }
                Some(Err(_panic)) => {}
                None if slot.returned => {}
                None => self.pool.let_go(&mut slot, self.id),
            }
        }
    }
}

/// When the next small write is tried (C74): every [`PROBE_EVERY`] while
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
            format!(
                "`{}` is not one name in a directory",
                name.to_string_lossy()
            ),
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

/// Looks at the directory for the volumes of galaxies
/// (`storage.volumes_dir`), which may be on a file system of its own: one
/// that does not answer there says nothing about the data directory, and
/// takes none of its threads.
pub mod volumes {
    use super::{Guarded, Stuck, Tuning};
    use std::io;
    use std::sync::OnceLock;
    use std::time::Duration;

    /// How long a look has.
    pub const LIMIT: Duration = Duration::from_secs(5);

    /// The guarded threads that look. Cloning gives the same ones.
    #[derive(Clone, Debug)]
    pub struct Looks(Guarded);

    impl Looks {
        /// Two threads, and `limit` for each look.
        pub fn new(limit: Duration) -> Looks {
            Looks(Guarded::tuned(
                Some(limit),
                Tuning {
                    threads: 2,
                    long: 1,
                    ..Tuning::default()
                },
            ))
        }

        /// The ones of this process, with [`LIMIT`].
        pub fn of_process() -> Looks {
            static LOOKS: OnceLock<Looks> = OnceLock::new();
            LOOKS.get_or_init(|| Looks::new(LIMIT)).clone()
        }

        /// The threads, for a test that lets the file system stand still
        /// ([`Guarded::set_before`]).
        pub fn threads(&self) -> &Guarded {
            &self.0
        }

        /// Runs `work`, a look or another small operation in the directory.
        /// When it does not answer in time, or while every thread waits on
        /// it, the answer is an error of the kind `TimedOut` that says so.
        pub async fn look<T, F>(&self, work: F) -> io::Result<T>
        where
            T: Send + 'static,
            F: FnOnce() -> io::Result<T> + Send + 'static,
        {
            self.0
                .answer(work)
                .await
                .unwrap_or_else(|stuck| Err(late(stuck)))
        }
    }

    fn late(stuck: Stuck) -> io::Error {
        let why = if stuck.at_once {
            "its file system does not answer: earlier looks at it still wait"
        } else {
            "its file system did not answer in time"
        };
        io::Error::new(io::ErrorKind::TimedOut, why)
    }

    /// [`Looks::look`] in the threads of this process.
    pub async fn look<T, F>(work: F) -> io::Result<T>
    where
        T: Send + 'static,
        F: FnOnce() -> io::Result<T> + Send + 'static,
    {
        Looks::of_process().look(work).await
    }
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

    /// The gate of `hub.lock` (stage 6, C89), asked at the issue of every
    /// call of this module: while the lock of the Hub of this process
    /// was not confirmed within its window, or is lost, no call on the
    /// data directory begins. A call already in a guarded thread is not
    /// stopped (M5: the operator's fencing of a former host closes that).
    /// Without a Hub that holds the lock (a command, a Hub without a
    /// `kubernetes` backend) every call begins.
    fn fenced() -> io::Result<()> {
        crate::fence::check_installed().map_err(|shut| io::Error::other(Shut(shut)))
    }

    /// The gate for work on the data directory that does not go through
    /// this module's calls (a tree removed or copied by its own thread):
    /// it asks the gate of `hub.lock` the same way. Such work asks at its
    /// issue and again as the first thing its thread does, when the work
    /// begins.
    pub fn gate() -> io::Result<()> {
        fenced()
    }

    /// Why a call on the data directory was not begun: the gate of
    /// `hub.lock` is shut ([`is_shut`]).
    #[derive(Debug)]
    pub struct Shut(pub crate::fence::Shut);

    impl std::fmt::Display for Shut {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "nothing on the data directory is begun: {}", self.0)
        }
    }

    impl std::error::Error for Shut {}

    /// Whether `error` says that the call was not begun because the gate
    /// of `hub.lock` is shut.
    pub fn is_shut(error: &io::Error) -> bool {
        error.get_ref().is_some_and(|inner| inner.is::<Shut>())
    }

    /// Whether `error` says that the directory did not answer in time.
    pub fn is_stuck(error: &io::Error) -> bool {
        error.kind() == io::ErrorKind::TimedOut
            && error.get_ref().is_some_and(|inner| inner.is::<Stuck>())
    }

    /// One call of the caller's own, awaited: `work` must be one small
    /// operation. No thread of the caller's runtime waits (C123(3)).
    pub async fn call<T, F>(work: F) -> io::Result<T>
    where
        T: Send + 'static,
        F: FnOnce() -> io::Result<T> + Send + 'static,
    {
        fenced()?;
        // A job that waited for a thread asks again when it begins: the
        // window may have closed while it waited.
        pool()
            .answer(move || {
                fenced()?;
                work()
            })
            .await
            .unwrap_or_else(|stuck| Err(stuck.into()))
    }

    /// A piece of long work on the data directory: a tree removed,
    /// measured or copied, a whole file read. It runs in a guarded
    /// thread without the limit of one call, and the caller waits until
    /// it is done. It has a bound of its own ([`Guarded::start_long`]):
    /// at most [`LONG_THREADS`](super::LONG_THREADS) at a time, none
    /// begun while the directory does not answer.
    ///
    /// It is for work that a later piece of the plan (5.2b2) decides
    /// from the database; new code makes small calls.
    pub async fn long<T, F>(work: F) -> io::Result<T>
    where
        T: Send + 'static,
        F: FnOnce() -> io::Result<T> + Send + 'static,
    {
        fenced()?;
        pool()
            .start_long(move || {
                fenced()?;
                work()
            })
            .await
            .unwrap_or_else(|stuck| Err(stuck.into()))
    }

    /// [`call`] for code that is not a task: it waits in the caller's
    /// thread, at most the pool's limit.
    pub fn call_blocking<T, F>(work: F) -> io::Result<T>
    where
        T: Send + 'static,
        F: FnOnce() -> io::Result<T> + Send + 'static,
    {
        fenced()?;
        pool()
            .call(move || {
                fenced()?;
                work()
            })
            .unwrap_or_else(|stuck| Err(stuck.into()))
    }

    /// An open file of the data directory. It is closed by a guarded
    /// thread when the last copy goes: a close on a mount that does not
    /// answer may never return (C123(5)).
    #[derive(Clone, Debug)]
    pub struct Handle(Arc<Closing>);

    #[derive(Debug)]
    struct Closing(Option<File>);

    impl Drop for Closing {
        fn drop(&mut self) {
            if let Some(file) = self.0.take() {
                pool().drop_in_pool(file);
            }
        }
    }

    impl Handle {
        pub fn new(file: File) -> Handle {
            Handle(Arc::new(Closing(Some(file))))
        }

        /// The file, for the work of a guarded call.
        pub fn file(&self) -> &File {
            // Only `drop` takes it out.
            self.0.0.as_ref().expect("an open file")
        }

        pub async fn metadata(&self) -> io::Result<Metadata> {
            let file = self.clone();
            call(move || file.file().metadata()).await
        }

        /// Reads at most `max` bytes, and at most [`CHUNK`], from
        /// `offset`. An empty answer is the end of the file.
        pub async fn read_at(&self, offset: u64, max: usize) -> io::Result<Vec<u8>> {
            let file = self.clone();
            call(move || {
                let mut chunk = vec![0u8; max.min(CHUNK)];
                let read = file.file().read_at(&mut chunk, offset)?;
                chunk.truncate(read);
                Ok(chunk)
            })
            .await
        }

        /// Writes all of `bytes` where the file stands (at its end, for
        /// a file opened for appending).
        pub async fn write_all(&self, bytes: Vec<u8>) -> io::Result<()> {
            let file = self.clone();
            call(move || io::Write::write_all(&mut file.file(), &bytes)).await
        }

        /// Syncs the file's content and its facts to the storage.
        pub async fn sync(&self) -> io::Result<()> {
            let file = self.clone();
            call(move || file.file().sync_all()).await
        }

        pub async fn set_len(&self, len: u64) -> io::Result<()> {
            let file = self.clone();
            call(move || file.file().set_len(len)).await
        }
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
    pub async fn open(path: &Path) -> io::Result<Handle> {
        let mut options = OpenOptions::new();
        options.read(true);
        open_with(path, &options).await
    }

    /// Opens `path` the caller's way, its parent directory first (C69).
    pub async fn open_with(path: &Path, options: &OpenOptions) -> io::Result<Handle> {
        let (parent, name) = parts(path)?;
        let options = options.clone();
        call(move || open_named_os(&parent, &name, &options).map(Handle::new)).await
    }

    pub async fn metadata(path: &Path) -> io::Result<Metadata> {
        let path = path.to_owned();
        call(move || std::fs::metadata(path)).await
    }

    pub async fn symlink_metadata(path: &Path) -> io::Result<Metadata> {
        let path = path.to_owned();
        call(move || std::fs::symlink_metadata(path)).await
    }

    /// Whether `path` is a directory. A directory that does not answer
    /// is an error, not "no".
    pub async fn is_dir(path: &Path) -> io::Result<bool> {
        match metadata(path).await {
            Ok(meta) => Ok(meta.is_dir()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// The whole of the file at `path`, read in calls of [`CHUNK`] at
    /// most; refused when it is longer than `limit`.
    pub async fn read(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
        let file = open(path).await?;
        let mut all = Vec::new();
        loop {
            let chunk = file.read_at(all.len() as u64, CHUNK).await?;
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

    pub async fn rename(from: &Path, to: &Path) -> io::Result<()> {
        let (from, to) = (from.to_owned(), to.to_owned());
        call(move || std::fs::rename(from, to)).await
    }

    pub async fn remove_file(path: &Path) -> io::Result<()> {
        let path = path.to_owned();
        call(move || std::fs::remove_file(path)).await
    }

    pub async fn remove_dir(path: &Path) -> io::Result<()> {
        let path = path.to_owned();
        call(move || std::fs::remove_dir(path)).await
    }

    /// Makes the directory `path` and those above it that are missing.
    pub async fn create_dir_all(path: &Path) -> io::Result<()> {
        let path = path.to_owned();
        call(move || std::fs::create_dir_all(path)).await
    }

    /// The names in the directory `path` with what each is, at most
    /// [`CHUNK`] / 256 of them in one call; a longer directory is an
    /// error.
    pub async fn names(path: &Path) -> io::Result<Vec<(OsString, FileType)>> {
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
        .await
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
            long: threads.div_ceil(2),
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
                long: 2,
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
        wait_for(async {
            files::create_dir_all(&dir.join("a/b")).await.unwrap();
            assert!(files::is_dir(&dir.join("a/b")).await.unwrap());
            assert!(!files::is_dir(&dir.join("a/none")).await.unwrap());
            let path = dir.join("a/file");
            let mut options = std::fs::OpenOptions::new();
            options.append(true).create(true);
            let file = files::open_with(&path, &options).await.unwrap();
            file.write_all(b"one\n".to_vec()).await.unwrap();
            file.write_all(b"two\n".to_vec()).await.unwrap();
            file.sync().await.unwrap();
            assert_eq!(file.metadata().await.unwrap().len(), 8);
            assert_eq!(files::read(&path, 100).await.unwrap(), b"one\ntwo\n");
            assert_eq!(
                files::read(&path, 4).await.unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            let read = files::open(&path).await.unwrap();
            assert_eq!(read.read_at(4, 2).await.unwrap(), b"tw");
            assert!(read.read_at(8, 2).await.unwrap().is_empty());
            files::rename(&path, &dir.join("a/moved")).await.unwrap();
            let names: Vec<_> = files::names(&dir.join("a"))
                .await
                .unwrap()
                .into_iter()
                .map(|(name, kind)| (name.into_string().unwrap(), kind.is_dir()))
                .collect();
            assert_eq!(names.len(), 2);
            assert!(names.contains(&("b".to_owned(), true)));
            assert!(names.contains(&("moved".to_owned(), false)));
            assert_eq!(
                files::open(&path).await.unwrap_err().kind(),
                io::ErrorKind::NotFound
            );
            files::remove_file(&dir.join("a/moved")).await.unwrap();
            files::remove_dir(&dir.join("a/b")).await.unwrap();
            // A name that is no name in a directory is refused before
            // any call.
            assert_eq!(
                files::open(Path::new("/")).await.unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
            assert_eq!(
                files::call_blocking(|| std::fs::read_dir("/").map(|_| 1)).unwrap(),
                1
            );
        });
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_call_on_a_pool_that_is_stuck_is_an_error_that_says_so() {
        let stuck: io::Error = Stuck { at_once: true }.into();
        assert!(files::is_stuck(&stuck));
        assert!(!files::is_stuck(&io::Error::from(io::ErrorKind::TimedOut)));
        assert!(!files::is_stuck(&io::Error::from(io::ErrorKind::NotFound)));
    }

    /// Waits for a future in this thread, without a runtime.
    fn wait_for<F: std::future::Future>(future: F) -> F::Output {
        struct Unpark(std::thread::Thread);
        impl std::task::Wake for Unpark {
            fn wake(self: Arc<Self>) {
                self.0.unpark();
            }
        }
        let waker = std::task::Waker::from(Arc::new(Unpark(std::thread::current())));
        let mut cx = std::task::Context::from_waker(&waker);
        let mut future = std::pin::pin!(future);
        loop {
            if let std::task::Poll::Ready(out) = future.as_mut().poll(&mut cx) {
                return out;
            }
            std::thread::park_timeout(Duration::from_secs(20));
        }
    }

    #[test]
    fn an_awaited_call_is_answered_and_given_up_by_the_pool_alone() {
        // C123(3): nothing but the pool's own threads is needed.
        let pool = Guarded::tuned(SHORT, small(2));
        assert_eq!(wait_for(pool.answer(|| 7)), Ok(7));
        assert_eq!(pool.state(), StorageState::Answers);
        // Past its limit: given up, the thread counted as stuck, and
        // back when the call returns.
        let (release, held) = mpsc::channel::<()>();
        let began = Instant::now();
        let answer = wait_for(pool.answer(move || {
            let _ = held.recv();
        }));
        assert_eq!(answer, Err(Stuck { at_once: false }));
        assert!(began.elapsed() < Duration::from_secs(5));
        assert_eq!(pool.stuck_threads(), 1);
        assert!(pool.unanswered_for().is_some());
        release.send(()).unwrap();
        assert!(until(|| pool.stuck_threads() == 0));
        // Without a limit a slow call is waited for.
        let slow = Guarded::tuned(None, small(1));
        let answer = wait_for(slow.answer(|| {
            std::thread::sleep(Duration::from_millis(300));
            1
        }));
        assert_eq!(answer, Ok(1));
        // A panic in the work is the caller's.
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            wait_for(pool.answer(|| -> u8 { panic!("the work's own") }))
        }));
        assert!(caught.is_err());
    }

    #[test]
    fn an_answer_that_is_dropped_is_not_a_directory_that_did_not_answer() {
        // C128(1). A pool without a limit, as on SQLite: a caller that
        // goes away while its call runs leaves the state as it was,
        // also long after.
        let tuning = Tuning {
            stuck_after: Duration::from_millis(100),
            ..small(1)
        };
        let pool = Guarded::tuned(None, tuning);
        let (release, held) = mpsc::channel::<()>();
        let (entered_tx, entered) = mpsc::channel::<()>();
        let answer = pool.answer(move || {
            entered_tx.send(()).unwrap();
            let _ = held.recv();
        });
        entered.recv().unwrap();
        drop(answer);
        assert_eq!(pool.stuck_threads(), 0);
        assert_eq!(pool.unanswered_for(), None);
        std::thread::sleep(Duration::from_millis(250));
        assert_eq!(pool.state(), StorageState::Answers);
        assert_eq!(pool.stuck_threads(), 0);
        release.send(()).unwrap();
        assert_eq!(wait_for(pool.answer(|| 2)), Ok(2));
        assert_eq!(pool.state(), StorageState::Answers);

        // With a limit, a call that returns before the limit after its
        // caller went is an answered call.
        let pool = Guarded::tuned(Some(Duration::from_millis(400)), tuning);
        let (release, held) = mpsc::channel::<()>();
        let (entered_tx, entered) = mpsc::channel::<()>();
        let answer = pool.answer(move || {
            entered_tx.send(()).unwrap();
            let _ = held.recv();
        });
        entered.recv().unwrap();
        drop(answer);
        release.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(700));
        assert_eq!(pool.unanswered_for(), None);
        assert_eq!(pool.stuck_threads(), 0);
        assert_eq!(pool.state(), StorageState::Answers);

        // A job dropped while it waits in the queue counts for nothing.
        let pool = Guarded::tuned(SHORT, tuning);
        let (release, held) = mpsc::channel::<()>();
        let (entered_tx, entered) = mpsc::channel::<()>();
        let first = pool.clone();
        let holder = std::thread::spawn(move || {
            first.run(None, move || {
                entered_tx.send(()).unwrap();
                let _ = held.recv();
            })
        });
        entered.recv().unwrap();
        drop(pool.answer(|| 1));
        assert_eq!(pool.unanswered_for(), None);
        release.send(()).unwrap();
        holder.join().unwrap().unwrap();
        std::thread::sleep(Duration::from_millis(
            SHORT.unwrap().as_millis() as u64 + 150,
        ));
        assert_eq!(pool.unanswered_for(), None);
        assert_eq!(pool.stuck_threads(), 0);
    }

    #[test]
    fn a_dropped_answer_whose_call_passes_its_limit_counts_and_all_stuck_refuses_at_once() {
        // The directory did not answer: the call is still in its thread
        // when the limit passes, whether or not somebody waits.
        let pool = Guarded::tuned(SHORT, small(1));
        let (release, held) = mpsc::channel::<()>();
        let (entered_tx, entered) = mpsc::channel::<()>();
        let answer = pool.answer(move || {
            entered_tx.send(()).unwrap();
            let _ = held.recv();
        });
        entered.recv().unwrap();
        drop(answer);
        assert_eq!(pool.stuck_threads(), 0, "not before the limit");
        assert!(until(|| pool.stuck_threads() == 1));
        assert!(pool.unanswered_for().is_some());
        // Every thread is stuck: refused at once, awaited or not.
        let began = Instant::now();
        assert_eq!(wait_for(pool.answer(|| 1)), Err(Stuck { at_once: true }));
        assert!(began.elapsed() < Duration::from_millis(80));
        release.send(()).unwrap();
        assert!(until(|| pool.stuck_threads() == 0));
        assert_eq!(wait_for(pool.answer(|| 2)), Ok(2));
        assert_eq!(pool.unanswered_for(), None);
    }

    #[test]
    fn long_work_has_a_bound_of_its_own_and_small_calls_still_find_a_thread() {
        // C128(2): four threads, two of them at most in long work.
        let pool = Guarded::tuned(SHORT, small(4));
        let (release, held) = mpsc::channel::<()>();
        let held = Arc::new(Mutex::new(held));
        let running = Arc::new(AtomicUsize::new(0));
        let mut answers = Vec::new();
        for _ in 0..6 {
            let held = Arc::clone(&held);
            let running = Arc::clone(&running);
            answers.push(pool.start_long(move || {
                running.fetch_add(1, Ordering::SeqCst);
                let _ = locked(&held).recv();
                running.fetch_sub(1, Ordering::SeqCst);
            }));
        }
        assert!(until(|| pool.long_threads() == 2));
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(pool.long_threads(), 2, "the others wait their turn");
        assert_eq!(running.load(Ordering::SeqCst), 2);
        // Long work is not a directory that does not answer.
        assert_eq!(pool.stuck_threads(), 0);
        assert_eq!(pool.unanswered_for(), None);
        // The small calls find a thread, each within its limit.
        for n in 0..8 {
            assert_eq!(pool.run(SHORT, move || n), Ok(n));
            assert_eq!(wait_for(pool.answer(move || n)), Ok(n));
        }
        // Each piece of long work gets its turn and none is lost.
        for _ in 0..6 {
            release.send(()).unwrap();
        }
        for answer in answers {
            assert_eq!(wait_for(answer), Ok(()));
        }
        assert_eq!(pool.long_threads(), 0);
        assert!(pool.most_threads() <= 4);
    }

    #[test]
    fn while_a_call_is_unanswered_long_work_counts_and_none_is_begun() {
        // C128(2): two threads in long work, two in calls that the
        // directory does not answer. No thread is left: a call is
        // refused at once, as when every thread is stuck.
        let pool = Guarded::tuned(SHORT, small(4));
        let (release, held) = mpsc::channel::<()>();
        let held = Arc::new(Mutex::new(held));
        let mut long = Vec::new();
        for _ in 0..2 {
            let held = Arc::clone(&held);
            long.push(pool.start_long(move || {
                let _ = locked(&held).recv();
            }));
        }
        assert!(until(|| pool.long_threads() == 2));
        // Without an unanswered call the long work does not count.
        assert_eq!(pool.run(SHORT, || 1), Ok(1));
        let (let_go, stuck) = mpsc::channel::<()>();
        let stuck = Arc::new(Mutex::new(stuck));
        for _ in 0..2 {
            let stuck = Arc::clone(&stuck);
            let pool = pool.clone();
            std::thread::spawn(move || {
                let _ = pool.run(SHORT, move || {
                    let _ = locked(&stuck).recv();
                });
            });
        }
        assert!(until(|| pool.stuck_threads() == 2));
        // The limit of one call after the first went unanswered.
        std::thread::sleep(Duration::from_millis(120));
        let began = Instant::now();
        assert_eq!(pool.run(SHORT, || 2), Err(Stuck { at_once: true }));
        assert_eq!(wait_for(pool.answer(|| 2)), Err(Stuck { at_once: true }));
        assert_eq!(
            wait_for(pool.start_long(|| 3)),
            Err(Stuck { at_once: true })
        );
        assert!(began.elapsed() < Duration::from_millis(80));
        // One stuck thread returns: a small call is taken again, but
        // long work is still not begun while a call is unanswered.
        let_go.send(()).unwrap();
        assert!(until(|| pool.stuck_threads() == 1));
        assert_eq!(pool.run(SHORT, || 4), Ok(4));
        // (That answer cleared the unanswered time: the directory
        // answers again, and long work is begun again.)
        let_go.send(()).unwrap();
        assert!(until(|| pool.stuck_threads() == 0));
        for _ in 0..2 {
            release.send(()).unwrap();
        }
        for answer in long {
            assert_eq!(wait_for(answer), Ok(()));
        }
        assert_eq!(wait_for(pool.start_long(|| 5)), Ok(5));
    }

    #[test]
    fn no_long_work_is_begun_while_a_call_is_unanswered() {
        let pool = Guarded::tuned(SHORT, small(4));
        let (let_go, stuck) = mpsc::channel::<()>();
        let theirs = pool.clone();
        let holder = std::thread::spawn(move || {
            theirs.run(SHORT, move || {
                let _ = stuck.recv();
            })
        });
        assert!(until(|| pool.stuck_threads() == 1));
        std::thread::sleep(Duration::from_millis(120));
        let ran = Arc::new(AtomicBool::new(false));
        let theirs = Arc::clone(&ran);
        let began = Instant::now();
        let answer = wait_for(pool.start_long(move || theirs.store(true, Ordering::SeqCst)));
        assert_eq!(answer, Err(Stuck { at_once: true }));
        assert!(began.elapsed() < Duration::from_millis(80));
        assert!(!ran.load(Ordering::SeqCst));
        assert_eq!(pool.long_threads(), 0);
        let_go.send(()).unwrap();
        assert_eq!(holder.join().unwrap(), Err(Stuck { at_once: false }));
    }

    /// Says in which thread it was dropped.
    struct Dropped(mpsc::Sender<Option<String>>);

    impl Drop for Dropped {
        fn drop(&mut self) {
            let _ = self
                .0
                .send(std::thread::current().name().map(str::to_owned));
        }
    }

    #[test]
    fn a_job_given_up_while_it_waits_is_dropped_by_a_guarded_thread_outside_the_lock() {
        // C123(5): one thread, held by a first call; a second call waits
        // in the queue and owns something whose drop may hang.
        for awaited in [false, true] {
            let pool = Guarded::tuned(SHORT, small(1));
            let (release, held) = mpsc::channel::<()>();
            let (entered_tx, entered) = mpsc::channel::<()>();
            let first = pool.clone();
            let holder = std::thread::spawn(move || {
                first.run(None, move || {
                    entered_tx.send(()).unwrap();
                    let _ = held.recv();
                })
            });
            entered.recv().unwrap();
            let (said, where_dropped) = mpsc::channel();
            let owned = Dropped(said);
            let work = move || drop(owned);
            let given_up = if awaited {
                wait_for(pool.answer(work))
            } else {
                pool.call(work)
            };
            assert_eq!(given_up, Err(Stuck { at_once: false }));
            // Not dropped by the caller, here: it waits for a guarded
            // thread, and the pool's state can be read meanwhile.
            assert!(where_dropped.try_recv().is_err(), "awaited: {awaited}");
            assert_eq!(pool.threads(), 1);
            release.send(()).unwrap();
            holder.join().unwrap().unwrap();
            assert_eq!(
                where_dropped.recv_timeout(Duration::from_secs(10)).unwrap(),
                Some("openseat-guarded".to_owned()),
                "awaited: {awaited}"
            );
        }
    }

    #[test]
    fn what_is_handed_over_is_dropped_by_a_guarded_thread() {
        let pool = Guarded::tuned(SHORT, small(2));
        let (said, where_dropped) = mpsc::channel();
        pool.drop_in_pool(Dropped(said));
        assert_eq!(
            where_dropped.recv_timeout(Duration::from_secs(10)).unwrap(),
            Some("openseat-guarded".to_owned())
        );
        assert!(until(|| pool.threads() <= 1));
        // An answer that nobody read is dropped there too.
        let (said, where_dropped) = mpsc::channel();
        let (done_tx, done) = mpsc::channel::<()>();
        let answer = pool.answer(move || {
            let owned = Dropped(said);
            done_tx.send(()).unwrap();
            owned
        });
        done.recv().unwrap();
        std::thread::sleep(Duration::from_millis(50));
        drop(answer);
        assert_eq!(
            where_dropped.recv_timeout(Duration::from_secs(10)).unwrap(),
            Some("openseat-guarded".to_owned())
        );
    }
}
