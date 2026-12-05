//! Connecting to an instance's socket without following a link (C74).
//!
//! Every kind reaches a workload through a Unix socket named `s` in the
//! instance's runtime directory, and that directory is writable by the
//! content on every kind:
//!
//! *   `systemd`: `<run_dir>/i/<id>/` belongs to the Hub's user and the
//!     instance's group, mode 1770 (`openseat-helper`, `share_socket_dir`).
//!     The instance binds `s` there itself, so `s` is the instance's: the
//!     sticky bit keeps it from the Hub's `meta.json` and environment file,
//!     not from its own entry, which it may unlink and replace with
//!     anything, a symbolic link included, at any moment. Every component
//!     above it (`<run_dir>`, `i`, the entry `<id>`) belongs to the Hub's
//!     user or to root and is not writable by the instance. So what an
//!     instance could redirect before this module was exactly the last
//!     component: a link `s` to any socket the Hub's user may connect to
//!     (another space's instance, the Hub's own sockets, a socket of the
//!     host that trusts the Hub's user), which `UnixStream::connect`
//!     followed. Nothing in the Hub's design makes a link there.
//! *   `process`: the directory is the Hub's, mode 0700, and content runs
//!     as the Hub's user, so it can change every component. That kind
//!     isolates nothing (it is for testing only); the check still keeps a
//!     link or a socket of another user from being connected to.
//!
//! What is done here, on every kind: the runtime directory is opened with
//! `O_PATH | O_DIRECTORY | O_NOFOLLOW` (so it is not itself a link; the
//! components above it are the operator's run directory and the Hub's own,
//! which content cannot write), the entry is opened relative to that
//! descriptor with `O_PATH | O_NOFOLLOW` (a link is opened as the link and
//! refused), the descriptor is checked with `fstat` (a socket, owned by the
//! uid the kind expects), and the connection is made to
//! `/proc/self/fd/<n>` of that very descriptor. The kernel resolves that
//! name to the inode the descriptor holds, never again through the
//! directory, so the inode checked is the inode connected to: replacing
//! `s` between the check and the connection cannot redirect it (the
//! replaced socket, if no longer listened on, is refused by the kernel).
//! After connecting, the peer's credentials (`SO_PEERCRED`, taken by the
//! kernel when the listener called `listen`) must name the same uid: the
//! inode's owner says who bound the name, the credentials who listens.
//!
//! What remains: the path down to the runtime directory is trusted as the
//! operator configured it (a link there is followed, as for every other
//! path of the layout); and a socket of the expected user is accepted
//! whichever of that user's processes listens on it, which is the user's
//! own business. Nothing here falls back to following a link.

use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::Path;

use rustix::fs::{FileType, Mode, OFlags};
use tokio::net::UnixStream;

/// The user a socket must belong to, and its listener run as. Given by
/// the kind from what it knows, never read from the path itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Owner {
    /// This user id: the space's user on `systemd` (and `podman`).
    Uid(u32),
    /// The Hub's own user (`process`).
    Own,
}

impl Owner {
    /// The user id this stands for.
    pub fn uid(self) -> u32 {
        match self {
            Owner::Uid(uid) => uid,
            Owner::Own => rustix::process::geteuid().as_raw(),
        }
    }
}

fn refused(what: String) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, what)
}

fn type_name(file_type: FileType) -> &'static str {
    match file_type {
        FileType::RegularFile => "a regular file",
        FileType::Directory => "a directory",
        FileType::Symlink => "a symbolic link",
        FileType::Fifo => "a named pipe",
        FileType::Socket => "a socket",
        FileType::CharacterDevice => "a character device",
        FileType::BlockDevice => "a block device",
        FileType::Unknown => "of an unknown type",
    }
}

