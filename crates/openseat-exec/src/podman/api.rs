//! The client of the container runtime's API (C72): libpod's HTTP API,
//! under the fixed prefix [`PREFIX`], over the runtime's Unix socket.
//!
//! *   Sixteen calls, listed in [`CALLS`], and no other: no pull, build,
//!     exec, attach, logs, archive, volume, network, secret or system
//!     call. Every request's path is made from its entry of `CALLS`; each
//!     argument that goes into a path is percent-encoded as one segment,
//!     so no argument can reach another path.
//! *   HTTP/1.1 over a fresh connection per call, from the [`Connector`].
//!     The real connector, [`socket_connector`], opens the socket without
//!     following a link and checks its owner and its listener
//!     ([`crate::connect`], C74).
//! *   Every call has a time limit: `api_timeout`, the create call
//!     [`CREATE_TIMEOUT`], a stop its grace plus `api_timeout`, a wait
//!     the limit its caller gives. The limit covers connecting, sending
//!     and reading the whole answer.
//! *   An answer's body is read up to [`MAX_BODY`] ([`MAX_LIST_BODY`] for
//!     `list`) and no further: a longer one is refused, and so is one that
//!     says it is longer.
//! *   Each call accepts the statuses libpod 4.9 documents for it. A
//!     documented refusal is [`ApiError::Status`] with libpod's message;
//!     any other status is [`ApiError::Decode`]. An answer that is not
//!     what libpod sends (not HTTP, not JSON, a body cut short, a wrong
//!     type where the Hub relies on the value, another container than the
//!     one asked for) is [`ApiError::Decode`], never a panic.
//!     [`ApiError::Unavailable`] is a socket that cannot be connected to,
//!     or a connection that is closed or reset before the answer's head is
//!     whole: what a service that stops or restarts does to a call.
//! *   A create answered with any warning is refused, and so is one whose
//!     answer is not what libpod sends (no container named, a body cut
//!     short or too long, an undocumented status): the container of the
//!     plan's name is deleted and the call fails with
//!     [`ApiError::Warning`] or [`ApiError::Decode`]. Where it cannot be
//!     deleted, or where the runtime may still be making it (no whole
//!     answer in time, the connection lost after the request was sent),
//!     the call fails with [`ApiError::LeftOver`], which names it. After
//!     any other failure of `create` no container of that name was made
//!     by this call. So: after `LeftOver` the caller looks the name up
//!     (`inspect`) and deletes what it finds before it makes that name
//!     again; after any other error it need not.
//! *   Every error names the call. None holds a whole answer: at most a
//!     cut, escaped part of libpod's own message, and nothing the Hub
//!     sent.
//!
//! The answers are parsed leniently where the runtime may add fields, and
//! strictly where the Hub's safety depends on a value: ids must be ids, and
//! what liveness and the runtime's checks read is optional rather than
//! given a default, so that a missing value is never taken for a safe one.

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
pub use hyper::Method;
use hyper::Request;
use hyper::body::Bytes;
use hyper::header::{CONTENT_LENGTH, CONTENT_TYPE, HOST, HeaderMap};
use hyper_util::rt::TokioIo;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};
use tokio::net::UnixStream;

use crate::backend::BoxFuture;
use crate::connect::Owner;
use crate::podman::spec::{self, ContainerPlan};

/// The prefix of every path: libpod's API as of 4.0.0, which 4.9 serves.
pub const PREFIX: &str = "/v4.0.0/libpod";

/// The largest answer read. A longer one is refused without being read.
pub const MAX_BODY: usize = 4 << 20;

/// The largest answer of `list`, which holds every container of the Hub's:
/// [`spec::MAX_LISTED_CONTAINERS`] of at most [`spec::MAX_LISTED_BYTES`]
/// each (the arithmetic is in [`spec`]).
pub const MAX_LIST_BODY: usize = 32 << 20;

/// The longest grace a stop is sent with; a longer one is cut to it.
pub const MAX_STOP_GRACE: Duration = spec::MAX_STOP_TIMEOUT;

/// The characters refused in a label filter's key and value: Podman's
/// label filter splits at the first `=`, and some versions of its
/// filtering code match a value with `*`, `?` and `[…]` as a pattern
/// (`\` escapes in a pattern).
pub const LABEL_FILTER_SPECIAL: [char; 6] = ['=', '*', '?', '[', ']', '\\'];

/// The time limit of the create call.
pub const CREATE_TIMEOUT: Duration = Duration::from_secs(30);

/// How Podman 4.9's warning starts when the kernel does not account swap
/// in control groups (cgroup v2: no `memory.swap.max` in the runtime
/// service's own group; cgroup v1: no swap limit file). Podman then drops
/// the swap limit, so a container's memory limit no longer keeps it from
/// using swap. The body cannot avoid the warning: without a swap limit
/// Podman sets one of twice the memory, and warns the same.
///
/// The Hub refuses such a create like any other warning (C112(2)): the
/// limit content runs under would not be the one the Hub set. The message
/// says what to change ([`warning_advice`]). On cgroup v2 this is the only
/// warning Podman 4.9 gives a body of the Hub's; a missing `pids` or
/// `memory` controller makes the start fail instead.
pub const SWAP_WARNING: &str = "Your kernel does not support swap limit capabilities";

/// What the operator changes for a warning the Hub knows.
pub fn warning_advice(warning: &str) -> Option<&'static str> {
    warning.starts_with(SWAP_WARNING).then_some(
        "The kernel does not account swap in control groups, so a container's memory \
         limit cannot keep it from using swap, and the Hub makes no container. Turn swap \
         accounting on: it is off when the kernel is started with `swapaccount=0` or built \
         without it (the file `memory.swap.max` is then missing from the runtime's control \
         group). Then try again.",
    )
}

/// Makes one connection to the runtime's socket.
pub type Connector = Arc<dyn Fn() -> BoxFuture<'static, io::Result<UnixStream>> + Send + Sync>;

/// The connector of the runtime's socket `name` in `dir`: opened without
/// following a link, a socket owned by `owner` and listened on by it
/// ([`crate::connect::connect`], C74).
pub fn socket_connector(dir: PathBuf, name: String, owner: Owner) -> Connector {
    Arc::new(move || {
        let (dir, name) = (dir.clone(), name.clone());
        Box::pin(async move { crate::connect::connect(&dir, &name, owner).await })
    })
}

/// Every path the client knows, with its method, in the order of
/// [`Call::ALL`]. `{…}` is one path segment given by the caller.
pub const CALLS: [(Method, &str); 16] = [
    (Method::GET, "/_ping"),
    (Method::GET, "/info"),
    (Method::GET, "/version"),
    (Method::GET, "/images/{name}/json"),
    (Method::GET, "/images/json"),
    (Method::POST, "/images/{id}/tag"),
    (Method::POST, "/images/{id}/untag"),
    (Method::POST, "/containers/create"),
    (Method::POST, "/containers/{id}/init"),
    (Method::POST, "/containers/{id}/start"),
    (Method::POST, "/containers/{id}/stop"),
    (Method::POST, "/containers/{id}/kill"),
    (Method::POST, "/containers/{id}/wait"),
    (Method::GET, "/containers/{id}/json"),
    (Method::GET, "/containers/json"),
    (Method::DELETE, "/containers/{id}"),
];

/// One of the sixteen calls.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Call {
    Ping,
    Info,
    Version,
    ImageInspect,
    Images,
    Tag,
    Untag,
    Create,
    Init,
    Start,
    Stop,
    Kill,
    Wait,
    Inspect,
    List,
    Delete,
}

