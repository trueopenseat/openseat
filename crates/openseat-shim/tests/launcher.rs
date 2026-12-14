//! The launcher, `shim exec --socket` (stage 6, piece 6.1-A2): the shim's
//! binary run as a child, with a stand-in for the agent on the other end of
//! the socket, speaking the frames of `openseat_shim::wire`.
//!
//! Run here, the launcher is not the first process of a pid namespace: it
//! makes itself the reaper of its descendants instead. Where `unshare --pid`
//! can be used (root), a case runs it as process 1.
//!
//! What needs AppArmor (a profile that refuses signals, and one that allows
//! them) is in `host_launcher_apparmor.rs`.

use openseat_shim::wire::{self, EnvEntry, Frame, Stream};
use std::io::Read;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

/// The shim tested: the one Cargo built for these tests, or the one
/// `OPENSEAT_TEST_SHIM` names (the static build, for instance).
static SHIM: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    std::env::var("OPENSEAT_TEST_SHIM").unwrap_or_else(|_| env!("CARGO_BIN_EXE_shim").to_owned())
});

const SHORT: Duration = Duration::from_secs(20);

/// The agent's side: listens, accepts the launcher's one connection, and
/// collects what it sends.
struct Agent {
    _dir: tempfile::TempDir,
    socket: PathBuf,
    listener: UnixListener,
}

/// A launcher that connected, as the agent sees it.
struct Connected {
    stream: UnixStream,
    frames: Receiver<Result<Frame, String>>,
    seen: Vec<Frame>,
}

