//! Follows the log files of instances and builds and hands their lines on
//! as log records.
//!
//! The local files stay what `openseat logs` reads; this is the copy for
//! the collector. One thread polls the files it was given. It keeps at most
//! one line per file in memory, cuts lines that are too long, and notices
//! when a file is truncated, replaced or removed.

use crate::metrics::{DropCounts, Signal};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime};

/// What a line's record says about where it comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineAttributes {
    /// `openseat.space`.
    pub space: String,
    /// `openseat.version`.
    pub version: Option<String>,
    /// `openseat.instance`. Absent for build output.
    pub instance: Option<String>,
    /// `stream`: `stdout`, `stderr` or `build`.
    pub stream: String,
}

/// One line of a followed file.
#[derive(Clone, Debug)]
pub struct LogLine {
    /// The line without its line end, cut at the limit.
    pub body: String,
    /// Whether the line was longer than the limit.
    pub truncated: bool,
    /// When the line was read. The file does not say when it was written.
    pub observed: SystemTime,
    pub attributes: Arc<LineAttributes>,
}

/// Where lines go. `export` must not wait: a sink that cannot take a line
/// refuses it, and the line is counted as dropped.
pub trait LineSink: Send + Sync {
    fn export(&self, line: LogLine) -> Result<(), Refused>;
}

/// The sink did not take the line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Refused;

/// Where to begin in a file that exists when it is first followed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartAt {
    /// Export what the file already holds. Right for a file created for
    /// the instance that is being started.
    Beginning,
    /// Only what is written from now on. Right for files met again after
    /// the Hub restarted, whose content was exported before.
    End,
}

#[derive(Clone, Copy, Debug)]
pub struct LogTailConfig {
    /// How often the files are looked at.
    pub poll_interval: Duration,
    /// Longer lines are cut here; the rest of the line is skipped.
    pub max_line_bytes: usize,
    /// What is read of one file in one round, so that one busy file does
    /// not starve the others.
    pub max_bytes_per_round: usize,
}

impl Default for LogTailConfig {
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_millis(250),
            max_line_bytes: 16 * 1024,
            max_bytes_per_round: 1024 * 1024,
        }
    }
}

/// Counts since the start.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TailStats {
    /// Lines read from files.
    pub lines: u64,
    /// Lines the sink took.
    pub exported: u64,
    /// Lines the sink refused. Also counted in `openseat.telemetry.dropped`.
    pub dropped: u64,
    /// Lines read while there was no sink.
    pub discarded: u64,
    /// Lines that were cut at the limit.
    pub truncated: u64,
}

#[derive(Default)]
struct Counters {
    lines: AtomicU64,
    exported: AtomicU64,
    dropped: AtomicU64,
    discarded: AtomicU64,
    truncated: AtomicU64,
}

enum Command {
    Follow(PathBuf, Arc<LineAttributes>, StartAt),
    Unfollow(PathBuf),
    /// Read every file once more, then answer.
    Sync(Sender<()>),
    Stop,
}

/// The handle of the following thread.
pub struct LogTail {
    commands: Sender<Command>,
    counters: Arc<Counters>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl std::fmt::Debug for LogTail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LogTail")
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

impl LogTail {
    /// Starts the thread. With no sink, lines are read, counted and
    /// discarded. `drops` receives the lines the sink refuses.
    pub fn start(
        config: LogTailConfig,
        sink: Option<Arc<dyn LineSink>>,
        drops: Arc<DropCounts>,
    ) -> std::io::Result<LogTail> {
        let (commands, inbox) = mpsc::channel();
        let counters = Arc::new(Counters::default());
        let mut tailer = Tailer {
            config: LogTailConfig {
                max_line_bytes: config.max_line_bytes.max(1),
                max_bytes_per_round: config.max_bytes_per_round.max(1),
                ..config
            },
            sink,
            drops,
            counters: counters.clone(),
            files: HashMap::new(),
            chunk: vec![0u8; CHUNK],
        };
        let thread = thread::Builder::new()
            .name("openseat-logtail".into())
            .spawn(move || {
                loop {
                    match inbox.recv_timeout(tailer.config.poll_interval) {
                        Ok(Command::Follow(path, attributes, start)) => {
                            tailer.follow(path, attributes, start);
                        }
                        Ok(Command::Unfollow(path)) => tailer.unfollow(&path),
                        Ok(Command::Sync(done)) => {
                            tailer.round(true);
                            let _ = done.send(());
                        }
                        Ok(Command::Stop) | Err(RecvTimeoutError::Disconnected) => {
                            tailer.round(true);
                            return;
                        }
                        Err(RecvTimeoutError::Timeout) => tailer.round(false),
                    }
                }
            })?;
        Ok(LogTail {
            commands,
            counters,
            thread: Mutex::new(Some(thread)),
        })
    }

