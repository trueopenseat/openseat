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
    connect_checked(dir, name, owner, owner, Path::new(PROC_FD)).await
}

/// Where this process's descriptors are named.
const PROC_FD: &str = "/proc/self/fd";

/// `connect`, with the listener's expected user and the descriptors'
/// directory given apart, so that tests reach each check unprivileged.
async fn connect_checked(
    dir: &Path,
    name: &str,
    owner: Owner,
    listener: Owner,
    fd_dir: &Path,
) -> io::Result<UnixStream> {
    let fd = open_socket(dir, name, owner)?;
    let by_descriptor = fd_dir.join(fd.as_raw_fd().to_string());
    let stream = match UnixStream::connect(&by_descriptor).await {
        Ok(stream) => stream,
        // The descriptor is open and holds the socket's inode, so a name
        // that is not found is the descriptors' directory: `/proc` is not
        // mounted. Without it nothing is connected to, never by path.
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "cannot connect to `{}` through `{}`: {e}. Connecting to an instance \
                     needs `/proc` mounted in the Hub's view",
                    dir.join(name).display(),
                    by_descriptor.display()
                ),
            ));
        }
        Err(e) => return Err(e),
    };
    // The descriptor is needed until the connection is made, no longer.
    drop(fd);
    let expected = listener.uid();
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
        // A socket of the expected user listened on by another one needs
        // two users; the listener's expected uid is given apart instead.
        let d = dirs();
        let listener = Counted::bind(&d.run.join("s"));
        let err = connect_checked(&d.run, "s", Owner::Own, another_uid(), Path::new(PROC_FD))
            .await
            .expect_err("refused");
        assert!(err.to_string().contains("is listened on by uid"), "{err}");
        // As root, with two real users.
        if Owner::Own.uid() == 0 {
            let nobody = rustix::fs::Uid::from_raw(65534);
            rustix::fs::chown(d.run.join("s"), Some(nobody), None).unwrap();
            refused_with(&d.run, Owner::Uid(65534), "is listened on by uid 0").await;
        }
        let made = listener.finish();
        assert!((1..=2).contains(&made), "{made}");
    }

    #[tokio::test]
    async fn without_proc_nothing_is_connected_to_and_the_error_says_so() {
        let d = dirs();
        let listener = Counted::bind(&d.run.join("s"));
        let missing = d.other.join("proc/self/fd");
        let err = connect_checked(&d.run, "s", Owner::Own, Owner::Own, &missing)
            .await
            .expect_err("refused");
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert!(err.to_string().contains("needs `/proc` mounted"), "{err}");
        // A missing socket says something else.
        let err = connect(&d.other, "s", Owner::Own).await.unwrap_err();
        assert!(!err.to_string().contains("/proc"), "{err}");
        assert_eq!(listener.finish(), 0);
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

    /// The text of a source file without its test modules: each
    /// `#[cfg(test)]` item that is a `mod`, up to its closing brace.
    fn without_test_modules(text: &str) -> String {
        let mut out = String::new();
        let mut rest = text;
        while let Some(at) = rest.find("#[cfg(test)]") {
            out.push_str(&rest[..at]);
            let after = &rest[at + "#[cfg(test)]".len()..];
            let item = after.trim_start();
            if !(item.starts_with("mod ") || item.starts_with("pub mod ")) {
                out.push_str("#[cfg(test)]");
                rest = after;
                continue;
            }
            let Some(open) = after.find('{') else {
                rest = "";
                break;
            };
            let mut depth = 0usize;
            let mut end = after.len();
            for (k, c) in after[open..].char_indices() {
                match c {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            end = open + k + 1;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            rest = &after[end..];
        }
        out.push_str(rest);
        out
    }

    /// Every connection to an instance goes through this module: no other
    /// way to connect a Unix socket is left in the code (test modules
    /// aside) of any crate of the workspace, except the ones listed, each
    /// with the socket it reaches. A text search: it catches the usual
    /// spellings, an aliased import of a socket type, and the crates that
    /// connect by other means; a call through an alias of a function it
    /// cannot see.
    #[test]
    fn no_other_connection_to_a_socket_is_made_in_the_workspace() {
        let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let allowed = [
            "openseat-exec/src/connect.rs",
            // The root helper's socket, which only root can replace.
            "openseat-exec/src/systemd/helper_client.rs",
            // `openseat-pam`'s socket, a root program's, in its own
            // directory of root.
            "openseat-auth/src/pam/client.rs",
            // The helper runs as root or inside a unit, never as the Hub:
            // its probes of the sandbox and the relay of a build to its
            // proxy.
            "openseat-helper/src/probe.rs",
            "openseat-helper/src/probe_run.rs",
            "openseat-helper/src/relay.rs",
            // The shim runs inside a unit or a container, as the user of
            // the workload, never as the Hub: the relay of a build to its
            // proxy, which moved here from the helper, and its probe of
            // what a container can connect to.
            "openseat-shim/src/relay.rs",
            "openseat-shim/src/probe.rs",
            // And the build's log, written to the socket the Hub listens
            // on for it (C138(1)), when `--log` names one.
            "openseat-shim/src/exec.rs",
            // The `kubernetes` kind's pod, never the Hub: the launcher's one
            // connection to the agent's socket (C53), and the agent's relay
            // to the application's socket, both inside the pod.
            "openseat-shim/src/launcher.rs",
            "openseat-agent/src/conn.rs",
        ];
        let needles = [
            "UnixStream::connect",
            "UnixStream as ",
            "UnixDatagram",
            "connect_addr(",
            "connect_unix",
            "SockAddr::unix",
            "socket2::",
            "net::connect(",
            "sys::socket::connect",
        ];
        let mut found = Vec::new();
        let mut files = 0;
        let mut stack: Vec<_> = std::fs::read_dir(&crates)
            .unwrap()
            .map(|e| e.unwrap().path().join("src"))
            .filter(|p| p.is_dir())
            .collect();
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
                files += 1;
                let shown = path.strip_prefix(&crates).unwrap().to_string_lossy();
                if allowed.iter().any(|a| shown == *a) {
                    continue;
                }
                let code = without_test_modules(&std::fs::read_to_string(&path).unwrap());
                for needle in needles {
                    if code.contains(needle) {
                        found.push(format!("{shown}: {needle}"));
                    }
                }
            }
        }
        assert!(files > 100, "the workspace's sources were not found");
        assert!(
            found.is_empty(),
            "connect through `connect::connect`, or list the file with its reason: {found:?}"
        );
        // The stripping keeps code after a test module.
        let sample = "a\n#[cfg(test)]\nmod t { fn f() { b } }\nUnixStream::connect";
        assert_eq!(without_test_modules(sample), "a\n\nUnixStream::connect");
    }
}