impl Call {
    /// Every call, in the order of [`CALLS`].
    pub const ALL: [Call; 16] = [
        Call::Ping,
        Call::Info,
        Call::Version,
        Call::ImageInspect,
        Call::Images,
        Call::Tag,
        Call::Untag,
        Call::Create,
        Call::Init,
        Call::Start,
        Call::Stop,
        Call::Kill,
        Call::Wait,
        Call::Inspect,
        Call::List,
        Call::Delete,
    ];

    fn index(self) -> usize {
        self as usize
    }

    /// The call's method.
    pub fn method(self) -> Method {
        CALLS[self.index()].0.clone()
    }

    /// The call's path under [`PREFIX`], with its `{…}` segments.
    pub fn path(self) -> &'static str {
        CALLS[self.index()].1
    }

    /// The statuses that are success, as libpod 4.9 documents them. `304`
    /// is an init of a container already initialised, a start of a running
    /// container or a stop of a stopped one.
    pub fn success(self) -> &'static [u16] {
        match self {
            Call::Ping | Call::Info | Call::Version | Call::Images => &[200],
            Call::ImageInspect | Call::Inspect | Call::List | Call::Wait => &[200],
            Call::Tag | Call::Untag | Call::Create => &[201],
            Call::Init | Call::Start | Call::Stop => &[204, 304],
            Call::Kill => &[204],
            // 4.x answers 200 with a report per container; 204 earlier.
            Call::Delete => &[200, 204],
        }
    }

    /// The refusals libpod 4.9 documents for the call: [`ApiError::Status`].
    pub fn refusals(self) -> &'static [u16] {
        match self {
            Call::Ping | Call::Info | Call::Version | Call::Images => &[500],
            Call::ImageInspect | Call::Inspect => &[404, 500],
            Call::List => &[400, 500],
            Call::Wait => &[400, 404, 500],
            Call::Tag | Call::Untag | Call::Create | Call::Delete => &[400, 404, 409, 500],
            Call::Init | Call::Start | Call::Stop => &[404, 500],
            Call::Kill => &[404, 409, 500],
        }
    }
}

impl fmt::Display for Call {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "`{} {}`", self.method(), self.path())
    }
}

/// What a call failed with. Every message names the call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApiError {
    /// The socket could not be connected to, or the connection was closed
    /// or reset before the answer's head was whole.
    Unavailable(String),
    /// The runtime refused with a status libpod documents for the call;
    /// `message` names the call and holds libpod's message, cut.
    Status { code: u16, message: String },
    /// The answer is not what libpod sends: not HTTP, an undocumented
    /// status, not JSON, a body cut short, too long, a value of the wrong
    /// kind, or another container than the one asked for.
    Decode(String),
    /// The runtime made the container but warned. The container was
    /// deleted; the warning is in the message, cut and escaped, with what
    /// the operator changes when the warning is one the Hub knows.
    Warning(String),
    /// A create after which a container named `name` may exist: the
    /// runtime made one the client refused (a warning, an answer that is
    /// not libpod's) and deleting it failed, or the runtime may still be
    /// making it (no whole answer in time, the connection lost after the
    /// request was sent). It may lack the limits the plan asked for. The
    /// caller looks the name up and deletes it before it creates that name
    /// again.
    LeftOver { name: String, message: String },
    /// An image the Hub must not use (C93, C113(4)): a label under
    /// `openseat.`, or labels that together exceed
    /// [`spec::MAX_IMAGE_LABEL_BYTES`]. [`check_image`] gives it; the piece
    /// that admits images reports it as `backend.image_unusable`.
    ImageUnusable(String),
    /// No whole answer within the call's time limit.
    Timeout { call: Call, after: Duration },
    /// The client refused to send the call: an argument it cannot place,
    /// or a container plan that is refused ([`spec::check`]).
    Argument(String),
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ApiError::Unavailable(text)
            | ApiError::Decode(text)
            | ApiError::Warning(text)
            | ApiError::ImageUnusable(text)
            | ApiError::LeftOver { message: text, .. }
            | ApiError::Argument(text) => f.write_str(text),
            ApiError::Status { code, message } => write!(f, "{message} (status {code})"),
            ApiError::Timeout { call, after } => write!(
                f,
                "{call}: the container runtime gave no answer within {} ms",
                after.as_millis()
            ),
        }
    }
}

impl std::error::Error for ApiError {}

/// The words of an [`ApiError::Unavailable`] for a socket that could not be
/// connected to: nothing was sent.
const NOT_CONNECTED: &str = "cannot connect to the container runtime's socket";

/// The longest part of libpod's message kept in an error.
const MAX_MESSAGE: usize = 300;

/// Cuts and escapes a text for a message.
fn cut(text: &str, max: usize) -> String {
    let mut out: String = text.chars().take(max).collect::<String>();
    if out.len() < text.len() {
        out.push_str("...");
    }
    out.escape_debug().to_string()
}

/// libpod's message from an error answer, if it has one.
fn libpod_message(body: &[u8]) -> String {
    #[derive(Deserialize)]
    struct Answer {
        message: Option<String>,
        cause: Option<String>,
    }
    match serde_json::from_slice::<Answer>(body) {
        Ok(Answer {
            message: Some(m), ..
        }) if !m.is_empty() => cut(&m, MAX_MESSAGE),
        Ok(Answer { cause: Some(c), .. }) if !c.is_empty() => cut(&c, MAX_MESSAGE),
        _ => "no message".into(),
    }
}

/// Percent-encodes everything but the unreserved characters, so that the
/// value is one path segment or one query value whatever it holds.
fn encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The longest argument placed in a path or a query.
const MAX_ARGUMENT: usize = 1024;

fn check_argument(call: Call, what: &str, value: &str) -> Result<(), ApiError> {
    let bad = if value.is_empty() {
        Some("is empty")
    } else if value == "." || value == ".." {
        Some("is `.` or `..`")
    } else if value.len() > MAX_ARGUMENT {
        Some("is too long")
    } else if value.chars().any(char::is_control) {
        Some("holds a control character")
    } else {
        None
    };
    match bad {
        Some(why) => Err(ApiError::Argument(format!(
            "{call}: the {what} `{}` {why}; nothing was sent",
            cut(value, 80)
        ))),
        None => Ok(()),
    }
}

/// The request target of `call`: the prefix, its path with each `{…}`
/// replaced by one encoded segment, and the query.
fn target(call: Call, segments: &[&str], query: &[(&str, &str)]) -> Result<String, ApiError> {
    let mut out = String::from(PREFIX);
    let mut rest = call.path();
    let mut given = segments.iter();
    while let Some(open) = rest.find('{') {
        let close = rest[open..]
            .find('}')
            .map(|c| open + c)
            .unwrap_or(rest.len());
        let what = &rest[open + 1..close];
        let Some(value) = given.next() else {
            return Err(ApiError::Argument(format!("{call}: the {what} is missing")));
        };
        check_argument(call, what, value)?;
        out.push_str(&rest[..open]);
        out.push_str(&encode(value));
        rest = &rest[(close + 1).min(rest.len())..];
    }
    out.push_str(rest);
    if given.next().is_some() {
        return Err(ApiError::Argument(format!("{call}: too many arguments")));
    }
    for (i, (key, value)) in query.iter().enumerate() {
        check_argument(call, key, value)?;
        out.push(if i == 0 { '?' } else { '&' });
        out.push_str(key);
        out.push('=');
        out.push_str(&encode(value));
    }
    Ok(out)
}

/// Aborts the connection's task when the call ends, however it ends.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// An answer: its status, headers and whole body.
struct Answer {
    status: u16,
    headers: HeaderMap,
    body: Bytes,
}

