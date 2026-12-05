//! HTTP checks over an instance's Unix socket.
//!
//! A check is one `GET` on a new connection. Only the status line of the
//! answer is read; the body is of no interest and may be endless.

use crate::backend::{Check, ProbeResult};
use crate::connect::{self, Owner};
use std::path::Path;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// The longest status line accepted.
const MAX_STATUS_LINE: usize = 4096;

/// Performs a check against the listener `name` in the directory `dir`,
/// connected to as `connect::connect` does: never through a link, and only
/// to a socket of `owner`.
pub async fn probe_socket(dir: &Path, name: &str, owner: Owner, check: &Check) -> ProbeResult {
    let attempt = async {
        match connect::connect(dir, name, owner).await {
            Ok(stream) => probe_stream(stream, check).await,
            Err(e) => ProbeResult::Failed(format!("cannot connect to the instance: {e}")),
        }
    };
    with_timeout(check, attempt).await
}

/// Performs a check on a connection that is already open.
pub async fn probe_connection<S>(stream: S, check: &Check) -> ProbeResult
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    with_timeout(check, probe_stream(stream, check)).await
}

async fn with_timeout(check: &Check, attempt: impl Future<Output = ProbeResult>) -> ProbeResult {
    match tokio::time::timeout(check.timeout, attempt).await {
        Ok(result) => result,
        Err(_) => ProbeResult::Failed(format!("no answer within {} ms", check.timeout.as_millis())),
    }
}

async fn probe_stream<S>(mut stream: S, check: &Check) -> ProbeResult
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    if !is_safe_path(&check.path) {
        return ProbeResult::Failed(format!(
            "the check path `{}` is not a valid request path",
            check.path.escape_debug()
        ));
    }
    let request = format!(
        "GET {} HTTP/1.1\r\nHost: localhost\r\nUser-Agent: openseat-probe\r\nAccept: */*\r\n\
         Connection: close\r\n\r\n",
        check.path
    );
    if let Err(e) = stream.write_all(request.as_bytes()).await {
        return ProbeResult::Failed(format!("cannot send the request: {e}"));
    }
    let mut line = Vec::new();
    let mut byte = [0u8; 256];
    let status = loop {
        if let Some(end) = line.iter().position(|b| *b == b'\n') {
            break parse_status_line(&line[..end]);
        }
        if line.len() > MAX_STATUS_LINE {
            break None;
        }
        match stream.read(&mut byte).await {
            Ok(0) => break None,
            Ok(n) => line.extend_from_slice(&byte[..n]),
            Err(e) => return ProbeResult::Failed(format!("cannot read the answer: {e}")),
        }
    };
    match status {
        Some(status) if check.expect_status.contains(&status) => ProbeResult::Passed,
        Some(status) => ProbeResult::Failed(format!(
            "the instance answered {status}, expected one of {:?}",
            check.expect_status
        )),
        None => ProbeResult::Failed("the instance did not answer with HTTP".to_owned()),
    }
}

/// A request path that cannot smuggle a second request or header: the
/// rule a plan's paths are checked with.
fn is_safe_path(path: &str) -> bool {
    openseat_types::plan::probe_path_refused(path).is_none()
}

