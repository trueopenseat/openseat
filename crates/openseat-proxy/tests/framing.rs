//! The framing rejections, with raw bytes on a socket against a real HTTP
//! server that runs the proxy. Nothing ambiguous may reach an instance.

mod common;

use common::*;
use openseat_proxy::framing::MAX_HEAD;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const HOST: &str = "Host: sales.apps.example.com\r\n";

async fn public_hub() -> (Hub, Upstream) {
    let (hub, upstream) = hub().await;
    let space = hub.resolver.add("sales");
    hub.access.public.lock().unwrap().insert(space);
    (hub, upstream)
}

/// Sends the bytes and returns the first response. A server that closes
/// the connection without a word has refused as well; that is `None`.
async fn first_reply(hub: &Hub, request: &[u8]) -> Option<Reply> {
    let raw = send_raw(hub.addr, request).await;
    (!raw.is_empty()).then(|| parse_reply(&raw))
}

async fn assert_refused(headers: &str, body: &str, what: &str) {
    let (hub, upstream) = public_hub().await;
    let request = format!("POST /x HTTP/1.1\r\n{HOST}{headers}\r\n{body}");
    let reply = first_reply(&hub, request.as_bytes()).await;
    let status = reply.as_ref().map(|r| r.status);
    assert_eq!(status, Some(400), "{what}: {headers:?}");
    assert!(
        upstream.seen().is_empty(),
        "{what}: the instance received {:?}",
        upstream.seen()
    );
    assert_eq!(hub.slots.held(), 0);
}

#[tokio::test]
async fn an_ordinary_request_passes() {
    let (hub, upstream) = public_hub().await;
    let request =
        format!("POST /x HTTP/1.1\r\n{HOST}Content-Length: 5\r\nConnection: close\r\n\r\nhello");
    let reply = first_reply(&hub, request.as_bytes()).await.unwrap();
    assert_eq!(reply.status, 200);
    assert_eq!(upstream.last().body, b"hello");
}

#[tokio::test]
async fn content_length_with_transfer_encoding_is_refused_in_either_order() {
    assert_refused(
        "Content-Length: 5\r\nTransfer-Encoding: chunked\r\n",
        "0\r\n\r\n",
        "length then encoding",
    )
    .await;
    assert_refused(
        "Transfer-Encoding: chunked\r\nContent-Length: 5\r\n",
        "0\r\n\r\n",
        "encoding then length",
    )
    .await;
}

#[tokio::test]
async fn a_smuggled_request_behind_an_ambiguous_one_never_reaches_the_instance() {
    let (hub, upstream) = public_hub().await;
    // Read by its length the body is `0\r\n\r\nGET /admin...`; read as
    // chunked the body is empty and a second request follows.
    let smuggled = "GET /admin HTTP/1.1\r\nHost: sales.apps.example.com\r\n\r\n";
    let body = format!("0\r\n\r\n{smuggled}");
    let request = format!(
        "POST /x HTTP/1.1\r\n{HOST}Content-Length: {}\r\nTransfer-Encoding: chunked\r\n\r\n{body}",
        body.len()
    );
    let raw = send_raw(hub.addr, request.as_bytes()).await;
    let reply = parse_reply(&raw);
    assert_eq!(reply.status, 400);
    assert_eq!(reply.json()["code"], "request.invalid");
    assert_eq!(reply.header("connection"), Some("close"));
    // One response, then the connection is closed: the second request
    // got no answer of its own.
    assert_eq!(
        String::from_utf8_lossy(&raw).matches("HTTP/1.1 ").count(),
        1
    );
    assert!(upstream.seen().is_empty(), "{:?}", upstream.seen());
}

#[tokio::test]
async fn a_repeated_content_length_is_refused_even_when_the_values_agree() {
    assert_refused(
        "Content-Length: 5\r\nContent-Length: 5\r\n",
        "hello",
        "equal",
    )
    .await;
    assert_refused(
        "Content-Length: 5\r\nContent-Length: 6\r\n",
        "hello",
        "different",
    )
    .await;
    assert_refused(
        "Content-Length: 5\r\ncontent-length: 5\r\n",
        "hello",
        "other case",
    )
    .await;
    assert_refused("Content-Length: 5, 5\r\n", "hello", "a list").await;
}

