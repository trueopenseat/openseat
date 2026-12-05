//! The relay of a build: `openseat-helper relay PORT SOCKET -- COMMAND`
//! on the `systemd` kind, and `shim relay` in a build container.
//!
//! A build unit has a network namespace of its own with nothing in it but
//! a loopback interface. The build's programs (uv, R) are pointed at a
//! proxy on `127.0.0.1:PORT`; they cannot use a proxy on a Unix socket.
//! This program listens on that port, inside the namespace, and carries
//! every connection to the Unix socket of the build's proxy, which the
//! Hub holds outside. Then it runs the build's command and ends with it.
//!
//! So the proxy is the only thing a build can reach, and what the proxy
//! allows is the whole network policy of a build.
//!
//! This code runs inside the sandbox, as the build's user, with no
//! privilege. It reads nothing of what it carries.
//!
//! It was the helper's `relay.rs` and moved here unchanged (C107), so that
//! one reviewed copy serves both kinds. What differs between them is a
//! seam, [`Checks`]: the helper passes its own (its user check), and the
//! shim none. The build steps' mark and status range are the helper
//! protocol's (`openseat_types::helper_protocol`), which this crate cannot
//! depend on: they are repeated below, and a test of the helper checks
//! that both say the same.

use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// What every line begins with that the relay writes to a build's log
/// before one of the plan's extra steps: the number of the step follows.
/// The same as `openseat_types::helper_protocol::BUILD_STEP_MARK`.
pub const STEP_MARK: &str = "openseat: build step ";

/// The status with which the relay ends when step `n` failed is this plus
/// `n`; no other command's relay ends with a status of that range. The
/// same as `openseat_types::helper_protocol::BUILD_STEP_STATUS_BASE`.
pub const STEP_STATUS_BASE: u8 = 90;

/// The most steps a build has. The same as
/// `openseat_types::plan::MAX_BUILD_STEPS`.
pub const MAX_STEPS: u32 = 8;

/// The name of a step's program for a message to the publisher: the last
/// part of its path, shortened. The same as
/// `openseat_types::helper_protocol::step_program_name`.
pub fn step_program_name(command: &[String]) -> String {
    let program = command.first().map_or("", String::as_str);
    let name = program.rsplit('/').next().unwrap_or(program);
    name.chars()
        .take(64)
        .flat_map(char::escape_default)
        .collect()
}

/// What the program that runs the relay checks around it (C107).
pub trait Checks {
    /// The name the relay's messages begin with.
    fn program(&self) -> &str;
    /// Runs before the relay listens. An error ends the relay with status
    /// 126 and the error as its message.
    fn before(&self) -> io::Result<()>;
    /// Told the status the relay ends with.
    fn after(&self, _status: u8) {}
}

/// No checks: the shim's.
pub struct NoChecks;

impl Checks for NoChecks {
    fn program(&self) -> &str {
        "openseat-shim"
    }

    fn before(&self) -> io::Result<()> {
        Ok(())
    }
}

/// Listens on the loopback port and relays every connection to `socket`
/// on a thread of its own, until the process ends.
pub fn listen(port: u16, socket: PathBuf) -> io::Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))?;
    std::thread::Builder::new()
        .name("relay-accept".to_owned())
        .spawn(move || serve(listener, socket))
        .map(|_| ())
}

/// Copies one direction until its source ends, then tells the other side
/// that no more will come.
fn copy_half(mut from: impl Read, mut to: impl Write, finish: impl FnOnce()) {
    let _ = std::io::copy(&mut from, &mut to);
    finish();
}

/// Carries one connection to the socket and back.
fn carry(client: TcpStream, socket: &Path) {
    // No proxy: the client sees its connection closed.
    let Ok(upstream) = UnixStream::connect(socket) else {
        return;
    };
    let (Ok(client_back), Ok(upstream_back)) = (client.try_clone(), upstream.try_clone()) else {
        return;
    };
    // A thread that cannot be started is a connection not carried. (Not
    // `std::thread::spawn`, which panics then: the shim is built to abort
    // on a panic, and it is the first process of its container.)
    let up = std::thread::Builder::new().spawn(move || {
        copy_half(&client, &upstream, || {
            let _ = upstream.shutdown(Shutdown::Write);
        });
    });
    let Ok(up) = up else {
        return;
    };
    copy_half(&upstream_back, &client_back, || {
        let _ = client_back.shutdown(Shutdown::Write);
    });
    let _ = up.join();
}

