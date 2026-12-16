//! The relay carries HTTP, a stream and a WebSocket to the application's
//! socket, and a build's connections to the package proxy back to the Hub.

mod common;
use bytes::Bytes;
use common::*;
use futures_util::{SinkExt, StreamExt};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use openseat_agent::proto;
use serde_json::json;
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UnixListener};
use tokio_tungstenite::tungstenite::Message;

fn http_app(path: PathBuf) {
    let l = UnixListener::bind(&path).unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((s, _)) = l.accept().await else { return };
            tokio::spawn(async move {
                let svc = service_fn(|req: Request<Incoming>| async move {
                    let uri = req.uri().to_string();
                    let body = req.into_body().collect().await.unwrap().to_bytes();
                    Ok::<_, std::convert::Infallible>(Response::new(Full::new(Bytes::from(
                        format!("{uri}|{}", String::from_utf8_lossy(&body)),
                    ))))
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(s), svc)
                    .await;
            });
        }
    });
}

fn ws_app(path: PathBuf) {
    let l = UnixListener::bind(&path).unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((s, _)) = l.accept().await else { return };
            tokio::spawn(async move {
                let Ok(mut ws) = tokio_tungstenite::accept_async(s).await else {
                    return;
                };
                while let Some(Ok(m)) = ws.next().await {
                    if m.is_close() {
                        break;
                    }
                    if ws.send(m).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
}

#[tokio::test]
async fn the_relay_carries_http_with_keep_alive() {
    let rig = Rig::new().await;
    http_app(rig.app_sock());
    let (mut hub, _) = rig.hub(MEMBER, 1).await;
    let stream = hub.open_relay().await.unwrap();
    let (mut send, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(conn);
    for i in 0..3 {
        let req = Request::post(format!("/p/{i}?q=1"))
            .header("host", "app")
            .body(Full::new(Bytes::from(format!("body {i}"))))
            .unwrap();
        let resp = send.send_request(req).await.unwrap();
        assert_eq!(resp.status(), 200);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(body, format!("/p/{i}?q=1|body {i}").as_bytes());
    }
    // Several exchanges at once on one connection.
    let mut tasks = Vec::new();
    for i in 0..8 {
        let s = hub.open_relay().await.unwrap();
        tasks.push(tokio::spawn(async move {
            let (mut send, conn) = hyper::client::conn::http1::handshake(TokioIo::new(s))
                .await
                .unwrap();
            tokio::spawn(conn);
            let req = Request::get(format!("/x{i}"))
                .header("host", "app")
                .body(Full::new(Bytes::new()))
                .unwrap();
            let b = send
                .send_request(req)
                .await
                .unwrap()
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes();
            assert_eq!(b, format!("/x{i}|").as_bytes());
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
}

#[tokio::test]
async fn the_relay_carries_a_stream_both_ways() {
    let rig = Rig::new().await;
    echo_app(rig.app_sock());
    let (mut hub, _) = rig.hub(MEMBER, 1).await;
    let s = hub.open_relay().await.unwrap();
    let (mut r, mut w) = tokio::io::split(s);
    // 12 MiB, more than the 4 MiB window, so the flow control is used.
    let total: usize = std::env::var("RELAY_TOTAL")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(12 * 1024 * 1024);
    let data: Vec<u8> = (0..total)
        .map(|i| (i.wrapping_mul(31) >> 3) as u8)
        .collect();
    let sent = data.clone();
    let writer = tokio::spawn(async move {
        for c in sent.chunks(64 * 1024) {
            w.write_all(c).await.unwrap();
        }
        w.shutdown().await.unwrap();
    });
    let mut got = Vec::with_capacity(total);
    tokio::time::timeout(Duration::from_secs(60), r.read_to_end(&mut got))
        .await
        .expect("in time")
        .unwrap();
    writer.await.unwrap();
    assert_eq!(got.len(), total);
    assert!(got == data, "the bytes differ");
}

#[tokio::test]
async fn the_relay_carries_a_websocket() {
    let rig = Rig::new().await;
    ws_app(rig.app_sock());
    let (mut hub, _) = rig.hub(MEMBER, 1).await;
    let s = hub.open_relay().await.unwrap();
    let (mut ws, resp) = tokio_tungstenite::client_async("ws://app/ws", s)
        .await
        .unwrap();
    assert_eq!(resp.status(), 101);
    for i in 0..20 {
        ws.send(Message::Text(format!("message {i}").into()))
            .await
            .unwrap();
        let m = tokio::time::timeout(WAIT, ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(m, Message::Text(format!("message {i}").into()));
    }
    ws.send(Message::Binary(vec![7u8; 100_000].into()))
        .await
        .unwrap();
    let m = tokio::time::timeout(WAIT, ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(m.len(), 100_000);
    // The socket stays up while the control stream is used.
    let r = hub
        .request(json!({"type": "trust_drop", "fingerprint": "00"}))
        .await
        .unwrap();
    assert_eq!(msg_type(&r), "ok");
    ws.send(Message::Text("still".into())).await.unwrap();
    assert_eq!(
        tokio::time::timeout(WAIT, ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        Message::Text("still".into())
    );
}

#[tokio::test]
async fn an_application_that_is_not_there_ends_the_stream() {
    let rig = Rig::new().await;
    let (mut hub, _) = rig.hub(MEMBER, 1).await;
    let mut s = hub.open_relay().await.unwrap();
    let mut b = [0u8; 8];
    let n = tokio::time::timeout(WAIT, s.read(&mut b)).await.unwrap();
    assert!(matches!(n, Ok(0) | Err(_)));
    // And a header of another type gets no relay.
    let mut s = hub.control.open_stream().await.unwrap();
    proto::write_msg(&mut s, &json!({"type": "something_else"}))
        .await
        .unwrap();
    let n = tokio::time::timeout(WAIT, s.read(&mut b)).await.unwrap();
    assert!(matches!(n, Ok(0) | Err(_)));
}

#[tokio::test]
async fn a_builds_proxy_connections_become_streams_to_the_hub() {
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let rig = Rig::with(move |c| c.proxy_port = Some(port)).await;
    // No Hub connection yet: the connection is held, not closed, until a
    // Hub connection is admitted (then it is carried).
    let mut c = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    c.write_all(b"CONNECT pypi.org:443").await.unwrap();
    let mut b = [0u8; 8];
    assert!(
        tokio::time::timeout(Duration::from_millis(500), c.read(&mut b))
            .await
            .is_err(),
        "the connection is held while there is no Hub"
    );

    let (mut hub, _) = rig.hub(MEMBER, 1).await;
    let mut s = tokio::time::timeout(WAIT, hub.inbound.recv())
        .await
        .unwrap()
        .expect("a stream from the agent");
    let header = proto::read_msg(&mut s).await.unwrap();
    assert_eq!(header["type"], "proxy");
    let mut got = [0u8; 20];
    tokio::time::timeout(WAIT, s.read_exact(&mut got))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&got, b"CONNECT pypi.org:443");
    s.write_all(b"HTTP/1.1 200 OK").await.unwrap();
    let mut back = [0u8; 15];
    tokio::time::timeout(WAIT, c.read_exact(&mut back))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&back, b"HTTP/1.1 200 OK");

    // With a higher epoch, the new connection carries them.
    let (mut hub2, _) = rig.hub("member-b", 2).await;
    let mut c2 = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    c2.write_all(b"x").await.unwrap();
    let s2 = tokio::time::timeout(WAIT, hub2.inbound.recv())
        .await
        .unwrap();
    assert!(s2.is_some());
}

fn free_port() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
}

#[tokio::test]
async fn a_proxy_connection_with_no_hub_is_closed_after_the_wait() {
    let port = free_port();
    let rig = Rig::with(move |c| {
        c.proxy_port = Some(port);
        c.proxy_hub_wait = Duration::from_secs(1);
    })
    .await;
    let start = std::time::Instant::now();
    let mut c = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let mut b = [0u8; 8];
    let n = tokio::time::timeout(WAIT, c.read(&mut b)).await.unwrap();
    assert!(matches!(n, Ok(0) | Err(_)));
    assert!(
        start.elapsed() >= Duration::from_millis(900),
        "held for the wait"
    );
    drop(rig);
}

#[tokio::test]
async fn proxy_connections_beyond_the_cap_fail_alone() {
    let port = free_port();
    let rig = Rig::with(move |c| {
        c.proxy_port = Some(port);
        c.max_proxy_connections = 4;
    })
    .await;
    let (mut hub, _) = rig.hub(MEMBER, 1).await;
    let mut held = Vec::new();
    for i in 0..4u8 {
        let mut c = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        c.write_all(&[i]).await.unwrap();
        let s = tokio::time::timeout(WAIT, hub.inbound.recv())
            .await
            .unwrap()
            .expect("a stream");
        held.push((c, s));
    }
    // More than the cap: each is closed, and only itself.
    for _ in 0..40 {
        let mut c = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let mut b = [0u8; 8];
        let n = tokio::time::timeout(WAIT, c.read(&mut b)).await.unwrap();
        assert!(matches!(n, Ok(0) | Err(_)));
    }
    // The Hub connection and the held ones are alive.
    let r = hub
        .request(serde_json::json!({"type": "nonsense"}))
        .await
        .unwrap();
    assert_eq!(r["code"], "agent.bad_message", "{r:?}");
    let (c, s) = &mut held[0];
    let _ = proto::read_msg(s).await.unwrap();
    c.write_all(b"again").await.unwrap();
    let mut got = [0u8; 6];
    tokio::time::timeout(WAIT, s.read_exact(&mut got[..1]))
        .await
        .unwrap()
        .unwrap();
    // The cap frees a place when a connection ends.
    drop(held);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut c = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    c.write_all(b"x").await.unwrap();
    assert!(
        tokio::time::timeout(WAIT, hub.inbound.recv())
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn more_streams_than_yamux_holds_do_not_tear_the_connection_down() {
    // 256 concurrent proxy connections with a cap well below the streams
    // a connection holds: the surplus fails, the connection stays.
    let port = free_port();
    let rig = Rig::with(move |c| c.proxy_port = Some(port)).await;
    assert!(rig.cfg.max_proxy_connections <= 128);
    let (mut hub, _) = rig.hub(MEMBER, 1).await;
    let mut cs = Vec::new();
    for _ in 0..256 {
        if let Ok(mut c) = TcpStream::connect(("127.0.0.1", port)).await {
            let _ = c.write_all(b"x").await;
            cs.push(c);
        }
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let r = hub
        .request(serde_json::json!({"type": "nonsense"}))
        .await
        .unwrap();
    assert_eq!(r["code"], "agent.bad_message", "{r:?}");
}

#[tokio::test]
async fn a_peer_that_opens_streams_to_the_limit_keeps_its_connection() {
    let rig = Rig::new().await;
    let (mut hub, _) = rig.hub(MEMBER, 1).await;
    let mut held = Vec::new();
    let mut refused = 0;
    for _ in 0..300 {
        match hub.control.open_stream().await {
            Ok(mut s) => {
                // A started header that never ends keeps the stream open.
                if s.write_all(&[0, 0, 0, 9]).await.is_ok() && s.flush().await.is_ok() {
                    held.push(s);
                }
            }
            Err(_) => refused += 1,
        }
    }
    assert!(refused > 0, "the opens beyond the limit were refused");
    assert!(held.len() <= 255);
    let r = hub
        .request(serde_json::json!({"type": "nonsense"}))
        .await
        .unwrap();
    assert_eq!(r["code"], "agent.bad_message", "{r:?}");
}

/// A Hub that asks (`ack`) is told whether the application's socket was
/// opened, before any byte flows: with no application the agent refuses
/// in words, and with one the stream carries data after the answer. The
/// agent's report says that it answers.
#[tokio::test]
async fn a_relay_that_asks_is_told_whether_the_application_was_reached() {
    let rig = Rig::new().await;
    let (mut hub, report) = rig.hub(MEMBER, 1).await;
    assert_eq!(report["relay_ack"], true, "{report:?}");
    // Nothing listens at the application's socket.
    let refusal = hub
        .open_relay_acked()
        .await
        .unwrap()
        .err()
        .expect("refused");
    assert_eq!(refusal["type"], "relay_result", "{refusal:?}");
    assert_eq!(refusal["ok"], false);
    assert_eq!(refusal["code"], proto::ERR_APP_UNREACHABLE);
    // With an application, the answer comes first and the bytes after.
    echo_app(rig.app_sock());
    let mut s = hub.open_relay_acked().await.unwrap().expect("opened");
    s.write_all(b"after the answer").await.unwrap();
    let mut got = [0u8; 16];
    tokio::time::timeout(Duration::from_secs(10), s.read_exact(&mut got))
        .await
        .expect("in time")
        .unwrap();
    assert_eq!(&got, b"after the answer");
    // A Hub that does not ask gets raw bytes from the first, as before.
    let mut plain = hub.open_relay().await.unwrap();
    plain.write_all(b"plain").await.unwrap();
    let mut got = [0u8; 5];
    tokio::time::timeout(Duration::from_secs(10), plain.read_exact(&mut got))
        .await
        .expect("in time")
        .unwrap();
    assert_eq!(&got, b"plain");
}

/// `finish` takes single names of entries to remove and nothing else:
/// `.`, `..`, a name with `/` and an empty one are refused as a bad
/// message, before the tree is looked at.
#[tokio::test]
async fn finish_refuses_a_name_to_remove_that_is_not_one_entry() {
    let rig = Rig::new().await;
    let (mut hub, _) = rig.hub(MEMBER, 1).await;
    let dir = tempfile::tempdir().unwrap();
    let tree = dir.path().join("tree");
    std::fs::create_dir_all(tree.join("keep")).unwrap();
    std::fs::write(dir.path().join("beside"), b"x").unwrap();
    for name in [".", "..", "a/b", "", "../beside"] {
        let answer = hub
            .request(json!({
                "type": "finish",
                "what": "environment",
                "path": tree,
                "remove": [name],
                "max_bytes": 1 << 20,
                "max_entries": 100,
                "max_depth": 8,
            }))
            .await
            .unwrap();
        assert_eq!(answer["type"], "error", "{name:?}: {answer:?}");
        assert_eq!(
            answer["code"],
            proto::ERR_BAD_MESSAGE,
            "{name:?}: {answer:?}"
        );
    }
    assert!(tree.join("keep").is_dir());
    assert!(dir.path().join("beside").is_file());
}

/// `finish` of a run's output (C30): the files are listed with their
/// sizes and made the group's to read; a hostile entry is refused as the
/// content's fault, naming it; a run's output has nothing to remove.
#[tokio::test]
async fn finish_lists_a_runs_output_and_refuses_a_hostile_entry() {
    let rig = Rig::new().await;
    let (mut hub, _) = rig.hub(MEMBER, 1).await;
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("output");
    std::fs::create_dir_all(out.join("sub")).unwrap();
    std::fs::write(out.join("index.html"), b"<p>hello</p>\n").unwrap();
    std::fs::write(out.join("sub/a.txt"), b"data\n").unwrap();
    let ask = |remove: serde_json::Value| {
        json!({
            "type": "finish",
            "what": "run",
            "path": out,
            "remove": remove,
            "max_bytes": 1 << 20,
            "max_entries": 100,
            "max_depth": 8,
        })
    };
    let answer = hub.request(ask(json!([]))).await.unwrap();
    assert_eq!(answer["type"], "finished", "{answer:?}");
    assert_eq!(
        (answer["files"].as_u64(), answer["bytes"].as_u64()),
        (Some(2), Some(18))
    );
    assert_eq!(answer["listed"], true);
    let mut list: Vec<(String, u64)> = answer["list"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            (
                f["path"].as_str().unwrap().to_owned(),
                f["size"].as_u64().unwrap(),
            )
        })
        .collect();
    list.sort();
    assert_eq!(
        list,
        vec![("index.html".to_owned(), 13), ("sub/a.txt".to_owned(), 5)]
    );
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(out.join("sub/a.txt"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o7777, 0o440);

    let answer = hub.request(ask(json!(["sub"]))).await.unwrap();
    assert_eq!(answer["code"], proto::ERR_BAD_MESSAGE, "{answer:?}");
    assert!(out.join("sub").is_dir());

    std::fs::hard_link(out.join("index.html"), out.join("qx-hard-7")).unwrap();
    let answer = hub.request(ask(json!([]))).await.unwrap();
    assert_eq!(answer["type"], "error", "{answer:?}");
    assert_eq!(answer["code"], proto::ERR_FINISH_FAILED);
    assert_eq!(answer["refusal"], "content");
    assert!(
        answer["message"].as_str().unwrap().contains("qx-hard-7")
            || answer["message"].as_str().unwrap().contains("index.html"),
        "{answer:?}"
    );
}
