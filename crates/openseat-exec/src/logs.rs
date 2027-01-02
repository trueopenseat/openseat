//! Log files of instances and builds: where they are, how they are kept
//! small, and how they are read from a byte offset.
//!
//! Output is appended to these files by the workload itself, never through
//! a pipe held by the Hub, so a Hub restart neither blocks nor ends an
//! instance.

use crate::backend::LogSink;
use crate::env::AbortOnDrop;
use openseat_types::id::{BuildId, InstanceId};
use openseat_types::paths::Layout;
use openseat_types::shared::files;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::{mpsc, watch};

/// The longest line a reader yields. A longer line is split, so that one
/// endless line cannot fill the Hub's memory.
pub const MAX_LINE_BYTES: usize = 64 * 1024;

/// How often a following reader looks for new output.
pub(crate) const FOLLOW_INTERVAL: Duration = Duration::from_millis(100);

/// The most bytes a reader takes from a log in one guarded call.
pub(crate) const READ_BYTES: usize = 16 * 1024;

/// How often the node that writes a log syncs it (C72).
pub const SYNC_EVERY: Duration = Duration::from_secs(1);

/// The log file of an instance.
pub fn instance_log(layout: &Layout, instance: &InstanceId) -> PathBuf {
    layout.instance_logs().join(format!("{instance}.log"))
}

/// The log file of an environment build.
pub fn build_log(layout: &Layout, build: BuildId) -> PathBuf {
    layout.build_logs().join(format!("{build}.log"))
}

/// The name of the `n`th older generation of a log file. `n` starts at 1.
pub fn rotated(path: &Path, n: u32) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".{n}"));
    PathBuf::from(name)
}

/// One line of output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogLine {
    /// The line without its line ending. Bytes that are not UTF-8 are
    /// replaced.
    pub text: String,
    /// The offset just after this line: where to read from next time.
    pub next_offset: u64,
}

/// A stream of log lines. It ends when the file ends, or, when following,
/// when the stream is dropped.
#[derive(Debug)]
pub struct LogStream {
    rx: mpsc::Receiver<LogLine>,
}

impl LogStream {
    /// The next line, or `None` at the end.
    pub async fn next(&mut self) -> Option<LogLine> {
        self.rx.recv().await
    }

    /// Every remaining line. Do not call this on a following stream: it
    /// would never return.
    pub async fn collect(mut self) -> Vec<LogLine> {
        let mut lines = Vec::new();
        while let Some(line) = self.next().await {
            lines.push(line);
        }
        lines
    }

    /// A stream of the lines another reader of this crate sends: one that
    /// opens its file by a rule of its own.
    pub(crate) fn from_receiver(rx: mpsc::Receiver<LogLine>) -> Self {
        Self { rx }
    }

    /// A stream over lines held in memory, for backends without files.
    pub fn from_lines(lines: Vec<String>, from_offset: u64) -> Self {
        let (tx, rx) = mpsc::channel(lines.len().max(1));
        let mut offset = 0u64;
        for text in lines {
            offset += text.len() as u64 + 1;
            if offset > from_offset {
                // The channel has room for every line.
                let _ = tx.try_send(LogLine {
                    text,
                    next_offset: offset,
                });
            }
        }
        Self { rx }
    }
}

/// Reads a log file from a byte offset.
///
/// Without `follow` the stream ends at the end of the file and yields a
/// last line even when it has no line ending. With `follow` it waits for
/// more output, also when the file does not exist yet. If the file has
/// become shorter than the offset, it was rotated, and reading starts again
/// from its beginning.
pub fn read(path: impl Into<PathBuf>, from_offset: u64, follow: bool) -> LogStream {
    let path = path.into();
    let (tx, rx) = mpsc::channel(256);
    tokio::spawn(async move {
        // An error ends the stream; the reader sees a log that stops.
        let _ = pump(&path, from_offset, u64::MAX, follow, &tx).await;
    });
    LogStream { rx }
}

/// Follows a log file from a byte offset, and ends once `until` is reached:
/// nothing at or after it is read. A line that `until` divides is not
/// yielded.
fn follow_until(path: &Path, from_offset: u64, until: u64) -> LogStream {
    let path = path.to_owned();
    let (tx, rx) = mpsc::channel(256);
    tokio::spawn(async move {
        let _ = pump(&path, from_offset, until, true, &tx).await;
    });
    LogStream { rx }
}