/// The client. Cheap to clone; holds no connection between calls.
#[derive(Clone)]
pub struct Client {
    connect: Connector,
    timeout: Duration,
    /// The most any one call may take, whatever its own limit: a caller's
    /// whole limit, what is left of it ([`Client::capped`]).
    cap: Option<Duration>,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl Client {
    /// A client that connects with `connect` for every call, and gives
    /// each call `timeout` (`api_timeout`) unless its own limit differs.
    pub fn new(connect: Connector, timeout: Duration) -> Client {
        Client {
            connect,
            timeout,
            cap: None,
        }
    }

    /// This client with every call's limit at most `most` (A1 of the
    /// review of 4.3-M: maintenance gives each call what is left of its
    /// whole limit). `stop` and `wait` keep theirs, which their callers
    /// give.
    pub fn capped(&self, most: Duration) -> Client {
        Client {
            cap: Some(self.cap.map_or(most, |cap| cap.min(most))),
            ..self.clone()
        }
    }

    /// The time limit of `call`, but `stop` (its grace plus this) and
    /// `wait` (its caller's).
    pub fn time_limit(&self, call: Call) -> Duration {
        let own = match call {
            Call::Create => CREATE_TIMEOUT,
            _ => self.timeout,
        };
        self.cap.map_or(own, |cap| own.min(cap))
    }

    async fn exchange(
        &self,
        call: Call,
        target: String,
        body: Option<Vec<u8>>,
        limit: Duration,
    ) -> Result<Answer, ApiError> {
        let max = if call == Call::List {
            MAX_LIST_BODY
        } else {
            MAX_BODY
        };
        match tokio::time::timeout(limit, self.exchange_unlimited(call, target, body, max)).await {
            Ok(answer) => answer,
            Err(_) => Err(ApiError::Timeout { call, after: limit }),
        }
    }

    async fn exchange_unlimited(
        &self,
        call: Call,
        target: String,
        body: Option<Vec<u8>>,
        max: usize,
    ) -> Result<Answer, ApiError> {
        let stream = (self.connect)()
            .await
            .map_err(|e| ApiError::Unavailable(format!("{call}: {NOT_CONNECTED}: {e}")))?;
        // Connected. Until the answer's head is whole, a closed or reset
        // connection is the service going away (a socket-activated service
        // that ends after its idle time, a restart): `Unavailable`. What
        // was read and is not HTTP is the answer's: `Decode`.
        let broken = |e: hyper::Error| {
            if e.is_parse() || e.is_parse_status() || e.is_parse_too_large() {
                ApiError::Decode(format!(
                    "{call}: the answer is not HTTP; it is not what libpod 4.9 sends"
                ))
            } else {
                ApiError::Unavailable(format!(
                    "{call}: the container runtime closed the connection before it answered \
                     (it may be stopping or restarting)"
                ))
            }
        };
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .map_err(broken)?;
        let _driver = AbortOnDrop(tokio::spawn(async move {
            let _ = connection.await;
        }));
        let mut request = Request::builder()
            .method(call.method())
            .uri(&target)
            .header(HOST, "d");
        if body.is_some() {
            request = request.header(CONTENT_TYPE, "application/json");
        }
        let request = request
            .body(Full::new(Bytes::from(body.unwrap_or_default())))
            .map_err(|e| ApiError::Argument(format!("{call}: the request cannot be made: {e}")))?;
        let response = sender.send_request(request).await.map_err(broken)?;
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let too_long = || {
            ApiError::Decode(format!(
                "{call}: the answer is longer than {} MiB and was not read",
                max >> 20
            ))
        };
        if let Some(length) = headers.get(CONTENT_LENGTH) {
            match length.to_str().ok().and_then(|l| l.parse::<u64>().ok()) {
                Some(length) if length > max as u64 => return Err(too_long()),
                Some(_) => {}
                None => {
                    return Err(ApiError::Decode(format!(
                        "{call}: the answer's length is not a number"
                    )));
                }
            }
        }
        let body = Limited::new(response.into_body(), max)
            .collect()
            .await
            .map_err(|e| {
                if e.downcast_ref::<LengthLimitError>().is_some() {
                    too_long()
                } else {
                    ApiError::Decode(format!("{call}: the answer was cut short or malformed"))
                }
            })?
            .to_bytes();
        Ok(Answer {
            status,
            headers,
            body,
        })
    }

    /// Sends `call` and accepts only its success statuses.
    async fn send(
        &self,
        call: Call,
        target: String,
        body: Option<Vec<u8>>,
        limit: Duration,
        refused: impl FnOnce(u16, String) -> String,
    ) -> Result<Answer, ApiError> {
        let answer = self.exchange(call, target, body, limit).await?;
        if call.success().contains(&answer.status) {
            Ok(answer)
        } else if call.refusals().contains(&answer.status) {
            let message = libpod_message(&answer.body);
            Err(ApiError::Status {
                code: answer.status,
                message: refused(answer.status, message),
            })
        } else {
            Err(ApiError::Decode(format!(
                "{call}: the runtime answered with status {}, which libpod does not give for \
                 this call",
                answer.status
            )))
        }
    }

    /// `send` with the plain message of a refusal.
    async fn plain(
        &self,
        call: Call,
        target: String,
        body: Option<Vec<u8>>,
        limit: Duration,
    ) -> Result<Answer, ApiError> {
        self.send(call, target, body, limit, |_, message| {
            format!("{call}: the container runtime refused: {message}")
        })
        .await
    }

    /// `GET /_ping`: the answer `OK` and libpod's API version.
    pub async fn ping(&self) -> Result<Ping, ApiError> {
        let call = Call::Ping;
        let answer = self
            .plain(call, target(call, &[], &[])?, None, self.time_limit(call))
            .await?;
        if answer.body.trim_ascii() != b"OK" {
            return Err(ApiError::Decode(format!("{call}: the answer is not `OK`")));
        }
        let header = |name: &str| {
            answer
                .headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        };
        Ok(Ping {
            libpod_api_version: header("Libpod-API-Version"),
            api_version: header("API-Version"),
        })
    }

    /// `GET /info`.
    pub async fn info(&self) -> Result<Info, ApiError> {
        let call = Call::Info;
        let answer = self
            .plain(call, target(call, &[], &[])?, None, self.time_limit(call))
            .await?;
        decode(call, &answer.body)
    }

    /// `GET /version`.
    pub async fn version(&self) -> Result<Version, ApiError> {
        let call = Call::Version;
        let answer = self
            .plain(call, target(call, &[], &[])?, None, self.time_limit(call))
            .await?;
        decode(call, &answer.body)
    }

    /// `GET /images/{name}/json`: an image by reference or id. Its `Id`
    /// must be an image id.
    pub async fn image_inspect(&self, name: &str) -> Result<ImageInspect, ApiError> {
        let call = Call::ImageInspect;
        let answer = self
            .send(
                call,
                target(call, &[name], &[])?,
                None,
                self.time_limit(call),
                |status, message| match status {
                    404 => format!(
                        "{call}: the image `{}` is not in the container runtime's storage: \
                         {message}",
                        cut(name, 200)
                    ),
                    _ => format!("{call}: the container runtime refused: {message}"),
                },
            )
            .await?;
        let mut image: ImageInspect = decode(call, &answer.body)?;
        image.id = image_id(call, &image.id)?;
        Ok(image)
    }

    /// `GET /images/json`: every image. Each `Id` must be an image id.
    pub async fn images(&self) -> Result<Vec<ImageSummary>, ApiError> {
        let call = Call::Images;
        let answer = self
            .plain(call, target(call, &[], &[])?, None, self.time_limit(call))
            .await?;
        let mut images: Nullable<Vec<ImageSummary>> = decode(call, &answer.body)?;
        for image in &mut images.0 {
            image.id = image_id(call, &image.id)?;
        }
        Ok(images.0)
    }

    /// `POST /images/{id}/tag?repo=&tag=`.
    pub async fn tag(&self, image: &str, repo: &str, tag: &str) -> Result<(), ApiError> {
        let call = Call::Tag;
        let target = target(call, &[image], &[("repo", repo), ("tag", tag)])?;
        self.plain(call, target, None, self.time_limit(call))
            .await?;
        Ok(())
    }

    /// `POST /images/{id}/untag?repo=&tag=`.
    pub async fn untag(&self, image: &str, repo: &str, tag: &str) -> Result<(), ApiError> {
        let call = Call::Untag;
        let target = target(call, &[image], &[("repo", repo), ("tag", tag)])?;
        self.plain(call, target, None, self.time_limit(call))
            .await?;
        Ok(())
    }

    /// `POST /containers/create` with the body of `plan`
    /// ([`spec::create_body`]): the only body the client sends. A refusal
    /// names the image.
    ///
    /// Once the runtime has answered that it made a container, every
    /// failure deletes it:
    ///
    /// *   an answer with any warning: [`ApiError::Warning`] once the
    ///     container is deleted (by its id); `Created::warnings` is
    ///     therefore always empty. The warning that swap cannot be limited
    ///     ([`SWAP_WARNING`]) says what the operator changes.
    /// *   an answer that names no container (not JSON, no id, an id that
    ///     is not one): [`ApiError::Decode`] once the container is deleted
    ///     by the plan's name.
    /// *   If that delete fails, [`ApiError::LeftOver`] with the plan's
    ///     name: the container may still exist. A delete answered 404
    ///     means it does not.
    ///
    /// Where the answer is not libpod's (an undocumented status, a body
    /// cut short or too long, not HTTP), the runtime may have made the
    /// container: it is deleted by the plan's name as above, which also
    /// deletes an older container of that name (the Hub's own: the name is
    /// the plan's). Where the runtime may still be making it (no whole
    /// answer within [`CREATE_TIMEOUT`], the connection closed after the
    /// request was sent), deleting it now could come before it is made:
    /// [`ApiError::LeftOver`] at once. A documented refusal
    /// ([`ApiError::Status`]) made nothing, and is never followed by a
    /// delete: a 409 names another container of that name.
    pub async fn create(&self, plan: &ContainerPlan) -> Result<Created, ApiError> {
        let call = Call::Create;
        let body = spec::create_body(plan)
            .map_err(|e| ApiError::Argument(format!("{call}: {e}; nothing was sent")))?;
        let bytes = serde_json::to_vec(&body)
            .map_err(|e| ApiError::Argument(format!("{call}: the body cannot be written: {e}")))?;
        let image = plan.image_id.as_str();
        let name = plan.name.as_str();
        let sent = self
            .send(
                call,
                target(call, &[], &[])?,
                Some(bytes),
                self.time_limit(call),
                |status, message| match status {
                    404 => format!(
                        "{call}: the image `{image}` is not in the container runtime's storage: \
                         {message}"
                    ),
                    _ => format!(
                        "{call}: the container runtime refused a container of the image \
                         `{image}`: {message}"
                    ),
                },
            )
            .await;
        let answer = match sent {
            Ok(answer) => answer,
            Err(e @ (ApiError::Argument(_) | ApiError::Status { .. })) => return Err(e),
            Err(ApiError::Unavailable(m)) if m.contains(NOT_CONNECTED) => {
                return Err(ApiError::Unavailable(m));
            }
            Err(e @ (ApiError::Timeout { .. } | ApiError::Unavailable(_))) => {
                return Err(ApiError::LeftOver {
                    name: name.to_owned(),
                    message: format!(
                        "{e}; the request was sent, so the runtime may have made or may still \
                         make the container `{name}`; look it up and delete it before it is \
                         made again"
                    ),
                });
            }
            Err(e) => return Err(self.made_and_refused(name, e).await),
        };
        let created: Created = match decode::<Created>(call, &answer.body)
            .and_then(|c| container_id(call, &c.id).map(|id| Created { id, ..c }))
        {
            Ok(created) => created,
            // Made, but which one is not known: deleted by its name.
            Err(e) => return Err(self.made_and_refused(name, e).await),
        };
        if !created.warnings.is_empty() {
            let warning = created
                .warnings
                .iter()
                .map(|w| cut(w, MAX_MESSAGE))
                .collect::<Vec<_>>()
                .join("; ");
            let advice = created
                .warnings
                .iter()
                .find_map(|w| warning_advice(w))
                .map(|a| format!(" {a}"))
                .unwrap_or_default();
            let made = format!(
                "{call}: the container runtime made the container `{}` (`{name}`) of the image \
                 `{image}` but warned: {warning}; a warning is a refusal",
                created.id
            );
            return Err(match self.remove_made(&created.id).await {
                Ok(()) => ApiError::Warning(format!("{made}, and it was deleted.{advice}")),
                Err(d) => ApiError::LeftOver {
                    name: name.to_owned(),
                    message: format!(
                        "{made}, and deleting it failed ({d}): it may still exist, without the \
                         limits it was refused for; delete it before it is made again.{advice}"
                    ),
                },
            });
        }
        Ok(created)
    }

    /// After an answer to create that is not libpod's (`e`): deletes the
    /// container of the plan's name, which the runtime may have made.
    /// `Decode` when it is gone, `LeftOver` when it may still exist.
    async fn made_and_refused(&self, name: &str, e: ApiError) -> ApiError {
        match self.remove_made(name).await {
            Ok(()) => ApiError::Decode(format!(
                "{e}; the container `{name}`, if the runtime made it, was deleted"
            )),
            Err(d) => ApiError::LeftOver {
                name: name.to_owned(),
                message: format!(
                    "{e}; the container `{name}` the runtime may have made could not be deleted \
                     ({d}) and may still exist; delete it before it is made again"
                ),
            },
        }
    }

    /// Deletes a container create just made; one that is not there (404)
    /// is gone too.
    async fn remove_made(&self, id: &str) -> Result<(), ApiError> {
        match self.delete(id).await {
            Ok(()) | Err(ApiError::Status { code: 404, .. }) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// `POST /containers/{id}/init`: the container is prepared to run (its
    /// monitor and first process made, its environment and Podman's own
    /// annotations completed: state `initialized`) but not started. Already
    /// initialised is success. Its answers and errors are those of
    /// [`Client::start`]: a refusal is [`ApiError::Status`]; after any
    /// other failure the caller treats the container as one that may have
    /// been started, as after a start.
    pub async fn init(&self, id: &str) -> Result<(), ApiError> {
        let call = Call::Init;
        self.plain(call, target(call, &[id], &[])?, None, self.time_limit(call))
            .await?;
        Ok(())
    }

    /// `POST /containers/{id}/start`. Already running is success.
    pub async fn start(&self, id: &str) -> Result<(), ApiError> {
        let call = Call::Start;
        self.plain(call, target(call, &[id], &[])?, None, self.time_limit(call))
            .await?;
        Ok(())
    }

    /// `POST /containers/{id}/stop?timeout=N`: signal 15, then a kill
    /// after `grace` (whole seconds, rounded up; at most [`MAX_STOP_GRACE`],
    /// a longer grace is cut to it). Its limit is the grace plus
    /// `api_timeout`. Already stopped is success.
    pub async fn stop(&self, id: &str, grace: Duration) -> Result<(), ApiError> {
        let call = Call::Stop;
        let grace = grace.min(MAX_STOP_GRACE);
        let seconds = grace.as_secs() + u64::from(grace.subsec_nanos() > 0);
        let seconds_text = seconds.to_string();
        let target = target(call, &[id], &[("timeout", &seconds_text)])?;
        let limit = Duration::from_secs(seconds).saturating_add(self.timeout);
        self.plain(call, target, None, limit).await?;
        Ok(())
    }

    /// `POST /containers/{id}/kill?signal=S`, `signal` 1 to 64.
    pub async fn kill(&self, id: &str, signal: i32) -> Result<(), ApiError> {
        let call = Call::Kill;
        if !(1..=64).contains(&signal) {
            return Err(ApiError::Argument(format!(
                "{call}: {signal} is not a signal; nothing was sent"
            )));
        }
        let signal = signal.to_string();
        let target = target(call, &[id], &[("signal", &signal)])?;
        self.plain(call, target, None, self.time_limit(call))
            .await?;
        Ok(())
    }

    /// `POST /containers/{id}/wait?condition=exited`: the exit code, for
    /// maintenance and probe containers, within `limit`. An answer outside
    /// 0 to 255 (libpod's `-1` when it could not tell) is not an exit code:
    /// [`ApiError::Decode`].
    pub async fn wait(&self, id: &str, limit: Duration) -> Result<i32, ApiError> {
        let call = Call::Wait;
        let target = target(call, &[id], &[("condition", "exited")])?;
        let answer = self.plain(call, target, None, limit).await?;
        // libpod writes the code as text; a JSON number reads the same.
        std::str::from_utf8(&answer.body)
            .ok()
            .and_then(|text| text.trim().parse::<i32>().ok())
            .filter(|code| (0..=255).contains(code))
            .ok_or_else(|| {
                ApiError::Decode(format!(
                    "{call}: the answer is not an exit code from 0 to 255"
                ))
            })
    }

    /// `GET /containers/{id}/json`: the container `id` names, a full id or
    /// a name. An answer about another container (its `Id` is not the full
    /// id asked for, or its `Name` not the name asked for) is
    /// [`ApiError::Decode`]. `ExitCode` is kept only for a container that
    /// has exited ([`ContainerState::exit_code`]).
    pub async fn inspect(&self, id: &str) -> Result<ContainerInspect, ApiError> {
        let call = Call::Inspect;
        let answer = self
            .plain(call, target(call, &[id], &[])?, None, self.time_limit(call))
            .await?;
        let mut container: ContainerInspect = decode(call, &answer.body)?;
        container.id = container_id(call, &container.id)?;
        let asked = if spec::is_image_id(id) {
            container.id == id
        } else {
            container.name.strip_prefix('/').unwrap_or(&container.name) == id
        };
        if !asked {
            return Err(ApiError::Decode(format!(
                "{call}: the answer is about another container than `{}`",
                cut(id, 80)
            )));
        }
        let exited = container.state.running == Some(false)
            && matches!(
                container.state.status.as_deref(),
                Some("exited" | "stopped")
            );
        if !exited {
            container.state.exit_code = None;
        }
        Ok(container)
    }

    /// `GET /containers/json?all=true&filters={"label":["<key>=<value>"]}`:
    /// every container with the label, running or not. The key must be a
    /// label key of the Hub's ([`spec::is_label_key`]); the value must not
    /// be empty (Podman would match any value) and must not hold a
    /// character of [`LABEL_FILTER_SPECIAL`]. Every container of the answer
    /// must carry the label with that value: an answer that lists another
    /// is [`ApiError::Decode`], so that nothing acts on a container the Hub
    /// did not ask for. `ExitCode` is kept only for a container that has
    /// exited.
    pub async fn list(&self, key: &str, value: &str) -> Result<Vec<ContainerSummary>, ApiError> {
        let call = Call::List;
        check_argument(call, "label", key)?;
        check_argument(call, "label value", value)?;
        if !spec::is_label_key(key) {
            return Err(ApiError::Argument(format!(
                "{call}: `{}` is not a label key of the Hub's; nothing was sent",
                cut(key, 80)
            )));
        }
        if value.contains(LABEL_FILTER_SPECIAL) {
            return Err(ApiError::Argument(format!(
                "{call}: the label value `{}` holds one of {}, which Podman's filter treats \
                 specially; nothing was sent",
                cut(value, 80),
                LABEL_FILTER_SPECIAL.iter().collect::<String>()
            )));
        }
        let filters = serde_json::json!({ "label": [format!("{key}={value}")] }).to_string();
        let target = target(call, &[], &[("all", "true"), ("filters", &filters)])?;
        let answer = self
            .plain(call, target, None, self.time_limit(call))
            .await?;
        let mut containers: Nullable<Vec<ContainerSummary>> = decode(call, &answer.body)?;
        for container in &mut containers.0 {
            container.id = container_id(call, &container.id)?;
            if container.labels.get(key).map(String::as_str) != Some(value) {
                return Err(ApiError::Decode(format!(
                    "{call}: the answer lists the container `{}`, which does not carry the \
                     label `{key}={}` asked for",
                    container.id,
                    cut(value, 80)
                )));
            }
            let exited = container.exited == Some(true)
                && matches!(container.state.as_deref(), Some("exited" | "stopped"));
            if !exited {
                container.exit_code = None;
            }
        }
        Ok(containers.0)
    }

    /// `GET /containers/json?all=true`: every container of the runtime
    /// user, running or not, whatever its labels: for the containers of
    /// another installation of the Hub (C134(2)) and for the second look
    /// of a space's removal (C134(3)). `ExitCode` is kept only for a
    /// container that has exited.
    pub async fn list_all(&self) -> Result<Vec<ContainerSummary>, ApiError> {
        let call = Call::List;
        let target = target(call, &[], &[("all", "true")])?;
        let answer = self
            .plain(call, target, None, self.time_limit(call))
            .await?;
        let mut containers: Nullable<Vec<ContainerSummary>> = decode(call, &answer.body)?;
        for container in &mut containers.0 {
            container.id = container_id(call, &container.id)?;
            let exited = container.exited == Some(true)
                && matches!(container.state.as_deref(), Some("exited" | "stopped"));
            if !exited {
                container.exit_code = None;
            }
        }
        Ok(containers.0)
    }

    /// `DELETE /containers/{id}?force=true`, `id` a full id or a name.
    ///
    /// Libpod 4.9 answers 200 with one report per container removed. The
    /// answer must hold exactly one report, with a full container id and
    /// no error: a report whose `Err` is anything but absent or `null` is
    /// a refusal ([`ApiError::Status`]); no report, more than one, or one
    /// without a full id is [`ApiError::Decode`]. For a full id, the
    /// report's id must be that id; a name cannot be compared with the
    /// report, so a caller that holds the id passes the id. 204 without a
    /// report (libpod before 4.0) is success.
    pub async fn delete(&self, id: &str) -> Result<(), ApiError> {
        let call = Call::Delete;
        let target = target(call, &[id], &[("force", "true")])?;
        let answer = self
            .plain(call, target, None, self.time_limit(call))
            .await?;
        if answer.status != 200 {
            return Ok(());
        }
        #[derive(Deserialize)]
        struct Report {
            #[serde(rename = "Id", default)]
            id: Option<String>,
            #[serde(rename = "Err", default)]
            err: Option<serde_json::Value>,
        }
        let reports: Nullable<Vec<Report>> = decode(call, &answer.body)?;
        let [report] = reports.0.as_slice() else {
            return Err(ApiError::Decode(format!(
                "{call}: the answer reports {} containers removed; one was asked for",
                reports.0.len()
            )));
        };
        if !matches!(report.err, None | Some(serde_json::Value::Null)) {
            return Err(ApiError::Status {
                code: answer.status,
                message: format!(
                    "{call}: the container runtime reports that the container was not removed"
                ),
            });
        }
        let removed = container_id(call, report.id.as_deref().unwrap_or_default())?;
        if spec::is_image_id(id) && removed != id {
            return Err(ApiError::Decode(format!(
                "{call}: the answer reports another container than `{id}` removed"
            )));
        }
        Ok(())
    }
}

/// Whether the Hub may use `image` (C93, C113(4)): no label under
/// [`spec::LABEL_PREFIX`], and labels that together take at most
/// [`spec::MAX_IMAGE_LABEL_BYTES`] as [`spec::labels_len`] counts them.
/// Podman copies an image's labels into every container made from it, so
/// the bound is part of what `list` and `inspect` may hold; an image with
/// an `openseat.` label could pass for one of the Hub's containers. Both
/// the image's `Labels` and its configuration's are read; where a key is
/// in both, the value that is longer as Go writes it counts. For the piece that admits images
/// (4.3-G, 4.3-H), which reports [`ApiError::ImageUnusable`] as
/// `backend.image_unusable`. An image whose inspect answer is longer than
/// [`MAX_BODY`] never reaches this: `image_inspect` refuses it.
pub fn check_image(image: &ImageInspect) -> Result<(), ApiError> {
    let mut labels: BTreeMap<&String, &String> = BTreeMap::new();
    for (key, value) in image.labels.iter().chain(&image.config.labels) {
        let kept = labels.entry(key).or_insert(value);
        if spec::go_json_len(value) > spec::go_json_len(kept) {
            *kept = value;
        }
    }
    if let Some(key) = labels.keys().find(|k| k.starts_with(spec::LABEL_PREFIX)) {
        return Err(ApiError::ImageUnusable(format!(
            "the image `{}` carries the label `{}`; labels under `{}` are the Hub's, and an \
             image with one cannot be used",
            image.id,
            cut(key, 80),
            spec::LABEL_PREFIX
        )));
    }
    let size = spec::labels_len(labels);
    if size > spec::MAX_IMAGE_LABEL_BYTES {
        return Err(ApiError::ImageUnusable(format!(
            "the image `{}` has labels of {size} bytes, more than {}; Podman copies them into \
             every container, so the image cannot be used; make an image with fewer or shorter \
             labels",
            image.id,
            spec::MAX_IMAGE_LABEL_BYTES
        )));
    }
    Ok(())
}

/// Reads JSON; the error says where, never what.
fn decode<T: DeserializeOwned>(call: Call, body: &[u8]) -> Result<T, ApiError> {
    serde_json::from_slice(body).map_err(|e| {
        let what = match e.classify() {
            serde_json::error::Category::Io => "cannot be read",
            serde_json::error::Category::Syntax => "is not JSON",
            serde_json::error::Category::Data => "has a value of the wrong kind",
            serde_json::error::Category::Eof => "is cut short",
        };
        ApiError::Decode(format!(
            "{call}: the answer {what} (line {}, column {}); it is not what libpod 4.9 sends",
            e.line(),
            e.column()
        ))
    })
}

/// An id as libpod gives it, with or without `sha256:`; 64 lowercase
/// hexadecimal digits.
fn hex_id(call: Call, what: &str, id: &str) -> Result<String, ApiError> {
    let bare = id.strip_prefix("sha256:").unwrap_or(id);
    if spec::is_image_id(bare) {
        Ok(bare.to_owned())
    } else {
        Err(ApiError::Decode(format!(
            "{call}: the answer's {what} `{}` is not an id",
            cut(id, 80)
        )))
    }
}

fn image_id(call: Call, id: &str) -> Result<String, ApiError> {
    hex_id(call, "image id", id)
}

fn container_id(call: Call, id: &str) -> Result<String, ApiError> {
    hex_id(call, "container id", id)
}

/// Reads `null` as the default: libpod writes empty lists and maps so.
fn nullable<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

/// A value only [`crate::podman::drift`] reads: one of another type is
/// `None`, which the comparison reports as a difference, and never makes
/// the whole inspect answer unreadable (liveness and the exit read the
/// same answer).
fn lenient<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let value = Option::<serde_json::Value>::deserialize(d)?;
    Ok(value.and_then(|v| serde_json::from_value(v).ok()))
}

/// A value that is `null` stays `Some(Value::Null)`; only an absent one
/// is `None` (with `default`).
fn present<'de, D>(d: D) -> Result<Option<serde_json::Value>, D::Error>
where
    D: Deserializer<'de>,
{
    serde_json::Value::deserialize(d).map(Some)
}

/// A whole answer that may be `null`.
#[derive(Default)]
struct Nullable<T>(T);

impl<'de, T: Deserialize<'de> + Default> Deserialize<'de> for Nullable<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        nullable(d).map(Nullable)
    }
}

