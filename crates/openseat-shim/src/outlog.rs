//! An instance's log file on the agent's side: written by one writer,
//! bounded, rotated and synced (stage 6, C30; stage 4, C96 and C138(1)).
//!
//! The launcher passes the workload's output to the agent over their
//! socket; the agent appends it to a file in a directory that only its own
//! container mounts. The file is the agent's: it is written by the space's
//! user id and what keeps the application from it is that its container
//! does not mount the directory (C10, C30), so nothing here trusts an
//! owner. The Hub opens the file without following links, and only if it is
//! a regular file.
//!
//! Two bounds, chosen by the kind of work:
//!
//! *   [`Bound::Rotate`], for a service (C96): the file is kept to at most
//!     [`LOG_BOUND`]. When a write would pass it, the generations are moved
//!     up (`<name>.1` is the newest, at most [`GENERATIONS`] are kept, the
//!     oldest goes), at most the last `max_bytes` of the file that hold data
//!     are copied into the first generation, starting from the first data at
//!     or after that point (`SEEK_DATA`, so that a hole is never copied), and
//!     the file is emptied **in place**, the same file with the same inode:
//!     the Hub's reader holds it by its offsets (`logs::read`) and the
//!     bound is the one the other kinds' logs have. Because the writer
//!     rotates its own file between two writes, nothing is lost between the
//!     copy and the emptying, which on the `podman` kind a container
//!     writing on its own can lose.
//! *   [`Bound::Cut`], for a build (C138(1)) and a run (C139(3), the
//!     configured `runs.log_limit`): the file holds the first `max_bytes`
//!     and then one line that says the rest is dropped; nothing more is
//!     written, and what is dropped is counted ([`BoundedLog::dropped`]).
//!
//! The pod's own output, where the cluster's log collection finds it, is
//! bounded by the same cut ([`CutWriter`]).
//!
//! The file is synced once a second ([`SYNC_EVERY`], S5 C72) by
//! [`SharedLog`]'s thread, and at its end.

use rustix::fs::{AtFlags, Mode, OFlags, SeekFrom};
use rustix::io::Errno;
use std::io::{self, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

/// The bound of a service's log, and of a build's: 16 MiB (C96, C138(1)).
pub const LOG_BOUND: u64 = 16 * 1024 * 1024;

/// How many older generations a rotated log keeps (C96): with the file
/// itself, four times [`LOG_BOUND`] at most.
pub const GENERATIONS: u32 = 3;

/// How often a log is synced (S5 C72).
pub const SYNC_EVERY: Duration = Duration::from_secs(1);

/// The most bytes copied by one read.
const COPY_PART: usize = 256 * 1024;

/// How a log is bounded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bound {
    /// Rotated: at most `max_bytes` in the file, `keep` older generations.
    Rotate { max_bytes: u64, keep: u32 },
    /// Cut: the first `max_bytes`, then one line, then nothing.
    Cut { max_bytes: u64 },
}

impl Bound {
    /// A service's log (C96).
    pub const SERVICE: Bound = Bound::Rotate {
        max_bytes: LOG_BOUND,
        keep: GENERATIONS,
    };
    /// A build's log (C138(1)).
    pub const BUILD: Bound = Bound::Cut {
        max_bytes: LOG_BOUND,
    };

    /// A run's log, cut at `limit` bytes (`runs.log_limit`, C139(3)).
    pub const fn run(limit: u64) -> Bound {
        Bound::Cut { max_bytes: limit }
    }

    fn max_bytes(&self) -> u64 {
        match self {
            Bound::Rotate { max_bytes, .. } | Bound::Cut { max_bytes } => *max_bytes,
        }
    }
}

/// The line that says output was dropped. It is one line, written once.
pub fn cut_line(max_bytes: u64) -> String {
    format!("[openseat: the output reached its limit of {max_bytes} bytes; the rest is dropped]\n")
}

/// Counts what has passed and says where the cut is: the one place that
/// decides it, for the file and for the pod's own output.
#[derive(Clone, Copy, Debug)]
pub struct Cut {
    max_bytes: u64,
    seen: u64,
    said: bool,
    dropped: u64,
}

/// What [`Cut::take`] decides for a write.
#[derive(Debug, PartialEq, Eq)]
pub struct Taken {
    /// How many bytes from the start of the write are kept.
    pub keep: usize,
    /// The line that says the rest is dropped: after those bytes, once.
    pub line: Option<String>,
}