async fn pump(
    path: &Path,
    mut offset: u64,
    until: u64,
    follow: bool,
    tx: &mpsc::Sender<LogLine>,
) -> io::Result<()> {
    let mut pending: Vec<u8> = Vec::new();
    loop {
        // The file is opened again for each look, its directory first
        // (C69, C72): a reader on another node than the writer's sees
        // what the writer's node has synced, and a log that was rotated
        // or that does not exist yet is found. Each step is one guarded
        // call (C74): a data directory that does not answer ends the
        // stream, and no thread of the runtime waits on it.
        let read_any = match files::open(path).await {
            Ok(file) => {
                let len = file.metadata().await?.len();
                if len < offset {
                    offset = 0;
                    pending.clear();
                }
                let mut read_any = false;
                loop {
                    let at = offset + pending.len() as u64;
                    let room = usize::try_from(until.saturating_sub(at)).unwrap_or(usize::MAX);
                    if room == 0 {
                        return Ok(());
                    }
                    let chunk = file.read_at(at, READ_BYTES.min(room)).await?;
                    if chunk.is_empty() {
                        break;
                    }
                    read_any = true;
                    pending.extend_from_slice(&chunk);
                    if !emit(&mut pending, &mut offset, tx, false).await {
                        return Ok(());
                    }
                }
                read_any
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(e) => return Err(e),
        };
        if !follow {
            emit(&mut pending, &mut offset, tx, true).await;
            return Ok(());
        }
        if !read_any {
            tokio::select! {
                () = tx.closed() => return Ok(()),
                () = tokio::time::sleep(FOLLOW_INTERVAL) => {}
            }
        }
    }
}

/// Sends the complete lines in `pending`. With `flush`, also what remains.
/// Returns false when the reader has gone away.
pub(crate) async fn emit(
    pending: &mut Vec<u8>,
    offset: &mut u64,
    tx: &mpsc::Sender<LogLine>,
    flush: bool,
) -> bool {
    loop {
        let (take, skip) = match pending.iter().position(|b| *b == b'\n') {
            Some(at) if at <= MAX_LINE_BYTES => (at, 1),
            _ if pending.len() > MAX_LINE_BYTES => (MAX_LINE_BYTES, 0),
            _ if flush && !pending.is_empty() => (pending.len(), 0),
            _ => return true,
        };
        let mut line: Vec<u8> = pending.drain(..take + skip).collect();
        line.truncate(take);
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        *offset += (take + skip) as u64;
        let line = LogLine {
            text: String::from_utf8_lossy(&line).into_owned(),
            next_offset: *offset,
        };
        if tx.send(line).await.is_err() {
            return false;
        }
    }
}

/// The most bytes [`tail_start`] looks at, counted back from the end.
pub const TAIL_MAX_BYTES: u64 = 4 * 1024 * 1024;

/// The offset at which the newest `lines` lines of a log file begin.
///
/// The file is read backwards from its end, never as a whole: a log of any
/// size costs at most [`TAIL_MAX_BYTES`] of reading and one small buffer.
/// When so many lines do not fit in that much, the offset is where the
/// first whole line within it begins. A file that does not exist begins
/// at 0.
pub async fn tail_start(path: &Path, lines: usize) -> io::Result<u64> {
    let file = match files::open(path).await {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    };
    let len = file.metadata().await?.len();
    if lines == 0 || len == 0 {
        return Ok(len);
    }
    let floor = len.saturating_sub(TAIL_MAX_BYTES);
    const BLOCK: usize = 64 * 1024;
    let mut pos = len;
    let mut found = 0usize;
    // Where the earliest line seen so far begins.
    let mut earliest = None;
    while pos > floor {
        let take = usize::try_from(pos - floor).map_or(BLOCK, |n| n.min(BLOCK));
        pos -= take as u64;
        // One guarded call for each part of a block that a read gives.
        let mut buf = Vec::with_capacity(take);
        while buf.len() < take {
            let more = file
                .read_at(pos + buf.len() as u64, take - buf.len())
                .await?;
            if more.is_empty() {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            buf.extend_from_slice(&more);
        }
        for at in (0..take).rev() {
            let here = pos + at as u64;
            // The line ending of the last line ends it and begins nothing.
            if buf[at] != b'\n' || here + 1 == len {
                continue;
            }
            earliest = Some(here + 1);
            found += 1;
            if found == lines {
                return Ok(here + 1);
            }
        }
    }
    if floor == 0 {
        // The whole file has no more lines than were asked for.
        return Ok(0);
    }
    Ok(earliest.unwrap_or(floor))
}

/// Keeps a log file under `max_bytes` by size-based rotation, keeping
/// `keep` older generations (`<file>.1` is the newest of them).
///
/// The file is copied and then emptied in place, not renamed: the workload
/// holds it open for appending and cannot be told to open a new one. Output
/// written between the copy and the emptying is lost; that is the price of
/// never holding a pipe. Returns whether a rotation happened.
pub fn rotate(path: &Path, max_bytes: u64, keep: u32) -> io::Result<bool> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let meta = match stat(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    if meta.len() <= max_bytes {
        return Ok(false);
    }
    if keep == 0 {
        empty(path)?;
        return Ok(true);
    }
    move_up(path, keep)?;
    let source = Arc::new(open_how(
        path,
        std::fs::OpenOptions::new().read(true).clone(),
    )?);
    let first = rotated(path, 1);
    let out = Arc::new(open_how(
        &first,
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            // As the log itself, as a copy of it would be.
            .mode(meta.permissions().mode() & 0o7777)
            .clone(),
    )?);
    let mut at = 0u64;
    loop {
        let copied = copy_part(&source, &out, at, u64::MAX)?;
        if copied == 0 {
            break;
        }
        at += copied;
    }
    close(source);
    close(out);
    empty(path)?;
    Ok(true)
}

/// One guarded call of code that is not a task (C74): `work` is one
/// small operation on the data directory.
fn guarded<T, F>(work: F) -> io::Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> io::Result<T> + Send + 'static,
{
    files::call_blocking(work)
}

fn stat(path: &Path) -> io::Result<std::fs::Metadata> {
    let path = path.to_owned();
    guarded(move || std::fs::metadata(path))
}

fn open_how(path: &Path, options: std::fs::OpenOptions) -> io::Result<std::fs::File> {
    let path = path.to_owned();
    guarded(move || options.open(path))
}

/// Closes a file in a guarded thread: a close on a mount that does not
/// answer may never return.
fn close(file: Arc<std::fs::File>) {
    openseat_types::shared::pool().drop_in_pool(file);
}

/// Empties a file in place.
fn empty(path: &Path) -> io::Result<()> {
    let path = path.to_owned();
    guarded(move || {
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)?
            .set_len(0)
    })
}

/// Moves the older generations of a log one up, the oldest away.
fn move_up(path: &Path, keep: u32) -> io::Result<()> {
    for n in (1..keep).rev() {
        let (from, to) = (rotated(path, n), rotated(path, n + 1));
        match guarded(move || std::fs::rename(from, to)) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Copies at most `most` bytes, and at most one part, of `source` from
/// `at` to the end of `out`: one guarded call. Returns how many bytes
/// were copied; 0 at the end of the file.
fn copy_part(
    source: &Arc<std::fs::File>,
    out: &Arc<std::fs::File>,
    at: u64,
    most: u64,
) -> io::Result<u64> {
    use std::os::unix::fs::FileExt;
    let (source, out) = (source.clone(), out.clone());
    guarded(move || {
        let want = usize::try_from(most).map_or(files::CHUNK, |most| most.min(files::CHUNK));
        let mut part = vec![0u8; want];
        let read = source.read_at(&mut part, at)?;
        io::Write::write_all(&mut &*out, &part[..read])?;
        Ok(read as u64)
    })
}

/// Rotates a log that a container appends to (C96): above `max_bytes`,
/// the generations are moved up (at most `keep`), at most the last
/// `max_bytes` of the file that hold data are copied into the first,
/// starting from the first data at or after that point (`SEEK_DATA`, so
/// that a hole a writer without `O_APPEND` left is never copied), and the
/// file is emptied in place. Output written between the copy and the
/// emptying is lost. Returns whether a rotation happened. A link in the
/// file's place is not followed.
pub fn rotate_tail(path: &Path, max_bytes: u64, keep: u32) -> io::Result<bool> {
    use rustix::fs::{Mode, OFlags, SeekFrom};
    use std::os::unix::fs::OpenOptionsExt;
    let opened = {
        let path = path.to_owned();
        guarded(move || {
            match rustix::fs::open(
                &path,
                OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
                Mode::empty(),
            ) {
                Ok(fd) => {
                    let file = std::fs::File::from(fd);
                    let meta = file.metadata()?;
                    Ok(Some((file, meta)))
                }
                Err(rustix::io::Errno::NOENT) => Ok(None),
                Err(e) => Err(e.into()),
            }
        })?
    };
    let Some((file, meta)) = opened else {
        return Ok(false);
    };
    let file = Arc::new(file);
    if !meta.is_file() || meta.len() <= max_bytes {
        close(file);
        return Ok(false);
    }
    let len = meta.len();
    if keep > 0 {
        move_up(path, keep)?;
        let from = len - max_bytes;
        let first = rotated(path, 1);
        let out = {
            let first = first.clone();
            guarded(move || {
                let _ = std::fs::remove_file(&first);
                std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
                    .mode(0o600)
                    .open(&first)
            })?
        };
        let out = Arc::new(out);
        // Each run of data from `from` on; the holes between them (a
        // writer that does not append writes past an earlier truncation)
        // are not copied as zeros (F20). Finding a run is one guarded
        // call, and so is the copy of each part of it.
        let mut at = from;
        while at < len {
            let run = {
                let file = file.clone();
                guarded(move || {
                    let data = match rustix::fs::seek(&*file, SeekFrom::Data(at)) {
                        Ok(data) if data < len => data,
                        // No data after `at`: nothing more to keep.
                        Ok(_) | Err(rustix::io::Errno::NXIO) => return Ok(None),
                        Err(e) => return Err(e.into()),
                    };
                    let hole = match rustix::fs::seek(&*file, SeekFrom::Hole(data)) {
                        Ok(hole) => hole.min(len),
                        Err(rustix::io::Errno::NXIO) => len,
                        Err(e) => return Err(e.into()),
                    };
                    Ok(Some((data, hole)))
                })?
            };
            let Some((data, hole)) = run else {
                break;
            };
            let mut done = data;
            while done < hole {
                let copied = copy_part(&file, &out, done, hole - done)?;
                if copied == 0 {
                    break;
                }
                done += copied;
            }
            at = hole;
        }
        close(out);
    }
    let emptied = {
        let file = file.clone();
        guarded(move || file.set_len(0))
    };
    close(file);
    emptied?;
    Ok(true)
}

/// Appends one line to a log file, creating it if needed. Used for what the
/// Hub itself has to say in an instance's or a build's log.
pub fn append_line(path: &Path, text: &str) -> io::Result<()> {
    use std::io::Write;
    let path = path.to_owned();
    let line = format!("{}\n", text.trim_end_matches('\n'));
    guarded(move || {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        // One write, so that lines from several writers do not interleave.
        file.write_all(line.as_bytes())
    })
}

/// How much of a build's output its log keeps. A build runs code of the
/// bundle, which can write without end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Ends {
    /// Output of at most this size is kept whole.
    pub(crate) whole: u64,
    /// Of more, this much of the beginning is kept,
    pub(crate) head: u64,
    /// and this much of the end, from its first whole line on.
    pub(crate) tail: u64,
}

/// The limit of a build's output, on every backend: about 16 MiB. A file is
/// cut once it is a MiB over that, so that it is not cut at each look.
pub(crate) const BUILD_ENDS: Ends = Ends {
    whole: 17 << 20,
    head: 14 << 20,
    tail: 2 << 20,
};

/// How often the log of a build that runs is looked at for its size.
const ENDS_INTERVAL: Duration = Duration::from_millis(250);

/// The line of the log in the place of what was left out.
pub(crate) const LEFT_OUT: &str = "openseat: the build wrote more than its log keeps; the output between here and the last part of \
     it, which follows, is left out";

/// What a person who follows the log reads once the beginning is full.
pub(crate) const LATER: &str =
    "openseat: the build has written much output; the end of it is shown once it has ended";

/// Held while a log is cut, so that no two cuts of one log mix: one of these
/// by the log's path.
static CUTS: [tokio::sync::Mutex<()>; 16] = [const { tokio::sync::Mutex::const_new(()) }; 16];

/// Keeps the output from `from` on within `ends`: above `ends.whole`, its
/// beginning stays as it is, and after a line that says so its end follows.
/// The build goes on, and appends to the same file. Returns whether the log
/// was cut. A link in the file's place is not followed.
///
/// The end is written over what is left out, behind which the build still
/// appends, and the file is then cut behind it: nothing newer can come
/// before it. What the build writes in the moment between the last look and
/// the cut is lost.
///
/// Blocks that the build reserved past the end of the file, without making it
/// longer, are freed when they alone are more than `ends.whole`. File systems
/// reserve less than that themselves for a file that grows.
async fn keep_ends(path: &Path, from: u64, ends: Ends) -> io::Result<bool> {
    use std::hash::{Hash, Hasher};
    use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
    let mut of = std::hash::DefaultHasher::new();
    path.hash(&mut of);
    let _cutting = CUTS[(of.finish() % CUTS.len() as u64) as usize]
        .lock()
        .await;
    let to_open = path.to_owned();
    let opened = files::call(move || {
        let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(flags.bits() as i32)
            .open(to_open)
    });
    let file = match opened.await {
        Ok(file) => Arc::new(file),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    let cut = async {
        let len = {
            let file = file.clone();
            files::call(move || {
                let meta = file.metadata()?;
                let len = meta.len();
                let past = (meta.blocks() * 512).saturating_sub(len);
                if len.saturating_sub(from) <= ends.whole && past > ends.whole {
                    // At its own length: no byte of it goes.
                    file.set_len(len)?;
                }
                Ok(len)
            })
            .await?
        };
        if len.saturating_sub(from) <= ends.whole {
            return Ok(false);
        }
        let mut tail: Vec<u8> = Vec::new();
        let begins = len - ends.tail;
        while (tail.len() as u64) < ends.tail {
            let (file, at) = (file.clone(), begins + tail.len() as u64);
            let want = (ends.tail - tail.len() as u64).min(files::CHUNK as u64) as usize;
            let part = files::call(move || {
                let mut part = vec![0u8; want];
                let read = file.read_at(&mut part, at)?;
                part.truncate(read);
                Ok(part)
            })
            .await?;
            if part.is_empty() {
                break;
            }
            tail.extend_from_slice(&part);
        }
        let (file, head) = (file.clone(), from + ends.head);
        files::call(move || {
            // Reads what was appended to a file behind `read_to`, at most `most` bytes:
            // the last ones.
            fn appended(
                file: &std::fs::File,
                read_to: &mut u64,
                most: usize,
            ) -> io::Result<Vec<u8>> {
                let len = file.metadata()?.len();
                let at = (*read_to).max(len.saturating_sub(most as u64));
                let mut more = vec![0u8; usize::try_from(len.saturating_sub(at)).unwrap_or(0)];
                let mut read = 0;
                while read < more.len() {
                    match file.read_at(&mut more[read..], at + read as u64)? {
                        0 => break,
                        n => read += n,
                    }
                }
                more.truncate(read);
                *read_to = at + read as u64;
                Ok(more)
            }
            let most = ends.tail as usize;
            let mut read_to = begins + tail.len() as u64;
            // What the build has written since.
            let mut more = appended(&file, &mut read_to, most)?;
            tail.append(&mut more);
            tail.drain(..tail.len().saturating_sub(most));
            // The end begins with a whole line, if it has one.
            let first = tail.iter().position(|b| *b == b'\n').map_or(0, |at| at + 1);
            let text = [format!("\n{LEFT_OUT}\n").as_bytes(), &tail[first..]].concat();
            file.write_all_at(&text, head)?;
            let mut end = head + text.len() as u64;
            // And during that write; a build that writes faster than it is
            // read is not waited for.
            for _ in 0..8 {
                let more = appended(&file, &mut read_to, files::CHUNK)?;
                if more.is_empty() {
                    break;
                }
                file.write_all_at(&more, end)?;
                end += more.len() as u64;
            }
            file.set_len(end)
        })
        .await?;
        Ok(true)
    }
    .await;
    close(file);
    cut
}

/// Keeps the whole log of a build that was cut off within one limit, once
/// nothing writes to it any more.
pub(crate) async fn keep_last(path: PathBuf) {
    look(&path, 0, BUILD_ENDS, &Arc::default()).await;
}

/// The log of a build that runs: its lines go to a sink as they come, and
/// its size is kept within [`BUILD_ENDS`]. The build writes to the file
/// itself. Dropped, it stops both, and looks at the size once more a little
/// later.
pub(crate) struct FollowedBuild {
    sink: LogSink,
    forwarded: Arc<AtomicU64>,
    follower: AbortOnDrop,
    keeper: AbortOnDrop,
    last: LastLook,
}

/// The size of a build's log, looked at once more when the build is dropped.
struct LastLook {
    path: PathBuf,
    from: u64,
    ends: Ends,
    /// Whether the log was cut; held while it is looked at, so that a last
    /// look that began before the build's end is over when the next begins.
    cut: Arc<tokio::sync::Mutex<bool>>,
    finished: bool,
}

impl Drop for LastLook {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let (path, cut) = (std::mem::take(&mut self.path), Arc::clone(&self.cut));
        let (from, ends) = (self.from, self.ends);
        runtime.spawn(async move {
            // What the Hub itself copies into the log ends with the build.
            tokio::time::sleep(ENDS_INTERVAL).await;
            look(&path, from, ends, &cut).await;
        });
    }
}

impl FollowedBuild {
    /// Follows the log at `path` from `from`, which is where this build's
    /// output begins.
    pub(crate) fn start(path: &Path, from: u64, sink: &LogSink) -> Self {
        Self::start_within(path, from, sink, BUILD_ENDS)
    }

    fn start_within(path: &Path, from: u64, sink: &LogSink, ends: Ends) -> Self {
        let forwarded = Arc::new(AtomicU64::new(from));
        let follower = {
            // What lies before the end of the head never changes: a cut
            // does not move a line that is still to be read.
            let until = from + ends.head;
            let mut stream = follow_until(path, from, until);
            let (sink, forwarded) = (sink.clone(), Arc::clone(&forwarded));
            AbortOnDrop::spawn(async move {
                while let Some(line) = stream.next().await {
                    sink.line(&line.text);
                    forwarded.store(line.next_offset, Ordering::SeqCst);
                }
                // It ends at the end of the head, or for an error before it.
                let read = forwarded.load(Ordering::SeqCst) + MAX_LINE_BYTES as u64 + 1;
                if read >= until {
                    sink.line(LATER);
                }
            })
        };
        let cut = Arc::new(tokio::sync::Mutex::new(false));
        let keeper = {
            let (path, cut) = (path.to_owned(), Arc::clone(&cut));
            AbortOnDrop::spawn(async move {
                loop {
                    tokio::time::sleep(ENDS_INTERVAL).await;
                    look(&path, from, ends, &cut).await;
                }
            })
        };
        Self {
            sink: sink.clone(),
            forwarded,
            follower,
            keeper,
            last: LastLook {
                path: path.to_owned(),
                from,
                ends,
                cut,
                finished: false,
            },
        }
    }

    /// The build has ended: the sink hears the rest of the log. Returns
    /// where the beginning ends of a log that was cut, before which no
    /// offset has changed.
    pub(crate) async fn finish(self) -> Option<u64> {
        self.keeper.stop().await;
        self.follower.stop().await;
        let mut last = self.last;
        last.finished = true;
        look(&last.path, last.from, last.ends, &last.cut).await;
        let mut rest = read(&last.path, self.forwarded.load(Ordering::SeqCst), false);
        while let Some(line) = rest.next().await {
            self.sink.line(&line.text);
        }
        let cut = *last.cut.lock().await;
        cut.then_some(last.from + last.ends.head)
    }
}

/// One look at the size of a build's log. Once begun it goes on to its end,
/// also when its caller is stopped.
async fn look(path: &Path, from: u64, ends: Ends, cut: &Arc<tokio::sync::Mutex<bool>>) {
    let (path, cut) = (path.to_owned(), Arc::clone(cut));
    let _ = tokio::spawn(async move {
        let mut cut = cut.lock().await;
        match keep_ends(&path, from, ends).await {
            Ok(now) => *cut |= now,
            Err(e) => tracing::warn!("the log of a build could not be kept small: {e}"),
        }
    })
    .await;
}

/// Syncs the logs that this node's instances, builds and runs write, so
/// that a reader on another node finds their lines (C72).
///
/// On a file system that several nodes share, what one node has written
/// is on the file server only once it is synced; until then a reader on
/// another node sees an older file. The node that owns the writers
/// therefore syncs each of their open logs once a second
/// ([`SYNC_EVERY`]). It opens a log for reading only: the workload holds
/// it for writing, and a sync through any open file of the same node
/// sends that node's unwritten parts.
///
/// Each sync is one guarded call (C74). While the data directory does
/// not answer, a round ends at its first call that is not answered, and
/// the next round starts a second later: the syncer never holds more
/// than one guarded thread.
#[derive(Debug)]
pub struct Syncer {
    task: tokio::task::JoinHandle<()>,
    synced: Arc<std::sync::atomic::AtomicU64>,
}

impl Syncer {
    /// Starts the syncer. `paths` gives the logs that are open now; a
    /// log that leaves the list is synced no more. A Hub starts it on
    /// PostgreSQL only: with SQLite there is one node, and it reads its
    /// own files.
    pub fn start(paths: watch::Receiver<Vec<PathBuf>>) -> Syncer {
        Syncer::start_every(paths, SYNC_EVERY)
    }

    #[doc(hidden)]
    pub fn start_every(mut paths: watch::Receiver<Vec<PathBuf>>, every: Duration) -> Syncer {
        let synced = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let count = synced.clone();
        let task = tokio::spawn(async move {
            let mut tick = tokio::time::interval(every);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                if paths.has_changed().is_err() {
                    // Nobody names logs any more.
                    return;
                }
                let now = paths.borrow_and_update().clone();
                let done = sync_all(&now).await;
                count.fetch_add(done as u64, std::sync::atomic::Ordering::Relaxed);
            }
        });
        Syncer { task, synced }
    }

    /// How many syncs of a log this syncer has made.
    pub fn synced(&self) -> u64 {
        self.synced.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Stops the syncer.
    pub fn stop(&self) {
        self.task.abort();
    }
}

impl Drop for Syncer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// One round: each log is opened, synced and closed. Returns how many
/// were synced. It ends at the first call that the data directory does
/// not answer.
pub async fn sync_all(paths: &[PathBuf]) -> usize {
    let mut synced = 0;
    for path in paths {
        match sync_one(path).await {
            Ok(()) => synced += 1,
            // The log is not written yet, or is gone again.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) if files::is_stuck(&e) => break,
            Err(e) => {
                tracing::debug!(log = %path.display(), "a log was not synced: {e}");
            }
        }
    }
    synced
}

async fn sync_one(path: &Path) -> io::Result<()> {
    let file = files::open(path).await?;
    file.sync().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn texts(lines: &[LogLine]) -> Vec<&str> {
        lines.iter().map(|l| l.text.as_str()).collect()
    }

    /// [`keep_ends`] for a test in a plain thread or in a task.
    fn cut_now(path: &Path, from: u64, ends: Ends) -> io::Result<bool> {
        std::thread::scope(|threads| {
            let cutting = threads.spawn(|| {
                let runtime = tokio::runtime::Builder::new_current_thread();
                let runtime = { runtime }.enable_all().build().unwrap();
                runtime.block_on(keep_ends(path, from, ends))
            });
            cutting.join().unwrap()
        })
    }

    const SMALL: Ends = Ends {
        whole: 4000,
        head: 2000,
        tail: 500,
    };

    #[test]
    fn a_log_keeps_its_ends_and_goes_on() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.log");
        assert!(!cut_now(&path, 0, SMALL).unwrap(), "no file yet");
        let line = |n: usize| format!("line {n:04}\n");
        // The writer holds the file open to append, as a build does.
        let mut out = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .unwrap();
        let text: String = (0..400).map(line).collect();
        out.write_all(text.as_bytes()).unwrap();
        assert!(
            !cut_now(&path, 0, SMALL).unwrap(),
            "4000 bytes are kept whole"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);

        // Cut twice: the beginning is the same, and there is one line for
        // what was left out.
        for (from, to) in [(400, 900), (900, 1500)] {
            let more: String = (from..to).map(line).collect();
            out.write_all(more.as_bytes()).unwrap();
            assert!(cut_now(&path, 0, SMALL).unwrap());
            let now = std::fs::read_to_string(&path).unwrap();
            assert!(now.len() < 2000 + 500 + 200, "{}", now.len());
            assert_eq!(now[..2000], text[..2000]);
            assert_eq!(now.matches(LEFT_OUT).count(), 1);
            let end = now.split_once(LEFT_OUT).unwrap().1;
            let whole: String = (to - 49..to).map(line).collect();
            assert_eq!(end, format!("\n{whole}"));
        }
        out.write_all(b"after\n").unwrap();
        let now = std::fs::read_to_string(&path).unwrap();
        assert!(now.ends_with("line 1499\nafter\n"), "{now}");

        // A link in the log's place is not followed.
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(cut_now(&link, 0, Ends { whole: 1, ..SMALL }).is_err());
    }

    /// Blocks that a build reserves past the end of its log count as what it
    /// wrote, and go without a byte of the log.
    #[test]
    fn room_reserved_past_the_end_of_a_log_is_given_back() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.log");
        let mut out = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .unwrap();
        out.write_all(b"one\ntwo\n").unwrap();
        let reserve = |out: &std::fs::File| {
            rustix::fs::fallocate(out, rustix::fs::FallocateFlags::KEEP_SIZE, 0, 64 << 20).unwrap();
        };
        let room = || std::fs::metadata(&path).unwrap().blocks() * 512;
        reserve(&out);
        assert!(room() >= 64 << 20, "{}", room());
        assert!(!cut_now(&path, 0, BUILD_ENDS).unwrap(), "no text goes");
        assert!(room() < 1 << 20, "{} bytes are still reserved", room());
        assert_eq!(std::fs::read(&path).unwrap(), b"one\ntwo\n");
        out.write_all(b"three\n").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"one\ntwo\nthree\n");

        // Of a log that is cut, both go.
        out.write_all(&vec![b'x'; 18 << 20]).unwrap();
        reserve(&out);
        assert!(cut_now(&path, 0, BUILD_ENDS).unwrap());
        assert!(room() < 17 << 20, "{}", room());
    }

    /// A build that never stops writing: what is in the log stays in the
    /// order in which it was written, however often the log is cut.
    #[test]
    fn what_a_build_writes_during_a_cut_stays_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.log");
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writer = {
            let (path, stop) = (path.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut out = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                    .unwrap();
                let mut n = 0;
                while !stop.load(Ordering::SeqCst) {
                    out.write_all(format!("line {n:012}\n").as_bytes()).unwrap();
                    n += 1;
                }
                n
            })
        };
        let ends = Ends {
            whole: 300_000,
            head: 2000,
            tail: 200_000,
        };
        let numbers = |text: &str| -> Vec<u64> {
            (text.lines())
                .filter_map(|line| line.strip_prefix("line ")?.parse().ok())
                .collect()
        };
        let began = std::time::Instant::now();
        let mut cuts = 0;
        while cuts < 300 && began.elapsed() < Duration::from_secs(60) {
            cuts += u32::from(cut_now(&path, 0, ends).unwrap());
        }
        std::thread::sleep(Duration::from_millis(50));
        stop.store(true, Ordering::SeqCst);
        let written = writer.join().unwrap();
        assert!(cuts > 20, "{cuts} cuts");
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.matches(LEFT_OUT).count(), 1);
        let seen = numbers(&text);
        for pair in seen.windows(2) {
            assert!(pair[0] < pair[1], "{} stands before {}", pair[0], pair[1]);
        }
        assert_eq!(seen.last(), Some(&(written - 1)));
    }

    /// A build that writes more while it is followed: its sink hears the
    /// beginning once, then the end.
    #[tokio::test]
    async fn a_followed_build_is_heard_once_and_to_its_end() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("b.log");
        std::fs::write(&path, "an earlier build\n").unwrap();
        let from = std::fs::metadata(&path).unwrap().len();
        let (sink, lines) = LogSink::collect();
        let followed = FollowedBuild::start_within(&path, from, &sink, SMALL);
        let cut = || {
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("is left out")
        };
        let began = std::time::Instant::now();
        let mut n = 0;
        while !cut() {
            assert!(
                began.elapsed() < Duration::from_secs(60),
                "the log is not cut"
            );
            for _ in 0..100 {
                append_line(&path, &format!("line {n:04}")).unwrap();
                n += 1;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        append_line(&path, "error: the last line").unwrap();
        // The sink hears the beginning on a task of its own.
        while lines.lock().unwrap().len() < 200 {
            assert!(
                began.elapsed() < Duration::from_secs(60),
                "the beginning is not heard"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(followed.finish().await, Some(from + 2000));
        let heard = lines.lock().unwrap().clone();
        let first: Vec<String> = (0..200).map(|n| format!("line {n:04}")).collect();
        assert_eq!(heard[..200], first);
        assert_eq!(heard.iter().filter(|l| *l == "line 0000").count(), 1);
        assert_eq!(heard.iter().filter(|l| *l == LATER).count(), 1);
        assert_eq!(heard.iter().filter(|l| *l == LEFT_OUT).count(), 1);
        assert_eq!(heard.last().unwrap(), "error: the last line");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("an earlier build\nline 0000\n"));
        assert!(text.len() <= 17 + 4000, "{}", text.len());
    }

    #[tokio::test]
    async fn the_newest_lines_are_found_from_the_end_of_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.log");
        assert_eq!(tail_start(&path, 3).await.unwrap(), 0, "no file yet");
        std::fs::write(&path, "").unwrap();
        assert_eq!(tail_start(&path, 3).await.unwrap(), 0);

        for (text, ending) in [
            ("one\ntwo\nthree\nfour\n", "\n"),
            ("one\ntwo\nthree\nfour", ""),
        ] {
            std::fs::write(&path, text).unwrap();
            for (want, expected) in [
                (1, vec!["four"]),
                (2, vec!["three", "four"]),
                (4, vec!["one", "two", "three", "four"]),
                (9, vec!["one", "two", "three", "four"]),
            ] {
                let start = tail_start(&path, want).await.unwrap();
                let lines = read(&path, start, false).collect().await;
                assert_eq!(
                    texts(&lines),
                    expected,
                    "{want} of a file ending {ending:?}"
                );
                assert_eq!(lines.last().unwrap().next_offset, text.len() as u64);
            }
            assert_eq!(tail_start(&path, 0).await.unwrap(), text.len() as u64);
        }
    }

    #[tokio::test]
    async fn the_tail_of_a_huge_log_is_found_without_reading_all_of_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.log");
        // 12 MiB of numbered lines: three times what a tail may look at.
        let mut file = std::fs::File::create(&path).unwrap();
        let mut count = 0u64;
        let mut written = 0u64;
        let mut block = String::new();
        while written < 3 * TAIL_MAX_BYTES {
            block.clear();
            for _ in 0..1000 {
                block.push_str(&format!("line {count:012} of the log of a busy instance\n"));
                count += 1;
            }
            file.write_all(block.as_bytes()).unwrap();
            written += block.len() as u64;
        }
        drop(file);

        let start = tail_start(&path, 50).await.unwrap();
        assert!(written - start < 64 * 1024, "the tail starts near the end");
        let lines = read(&path, start, false).collect().await;
        assert_eq!(lines.len(), 50);
        assert!(
            lines[49]
                .text
                .starts_with(&format!("line {:012}", count - 1))
        );
        assert!(
            lines[0]
                .text
                .starts_with(&format!("line {:012}", count - 50))
        );

        // More lines than fit in what a tail may look at: the newest whole
        // lines of that much, and never the 12 MiB.
        let start = tail_start(&path, usize::MAX).await.unwrap();
        assert!(written - start <= TAIL_MAX_BYTES);
        assert!(written - start > TAIL_MAX_BYTES - 1024);
        let mut stream = read(&path, start, false);
        let first = stream.next().await.unwrap();
        assert!(first.text.starts_with("line ") && first.text.ends_with("instance"));
    }

    #[tokio::test]
    async fn the_tail_of_one_endless_line_starts_inside_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("line.log");
        let len = TAIL_MAX_BYTES + 4096;
        std::fs::write(&path, vec![b'x'; usize::try_from(len).unwrap()]).unwrap();
        assert_eq!(tail_start(&path, 5).await.unwrap(), 4096);
    }

    #[tokio::test]
    async fn a_file_is_read_as_lines_with_offsets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.log");
        std::fs::write(&path, "one\ntwo\r\nthree").unwrap();
        let lines = read(&path, 0, false).collect().await;
        assert_eq!(texts(&lines), ["one", "two", "three"]);
        assert_eq!(lines[0].next_offset, 4);
        assert_eq!(lines[1].next_offset, 9);
        assert_eq!(lines[2].next_offset, 14);
    }

    #[tokio::test]
    async fn reading_resumes_at_an_offset_a_line_gave() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.log");
        std::fs::write(&path, "one\ntwo\nthree\n").unwrap();
        let first = read(&path, 0, false).collect().await;
        let rest = read(&path, first[0].next_offset, false).collect().await;
        assert_eq!(texts(&rest), ["two", "three"]);
        let none = read(&path, rest[1].next_offset, false).collect().await;
        assert!(none.is_empty());
    }

    #[tokio::test]
    async fn a_missing_file_is_an_empty_log() {
        let dir = tempfile::tempdir().unwrap();
        let lines = read(dir.path().join("none.log"), 0, false).collect().await;
        assert!(lines.is_empty());
    }

    #[tokio::test]
    async fn following_yields_lines_written_later_and_only_whole_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.log");
        let mut stream = read(&path, 0, true);
        // The file does not exist yet.
        let early = tokio::time::timeout(Duration::from_millis(150), stream.next()).await;
        assert!(early.is_err());
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(b"first\nhalf").unwrap();
        assert_eq!(stream.next().await.unwrap().text, "first");
        let partial = tokio::time::timeout(Duration::from_millis(250), stream.next()).await;
        assert!(partial.is_err(), "a line without its ending is not yielded");
        file.write_all(b" done\n").unwrap();
        let line = stream.next().await.unwrap();
        assert_eq!(line.text, "half done");
        assert_eq!(line.next_offset, 16);
    }

    #[tokio::test]
    async fn an_endless_line_is_split_and_bad_bytes_are_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.log");
        let mut data = vec![b'x'; MAX_LINE_BYTES * 2 + 10];
        data.extend_from_slice(b"\n\xff\xfe ok\n");
        std::fs::write(&path, &data).unwrap();
        let lines = read(&path, 0, false).collect().await;
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0].text.len(), MAX_LINE_BYTES);
        assert_eq!(lines[2].text.len(), 10);
        assert!(lines[3].text.ends_with(" ok"));
        assert_eq!(lines[3].next_offset, data.len() as u64);
    }

    #[tokio::test]
    async fn a_reader_starts_again_after_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.log");
        std::fs::write(&path, "old line one\nold line two\n").unwrap();
        let offset = read(&path, 0, false).collect().await[1].next_offset;
        assert!(rotate(&path, 10, 2).unwrap());
        append_line(&path, "new").unwrap();
        let lines = read(&path, offset, false).collect().await;
        assert_eq!(texts(&lines), ["new"]);
    }

    #[test]
    fn rotation_keeps_the_asked_number_of_generations() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.log");
        assert!(!rotate(&path, 10, 2).unwrap(), "no file, nothing to do");
        for generation in ["first", "second", "third"] {
            std::fs::write(&path, format!("{generation} generation\n")).unwrap();
            assert!(rotate(&path, 10, 2).unwrap());
            assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
        }
        let read = |p: PathBuf| std::fs::read_to_string(p).unwrap();
        assert_eq!(read(rotated(&path, 1)), "third generation\n");
        assert_eq!(read(rotated(&path, 2)), "second generation\n");
        assert!(!rotated(&path, 3).exists());
        std::fs::write(&path, "small\n").unwrap();
        assert!(!rotate(&path, 10, 2).unwrap(), "a small file is left alone");
    }

    /// [4.3-F] C96: the tail of the data is kept, never a hole, three
    /// generations, and a link in the file's place is not followed.
    #[test]
    fn a_tail_rotation_copies_the_last_data_and_never_a_hole() {
        use std::io::{Seek, Write};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("instance-a.log");
        assert!(!rotate_tail(&path, 10, 3).unwrap());
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(b"head line\n").unwrap();
        // A writer without O_APPEND after a truncation: a hole, then data.
        f.seek(std::io::SeekFrom::Start(1 << 30)).unwrap();
        f.write_all(b"after the hole\n").unwrap();
        drop(f);
        assert!(rotate_tail(&path, 64, 3).unwrap());
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
        let kept = std::fs::read(rotated(&path, 1)).unwrap();
        assert!(kept.len() <= 64, "{}", kept.len());
        assert!(kept.ends_with(b"after the hole\n"));
        assert!(!kept.contains(&0), "no zero byte of the hole is copied");
        // F20: data, a hole, data, inside the kept range: the hole after
        // the first run of data is not copied either.
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(&[b'a'; 4096]).unwrap();
        f.seek(std::io::SeekFrom::Start(1 << 20)).unwrap();
        f.write_all(b"second run\n").unwrap();
        drop(f);
        // The kept range starts 1,024 bytes before the end of the first run.
        assert!(rotate_tail(&path, (1 << 20) - 4096 + 1024 + 11, 3).unwrap());
        let kept = std::fs::read(rotated(&path, 1)).unwrap();
        assert!(
            !kept.contains(&0),
            "no zero byte of the inner hole is copied"
        );
        assert_eq!(kept.len(), 1024 + 11, "the data runs alone");
        assert!(kept.starts_with(b"aaaa") && kept.ends_with(b"second run\n"));
        for n in 0..4 {
            std::fs::write(&path, format!("{} generation {n}\n", "x".repeat(80))).unwrap();
            assert!(rotate_tail(&path, 64, 3).unwrap());
        }
        assert!(rotated(&path, 3).exists());
        assert!(!rotated(&path, 4).exists());
        assert!(
            std::fs::read_to_string(rotated(&path, 1))
                .unwrap()
                .ends_with("generation 3\n")
        );
        let link = dir.path().join("link.log");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(rotate_tail(&link, 1, 3).is_err(), "a link is not followed");
    }

    #[test]
    fn a_writer_that_holds_the_file_open_keeps_writing_after_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.log");
        let mut writer = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .unwrap();
        writer.write_all(b"before rotation\n").unwrap();
        assert!(rotate(&path, 4, 1).unwrap());
        writer.write_all(b"after\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "after\n");
    }

    #[tokio::test]
    async fn a_round_of_the_syncer_syncs_each_log_that_is_there() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.log"), dir.path().join("b.log"));
        std::fs::write(&a, "one\n").unwrap();
        std::fs::write(&b, "two\n").unwrap();
        // A log that is read-only for the Hub is synced too: the file is
        // opened for reading.
        std::fs::set_permissions(&b, std::os::unix::fs::PermissionsExt::from_mode(0o444)).unwrap();
        let missing = dir.path().join("not-yet.log");
        assert_eq!(sync_all(&[a.clone(), missing.clone(), b.clone()]).await, 2);
        // That a sync is really asked for: a file that cannot be synced
        // is not counted. The null device can be opened and refuses a
        // sync.
        let null = PathBuf::from("/dev/null");
        assert_eq!(sync_all(&[null, a.clone()]).await, 1);
        assert_eq!(sync_all(&[]).await, 0);
        assert_eq!(
            std::fs::read_to_string(&a).unwrap(),
            "one\n",
            "nothing is written"
        );
    }

    #[tokio::test]
    async fn the_syncer_syncs_the_open_logs_each_round_and_a_log_that_left_the_list_no_more() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.log");
        std::fs::write(&a, "one\n").unwrap();
        let (tx, rx) = watch::channel(vec![a.clone()]);
        let syncer = Syncer::start_every(rx, Duration::from_millis(20));
        let began = std::time::Instant::now();
        while syncer.synced() < 3 {
            assert!(
                began.elapsed() < Duration::from_secs(10),
                "no round is made"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // The list changes: the log is synced no more.
        tx.send(Vec::new()).unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let after = syncer.synced();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            syncer.synced(),
            after,
            "a log that left the list is still synced"
        );
        // And a log that joins it is.
        tx.send(vec![a]).unwrap();
        let began = std::time::Instant::now();
        while syncer.synced() == after {
            assert!(
                began.elapsed() < Duration::from_secs(10),
                "the new list is not read"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // Without anybody who names logs the syncer ends.
        drop(tx);
        let began = std::time::Instant::now();
        while !syncer.task.is_finished() {
            assert!(
                began.elapsed() < Duration::from_secs(10),
                "the syncer does not end"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[test]
    fn the_syncer_runs_once_a_second() {
        assert_eq!(SYNC_EVERY, Duration::from_secs(1));
    }

    #[tokio::test]
    async fn a_line_is_read_by_a_reader_that_opens_the_file_again_for_each_look() {
        // The reader holds no open file between two looks (C72): a file
        // put in the log's place is read from then on.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.log");
        std::fs::write(&path, "first\n").unwrap();
        let mut stream = read(&path, 0, true);
        assert_eq!(stream.next().await.unwrap().text, "first");
        let other = dir.path().join("other");
        std::fs::write(&other, "first\nsecond\n").unwrap();
        std::fs::rename(&other, &path).unwrap();
        let line = tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .expect("the file in the log's place is read")
            .unwrap();
        assert_eq!(line.text, "second");
    }

    #[tokio::test]
    async fn lines_in_memory_honour_the_offset() {
        let all = LogStream::from_lines(vec!["ab".into(), "cd".into()], 0)
            .collect()
            .await;
        assert_eq!(texts(&all), ["ab", "cd"]);
        let rest = LogStream::from_lines(vec!["ab".into(), "cd".into()], all[0].next_offset)
            .collect()
            .await;
        assert_eq!(texts(&rest), ["cd"]);
    }

    #[test]
    fn log_paths_are_under_the_layout() {
        let layout = Layout::new("/d", "/r");
        let id: InstanceId = "abcdefghijkl".parse().unwrap();
        assert_eq!(
            instance_log(&layout, &id),
            Path::new("/d/logs/instances/abcdefghijkl.log")
        );
        let build = BuildId::new();
        assert_eq!(
            build_log(&layout, build),
            PathBuf::from(format!("/d/logs/builds/{build}.log"))
        );
    }
}
