//! The Hub socket the agent offers the application (stage 6, piece 6.2-B;
//! C8, C22): a Unix socket of mode 0600 in the pod's shared directory, each
//! connection to which becomes a `hub_socket` stream on a connection the
//! Hub opened. The stream's header names its type only; the agent opens no
//! connection of its own; connections are bounded in number and in time.

mod common;
use common::*;
use openseat_agent::proto;
use serde_json::json;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

/// Whether the application's connection is closed within `within` with
/// nothing read.
async fn closed_with_nothing(c: &mut UnixStream, within: Duration) -> bool {
    let mut b = [0u8; 64];
    matches!(
        tokio::time::timeout(within, c.read(&mut b)).await,
        Ok(Ok(0)) | Ok(Err(_))
    )
}

#[tokio::test]
async fn each_connection_is_a_hub_socket_stream_whose_header_names_its_type_only() {
    let rig =
        Rig::with(|c| c.hub_socket = Some(c.launcher_socket.with_file_name("hub.sock"))).await;
    let path = rig.cfg.hub_socket.clone().unwrap();
    let meta = std::fs::symlink_metadata(&path).unwrap();
    assert!(meta.file_type().is_socket());
    assert_eq!(
        meta.permissions().mode() & 0o777,
        0o600,
        "only this pod's own processes reach the socket"
    );

    let (mut hub, _) = rig.hub(MEMBER, 1).await;
    // What the application writes first may claim anything: it is bytes
    // after the agent's header, and names nothing for the Hub.
    let mut app = UnixStream::connect(&path).await.unwrap();
    let forged = br#"{"type":"hub_socket","instance":"another-instance"}"#;
    app.write_all(forged).await.unwrap();
    let mut s = tokio::time::timeout(WAIT, hub.inbound.recv())
        .await
        .unwrap()
        .expect("a stream from the agent");
    let header = proto::read_msg(&mut s).await.unwrap();
    assert_eq!(header["type"], "hub_socket");
    assert_eq!(
        header.keys().collect::<Vec<_>>(),
        vec!["type"],
        "the header says nothing but its type: {header:?}"
    );
    let mut got = vec![0u8; forged.len()];
    tokio::time::timeout(WAIT, s.read_exact(&mut got))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&got, forged, "the application's bytes follow as they are");
    s.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
    let mut back = [0u8; 19];
    tokio::time::timeout(WAIT, app.read_exact(&mut back))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&back, b"HTTP/1.1 200 OK\r\n\r\n");
    // The Hub's end closed: so is the application's.
    drop(s);
    assert!(closed_with_nothing(&mut app, WAIT).await);
}

#[tokio::test]
async fn without_a_connection_of_the_hub_the_application_gets_nothing() {
    let rig = Rig::with(|c| {
        c.hub_socket = Some(c.launcher_socket.with_file_name("hub.sock"));
        c.hub_socket_wait = Duration::from_millis(400);
    })
    .await;
    let path = rig.cfg.hub_socket.clone().unwrap();
    let mut app = UnixStream::connect(&path).await.unwrap();
    app.write_all(b"GET /v1/space HTTP/1.1\r\n\r\n")
        .await
        .unwrap();
    // Held while it waits for the Hub, then closed with nothing said.
    let mut b = [0u8; 8];
    assert!(
        tokio::time::timeout(Duration::from_millis(200), app.read(&mut b))
            .await
            .is_err(),
        "held while there is no Hub"
    );
    assert!(closed_with_nothing(&mut app, WAIT).await);
}

