//! The helper's socket: who may call, how much a caller may send, and how
//! long it may take.
//!
//! One connection carries one request and one response. A caller that is
//! not the Hub's user is refused before anything it sent is read.

use crate::log::{Event, Record};
use crate::request::{Caller, Helper};
use openseat_types::helper_protocol::{
    HelperErrorCode, Outcome, PROTOCOL_VERSION, Request, Response, decode_body, decode_len,
    encode_frame,
};
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// The limits of one connection and of all together.
#[derive(Clone, Copy, Debug)]
pub struct ServerLimits {
    /// How long a caller has to send its whole request.
    pub read: Duration,
    /// How long a caller has to take the response.
    pub write: Duration,
    /// How many requests are worked on at once. A stop waits for its
    /// grace period, so this is more than a handful.
    pub connections: usize,
}

impl Default for ServerLimits {
    fn default() -> Self {
        Self {
            read: Duration::from_secs(5),
            write: Duration::from_secs(5),
            connections: 64,
        }
    }
}

/// Whether a caller with this user id may use the helper: only the Hub's
/// user. Root is refused like anyone else; nothing but the Hub is meant to
/// call, and an operator has `systemctl`.
pub fn check_caller(uid: u32, hub_uid: u32) -> Result<(), String> {
    if hub_uid == 0 {
        return Err("the Hub's user is root, which the helper does not accept".to_owned());
    }
    if uid != hub_uid {
        return Err(format!(
            "the caller has user id {uid}; only the Hub's user, id {hub_uid}, may call"
        ));
    }
    Ok(())
}

/// The caller of a connection, as the kernel reports it.
pub fn peer(stream: &UnixStream) -> std::io::Result<Caller> {
    let credentials = rustix::net::sockopt::socket_peercred(stream)?;
    Ok(Caller {
        uid: Some(credentials.uid.as_raw()),
        pid: Some(credentials.pid.as_raw_nonzero().get()),
    })
}