impl Cut {
    pub fn new(max_bytes: u64) -> Cut {
        Cut {
            max_bytes,
            seen: 0,
            said: false,
            dropped: 0,
        }
    }

    /// A cut that starts after `seen` bytes of what is kept (a file that
    /// was there already).
    pub fn after(max_bytes: u64, seen: u64) -> Cut {
        Cut {
            seen: seen.min(max_bytes),
            said: seen > max_bytes,
            ..Cut::new(max_bytes)
        }
    }

    /// Decides for a write of `len` bytes.
    pub fn take(&mut self, len: usize) -> Taken {
        let room = self.max_bytes.saturating_sub(self.seen);
        let keep = usize::try_from(room).map_or(len, |room| room.min(len));
        self.seen += keep as u64;
        let over = len - keep;
        self.dropped += over as u64;
        let line = if over > 0 && !self.said {
            self.said = true;
            Some(cut_line(self.max_bytes))
        } else {
            None
        };
        Taken { keep, line }
    }

    /// How many bytes were dropped.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }
}

/// Writes to `inner`, cut by [`Cut`]: for the pod's own output.
pub struct CutWriter<W: Write> {
    inner: W,
    cut: Cut,
}

impl<W: Write> CutWriter<W> {
    pub fn new(inner: W, max_bytes: u64) -> CutWriter<W> {
        CutWriter {
            inner,
            cut: Cut::new(max_bytes),
        }
    }

    /// How many bytes were dropped.
    pub fn dropped(&self) -> u64 {
        self.cut.dropped()
    }
}