/// Opens the socket `name` in the directory `dir` as an `O_PATH`
/// descriptor, without following a link in `dir`'s last component or in
/// `name`, and checks that it is a socket owned by `owner`.
pub fn open_socket(dir: &Path, name: &str, owner: Owner) -> io::Result<OwnedFd> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("`{}` is not a plain file name", name.escape_debug()),
        ));
    }
    let shown = dir.join(name);
    let dir_fd = rustix::fs::open(
        dir,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| {
        // Say what is there when it is not a directory; the error itself
        // is the answer otherwise. A link's target is never read.
        match std::fs::symlink_metadata(dir) {
            Ok(meta) if meta.file_type().is_symlink() => refused(format!(
                "the runtime directory `{}` is a symbolic link, which is not followed",
                dir.display()
            )),
            Ok(meta) if !meta.is_dir() => refused(format!(
                "the runtime directory `{}` is not a directory",
                dir.display()
            )),
            _ => io::Error::from(e),
        }
    })?;
    let fd = rustix::fs::openat(
        &dir_fd,
        name,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let stat = rustix::fs::fstat(&fd)?;
    let file_type = FileType::from_raw_mode(stat.st_mode);
    if file_type != FileType::Socket {
        return Err(refused(format!(
            "`{}` is {}, not a socket; it is not connected to",
            shown.display(),
            type_name(file_type)
        )));
    }
    let expected = owner.uid();
    if stat.st_uid != expected {
        return Err(refused(format!(
            "the socket `{}` belongs to uid {}, not to uid {expected}; it is not connected to",
            shown.display(),
            stat.st_uid
        )));
    }
    Ok(fd)
}