#[tokio::test]
async fn connections_beyond_the_bound_are_closed_and_each_lives_its_time_only() {
    let rig = Rig::with(|c| {
        c.hub_socket = Some(c.launcher_socket.with_file_name("hub.sock"));
        c.max_hub_socket_connections = 2;
        c.hub_socket_life = Duration::from_millis(1500);
    })
    .await;
    let path = rig.cfg.hub_socket.clone().unwrap();
    let (mut hub, _) = rig.hub(MEMBER, 1).await;
    let mut held = Vec::new();
    let mut streams = Vec::new();
    for _ in 0..2 {
        held.push(UnixStream::connect(&path).await.unwrap());
        let mut s = tokio::time::timeout(WAIT, hub.inbound.recv())
            .await
            .unwrap()
            .expect("a stream");
        assert_eq!(proto::read_msg(&mut s).await.unwrap()["type"], "hub_socket");
        streams.push(s);
    }
    // A third, while two are open: closed at once, and the Hub gets no
    // stream for it.
    let mut third = UnixStream::connect(&path).await.unwrap();
    assert!(closed_with_nothing(&mut third, Duration::from_secs(1)).await);
    assert!(
        tokio::time::timeout(Duration::from_millis(300), hub.inbound.recv())
            .await
            .is_err(),
        "no stream for a connection beyond the bound"
    );
    // The two idle ones end at their life, and their places are free.
    for c in &mut held {
        assert!(closed_with_nothing(c, Duration::from_secs(5)).await);
    }
    let mut again = UnixStream::connect(&path).await.unwrap();
    again.write_all(b"x").await.unwrap();
    let s = tokio::time::timeout(WAIT, hub.inbound.recv())
        .await
        .unwrap();
    assert!(s.is_some(), "a place is free again");
}

#[tokio::test]
async fn an_agent_given_no_hub_socket_offers_none() {
    let rig = Rig::new().await;
    assert!(rig.cfg.hub_socket.is_none());
    let names: Vec<String> = std::fs::read_dir(rig.dir.path())
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(!names.iter().any(|n| n.contains("hub")), "{names:?}");
}

/// The inodes of the TCP sockets of process `pid` that are not listening,
/// with their state, from its descriptors and its network namespace's
/// tables.
fn connected_tcp(pid: u32) -> Vec<(u64, String)> {
    let mut inodes = Vec::new();
    for fd in std::fs::read_dir(format!("/proc/{pid}/fd"))
        .unwrap()
        .flatten()
    {
        if let Ok(target) = std::fs::read_link(fd.path()) {
            let t = target.to_string_lossy().into_owned();
            if let Some(n) = t.strip_prefix("socket:[").and_then(|r| r.strip_suffix(']')) {
                inodes.push(n.parse::<u64>().unwrap());
            }
        }
    }
    let mut out = Vec::new();
    for table in ["tcp", "tcp6"] {
        let Ok(text) = std::fs::read_to_string(format!("/proc/{pid}/net/{table}")) else {
            continue;
        };
        for line in text.lines().skip(1) {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() < 10 {
                continue;
            }
            let (state, inode) = (f[3], f[9].parse::<u64>().unwrap_or(0));
            // 0A: listening.
            if state != "0A" && inodes.contains(&inode) {
                out.push((inode, state.to_owned()));
            }
        }
    }
    out
}

