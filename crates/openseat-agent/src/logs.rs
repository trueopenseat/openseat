//! The instance's log (C11, C30): what the launcher sends as `out` frames,
//! appended to a file in a directory mounted in the agent's container
//! only, bounded and rotated, synced once a second, and also written to
//! the agent's own output with the same bound.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use tokio::sync::{mpsc, oneshot};

/// Generations kept: the file, then `.1`, then `.2`.
const GENERATIONS: u32 = 3;

/// The log, written by a thread of its own (M5): a slow volume or a
/// back-pressured stdout holds up that thread and, through the bounded
/// queue, the read of the launcher's socket, and nothing else in the agent.
pub struct LogSink {
    tx: mpsc::Sender<Cmd>,
}

enum Cmd {
    Data { errors: bool, data: Vec<u8> },
    Sync,
    Flush(oneshot::Sender<()>),
}

/// Pieces that wait for the writer at most.
const QUEUE: usize = 64;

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
    /// following a link at the file's name, and starts the writer thread.
    ///
    /// TODO(6.1-A2 merged): this rotation is a placeholder. Switch to
    /// `openseat_shim::outlog`, which has the rotation of C30 / S4 C96
    /// (the last bytes that hold data, three generations), once both
    /// pieces are merged.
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
            std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700))?;
            inner.file = Some(open_log(&d.join(LOG_NAME))?);
            inner.size = inner
                .file
                .as_ref()
                .map(|f| f.metadata().map(|m| m.len()))
                .transpose()?
                .unwrap_or(0);
        }
        let (tx, mut rx) = mpsc::channel::<Cmd>(QUEUE);
        std::thread::Builder::new()
            .name("openseat-log".into())
            .spawn(move || {
                while let Some(cmd) = rx.blocking_recv() {
                    match cmd {
                        Cmd::Data { errors, data } => {
                            inner.echo(errors, &data);
                            let _ = inner.append(&data);
                        }
                        Cmd::Sync => inner.sync(),
                        Cmd::Flush(done) => {
                            inner.sync();
                            let _ = done.send(());
                        }
                    }
                }
                inner.sync();
            })?;
        Ok(LogSink { tx })
    }

    /// Queues output. `errors` says it came from the workload's error
    /// stream. Waits while the queue is full: the pressure reaches the
    /// launcher's socket.
    pub async fn write(&self, errors: bool, data: Vec<u8>) {
        let _ = self.tx.send(Cmd::Data { errors, data }).await;
    }

    /// Asks for a sync. Called once a second; dropped if the queue is full
    /// (the next one follows).
    pub fn request_sync(&self) {
        let _ = self.tx.try_send(Cmd::Sync);
    }

    /// Waits until everything queued is written and synced.
    pub async fn flush(&self) {
        let (tx, rx) = oneshot::channel();
        if self.tx.send(Cmd::Flush(tx)).await.is_ok() {
            let _ = rx.await;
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
    fn sync(&mut self) {
        if self.dirty {
            self.dirty = false;
            if let Some(f) = &self.file {
                let _ = f.sync_data();
            }
        }
    }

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

    #[tokio::test]
    async fn output_is_kept_bounded_and_rotated() {
        let d = tempfile::tempdir().unwrap();
        let log = LogSink::open(Some(d.path().join("log").as_path()), 10).unwrap();
        let dir = d.path().join("log");
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o700);
        log.write(false, b"0123456789abcde".to_vec()).await;
        log.write(true, b"XY".to_vec()).await;
        log.flush().await;
        let cur = std::fs::read(dir.join(LOG_NAME)).unwrap();
        let g1 = std::fs::read(dir.join(format!("{LOG_NAME}.1"))).unwrap();
        assert_eq!(g1, b"0123456789");
        assert_eq!(cur, b"abcdeXY");
        for i in 0..40 {
            log.write(false, format!("line {i}\n").into_bytes()).await;
        }
        log.flush().await;
        assert!(dir.join(format!("{LOG_NAME}.2")).exists());
        assert!(!dir.join(format!("{LOG_NAME}.3")).exists());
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