impl Agent {
    fn new() -> Agent {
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
    fn command(&self, extra: &[&str], command: &[&str]) -> Command {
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

    /// Accepts the launcher's connection and reads its `hello`.
    fn accept(&self) -> Connected {
        let (stream, _) = self.listener.accept().unwrap();
        stream.set_read_timeout(Some(SHORT)).unwrap();
        let (tx, frames) = channel();
        let mut reader = stream.try_clone().unwrap();
        std::thread::spawn(move || {
            loop {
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
    fn send(&mut self, frame: &Frame) {
        wire::write_frame(&mut self.stream, frame).unwrap();
    }

    fn env(&mut self, entries: &[(&str, &str)]) {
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
    fn next_within(&mut self, limit: Duration) -> Option<Frame> {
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

    fn next(&mut self) -> Frame {
        self.next_within(SHORT)
            .unwrap_or_else(|| panic!("no frame came; seen: {:?}", self.seen))
    }

    /// Reads frames up to and including `ended`; returns everything seen
    /// from now on.
    fn until_ended(&mut self) -> Vec<Frame> {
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
    fn until(&mut self, want: impl Fn(&Frame) -> bool) -> Frame {
        loop {
            let frame = self.next();
            if want(&frame) {
                return frame;
            }
        }
    }
}

/// The output of one stream, joined, from the frames.
fn out_of(frames: &[Frame], stream: Stream) -> Vec<u8> {
    frames
        .iter()
        .filter_map(|f| match f {
            Frame::Out { stream: s, data } if *s == stream => Some(data.clone()),
            _ => None,
        })
        .flatten()
        .collect()
}

fn ended(frames: &[Frame]) -> wire::Ended {
    match frames.last() {
        Some(Frame::Ended(e)) => *e,
        other => panic!("the last frame is not `ended`: {other:?}"),
    }
}

fn wait_within(child: &mut Child, limit: Duration) -> std::process::ExitStatus {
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

fn stderr_of(child: &mut Child) -> String {
    let mut text = String::new();
    if let Some(mut e) = child.stderr.take() {
        let _ = e.read_to_string(&mut text);
    }
    text
}

fn alive(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|s| {
            s.rsplit_once(')')
                .map(|(_, rest)| rest.trim_start().starts_with(['R', 'S', 'D']))
        })
        .unwrap_or(false)
}

fn wait_for_file(path: &Path) -> String {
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

// --------------------------------------------------------------- the cases

#[test]
fn the_environment_and_the_output_pass_over_the_socket() {
    let agent = Agent::new();
    let mut launcher = agent
        .command(
            &[],
            &[
                "/bin/sh",
                "-c",
                "echo \"$GREETING:$LEAK:$PATH\"; echo oops >&2; exit 3",
            ],
        )
        .spawn()
        .unwrap();
    let mut c = agent.accept();
    c.env(&[("GREETING", "hello")]);
    let started = c.next();
    let Frame::Started { pid } = started else {
        panic!("not `started`: {started:?}");
    };
    assert!(pid > 1);
    let frames = c.until_ended();
    // Only what the agent gave, beside PATH of the container.
    assert_eq!(
        String::from_utf8(out_of(&frames, Stream::Output)).unwrap(),
        "hello::/usr/bin:/bin\n"
    );
    assert_eq!(
        String::from_utf8(out_of(&frames, Stream::Errors)).unwrap(),
        "oops\n"
    );
    let e = ended(&frames);
    assert_eq!(e.code, Some(3));
    assert_eq!(e.signal, None);
    assert!(!e.deadline);
    assert_eq!(wait_within(&mut launcher, SHORT).code(), Some(3));
}

#[test]
fn the_workload_has_the_mask_0007_no_stdin_and_no_inherited_descriptor() {
    let agent = Agent::new();
    let script = "umask; ls /proc/self/fd | tr '\\n' ' '; echo; head -c1 </dev/stdin | wc -c";
    let mut launcher = agent
        .command(&[], &["/bin/sh", "-c", script])
        .spawn()
        .unwrap();
    let mut c = agent.accept();
    c.env(&[]);
    let frames = c.until_ended();
    let text = String::from_utf8(out_of(&frames, Stream::Output)).unwrap();
    let mut lines = text.lines();
    assert_eq!(lines.next(), Some("0007"));
    // The shell's own: 0, 1, 2 and the descriptor `ls` reads the listing by.
    let fds = lines.next().unwrap();
    assert!(
        fds.split_whitespace()
            .all(|n| n.parse::<u32>().unwrap() <= 3),
        "inherited descriptors: {fds}"
    );
    // Standard input is /dev/null: nothing to read.
    assert_eq!(lines.next().map(str::trim), Some("0"));
    assert_eq!(wait_within(&mut launcher, SHORT).code(), Some(0));
}

#[test]
fn a_workload_ended_by_a_signal_is_reported_by_the_signal() {
    let agent = Agent::new();
    let mut launcher = agent
        .command(&[], &["/bin/sh", "-c", "kill -9 $$"])
        .spawn()
        .unwrap();
    let mut c = agent.accept();
    c.env(&[]);
    let e = ended(&c.until_ended());
    assert_eq!(e.code, None);
    assert_eq!(e.signal, Some(9));
    assert_eq!(wait_within(&mut launcher, SHORT).code(), Some(128 + 9));
}

#[test]
fn a_stop_ends_a_workload_that_ignores_term_with_kill_after_the_grace() {
    let agent = Agent::new();
    let ready = tempfile::NamedTempFile::new().unwrap();
    let script = format!(
        "trap '' TERM; echo ready >> {}; while :; do sleep 1; done",
        ready.path().display()
    );
    let mut launcher = agent
        .command(&[], &["/bin/sh", "-c", &script])
        .spawn()
        .unwrap();
    let mut c = agent.accept();
    c.env(&[]);
    assert!(matches!(c.next(), Frame::Started { .. }));
    wait_for_file(ready.path());
    let sent = Instant::now();
    c.send(&Frame::Stop { grace_ms: 700 });
    let result = c.until(|f| matches!(f, Frame::StopResult(_)));
    let Frame::StopResult(r) = result else {
        unreachable!()
    };
    assert!(r.term_sent, "{r:?}");
    assert!(r.kill_sent, "{r:?}");
    assert!(r.ended, "{r:?}");
    assert!(r.refused.is_empty(), "{r:?}");
    assert!(
        sent.elapsed() >= Duration::from_millis(650),
        "KILL came before the grace"
    );
    let e = ended(&c.until_ended());
    assert_eq!(e.signal, Some(9));
    assert!(!e.deadline);
    wait_within(&mut launcher, SHORT);
}

#[test]
fn a_stop_that_the_workload_obeys_sends_term_only() {
    let agent = Agent::new();
    let ready = tempfile::NamedTempFile::new().unwrap();
    let script = format!(
        "trap 'exit 7' TERM; echo ready >> {}; while :; do sleep 0.1; done",
        ready.path().display()
    );
    let mut launcher = agent
        .command(&[], &["/bin/sh", "-c", &script])
        .spawn()
        .unwrap();
    let mut c = agent.accept();
    c.env(&[]);
    assert!(matches!(c.next(), Frame::Started { .. }));
    wait_for_file(ready.path());
    let sent = Instant::now();
    c.send(&Frame::Stop { grace_ms: 30_000 });
    let Frame::StopResult(r) = c.until(|f| matches!(f, Frame::StopResult(_))) else {
        unreachable!()
    };
    assert!(r.term_sent && !r.kill_sent && r.ended, "{r:?}");
    assert!(sent.elapsed() < Duration::from_secs(10));
    let e = ended(&c.until_ended());
    assert_eq!(e.code, Some(7));
    wait_within(&mut launcher, SHORT);
}

#[test]
fn a_stop_reaches_the_workloads_grandchildren_in_other_groups() {
    let agent = Agent::new();
    let pids = tempfile::NamedTempFile::new().unwrap();
    // A child that makes a session of its own and ignores TERM, and the
    // workload, which ignores it too.
    let script = format!(
        "trap '' TERM; (trap '' TERM; setsid sh -c 'trap \"\" TERM; echo $$ >> {p}; sleep 1000' & ) ; \
         echo $$ >> {p}; echo ready >> {p}; while :; do sleep 1; done",
        p = pids.path().display()
    );
    let mut launcher = agent
        .command(&[], &["/bin/sh", "-c", &script])
        .spawn()
        .unwrap();
    let mut c = agent.accept();
    c.env(&[]);
    assert!(matches!(c.next(), Frame::Started { .. }));
    let text = wait_for_file_containing(pids.path(), "ready");
    let numbers: Vec<u32> = text.lines().filter_map(|l| l.parse().ok()).collect();
    assert_eq!(numbers.len(), 2, "{text}");
    c.send(&Frame::Stop { grace_ms: 300 });
    c.until_ended();
    wait_within(&mut launcher, SHORT);
    std::thread::sleep(Duration::from_millis(200));
    for pid in numbers {
        assert!(!alive(pid), "{pid} is still alive after the stop");
    }
}

fn wait_for_file_containing(path: &Path, word: &str) -> String {
    let started = Instant::now();
    loop {
        if let Ok(text) = std::fs::read_to_string(path)
            && text.contains(word)
        {
            return text;
        }
        assert!(
            started.elapsed() < SHORT,
            "{} did not hold {word}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn the_launchers_own_deadline_stops_a_workload_that_ignores_term() {
    let agent = Agent::new();
    let mut launcher = agent
        .command(
            &["--deadline", "1"],
            &["/bin/sh", "-c", "trap '' TERM; while :; do sleep 1; done"],
        )
        .spawn()
        .unwrap();
    let mut c = agent.accept();
    c.env(&[]);
    let started = Instant::now();
    let frames = c.until_ended();
    let e = ended(&frames);
    assert!(e.deadline, "{e:?}");
    assert_eq!(e.signal, Some(9));
    // TERM at 1 s and KILL 5 s later.
    assert!(
        started.elapsed() >= Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    assert!(started.elapsed() < Duration::from_secs(15));
    let said = String::from_utf8(out_of(&frames, Stream::Errors)).unwrap();
    assert!(said.contains("ended at its deadline"), "{said}");
    wait_within(&mut launcher, SHORT);
}

#[test]
fn a_command_that_is_not_there_is_exec_failed_with_enoent() {
    let agent = Agent::new();
    for command in ["/nonexistent/program", "no-such-program-here"] {
        let mut launcher = agent.command(&[], &[command, "arg"]).spawn().unwrap();
        let mut c = agent.accept();
        c.env(&[]);
        let frames = c.until_ended();
        assert!(
            !frames.iter().any(|f| matches!(f, Frame::Started { .. })),
            "started: {frames:?}"
        );
        let failed = frames
            .iter()
            .find_map(|f| match f {
                Frame::ExecFailed { errno, command } => Some((errno.clone(), command.clone())),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no exec_failed: {frames:?}"));
        assert_eq!(failed, ("ENOENT".to_owned(), command.to_owned()));
        assert_eq!(ended(&frames).code, Some(127));
        assert_eq!(wait_within(&mut launcher, SHORT).code(), Some(127));
    }
}

/// An ELF file of a machine this kernel does not know: what a binary of
/// another architecture is to the kernel (an exec format error).
fn foreign_binary(dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let mut header = vec![0u8; 64];
    header[..4].copy_from_slice(b"\x7fELF");
    header[4] = 2; // 64-bit
    header[5] = 1; // little endian
    header[6] = 1;
    header[16..18].copy_from_slice(&2u16.to_le_bytes()); // executable
    header[18..20].copy_from_slice(&0x7ff0u16.to_le_bytes()); // a machine nobody has
    header[20..24].copy_from_slice(&1u32.to_le_bytes());
    header[52..54].copy_from_slice(&64u16.to_le_bytes());
    let path = dir.join("other-arch");
    std::fs::write(&path, header).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[test]
fn a_binary_of_another_architecture_is_exec_failed_with_enoexec() {
    let agent = Agent::new();
    let dir = tempfile::tempdir().unwrap();
    let binary = foreign_binary(dir.path());
    // A text file with no `#!` line is refused by the kernel the same way;
    // the C library's own fallback to a shell is not used.
    let text = dir.path().join("no-shebang");
    std::fs::write(&text, "echo hello\n").unwrap();
    std::fs::set_permissions(&text, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    for path in [binary, text] {
        let mut launcher = agent
            .command(&[], &[path.to_str().unwrap()])
            .spawn()
            .unwrap();
        let mut c = agent.accept();
        c.env(&[]);
        let frames = c.until_ended();
        let errno = frames.iter().find_map(|f| match f {
            Frame::ExecFailed { errno, .. } => Some(errno.clone()),
            _ => None,
        });
        assert_eq!(errno.as_deref(), Some("ENOEXEC"), "{frames:?}");
        assert!(!frames.iter().any(|f| matches!(f, Frame::Started { .. })));
        assert_eq!(wait_within(&mut launcher, SHORT).code(), Some(126));
    }
}

#[test]
fn a_file_that_may_not_be_executed_is_exec_failed_with_eacces() {
    use std::os::unix::fs::PermissionsExt;
    let agent = Agent::new();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("no-x");
    std::fs::write(&path, "#!/bin/sh\necho hi\n").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let mut launcher = agent
        .command(&[], &[path.to_str().unwrap()])
        .spawn()
        .unwrap();
    let mut c = agent.accept();
    c.env(&[]);
    let frames = c.until_ended();
    let errno = frames.iter().find_map(|f| match f {
        Frame::ExecFailed { errno, .. } => Some(errno.clone()),
        _ => None,
    });
    assert_eq!(errno.as_deref(), Some("EACCES"), "{frames:?}");
    wait_within(&mut launcher, SHORT);
}

#[test]
fn a_stop_before_the_environment_starts_nothing() {
    let agent = Agent::new();
    let marker = tempfile::tempdir().unwrap().keep().join("ran");
    let mut launcher = agent
        .command(
            &[],
            &["/bin/sh", "-c", &format!("echo x > {}", marker.display())],
        )
        .spawn()
        .unwrap();
    let mut c = agent.accept();
    c.send(&Frame::Stop { grace_ms: 100 });
    let Frame::StopResult(r) = c.next() else {
        panic!("no stop_result")
    };
    assert!(r.ended && !r.term_sent && !r.kill_sent, "{r:?}");
    assert!(matches!(c.next(), Frame::Ended(_)));
    assert_eq!(wait_within(&mut launcher, SHORT).code(), Some(143));
    assert!(!marker.exists());
}

#[test]
fn a_socket_that_goes_away_does_not_stop_the_workload() {
    let agent = Agent::new();
    let done = tempfile::tempdir().unwrap();
    let marker = done.path().join("finished");
    let script = format!(
        "echo before; sleep 1; echo after; echo done > {}",
        marker.display()
    );
    let mut launcher = agent
        .command(&[], &["/bin/sh", "-c", &script])
        .spawn()
        .unwrap();
    let mut c = agent.accept();
    c.env(&[]);
    assert!(matches!(c.next(), Frame::Started { .. }));
    // The agent's side closes: nothing reads, nothing is written back.
    drop(c);
    let status = wait_within(&mut launcher, SHORT);
    assert_eq!(status.code(), Some(0));
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "done\n");
}

#[test]
fn a_workload_that_writes_a_lot_is_not_held_by_a_socket_that_is_not_read() {
    let agent = Agent::new();
    // 8 MiB: more than the socket and the pipes hold.
    let mut launcher = agent
        .command(
            &[],
            &[
                "/bin/sh",
                "-c",
                "head -c 8388608 /dev/zero | tr '\\0' x; echo end",
            ],
        )
        .spawn()
        .unwrap();
    let mut c = agent.accept();
    c.env(&[]);
    // The agent reads it all, in order.
    let frames = c.until_ended();
    let out = out_of(&frames, Stream::Output);
    assert_eq!(out.len(), 8_388_608 + 4);
    assert!(out.ends_with(b"xend\n"));
    assert!(out[..8_388_608].iter().all(|b| *b == b'x'));
    for f in &frames {
        if let Frame::Out { data, .. } = f {
            assert!(data.len() <= 32 * 1024);
        }
    }
    wait_within(&mut launcher, SHORT);
}

#[test]
fn a_launcher_with_no_agent_gives_up_after_its_wait() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("agent.sock");
    let started = Instant::now();
    let out = Command::new(&*SHIM)
        .arg("exec")
        .arg("--socket")
        .arg(&socket)
        .args(["--agent-wait", "1", "--", "/bin/true"])
        .env_clear()
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(126));
    assert!(started.elapsed() >= Duration::from_secs(1));
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(String::from_utf8_lossy(&out.stderr).contains("cannot connect to the agent"));
}

#[test]
fn a_launcher_waits_for_an_agent_that_binds_late() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("agent.sock");
    let mut launcher = Command::new(&*SHIM)
        .arg("exec")
        .arg("--socket")
        .arg(&socket)
        .args(["--agent-wait", "20", "--", "/bin/true"])
        .env_clear()
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let listener = UnixListener::bind(&socket).unwrap();
    let (stream, _) = listener.accept().unwrap();
    let mut c = Connected {
        stream: stream.try_clone().unwrap(),
        frames: channel().1,
        seen: Vec::new(),
    };
    let mut reader = stream;
    reader.set_read_timeout(Some(SHORT)).unwrap();
    assert!(matches!(
        wire::read_frame(&mut reader).unwrap(),
        Some(Frame::Hello { .. })
    ));
    c.env(&[]);
    loop {
        if let Some(Frame::Ended(e)) = wire::read_frame(&mut reader).unwrap() {
            assert_eq!(e.code, Some(0));
            break;
        }
    }
    assert_eq!(wait_within(&mut launcher, SHORT).code(), Some(0));
}

#[test]
fn the_options_of_the_two_modes_are_not_mixed() {
    let run = |args: &[&str]| {
        let out = Command::new(&*SHIM)
            .arg("exec")
            .args(args)
            .env_clear()
            .output()
            .unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    let (code, said) = run(&[
        "--socket",
        "/x/agent.sock",
        "--env",
        "/x/env",
        "--",
        "/bin/true",
    ]);
    assert_eq!(code, Some(2));
    assert!(
        said.contains("`--env` is not taken with `--socket`"),
        "{said}"
    );
    let (code, said) = run(&[
        "--socket",
        "/x/agent.sock",
        "--log",
        "/x/log",
        "--",
        "/bin/true",
    ]);
    assert_eq!(code, Some(2));
    assert!(
        said.contains("`--log` is not taken with `--socket`"),
        "{said}"
    );
    let (code, said) = run(&[
        "--env",
        "/x/env",
        "--log",
        "/x/log",
        "--agent-wait",
        "3",
        "--",
        "/bin/true",
    ]);
    assert_eq!(code, Some(2));
    assert!(said.contains("only with `--socket`"), "{said}");
    let (code, said) = run(&["--socket", "relative.sock", "--", "/bin/true"]);
    assert_eq!(code, Some(2));
    assert!(said.contains("not an absolute path"), "{said}");
    let (code, _) = run(&[
        "--socket",
        "/x/agent.sock",
        "--agent-wait",
        "0",
        "--",
        "/bin/true",
    ]);
    assert_eq!(code, Some(2));
}

#[test]
fn a_variable_that_cannot_be_used_is_left_out_and_said() {
    let agent = Agent::new();
    let mut launcher = agent
        .command(
            &[],
            &["/bin/sh", "-c", "echo \"[$GOOD]\"; env | grep -c BAD"],
        )
        .spawn()
        .unwrap();
    let mut c = agent.accept();
    c.env(&[
        ("GOOD", "yes"),
        ("BAD=NAME", "x"),
        ("", "empty"),
        ("BAD", "nul\0byte"),
    ]);
    let frames = c.until_ended();
    let out = String::from_utf8(out_of(&frames, Stream::Output)).unwrap();
    assert_eq!(out, "[yes]\n0\n");
    let said = String::from_utf8(out_of(&frames, Stream::Errors)).unwrap();
    assert_eq!(said.matches("cannot be used").count(), 3, "{said}");
    wait_within(&mut launcher, SHORT);
}

#[test]
fn a_tree_past_its_limit_ends_the_workload_as_exec_does() {
    let agent = Agent::new();
    let tree = tempfile::tempdir().unwrap();
    let watched = format!("1000:100:{}", tree.path().display());
    let script = format!(
        "trap '' TERM; head -c 100000 /dev/zero > {}/big; while :; do sleep 1; done",
        tree.path().display()
    );
    let mut launcher = agent
        .command(
            &["--watch", &watched, "--watch-every", "100"],
            &["/bin/sh", "-c", &script],
        )
        .spawn()
        .unwrap();
    let mut c = agent.accept();
    c.env(&[]);
    let frames = c.until_ended();
    let e = ended(&frames);
    // The frame has no field of its own for it: the code is the shim's
    // status for a tree past its limit.
    assert_eq!(
        e.code,
        Some(i32::from(openseat_shim::watch::TREE_LIMIT_STATUS))
    );
    let said = String::from_utf8(out_of(&frames, Stream::Errors)).unwrap();
    assert!(said.contains("past its limit"), "{said}");
    assert_eq!(
        wait_within(&mut launcher, SHORT).code(),
        Some(i32::from(openseat_shim::watch::TREE_LIMIT_STATUS))
    );
}

#[test]
fn a_term_sent_to_the_launcher_is_passed_to_the_workload() {
    let agent = Agent::new();
    let ready = tempfile::NamedTempFile::new().unwrap();
    let script = format!(
        "trap 'echo got-term; exit 4' TERM; echo ready >> {}; while :; do sleep 0.1; done",
        ready.path().display()
    );
    let mut launcher = agent
        .command(&[], &["/bin/sh", "-c", &script])
        .spawn()
        .unwrap();
    let mut c = agent.accept();
    c.env(&[]);
    wait_for_file(ready.path());
    rustix::process::kill_process(
        rustix::process::Pid::from_raw(i32::try_from(launcher.id()).unwrap()).unwrap(),
        rustix::process::Signal::TERM,
    )
    .unwrap();
    let frames = c.until_ended();
    assert_eq!(ended(&frames).code, Some(4));
    assert_eq!(
        String::from_utf8(out_of(&frames, Stream::Output)).unwrap(),
        "got-term\n"
    );
    wait_within(&mut launcher, SHORT);
}

/// Whether a new pid namespace can be made here; the case is skipped by
/// name where not, unless `OPENSEAT_TEST_AS_ROOT` is set.
fn pid_namespace(test: &str) -> bool {
    let can = rustix::process::geteuid().is_root()
        && Command::new("unshare")
            .args(["--pid", "--fork", "--mount-proc", "true"])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
    if !can {
        assert!(
            std::env::var_os("OPENSEAT_TEST_AS_ROOT").is_none(),
            "{test}: a pid namespace cannot be made here and OPENSEAT_TEST_AS_ROOT is set"
        );
        eprintln!("skipped: {test} needs root and `unshare --pid`");
    }
    can
}

#[test]
fn as_process_1_a_stop_ends_every_process_of_the_container() {
    if !pid_namespace("as_process_1_a_stop_ends_every_process_of_the_container") {
        return;
    }
    let agent = Agent::new();
    let pids = tempfile::NamedTempFile::new().unwrap();
    let script = format!(
        "trap '' TERM; (setsid sh -c 'trap \"\" TERM; echo $$ >> {p}; sleep 1000' &); \
         echo $$ >> {p}; echo ready >> {p}; while :; do sleep 1; done",
        p = pids.path().display()
    );
    let shim = agent.command(&[], &["/bin/sh", "-c", &script]);
    let mut outer = Command::new("unshare");
    outer
        .args(["--pid", "--fork", "--mount-proc", "--"])
        .arg(shim.get_program())
        .args(shim.get_args())
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .stderr(Stdio::piped());
    let mut unshare = outer.spawn().unwrap();
    let mut c = agent.accept();
    c.env(&[]);
    // As process 1 the launcher says so in its `hello`.
    assert!(
        matches!(c.seen.first(), Some(Frame::Hello { pid: 1, .. })),
        "{:?}",
        c.seen
    );
    wait_for_file_containing(pids.path(), "ready");
    c.send(&Frame::Stop { grace_ms: 300 });
    let frames = c.until_ended();
    assert!(matches!(ended(&frames).signal, Some(9)), "{frames:?}");
    let status = wait_within(&mut unshare, SHORT);
    assert_eq!(status.code(), Some(128 + 9), "{}", stderr_of(&mut unshare));
}

/// A refused signal is reported, not lost (C49). The refusal is made here
/// without AppArmor: the launcher runs as root with `CAP_KILL` removed, and
/// its workload is another user's, so the system answers `EPERM` to every
/// signal it sends, as a profile without the rule for signals does. (The
/// host test with AppArmor itself is `host_launcher_apparmor.rs`.)
#[test]
fn a_refused_signal_is_reported_and_the_stop_says_it_did_not_end_the_workload() {
    let test = "a_refused_signal_is_reported_and_the_stop_says_it_did_not_end_the_workload";
    let can = rustix::process::geteuid().is_root()
        && Command::new("setpriv")
            .args([
                "--bounding-set=-kill",
                "--reuid=65534",
                "--regid=65534",
                "--clear-groups",
            ])
            .args(["sh", "-c", "! kill -0 1 2>/dev/null"])
            .status()
            .is_ok_and(|s| s.success());
    if !can {
        assert!(
            std::env::var_os("OPENSEAT_TEST_AS_ROOT").is_none(),
            "{test}: root with `setpriv` is needed and OPENSEAT_TEST_AS_ROOT is set"
        );
        eprintln!("skipped: {test} needs root and `setpriv`");
        return;
    }
    let agent = Agent::new();
    let pidfile = tempfile::NamedTempFile::new().unwrap();
    std::fs::set_permissions(
        pidfile.path(),
        std::os::unix::fs::PermissionsExt::from_mode(0o666),
    )
    .unwrap();
    let script = format!(
        "trap '' TERM; echo $$ >> {}; (sleep 1000 &) ; while :; do sleep 1; done",
        pidfile.path().display()
    );
    let inner = agent.command(
        &[],
        &[
            "setpriv",
            "--reuid=65534",
            "--regid=65534",
            "--clear-groups",
            "/bin/sh",
            "-c",
            &script,
        ],
    );
    let mut launcher = Command::new("setpriv");
    launcher
        .arg("--bounding-set=-kill")
        .arg(inner.get_program())
        .args(inner.get_args())
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut launcher = launcher.spawn().unwrap();
    let mut c = agent.accept();
    c.env(&[]);
    assert!(matches!(c.next(), Frame::Started { .. }));
    let workload: i32 = wait_for_file(pidfile.path()).trim().parse().unwrap();
    c.send(&Frame::Stop { grace_ms: 300 });
    let Frame::StopResult(r) = c.until(|f| matches!(f, Frame::StopResult(_))) else {
        unreachable!()
    };
    assert!(!r.term_sent && !r.kill_sent && !r.ended, "{r:?}");
    let signals: Vec<&str> = r.refused.iter().map(|x| x.signal.as_str()).collect();
    assert!(
        signals.contains(&"TERM") && signals.contains(&"KILL"),
        "{r:?}"
    );
    assert!(r.refused.iter().all(|x| x.errno == "EPERM"), "{r:?}");
    // Each refusal was also reported as it happened.
    let reported: Vec<_> = c
        .seen
        .iter()
        .filter_map(|f| match f {
            Frame::SignalRefused(s) => Some(s.clone()),
            _ => None,
        })
        .collect();
    assert!(
        reported
            .iter()
            .any(|s| s.signal == "TERM" && s.target == "group" && s.errno == "EPERM"),
        "{reported:?}"
    );
    assert!(
        reported
            .iter()
            .any(|s| s.signal == "KILL" && s.target == "group")
    );
    // The workload still runs: nothing silently ended it.
    assert!(alive(u32::try_from(workload).unwrap()));
    // The test ends it from outside, as the Hub deleting the pod would.
    rustix::process::kill_process(
        rustix::process::Pid::from_raw(workload).unwrap(),
        rustix::process::Signal::KILL,
    )
    .unwrap();
    // As does the pod's end for what the workload left (the launcher itself
    // cannot signal it, which is the point of the case).
    let _ = Command::new("pkill")
        .args(["-9", "-u", "65534", "sleep"])
        .status();
    let frames = c.until_ended();
    assert_eq!(ended(&frames).signal, Some(9));
    wait_within(&mut launcher, SHORT);
    let said = stderr_of(&mut launcher);
    assert!(said.contains("was refused"), "{said}");
}

/// The launcher is not dumpable (S4 C111, §2): its workload, a process of
/// the same user, cannot read its memory or its environment, while it can
/// read its own. Run as another user than root, which reads anything.
#[test]
fn the_launcher_is_not_dumpable_to_a_workload_of_its_own_user() {
    use std::os::unix::fs::PermissionsExt;
    let test = "the_launcher_is_not_dumpable_to_a_workload_of_its_own_user";
    let can = rustix::process::geteuid().is_root()
        && Command::new("setpriv")
            .args(["--reuid=65534", "--regid=65534", "--clear-groups", "true"])
            .status()
            .is_ok_and(|s| s.success());
    if !can {
        assert!(
            std::env::var_os("OPENSEAT_TEST_AS_ROOT").is_none(),
            "{test}: root with `setpriv` is needed and OPENSEAT_TEST_AS_ROOT is set"
        );
        eprintln!("skipped: {test} needs root and `setpriv`");
        return;
    }
    let agent = Agent::new();
    let dir = agent.socket.parent().unwrap();
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::set_permissions(&agent.socket, std::fs::Permissions::from_mode(0o666)).unwrap();
    let script = "id -u; \
        cat /proc/$$/environ >/dev/null 2>&1 && echo own-readable; \
        cat /proc/$PPID/environ >/dev/null 2>&1 && echo parent-readable; \
        cat /proc/$PPID/maps >/dev/null 2>&1 && echo parent-maps-readable; \
        cat /proc/$PPID/mem >/dev/null 2>&1 && echo parent-mem-readable; echo end";
    let inner = agent.command(&[], &["/bin/sh", "-c", script]);
    let mut launcher = Command::new("setpriv");
    launcher
        .args(["--reuid=65534", "--regid=65534", "--clear-groups"])
        .arg(inner.get_program())
        .args(inner.get_args())
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut launcher = launcher.spawn().unwrap();
    let mut c = agent.accept();
    c.env(&[]);
    let frames = c.until_ended();
    let out = String::from_utf8(out_of(&frames, Stream::Output)).unwrap();
    // The workload is user 65534, reads its own environment, and cannot read
    // the launcher's environment, maps or memory.
    assert_eq!(out, "65534\nown-readable\nend\n", "{out}");
    wait_within(&mut launcher, SHORT);
}