impl<W: Write> Write for CutWriter<W> {
    /// Always reports the whole write as taken: a writer that is cut does
    /// not push back on its source.
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let taken = self.cut.take(buf.len());
        self.inner.write_all(&buf[..taken.keep])?;
        if let Some(line) = taken.line {
            self.inner.write_all(line.as_bytes())?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// The name of generation `n` of `name`.
fn generation(name: &str, n: u32) -> String {
    format!("{name}.{n}")
}

/// A bounded log file, with one writer.
pub struct BoundedLog {
    dir: OwnedFd,
    name: String,
    file: std::fs::File,
    bound: Bound,
    /// The file's size: everything in it was written by this writer or was
    /// there at the open.
    size: u64,
    cut: Cut,
    dirty: bool,
    rotations: u64,
}

impl BoundedLog {
    /// Opens (making it, mode 0600, if it is not there) the log `name` in
    /// `dir`, appending. A link at the name is refused, and so is anything
    /// that is not a regular file: the file is opened without following
    /// links and looked at again once open. `dir` is the agent's own
    /// directory.
    pub fn open(dir: OwnedFd, name: &str, bound: Bound) -> io::Result<BoundedLog> {
        if name.is_empty() || name.contains('/') || name == "." || name == ".." {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a log's name is one name of a directory",
            ));
        }
        let fd = rustix::fs::openat(
            &dir,
            name,
            OFlags::RDWR
                | OFlags::CREATE
                | OFlags::APPEND
                | OFlags::NOFOLLOW
                | OFlags::NONBLOCK
                | OFlags::NOCTTY
                | OFlags::CLOEXEC,
            Mode::from_bits_truncate(0o600),
        )?;
        let file = std::fs::File::from(fd);
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(io::Error::other(format!("`{name}` is not a regular file")));
        }
        let size = meta.len();
        let max = bound.max_bytes();
        Ok(BoundedLog {
            dir,
            name: name.to_owned(),
            file,
            bound,
            size,
            cut: Cut::after(max, size),
            dirty: false,
            rotations: 0,
        })
    }

    /// The file's size now.
    pub fn len(&self) -> u64 {
        self.size
    }

    pub fn is_empty(&self) -> bool {
        self.size == 0
    }

    /// How many times the file was rotated.
    pub fn rotations(&self) -> u64 {
        self.rotations
    }

    /// How many bytes a cut log dropped (always 0 for a rotated one).
    pub fn dropped(&self) -> u64 {
        self.cut.dropped()
    }

    /// Appends `data`, keeping the bound.
    pub fn append(&mut self, data: &[u8]) -> io::Result<()> {
        match self.bound {
            Bound::Cut { .. } => {
                let taken = self.cut.take(data.len());
                self.write(&data[..taken.keep])?;
                if let Some(line) = taken.line {
                    self.write(line.as_bytes())?;
                }
                Ok(())
            }
            Bound::Rotate { max_bytes, .. } => {
                // Never more than the bound in one piece, and never a
                // piece that would pass it: rotate first.
                let piece = usize::try_from(max_bytes).unwrap_or(usize::MAX).max(1);
                for part in data.chunks(piece) {
                    if self.size.saturating_add(part.len() as u64) > max_bytes && self.size > 0 {
                        self.rotate()?;
                    }
                    self.write(part)?;
                }
                Ok(())
            }
        }
    }

    fn write(&mut self, data: &[u8]) -> io::Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        // The file is opened for appending: the data goes to the end,
        // whatever the position is.
        (&self.file).write_all(data)?;
        self.size += data.len() as u64;
        self.dirty = true;
        Ok(())
    }

    /// A second handle on the file, when something was written since the
    /// last sync, and the log is taken as synced: the handle is synced by
    /// the caller without the log's lock, so that appends do not wait for
    /// the disk (the file keeps its inode when it is rotated, so the handle
    /// stays the log's file). `None` when nothing was written.
    pub fn sync_handle(&mut self) -> io::Result<Option<std::fs::File>> {
        if !self.dirty {
            return Ok(None);
        }
        let handle = self.file.try_clone()?;
        self.dirty = false;
        Ok(Some(handle))
    }

    /// Makes what was written reach the disk.
    pub fn sync(&mut self) -> io::Result<()> {
        if self.dirty {
            self.file.sync_data()?;
            self.dirty = false;
        }
        Ok(())
    }

    /// Moves the generations up, copies the tail into the first and empties
    /// the file in place.
    fn rotate(&mut self) -> io::Result<()> {
        let Bound::Rotate { max_bytes, keep } = self.bound else {
            return Ok(());
        };
        let len = self.size;
        if keep > 0 {
            for n in (1..keep).rev() {
                match rustix::fs::renameat(
                    &self.dir,
                    generation(&self.name, n),
                    &self.dir,
                    generation(&self.name, n + 1),
                ) {
                    Ok(()) | Err(Errno::NOENT) => {}
                    Err(e) => return Err(e.into()),
                }
            }
            let first = generation(&self.name, 1);
            match rustix::fs::unlinkat(&self.dir, &first, AtFlags::empty()) {
                Ok(()) | Err(Errno::NOENT) => {}
                Err(e) => return Err(e.into()),
            }
            let out = rustix::fs::openat(
                &self.dir,
                &first,
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::from_bits_truncate(0o600),
            )?;
            let out = std::fs::File::from(out);
            self.copy_tail(&out, len.saturating_sub(max_bytes), len)?;
            // The copy is on the disk before the file is emptied.
            out.sync_all()?;
        }
        self.file.set_len(0)?;
        self.size = 0;
        self.dirty = true;
        self.rotations += 1;
        Ok(())
    }

    /// Copies each run of data of the file from `from` to `len` into `out`,
    /// in order: a hole is skipped, never copied as zeros.
    fn copy_tail(&self, out: &std::fs::File, from: u64, len: u64) -> io::Result<()> {
        let mut at = from;
        let mut part = vec![0u8; COPY_PART];
        while at < len {
            let data = match rustix::fs::seek(self.file.as_fd(), SeekFrom::Data(at)) {
                Ok(data) if data < len => data,
                Ok(_) | Err(Errno::NXIO) => return Ok(()),
                Err(e) => return Err(e.into()),
            };
            let hole = match rustix::fs::seek(self.file.as_fd(), SeekFrom::Hole(data)) {
                Ok(hole) => hole.min(len),
                Err(Errno::NXIO) => len,
                Err(e) => return Err(e.into()),
            };
            let mut done = data;
            while done < hole {
                let want = usize::try_from(hole - done).map_or(COPY_PART, |w| w.min(COPY_PART));
                let read = self.file.read_at(&mut part[..want], done)?;
                if read == 0 {
                    break;
                }
                (&*out).write_all(&part[..read])?;
                done += read as u64;
            }
            at = hole.max(done);
        }
        Ok(())
    }
}

impl Drop for BoundedLog {
    fn drop(&mut self) {
        let _ = self.sync();
    }
}