/// Reads exactly `buffer.len()` bytes before `deadline`.
fn read_until(
    stream: &mut UnixStream,
    buffer: &mut [u8],
    deadline: Instant,
) -> std::io::Result<()> {
    let mut done = 0;
    while done < buffer.len() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        stream.set_read_timeout(Some(left))?;
        match stream.read(&mut buffer[done..]) {
            Ok(0) => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => done += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                return Err(std::io::ErrorKind::TimedOut.into());
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn respond(stream: &mut UnixStream, response: &Response, limits: &ServerLimits) {
    // A caller that went away gets no answer; the request was logged.
    if let Ok(frame) = encode_frame(response) {
        let _ = stream.set_write_timeout(Some(limits.write));
        let _ = stream.write_all(&frame);
    }
}

fn refuse(
    helper: &Helper,
    stream: &mut UnixStream,
    caller: Caller,
    code: HelperErrorCode,
    message: String,
    limits: &ServerLimits,
) {
    helper.log().write(&Record {
        peer_uid: caller.uid,
        peer_pid: caller.pid,
        ..Record::new(Event::Refused, message.clone())
    });
    let response = Response {
        version: PROTOCOL_VERSION,
        // No request was read, so there is no id to repeat.
        id: 0,
        outcome: Outcome::Error { code, message },
    };
    respond(stream, &response, limits);
}

/// Serves one connection whose caller is already known: reads one
/// request, does it, writes one response.
pub fn serve_as(helper: &Helper, mut stream: UnixStream, caller: Caller, limits: &ServerLimits) {
    let hub = helper.policy().hub.uid;
    let allowed = match caller.uid {
        Some(uid) => check_caller(uid, hub),
        None => Err("the caller's user id is not known".to_owned()),
    };
    if let Err(why) = allowed {
        return refuse(
            helper,
            &mut stream,
            caller,
            HelperErrorCode::Refused,
            why,
            limits,
        );
    }
    let deadline = Instant::now() + limits.read;
    let mut prefix = [0u8; 4];
    if let Err(e) = read_until(&mut stream, &mut prefix, deadline) {
        let why = format!("no request was read: {e}");
        return refuse(
            helper,
            &mut stream,
            caller,
            HelperErrorCode::Invalid,
            why,
            limits,
        );
    }
    // The length is checked before anything is allocated for the body.
    let length = match decode_len(prefix) {
        Ok(length) => length,
        Err(e) => {
            return refuse(
                helper,
                &mut stream,
                caller,
                HelperErrorCode::Invalid,
                e.to_string(),
                limits,
            );
        }
    };
    let mut body = vec![0u8; length];
    if let Err(e) = read_until(&mut stream, &mut body, deadline) {
        let why = format!("the request was not sent completely: {e}");
        return refuse(
            helper,
            &mut stream,
            caller,
            HelperErrorCode::Invalid,
            why,
            limits,
        );
    }
    let request: Request = match decode_body(&body) {
        Ok(request) => request,
        Err(e) => {
            return refuse(
                helper,
                &mut stream,
                caller,
                HelperErrorCode::Invalid,
                e.to_string(),
                limits,
            );
        }
    };
    // A move's walk stops at the next entry once the caller is gone: its
    // time is over, and it closed the connection (C117(4)).
    let gone = || caller_gone(&stream);
    let response = helper.handle_until(&request, caller, &gone);
    respond(&mut stream, &response, limits);
}

/// Whether the caller closed its end of the connection: it sends nothing
/// after its request, so the end of the stream (or an error) means it is
/// gone. Looks without waiting and without taking anything.
pub fn caller_gone(stream: &UnixStream) -> bool {
    use rustix::net::RecvFlags;
    let mut byte = [0u8; 1];
    match rustix::net::recv(stream, &mut byte[..], RecvFlags::PEEK | RecvFlags::DONTWAIT) {
        Ok((0, _)) => true,
        Ok(_) => false,
        Err(rustix::io::Errno::AGAIN) | Err(rustix::io::Errno::INTR) => false,
        Err(_) => true,
    }
}

/// Serves one connection, taking the caller from the socket.
pub fn serve_connection(helper: &Helper, mut stream: UnixStream, limits: &ServerLimits) {
    match peer(&stream) {
        Ok(caller) => serve_as(helper, stream, caller, limits),
        Err(e) => refuse(
            helper,
            &mut stream,
            Caller::default(),
            HelperErrorCode::Refused,
            format!("the caller's user id cannot be read from the socket: {e}"),
            limits,
        ),
    }
}

/// Accepts connections until the listener fails. Each connection gets a
/// thread; beyond `limits.connections` at once, a connection is closed
/// unanswered.
pub fn serve(helper: Arc<Helper>, listener: UnixListener, limits: ServerLimits) -> std::io::Error {
    let active = Arc::new(AtomicUsize::new(0));
    loop {
        let stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return e,
        };
        if active.fetch_add(1, Ordering::SeqCst) >= limits.connections {
            active.fetch_sub(1, Ordering::SeqCst);
            helper.log().write(&Record::new(
                Event::Refused,
                format!(
                    "a connection was closed: {} requests are being worked on already",
                    limits.connections
                ),
            ));
            continue;
        }
        let (helper, active) = (Arc::clone(&helper), Arc::clone(&active));
        let spawned = std::thread::Builder::new()
            .name("request".to_owned())
            .spawn(move || {
                // A panic in one request must not take the count with it.
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    serve_connection(&helper, stream, &limits);
                }));
                active.fetch_sub(1, Ordering::SeqCst);
            });
        if spawned.is_err() {
            // The closure, and with it the connection, was dropped.
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The Hub sends its request and waits: it is there. Once its time is
    /// over it drops the connection, and the walk learns it is gone.
    #[test]
    fn a_caller_that_closed_the_connection_is_gone_and_one_that_waits_is_not() {
        let (ours, theirs) = UnixStream::pair().unwrap();
        assert!(!caller_gone(&ours));
        drop(theirs);
        assert!(caller_gone(&ours));
        // A caller that sent more than its request is still there, and
        // nothing it sent is taken.
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        theirs.write_all(b"x").unwrap();
        assert!(!caller_gone(&ours));
        assert!(!caller_gone(&ours));
    }
}
