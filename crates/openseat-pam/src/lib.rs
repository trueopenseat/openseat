//! `openseat-pam`: the root program that checks host-account passwords
//! through PAM for the Hub (C5, C11 and §2 of the design of stage 3c).
//!
//! It is started by systemd once per connection (`openseat-pam.socket`,
//! `Accept=yes`, at most 16 at once), with the connection as its standard
//! input and output. It reads its own root-owned configuration, takes one
//! request from the Hub's user only, applies every limit on who may sign
//! in, asks PAM, answers at a fixed time, and exits. It keeps no state:
//! a counter here would let one stranger lock everyone out by guessing.
//! It runs no program, reads no environment variable and takes nothing
//! from the caller but the request.
//!
//! The binary is `src/main.rs`. This library exists so that the tests in
//! `tests/` reach the same code: `tests/hostile.rs` serves connections in
//! its own process, with PAM and the account database replaced
//! (`pam::Pam`, `checks::Directory`), and `tests/host_pam.rs` runs the
//! real program under its real units on a host.
//!
//! Linux only. Elsewhere the crate is empty and the program says so.
#![cfg(target_os = "linux")]

pub mod answer;
pub mod checks;
pub mod config;
pub mod log;
pub mod pam;

use answer::{Timing, respond, start_watchdog};
use checks::{Directory, Refusal, after_pam, before_pam};
use config::Config;
use log::{Event, Log, Record};
use openseat_types::pam_protocol::{
    Answer, OLDEST_VERSION, ProtocolError, Request, VERSION, decode_request, limits,
};
use pam::{Pam, PamResult};
use std::io::Read;
use std::os::unix::net::UnixStream;
use std::time::Instant;
use zeroize::Zeroizing;

/// What one connection is served with.
pub struct Setup<'a> {
    pub config: &'a Config,
    pub pam: &'a dyn Pam,
    pub directory: &'a dyn Directory,
    pub timing: Timing,
    pub log: &'a Log,
}

/// The user id of the connection's peer, as the kernel recorded it when
/// the peer connected (`SO_PEERCRED`).
pub fn peer_uid(stream: &UnixStream) -> std::io::Result<u32> {
    Ok(rustix::net::sockopt::socket_peercred(stream)?.uid.as_raw())
}

/// Serves one connection, taking the caller from the socket.
pub fn serve(stream: UnixStream, setup: &Setup<'_>) {
    match peer_uid(&stream) {
        Ok(uid) => serve_as(stream, uid, setup),
        Err(e) => setup.log.write(&Record::new(
            Event::Closed,
            format!("the caller's user id cannot be read from the socket: {e}"),
        )),
    }
}

/// Reads one request before `deadline`, into `buffer`, which is
/// `MAX_REQUEST` bytes long. Returns how many bytes it holds.
fn read_request(
    stream: &mut UnixStream,
    buffer: &mut [u8],
    deadline: Instant,
) -> Result<usize, String> {
    let mut filled = 0;
    loop {
        match decode_request(&buffer[..filled]) {
            Ok(_) | Err(ProtocolError::OtherVersion(_)) => return Ok(filled),
            Err(ProtocolError::Invalid(why)) => return Err(format!("a malformed request: {why}")),
            Err(ProtocolError::Incomplete) => {}
        }
        if filled == buffer.len() {
            // A complete request is never longer than the buffer.
            return Err("a malformed request: too long".to_owned());
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err("the request was not complete within the time allowed".to_owned());
        }
        stream
            .set_read_timeout(Some(left))
            .map_err(|e| format!("the socket cannot be read: {e}"))?;
        match stream.read(&mut buffer[filled..]) {
            Ok(0) => {
                return Err(
                    "the caller closed the connection before the request was complete".to_owned(),
                );
            }
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                return Err("the request was not complete within the time allowed".to_owned());
            }
            Err(e) => return Err(format!("the socket cannot be read: {e}")),
        }
    }
}

