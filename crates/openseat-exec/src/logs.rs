//! Log files of instances and builds: where they are, how they are kept
//! small, and how they are read from a byte offset.
//!
//! Output is appended to these files by the workload itself, never through
//! a pipe held by the Hub, so a Hub restart neither blocks nor ends an
//! instance.

use openseat_types::id::{BuildId, InstanceId};
use openseat_types::paths::Layout;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::mpsc;

/// The longest line a reader yields. A longer line is split, so that one
/// endless line cannot fill the Hub's memory.
pub const MAX_LINE_BYTES: usize = 64 * 1024;

/// How often a following reader looks for new output.
const FOLLOW_INTERVAL: Duration = Duration::from_millis(100);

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
        let _ = pump(&path, from_offset, follow, &tx).await;
    });
    LogStream { rx }
}

async fn pump(
    path: &Path,
    mut offset: u64,
    follow: bool,
    tx: &mpsc::Sender<LogLine>,
) -> io::Result<()> {
    let mut pending: Vec<u8> = Vec::new();
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        let read_any = match tokio::fs::File::open(path).await {
            Ok(mut file) => {
                let len = file.metadata().await?.len();
                if len < offset {
                    offset = 0;
                    pending.clear();
                }
                file.seek(io::SeekFrom::Start(offset + pending.len() as u64))
                    .await?;
                let mut read_any = false;
                loop {
                    let n = file.read(&mut buf).await?;
                    if n == 0 {
                        break;
                    }
                    read_any = true;
                    pending.extend_from_slice(&buf[..n]);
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
async fn emit(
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
    let mut file = match tokio::fs::File::open(path).await {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    };
    let len = file.metadata().await?.len();
    if lines == 0 || len == 0 {
        return Ok(len);
    }
    let floor = len.saturating_sub(TAIL_MAX_BYTES);
    let mut buf = vec![0u8; 64 * 1024];
    let mut pos = len;
    let mut found = 0usize;
    // Where the earliest line seen so far begins.
    let mut earliest = None;
    while pos > floor {
        let take = usize::try_from(pos - floor).map_or(buf.len(), |n| n.min(buf.len()));
        pos -= take as u64;
        file.seek(io::SeekFrom::Start(pos)).await?;
        file.read_exact(&mut buf[..take]).await?;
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
    let len = match std::fs::metadata(path) {
        Ok(meta) => meta.len(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    if len <= max_bytes {
        return Ok(false);
    }
    if keep == 0 {
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)?
            .set_len(0)?;
        return Ok(true);
    }
    for n in (1..keep).rev() {
        match std::fs::rename(rotated(path, n), rotated(path, n + 1)) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    std::fs::copy(path, rotated(path, 1))?;
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)?
        .set_len(0)?;
    Ok(true)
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
    let file = match rustix::fs::open(
        path,
        OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    ) {
        Ok(fd) => std::fs::File::from(fd),
        Err(rustix::io::Errno::NOENT) => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() <= max_bytes {
        return Ok(false);
    }
    let len = meta.len();
    if keep > 0 {
        for n in (1..keep).rev() {
            match std::fs::rename(rotated(path, n), rotated(path, n + 1)) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        let from = len - max_bytes;
        let start = match rustix::fs::seek(&file, SeekFrom::Data(from)) {
            Ok(at) => at,
            // No data after `from`: nothing to keep.
            Err(rustix::io::Errno::NXIO) => len,
            Err(e) => return Err(e.into()),
        };
        let first = rotated(path, 1);
        let _ = std::fs::remove_file(&first);
        let mut out = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .mode(0o600)
            .open(&first)?;
        // Each run of data from `start` on; the holes between them (a
        // writer that does not append writes past an earlier truncation)
        // are not copied as zeros (F20).
        let mut at = start;
        while at < len {
            let data = match rustix::fs::seek(&file, SeekFrom::Data(at)) {
                Ok(data) if data < len => data,
                Ok(_) | Err(rustix::io::Errno::NXIO) => break,
                Err(e) => return Err(e.into()),
            };
            let hole = match rustix::fs::seek(&file, SeekFrom::Hole(data)) {
                Ok(hole) => hole.min(len),
                Err(rustix::io::Errno::NXIO) => len,
                Err(e) => return Err(e.into()),
            };
            let mut source = &file;
            io::Seek::seek(&mut source, io::SeekFrom::Start(data))?;
            io::copy(&mut io::Read::take(source, hole - data), &mut out)?;
            at = hole;
        }
    }
    file.set_len(0)?;
    Ok(true)
}

/// Appends one line to a log file, creating it if needed. Used for what the
/// Hub itself has to say in an instance's or a build's log.
pub fn append_line(path: &Path, text: &str) -> io::Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    // One write, so that lines from several writers do not interleave.
    file.write_all(format!("{}\n", text.trim_end_matches('\n')).as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn texts(lines: &[LogLine]) -> Vec<&str> {
        lines.iter().map(|l| l.text.as_str()).collect()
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