/// Serves the listener until the process ends.
pub fn serve(listener: TcpListener, socket: PathBuf) {
    for client in listener.incoming() {
        let Ok(client) = client else {
            // Out of descriptors or the like: wait and go on.
            std::thread::sleep(std::time::Duration::from_millis(50));
            continue;
        };
        let socket = socket.clone();
        // A thread that cannot be started is a connection not carried.
        let _ = std::thread::Builder::new()
            .name("relay".to_owned())
            .spawn(move || carry(client, &socket));
    }
}

/// One of the content type's own build steps, which the relay names in
/// the log before it runs it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    /// Its number, from 1, and how many there are.
    pub number: u32,
    pub total: u32,
    /// The step's own variables. They are set beneath the unit's: a name
    /// the unit sets keeps the unit's value.
    pub variables: Vec<(OsString, OsString)>,
}

/// What `relay` was asked to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Asked {
    pub port: u16,
    pub socket: PathBuf,
    pub step: Option<Step>,
    pub command: Vec<OsString>,
}

/// `PORT SOCKET [step NUMBER TOTAL [NAME=VALUE]...] -- COMMAND...`
pub fn arguments(args: &[OsString]) -> Result<Asked, String> {
    let usage = "`relay` is followed by a port, a socket path, `--` and a command";
    let [port, socket, rest @ ..] = args else {
        return Err(usage.to_owned());
    };
    let Some(dashes) = rest.iter().position(|a| a == "--") else {
        return Err(usage.to_owned());
    };
    let (options, command) = (&rest[..dashes], &rest[dashes + 1..]);
    if command.is_empty() {
        return Err(usage.to_owned());
    }
    let step = match options {
        [] => None,
        [word, number, total, variables @ ..] if word == "step" => {
            let count = |text: &OsString| {
                text.to_str()
                    .and_then(|t| t.parse::<u32>().ok())
                    .filter(|n| (1..=64).contains(n))
                    .ok_or_else(|| "a build step's number is not a small number".to_owned())
            };
            let variables = variables
                .iter()
                .map(|pair| {
                    let text = pair.to_str().ok_or("a variable of a step is not text")?;
                    let (name, value) = text
                        .split_once('=')
                        .filter(|(name, _)| !name.is_empty())
                        .ok_or("a variable of a step is not `NAME=VALUE`")?;
                    Ok((OsString::from(name), OsString::from(value)))
                })
                .collect::<Result<Vec<_>, &str>>()
                .map_err(str::to_owned)?;
            Some(Step {
                number: count(number)?,
                total: count(total)?,
                variables,
            })
        }
        _ => return Err(usage.to_owned()),
    };
    let port: u16 = port
        .to_str()
        .and_then(|text| text.parse().ok())
        .filter(|port| *port >= 1024)
        .ok_or_else(|| "the relay's port is not an unprivileged port".to_owned())?;
    let socket = PathBuf::from(socket);
    if !socket.is_absolute() {
        return Err("the relay's socket is not an absolute path".to_owned());
    }
    Ok(Asked {
        port,
        socket,
        step,
        command: command.to_vec(),
    })
}

/// Runs the command with the relay beside it. Returns the exit status to
/// end with: the command's own, or 126 when it could not be run.
pub fn run(args: &[OsString], checks: &dyn Checks) -> u8 {
    let me = checks.program();
    let Asked {
        port,
        socket,
        step,
        command,
    } = match arguments(args) {
        Ok(read) => read,
        Err(why) => {
            eprintln!("{me}: {why}");
            return 2;
        }
    };
    if let Err(why) = checks.before() {
        eprintln!("{me}: {why}");
        return 126;
    }
    // The loopback address of the unit's own network namespace.
    let listener = match TcpListener::bind((Ipv4Addr::LOCALHOST, port)) {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("{me}: the relay cannot listen on 127.0.0.1:{port}: {e}");
            return 126;
        }
    };
    let relay = std::thread::Builder::new()
        .name("relay-accept".to_owned())
        .spawn(move || serve(listener, socket));
    if let Err(e) = relay {
        eprintln!("{me}: the relay cannot start: {e}");
        return 126;
    }
    // Never empty: `arguments` refuses an empty command.
    let Some((program, rest)) = command.split_first() else {
        return 2;
    };
    let mut child = Command::new(program);
    child.args(rest);
    if let Some(step) = &step {
        let shown: Vec<String> = command
            .iter()
            .map(|part| part.to_string_lossy().into_owned())
            .collect();
        // The build log is the publisher's to read, and the command is
        // the operator's text: the log names the program only.
        eprintln!(
            "{}{} of {} of the content type: {}",
            STEP_MARK,
            step.number,
            step.total,
            step_program_name(&shown)
        );
        for (name, value) in &step.variables {
            // Never over what the unit sets itself.
            if std::env::var_os(name).is_none() {
                child.env(name, value);
            }
        }
    }
    let ended = match child.status() {
        // Ending the process ends the relay's threads with it.
        Ok(status) => {
            let own = match (status.code(), status.signal()) {
                (Some(code), _) => u8::try_from(code).unwrap_or(1),
                (None, Some(signal)) => u8::try_from(128 + signal).unwrap_or(255),
                (None, None) => 1,
            };
            ended(me, own, step.as_ref().map(|step| step.number))
        }
        Err(e) => {
            eprintln!("{me}: cannot run `{}`: {e}", program.to_string_lossy());
            126
        }
    };
    checks.after(ended);
    ended
}

