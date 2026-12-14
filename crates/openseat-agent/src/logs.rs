//! The instance's log (C11, C30): what the launcher sends as `out` frames,
//! appended to a file in a directory mounted in the agent's container
//! only, bounded and rotated, synced once a second, and also written to
//! the agent's own output with the same bound.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Generations kept: the file, then `.1`, then `.2`.
const GENERATIONS: u32 = 3;

pub struct LogSink {
    inner: Mutex<Inner>,
}

struct Inner {
    dir: Option<PathBuf>,
    file: Option<File>,
    size: u64,
    limit: u64,
    dirty: bool,
    echoed: u64,
    echo_stopped: bool,
}

pub const LOG_NAME: &str = "instance.log";

impl LogSink {
    /// Opens the log in `dir` (created if missing, mode 0700), never
    /// following a link at the file's name.
    pub fn open(dir: Option<&Path>, limit: u64) -> io::Result<LogSink> {
        let mut inner = Inner {
            dir: dir.map(Path::to_path_buf),
            file: None,
            size: 0,
            limit,
            dirty: false,
            echoed: 0,
            echo_stopped: false,
        };
        if let Some(d) = dir {
            std::fs::create_dir_all(d)?;
            inner.file = Some(open_log(&d.join(LOG_NAME))?);
            inner.size = inner
                .file
                .as_ref()
                .map(|f| f.metadata().map(|m| m.len()))
                .transpose()?
                .unwrap_or(0);
        }
        Ok(LogSink {
            inner: Mutex::new(inner),
        })
    }

    /// Appends output. `errors` says it came from the workload's error
    /// stream. A failure to write the file is returned and does not stop
    /// the echo.
    pub fn write(&self, errors: bool, data: &[u8]) -> io::Result<()> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.echo(errors, data);
        g.append(data)
    }

    /// Makes what was written durable. Called once a second.
    pub fn sync(&self) -> io::Result<()> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !g.dirty {
            return Ok(());
        }
        g.dirty = false;
        match &g.file {
            Some(f) => f.sync_data(),
            None => Ok(()),
        }
    }
}

fn open_log(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(path)
}

impl Inner {
    fn echo(&mut self, errors: bool, data: &[u8]) {
        if self.echo_stopped {
            return;
        }
        let room = self.limit.saturating_sub(self.echoed) as usize;
        let take = data.len().min(room);
        let out = &data[..take];
        let r = if errors {
            io::stderr().write_all(out)
        } else {
            io::stdout().write_all(out)
        };
        let _ = r;
        self.echoed += take as u64;
        if take < data.len() {
            self.echo_stopped = true;
            let _ = io::stderr().write_all(b"\n[openseat] the output went past its bound; the rest is in the instance's log only\n");
        }
    }

    fn append(&mut self, mut data: &[u8]) -> io::Result<()> {
        while !data.is_empty() {
            let Some(dir) = self.dir.clone() else {
                return Ok(());
            };
            if self.size >= self.limit {
                self.rotate(&dir)?;
            }
            let room = (self.limit - self.size).max(1) as usize;
            let (now, rest) = data.split_at(data.len().min(room));
            if let Some(f) = self.file.as_mut() {
                f.write_all(now)?;
            }
            self.size += now.len() as u64;
            self.dirty = true;
            data = rest;
        }
        Ok(())
    }

    /// At the bound: the file becomes generation 1, generation 1 becomes 2,
    /// and generation 2 is gone.
    fn rotate(&mut self, dir: &Path) -> io::Result<()> {
        if let Some(f) = self.file.take() {
            let _ = f.sync_data();
        }
        for g in (1..GENERATIONS).rev() {
            let from = if g == 1 {
                dir.join(LOG_NAME)
            } else {
                dir.join(format!("{LOG_NAME}.{}", g - 1))
            };
            let to = dir.join(format!("{LOG_NAME}.{g}"));
            match std::fs::rename(&from, &to) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        self.file = Some(open_log(&dir.join(LOG_NAME))?);
        self.size = 0;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_is_kept_bounded_and_rotated() {
        let d = tempfile::tempdir().unwrap();
        let log = LogSink::open(Some(d.path()), 10).unwrap();
        log.write(false, b"0123456789abcde").unwrap();
        log.write(true, b"XY").unwrap();
        log.sync().unwrap();
        let cur = std::fs::read(d.path().join(LOG_NAME)).unwrap();
        let g1 = std::fs::read(d.path().join(format!("{LOG_NAME}.1"))).unwrap();
        assert_eq!(g1, b"0123456789");
        assert_eq!(cur, b"abcdeXY");
        for i in 0..40 {
            log.write(false, format!("line {i}\n").as_bytes()).unwrap();
        }
        assert!(d.path().join(format!("{LOG_NAME}.2")).exists());
        assert!(!d.path().join(format!("{LOG_NAME}.3")).exists());
    }

    #[test]
    fn a_link_at_the_files_name_is_not_followed() {
        let d = tempfile::tempdir().unwrap();
        let target = d.path().join("target");
        std::fs::write(&target, b"keep").unwrap();
        std::os::unix::fs::symlink(&target, d.path().join(LOG_NAME)).unwrap();
        assert!(LogSink::open(Some(d.path()), 100).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"keep");
    }
}