/// Serves one connection whose caller is known: checks the caller, reads
/// one request, answers it.
pub fn serve_as(mut stream: UnixStream, caller: u32, setup: &Setup<'_>) {
    let log = setup.log;
    let closed = |message: String| {
        log.write(&Record {
            peer_uid: Some(caller),
            ..Record::new(Event::Closed, message)
        });
    };
    // The caller first: nothing it sent is read before it is known.
    let hub = match setup.directory.user(&setup.config.hub_user) {
        Ok(Some(entry)) => entry.uid,
        Ok(None) => {
            return log.write(&Record::new(
                Event::Startup,
                format!(
                    "the Hub's user `{}` of the configuration has no account",
                    setup.config.hub_user
                ),
            ));
        }
        Err(e) => {
            return log.write(&Record::new(
                Event::Startup,
                format!("the Hub's user cannot be looked up: {e}"),
            ));
        }
    };
    if hub == 0 {
        return log.write(&Record::new(
            Event::Startup,
            "the Hub's user is root, which the program does not accept",
        ));
    }
    if caller != hub {
        return closed(format!(
            "the caller has user id {caller}; only the Hub's user, id {hub}, may call"
        ));
    }

    let deadline = Instant::now() + setup.timing.read;
    let mut buffer = Zeroizing::new(vec![0u8; limits::MAX_REQUEST]);
    let filled = match read_request(&mut stream, &mut buffer, deadline) {
        Ok(filled) => filled,
        Err(why) => return closed(why),
    };
    let request = match decode_request(&buffer[..filled]) {
        Ok(request) => request,
        Err(ProtocolError::OtherVersion(version)) => {
            return versions(&mut stream, caller, Some(version), setup);
        }
        Err(e) => return closed(format!("a malformed request: {e}")),
    };
    let (user, password, client_addr) = match request {
        Request::Version => return versions(&mut stream, caller, None, setup),
        Request::Authenticate {
            user,
            password,
            client_addr,
        } => (user, password, client_addr),
    };

    let read_at = Instant::now();
    if let Some(after) = setup.timing.watchdog {
        start_watchdog(read_at + after);
    }
    let verdict = decide(user, password, client_addr, setup);
    let record = |event, message: &str, refusal: Option<&Refusal>| Record {
        peer_uid: Some(caller),
        client: Some(client_addr.to_owned()),
        user: refusal.and_then(|r| r.user.clone()),
        pam: refusal.and_then(|r| r.pam.clone()),
        ..Record::new(event, message)
    };
    let (answer, not_before, written) = match verdict {
        Ok(account) => {
            let message = format!("accepted user id {}", account.uid);
            let mut written = record(Event::Accepted, &message, None);
            written.user = Some(account.name.clone());
            (
                Answer::Accepted(account),
                read_at + setup.timing.acceptance,
                written,
            )
        }
        Err(refusal) => (
            Answer::Refused,
            read_at + setup.timing.refusal,
            record(Event::Refused, refusal.reason, Some(&refusal)),
        ),
    };
    log.write(&written);
    if let Err(why) = respond(&mut stream, &answer, not_before, &setup.timing) {
        closed(why);
    }
}

/// The answer to a version request, and to a request of another version:
/// at once.
fn versions(stream: &mut UnixStream, caller: u32, asked: Option<u8>, setup: &Setup<'_>) {
    let message = match asked {
        Some(version) => format!(
            "a request of version {version}; this program speaks {OLDEST_VERSION} to {VERSION}"
        ),
        None => format!("asked for the versions: {OLDEST_VERSION} to {VERSION}"),
    };
    setup.log.write(&Record {
        peer_uid: Some(caller),
        ..Record::new(Event::Versions, message)
    });
    let answer = Answer::Versions {
        oldest: OLDEST_VERSION,
        newest: VERSION,
    };
    if let Err(why) = respond(stream, &answer, Instant::now(), &setup.timing) {
        setup.log.write(&Record {
            peer_uid: Some(caller),
            ..Record::new(Event::Closed, why)
        });
    }
}

/// The checks before PAM, PAM, and the look-up after it.
fn decide(
    user: &str,
    password: &[u8],
    client_addr: &str,
    setup: &Setup<'_>,
) -> Result<openseat_types::pam_protocol::Account, Refusal> {
    let candidate = before_pam(user, password, setup.config, setup.directory)?;
    // PAM is given the name the database gave, which is the one checked.
    let name = candidate.entry.name.clone();
    match setup
        .pam
        .check(&setup.config.service, &name, password, client_addr)
    {
        PamResult::Success { user } => {
            after_pam(&candidate, user.as_deref(), setup.config, setup.directory)
        }
        PamResult::Failure { step, code } => Err(Refusal {
            reason: step_refusal(step),
            user: Some(name),
            pam: Some(code),
        }),
    }
}

fn step_refusal(step: &'static str) -> &'static str {
    match step {
        "pam_start" => "PAM could not start",
        "pam_set_item" => "PAM did not take the client address",
        "pam_authenticate" => "PAM refused the password",
        "pam_acct_mgmt" => "PAM refused the account",
        _ => "PAM failed",
    }
}
