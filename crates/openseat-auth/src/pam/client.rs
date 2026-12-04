//! The Hub's client of `openseat-pam` (§2.5): one request per connection
//! over the program's socket, never more connections at once than the
//! socket admits, a queue in front with a deadline, and places kept for
//! people the Hub already knows.

use openseat_types::pam_protocol::{
    self, Account, Answer, ProtocolError, Request, decode_answer, encode_request, limits,
};
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use zeroize::Zeroizing;

/// Places kept for requests from a browser known to the account and for
/// typing the password again for the `admin` scope (C13).
pub const RESERVED_PLACES: usize = 4;
/// How long a request waits in the Hub's queue for a place.
pub const QUEUE_WAIT: Duration = Duration::from_secs(10);
/// How long the Hub waits for an answer once it has a place. The program
/// answers a refusal after a fixed few seconds and kills itself 20
/// seconds after the request; this is above both, whatever the fixed time
/// of a refusal becomes.
pub const ANSWER_WAIT: Duration = Duration::from_secs(25);

/// Which places a request may take.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Priority {
    /// Any place but the reserved ones.
    Ordinary,
    /// Any place: a browser known to the account, or the `admin` scope.
    Known,
}

/// Why the program gave no account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    /// The program refused. It never says why.
    Refused,
    /// No place became free in time.
    Busy,
    /// The program speaks other versions of the protocol.
    Versions { oldest: u8, newest: u8 },
    /// No usable answer: no socket, a closed connection, no answer in
    /// time, or bytes that are no answer. The text says which, and never
    /// holds the password.
    Unavailable(String),
}

/// The client of one socket.
pub struct Client {
    socket: PathBuf,
    /// Every place at the program.
    all: Arc<Semaphore>,
    /// The places an ordinary request may take.
    ordinary: Arc<Semaphore>,
    queue_wait: Duration,
    answer_wait: Duration,
}

/// The places a request holds until its answer is read.
struct Place {
    _ordinary: Option<OwnedSemaphorePermit>,
    _any: OwnedSemaphorePermit,
}

impl Client {
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        Self::with_times(socket, QUEUE_WAIT, ANSWER_WAIT)
    }

    /// With other waits, for tests.
    pub fn with_times(
        socket: impl Into<PathBuf>,
        queue_wait: Duration,
        answer_wait: Duration,
    ) -> Self {
        Self {
            socket: socket.into(),
            all: Arc::new(Semaphore::new(limits::MAX_CONNECTIONS)),
            ordinary: Arc::new(Semaphore::new(limits::MAX_CONNECTIONS - RESERVED_PLACES)),
            queue_wait,
            answer_wait,
        }
    }

    /// Waits, first come first served, for a place. `None` after the
    /// queue's deadline.
    async fn place(&self, priority: Priority) -> Option<Place> {
        let take = async {
            let ordinary = match priority {
                Priority::Ordinary => Some(Arc::clone(&self.ordinary).acquire_owned().await.ok()?),
                Priority::Known => None,
            };
            let any = Arc::clone(&self.all).acquire_owned().await.ok()?;
            Some(Place {
                _ordinary: ordinary,
                _any: any,
            })
        };
        tokio::time::timeout(self.queue_wait, take)
            .await
            .ok()
            .flatten()
    }

    /// Asks whether `password` is the password of the host account `user`.
    /// Returns the account as the host's account database names it, and
    /// how long the request waited for a place.
    pub async fn authenticate(
        &self,
        user: &str,
        password: &str,
        client_addr: IpAddr,
        priority: Priority,
    ) -> (Result<Account, Failure>, Duration) {
        let started = Instant::now();
        let Some(_place) = self.place(priority).await else {
            return (Err(Failure::Busy), started.elapsed());
        };
        let waited = started.elapsed();
        // The request is written once, into a buffer that is wiped when
        // it is dropped.
        let mut request = Zeroizing::new(Vec::with_capacity(limits::MAX_REQUEST));
        let addr = client_addr.to_string();
        let encoded = encode_request(
            &Request::Authenticate {
                user,
                password: password.as_bytes(),
                client_addr: &addr,
            },
            &mut request,
        );
        if encoded.is_err() {
            // Only a name or password beyond the limits gets here; the
            // caller refuses those before.
            return (Err(Failure::Refused), waited);
        }
        let answer = self.exchange(&request).await;
        let result = match answer {
            Ok(Answer::Accepted(account)) => Ok(account),
            Ok(Answer::Refused) => Err(Failure::Refused),
            Ok(Answer::Versions { oldest, newest }) => Err(Failure::Versions { oldest, newest }),
            Err(why) => Err(Failure::Unavailable(why)),
        };
        (result, waited)
    }

    /// The versions the program speaks, for `openseat-hub check`. It takes
    /// a reserved place: a check is not a sign-in.
    pub async fn version(&self) -> Result<(u8, u8), Failure> {
        let Some(_place) = self.place(Priority::Known).await else {
            return Err(Failure::Busy);
        };
        let mut request = Vec::new();
        encode_request(&Request::Version, &mut request)
            .map_err(|e| Failure::Unavailable(e.to_string()))?;
        match self.exchange(&request).await {
            Ok(Answer::Versions { oldest, newest }) => Ok((oldest, newest)),
            Ok(_) => Err(Failure::Unavailable(
                "it answered a question of its versions with something else".to_owned(),
            )),
            Err(why) => Err(Failure::Unavailable(why)),
        }
    }

    /// One connection: the request, then the answer. Every failure is
    /// "unavailable", a connection closed or reset by the program too: a
    /// refusal is only ever an answer of status 1.
    async fn exchange(&self, request: &[u8]) -> Result<Answer, String> {
        let deadline = self.answer_wait;
        let socket = self.socket.display().to_string();
        let talk = async {
            let mut stream = UnixStream::connect(&self.socket)
                .await
                .map_err(|e| format!("its socket {socket} cannot be reached ({})", e.kind()))?;
            stream
                .write_all(request)
                .await
                .map_err(|e| format!("the request could not be sent ({})", e.kind()))?;
            let mut answer = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let read = stream
                    .read(&mut chunk)
                    .await
                    .map_err(|e| format!("the connection failed ({})", e.kind()))?;
                if read == 0 {
                    return Err(if answer.is_empty() {
                        "it closed the connection without an answer; its journal says why"
                            .to_owned()
                    } else {
                        "it closed the connection in the middle of an answer".to_owned()
                    });
                }
                answer.extend_from_slice(&chunk[..read]);
                match decode_answer(&answer) {
                    Ok(answer) => return Ok(answer),
                    Err(ProtocolError::Incomplete) => {}
                    Err(e) => return Err(format!("its answer is not valid ({e})")),
                }
            }
        };
        match tokio::time::timeout(deadline, talk).await {
            Ok(result) => result,
            Err(_) => Err(format!(
                "it gave no answer within {} seconds",
                deadline.as_secs()
            )),
        }
    }
}

/// What the Hub says when the program speaks other versions.
pub fn versions_differ(oldest: u8, newest: u8) -> String {
    let theirs = if oldest == newest {
        format!("version {newest}")
    } else {
        format!("versions {oldest} to {newest}")
    };
    format!(
        "openseat-pam speaks {theirs} of its protocol and the Hub speaks version {}: the two \
         programs' versions differ. Install the same release of both",
        pam_protocol::VERSION
    )
}