/// Takes a handle on the file under the lock and syncs it after the lock is
/// released: an append never waits for an `fsync`. When the sync fails the
/// log is marked dirty again.
///
/// One sync at a time: `one_at_a_time` is held from the taking of the handle
/// to the end of the `fsync`, so that a sync called while another is in the
/// disk's hands waits for it and returns only when the data it covers is
/// durable. Appends do not take it.
fn sync_outside_the_lock(log: &Mutex<BoundedLog>, one_at_a_time: &Mutex<()>) -> io::Result<()> {
    let _one = one_at_a_time
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let handle = log
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .sync_handle()?;
    if let Some(handle) = handle
        && let Err(e) = handle.sync_data()
    {
        log.lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .dirty = true;
        return Err(e);
    }
    Ok(())
}

/// A log that several threads write and that a thread of its own syncs once
/// a [`SYNC_EVERY`]. When the last handle is dropped the thread syncs once
/// more and ends.
#[derive(Clone)]
pub struct SharedLog {
    log: Arc<Mutex<BoundedLog>>,
    /// Held by a sync from taking the file's handle to the end of its fsync.
    syncing: Arc<Mutex<()>>,
    /// Dropped with the last handle: the syncing thread ends then.
    _alive: Arc<mpsc::Sender<()>>,
}

impl SharedLog {
    pub fn start(log: BoundedLog) -> io::Result<SharedLog> {
        SharedLog::start_every(log, SYNC_EVERY)
    }