/// The status of `HTTP/1.x <status> <reason>`.
fn parse_status_line(line: &[u8]) -> Option<u16> {
    let line = std::str::from_utf8(line).ok()?.trim_end_matches('\r');
    let mut parts = line.splitn(3, ' ');
    let version = parts.next()?;
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return None;
    }
    let status = parts.next()?;
    if status.len() != 3 || !status.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    status.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::net::UnixListener;

    fn check(path: &str, expect: &[u16]) -> Check {
        Check {
            path: path.to_owned(),
            expect_status: expect.to_vec(),
            timeout: Duration::from_millis(500),
        }
    }

    /// Serves one connection: reads the request head, sends `answer`, and
    /// hands back what was received.
    async fn serve_once(listener: UnixListener, answer: &'static [u8]) -> String {
        let (mut conn, _) = listener.accept().await.unwrap();
        let mut head = Vec::new();
        let mut buf = [0u8; 512];
        while !head.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = conn.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            head.extend_from_slice(&buf[..n]);
        }
        conn.write_all(answer).await.unwrap();
        String::from_utf8(head).unwrap()
    }

    #[tokio::test]
    async fn an_expected_status_passes() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("s");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(serve_once(
            listener,
            b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n",
        ));
        let result = probe_socket(
            dir.path(),
            "s",
            Owner::Own,
            &check("/healthz?x=1", &[200, 204]),
        )
        .await;
        assert_eq!(result, ProbeResult::Passed);
        let request = server.await.unwrap();
        assert!(request.starts_with("GET /healthz?x=1 HTTP/1.1\r\n"));
        assert!(request.contains("\r\nConnection: close\r\n"));
    }

    #[tokio::test]
    async fn an_unexpected_status_fails_and_is_named() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("s");
        let listener = UnixListener::bind(&socket).unwrap();
        tokio::spawn(serve_once(listener, b"HTTP/1.1 503 Busy\r\n\r\n"));
        match probe_socket(dir.path(), "s", Owner::Own, &check("/", &[200])).await {
            ProbeResult::Failed(reason) => assert!(reason.contains("503"), "{reason}"),
            ProbeResult::Passed => panic!("503 is not 200"),
        }
    }

    #[tokio::test]
    async fn no_listener_fails() {
        let dir = tempfile::tempdir().unwrap();
        let result = probe_socket(dir.path(), "none", Owner::Own, &check("/", &[200])).await;
        assert!(matches!(result, ProbeResult::Failed(r) if r.contains("cannot connect")));
    }

    #[tokio::test]
    async fn a_link_a_file_or_a_socket_of_another_user_fails_and_nothing_is_connected_to() {
        let dir = tempfile::tempdir().unwrap();
        let decoy = dir.path().join("d");
        let listener = std::os::unix::net::UnixListener::bind(&decoy).unwrap();
        listener.set_nonblocking(true).unwrap();
        std::os::unix::fs::symlink(&decoy, dir.path().join("s")).unwrap();
        let result = probe_socket(dir.path(), "s", Owner::Own, &check("/", &[200])).await;
        assert!(
            matches!(&result, ProbeResult::Failed(r) if r.contains("symbolic link")),
            "{result:?}"
        );
        std::fs::write(dir.path().join("f"), b"").unwrap();
        let result = probe_socket(dir.path(), "f", Owner::Own, &check("/", &[200])).await;
        assert!(
            matches!(&result, ProbeResult::Failed(r) if r.contains("regular file")),
            "{result:?}"
        );
        std::fs::hard_link(&decoy, dir.path().join("h")).unwrap();
        let other = Owner::Uid(Owner::Own.uid().wrapping_add(1));
        let result = probe_socket(dir.path(), "h", other, &check("/", &[200])).await;
        assert!(
            matches!(&result, ProbeResult::Failed(r) if r.contains("belongs to uid")),
            "{result:?}"
        );
        let result = probe_socket(dir.path(), "d", other, &check("/", &[200])).await;
        assert!(matches!(&result, ProbeResult::Failed(_)), "{result:?}");
        assert!(listener.accept().is_err(), "the decoy was connected to");
    }

    #[tokio::test]
    async fn a_listener_that_never_answers_times_out() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("s");
        let listener = UnixListener::bind(&socket).unwrap();
        let hold = tokio::spawn(async move {
            let (conn, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
            drop(conn);
        });
        let started = std::time::Instant::now();
        let result = probe_socket(dir.path(), "s", Owner::Own, &check("/", &[200])).await;
        assert!(matches!(result, ProbeResult::Failed(r) if r.contains("no answer within")));
        assert!(started.elapsed() < Duration::from_secs(2));
        hold.abort();
    }

    #[tokio::test]
    async fn an_answer_that_is_not_http_fails() {
        for answer in [
            &b"SSH-2.0-OpenSSH\r\n"[..],
            b"HTTP/1.1 20x OK\r\n\r\n",
            b"HTTP/1.1 2000 OK\r\n\r\n",
            b"",
        ] {
            let (client, mut server) = tokio::io::duplex(1024);
            let task = tokio::spawn(async move {
                let mut buf = [0u8; 512];
                let _ = server.read(&mut buf).await;
                let _ = server.write_all(answer).await;
            });
            let result = probe_connection(client, &check("/", &[200])).await;
            assert!(
                matches!(&result, ProbeResult::Failed(r) if r.contains("did not answer with HTTP")),
                "{result:?}"
            );
            task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn an_endless_status_line_is_refused() {
        let (client, mut server) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            let junk = [b'a'; 1024];
            while server.write_all(&junk).await.is_ok() {}
        });
        let result = probe_connection(client, &check("/", &[200])).await;
        assert!(matches!(result, ProbeResult::Failed(_)));
    }

    #[tokio::test]
    async fn a_path_that_would_add_a_header_is_refused_before_sending() {
        for path in ["/a\r\nX-Evil: 1", "/a b", "no-slash", ""] {
            let (client, mut server) = tokio::io::duplex(1024);
            let result = probe_connection(client, &check(path, &[200])).await;
            assert!(
                matches!(&result, ProbeResult::Failed(r) if r.contains("not a valid request path")),
                "{path:?}"
            );
            let mut buf = [0u8; 16];
            assert_eq!(server.read(&mut buf).await.unwrap(), 0, "nothing was sent");
        }
    }
}
