//! The user ids of builds (stage 6, piece 6.1-D3; C18): one id of
//! `build_uids` for each build while it runs, and no two running builds
//! with the same one.
//!
//! An id is held by a **claim file**, `uid-<id>`, in a directory of the
//! Hub's own on the volume. The file is made whole and exclusively: its
//! text (who holds the id) is written and synced under another name and
//! then given the claim's name by a hard link, which fails when the name
//! is there. So a claim is there with its holder's name or not at all,
//! whatever stops the Hub part way, and two Hub processes that take at
//! the same moment never get the same id. What stays under the other
//! name after a stop is swept by [`UidClaims::claims`].
//!
//! An id is given back by removing its claim, and C18 says when that may
//! be: after the build has ended **and** a fresh look at the cluster has
//! shown no pod running as it. [`UidClaims::give`] does not look; whoever
//! calls it has.
//!
//! **Checks.** The probe pods of the protections and the check pods of
//! the images (piece 6.1-D2) take their ids here too, from the one
//! instance a backend has ([`super::tasks::Work`]'s), so a build and a
//! check never run as the same id. A check's holder is
//! `check:<process>:<what>` ([`UidClaims::check_holder`]): `<process>`
//! is a word this handle chose at random, which tells the checks of this
//! Hub process from those of another, and `<what>` says what the id is
//! for (`probes`, `image`, `agent-image`). A check has no note and no
//! row. Whether it still exists is decided by its pods:
//!
//! * while this process runs it, its [`CheckUid`] lives and
//!   [`UidClaims::is_being_taken`] says so;
//! * otherwise, while a pod of the backend runs as the id, one that is
//!   being deleted included (a check pod carries the label
//!   `openseat.io/kind=check`), it exists;
//! * a check of another process that has no pod now may be between two
//!   of its pods: it exists until its claim is as old as a check pod may
//!   become ([`super::probes::CHECK_POD_LIFE`]). A live check keeps its
//!   claim's time fresh by itself, so that never happens while it runs.
//!
//! An emptying (a maintenance pod that empties a tree as a build's id the
//! caller does not hold) holds its id the same way, as
//! `emptying:<process>:<what>` ([`UidClaims::take_for_emptying`]).
//! Giving back and refreshing take a lock of the claims' directory that
//! every Hub process takes ([`UidClaims::give`]; 6.3-A, C71 (2)).
//!
//! [`UidClaims::give_check`] gives an id back when its check is over and
//! a complete list of the cluster showed no pod running as it; a check
//! that was given up part way, or whose pod is not shown gone, leaves
//! its claim, and the housekeeping collects it by the rule above
//! (`Ctx::free_claims` of the builds).

use openseat_types::shared::files;
use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

/// How a claim's file begins.
pub const CLAIM_PREFIX: &str = "uid-";
/// How the file a claim is written under begins.
const TEMP_PREFIX: &str = "claiming-";
/// How the holder's name of a check begins.
pub const CHECK_HOLDER: &str = "check:";
/// How old a file a claim was written under is before it is swept.
const TEMP_AGE: Duration = Duration::from_secs(600);
/// How the holder's name of an emptying (a maintenance pod that empties
/// a tree as a build's id) begins: `emptying:<process>:<what>`.
pub const EMPTYING_HOLDER: &str = "emptying:";
/// The file every Hub process locks while it gives a claim back or
/// refreshes one (6.3-A, C71 (2)).
const LOCK_NAME: &str = "claims.lock";
/// How often a live check or emptying sets its claim's time to now: far
/// below the 15 minutes another process leaves such a claim alone.
const KEEP_EVERY: Duration = Duration::from_secs(60);
/// How long a give or a refresh tries for the claims' lock while another
/// process holds it.
const LOCK_WAIT: Duration = Duration::from_secs(30);
/// What a give or a refresh answers when the lock stayed another's.
pub const LOCK_BUSY: &str = "the lock of the claims of user ids stayed another Hub process's: \
                             nothing was changed, and it is tried again later";

/// The claims of one backend's `build_uids`.
pub struct UidClaims {
    dir: PathBuf,
    first: u32,
    last: u32,
    /// The ids this process took whose holder has not yet written what
    /// names them (a build's note): nothing frees them meanwhile.
    taking: Mutex<BTreeSet<u32>>,
    /// The word of this handle in the holders' names of its checks.
    process: String,
    /// Whether this process's member still holds (piece 6.1-G): set
    /// once by the kind. No claim is taken, given back, refreshed or
    /// collected while it answers `false`.
    fence: std::sync::OnceLock<std::sync::Arc<dyn crate::remote::records::Holders>>,
    /// How often a live claim of this process is kept fresh.
    every: Mutex<Duration>,
    /// How long a give or a refresh tries for the lock.
    lock_wait: Mutex<Duration>,
    /// Whether this handle is a Hub's, which makes the lock's file
    /// ([`UidClaims::keeps_lock`]).
    makes_lock: std::sync::atomic::AtomicBool,
}

impl std::fmt::Debug for UidClaims {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UidClaims")
            .field("dir", &self.dir)
            .field("first", &self.first)
            .field("last", &self.last)
            .field("process", &self.process)
            .field("fenced_by_member", &self.fence.get().is_some())
            .finish()
    }
}

/// Why a claim was not taken: this process's member no longer holds.
pub const FENCED: &str = "this Hub's member no longer holds (its membership is lost or its \
                          heartbeat is past the fence's deadline): no claim of a user id is \
                          changed";

/// Whether a holder's name is a check's.
pub fn is_check(holder: &str) -> bool {
    holder.starts_with(CHECK_HOLDER)
}

/// Whether a holder's name is one a Hub process holds for itself, a
/// check's or an emptying's: such a claim of another process stands
/// until it is as old as a check pod may become, as its process keeps it
/// fresh while it lives (6.3-A, C71 (2)).
pub fn is_process_claim(holder: &str) -> bool {
    is_check(holder) || holder.starts_with(EMPTYING_HOLDER)
}

