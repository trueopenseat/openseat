//! What the launcher's test programs share: a stand-in for the agent on the
//! other end of the launcher's socket, speaking the frames of
//! `openseat_shim::wire`, and small helpers.

#![allow(dead_code)]

use openseat_shim::wire::{self, EnvEntry, Frame, Stream};
use std::io::Read;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

/// The shim tested: the one Cargo built for these tests, or the one
/// `OPENSEAT_TEST_SHIM` names (the static build, for instance).
pub static SHIM: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    std::env::var("OPENSEAT_TEST_SHIM").unwrap_or_else(|_| env!("CARGO_BIN_EXE_shim").to_owned())
});

pub const SHORT: Duration = Duration::from_secs(20);

/// How long a launcher may take to connect. One that could not start never
/// does, and the test must then fail, not wait for ever.
const CONNECTS: Duration = Duration::from_secs(60);

/// The agent's side: listens, accepts the launcher's one connection, and
/// collects what it sends.
pub struct Agent {
    _dir: tempfile::TempDir,
    pub socket: PathBuf,
    listener: UnixListener,
}

/// A launcher that connected, as the agent sees it.
pub struct Connected {
    pub stream: UnixStream,
    pub frames: Receiver<Result<Frame, String>>,
    pub seen: Vec<Frame>,
    /// While true, the agent reads no frame (a slow agent).
    pub paused: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Agent {
    pub fn new() -> Agent {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("agent.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        Agent {
            _dir: dir,
            socket,
            listener,
        }
    }

    /// The launcher's command line: `shim exec --socket <this> <extra> --
    /// <command>`; with an environment that holds nothing but `PATH`, so
    /// that what the workload sees can only be what the agent gave it.
    pub fn command(&self, extra: &[&str], command: &[&str]) -> Command {
        let mut c = Command::new(&*SHIM);
        c.arg("exec")
            .arg("--socket")
            .arg(&self.socket)
            .args(extra)
            .arg("--")
            .args(command)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("LEAK", "from-the-launchers-environment")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        c
    }

    /// Accepts the launcher's connection, within a limit, and reads its
    /// `hello`.
    pub fn accept(&self) -> Connected {
        self.listener.set_nonblocking(true).unwrap();
        let started = Instant::now();
        let stream = loop {
            match self.listener.accept() {
                Ok((stream, _)) => break stream,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => panic!("the launcher's connection cannot be accepted: {e}"),
            }
            assert!(
                started.elapsed() < CONNECTS,
                "no launcher connected within {CONNECTS:?}"
            );
            std::thread::sleep(Duration::from_millis(5));
        };
        stream.set_nonblocking(false).unwrap();
        stream.set_read_timeout(Some(SHORT)).unwrap();
        let (tx, frames) = channel();
        let mut reader = stream.try_clone().unwrap();
        let paused = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let pausing = std::sync::Arc::clone(&paused);
        std::thread::spawn(move || {
            loop {
                while pausing.load(std::sync::atomic::Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(20));
                }
                match wire::read_frame(&mut reader) {
                    Ok(Some(frame)) => {
                        if tx.send(Ok(frame)).is_err() {
                            return;
                        }
                    }
                    Ok(None) => return,
                    Err(e) => {
                        let _ = tx.send(Err(e.to_string()));
                        return;
                    }
                }
            }
        });
        let mut connected = Connected {
            stream,
            frames,
            seen: Vec::new(),
            paused,
        };
        match connected.next() {
            Frame::Hello { version, pid } => {
                assert_eq!(version, wire::VERSION);
                assert!(pid > 0);
            }
            other => panic!("the first frame is not `hello`: {other:?}"),
        }
        connected
    }
}

impl Connected {
    pub fn send(&mut self, frame: &Frame) {
        wire::write_frame(&mut self.stream, frame).unwrap();
    }

    pub fn env(&mut self, entries: &[(&str, &str)]) {
        self.send(&Frame::Env {
            entries: entries
                .iter()
                .map(|(n, v)| EnvEntry {
                    name: (*n).to_owned(),
                    value: v.as_bytes().to_vec(),
                })
                .collect(),
        });
    }

    /// The next frame, within a limit.
    pub fn next_within(&mut self, limit: Duration) -> Option<Frame> {
        match self.frames.recv_timeout(limit) {
            Ok(Ok(frame)) => {
                self.seen.push(frame.clone());
                Some(frame)
            }
            Ok(Err(e)) => panic!("the launcher's frame is bad: {e}"),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => None,
        }
    }

    pub fn next(&mut self) -> Frame {
        self.next_within(SHORT)
            .unwrap_or_else(|| panic!("no frame came; seen: {:?}", self.seen))
    }

    /// Reads frames up to and including `ended`; returns everything seen
    /// from now on.
    pub fn until_ended(&mut self) -> Vec<Frame> {
        let mut all = Vec::new();
        loop {
            let frame = self.next();
            let end = matches!(frame, Frame::Ended(_));
            all.push(frame);
            if end {
                return all;
            }
        }
    }

    /// Reads frames until one satisfies `want`.
    pub fn until(&mut self, want: impl Fn(&Frame) -> bool) -> Frame {
        loop {
            let frame = self.next();
            if want(&frame) {
                return frame;
            }
        }
    }
}

/// The output of one stream, joined, from the frames.
pub fn out_of(frames: &[Frame], stream: Stream) -> Vec<u8> {
    frames
        .iter()
        .filter_map(|f| match f {
            Frame::Out { stream: s, data } if *s == stream => Some(data.clone()),
            _ => None,
        })
        .flatten()
        .collect()
}

pub fn ended(frames: &[Frame]) -> wire::Ended {
    match frames.last() {
        Some(Frame::Ended(e)) => *e,
        other => panic!("the last frame is not `ended`: {other:?}"),
    }
}

pub fn wait_within(child: &mut Child, limit: Duration) -> std::process::ExitStatus {
    let started = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if started.elapsed() > limit {
            let _ = child.kill();
            panic!("the launcher is still running after {limit:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub fn stderr_of(child: &mut Child) -> String {
    let mut text = String::new();
    if let Some(mut e) = child.stderr.take() {
        let _ = e.read_to_string(&mut text);
    }
    text
}

pub fn alive(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|s| {
            s.rsplit_once(')')
                .map(|(_, rest)| rest.trim_start().starts_with(['R', 'S', 'D']))
        })
        .unwrap_or(false)
}

pub fn wait_for_file(path: &Path) -> String {
    let started = Instant::now();
    loop {
        if let Ok(text) = std::fs::read_to_string(path)
            && text.ends_with('\n')
        {
            return text;
        }
        assert!(
            started.elapsed() < SHORT,
            "{} did not appear",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}
