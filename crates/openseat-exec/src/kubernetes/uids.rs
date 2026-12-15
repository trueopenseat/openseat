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
//! The probes and check pods of a backend (piece 6.1-D2) take their ids
//! through the same three calls, with a holder's name of their own and
//! the ids of pods the cluster still has as `elsewhere`.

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
/// How old a file a claim was written under is before it is swept.
const TEMP_AGE: Duration = Duration::from_secs(600);

/// The claims of one backend's `build_uids`.
#[derive(Debug)]
pub struct UidClaims {
    dir: PathBuf,
    first: u32,
    last: u32,
    /// The ids this process took whose holder has not yet written what
    /// names them (a build's note): nothing frees them meanwhile.
    taking: Mutex<BTreeSet<u32>>,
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
    pub async fn give(&self, uid: u32, holder: &str) -> io::Result<bool> {
        let (path, holder) = (self.path(uid), holder.to_owned());
        files::call(move || match std::fs::read_to_string(&path) {
            Ok(text) if text == holder => match std::fs::remove_file(&path) {
                Ok(()) => Ok(true),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
                Err(e) => Err(e),
            },
            Ok(_) => Ok(false),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
            Err(e) => Err(e),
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
}