/// Stand-in for "nothing in a pod can open a connection to the Hub": the
/// agent, a process of its own, holds no TCP connection but those a Hub
/// opened to it; an application's connection to the Hub socket, with no
/// Hub there, makes it open none, and gets nothing.
#[test]
fn the_agent_opens_no_connection_of_its_own_for_the_hub_socket() {
    use std::io::{BufRead, BufReader, Read, Write};
    let tmp = tempfile::tempdir().unwrap();
    let auth = openseat_agent::testkit::TestAuthority::new("hub socket test authority");
    let d = |n: &str| tmp.path().join(n).to_string_lossy().into_owned();
    let (app, sock, hub) = (d("app.sock"), d("agent.sock"), d("hub.sock"));
    let pem = auth.pem();
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_openseat-agent"))
        .args([
            "--instance",
            INSTANCE,
            "--nonce",
            NONCE,
            "--installation",
            INSTALLATION,
            "--listen",
            "127.0.0.1:0",
            "--app-socket",
            &app,
            "--launcher-socket",
            &sock,
            "--hub-socket",
            &hub,
            "--authority",
            &pem,
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id();
    let mut lines = BufReader::new(child.stderr.take().unwrap());
    let mut line = String::new();
    lines.read_line(&mut line).unwrap();
    assert!(line.contains("listening on"), "{line}");
    let outcome = std::panic::catch_unwind(|| {
        assert!(connected_tcp(pid).is_empty(), "{:?}", connected_tcp(pid));
        let mut c = std::os::unix::net::UnixStream::connect(&hub).unwrap();
        c.write_all(b"GET /v1/space HTTP/1.1\r\nHost: hub\r\n\r\n")
            .unwrap();
        // Through the agent's wait for a Hub (10 s), looked at again and
        // again: no connection appears.
        c.set_read_timeout(Some(Duration::from_millis(250)))
            .unwrap();
        let start = std::time::Instant::now();
        let mut got = Vec::new();
        let ended = loop {
            assert!(
                connected_tcp(pid).is_empty(),
                "the agent opened a connection: {:?}",
                connected_tcp(pid)
            );
            let mut b = [0u8; 64];
            match c.read(&mut b) {
                Ok(0) => break true,
                Ok(n) => got.extend_from_slice(&b[..n]),
                Err(_) if start.elapsed() < Duration::from_secs(20) => {}
                Err(_) => break false,
            }
        };
        assert!(ended, "closed after the wait");
        assert!(got.is_empty(), "nothing was answered: {got:?}");
    });
    let _ = child.kill();
    let _ = child.wait();
    let mut rest = String::new();
    let _ = lines.read_to_string(&mut rest);
    if let Err(e) = outcome {
        eprintln!("the agent said:\n{line}{rest}");
        std::panic::resume_unwind(e);
    }
    assert!(
        rest.contains("no connection of the Hub came to carry it"),
        "{rest}"
    );
}

/// [6.2-B, L3] Negotiated, not argued: the agent says in its report that it
/// offers a Hub socket, and binds `hub.sock` beside its launcher socket
/// (mode 0600) only when the environment asks for it. An environment that
/// does not ask, as a Hub of an earlier release sends, leaves the pod
/// without one.
#[tokio::test]
async fn the_hub_socket_is_bound_when_the_environment_asks_for_it_and_only_then() {
    for asks in [false, true] {
        let rig = Rig::with(|c| c.launcher_timeout = Duration::from_secs(2)).await;
        let path = rig.cfg.launcher_socket.with_file_name("hub.sock");
        let (mut hub, report) = rig.hub(MEMBER, 1).await;
        assert_eq!(report["hub_socket"], true, "{report:?}");
        assert!(!path.exists(), "nothing is bound before it is asked for");
        let mut env = json!({"type": "env", "entries": [{"name": "A", "value": "eA=="}]});
        if asks {
            env["hub_socket"] = json!(true);
        }
        hub.send(env).await.unwrap();
        // Bound before the environment waits for the launcher.
        let until = tokio::time::Instant::now() + Duration::from_secs(1);
        while asks && !path.exists() && tokio::time::Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(path.exists(), asks, "asks: {asks}");
        if asks {
            let meta = std::fs::symlink_metadata(&path).unwrap();
            assert!(meta.file_type().is_socket());
            assert_eq!(meta.permissions().mode() & 0o777, 0o600);
            // And it is served: a connection becomes a stream to the Hub.
            let mut app = UnixStream::connect(&path).await.unwrap();
            app.write_all(b"GET / HTTP/1.1\r\n\r\n").await.unwrap();
            let mut s = tokio::time::timeout(WAIT, hub.inbound.recv())
                .await
                .unwrap()
                .expect("a stream from the agent");
            let header = proto::read_msg(&mut s).await.unwrap();
            assert_eq!(header["type"], "hub_socket");
        }
    }
}