/// The word of the process in a holder's name of a check or an emptying.
fn process_of(holder: &str) -> Option<&str> {
    holder
        .strip_prefix(CHECK_HOLDER)
        .or_else(|| holder.strip_prefix(EMPTYING_HOLDER))
        .and_then(|rest| rest.split_once(':'))
        .map(|(process, _)| process)
}

/// What one try under the claims' lock came to.
enum Locked<T> {
    Done(T),
    /// Another process holds the lock now.
    Busy,
}

/// Runs `f` under the lock of the claims of `dir`, which every Hub
/// process takes to give a claim back or to refresh one (6.3-A, C71 (2)):
/// a claim's name then cannot become another file between a give's last
/// look and its unlink, and a refresh and a give of the same claim are
/// one after the other. A lock of the file system: on NFS it is the
/// server's (C71 of stage 5 refuses `nolock` and local locks).
///
/// One try, never waiting for the lock: a holder that froze, or that a
/// partition cut off while the server keeps its lock, would otherwise
/// hold a guarded thread for as long, and a few such calls would leave
/// the pool without threads. [`with_lock`] tries again outside the pool.
///
/// `makes`: a Hub's handle ([`UidClaims::keeps_lock`]) makes the lock's
/// file where it is missing, a deleted one too, and never goes without
/// it. `openseat-hub check`, which writes nothing that stays, takes the
/// lock only where a Hub made it, and goes without it where none did.
fn try_under_lock<T>(
    dir: &Path,
    makes: bool,
    f: impl FnOnce() -> io::Result<T>,
) -> io::Result<Locked<T>> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true);
    if makes {
        std::fs::create_dir_all(dir)?;
        options.create(true).truncate(false);
    }
    let lock = match options.open(dir.join(LOCK_NAME)) {
        Ok(lock) => lock,
        Err(e) if e.kind() == io::ErrorKind::NotFound && !makes => return f().map(Locked::Done),
        Err(e) => return Err(e),
    };
    match rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => {}
        Err(e) if e == rustix::io::Errno::WOULDBLOCK => return Ok(Locked::Busy),
        Err(e) => return Err(e.into()),
    }
    let out = f();
    // Closing the file lets the lock go.
    drop(lock);
    out.map(Locked::Done)
}

/// Runs `f` under the claims' lock, each try one small call of the
/// guarded pool ([`try_under_lock`]); while another process holds the
/// lock, tries again after a pause that doubles up to a second, and
/// gives up after `wait` with an error of the kind `WouldBlock`. `busy`,
/// when given, is set while a try is in the pool and cleared by the try
/// itself: a try the pool gave up on keeps it set until its thread is
/// back.
async fn with_lock<T, F>(
    dir: PathBuf,
    makes: bool,
    wait: Duration,
    busy: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    f: F,
) -> io::Result<T>
where
    T: Send + 'static,
    F: Fn() -> io::Result<T> + Clone + Send + 'static,
{
    use std::sync::atomic::Ordering;
    let started = tokio::time::Instant::now();
    let mut pause = Duration::from_millis(20);
    loop {
        let (at, work, flag) = (dir.clone(), f.clone(), busy.clone());
        if let Some(flag) = &flag {
            flag.store(true, Ordering::SeqCst);
        }
        let tried = files::call(move || {
            let tried = try_under_lock(&at, makes, work);
            if let Some(flag) = &flag {
                flag.store(false, Ordering::SeqCst);
            }
            tried
        })
        .await?;
        if let Locked::Done(out) = tried {
            return Ok(out);
        }
        let waited = started.elapsed();
        if waited >= wait {
            return Err(io::Error::new(io::ErrorKind::WouldBlock, LOCK_BUSY));
        }
        tokio::time::sleep(pause.min(wait - waited)).await;
        pause = (pause * 2).min(Duration::from_secs(1));
    }
}

/// Sets the time of the claim at `path` to now when it is still held by
/// `process` (a check's or an emptying's of it); called under the lock.
/// `false` when the claim is gone or another holder's.
fn refresh_own(path: &Path, process: &str) -> io::Result<bool> {
    use std::io::Read;
    let mut file = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    let mut text = String::new();
    match file.read_to_string(&mut text) {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::InvalidData => return Ok(false),
        Err(e) => return Err(e),
    }
    if process_of(&text) != Some(process) {
        return Ok(false);
    }
    // The file that was read, by its handle: never another claim that
    // took the name meanwhile.
    file.set_modified(std::time::SystemTime::now())?;
    Ok(true)
}

/// Removes the claim at `path` when it is `holder`'s and at least `age`
/// old; called under the lock. `true` when no claim is there after.
fn give_file(path: &Path, holder: &str, age: Duration) -> io::Result<bool> {
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(e) => return Err(e),
    };
    let mut text = String::new();
    match file.read_to_string(&mut text) {
        Ok(_) => {}
        // A claim that cannot be read names nobody.
        Err(e) if e.kind() == io::ErrorKind::InvalidData => return Ok(false),
        Err(e) => return Err(e),
    }
    if text != holder {
        return Ok(false);
    }
    let read = file.metadata()?;
    let old = read
        .modified()
        .ok()
        .and_then(|at| at.elapsed().ok())
        .unwrap_or_default();
    if old < age {
        return Ok(false);
    }
    // The last look: the name is still the file that was read.
    match std::fs::symlink_metadata(path) {
        Ok(now) if now.dev() == read.dev() && now.ino() == read.ino() => {}
        // Another claim under the name now: its holder's.
        Ok(_) => return Ok(false),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(e) => return Err(e),
    }
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e),
    }
}

/// Keeps a live claim of this process fresh while it lives: its time is
/// set to now every [`KEEP_EVERY`], so another process never finds it as
/// old as a check pod may become (6.3-A, C71 (2)). Dropped, it stops.
#[derive(Debug)]
struct Kept(Option<tokio::task::JoinHandle<()>>);

impl Drop for Kept {
    fn drop(&mut self) {
        if let Some(task) = self.0.take() {
            task.abort();
        }
    }
}

/// An id a probe or an image's check holds. While it lives the id is
/// being taken and its claim is kept fresh; [`UidClaims::give_check`]
/// ends it.
#[derive(Debug)]
pub struct CheckUid<'a> {
    taken: Taken<'a>,
    holder: String,
    _kept: Kept,
}

