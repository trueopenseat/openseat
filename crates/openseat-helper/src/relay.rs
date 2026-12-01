//! The relay of a build unit: `openseat-helper relay PORT SOCKET -- COMMAND`.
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

use std::ffi::OsString;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Command;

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
    let up = std::thread::spawn(move || {
        copy_half(&client, &upstream, || {
            let _ = upstream.shutdown(Shutdown::Write);
        });
    });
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

/// Reads `PORT SOCKET -- COMMAND [ARGUMENT]...`.
pub fn arguments(args: &[OsString]) -> Result<(u16, PathBuf, Vec<OsString>), String> {
    let usage = "`relay` is followed by a port, a socket path, `--` and a command";
    let [port, socket, dashes, command @ ..] = args else {
        return Err(usage.to_owned());
    };
    if dashes != "--" || command.is_empty() {
        return Err(usage.to_owned());
    }
    let port: u16 = port
        .to_str()
        .and_then(|text| text.parse().ok())
        .filter(|port| *port >= 1024)
        .ok_or_else(|| "the relay's port is not an unprivileged port".to_owned())?;
    let socket = PathBuf::from(socket);
    if !socket.is_absolute() {
        return Err("the relay's socket is not an absolute path".to_owned());
    }
    Ok((port, socket, command.to_vec()))
}

/// Runs the command with the relay beside it. Returns the exit status to
/// end with: the command's own, or 126 when it could not be run.
pub fn run(args: &[OsString]) -> u8 {
    let (port, socket, command) = match arguments(args) {
        Ok(read) => read,
        Err(why) => {
            eprintln!("openseat-helper: {why}");
            return 2;
        }
    };
    if let Err(why) = crate::launch::check_user(rustix::process::getuid().as_raw()) {
        eprintln!("openseat-helper: {why}");
        return 126;
    }
    // The loopback address of the unit's own network namespace.
    let listener = match TcpListener::bind((Ipv4Addr::LOCALHOST, port)) {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("openseat-helper: the relay cannot listen on 127.0.0.1:{port}: {e}");
            return 126;
        }
    };
    let relay = std::thread::Builder::new()
        .name("relay-accept".to_owned())
        .spawn(move || serve(listener, socket));
    if let Err(e) = relay {
        eprintln!("openseat-helper: the relay cannot start: {e}");
        return 126;
    }
    let (program, rest) = command.split_first().expect("checked by `arguments`");
    match Command::new(program).args(rest).status() {
        // Ending the process ends the relay's threads with it.
        Ok(status) => match (status.code(), status.signal()) {
            (Some(code), _) => u8::try_from(code).unwrap_or(1),
            (None, Some(signal)) => u8::try_from(128 + signal).unwrap_or(255),
            (None, None) => 1,
        },
        Err(e) => {
            eprintln!(
                "openseat-helper: cannot run `{}`: {e}",
                program.to_string_lossy()
            );
            126
        }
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
        let (port, socket, command) =
            arguments(&args(&["3128", "/run/openseat/b/x/p", "--", "uv", "sync"])).unwrap();
        assert_eq!(port, 3128);
        assert_eq!(socket, Path::new("/run/openseat/b/x/p"));
        assert_eq!(command, args(&["uv", "sync"]));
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
    fn the_relay_runs_nothing_as_root_and_ends_with_its_commands_status() {
        let args = |list: &[&str]| list.iter().map(OsString::from).collect::<Vec<_>>();
        if rustix::process::getuid().is_root() {
            assert_eq!(run(&args(&["3128", "/s", "--", "/bin/true"])), 126);
        }
        assert_eq!(run(&args(&["3128"])), 2);
    }
}