    /// As [`SharedLog::start`], syncing every `every` (the tests).
    pub fn start_every(log: BoundedLog, every: Duration) -> io::Result<SharedLog> {
        let log = Arc::new(Mutex::new(log));
        let (tx, rx) = mpsc::channel::<()>();
        let one_at_a_time: Arc<Mutex<()>> = Arc::default();
        let syncing = Arc::clone(&log);
        let thread_one = Arc::clone(&one_at_a_time);
        std::thread::Builder::new()
            .name("log-sync".to_owned())
            .spawn(move || {
                loop {
                    let ending = matches!(
                        rx.recv_timeout(every),
                        Err(mpsc::RecvTimeoutError::Disconnected)
                    );
                    if let Err(e) = sync_outside_the_lock(&syncing, &thread_one) {
                        eprintln!("openseat: the log cannot be synced: {e}");
                    }
                    if ending {
                        return;
                    }
                }
            })?;
        Ok(SharedLog {
            log,
            syncing: one_at_a_time,
            _alive: Arc::new(tx),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BoundedLog> {
        self.log
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn append(&self, data: &[u8]) -> io::Result<()> {
        self.lock().append(data)
    }

    /// Syncs now, without holding the lock while the disk is written.
    pub fn sync(&self) -> io::Result<()> {
        sync_outside_the_lock(&self.log, &self.syncing)
    }

    pub fn len(&self) -> u64 {
        self.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn dropped(&self) -> u64 {
        self.lock().dropped()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn open_dir(path: &Path) -> OwnedFd {
        rustix::fs::open(
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .unwrap()
    }

    fn read(dir: &Path, name: &str) -> Vec<u8> {
        std::fs::read(dir.join(name)).unwrap()
    }

    fn rotate_bound(max: u64, keep: u32) -> Bound {
        Bound::Rotate {
            max_bytes: max,
            keep,
        }
    }

    #[test]
    fn the_production_bounds_are_those_of_the_design() {
        assert_eq!(LOG_BOUND, 16 * 1024 * 1024);
        assert_eq!(GENERATIONS, 3);
        assert_eq!(
            Bound::SERVICE,
            Bound::Rotate {
                max_bytes: 16 * 1024 * 1024,
                keep: 3
            }
        );
        assert_eq!(
            Bound::BUILD,
            Bound::Cut {
                max_bytes: 16 * 1024 * 1024
            }
        );
        assert_eq!(SYNC_EVERY, Duration::from_secs(1));
    }

    #[test]
    fn a_rotated_log_keeps_the_last_bytes_in_three_generations() {
        let tmp = tempfile::tempdir().unwrap();
        let mut log = BoundedLog::open(open_dir(tmp.path()), "log", rotate_bound(100, 3)).unwrap();
        // 10 lines of 10 bytes fill the file; each next line rotates.
        for n in 0..45 {
            log.append(format!("line {n:04}\n").as_bytes()).unwrap();
            assert!(log.len() <= 100, "the file passed its bound: {}", log.len());
        }
        let text = |name: &str| String::from_utf8(read(tmp.path(), name)).unwrap();
        // 45 lines of 10 bytes: the file holds 10 lines at most; each
        // generation is the ten lines before.
        assert_eq!(text("log").lines().next(), Some("line 0040"));
        assert_eq!(text("log.1").lines().next(), Some("line 0030"));
        assert_eq!(text("log.1").lines().last(), Some("line 0039"));
        assert_eq!(text("log.2").lines().next(), Some("line 0020"));
        assert_eq!(text("log.3").lines().next(), Some("line 0010"));
        // Only three generations: the oldest went.
        assert!(!tmp.path().join("log.4").exists());
        assert_eq!(log.rotations(), 4);
        // Nothing twice and nothing out of order, across all of them.
        let mut all = String::new();
        for name in ["log.3", "log.2", "log.1", "log"] {
            all.push_str(&text(name));
        }
        let want: String = (10..45).map(|n| format!("line {n:04}\n")).collect();
        assert_eq!(all, want);
    }

    #[test]
    fn the_file_keeps_its_inode_and_its_mode_when_it_is_rotated() {
        use std::os::unix::fs::MetadataExt;
        let tmp = tempfile::tempdir().unwrap();
        let mut log = BoundedLog::open(open_dir(tmp.path()), "log", rotate_bound(64, 3)).unwrap();
        log.append(&[b'a'; 60]).unwrap();
        let before = std::fs::metadata(tmp.path().join("log")).unwrap();
        log.append(&[b'b'; 60]).unwrap();
        let after = std::fs::metadata(tmp.path().join("log")).unwrap();
        assert_eq!(before.ino(), after.ino(), "copy and empty, not rename");
        assert_eq!(after.mode() & 0o777, 0o600);
        assert_eq!(read(tmp.path(), "log"), vec![b'b'; 60]);
        assert_eq!(read(tmp.path(), "log.1"), vec![b'a'; 60]);
    }

    #[test]
    fn one_write_larger_than_the_bound_is_split_and_bounded() {
        let tmp = tempfile::tempdir().unwrap();
        let mut log = BoundedLog::open(open_dir(tmp.path()), "log", rotate_bound(100, 2)).unwrap();
        let data: Vec<u8> = (0..450u32).map(|n| b'a' + (n % 26) as u8).collect();
        log.append(&data).unwrap();
        assert!(log.len() <= 100);
        let mut all = Vec::new();
        for name in ["log.2", "log.1", "log"] {
            all.extend(read(tmp.path(), name));
        }
        assert_eq!(all, data[450 - all.len()..]);
    }

    #[test]
    fn a_hole_in_the_file_is_not_copied_into_the_generation() {
        let tmp = tempfile::tempdir().unwrap();
        let mut log =
            BoundedLog::open(open_dir(tmp.path()), "log", rotate_bound(1 << 20, 3)).unwrap();
        log.append(b"head\n").unwrap();
        // A writer that does not append leaves a hole: made here through a
        // second descriptor, past the end of what was written.
        let path = tmp.path().join("log");
        let other = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        other.write_all_at(b"tail\n", 900_000).unwrap();
        drop(other);
        log.size = std::fs::metadata(&path).unwrap().len();
        assert!(log.size > 900_000);
        log.append(&vec![b'x'; 200_000]).unwrap();
        // The rotation copied the data and not the zeros.
        let first = read(tmp.path(), "log.1");
        // Data is found by blocks: a few blocks, not the 900 KB between.
        assert!(
            first.len() < 20_000,
            "the hole was copied: {} bytes",
            first.len()
        );
        assert!(first.starts_with(b"head\n"));
        assert!(first.windows(5).any(|w| w == b"tail\n"));
    }

    #[test]
    fn a_cut_log_holds_the_first_bytes_and_one_line() {
        let tmp = tempfile::tempdir().unwrap();
        let mut log = BoundedLog::open(open_dir(tmp.path()), "log", Bound::run(50)).unwrap();
        log.append(&[b'a'; 30]).unwrap();
        log.append(&[b'b'; 30]).unwrap();
        log.append(&[b'c'; 30]).unwrap();
        log.append(&[b'd'; 1000]).unwrap();
        let text = String::from_utf8(read(tmp.path(), "log")).unwrap();
        let (kept, line) = text.split_at(50);
        assert_eq!(kept, format!("{}{}", "a".repeat(30), "b".repeat(20)));
        assert_eq!(line, cut_line(50));
        assert_eq!(line.matches('\n').count(), 1, "one line");
        assert_eq!(log.dropped(), 10 + 30 + 1000);
        // No generation is made for a cut log.
        assert!(!tmp.path().join("log.1").exists());
    }

    #[test]
    fn a_log_that_is_there_already_counts_toward_its_cut() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("log"), [b'z'; 40]).unwrap();
        let mut log = BoundedLog::open(open_dir(tmp.path()), "log", Bound::run(50)).unwrap();
        log.append(&[b'a'; 20]).unwrap();
        let text = read(tmp.path(), "log");
        assert!(text.starts_with(&[b'z'; 40]));
        assert_eq!(&text[40..50], &[b'a'; 10]);
        assert!(text.ends_with(cut_line(50).as_bytes()));
    }

    #[test]
    fn the_pods_own_output_is_cut_the_same_way() {
        let mut out = CutWriter::new(Vec::new(), 8);
        assert_eq!(out.write(b"12345").unwrap(), 5);
        assert_eq!(out.write(b"6789ab").unwrap(), 6);
        assert_eq!(out.write(b"more").unwrap(), 4);
        let mut want = b"12345678".to_vec();
        want.extend_from_slice(cut_line(8).as_bytes());
        assert_eq!(out.inner, want);
        assert_eq!(out.dropped(), 3 + 4);
    }

    #[test]
    fn a_link_or_a_directory_at_the_logs_name_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let secret = tmp.path().join("secret");
        std::fs::write(&secret, b"secret").unwrap();
        std::os::unix::fs::symlink(&secret, tmp.path().join("log")).unwrap();
        assert!(BoundedLog::open(open_dir(tmp.path()), "log", Bound::BUILD).is_err());
        assert_eq!(std::fs::read(&secret).unwrap(), b"secret");
        std::fs::create_dir(tmp.path().join("dir")).unwrap();
        assert!(BoundedLog::open(open_dir(tmp.path()), "dir", Bound::BUILD).is_err());
        assert!(BoundedLog::open(open_dir(tmp.path()), "a/b", Bound::BUILD).is_err());
        assert!(BoundedLog::open(open_dir(tmp.path()), "..", Bound::BUILD).is_err());
    }

    #[test]
    fn a_sync_handle_is_given_once_per_write_and_appends_go_on_meanwhile() {
        let tmp = tempfile::tempdir().unwrap();
        let mut log = BoundedLog::open(open_dir(tmp.path()), "log", Bound::SERVICE).unwrap();
        assert!(log.sync_handle().unwrap().is_none());
        log.append(b"one\n").unwrap();
        let handle = log.sync_handle().unwrap().expect("something was written");
        assert!(log.sync_handle().unwrap().is_none());
        // The log is written while the handle is not yet synced.
        log.append(b"two\n").unwrap();
        handle.sync_data().unwrap();
        assert!(log.sync_handle().unwrap().is_some());
        assert_eq!(read(tmp.path(), "log"), b"one\ntwo\n");
    }

    #[test]
    fn a_sync_waits_for_the_one_in_progress_and_appends_do_not() {
        let tmp = tempfile::tempdir().unwrap();
        let log = BoundedLog::open(open_dir(tmp.path()), "log", Bound::SERVICE).unwrap();
        let shared = SharedLog::start_every(log, Duration::from_secs(3600)).unwrap();
        shared.append(b"one\n").unwrap();
        // A sync in progress: the sync lock is held, as between the taking
        // of the handle and the end of the fsync.
        let held = shared.syncing.lock().unwrap();
        let other = shared.clone();
        let (tx, rx) = mpsc::channel();
        let waiter = std::thread::spawn(move || {
            other.sync().unwrap();
            tx.send(()).unwrap();
        });
        // Appends go on; the second sync does not return.
        shared.append(b"two\n").unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
        drop(held);
        rx.recv_timeout(Duration::from_secs(10)).unwrap();
        waiter.join().unwrap();
    }

    #[test]
    fn the_syncing_thread_syncs_and_ends_with_the_last_handle() {
        let tmp = tempfile::tempdir().unwrap();
        let log = BoundedLog::open(open_dir(tmp.path()), "log", Bound::SERVICE).unwrap();
        let shared = SharedLog::start_every(log, Duration::from_millis(20)).unwrap();
        let other = shared.clone();
        shared.append(b"one\n").unwrap();
        other.append(b"two\n").unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(read(tmp.path(), "log"), b"one\ntwo\n");
        assert_eq!(shared.len(), 8);
        assert!(!shared.is_empty());
        drop(shared);
        drop(other);
    }
}