/// The answer to `_ping`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ping {
    /// The header `Libpod-API-Version` (C71, A8).
    pub libpod_api_version: Option<String>,
    /// The header `API-Version`, the Docker-compatible API's.
    pub api_version: Option<String>,
}

/// The parts of `info` that C71 reads (podman-info(1)).
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct Info {
    #[serde(default)]
    pub host: InfoHost,
    #[serde(default)]
    pub version: InfoVersion,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InfoHost {
    #[serde(default)]
    pub arch: String,
    #[serde(default)]
    pub cgroup_manager: String,
    #[serde(default)]
    pub cgroup_version: String,
    #[serde(default, deserialize_with = "nullable")]
    pub cgroup_controllers: Vec<String>,
    #[serde(default)]
    pub id_mappings: IdMappings,
    #[serde(default)]
    pub oci_runtime: OciRuntime,
    #[serde(default)]
    pub security: Security,
    #[serde(default)]
    pub kernel: String,
    #[serde(default)]
    pub network_backend: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct IdMappings {
    #[serde(default, deserialize_with = "nullable")]
    pub uidmap: Vec<IdMap>,
    #[serde(default, deserialize_with = "nullable")]
    pub gidmap: Vec<IdMap>,
}

/// One line of an id mapping. Every part is required: a mapping is what
/// `distinct_identity` rests on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub struct IdMap {
    pub container_id: u32,
    pub host_id: u32,
    pub size: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct OciRuntime {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub version: String,
}

/// What a missing value would make look safe is optional: `None` is for
/// the kind to refuse.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Security {
    #[serde(default)]
    pub rootless: Option<bool>,
    #[serde(default)]
    pub selinux_enabled: Option<bool>,
    #[serde(default)]
    pub seccomp_enabled: Option<bool>,
    #[serde(default)]
    pub apparmor_enabled: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct InfoVersion {
    #[serde(rename = "APIVersion", default)]
    pub api_version: String,
    #[serde(rename = "Version", default)]
    pub version: String,
}

/// The answer to `version`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct Version {
    #[serde(rename = "Version", default)]
    pub version: String,
    #[serde(rename = "ApiVersion", default)]
    pub api_version: String,
    #[serde(rename = "MinAPIVersion", default)]
    pub min_api_version: String,
    #[serde(rename = "Os", default)]
    pub os: String,
    #[serde(rename = "Arch", default)]
    pub arch: String,
    #[serde(rename = "KernelVersion", default)]
    pub kernel_version: String,
    #[serde(rename = "Components", default, deserialize_with = "nullable")]
    pub components: Vec<Component>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct Component {
    #[serde(rename = "Name", default)]
    pub name: String,
    #[serde(rename = "Version", default)]
    pub version: String,
}

/// The answer to image inspect. `id` is checked to be an image id.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct ImageInspect {
    #[serde(rename = "Id")]
    pub id: String,
    #[serde(rename = "Digest", default)]
    pub digest: String,
    #[serde(rename = "RepoTags", default, deserialize_with = "nullable")]
    pub repo_tags: Vec<String>,
    #[serde(rename = "RepoDigests", default, deserialize_with = "nullable")]
    pub repo_digests: Vec<String>,
    #[serde(rename = "Architecture", default)]
    pub architecture: String,
    #[serde(rename = "Os", default)]
    pub os: String,
    #[serde(rename = "Config", default, deserialize_with = "nullable")]
    pub config: ImageConfig,
    #[serde(rename = "Labels", default, deserialize_with = "nullable")]
    pub labels: BTreeMap<String, String>,
}

/// The image's configuration: what C93 keeps of it (`PATH` and `LANG` of
/// `Env`) and what it checks (`Labels`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct ImageConfig {
    #[serde(rename = "Env", default, deserialize_with = "nullable")]
    pub env: Vec<String>,
    #[serde(rename = "Labels", default, deserialize_with = "nullable")]
    pub labels: BTreeMap<String, String>,
}

