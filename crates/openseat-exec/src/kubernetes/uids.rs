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
//!   become ([`super::probes::CHECK_POD_LIFE`]).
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

/// An id a probe or an image's check holds. While it lives the id is
/// being taken; [`UidClaims::give_check`] ends it.
#[derive(Debug)]
pub struct CheckUid<'a> {
    taken: Taken<'a>,
    holder: String,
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
        }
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

    fn fenced() -> io::Error {
        io::Error::new(io::ErrorKind::PermissionDenied, FENCED)
    }

    /// The holder's name of a check of this process.
    pub fn check_holder(&self, what: &str) -> String {
        format!("{CHECK_HOLDER}{}:{what}", self.process)
    }

    /// Whether a holder's name is a check's of this process.
    pub fn is_own_check(&self, holder: &str) -> bool {
        holder
            .strip_prefix(CHECK_HOLDER)
            .and_then(|rest| rest.split_once(':'))
            .is_some_and(|(process, _)| process == self.process)
    }

    /// [`UidClaims::take`] for a check (`what`: `probes`, `image`): the
    /// id is being taken for as long as the answer lives.
    pub async fn take_for_check(
        &self,
        what: &str,
        elsewhere: &BTreeSet<u32>,
    ) -> io::Result<Option<CheckUid<'_>>> {
        let holder = self.check_holder(what);
        Ok(self
            .take(&holder, elsewhere)
            .await?
            .map(|taken| CheckUid { taken, holder }))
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
    /// claim once its member no longer holds ([`UidClaims::fence_by`]):
    /// that is closed for a succession, but for one window: the former
    /// Hub learns that its member is gone at its next heartbeat (every
    /// 5 s), and one whose heartbeat cannot reach the database holds by
    /// its own clock until the fence's deadline (20 s after its last
    /// heartbeat was sent). A successor that took over at once by the
    /// pod proof can meet it in that window. Several
    /// live replicas (release 3; `openseat-hub check` beside a running
    /// Hub is a second process on the same claims too) are not closed by
    /// that. What is done, and what stays open for piece 6.3:
    ///
    /// 1. The claim is opened, read, and looked at once more by its
    ///    name immediately before it is unlinked: the name must still be
    ///    the file that was read (the same device and inode), so a claim
    ///    that was given back and taken again in between is another
    ///    file, and stays. **The window that remains** is between that
    ///    last look and the unlink, two system calls of one process:
    ///    another process that removes this claim and takes the id again
    ///    exactly there loses its new claim. Nothing a single process
    ///    can do closes it; a lock that both processes take would.
    /// 2. An `emptying` claim (a maintenance pod that empties a tree as
    ///    a build's id) is known as being taken only in the process
    ///    that made it. Another process's housekeeping gives it back
    ///    once it is older than the claims' settling time (120 s) and no
    ///    pod is listed as the id, which is so before the pod is made
    ///    and between two tries.
    /// 3. A check of another process is taken to exist until its claim
    ///    is as old as a check pod may become (15 minutes), counted from
    ///    the claim's time, which the check refreshes before each pod it
    ///    makes as the id ([`UidClaims::refresh_check`]); a check that
    ///    finds its claim gone, or another holder's, makes no pod as the
    ///    id. What stays open: a check that makes no pod for 15 minutes
    ///    and whose claim is given back and taken again between its
    ///    refresh and the creation of its pod.
    pub async fn give(&self, uid: u32, holder: &str) -> io::Result<bool> {
        use std::io::Read;
        use std::os::unix::fs::MetadataExt;
        // A former Hub beside its successor gives nothing back: the id
        // may be the successor's again by now (piece 6.1-G).
        if !self.is_current() {
            return Ok(false);
        }
        let (path, holder) = (self.path(uid), holder.to_owned());
        files::call(move || {
            let mut file = match std::fs::File::open(&path) {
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
            // The last look: the name is still the file that was read.
            match std::fs::symlink_metadata(&path) {
                Ok(now) if now.dev() == read.dev() && now.ino() == read.ino() => {}
                // Another claim under the name now: its holder's.
                Ok(_) => return Ok(false),
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(true),
                Err(e) => return Err(e),
            }
            match std::fs::remove_file(&path) {
                Ok(()) => Ok(true),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
                Err(e) => Err(e),
            }
        })
        .await
    }

    /// Sets the time of the claim of `uid` to now, when the claim is a
    /// check's of this process: the 15 minutes another process's
    /// housekeeping leaves a check's claim alone are counted from this
    /// time ([`Claim::age`]). A check calls it before each pod it makes
    /// as the id. `false` when the claim is gone or another holder's:
    /// the id is no longer this check's, and no pod may be made as it.
    pub async fn refresh_check(&self, uid: u32) -> io::Result<bool> {
        use std::io::Read;
        if !self.is_current() {
            return Ok(false);
        }
        let (path, process) = (self.path(uid), self.process.clone());
        files::call(move || {
            let mut file = match std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&path)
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
            let own = text
                .strip_prefix(CHECK_HOLDER)
                .and_then(|rest| rest.split_once(':'))
                .is_some_and(|(of, _)| of == process);
            if !own {
                return Ok(false);
            }
            // The file that was read, by its handle: never another claim
            // that took the name meanwhile.
            file.set_modified(std::time::SystemTime::now())?;
            Ok(true)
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
