//! The trial "root is root" on the data directory (stage 5, piece 5.2b1;
//! C68).
//!
//! Several nodes can share one data directory on a network file system.
//! The helper works there as root: it gives a space's files to the
//! space's user and takes them back. A storage that maps root to another
//! user ("root squash") lets none of that happen, and a storage that
//! maps ids by name refuses an id without an account. Nothing in the
//! mount table shows either for certain, so the helper tries, in a
//! directory of its own, exactly what its work needs:
//!
//! 1.  make a directory;
//! 2.  give it to a user of the id range, one that has an account;
//! 3.  give it to an id that has no account;
//! 4.  close it, open it again and write a file inside;
//! 5.  take it back;
//! 6.  put the tree and a single file in place with the calls of a move
//!     ([`crate::files::place_new`], C70), and see that a name that holds
//!     something is not replaced.
//!
//! The directory is `probes/shared-<scratch>` in the data directory.
//! `probes` is root's, so the Hub's user cannot swap what is inside.
//! Everything is removed again, whatever the trial found.

use crate::files::{self, FileError, Owner};
use crate::request::{Done, Helper, Refusal};
use openseat_types::helper_protocol::Reply;
use std::ffi::OsStr;
use std::os::fd::OwnedFd;

fn step<T>(what: &str, done: files::Result<T>) -> Done<T> {
    done.map_err(|e| {
        let e = match e {
            FileError::NotFound(m) | FileError::Refused(m) | FileError::Failed(m) => m,
        };
        Refusal::refused(format!(
            "the trial as root on the data directory failed: the helper could not {what} \
             ({e}). Root on this node must be root on the data directory: export it to the \
             nodes without root squashing and without a mapping of ids by name"
        ))
    })
}

fn owner_is(dir: &OwnedFd, owner: Owner, what: &str) -> Done<()> {
    let stat = step(what, files::stat_fd(dir))?;
    if stat.st_uid == owner.uid && stat.st_gid == owner.gid {
        return Ok(());
    }
    Err(Refusal::refused(format!(
        "the trial as root on the data directory failed: the helper could not {what} (the \
         change was accepted, and the directory belongs to {}:{}, not to {}:{}). The storage \
         maps the ids of this node to others: export it without root squashing and without a \
         mapping of ids by name",
        stat.st_uid, stat.st_gid, owner.uid, owner.gid
    )))
}

impl Helper {
    /// Makes the trial, and removes what it made.
    pub(crate) fn probe_shared(&self, scratch: &str) -> Done<Reply> {
        let _guard = self.lock()?;
        let name = format!("shared-{scratch}");
        let data = self.data_root()?;
        let probes = step(
            "make the directory `probes` in the data directory",
            files::ensure_dir(&data, OsStr::new("probes"), Self::ROOT, 0o755),
        )?;
        if files::stat_fd(&probes)?.st_uid != 0 {
            return Err(Refusal::refused(
                "the `probes` directory in the data directory was not made by the helper, or \
                 root on this node is not root on the data directory (root squashing)",
            ));
        }
        let dir = step(
            "make a directory of its own",
            files::create_dir(&probes, OsStr::new(&name), Self::ROOT, 0o700),
        )?;
        let mut account = None;
        let tried = self.probe_shared_in(&data, &dir, &name, &mut account);
        let _ = files::remove_tree(&probes, OsStr::new(&name));
        if let Some(uid) = account {
            self.remove_account_even_if_busy(uid);
        }
        tried.map(|()| Reply::Done)
    }

    fn probe_shared_in(
        &self,
        data: &OwnedFd,
        dir: &OwnedFd,
        seed: &str,
        account: &mut Option<u32>,
    ) -> Done<()> {
        // Two ids of the range that nothing uses. Both get an account
        // when they are chosen; the second one's is removed again, so
        // that it is an id without an account.
        let users = self.free_ids(data, seed, 2)?;
        let (with_account, without) = (users[0], users[1]);
        *account = Some(with_account.uid);
        self.remove_account(without.uid)?;

        let given = step(
            "make a directory and give it to a space's user",
            files::create_dir(dir, OsStr::new("given"), with_account, 0o700),
        )?;
        owner_is(&given, with_account, "give a directory to a space's user")?;
        step(
            "give a directory to an id without an account",
            files::give_top(&given, Some(with_account), without),
        )?;
        owner_is(
            &given,
            without,
            "give a directory to an id without an account",
        )?;
        // Closed, and opened again: root must get into a directory that
        // is another user's and closed to everyone else.
        drop(given);
        let given = step(
            "open a directory that belongs to another user",
            files::open_dir(dir, OsStr::new("given")),
        )?;
        step(
            "write a file in a directory that belongs to another user",
            files::replace_with_own_file(&given, OsStr::new("file"), b"openseat\n"),
        )?;
        step(
            "take a directory back from another user",
            files::give_top(&given, Some(without), Self::ROOT),
        )?;
        owner_is(
            &given,
            Self::ROOT,
            "take a directory back from another user",
        )?;
        drop(given);

        // Putting in place, with the calls of a move (C70).
        let target = step(
            "make a directory",
            files::create_dir(dir, OsStr::new("placed"), Self::ROOT, 0o700),
        )?;
        step(
            "put a tree in place",
            self.place_new(dir, OsStr::new("given"), &target, OsStr::new("tree")),
        )?;
        let tree = step(
            "open a tree it put in place",
            files::open_dir(&target, OsStr::new("tree")),
        )?;
        if step("look at a file", files::stat_at(&tree, OsStr::new("file")))?.is_none() {
            return Err(Refusal::refused(
                "the trial as root on the data directory failed: a tree that was put in place \
                 does not hold its file",
            ));
        }
        for (name, to) in [("one", "file"), ("two", "linked")] {
            step(
                "write a file",
                files::replace_with_own_file(dir, OsStr::new(name), name.as_bytes()),
            )?;
            let placed = if to == "linked" {
                // The way of a file system without the no-replace rename:
                // a hard link.
                files::place_new_with(
                    &files::rename_noreplace_unknown,
                    dir,
                    OsStr::new(name),
                    &target,
                    OsStr::new(to),
                )
            } else {
                self.place_new(dir, OsStr::new(name), &target, OsStr::new(to))
            };
            step("put a single file in place", placed)?;
        }
        // A name that holds something is never replaced.
        step(
            "write a file",
            files::replace_with_own_file(dir, OsStr::new("three"), b"three"),
        )?;
        for to in ["file", "linked", "tree"] {
            let onto = self.place_new(dir, OsStr::new("three"), &target, OsStr::new(to));
            if !matches!(onto, Err(FileError::Refused(_))) {
                return Err(Refusal::refused(format!(
                    "the trial as root on the data directory failed: putting a file in place \
                     on a name that holds something was not refused ({})",
                    match onto {
                        Ok(()) => "it replaced what was there".to_owned(),
                        Err(e) => e.to_string(),
                    }
                )));
            }
        }
        Ok(())
    }
}