/// One image of the list. `id` is checked to be an image id.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct ImageSummary {
    #[serde(rename = "Id")]
    pub id: String,
    #[serde(rename = "RepoTags", default, deserialize_with = "nullable")]
    pub repo_tags: Vec<String>,
    #[serde(rename = "Names", default, deserialize_with = "nullable")]
    pub names: Vec<String>,
    #[serde(rename = "Digest", default)]
    pub digest: String,
    #[serde(rename = "Labels", default, deserialize_with = "nullable")]
    pub labels: BTreeMap<String, String>,
}

/// The answer to create. `id` is checked to be a container id.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct Created {
    #[serde(rename = "Id")]
    pub id: String,
    #[serde(rename = "Warnings", default, deserialize_with = "nullable")]
    pub warnings: Vec<String>,
}

/// The answer to container inspect: what status, the exit and liveness
/// (C79, C97) read, and what [`crate::podman::drift::differences`]
/// compares with the plan (C113(3)). `id` is checked to be a container id.
/// What the comparison reads is optional: missing is `None`, which it
/// reports as a difference, never as a match.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct ContainerInspect {
    #[serde(rename = "Id")]
    pub id: String,
    #[serde(rename = "Name", default)]
    pub name: String,
    #[serde(rename = "Image", default)]
    pub image: String,
    /// The first process's program: the shim, unless an init or another
    /// entrypoint stands before it.
    #[serde(rename = "Path", default, deserialize_with = "lenient")]
    pub path: Option<String>,
    /// The first process's arguments.
    #[serde(rename = "Args", default, deserialize_with = "lenient")]
    pub args: Option<Vec<String>>,
    #[serde(rename = "OCIRuntime", default, deserialize_with = "lenient")]
    pub oci_runtime: Option<String>,
    /// `null` when the set is empty; absent is `None`.
    #[serde(rename = "EffectiveCaps", default, deserialize_with = "present")]
    pub effective_caps: Option<serde_json::Value>,
    /// `null` when the set is empty; absent is `None`.
    #[serde(rename = "BoundingCaps", default, deserialize_with = "present")]
    pub bounding_caps: Option<serde_json::Value>,
    #[serde(rename = "State", default)]
    pub state: ContainerState,
    #[serde(rename = "Config", default)]
    pub config: ContainerConfig,
    #[serde(rename = "AppArmorProfile", default)]
    pub apparmor_profile: Option<String>,
    #[serde(rename = "ProcessLabel", default)]
    pub process_label: Option<String>,
    /// The binds, each target as the body wrote it (not as resolved in
    /// the container).
    #[serde(rename = "Mounts", default)]
    pub mounts: Option<Vec<InspectMount>>,
    #[serde(rename = "HostConfig", default)]
    pub host_config: Option<HostConfig>,
}