#[tokio::test]
async fn a_content_length_that_is_not_a_number_is_refused() {
    for value in [
        "abc",
        "+5",
        "-5",
        "5 5",
        "0x5",
        "5.0",
        "",
        "99999999999999999999999999",
    ] {
        assert_refused(
            &format!("Content-Length: {value}\r\n"),
            "hello",
            "not a number",
        )
        .await;
    }
}

#[tokio::test]
async fn a_transfer_encoding_other_than_chunked_is_refused() {
    for value in [
        "gzip",
        "identity",
        "gzip, chunked",
        "chunked, gzip",
        "xchunked",
        "chunked, chunked",
        "",
    ] {
        assert_refused(
            &format!("Transfer-Encoding: {value}\r\n"),
            "5\r\nhello\r\n0\r\n\r\n",
            "not chunked",
        )
        .await;
    }
    assert_refused(
        "Transfer-Encoding: chunked\r\nTransfer-Encoding: chunked\r\n",
        "0\r\n\r\n",
        "repeated",
    )
    .await;
}

#[tokio::test]
async fn control_characters_in_header_names_and_values_are_refused() {
    for header in [
        "X-A: a\0b\r\n",
        "X-A: a\x01b\r\n",
        "X-A: a\x0bb\r\n",
        "X-A: a\x7fb\r\n",
        "X-A: a\rb\r\n",
        "X\0A: a\r\n",
        "X\x01A: a\r\n",
        "X A: a\r\n",
        "X-A : a\r\n",
    ] {
        assert_refused(
            &format!("{header}Content-Length: 0\r\n"),
            "",
            "control character",
        )
        .await;
    }
}

#[tokio::test]
async fn obsolete_line_folding_is_refused() {
    assert_refused(
        "X-A: a\r\n b\r\nContent-Length: 0\r\n",
        "",
        "folded with a space",
    )
    .await;
    assert_refused(
        "X-A: a\r\n\tb\r\nContent-Length: 0\r\n",
        "",
        "folded with a tab",
    )
    .await;
    // The dangerous case: a folded line that hides a second length.
    assert_refused(
        "Content-Length: 0\r\n Content-Length: 44\r\n",
        "",
        "a folded length",
    )
    .await;
}

#[tokio::test]
async fn a_header_block_over_64_kib_is_refused() {
    let (hub, upstream) = public_hub().await;
    let big = "a".repeat(MAX_HEAD);
    let request = format!("GET / HTTP/1.1\r\n{HOST}X-Big: {big}\r\nConnection: close\r\n\r\n");
    let reply = first_reply(&hub, request.as_bytes()).await;
    assert_eq!(reply.map(|r| r.status), Some(400));
    assert!(upstream.seen().is_empty());

    // Many small headers add up to the same.
    let many: String = (0..90)
        .map(|i| format!("X-H{i}: {}\r\n", "b".repeat(800)))
        .collect();
    let request = format!("GET / HTTP/1.1\r\n{HOST}{many}Connection: close\r\n\r\n");
    assert!(request.len() > MAX_HEAD);
    let reply = first_reply(&hub, request.as_bytes()).await;
    assert_eq!(reply.map(|r| r.status), Some(400));
    assert!(upstream.seen().is_empty());

    // A large head under the limit passes.
    let fits = "a".repeat(MAX_HEAD - 1024);
    let request = format!("GET / HTTP/1.1\r\n{HOST}X-Big: {fits}\r\nConnection: close\r\n\r\n");
    let reply = first_reply(&hub, request.as_bytes()).await.unwrap();
    assert_eq!(reply.status, 200);
    assert_eq!(upstream.seen().len(), 1);
}

#[tokio::test]
async fn a_head_that_never_ends_is_refused_by_the_http_library() {
    let (hub, upstream) = public_hub().await;
    let mut stream = TcpStream::connect(hub.addr).await.unwrap();
    stream
        .write_all(format!("GET / HTTP/1.1\r\n{HOST}").as_bytes())
        .await
        .unwrap();
    // Far more than any head may be, and never a blank line.
    let line = format!("X-Fill: {}\r\n", "c".repeat(8000));
    let mut raw = Vec::new();
    for _ in 0..200 {
        if stream.write_all(line.as_bytes()).await.is_err() {
            break;
        }
    }
    let _ = tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut raw)).await;
    if !raw.is_empty() {
        let status = parse_reply(&raw).status;
        assert!(status == 431 || status == 400, "{status}");
    }
    assert!(upstream.seen().is_empty());
}