    /// Follows a file. The file need not exist yet. Following a path again
    /// replaces its attributes and keeps its position.
    pub fn follow(&self, path: impl Into<PathBuf>, attributes: LineAttributes, start: StartAt) {
        let _ = self
            .commands
            .send(Command::Follow(path.into(), Arc::new(attributes), start));
    }

    /// Reads the file to its end once more and stops following it. Called
    /// when an instance has ended, so that its last lines are not lost.
    pub fn unfollow(&self, path: impl Into<PathBuf>) {
        let _ = self.commands.send(Command::Unfollow(path.into()));
    }

    /// Reads every file to its end now and returns when that is done, or
    /// after `limit`. `false` if the limit passed.
    pub fn sync(&self, limit: Duration) -> bool {
        let (done, wait) = mpsc::channel();
        self.commands.send(Command::Sync(done)).is_ok() && wait.recv_timeout(limit).is_ok()
    }

    pub fn stats(&self) -> TailStats {
        let get = |c: &AtomicU64| c.load(Ordering::Relaxed);
        TailStats {
            lines: get(&self.counters.lines),
            exported: get(&self.counters.exported),
            dropped: get(&self.counters.dropped),
            discarded: get(&self.counters.discarded),
            truncated: get(&self.counters.truncated),
        }
    }