/// An id a maintenance pod empties a tree as (a build's id the caller
/// did not hold). While it lives the id is being taken and its claim is
/// kept fresh, between two tries and before the pod is made as well
/// (6.3-A, C71 (2)).
#[derive(Debug)]
pub struct EmptyingUid<'a> {
    taken: Taken<'a>,
    holder: String,
    _kept: Kept,
}

impl EmptyingUid<'_> {
    pub fn uid(&self) -> u32 {
        self.taken.uid()
    }

    /// The holder's name in the claim.
    pub fn holder(&self) -> &str {
        &self.holder
    }
}

impl CheckUid<'_> {
    pub fn uid(&self) -> u32 {
        self.taken.uid()
    }

    /// The holder's name in the claim.
    pub fn holder(&self) -> &str {
        &self.holder
    }
}

/// One claim, as its file says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Claim {
    pub uid: u32,
    /// Who holds it: a build's tree name, or another holder's own word.
    pub holder: String,
    /// How long ago the claim was made, by the file's time.
    pub age: Duration,
}

/// An id that was taken and that nothing names yet. While it lives,
/// [`UidClaims::is_being_taken`] says so; its holder drops it once it has
/// written what names the id.
#[derive(Debug)]
pub struct Taken<'a> {
    of: &'a UidClaims,
    uid: u32,
}

impl Taken<'_> {
    pub fn uid(&self) -> u32 {
        self.uid
    }
}

impl Drop for Taken<'_> {
    fn drop(&mut self) {
        lock(&self.of.taking).remove(&self.uid);
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Makes the claim `claim` with `text`, whole or not at all. `false`
/// when the claim is there.
fn claim_now(dir: &Path, claim: &Path, text: &str) -> io::Result<bool> {
    use std::io::Write;
    std::fs::create_dir_all(dir)?;
    if std::fs::symlink_metadata(claim).is_ok() {
        return Ok(false);
    }
    let mut random = [0u8; 8];
    let _ = rustix::rand::getrandom(&mut random, rustix::rand::GetRandomFlags::empty());
    let temp = dir.join(format!(
        "{TEMP_PREFIX}{}-{:016x}",
        std::process::id(),
        u64::from_ne_bytes(random)
    ));
    let written = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        match std::fs::hard_link(&temp, claim) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) => Err(e),
        }
    })();
    let _ = std::fs::remove_file(&temp);
    if matches!(written, Ok(true)) {
        std::fs::File::open(dir)?.sync_all()?;
    }
    written
}

impl UidClaims {
    /// The claims of the ids `first` to `last`, both included, kept in
    /// `dir`.
    pub fn new(dir: impl Into<PathBuf>, (first, last): (u32, u32)) -> UidClaims {
        UidClaims {
            dir: dir.into(),
            first,
            last,
            taking: Mutex::default(),
            process: {
                let mut random = [0u8; 8];
                let _ = rustix::rand::getrandom(&mut random, rustix::rand::GetRandomFlags::empty());
                format!("{:016x}", u64::from_ne_bytes(random))
            },
            fence: std::sync::OnceLock::new(),
            every: Mutex::new(KEEP_EVERY),
            lock_wait: Mutex::new(LOCK_WAIT),
            makes_lock: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Marks this handle as a Hub's: it makes the claims' lock's file
    /// where it is missing, before any give or refresh, and never goes
    /// without the lock (6.3-A, C71 (2)). `check` never calls it.
    pub fn keeps_lock(&self) {
        self.makes_lock
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    fn makes(&self) -> bool {
        self.makes_lock.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// How long a give or a refresh tries for the lock (tests shorten
    /// it).
    pub fn lock_wait(&self, wait: Duration) {
        *lock(&self.lock_wait) = wait;
    }

    /// Makes the file of the claims' lock when it is not there: a Hub's
    /// housekeeping does, before it gives anything back (6.3-A, C71 (2)).
    pub async fn make_lock(&self) -> io::Result<()> {
        let dir = self.dir.clone();
        files::call(move || {
            std::fs::create_dir_all(&dir)?;
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(dir.join(LOCK_NAME))
                .map(drop)
        })
        .await
    }

    /// How often a live claim of this process is kept fresh (tests
    /// shorten it).
    pub fn keep_every(&self, every: Duration) {
        *lock(&self.every) = every;
    }

    /// Keeps the claim of `uid` fresh while the answer lives.
    fn keep(&self, uid: u32) -> Kept {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return Kept(None);
        };
        let every = *lock(&self.every);
        let wait = *lock(&self.lock_wait);
        let makes = self.makes();
        let (dir, path, process) = (self.dir.clone(), self.path(uid), self.process.clone());
        let fence = self.fence.get().cloned();
        // Set while a refresh is in the guarded pool: none is sent while
        // the one before has not come back (a directory that stands
        // still holds its thread), so refreshes never pile up there.
        let busy = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        Kept(Some(runtime.spawn(async move {
            loop {
                tokio::time::sleep(every).await;
                // A fenced process changes no claim (piece 6.1-G).
                if fence.as_ref().is_some_and(|holders| !holders.holds()) {
                    continue;
                }
                if busy.load(std::sync::atomic::Ordering::SeqCst) {
                    continue;
                }
                let (path, process) = (path.clone(), process.clone());
                let refreshed =
                    with_lock(dir.clone(), makes, wait, Some(busy.clone()), move || {
                        refresh_own(&path, &process)
                    })
                    .await;
                match refreshed {
                    Ok(true) => {}
                    // Gone or another holder's: nothing is kept any more.
                    Ok(false) => return,
                    Err(e) => tracing::warn!("a claim of a user id was not kept fresh: {e}"),
                }
            }
        })))
    }

    /// Changes of claims follow `holders`' word that this process's
    /// member still holds ([`crate::remote::records::Holders::holds`]).
    /// The first call counts; later ones change nothing.
    pub fn fence_by(&self, holders: std::sync::Arc<dyn crate::remote::records::Holders>) {
        let _ = self.fence.set(holders);
    }

    /// Whether this process may change claims now: no fence was set, or
    /// its member still holds.
    pub fn is_current(&self) -> bool {
        self.fence.get().is_none_or(|holders| holders.holds())
    }

    /// [`UidClaims::is_current`], to be asked again where no handle is:
    /// inside a call under the claims' lock.
    pub fn currency(&self) -> impl Fn() -> bool + Clone + Send + Sync + 'static {
        let fence = self.fence.get().cloned();
        move || fence.as_ref().is_none_or(|holders| holders.holds())
    }

    fn fenced() -> io::Error {
        io::Error::new(io::ErrorKind::PermissionDenied, FENCED)
    }

    /// Runs `f` under the claims' lock, which every Hub process takes to
    /// give a claim back or refresh one: the builds' notes, which are in
    /// the same directory, are taken over, renewed and checked under it
    /// as well (6.3-A), so a note healed by another process is never
    /// followed by its writer's record. Waits for the lock as a give
    /// does, and fails with `WouldBlock` when it stayed another's.
    pub async fn under_lock<T, F>(&self, f: F) -> io::Result<T>
    where
        T: Send + 'static,
        F: Fn() -> io::Result<T> + Clone + Send + 'static,
    {
        let wait = *lock(&self.lock_wait);
        with_lock(self.dir.clone(), self.makes(), wait, None, f).await
    }

    /// The word of this handle: of this Hub process.
    pub fn process(&self) -> &str {
        &self.process
    }

    /// The holder's name of a check of this process.
    pub fn check_holder(&self, what: &str) -> String {
        format!("{CHECK_HOLDER}{}:{what}", self.process)
    }

    /// Whether a holder's name is a check's of this process.
    pub fn is_own_check(&self, holder: &str) -> bool {
        is_check(holder) && self.is_own(holder)
    }

    /// Whether a holder's name is a check's or an emptying's of this
    /// process.
    pub fn is_own(&self, holder: &str) -> bool {
        process_of(holder) == Some(self.process.as_str())
    }

    /// Takes the id `uid` for a maintenance pod that empties `what` as
    /// it: the id is being taken, and its claim kept fresh, for as long
    /// as the answer lives. `None` when another holder has it.
    pub async fn take_for_emptying(
        &self,
        uid: u32,
        what: &str,
    ) -> io::Result<Option<EmptyingUid<'_>>> {
        let holder = format!("{EMPTYING_HOLDER}{}:{what}", self.process);
        Ok(self
            .take_exactly(uid, &holder)
            .await?
            .map(|taken| EmptyingUid {
                _kept: self.keep(taken.uid()),
                taken,
                holder,
            }))
    }

    /// [`UidClaims::take`] for a check (`what`: `probes`, `image`): the
    /// id is being taken for as long as the answer lives.
    pub async fn take_for_check(
        &self,
        what: &str,
        elsewhere: &BTreeSet<u32>,
    ) -> io::Result<Option<CheckUid<'_>>> {
        let holder = self.check_holder(what);
        Ok(self.take(&holder, elsewhere).await?.map(|taken| CheckUid {
            _kept: self.keep(taken.uid()),
            taken,
            holder,
        }))
    }