#[tokio::test]
async fn more_headers_than_the_http_library_accepts_are_refused() {
    let (hub, upstream) = public_hub().await;
    let many: String = (0..150).map(|i| format!("X-H{i}: 1\r\n")).collect();
    let request = format!("GET / HTTP/1.1\r\n{HOST}{many}Connection: close\r\n\r\n");
    let reply = first_reply(&hub, request.as_bytes()).await;
    let status = reply.map(|r| r.status);
    assert!(matches!(status, Some(400 | 431)), "{status:?}");
    assert!(upstream.seen().is_empty());
}

#[tokio::test]
async fn a_malformed_chunked_body_is_not_forwarded_as_a_complete_request() {
    for body in [
        "5\nhello\r\n0\r\n\r\n",
        "zz\r\nhello\r\n0\r\n\r\n",
        "5\r\nhelloXX0\r\n\r\n",
        "-5\r\nhello\r\n0\r\n\r\n",
        "FFFFFFFFFFFFFFFFF\r\nhello\r\n0\r\n\r\n",
    ] {
        let (hub, upstream) = public_hub().await;
        let request = format!(
            "POST /x HTTP/1.1\r\n{HOST}Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n{body}"
        );
        let reply = first_reply(&hub, request.as_bytes()).await;
        let status = reply.map(|r| r.status);
        assert_ne!(status, Some(200), "{body:?}");
        // Whatever the instance saw of it, it was never told the body
        // was complete.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            upstream.seen().is_empty(),
            "{body:?}: {:?}",
            upstream.seen()
        );
        eventually("the slot is released", || hub.slots.held() == 0).await;
    }
}

#[tokio::test]
async fn after_a_violation_the_connection_serves_nothing_more() {
    let (hub, upstream) = public_hub().await;
    // A good request, then a bad one, then another good one, all sent at
    // once on one connection.
    let request = format!(
        "GET /one HTTP/1.1\r\n{HOST}\r\n\
         POST /two HTTP/1.1\r\n{HOST}Content-Length: 2\r\nContent-Length: 2\r\n\r\nhi\
         GET /three HTTP/1.1\r\n{HOST}\r\n"
    );
    let raw = send_raw(hub.addr, request.as_bytes()).await;
    let text = String::from_utf8_lossy(&raw);
    assert!(text.contains("HTTP/1.1 400"), "{text}");
    assert!(!text.contains("hello from a\r\n") || text.matches("HTTP/1.1 200").count() <= 1);
    let paths: Vec<String> = upstream
        .seen()
        .iter()
        .map(|s| s.request_line().to_owned())
        .collect();
    assert!(
        paths.iter().all(|p| p == "GET /one HTTP/1.1"),
        "only the request before the violation may be forwarded: {paths:?}"
    );
}

#[tokio::test]
async fn a_body_that_looks_like_a_violation_is_only_a_body() {
    let (hub, upstream) = public_hub().await;
    let body = "POST / HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 2\r\nTransfer-Encoding: gzip\r\n\r\n";
    let request = format!(
        "POST /x HTTP/1.1\r\n{HOST}Content-Length: {}\r\n\r\n{body}\
         GET /after HTTP/1.1\r\n{HOST}Connection: close\r\n\r\n",
        body.len()
    );
    let raw = send_raw(hub.addr, request.as_bytes()).await;
    let text = String::from_utf8_lossy(&raw);
    assert_eq!(text.matches("HTTP/1.1 200").count(), 2, "{text}");
    let seen = upstream.seen();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].body, body.as_bytes());
    assert_eq!(seen[1].request_line(), "GET /after HTTP/1.1");
}

#[tokio::test]
async fn websocket_bytes_after_an_upgrade_are_not_read_as_requests() {
    let (hub, _upstream) = public_hub().await;
    let mut stream = TcpStream::connect(hub.addr).await.unwrap();
    stream
        .write_all(
            format!(
                "GET /ws HTTP/1.1\r\n{HOST}Upgrade: websocket\r\nConnection: Upgrade\r\n\
                 Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let mut byte = [0u8; 1];
        assert_eq!(stream.read(&mut byte).await.unwrap(), 1);
        head.push(byte[0]);
    }
    assert!(head.starts_with(b"HTTP/1.1 101 "));
    // A payload that would be a violation if it were a request head.
    let payload = b"GET / HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\n";
    for _ in 0..3 {
        stream.write_all(&frame(2, payload, true)).await.unwrap();
        let (opcode, got) = read_frame(&mut stream).await.unwrap();
        assert_eq!((opcode, got.as_slice()), (2, payload.as_slice()));
    }
}