/// One mount of an inspect answer.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct InspectMount {
    #[serde(rename = "Type", default)]
    pub kind: Option<String>,
    #[serde(rename = "Source", default)]
    pub source: Option<String>,
    #[serde(rename = "Destination", default)]
    pub destination: Option<String>,
    #[serde(rename = "RW", default)]
    pub rw: Option<bool>,
    #[serde(rename = "Options", default, deserialize_with = "lenient")]
    pub options: Option<Vec<String>>,
    #[serde(rename = "Propagation", default, deserialize_with = "lenient")]
    pub propagation: Option<String>,
}

/// What of `HostConfig` the comparison reads.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct HostConfig {
    #[serde(rename = "Memory", default)]
    pub memory: Option<i64>,
    #[serde(rename = "MemorySwap", default)]
    pub memory_swap: Option<i64>,
    #[serde(rename = "PidsLimit", default)]
    pub pids_limit: Option<i64>,
    #[serde(rename = "CpuQuota", default)]
    pub cpu_quota: Option<i64>,
    #[serde(rename = "CpuPeriod", default)]
    pub cpu_period: Option<u64>,
    #[serde(rename = "OomScoreAdj", default)]
    pub oom_score_adj: Option<i64>,
    /// The groups besides the user's own, as the body gave them.
    #[serde(rename = "GroupAdd", default)]
    pub group_add: Option<Vec<String>>,
    /// `null` when there is none.
    #[serde(rename = "Ulimits", default)]
    pub ulimits: Option<Vec<Ulimit>>,
    /// Podman 4.9 never fills it: the sysctls of `containers.conf` are not
    /// in an inspect answer.
    #[serde(rename = "Sysctls", default)]
    pub sysctls: Option<BTreeMap<String, String>>,
    #[serde(rename = "Devices", default)]
    pub devices: Option<Vec<serde_json::Value>>,
    #[serde(rename = "Tmpfs", default)]
    pub tmpfs: Option<BTreeMap<String, String>>,
    #[serde(rename = "Privileged", default)]
    pub privileged: Option<bool>,
    #[serde(rename = "SecurityOpt", default, deserialize_with = "lenient")]
    pub security_opt: Option<Vec<String>>,
    #[serde(rename = "ReadonlyRootfs", default, deserialize_with = "lenient")]
    pub readonly_rootfs: Option<bool>,
    #[serde(rename = "NetworkMode", default, deserialize_with = "lenient")]
    pub network_mode: Option<String>,
    #[serde(rename = "PidMode", default, deserialize_with = "lenient")]
    pub pid_mode: Option<String>,
    #[serde(rename = "IpcMode", default, deserialize_with = "lenient")]
    pub ipc_mode: Option<String>,
    #[serde(rename = "UTSMode", default, deserialize_with = "lenient")]
    pub uts_mode: Option<String>,
    /// Empty for the user's own namespace (`userns` `host`).
    #[serde(rename = "UsernsMode", default, deserialize_with = "lenient")]
    pub userns_mode: Option<String>,
    /// The cgroup namespace.
    #[serde(rename = "CgroupMode", default, deserialize_with = "lenient")]
    pub cgroup_mode: Option<String>,
    /// `default`, or `disabled` when the container has no cgroup (and its
    /// limits would be stored but not applied).
    #[serde(rename = "Cgroups", default, deserialize_with = "lenient")]
    pub cgroups: Option<String>,
    /// Podman 4.9 writes it only when it is true: absent is false.
    #[serde(rename = "Init", default, deserialize_with = "lenient")]
    pub init: Option<bool>,
    #[serde(rename = "RestartPolicy", default, deserialize_with = "lenient")]
    pub restart_policy: Option<RestartPolicy>,
    #[serde(rename = "AutoRemove", default, deserialize_with = "lenient")]
    pub auto_remove: Option<bool>,
    #[serde(rename = "ShmSize", default, deserialize_with = "lenient")]
    pub shm_size: Option<i64>,
    #[serde(rename = "LogConfig", default, deserialize_with = "lenient")]
    pub log_config: Option<LogConfig>,
    #[serde(rename = "PortBindings", default, deserialize_with = "lenient")]
    pub port_bindings: Option<serde_json::Value>,
    #[serde(rename = "PublishAllPorts", default, deserialize_with = "lenient")]
    pub publish_all_ports: Option<bool>,
    #[serde(rename = "Dns", default, deserialize_with = "lenient")]
    pub dns: Option<Vec<String>>,
    #[serde(rename = "DnsSearch", default, deserialize_with = "lenient")]
    pub dns_search: Option<Vec<String>>,
    #[serde(rename = "ExtraHosts", default, deserialize_with = "lenient")]
    pub extra_hosts: Option<Vec<String>>,
}