    /// Reads every file to its end and stops the thread.
    pub fn shutdown(&self) {
        let _ = self.commands.send(Command::Stop);
        let handle = self
            .thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

impl Drop for LogTail {
    fn drop(&mut self) {
        // The thread ends by itself; nobody waits for it here.
        let _ = self.commands.send(Command::Stop);
    }
}

const CHUNK: usize = 64 * 1024;

struct Followed {
    attributes: Arc<LineAttributes>,
    /// Where to begin in the first file found under the path.
    start: StartAt,
    open: Option<Open>,
    /// The line that has no line end yet. Never longer than the limit.
    partial: Vec<u8>,
    /// The line being read was cut; skip up to its line end.
    skipping: bool,
}

struct Open {
    file: File,
    dev: u64,
    ino: u64,
    offset: u64,
}

struct Tailer {
    config: LogTailConfig,
    sink: Option<Arc<dyn LineSink>>,
    drops: Arc<DropCounts>,
    counters: Arc<Counters>,
    files: HashMap<PathBuf, Followed>,
    chunk: Vec<u8>,
}

impl Tailer {
    fn follow(&mut self, path: PathBuf, attributes: Arc<LineAttributes>, start: StartAt) {
        match self.files.get_mut(&path) {
            Some(existing) => existing.attributes = attributes,
            None => {
                self.files.insert(
                    path,
                    Followed {
                        attributes,
                        start,
                        open: None,
                        partial: Vec::new(),
                        skipping: false,
                    },
                );
            }
        }
    }

    fn unfollow(&mut self, path: &Path) {
        if let Some(mut followed) = self.files.remove(path) {
            self.read(path, &mut followed, true);
            self.end_of_file(&mut followed);
        }
    }

    /// Looks at every file once. `to_end` reads all there is, whatever the
    /// limit of one round.
    fn round(&mut self, to_end: bool) {
        let mut files = std::mem::take(&mut self.files);
        for (path, followed) in &mut files {
            self.read(path, followed, to_end);
        }
        self.files = files;
    }

    fn read(&mut self, path: &Path, followed: &mut Followed, to_end: bool) {
        if followed.open.is_none() && !self.open(path, followed) {
            return;
        }
        let budget = if to_end {
            u64::MAX
        } else {
            self.config.max_bytes_per_round as u64
        };
        let at_end = self.read_open(followed, budget);

        // Has the name been given to another file, or to none? Then the
        // open file is the old one: finish it and move to the new one.
        let replaced = match (fs::metadata(path), &followed.open) {
            (Ok(now), Some(open)) => now.dev() != open.dev || now.ino() != open.ino,
            (Err(e), Some(_)) => e.kind() == ErrorKind::NotFound,
            (_, None) => false,
        };
        if replaced && at_end {
            // Lines may have arrived between the read and the check.
            self.read_open(followed, u64::MAX);
            self.end_of_file(followed);
            if self.open(path, followed) {
                self.read_open(followed, budget);
            }
        }
    }

    /// Opens the file under the path. `false` if there is none yet.
    fn open(&mut self, path: &Path, followed: &mut Followed) -> bool {
        let Ok(mut file) = File::open(path) else {
            return false;
        };
        let Ok(meta) = file.metadata() else {
            return false;
        };
        if !meta.is_file() {
            return false;
        }
        let offset = match followed.start {
            StartAt::Beginning => 0,
            StartAt::End => file.seek(SeekFrom::End(0)).unwrap_or(meta.len()),
        };
        // Only the first file is entered at its end: one that replaces it
        // is new from its first byte.
        followed.start = StartAt::Beginning;
        followed.open = Some(Open {
            file,
            dev: meta.dev(),
            ino: meta.ino(),
            offset,
        });
        true
    }

    /// Reads up to `budget` bytes. Returns whether the end was reached.
    fn read_open(&mut self, followed: &mut Followed, budget: u64) -> bool {
        let mut left = budget;
        loop {
            let Some(open) = followed.open.as_mut() else {
                return true;
            };
            let len = match open.file.metadata() {
                Ok(meta) => meta.len(),
                Err(_) => return true,
            };
            if len < open.offset {
                // Truncated in place: what was half read belongs to
                // content that is gone.
                open.offset = 0;
                followed.partial.clear();
                followed.skipping = false;
            }
            if len == open.offset {
                return true;
            }
            if left == 0 {
                return false;
            }
            let want = (len - open.offset).min(left).min(self.chunk.len() as u64) as usize;
            if open.file.seek(SeekFrom::Start(open.offset)).is_err() {
                return true;
            }
            let n = match open.file.read(&mut self.chunk[..want]) {
                Ok(0) | Err(_) => return true,
                Ok(n) => n,
            };
            open.offset += n as u64;
            left -= n as u64;
            let chunk = std::mem::take(&mut self.chunk);
            self.split(followed, &chunk[..n]);
            self.chunk = chunk;
        }
    }

    /// Cuts bytes into lines.
    fn split(&mut self, followed: &mut Followed, mut bytes: &[u8]) {
        let limit = self.config.max_line_bytes;
        while !bytes.is_empty() {
            let newline = bytes.iter().position(|b| *b == b'\n');
            let (piece, rest) = match newline {
                Some(at) => (&bytes[..at], &bytes[at + 1..]),
                None => (bytes, &bytes[bytes.len()..]),
            };
            bytes = rest;
            if !followed.skipping {
                let room = limit - followed.partial.len();
                if piece.len() > room {
                    followed.partial.extend_from_slice(&piece[..room]);
                    let line = std::mem::take(&mut followed.partial);
                    self.emit(&followed.attributes, &line, true);
                    followed.skipping = true;
                } else {
                    followed.partial.extend_from_slice(piece);
                }
            }
            if newline.is_some() {
                if !followed.skipping {
                    let line = std::mem::take(&mut followed.partial);
                    self.emit(&followed.attributes, &line, false);
                }
                followed.skipping = false;
            }
        }
    }

    /// The file is finished: what it ends with is a line, even without a
    /// line end.
    fn end_of_file(&mut self, followed: &mut Followed) {
        if !followed.partial.is_empty() && !followed.skipping {
            let line = std::mem::take(&mut followed.partial);
            self.emit(&followed.attributes, &line, false);
        }
        followed.partial.clear();
        followed.skipping = false;
        followed.open = None;
    }

    fn emit(&mut self, attributes: &Arc<LineAttributes>, line: &[u8], truncated: bool) {
        let add = |c: &AtomicU64| c.fetch_add(1, Ordering::Relaxed);
        add(&self.counters.lines);
        if truncated {
            add(&self.counters.truncated);
        }
        let Some(sink) = &self.sink else {
            add(&self.counters.discarded);
            return;
        };
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let record = LogLine {
            body: String::from_utf8_lossy(line).into_owned(),
            truncated,
            observed: SystemTime::now(),
            attributes: attributes.clone(),
        };
        match sink.export(record) {
            Ok(()) => add(&self.counters.exported),
            Err(Refused) => {
                add(&self.counters.dropped);
                self.drops.add(Signal::Logs, 1);
                0
            }
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::sync::atomic::AtomicBool;
    use std::time::Instant;

    #[derive(Default)]
    struct Collect {
        lines: Mutex<Vec<LogLine>>,
        refuse: AtomicBool,
    }

    impl Collect {
        fn bodies(&self) -> Vec<String> {
            self.lines
                .lock()
                .unwrap()
                .iter()
                .map(|l| l.body.clone())
                .collect()
        }
    }

    impl LineSink for Collect {
        fn export(&self, line: LogLine) -> Result<(), Refused> {
            if self.refuse.load(Ordering::SeqCst) {
                return Err(Refused);
            }
            self.lines.lock().unwrap().push(line);
            Ok(())
        }
    }

    struct Fixture {
        dir: tempfile::TempDir,
        sink: Arc<Collect>,
        drops: Arc<DropCounts>,
        tail: LogTail,
    }

    fn fixture_with(config: LogTailConfig) -> Fixture {
        let sink = Arc::new(Collect::default());
        let drops = Arc::new(DropCounts::default());
        let tail = LogTail::start(config, Some(sink.clone()), drops.clone()).unwrap();
        Fixture {
            dir: tempfile::tempdir().unwrap(),
            sink,
            drops,
            tail,
        }
    }

    fn fast() -> LogTailConfig {
        LogTailConfig {
            poll_interval: Duration::from_millis(10),
            ..LogTailConfig::default()
        }
    }

    fn fixture() -> Fixture {
        fixture_with(fast())
    }

    fn attrs(instance: &str) -> LineAttributes {
        LineAttributes {
            space: "demo".into(),
            version: Some("v1".into()),
            instance: Some(instance.into()),
            stream: "stdout".into(),
        }
    }

    fn append(path: &Path, text: &str) {
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        f.write_all(text.as_bytes()).unwrap();
    }

    /// Waits until the polling thread, by itself, has delivered `n` lines.
    fn wait_for_lines(sink: &Collect, n: usize) {
        let start = Instant::now();
        while sink.lines.lock().unwrap().len() < n {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "only {:?} arrived",
                sink.bodies()
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    const LIMIT: Duration = Duration::from_secs(10);

    #[test]
    fn lines_written_before_and_after_the_start_are_delivered_in_order() {
        let f = fixture();
        let path = f.dir.path().join("i1.log");
        append(&path, "one\ntwo\n");
        f.tail.follow(&path, attrs("i1"), StartAt::Beginning);
        wait_for_lines(&f.sink, 2);
        append(&path, "three\n");
        wait_for_lines(&f.sink, 3);
        append(&path, "four\nfive\n");
        wait_for_lines(&f.sink, 5);
        assert_eq!(f.sink.bodies(), ["one", "two", "three", "four", "five"]);

        let lines = f.sink.lines.lock().unwrap();
        assert_eq!(*lines[0].attributes, attrs("i1"));
        assert!(!lines[0].truncated);
        drop(lines);
        assert_eq!(
            f.tail.stats(),
            TailStats {
                lines: 5,
                exported: 5,
                ..TailStats::default()
            }
        );
    }

    #[test]
    fn starting_at_the_end_skips_what_the_file_already_holds() {
        let f = fixture();
        let path = f.dir.path().join("i1.log");
        append(&path, "old 1\nold 2\n");
        f.tail.follow(&path, attrs("i1"), StartAt::End);
        assert!(f.tail.sync(LIMIT));
        append(&path, "new\n");
        assert!(f.tail.sync(LIMIT));
        assert_eq!(f.sink.bodies(), ["new"]);
    }

    #[test]
    fn a_file_that_does_not_exist_yet_is_read_from_its_first_line_once_it_appears() {
        let f = fixture();
        let path = f.dir.path().join("later.log");
        // Even when following from the end: the file is new, so nothing in
        // it was exported before.
        f.tail.follow(&path, attrs("i1"), StartAt::Beginning);
        assert!(f.tail.sync(LIMIT));
        assert_eq!(f.sink.bodies(), Vec::<String>::new());
        append(&path, "first\n");
        wait_for_lines(&f.sink, 1);
        assert_eq!(f.sink.bodies(), ["first"]);
    }

    #[test]
    fn a_line_is_delivered_only_once_it_is_complete() {
        let f = fixture();
        let path = f.dir.path().join("i1.log");
        f.tail.follow(&path, attrs("i1"), StartAt::Beginning);
        append(&path, "half");
        assert!(f.tail.sync(LIMIT));
        assert_eq!(f.sink.bodies(), Vec::<String>::new());
        append(&path, " and half\nnext");
        assert!(f.tail.sync(LIMIT));
        assert_eq!(f.sink.bodies(), ["half and half"]);
        // The end of following ends the last line.
        f.tail.unfollow(&path);
        assert!(f.tail.sync(LIMIT));
        assert_eq!(f.sink.bodies(), ["half and half", "next"]);
    }

    #[test]
    fn a_rotated_file_is_read_to_its_end_and_the_new_file_from_its_start() {
        let f = fixture();
        let path = f.dir.path().join("i1.log");
        append(&path, "a1\n");
        f.tail.follow(&path, attrs("i1"), StartAt::Beginning);
        assert!(f.tail.sync(LIMIT));

        // Lines written just before the rotation, which no round has seen.
        append(&path, "a2\na3 without end");
        fs::rename(&path, f.dir.path().join("i1.log.1")).unwrap();
        append(&path, "b1\nb2\n");
        wait_for_lines(&f.sink, 5);
        append(&path, "b3\n");
        wait_for_lines(&f.sink, 6);
        assert_eq!(
            f.sink.bodies(),
            ["a1", "a2", "a3 without end", "b1", "b2", "b3"]
        );
    }

    #[test]
    fn a_file_truncated_in_place_is_read_again_from_its_start() {
        let f = fixture();
        let path = f.dir.path().join("i1.log");
        append(&path, "before 1\nbefore 2\nhalf a li");
        f.tail.follow(&path, attrs("i1"), StartAt::Beginning);
        assert!(f.tail.sync(LIMIT));

        OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        append(&path, "after\n");
        assert!(f.tail.sync(LIMIT));
        // The half line of the old content is not glued to the new one.
        assert_eq!(f.sink.bodies(), ["before 1", "before 2", "after"]);
    }

    #[test]
    fn a_very_long_line_is_cut_at_the_limit_and_the_next_line_is_whole() {
        let f = fixture_with(LogTailConfig {
            max_line_bytes: 100,
            ..fast()
        });
        let path = f.dir.path().join("i1.log");
        let long = "x".repeat(1_000_000);
        append(&path, &format!("short\n{long}\nafter\n"));
        // A line of exactly the limit is not cut.
        append(&path, &format!("{}\n", "y".repeat(100)));
        f.tail.follow(&path, attrs("i1"), StartAt::Beginning);
        assert!(f.tail.sync(LIMIT));

        let lines = f.sink.lines.lock().unwrap();
        let got: Vec<(usize, bool)> = lines.iter().map(|l| (l.body.len(), l.truncated)).collect();
        assert_eq!(got, [(5, false), (100, true), (5, false), (100, false)]);
        assert_eq!(lines[1].body, "x".repeat(100));
        assert_eq!(lines[2].body, "after");
        drop(lines);
        assert_eq!(f.tail.stats().truncated, 1);
        assert_eq!(f.tail.stats().lines, 4);
    }

    #[test]
    fn a_long_line_that_arrives_in_pieces_is_cut_once() {
        let f = fixture_with(LogTailConfig {
            max_line_bytes: 10,
            ..fast()
        });
        let path = f.dir.path().join("i1.log");
        f.tail.follow(&path, attrs("i1"), StartAt::Beginning);
        for piece in ["abcdef", "ghijkl", "mnopqr", "stu\nnext\n"] {
            append(&path, piece);
            assert!(f.tail.sync(LIMIT));
        }
        assert_eq!(f.sink.bodies(), ["abcdefghij", "next"]);
    }

    #[test]
    fn a_removed_file_gives_its_last_lines_and_following_goes_on() {
        let f = fixture();
        let path = f.dir.path().join("i1.log");
        let other = f.dir.path().join("i2.log");
        append(&path, "kept 1\n");
        f.tail.follow(&path, attrs("i1"), StartAt::Beginning);
        f.tail.follow(&other, attrs("i2"), StartAt::Beginning);
        assert!(f.tail.sync(LIMIT));

        append(&path, "kept 2\nlast words");
        fs::remove_file(&path).unwrap();
        assert!(f.tail.sync(LIMIT));
        assert_eq!(f.sink.bodies(), ["kept 1", "kept 2", "last words"]);

        // Nothing is repeated while the file is away, and other files are
        // still followed.
        assert!(f.tail.sync(LIMIT));
        append(&other, "other\n");
        wait_for_lines(&f.sink, 4);

        // A file that comes back under the name is followed again.
        append(&path, "back\n");
        wait_for_lines(&f.sink, 5);
        assert_eq!(
            f.sink.bodies(),
            ["kept 1", "kept 2", "last words", "other", "back"]
        );
    }

    #[test]
    fn a_removed_directory_does_not_stop_the_thread() {
        let f = fixture();
        let sub = f.dir.path().join("instance");
        fs::create_dir(&sub).unwrap();
        let path = sub.join("out.log");
        append(&path, "x\n");
        f.tail.follow(&path, attrs("i1"), StartAt::Beginning);
        assert!(f.tail.sync(LIMIT));
        fs::remove_dir_all(&sub).unwrap();
        assert!(f.tail.sync(LIMIT));
        assert!(f.tail.sync(LIMIT));
        assert_eq!(f.sink.bodies(), ["x"]);
    }

    #[test]
    fn something_that_is_not_a_file_is_not_read() {
        let f = fixture();
        f.tail
            .follow(f.dir.path(), attrs("i1"), StartAt::Beginning);
        assert!(f.tail.sync(LIMIT));
        assert_eq!(f.tail.stats().lines, 0);
    }

    #[test]
    fn lines_the_sink_refuses_are_counted_as_dropped() {
        let f = fixture();
        let path = f.dir.path().join("i1.log");
        f.tail.follow(&path, attrs("i1"), StartAt::Beginning);
        f.sink.refuse.store(true, Ordering::SeqCst);
        append(&path, "1\n2\n3\n");
        assert!(f.tail.sync(LIMIT));
        f.sink.refuse.store(false, Ordering::SeqCst);
        append(&path, "4\n");
        assert!(f.tail.sync(LIMIT));

        assert_eq!(f.sink.bodies(), ["4"]);
        assert_eq!(f.drops.get(Signal::Logs), 3);
        assert_eq!(
            f.tail.stats(),
            TailStats {
                lines: 4,
                exported: 1,
                dropped: 3,
                ..TailStats::default()
            }
        );
    }

    #[test]
    fn without_a_sink_lines_are_counted_and_discarded() {
        let dir = tempfile::tempdir().unwrap();
        let drops = Arc::new(DropCounts::default());
        let tail = LogTail::start(fast(), None, drops.clone()).unwrap();
        let path = dir.path().join("i1.log");
        append(&path, "1\n2\n");
        tail.follow(&path, attrs("i1"), StartAt::Beginning);
        assert!(tail.sync(LIMIT));
        append(&path, "3\n");
        assert!(tail.sync(LIMIT));
        assert_eq!(
            tail.stats(),
            TailStats {
                lines: 3,
                discarded: 3,
                ..TailStats::default()
            }
        );
        // Nothing was lost on the way to a collector, since there is none.
        assert_eq!(drops.total(), 0);
        tail.shutdown();
    }

    #[test]
    fn bytes_that_are_not_text_and_windows_line_ends_are_handled() {
        let f = fixture();
        let path = f.dir.path().join("i1.log");
        fs::write(&path, b"ok\r\n\xff\xfe bad\n\n\0nul\n").unwrap();
        f.tail.follow(&path, attrs("i1"), StartAt::Beginning);
        assert!(f.tail.sync(LIMIT));
        assert_eq!(
            f.sink.bodies(),
            ["ok", "\u{fffd}\u{fffd} bad", "", "\0nul"]
        );
    }

    #[test]
    fn a_busy_file_does_not_keep_another_file_from_being_read() {
        let f = fixture_with(LogTailConfig {
            max_bytes_per_round: 1024,
            poll_interval: Duration::from_millis(5),
            ..LogTailConfig::default()
        });
        let busy = f.dir.path().join("busy.log");
        let quiet = f.dir.path().join("quiet.log");
        let line = format!("{}\n", "b".repeat(99));
        append(&busy, &line.repeat(2000));
        append(&quiet, "q\n");
        f.tail.follow(&busy, attrs("busy"), StartAt::Beginning);
        f.tail.follow(&quiet, attrs("quiet"), StartAt::Beginning);

        let start = Instant::now();
        loop {
            let lines = f.sink.lines.lock().unwrap();
            if let Some(at) = lines.iter().position(|l| l.body == "q") {
                // The quiet file was reached after at most two rounds of
                // the busy one, not after its 2000 lines.
                assert!(at <= 30, "{at}");
                break;
            }
            drop(lines);
            assert!(start.elapsed() < LIMIT);
            thread::sleep(Duration::from_millis(2));
        }
        wait_for_lines(&f.sink, 2001);
    }

    #[test]
    fn shutting_down_delivers_what_is_left_and_ends_the_thread() {
        let f = fixture_with(LogTailConfig {
            poll_interval: Duration::from_secs(3600),
            ..LogTailConfig::default()
        });
        let path = f.dir.path().join("i1.log");
        f.tail.follow(&path, attrs("i1"), StartAt::Beginning);
        append(&path, "last\n");
        f.tail.shutdown();
        assert_eq!(f.sink.bodies(), ["last"]);
        // The handle stays usable; it only has nothing behind it.
        f.tail.follow(&path, attrs("i1"), StartAt::Beginning);
        assert!(!f.tail.sync(Duration::from_millis(50)));
        f.tail.shutdown();
    }

    #[test]
    fn following_a_path_again_changes_its_attributes_and_repeats_nothing() {
        let f = fixture();
        let path = f.dir.path().join("i1.log");
        append(&path, "1\n");
        f.tail.follow(&path, attrs("old"), StartAt::Beginning);
        assert!(f.tail.sync(LIMIT));
        f.tail.follow(&path, attrs("new"), StartAt::Beginning);
        append(&path, "2\n");
        assert!(f.tail.sync(LIMIT));
        let lines = f.sink.lines.lock().unwrap();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].attributes.instance.as_deref(), Some("old"));
        assert_eq!(lines[1].attributes.instance.as_deref(), Some("new"));
    }
}