/// The status the relay ends with, for a command that ended with `own`.
/// A failed step of the content type is named by its number, in a range
/// of statuses that no other command's relay ends with: the unit's
/// status then says which step failed, and no command of the build can
/// say so in a step's place. The command's own status goes to the log.
pub fn ended_with(own: u8, step: Option<u32>) -> u8 {
    ended(NoChecks.program(), own, step)
}

/// [`ended_with`], its message begun with `me`.
fn ended(me: &str, own: u8, step: Option<u32>) -> u8 {
    use STEP_STATUS_BASE as BASE;
    let most = MAX_STEPS;
    match step {
        _ if own == 0 => 0,
        Some(number) if (1..=most).contains(&number) => {
            eprintln!("{STEP_MARK}{number} ended with status {own}");
            BASE + u8::try_from(number).unwrap_or(0)
        }
        Some(_) => 1,
        None if (u32::from(BASE)..=u32::from(BASE) + most).contains(&u32::from(own)) => {
            eprintln!("{me}: the command ended with status {own}");
            1
        }
        None => own,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    /// A Unix-socket server that answers every connection with what it
    /// received, in upper case, and closes when its client stops sending.
    fn shouting_socket(dir: &Path) -> PathBuf {
        let path = dir.join("p");
        let listener = UnixListener::bind(&path).unwrap();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let mut conn = conn.unwrap();
                std::thread::spawn(move || {
                    let mut buf = [0u8; 256];
                    while let Ok(n) = conn.read(&mut buf) {
                        if n == 0 {
                            break;
                        }
                        let _ = conn.write_all(&buf[..n].to_ascii_uppercase());
                    }
                    let _ = conn.write_all(b" BYE");
                });
            }
        });
        path
    }

    fn relay_to(socket: PathBuf) -> u16 {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || serve(listener, socket));
        port
    }

    #[test]
    fn a_connection_is_carried_to_the_socket_and_back_in_both_directions() {
        let dir = tempfile::tempdir().unwrap();
        let port = relay_to(shouting_socket(dir.path()));
        // Several at once, as a package installer opens them.
        let clients: Vec<_> = (0..8)
            .map(|n| {
                std::thread::spawn(move || {
                    let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
                    let text = format!("hello {n} through the relay");
                    client.write_all(text.as_bytes()).unwrap();
                    // The end of what the client sends reaches the socket,
                    // and what the socket still says reaches the client.
                    client.shutdown(Shutdown::Write).unwrap();
                    let mut answer = String::new();
                    client.read_to_string(&mut answer).unwrap();
                    assert_eq!(answer, format!("{} BYE", text.to_uppercase()));
                })
            })
            .collect();
        for client in clients {
            client.join().unwrap();
        }
    }

    #[test]
    fn without_a_proxy_behind_it_a_connection_is_closed_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let port = relay_to(dir.path().join("nothing-listens-here"));
        let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        let _ = client.write_all(b"CONNECT example.org:443 HTTP/1.1\r\n\r\n");
        let mut answer = Vec::new();
        let _ = client.read_to_end(&mut answer);
        assert!(answer.is_empty(), "{answer:?}");
    }

    #[test]
    fn the_arguments_are_a_port_a_socket_and_a_command() {
        let args = |list: &[&str]| list.iter().map(OsString::from).collect::<Vec<_>>();
        let asked = arguments(&args(&["3128", "/run/openseat/b/x/p", "--", "uv", "sync"])).unwrap();
        assert_eq!(asked.port, 3128);
        assert_eq!(asked.socket, Path::new("/run/openseat/b/x/p"));
        assert_eq!(asked.command, args(&["uv", "sync"]));
        assert_eq!(asked.step, None);
        for bad in [
            &["3128", "/s", "--"][..],
            &["3128", "/s", "uv"],
            &["80", "/s", "--", "uv"],
            &["x", "/s", "--", "uv"],
            &["3128", "relative", "--", "uv"],
            &["3128"],
            &[],
        ] {
            assert!(arguments(&args(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_step_of_the_content_type_has_a_number_and_variables_of_its_own() {
        let args = |list: &[&str]| list.iter().map(OsString::from).collect::<Vec<_>>();
        let asked = arguments(&args(&[
            "3128",
            "/s",
            "step",
            "2",
            "3",
            "MODE=release",
            "EMPTY=",
            "A=b=c",
            "--",
            "/usr/bin/make",
            "--",
            "all",
        ]))
        .unwrap();
        let step = asked.step.unwrap();
        assert_eq!((step.number, step.total), (2, 3));
        assert_eq!(
            step.variables,
            [
                ("MODE".into(), "release".into()),
                ("EMPTY".into(), "".into()),
                ("A".into(), "b=c".into())
            ]
        );
        // The first `--` ends the options; a later one is the command's.
        assert_eq!(asked.command, args(&["/usr/bin/make", "--", "all"]));
        for bad in [
            &["3128", "/s", "step", "--", "x"][..],
            &["3128", "/s", "step", "0", "3", "--", "x"],
            &["3128", "/s", "step", "1", "many", "--", "x"],
            &["3128", "/s", "step", "1", "1", "NOVALUE", "--", "x"],
            &["3128", "/s", "step", "1", "1", "=x", "--", "x"],
            &["3128", "/s", "walk", "1", "1", "--", "x"],
            &["3128", "/s", "step", "1", "1", "A=b"],
        ] {
            assert!(arguments(&args(bad)).is_err(), "{bad:?}");
        }
    }

    /// Checks that refuse, and count what they are told.
    struct Refusing(std::sync::Mutex<Vec<u8>>);

    impl Checks for Refusing {
        fn program(&self) -> &str {
            "test"
        }
        fn before(&self) -> io::Result<()> {
            Err(io::Error::other("refused by the test"))
        }
        fn after(&self, status: u8) {
            self.0.lock().unwrap().push(status);
        }
    }

    #[test]
    fn the_relay_runs_nothing_its_checks_refuse_and_ends_with_its_commands_status() {
        let args = |list: &[&str]| list.iter().map(OsString::from).collect::<Vec<_>>();
        let refusing = Refusing(std::sync::Mutex::new(Vec::new()));
        assert_eq!(
            run(&args(&["3128", "/s", "--", "/bin/true"]), &refusing),
            126
        );
        assert_eq!(run(&args(&["3128"]), &NoChecks), 2);
        assert!(refusing.0.lock().unwrap().is_empty());
    }

    #[test]
    fn the_relay_tells_its_checks_how_it_ended() {
        struct Counting(std::sync::Mutex<Vec<u8>>);
        impl Checks for Counting {
            fn program(&self) -> &str {
                "test"
            }
            fn before(&self) -> io::Result<()> {
                Ok(())
            }
            fn after(&self, status: u8) {
                self.0.lock().unwrap().push(status);
            }
        }
        let args = |list: &[&str]| list.iter().map(OsString::from).collect::<Vec<_>>();
        let counting = Counting(std::sync::Mutex::new(Vec::new()));
        // A port that was free a moment ago; `arguments` asks for one
        // above 1024, which the system's choice is.
        let free = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let status = run(
            &args(&[&free.to_string(), "/s", "--", "/bin/sh", "-c", "exit 3"]),
            &counting,
        );
        assert_eq!(status, 3);
        assert_eq!(*counting.0.lock().unwrap(), [3]);
    }

    #[test]
    fn only_a_failed_step_ends_the_relay_with_a_status_of_the_steps_range() {
        // A step that failed is named by its number, whatever its status.
        assert_eq!(ended_with(7, Some(1)), 91);
        assert_eq!(ended_with(203, Some(2)), 92);
        assert_eq!(ended_with(1, Some(8)), 98);
        assert_eq!(ended_with(0, Some(3)), 0);
        // A number no build has names nothing.
        assert_eq!(ended_with(1, Some(9)), 1);
        // Any other command keeps its status, unless that status would
        // name a step: a restore cannot pass for a failed step.
        assert_eq!(ended_with(0, None), 0);
        assert_eq!(ended_with(2, None), 2);
        assert_eq!(ended_with(137, None), 137);
        for forged in 90..=98 {
            assert_eq!(ended_with(forged, None), 1, "{forged}");
        }
        assert_eq!(ended_with(89, None), 89);
        assert_eq!(ended_with(99, None), 99);
        // The statuses with which systemd ends a unit it could not set
        // up are not the relay's to change. That none of them names a
        // step, and that no other status does, is the helper's test
        // (`openseat-helper`'s `relay.rs`), which knows those statuses.
        for systemds in 200..=245u8 {
            assert_eq!(ended_with(systemds, None), systemds);
        }
    }
}