/// Connects to the socket `name` in `dir` as `open_socket` checked it,
/// through `/proc/self/fd/<n>` of its descriptor, and checks that the
/// listener runs as `owner`.
pub async fn connect(dir: &Path, name: &str, owner: Owner) -> io::Result<UnixStream> {
    let fd = open_socket(dir, name, owner)?;
    let by_descriptor = format!("/proc/self/fd/{}", fd.as_raw_fd());
    let stream = UnixStream::connect(&by_descriptor).await?;
    // The descriptor is needed until the connection is made, no longer.
    drop(fd);
    let expected = owner.uid();
    let peer = stream.peer_cred()?.uid();
    if peer != expected {
        return Err(refused(format!(
            "the socket `{}` is listened on by uid {peer}, not by uid {expected}; the \
             connection is closed",
            dir.join(name).display()
        )));
    }
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    /// A listener that counts the connections it accepts.
    struct Counted {
        accepted: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl Counted {
        fn bind(path: &Path) -> Self {
            let listener = UnixListener::bind(path).unwrap();
            listener.set_nonblocking(true).unwrap();
            let accepted = Arc::new(AtomicUsize::new(0));
            let stop = Arc::new(AtomicBool::new(false));
            let (count, done) = (Arc::clone(&accepted), Arc::clone(&stop));
            let thread = std::thread::spawn(move || {
                // Keep accepting until told to stop, then drain what is
                // queued: a connection made just before is still counted.
                loop {
                    let stopping = done.load(Ordering::SeqCst);
                    match listener.accept() {
                        Ok(_) => {
                            count.fetch_add(1, Ordering::SeqCst);
                        }
                        Err(_) if stopping => return,
                        Err(_) => std::thread::sleep(Duration::from_millis(1)),
                    }
                }
            });
            Self {
                accepted,
                stop,
                thread: Some(thread),
            }
        }

        /// Stops accepting and says how many connections there were.
        fn finish(mut self) -> usize {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(thread) = self.thread.take() {
                thread.join().unwrap();
            }
            self.accepted.load(Ordering::SeqCst)
        }
    }

    struct Dirs {
        _root: tempfile::TempDir,
        /// The runtime directory, with the socket name `s`.
        run: std::path::PathBuf,
        /// Elsewhere: where the decoy is.
        other: std::path::PathBuf,
    }

    fn dirs() -> Dirs {
        // Socket paths are limited to 107 bytes.
        let root = tempfile::Builder::new()
            .prefix("osc")
            .tempdir_in("/tmp")
            .unwrap();
        let run = root.path().join("r");
        let other = root.path().join("o");
        std::fs::create_dir(&run).unwrap();
        std::fs::create_dir(&other).unwrap();
        Dirs {
            _root: root,
            run,
            other,
        }
    }

    fn another_uid() -> Owner {
        Owner::Uid(Owner::Own.uid().wrapping_add(1))
    }

    async fn refused_with(dir: &Path, owner: Owner, words: &str) {
        let err = connect(dir, "s", owner).await.expect_err("refused");
        let text = err.to_string();
        assert!(text.contains(words), "{text}");
    }

    #[tokio::test]
    async fn the_honest_socket_is_connected_to() {
        let d = dirs();
        let honest = Counted::bind(&d.run.join("s"));
        let stream = connect(&d.run, "s", Owner::Own).await.unwrap();
        drop(stream);
        assert!(open_socket(&d.run, "s", Owner::Own).is_ok());
        assert_eq!(honest.finish(), 1);
    }

    #[tokio::test]
    async fn a_link_to_another_live_socket_is_refused_and_never_connected_to() {
        let d = dirs();
        let decoy = Counted::bind(&d.other.join("d"));
        std::os::unix::fs::symlink(d.other.join("d"), d.run.join("s")).unwrap();
        refused_with(&d.run, Owner::Own, "is a symbolic link, not a socket").await;
        // Relative links, too.
        std::fs::remove_file(d.run.join("s")).unwrap();
        std::os::unix::fs::symlink("../o/d", d.run.join("s")).unwrap();
        refused_with(&d.run, Owner::Own, "is a symbolic link").await;
        assert_eq!(decoy.finish(), 0, "the decoy was connected to");
    }

    #[tokio::test]
    async fn a_runtime_directory_that_is_a_link_is_refused() {
        let d = dirs();
        let decoy = Counted::bind(&d.other.join("s"));
        let link = d.run.join("l");
        std::os::unix::fs::symlink(&d.other, &link).unwrap();
        refused_with(
            &link,
            Owner::Own,
            "is a symbolic link, which is not followed",
        )
        .await;
        assert_eq!(decoy.finish(), 0);
    }

    #[tokio::test]
    async fn anything_but_a_socket_is_refused() {
        let d = dirs();
        let s = d.run.join("s");
        std::fs::write(&s, b"").unwrap();
        refused_with(&d.run, Owner::Own, "is a regular file").await;
        std::fs::remove_file(&s).unwrap();
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &s,
            FileType::Fifo,
            Mode::from_raw_mode(0o600),
            0,
        )
        .unwrap();
        refused_with(&d.run, Owner::Own, "is a named pipe").await;
        std::fs::remove_file(&s).unwrap();
        std::fs::create_dir(&s).unwrap();
        refused_with(&d.run, Owner::Own, "is a directory").await;
        std::fs::remove_dir(&s).unwrap();
        std::os::unix::fs::symlink(d.other.join("nothing"), &s).unwrap();
        refused_with(&d.run, Owner::Own, "is a symbolic link").await;
        std::fs::remove_file(&s).unwrap();
        // Nothing there: the plain error.
        let err = connect(&d.run, "s", Owner::Own).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        // A name that is not one entry.
        for name in ["", ".", "..", "o/s"] {
            let err = open_socket(&d.run, name, Owner::Own).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{name}");
        }
    }

    #[tokio::test]
    async fn a_socket_of_another_user_is_refused_and_never_connected_to() {
        // A second uid cannot be had unprivileged: the expected one is
        // given instead, which is what a kind does.
        let d = dirs();
        let other = Counted::bind(&d.run.join("s"));
        refused_with(&d.run, another_uid(), "belongs to uid").await;
        // A hard link to it in the runtime directory: the inode is the
        // same, and so is its owner.
        let d2 = dirs();
        std::fs::hard_link(d.run.join("s"), d2.run.join("s")).unwrap();
        refused_with(&d2.run, another_uid(), "belongs to uid").await;
        assert_eq!(other.finish(), 0);
    }

    #[tokio::test]
    async fn the_listener_must_run_as_the_expected_user() {
        // A socket given to the expected user but listened on by another
        // one: only root can make it. Unprivileged, the honest case alone.
        let d = dirs();
        let listener = Counted::bind(&d.run.join("s"));
        if Owner::Own.uid() == 0 {
            let nobody = rustix::fs::Uid::from_raw(65534);
            rustix::fs::chown(d.run.join("s"), Some(nobody), None).unwrap();
            refused_with(&d.run, Owner::Uid(65534), "is listened on by uid 0").await;
        } else {
            let stream = connect(&d.run, "s", Owner::Own).await.unwrap();
            assert_eq!(stream.peer_cred().unwrap().uid(), Owner::Own.uid());
        }
        assert_eq!(listener.finish(), 1);
    }

    #[test]
    fn swapping_the_socket_for_a_link_while_connecting_never_reaches_the_decoy() {
        let d = dirs();
        let decoy = Counted::bind(&d.other.join("d"));
        let honest_path = d.run.join("h");
        let honest = Counted::bind(&honest_path);
        let s = d.run.join("s");
        std::fs::hard_link(&honest_path, &s).unwrap();

        // The attacker swaps `s` between the honest socket and a link to
        // the decoy, each by an atomic rename, as fast as it can.
        let stop = Arc::new(AtomicBool::new(false));
        let attacker = {
            let (stop, run, decoy) = (Arc::clone(&stop), d.run.clone(), d.other.join("d"));
            std::thread::spawn(move || {
                let (link, again) = (run.join("t1"), run.join("t2"));
                let mut swaps = 0u64;
                while !stop.load(Ordering::SeqCst) {
                    let _ = std::fs::remove_file(&link);
                    std::os::unix::fs::symlink(&decoy, &link).unwrap();
                    std::fs::rename(&link, run.join("s")).unwrap();
                    let _ = std::fs::remove_file(&again);
                    std::fs::hard_link(run.join("h"), &again).unwrap();
                    std::fs::rename(&again, run.join("s")).unwrap();
                    swaps += 1;
                }
                swaps
            })
        };

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (mut connected, mut refused) = (0u32, 0u32);
        let deadline = Instant::now() + Duration::from_millis(1500);
        runtime.block_on(async {
            while Instant::now() < deadline {
                match connect(&d.run, "s", Owner::Own).await {
                    Ok(stream) => {
                        // Whatever was connected to is the honest socket.
                        drop(stream);
                        connected += 1;
                    }
                    Err(_) => refused += 1,
                }
            }
        });
        stop.store(true, Ordering::SeqCst);
        let swaps = attacker.join().unwrap();
        assert_eq!(decoy.finish(), 0, "a connection reached the decoy");
        let honest = honest.finish();
        assert_eq!(honest, connected as usize, "{refused} refused");
        assert!(swaps > 0 && connected + refused > 0);
    }

    /// Every connection to an instance goes through this module: no other
    /// `UnixStream::connect` is left in the code (tests aside) of the
    /// crates that connect to instances. The helper's socket is not an
    /// instance's.
    #[test]
    fn no_other_connection_to_a_socket_is_made_in_the_crates_that_reach_instances() {
        let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let allowed = [
            "openseat-exec/src/connect.rs",
            // The root helper's socket, which only root can replace.
            "openseat-exec/src/systemd/helper_client.rs",
        ];
        let mut found = Vec::new();
        for krate in [
            "openseat-exec",
            "openseat-proxy",
            "openseat-dispatch",
            "openseat-hub",
        ] {
            let mut stack = vec![crates.join(krate).join("src")];
            while let Some(dir) = stack.pop() {
                for entry in std::fs::read_dir(&dir).unwrap() {
                    let path = entry.unwrap().path();
                    if path.is_dir() {
                        stack.push(path);
                        continue;
                    }
                    if path.extension().is_none_or(|e| e != "rs") {
                        continue;
                    }
                    let text = std::fs::read_to_string(&path).unwrap();
                    // The code before the file's test module.
                    let code = text
                        .find("\n#[cfg(test)]\nmod ")
                        .map_or(text.as_str(), |at| &text[..at]);
                    let shown = path.strip_prefix(&crates).unwrap().to_string_lossy();
                    if allowed.iter().any(|a| shown == *a) {
                        continue;
                    }
                    for needle in ["UnixStream::connect", "connect_addr("] {
                        if code.contains(needle) {
                            found.push(format!("{shown}: {needle}"));
                        }
                    }
                }
            }
        }
        assert!(
            found.is_empty(),
            "connect through `connect::connect`: {found:?}"
        );
    }
}