    /// A check is over. `unused`: a complete list of the cluster, made
    /// after the check's pods were deleted, showed no pod running as
    /// the id (C18); the claim is removed then. Otherwise it stays, and
    /// the housekeeping removes it once that is shown.
    pub async fn give_check(&self, held: CheckUid<'_>, unused: bool) {
        if unused && let Err(e) = self.give(held.uid(), &held.holder).await {
            tracing::warn!(
                uid = held.uid(),
                "the claim of a check's user id was not removed; the housekeeping removes it: {e}"
            );
        }
    }

    pub fn range(&self) -> (u32, u32) {
        (self.first, self.last)
    }

    pub fn contains(&self, uid: u32) -> bool {
        (self.first..=self.last).contains(&uid)
    }

    fn path(&self, uid: u32) -> PathBuf {
        self.dir.join(format!("{CLAIM_PREFIX}{uid}"))
    }

    /// Takes the lowest id that has no claim and is none of `elsewhere`
    /// (ids that pods the cluster still has run as, whoever made them),
    /// for `holder`. `None` when every id is held.
    pub async fn take(
        &self,
        holder: &str,
        elsewhere: &BTreeSet<u32>,
    ) -> io::Result<Option<Taken<'_>>> {
        for uid in self.first..=self.last {
            if elsewhere.contains(&uid) {
                continue;
            }
            if let Some(taken) = self.take_exactly(uid, holder).await? {
                return Ok(Some(taken));
            }
        }
        Ok(None)
    }

    /// Takes the id `uid` for `holder`, if it has no claim.
    pub async fn take_exactly(&self, uid: u32, holder: &str) -> io::Result<Option<Taken<'_>>> {
        if !self.contains(uid) {
            return Ok(None);
        }
        if !self.is_current() {
            return Err(UidClaims::fenced());
        }
        // Marked before the claim is there: nothing sees a claim of this
        // process that it could take for one left behind.
        let fresh = lock(&self.taking).insert(uid);
        if !fresh {
            return Ok(None);
        }
        let taken = Taken { of: self, uid };
        let (dir, claim, text) = (self.dir.clone(), self.path(uid), holder.to_owned());
        let made = files::call(move || claim_now(&dir, &claim, &text)).await?;
        Ok(made.then_some(taken))
    }

    /// Whether this process took `uid` and its holder has not yet
    /// written what names it.
    pub fn is_being_taken(&self, uid: u32) -> bool {
        lock(&self.taking).contains(&uid)
    }

    /// Gives `uid` back when its claim is `holder`'s. The caller has
    /// seen that no pod runs as it (C18). `false` when the claim is
    /// another holder's, which stays.
    ///
    /// **Between two Hub processes.** A former Hub that still runs beside
    /// its successor (a pod deleted by force, piece 6.1-G) changes no
    /// claim once its member no longer holds ([`UidClaims::fence_by`]),
    /// but for one window: it learns that its member is gone at its next
    /// heartbeat (every 5 s), and one whose heartbeat cannot reach the
    /// database holds by its own clock until the fence's deadline (20 s
    /// after its last heartbeat was sent). Several live replicas, and
    /// `openseat-hub check` beside a running Hub, share the claims as
    /// equals (6.3-A, C71 (2)):
    ///
    /// 1. A give takes the claims' lock, a lock of the file system that
    ///    every process takes to give back or to refresh, and reads the
    ///    claim, looks at its name once more and unlinks it under it.
    ///    Every removal of a claim is a give, so the name cannot become
    ///    another file between the last look and the unlink.
    /// 2. An emptying holds its id as a check does
    ///    ([`UidClaims::take_for_emptying`]): its holder names its
    ///    process, and another process leaves it alone until it is as old
    ///    as a check pod may become.
    /// 3. A live check or emptying keeps its claim's time fresh by itself
    ///    (every minute, under the lock), also while it makes no pod, and
    ///    a give of another process's claim holds only while the claim is
    ///    still as old as it was found ([`UidClaims::give_older`]). A
    ///    check refreshes its claim before each pod as well, and makes no
    ///    pod on a claim that is gone or another holder's.
    ///
    /// What stays open: the age is the claim file's time as each node's
    /// clock reads it, so two nodes whose clocks differ by more than the
    /// 14 minutes between a refresh and the bound could misjudge it; and
    /// a process that stops being scheduled for 15 minutes keeps nothing
    /// fresh (its member is fenced long before).
    pub async fn give(&self, uid: u32, holder: &str) -> io::Result<bool> {
        self.give_older(uid, holder, Duration::ZERO).await
    }

    /// [`UidClaims::give`], when the claim is also at least `age` old as
    /// its time says, read under the lock: a claim its process refreshed
    /// since it was listed stays (6.3-A, C71 (2)).
    pub async fn give_older(&self, uid: u32, holder: &str, age: Duration) -> io::Result<bool> {
        // A former Hub beside its successor gives nothing back: the id
        // may be the successor's again by now (piece 6.1-G).
        if !self.is_current() {
            return Ok(false);
        }
        let (path, holder) = (self.path(uid), holder.to_owned());
        let wait = *lock(&self.lock_wait);
        with_lock(self.dir.clone(), self.makes(), wait, None, move || {
            give_file(&path, &holder, age)
        })
        .await
    }

    /// Sets the time of the claim of `uid` to now, when the claim is a
    /// check's or an emptying's of this process: the 15 minutes another
    /// process's housekeeping leaves such a claim alone are counted from
    /// this time ([`Claim::age`]). A check calls it before each pod it
    /// makes as the id; a live one is also kept fresh by itself. `false`
    /// when the claim is gone or another holder's: the id is no longer
    /// this process's, and no pod may be made as it.
    pub async fn refresh_check(&self, uid: u32) -> io::Result<bool> {
        if !self.is_current() {
            return Ok(false);
        }
        let (path, process) = (self.path(uid), self.process.clone());
        let wait = *lock(&self.lock_wait);
        with_lock(self.dir.clone(), self.makes(), wait, None, move || {
            refresh_own(&path, &process)
        })
        .await
    }

    /// Every claim there is, lowest id first. What a taking that was
    /// stopped part way left under its other name is removed once it is
    /// old.
    pub async fn claims(&self) -> io::Result<Vec<Claim>> {
        let (dir, first, last) = (self.dir.clone(), self.first, self.last);
        files::call(move || {
            let list = match std::fs::read_dir(&dir) {
                Ok(list) => list,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
                Err(e) => return Err(e),
            };
            let age_of = |path: &Path| {
                std::fs::symlink_metadata(path)
                    .and_then(|meta| meta.modified())
                    .ok()
                    .and_then(|at| at.elapsed().ok())
                    .unwrap_or_default()
            };
            let mut found = Vec::new();
            for entry in list {
                let entry = entry?;
                let name = entry.file_name();
                let Some(name) = name.to_str() else { continue };
                if name.starts_with(TEMP_PREFIX) {
                    if age_of(&entry.path()) >= TEMP_AGE {
                        let _ = std::fs::remove_file(entry.path());
                    }
                    continue;
                }
                let Some(uid) = name
                    .strip_prefix(CLAIM_PREFIX)
                    .and_then(|n| n.parse::<u32>().ok())
                    .filter(|uid| (first..=last).contains(uid))
                else {
                    continue;
                };
                let holder = match std::fs::read_to_string(entry.path()) {
                    Ok(text) => text,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    // A claim that cannot be read names nobody.
                    Err(e) if e.kind() == io::ErrorKind::InvalidData => String::new(),
                    Err(e) => return Err(e),
                };
                found.push(Claim {
                    uid,
                    holder,
                    age: age_of(&entry.path()),
                });
            }
            found.sort_by_key(|claim| claim.uid);
            Ok(found)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn none() -> BTreeSet<u32> {
        BTreeSet::new()
    }

    /// [M4] A check refreshes its claim before each pod: the claim's age
    /// is counted from then. A claim that is gone, or that another
    /// holder took meanwhile, is not refreshed, and `give` leaves the
    /// other holder's claim.
    #[tokio::test]
    async fn a_check_refreshes_its_claim_and_never_another_holders() {
        let dir = tempfile::tempdir().unwrap();
        let check = UidClaims::new(dir.path().join("claims"), (170_000, 170_002));
        let hub = UidClaims::new(dir.path().join("claims"), (170_000, 170_002));
        let held = check
            .take_for_check("probes", &none())
            .await
            .unwrap()
            .unwrap();
        let path = dir.path().join("claims").join("uid-170000");
        // The claim was made twenty minutes ago.
        let old = std::time::SystemTime::now() - Duration::from_secs(20 * 60);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let age = |claims: Vec<Claim>| claims[0].age;
        assert!(age(hub.claims().await.unwrap()) >= Duration::from_secs(19 * 60));
        assert!(check.refresh_check(170_000).await.unwrap());
        assert!(
            age(hub.claims().await.unwrap()) < Duration::from_secs(60),
            "the claim's time was not refreshed"
        );
        // Another process's check is not this one's to refresh.
        assert!(!hub.refresh_check(170_000).await.unwrap());
        // The other process's housekeeping gives the claim back, and a
        // build takes the id.
        assert!(hub.give(170_000, held.holder()).await.unwrap());
        let build = hub.take("key-build", &none()).await.unwrap().unwrap();
        assert_eq!(build.uid(), 170_000);
        // The check finds that the id is no longer its own, and its
        // `give` leaves the build's claim.
        assert!(!check.refresh_check(170_000).await.unwrap());
        assert!(!check.give(170_000, held.holder()).await.unwrap());
        let claims = hub.claims().await.unwrap();
        assert_eq!(claims.len(), 1);
        assert_eq!(claims[0].holder, "key-build");
        // A claim that is not there is not refreshed either.
        assert!(!check.refresh_check(170_001).await.unwrap());
    }

    /// [6.3-A, C71 (2)] A process gives back another's claim only while
    /// the claim is still as old as it found it: a check that refreshed
    /// its claim after the other process listed it keeps it, and no
    /// build is given its id. Without the age held under the lock, the
    /// refresh would be lost and the id given twice.
    #[tokio::test]
    async fn a_claim_refreshed_after_it_was_listed_is_not_given_back() {
        let dir = tempfile::tempdir().unwrap();
        let check = UidClaims::new(dir.path(), (170_000, 170_001));
        let hub = UidClaims::new(dir.path(), (170_000, 170_001));
        let held = check
            .take_for_check("probes", &none())
            .await
            .unwrap()
            .unwrap();
        let old = std::time::SystemTime::now() - Duration::from_secs(20 * 60);
        std::fs::File::options()
            .write(true)
            .open(dir.path().join("uid-170000"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        let life = Duration::from_secs(15 * 60);
        // The other process lists it: older than a check may live.
        let listed = hub.claims().await.unwrap();
        assert!(listed[0].age >= life);
        // The check refreshes it before its next pod.
        assert!(check.refresh_check(170_000).await.unwrap());
        // The other process's give, by what it listed, takes nothing.
        assert!(
            !hub.give_older(170_000, held.holder(), life).await.unwrap(),
            "a refreshed claim was given back"
        );
        assert!(
            hub.take_exactly(170_000, "key-build")
                .await
                .unwrap()
                .is_none()
        );
        // Old again, it is given back.
        std::fs::File::options()
            .write(true)
            .open(dir.path().join("uid-170000"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert!(hub.give_older(170_000, held.holder(), life).await.unwrap());
    }

    /// [6.3-A, C71 (2)] A live check, or a live emptying, keeps its claim
    /// fresh by itself, also while it makes no pod: another process never
    /// finds it as old as a check pod may become. Once it is over, its
    /// claim ages again.
    #[tokio::test]
    async fn a_live_claim_of_a_process_is_kept_fresh_without_a_pod() {
        let dir = tempfile::tempdir().unwrap();
        let one = UidClaims::new(dir.path(), (170_000, 170_001));
        one.keep_every(Duration::from_millis(20));
        let hub = UidClaims::new(dir.path(), (170_000, 170_001));
        let check = one
            .take_for_check("probes", &none())
            .await
            .unwrap()
            .unwrap();
        let emptying = one
            .take_for_emptying(170_001, "data/space/x")
            .await
            .unwrap()
            .unwrap();
        assert!(one.is_own(emptying.holder()) && !hub.is_own(emptying.holder()));
        assert!(is_process_claim(emptying.holder()) && is_process_claim(check.holder()));
        assert!(!is_process_claim("emptying data/space/x"));
        let old = std::time::SystemTime::now() - Duration::from_secs(20 * 60);
        let age_old = |uid: u32| {
            std::fs::File::options()
                .write(true)
                .open(dir.path().join(format!("uid-{uid}")))
                .unwrap()
                .set_modified(old)
                .unwrap();
        };
        age_old(170_000);
        age_old(170_001);
        tokio::time::sleep(Duration::from_millis(200)).await;
        for claim in hub.claims().await.unwrap() {
            assert!(
                claim.age < Duration::from_secs(60),
                "{claim:?} was not kept fresh"
            );
        }
        drop(check);
        drop(emptying);
        age_old(170_000);
        age_old(170_001);
        tokio::time::sleep(Duration::from_millis(200)).await;
        for claim in hub.claims().await.unwrap() {
            assert!(
                claim.age >= Duration::from_secs(60),
                "{claim:?} is kept after its end"
            );
        }
    }

    /// [6.3-A, C71 (2)] Giving back takes the lock every process takes:
    /// while another holds it, a give waits, so no claim is taken again
    /// between a give's last look and its unlink.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_give_waits_for_the_claims_lock() {
        let dir = tempfile::tempdir().unwrap();
        let one = std::sync::Arc::new(UidClaims::new(dir.path(), (170_000, 170_001)));
        // Where no Hub made the lock's file, a give makes none (`check`
        // leaves nothing behind) and goes without it.
        drop(one.take("key-b", &none()).await.unwrap().unwrap());
        assert!(one.give(170_000, "key-b").await.unwrap());
        assert!(!dir.path().join(LOCK_NAME).exists());
        one.make_lock().await.unwrap();
        drop(one.take("key-a", &none()).await.unwrap().unwrap());
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(dir.path().join(LOCK_NAME))
            .unwrap();
        rustix::fs::flock(&lock, rustix::fs::FlockOperation::LockExclusive).unwrap();
        let giving = {
            let one = one.clone();
            tokio::spawn(async move { one.give(170_000, "key-a").await.unwrap() })
        };
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!giving.is_finished(), "the give did not wait for the lock");
        assert!(dir.path().join("uid-170000").exists());
        drop(lock);
        assert!(giving.await.unwrap());
        assert!(!dir.path().join("uid-170000").exists());
    }

    /// [6.3-A, C71 (2), M1] A holder of the claims' lock that does not let
    /// it go (a frozen process, or one a partition cut off while the NFS
    /// server keeps its lock) holds no guarded thread of this process:
    /// gives and refreshes try without waiting in the pool and give up
    /// after their bound, the pool keeps answering other calls past
    /// `CALL_LIMIT`, and the keeper of a live claim sends no refresh while
    /// one is out. Once the lock is free, all goes on.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_lock_held_for_long_pins_no_thread_of_the_pool() {
        use openseat_types::shared::{CALL_LIMIT, pool};
        let dir = tempfile::tempdir().unwrap();
        let one = std::sync::Arc::new(UidClaims::new(dir.path(), (170_000, 170_019)));
        one.keeps_lock();
        one.lock_wait(Duration::from_millis(500));
        one.keep_every(Duration::from_millis(20));
        one.make_lock().await.unwrap();
        let check = one
            .take_for_check("probes", &none())
            .await
            .unwrap()
            .unwrap();
        let mut held = Vec::new();
        for n in 0..18 {
            let taken = one
                .take(&format!("key-{n}"), &none())
                .await
                .unwrap()
                .unwrap();
            held.push(taken.uid());
        }
        // Another process holds the lock and does not let it go.
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(dir.path().join(LOCK_NAME))
            .unwrap();
        rustix::fs::flock(&lock, rustix::fs::FlockOperation::LockExclusive).unwrap();
        let stuck_before = pool().stuck_threads();
        let mut gives = Vec::new();
        for (n, uid) in held.iter().copied().enumerate() {
            let one = one.clone();
            gives.push(tokio::spawn(async move {
                one.give(uid, &format!("key-{n}")).await
            }));
        }
        for give in gives {
            // Answered within its bound, not held in the pool.
            let refused = tokio::time::timeout(Duration::from_secs(3), give)
                .await
                .expect("a give waited in the pool for the lock")
                .unwrap()
                .expect_err("a give without the lock");
            assert_eq!(refused.kind(), io::ErrorKind::WouldBlock, "{refused}");
        }
        assert!(
            !one.refresh_check(check.uid()).await.unwrap_or(false),
            "a refresh without the lock"
        );
        // Past the pool's limit, with the keeper still ticking.
        tokio::time::sleep(CALL_LIMIT + Duration::from_secs(1)).await;
        assert_eq!(
            pool().stuck_threads(),
            stuck_before,
            "a guarded thread waits on the lock"
        );
        assert_eq!(files::call(|| Ok(7)).await.unwrap(), 7);
        drop(lock);
        // Free again: the claims are given back.
        for (n, uid) in held.iter().copied().enumerate() {
            assert!(one.give(uid, &format!("key-{n}")).await.unwrap());
        }
        assert!(one.refresh_check(check.uid()).await.unwrap());
    }

    /// [6.3-A, C71 (2), L1] A Hub's handle never gives back without the
    /// lock: its first give makes the lock's file, before any
    /// housekeeping, and a file that was deleted is made again. `check`'s
    /// handle makes none.
    #[tokio::test]
    async fn a_hubs_give_makes_the_lock_and_checks_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let check = UidClaims::new(dir.path(), (170_000, 170_001));
        drop(check.take("key-a", &none()).await.unwrap().unwrap());
        assert!(check.give(170_000, "key-a").await.unwrap());
        assert!(!dir.path().join(LOCK_NAME).exists());
        let hub = UidClaims::new(dir.path(), (170_000, 170_001));
        hub.keeps_lock();
        for _ in 0..2 {
            drop(hub.take("key-b", &none()).await.unwrap().unwrap());
            assert!(hub.give(170_000, "key-b").await.unwrap());
            assert!(
                dir.path().join(LOCK_NAME).exists(),
                "given without the lock"
            );
            std::fs::remove_file(dir.path().join(LOCK_NAME)).unwrap();
        }
    }

    /// Two handles on one directory are two Hub processes: an id one of
    /// them holds is not given by the other, and is given again only
    /// after it was given back.
    #[tokio::test]
    async fn an_id_is_held_by_one_of_two_processes_until_it_is_given_back() {
        let dir = tempfile::tempdir().unwrap();
        let one = UidClaims::new(dir.path().join("claims"), (170_000, 170_002));
        let other = UidClaims::new(dir.path().join("claims"), (170_000, 170_002));
        let a = one.take("key-a", &none()).await.unwrap().unwrap();
        let b = other.take("key-b", &none()).await.unwrap().unwrap();
        assert_eq!((a.uid(), b.uid()), (170_000, 170_001));
        assert!(one.is_being_taken(170_000) && !one.is_being_taken(170_001));
        drop(a);
        assert!(!one.is_being_taken(170_000));
        // The holder's name is whole in the claim.
        let claims = other.claims().await.unwrap();
        let said: Vec<(u32, &str)> = claims.iter().map(|c| (c.uid, c.holder.as_str())).collect();
        assert_eq!(said, vec![(170_000, "key-a"), (170_001, "key-b")]);
        // An id a pod of the cluster still runs as is not given.
        let pods: BTreeSet<u32> = [170_002].into();
        assert!(other.take("key-c", &pods).await.unwrap().is_none());
        // Another holder's claim is not given back; its own is.
        assert!(!other.give(170_000, "key-b").await.unwrap());
        assert!(
            other
                .take_exactly(170_000, "key-c")
                .await
                .unwrap()
                .is_none()
        );
        assert!(other.give(170_000, "key-a").await.unwrap());
        let again = other.take("key-c", &pods).await.unwrap().unwrap();
        assert_eq!(again.uid(), 170_000);
        // Outside the range nothing is taken.
        assert!(one.take_exactly(169_999, "x").await.unwrap().is_none());
    }

    /// A member's word that it still holds, switched by the test.
    struct Holding(std::sync::Arc<std::sync::atomic::AtomicBool>);

    impl crate::remote::records::Holders for Holding {
        fn is_gone<'a>(&'a self, _: &'a str) -> crate::backend::BoxFuture<'a, bool> {
            Box::pin(async { false })
        }
        fn holds(&self) -> bool {
            self.0.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    /// [6.1-G, M2] A former Hub beside its successor: once its member no
    /// longer holds, it takes no claim (refused, as a start of a fenced
    /// member is), gives none back and refreshes none, also its own; the
    /// successor's claims stay. Holding again, it does all three.
    #[tokio::test]
    async fn a_fenced_process_changes_no_claim() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let holds = std::sync::Arc::new(AtomicBool::new(true));
        let former = UidClaims::new(dir.path().join("claims"), (170_000, 170_002));
        former.fence_by(std::sync::Arc::new(Holding(holds.clone())));
        let successor = UidClaims::new(dir.path().join("claims"), (170_000, 170_002));
        let check = former
            .take_for_check("probes", &none())
            .await
            .unwrap()
            .unwrap();
        let check_uid = check.uid();
        drop(check);
        let mine = former.take("key-a", &none()).await.unwrap().unwrap();
        let mine_uid = mine.uid();
        drop(mine);
        let theirs = successor.take("key-b", &none()).await.unwrap().unwrap();
        let theirs_uid = theirs.uid();
        drop(theirs);

        holds.store(false, Ordering::SeqCst);
        assert!(!former.is_current());
        let refused = former.take("key-c", &none()).await.err().unwrap();
        assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied);
        assert!(refused.to_string().contains(FENCED));
        assert!(former.take_exactly(170_002, "key-c").await.is_err());
        assert!(!former.give(mine_uid, "key-a").await.unwrap());
        assert!(!former.give(theirs_uid, "key-b").await.unwrap());
        assert!(!former.refresh_check(check_uid).await.unwrap());
        let held: Vec<u32> = successor
            .claims()
            .await
            .unwrap()
            .iter()
            .map(|c| c.uid)
            .collect();
        assert_eq!(held, vec![check_uid, mine_uid, theirs_uid]);

        // A handle without a fence (one Hub, no membership) is never fenced.
        assert!(successor.is_current());
        holds.store(true, Ordering::SeqCst);
        assert!(former.refresh_check(check_uid).await.unwrap());
        assert!(former.give(mine_uid, "key-a").await.unwrap());
    }

    /// Every id held: the next taking has none, from either process.
    #[tokio::test]
    async fn a_range_that_is_used_up_gives_no_id() {
        let dir = tempfile::tempdir().unwrap();
        let one = UidClaims::new(dir.path(), (5, 6));
        let other = UidClaims::new(dir.path(), (5, 6));
        let _a = one.take("a", &none()).await.unwrap().unwrap();
        let b = other.take("b", &none()).await.unwrap().unwrap();
        assert_eq!(b.uid(), 6);
        // The holder has written what names the id.
        drop(b);
        assert!(one.take("c", &none()).await.unwrap().is_none());
        assert!(other.take("c", &none()).await.unwrap().is_none());
        assert!(one.give(6, "b").await.unwrap());
        assert_eq!(other.take("c", &none()).await.unwrap().unwrap().uid(), 6);
    }

    /// Many takings at once, from two processes: every id is given once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn ids_taken_at_once_are_all_different() {
        let dir = tempfile::tempdir().unwrap();
        let handles: Vec<std::sync::Arc<UidClaims>> = (0..2)
            .map(|_| std::sync::Arc::new(UidClaims::new(dir.path(), (1000, 1015))))
            .collect();
        let mut tasks = Vec::new();
        for n in 0..16 {
            let claims = handles[n % 2].clone();
            tasks.push(tokio::spawn(async move {
                let taken = claims.take(&format!("k{n}"), &BTreeSet::new()).await;
                taken.unwrap().map(|t| t.uid())
            }));
        }
        let mut ids = BTreeSet::new();
        for task in tasks {
            ids.insert(task.await.unwrap().expect("an id"));
        }
        assert_eq!(ids.len(), 16);
        assert!(handles[0].take("more", &none()).await.unwrap().is_none());
    }

    /// A taking that was stopped part way leaves no claim: only a file
    /// under another name, which is swept once it is old. A claim of an
    /// earlier writer that holds no name is listed as nobody's.
    #[tokio::test]
    async fn a_taking_that_was_stopped_part_way_leaves_no_claim() {
        let dir = tempfile::tempdir().unwrap();
        let claims = UidClaims::new(dir.path(), (7, 9));
        let old = dir.path().join(format!("{TEMP_PREFIX}1-old"));
        let new = dir.path().join(format!("{TEMP_PREFIX}1-new"));
        std::fs::write(&old, b"key").unwrap();
        std::fs::write(&new, b"key").unwrap();
        let before = std::time::SystemTime::now() - TEMP_AGE - Duration::from_secs(5);
        std::fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(before)
            .unwrap();
        std::fs::write(dir.path().join("uid-8"), b"").unwrap();
        std::fs::write(dir.path().join("uid-70"), b"outside").unwrap();
        let listed = claims.claims().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!((listed[0].uid, listed[0].holder.as_str()), (8, ""));
        assert!(!old.exists() && new.exists());
        // The ids beside it are free, and the nameless claim is given
        // back as nobody's.
        assert_eq!(claims.take("k", &none()).await.unwrap().unwrap().uid(), 7);
        assert!(claims.give(8, "").await.unwrap());
    }

    /// A check's holder says which process and what for; a check that
    /// is over gives its id back only when no pod was shown running as
    /// it, and while it lives its id is being taken.
    #[tokio::test]
    async fn a_check_holds_its_id_under_its_process_name() {
        let dir = tempfile::tempdir().unwrap();
        let one = UidClaims::new(dir.path(), (40, 42));
        let other = UidClaims::new(dir.path(), (40, 42));
        let build = one.take(&"ab".repeat(32), &none()).await.unwrap().unwrap();
        let check = one
            .take_for_check("probes", &none())
            .await
            .unwrap()
            .unwrap();
        assert_ne!(build.uid(), check.uid());
        assert!(is_check(check.holder()) && !is_check(&"ab".repeat(32)));
        assert!(one.is_own_check(check.holder()) && !other.is_own_check(check.holder()));
        assert!(!one.is_own_check("check:"));
        assert!(openseat_types::paths::parse_tree_name(check.holder()).is_none());
        assert!(one.is_being_taken(check.uid()));
        // Its pod is not shown gone: the claim stays, and the id is not
        // given to a build or to another check.
        let uid = check.uid();
        one.give_check(check, false).await;
        assert!(!one.is_being_taken(uid));
        assert!(one.take_exactly(uid, "other").await.unwrap().is_none());
        let next = other
            .take_for_check("image", &none())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(next.uid(), 42);
        // Shown gone: given back.
        other.give_check(next, true).await;
        assert_eq!(other.claims().await.unwrap().len(), 2);
    }
}