/// `HostConfig.RestartPolicy`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct RestartPolicy {
    #[serde(rename = "Name", default)]
    pub name: Option<String>,
}

/// `HostConfig.LogConfig`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct LogConfig {
    #[serde(rename = "Type", default)]
    pub kind: Option<String>,
}

/// One limit of `HostConfig.Ulimits`. `-1` is no limit.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct Ulimit {
    #[serde(rename = "Name")]
    pub name: String,
    #[serde(rename = "Soft")]
    pub soft: i64,
    #[serde(rename = "Hard")]
    pub hard: i64,
}

/// A container's state. Nothing here has a default value: a missing one is
/// `None`, which is never evidence of anything (C97).
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct ContainerState {
    #[serde(rename = "Status", default)]
    pub status: Option<String>,
    #[serde(rename = "Running", default)]
    pub running: Option<bool>,
    #[serde(rename = "OOMKilled", default)]
    pub oom_killed: Option<bool>,
    #[serde(rename = "Pid", default)]
    pub pid: Option<i64>,
    #[serde(rename = "ConmonPid", default)]
    pub conmon_pid: Option<i64>,
    /// Only for a container whose `Status` is `exited` or `stopped` and
    /// that does not run; `None` otherwise ([`Client::inspect`]).
    #[serde(rename = "ExitCode", default)]
    pub exit_code: Option<i32>,
    #[serde(rename = "StartedAt", default)]
    pub started_at: Option<String>,
    #[serde(rename = "FinishedAt", default)]
    pub finished_at: Option<String>,
    #[serde(rename = "CgroupPath", default)]
    pub cgroup_path: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct ContainerConfig {
    #[serde(rename = "Labels", default, deserialize_with = "nullable")]
    pub labels: BTreeMap<String, String>,
    #[serde(rename = "User", default)]
    pub user: String,
    /// The runtime spec's annotations: `containers.conf`'s and Podman's own
    /// (never the image's, in 4.9).
    #[serde(rename = "Annotations", default)]
    pub annotations: Option<BTreeMap<String, String>>,
    /// `null` or empty when none was set.
    #[serde(rename = "Timezone", default)]
    pub timezone: Option<String>,
    /// A string in Podman 4.9 (the entrypoint's words joined by spaces).
    #[serde(rename = "Entrypoint", default)]
    pub entrypoint: Option<serde_json::Value>,
    #[serde(rename = "Cmd", default, deserialize_with = "lenient")]
    pub cmd: Option<Vec<String>>,
    /// `NAME=value` each.
    #[serde(rename = "Env", default, deserialize_with = "lenient")]
    pub env: Option<Vec<String>>,
    #[serde(rename = "WorkingDir", default, deserialize_with = "lenient")]
    pub working_dir: Option<String>,
    #[serde(rename = "Umask", default, deserialize_with = "lenient")]
    pub umask: Option<String>,
    /// A number in Podman 4.9.
    #[serde(rename = "StopSignal", default)]
    pub stop_signal: Option<serde_json::Value>,
    #[serde(rename = "StopTimeout", default, deserialize_with = "lenient")]
    pub stop_timeout: Option<u64>,
    #[serde(rename = "Tty", default, deserialize_with = "lenient")]
    pub tty: Option<bool>,
    #[serde(rename = "OpenStdin", default, deserialize_with = "lenient")]
    pub open_stdin: Option<bool>,
    #[serde(rename = "Healthcheck", default)]
    pub healthcheck: Option<serde_json::Value>,
}

/// One container of the list. `id` is checked to be a container id.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct ContainerSummary {
    #[serde(rename = "Id")]
    pub id: String,
    #[serde(rename = "Names", default, deserialize_with = "nullable")]
    pub names: Vec<String>,
    #[serde(rename = "Image", default)]
    pub image: String,
    #[serde(rename = "ImageID", default)]
    pub image_id: String,
    #[serde(rename = "Labels", default, deserialize_with = "nullable")]
    pub labels: BTreeMap<String, String>,
    #[serde(rename = "State", default)]
    pub state: Option<String>,
    #[serde(rename = "Exited", default)]
    pub exited: Option<bool>,
    /// Only for a container that has exited; `None` otherwise
    /// ([`Client::list`]).
    #[serde(rename = "ExitCode", default)]
    pub exit_code: Option<i32>,
    #[serde(rename = "Pid", default)]
    pub pid: Option<i64>,
    /// The targets of its mounts, as `list` gives them: what a container
    /// the Hub could not remove may still have mounted (C122(5)).
    #[serde(rename = "Mounts", default, deserialize_with = "nullable")]
    pub mounts: Vec<String>,
    /// Its command: the arguments after the entrypoint (for maintenance,
    /// `maint <op> ...`): what a maintenance container that may still run
    /// acts on (C127(5)).
    #[serde(rename = "Command", default, deserialize_with = "nullable")]
    pub command: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calls_and_their_variants_agree() {
        assert_eq!(Call::ALL.len(), CALLS.len());
        for (i, call) in Call::ALL.iter().enumerate() {
            assert_eq!(call.index(), i);
            assert!(!call.success().is_empty());
            for code in call.success() {
                assert!(!call.refusals().contains(code), "{call} {code}");
            }
        }
    }

    #[test]
    fn every_argument_is_one_segment() {
        let t = target(Call::Inspect, &["a/../../system/prune"], &[]).unwrap();
        assert_eq!(
            t,
            "/v4.0.0/libpod/containers/a%2F..%2F..%2Fsystem%2Fprune/json"
        );
        let t = target(
            Call::Tag,
            &["x"],
            &[("repo", "localhost/openseat/keep"), ("tag", "a&b=c#d?e")],
        )
        .unwrap();
        assert_eq!(
            t,
            "/v4.0.0/libpod/images/x/tag?repo=localhost%2Fopenseat%2Fkeep&tag=a%26b%3Dc%23d%3Fe"
        );
        for bad in ["", ".", "..", "a\nb", "a\0b"] {
            assert!(matches!(
                target(Call::Start, &[bad], &[]),
                Err(ApiError::Argument(_))
            ));
        }
        assert!(target(Call::Start, &[], &[]).is_err());
        assert!(target(Call::Ping, &["x"], &[]).is_err());
    }
}
