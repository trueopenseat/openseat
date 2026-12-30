//! The client of the cluster's API (C42, C60), on the Hub's own HTTP
//! stack.
//!
//! * **Who it is.** Inside a cluster: the API's address from the
//!   environment, the cluster's authority from the service account's
//!   directory, and the account's token, which is **read from its file
//!   again at every request**: the kubelet writes a new one in place long
//!   before the old one ends (U-E9). A token is sent only over TLS that
//!   was checked against the authority: a configuration either has an
//!   authority, with or without a token, or is plain HTTP and has no token
//!   at all ([`Access`]), so there is no way to say "this token, in clear".
//!   Outside a cluster (stage 6, §10.1, C83): the API's address, its
//!   authority and a token file named by the backend's entry, the token
//!   read again at every request as well, and **its file's mode and owner
//!   checked at every read**: a file wider than 0600, of another owner
//!   than the Hub's user, or that is no plain file, and nothing is sent.
//!   The file is opened without following a symbolic link and without
//!   waiting on a FIFO: a token is replaced by renaming a new file into
//!   place ([`read_token_file`]).
//!   Or, in their place, a kubeconfig named by the entry (C98, piece
//!   6.4-I): its context's server, authority and credential, a token, a
//!   token file, a client certificate or a credential plug-in, read again
//!   when the file changes and judged at every request as the token file
//!   is ([`super::kubeconfig`]).
//! * **Lists** are read in pages of 250 until the continuation ends. A
//!   list whose page failed, or whose continuation the API refused as
//!   expired, is *unknown*: it is answered as incomplete, never as the
//!   pods read so far (C35). An answer is read up to a bound
//!   ([`MAX_OBJECT`], [`MAX_PAGE`]); a page beyond its bound is asked for
//!   again with half as many items.
//! * **Watches** start from a list's version, ask for bookmarks, and
//!   carry on from the last version seen. "Too old" comes in two forms,
//!   an HTTP `410` and an `ERROR` event holding `410 Expired` inside an
//!   HTTP `200` (C60); both start again from a list. A watch that broke
//!   in any other way (the connection cut or refused, as when the API
//!   server restarts; an `ERROR` event that is not `410`) is opened again
//!   from the last version seen, which a restarted API server either
//!   still has or answers as too old. After [`WATCH_FAILURES`] such
//!   failures in a row, with no event read between them, the next step is
//!   a list as well: nothing is assumed of a version the API will not
//!   serve.
//! * **Deletes** carry the UID they expect; a pod of another UID is not
//!   deleted.
//!
//! A request that is not safe to send twice (a create) uses a connection
//! of its own and is never sent again: whether it was received is found
//! out by a `get` of the pod's name (§6).

use super::mapping::pod_of;
use crate::remote::cluster::Pod;
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::client::conn::http1::{self, SendRequest};
use hyper::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HOST, USER_AGENT};
use hyper::{Method, Request};
use hyper_util::rt::TokioIo;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpStream;

/// Where a pod finds its service account (the cluster's own convention).
pub const SERVICE_ACCOUNT_DIR: &str = "/var/run/secrets/kubernetes.io/serviceaccount";
/// The size of a list's page (§2 "Sizes").
pub const PAGE: u32 = 250;
/// The most pages one list reads: beyond it the list is unknown.
const MAX_PAGES: u32 = 400;
/// The largest answer that is one object (a pod, a `Status`, the
/// version). The cluster's store holds no object above about 1.5 MiB and
/// the API takes no request above 3 MiB, so 4 MiB is room for any object
/// with its JSON form; the Hub's own pods are at most 1 MiB as sent
/// ([`POD_MAX_BYTES`](super::pod::POD_MAX_BYTES)). One beyond it settles
/// nothing.
pub const MAX_OBJECT: usize = 4 * 1024 * 1024;
/// The largest page of a list that is read, and it is read whole into
/// memory. A page of 250 pods at the store's bound of about 1.5 MiB each
/// would be 375 MiB, which the Hub does not buffer: a content pod with its
/// status and managed fields is some tens of kB (250 of them: a few MiB),
/// and 32 MiB holds 250 pods of 128 kB each. A page beyond it is not an
/// error yet: the same page is asked for again with half as many items,
/// down to one, and one object is never above [`MAX_OBJECT`]. So the bound
/// holds for any content, and a list of very large pods costs more
/// requests, not more memory.
pub const MAX_PAGE: usize = 32 * 1024 * 1024;
/// How many times in a row a watch may fail, with no event read between,
/// before the pods are listed again.
pub const WATCH_FAILURES: u32 = 3;
/// The largest event of a watch: one pod object, with room for the
/// event around it.
const MAX_EVENT: usize = 2 * MAX_OBJECT;
/// The most pages of one pod's events that are read.
pub const EVENT_PAGES: u32 = 2;
/// Connections kept for the next request.
const IDLE: usize = 4;

/// How the connection is made, and with it whether a token can be sent.
/// A token has no place without an authority: the only variant that holds
/// one is the one that checks the API's certificate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Access {
    /// TLS, the API's certificate checked against the authority in
    /// `ca_file` and for the name in [`ApiConfig::host`].
    Tls {
        /// The file with the authority that signed the API's certificate.
        ca_file: PathBuf,
        /// The file with the account's token, read again at each request
        /// and sent only on this checked connection.
        token_file: Option<PathBuf>,
    },
    /// A kubeconfig of a Hub outside the cluster (C98): the server, its
    /// authority and the credential are the named context's, as the file
    /// holds them at each request ([`super::kubeconfig::Live`]).
    Kubeconfig {
        file: PathBuf,
        /// `None`: the file's `current-context`.
        context: Option<String>,
    },
    /// Plain HTTP and no token: a local proxy of the API, and tests.
    Plain,
}

/// How long a new connection to the API may take. An API that is there
/// takes one at once, however long it then takes to answer; one whose
/// packets are dropped would hold a request for the whole of its time.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// A connection that fails sooner costs a start nothing worth sparing: a
/// refusal may be a blip, and the next request asks again.
const FAILED_AT_ONCE: Duration = Duration::from_secs(1);

/// How the API is reached.
#[derive(Clone, Debug)]
pub struct ApiConfig {
    pub host: String,
    pub port: u16,
    pub access: Access,
    /// The namespace of the pods.
    pub namespace: String,
    /// To make a new connection: its TCP connect and its TLS handshake
    /// ([`CONNECT_TIMEOUT`]). Within the time of the request that needs the
    /// connection; a kept connection has none, nor has a plug-in's run.
    pub connect_timeout: Duration,
    /// From the start of a request to the end of its answer.
    pub request_timeout: Duration,
    /// The same for a request that changes something in the cluster
    /// ([`mutates`]): 10 s (C89), so that what a Hub sent lands well
    /// inside the lease of the lock it confirmed. Cut further to end
    /// inside the window of the gate of `hub.lock` where there is one.
    pub mutate_timeout: Duration,
    /// How long the API is asked to keep a watch open.
    pub watch_seconds: u32,
    pub page: u32,
    /// The most bytes of an answer that is one object ([`MAX_OBJECT`]),
    /// and of one page of a list ([`MAX_PAGE`]).
    pub max_object: usize,
    pub max_page: usize,
    /// The first wait after a list or a watch failed; it doubles up to
    /// `retry_max`.
    pub retry: Duration,
    pub retry_max: Duration,
    /// The Hub runs outside the cluster (C82): the token's file is the
    /// operator's, and its mode and owner are checked at each read
    /// ([`token_file_fault`]); no service account's directory is read
    /// beside it.
    pub outside: bool,
}

impl ApiConfig {
    /// The API as a pod of the cluster reaches it, for the pods of
    /// `namespace`.
    pub fn in_cluster(namespace: &str) -> Result<ApiConfig, ApiError> {
        let host = std::env::var("KUBERNETES_SERVICE_HOST").map_err(|_| {
            ApiError::Transport(
                "KUBERNETES_SERVICE_HOST is not set: the Hub does not run in a cluster".into(),
            )
        })?;
        let port = std::env::var("KUBERNETES_SERVICE_PORT")
            .ok()
            .and_then(|p| p.parse().ok())
            .unwrap_or(443);
        Ok(ApiConfig::with_account(
            &host,
            port,
            Path::new(SERVICE_ACCOUNT_DIR),
            namespace,
        ))
    }

    /// The API at `host`, with the token and the authority of a service
    /// account's directory.
    pub fn with_account(host: &str, port: u16, account: &Path, namespace: &str) -> ApiConfig {
        ApiConfig {
            host: host.to_owned(),
            port,
            access: Access::Tls {
                ca_file: account.join("ca.crt"),
                token_file: Some(account.join("token")),
            },
            namespace: namespace.to_owned(),
            connect_timeout: CONNECT_TIMEOUT,
            request_timeout: Duration::from_secs(30),
            mutate_timeout: openseat_types::fence::MUTATE_DEADLINE,
            watch_seconds: 240,
            page: PAGE,
            max_object: MAX_OBJECT,
            max_page: MAX_PAGE,
            retry: Duration::from_secs(1),
            retry_max: Duration::from_secs(30),
            outside: false,
        }
    }

    /// The API as a Hub outside the cluster reaches it (C83): the address,
    /// the authority and the token file of the entry, for the pods of
    /// `namespace`.
    pub fn outside(api: &openseat_types::config::KubernetesApi, namespace: &str) -> ApiConfig {
        ApiConfig {
            access: Access::Tls {
                ca_file: api.ca_file.clone(),
                token_file: Some(api.token_file.clone()),
            },
            outside: true,
            ..ApiConfig::with_account(&api.host, api.port, Path::new("/"), namespace)
        }
    }

    /// The API as a Hub outside the cluster reaches it by a kubeconfig
    /// (C98), for the pods of `namespace`. The file is read and judged now,
    /// so that one the Hub would not use refuses the start; the address
    /// here is the one it names now, and each request takes the file's
    /// as it is then.
    pub fn kubeconfig(
        kubeconfig: &openseat_types::config::KubernetesKubeconfig,
        namespace: &str,
    ) -> Result<ApiConfig, String> {
        let resolved = super::kubeconfig::load(&kubeconfig.file, kubeconfig.context.as_deref())?;
        Ok(ApiConfig {
            access: Access::Kubeconfig {
                file: kubeconfig.file.clone(),
                context: kubeconfig.context.clone(),
            },
            outside: true,
            ..ApiConfig::with_account(&resolved.host, resolved.port, Path::new("/"), namespace)
        })
    }

    /// The API over plain HTTP with no token: a local proxy, and tests.
    pub fn plain(host: &str, port: u16, namespace: &str) -> ApiConfig {
        ApiConfig {
            access: Access::Plain,
            ..ApiConfig::with_account(host, port, Path::new("/"), namespace)
        }
    }
}

/// Why a token file of a Hub outside the cluster is not used (C83), from
/// its `st_mode`, its owner and the Hub's user: anything but a plain file,
/// a mode wider than 0600 (the set-id and sticky bits too), or an owner
/// that is not the Hub's user. `None`: it may be read.
pub fn token_file_fault(mode: u32, owner: u32, me: u32) -> Option<String> {
    const FILE_TYPE: u32 = 0o170_000;
    const PLAIN: u32 = 0o100_000;
    if mode & FILE_TYPE != PLAIN {
        return Some("it is not a plain file".to_owned());
    }
    if mode & 0o7177 != 0 {
        return Some(format!(
            "its mode is {:04o}, wider than 0600: another user of the host may have read it",
            mode & 0o7777
        ));
    }
    if owner != me {
        return Some(format!(
            "it is owned by the user id {owner}, not by the Hub's user ({me})"
        ));
    }
    None
}

/// Why the token file of a Hub outside the cluster gave no token (C83).
#[derive(Debug)]
pub enum TokenFileError {
    /// It could not be opened or read.
    Unreadable(std::io::Error),
    /// It is not used: a symbolic link, not a plain file, a mode wider
    /// than 0600, another owner.
    NotUsed(String),
    /// It holds nothing but white space.
    Empty,
}

/// The token a file of a Hub outside the cluster holds now, judged as the
/// start and each request judge it (C83). It is opened without following a
/// symbolic link, without waiting (a FIFO is not waited on) and closed on
/// `exec`; its kind, mode and owner are read from what was opened, so
/// that the bytes read are of the file that was judged: a plain file of
/// the Hub's user, of mode 0600 or narrower. A token is replaced by
/// renaming a new file into place, never by a link.
pub fn read_token_file(file: &Path) -> Result<String, TokenFileError> {
    use std::io::Read as _;
    let (mut opened, _) = open_private(file)?;
    let mut text = String::new();
    opened
        .read_to_string(&mut text)
        .map_err(TokenFileError::Unreadable)?;
    let token = text.trim();
    if token.is_empty() {
        return Err(TokenFileError::Empty);
    }
    Ok(token.to_owned())
}

/// A private file of a Hub outside the cluster opened and judged as the
/// token file is (C83): no symbolic link followed, no FIFO waited on,
/// closed on `exec`, and of the Hub's user and mode 0600 or narrower, as
/// what was opened says. The token file, a kubeconfig and the files of
/// keys it names (C98).
pub fn open_private(file: &Path) -> Result<(std::fs::File, std::fs::Metadata), TokenFileError> {
    use rustix::fs::{Mode, OFlags};
    use std::os::unix::fs::MetadataExt;
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let fd = match rustix::fs::open(file, flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::LOOP) => {
            return Err(TokenFileError::NotUsed(
                "it is a symbolic link, which is not followed: replace a token by renaming a \
                 new file into place"
                    .to_owned(),
            ));
        }
        Err(e) => return Err(TokenFileError::Unreadable(e.into())),
    };
    let opened = std::fs::File::from(fd);
    let meta = opened.metadata().map_err(TokenFileError::Unreadable)?;
    if let Some(fault) =
        token_file_fault(meta.mode(), meta.uid(), rustix::process::geteuid().as_raw())
    {
        return Err(TokenFileError::NotUsed(fault));
    }
    Ok((opened, meta))
}

impl TokenFileError {
    /// The error's text, naming `file`; `sent` says what became of the
    /// request it was read for, if any.
    pub fn text(&self, file: &Path, sent: &str) -> String {
        self.text_as("token file", file, sent)
    }

    /// The same for a file that is `what` (`kubeconfig`, `key file`).
    pub fn text_as(&self, what: &str, file: &Path, sent: &str) -> String {
        let named = file.display();
        match self {
            TokenFileError::Unreadable(e) => {
                format!("the {what} {named} cannot be read{sent}: {e}")
            }
            TokenFileError::NotUsed(fault) => format!(
                "the {what} {named} is not used{sent}: {fault}. It must be a plain file of \
                 the Hub's user, of mode 0600 or narrower"
            ),
            TokenFileError::Empty => format!("the {what} {named} is empty{sent}"),
        }
    }
}

/// The token file of a Hub outside the cluster as the Hub's start judges
/// it (C83), by [`read_token_file`]. Each request judges it again.
pub fn check_token_file(file: &Path) -> Result<(), String> {
    read_token_file(file)
        .map(drop)
        .map_err(|e| e.text(file, ""))
}

/// The end of the token a file of a Hub outside holds now (C83), for
/// `admin status` and `check`: `Ok(None)` where it names no end.
pub fn token_file_end(file: &Path) -> Result<Option<i64>, String> {
    read_token_file(file)
        .map(|token| token_expiry(&token))
        .map_err(|e| e.text(file, ""))
}

/// The end of a token's life (`exp`, seconds since the epoch), read from
/// its claims without judging its signature: only to say how long it has
/// (C83). `None` for a token that is no JWT or names no end.
pub fn token_expiry(token: &str) -> Option<i64> {
    use base64::Engine as _;
    let mut parts = token.trim().split('.');
    let (_, claims, _) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(claims.trim_end_matches('='))
        .ok()?;
    serde_json::from_slice::<Value>(&bytes).ok()?["exp"].as_i64()
}

/// A time of HTTP's `Date` header (IMF-fixdate, RFC 9110 §5.6.7), as the
/// API server writes it: `Sun, 06 Nov 1994 08:49:37 GMT`.
pub fn parse_http_date(text: &str) -> Option<std::time::SystemTime> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let mut words = text.split_whitespace();
    let _weekday = words.next()?.strip_suffix(',')?;
    let day: i64 = words.next()?.parse().ok()?;
    let month = words.next()?;
    let month = MONTHS.iter().position(|m| *m == month)?;
    let year: i64 = words.next()?.parse().ok()?;
    let mut clock = words.next()?.split(':').map(str::parse::<i64>);
    let (h, m, s) = (
        clock.next()?.ok()?,
        clock.next()?.ok()?,
        clock.next()?.ok()?,
    );
    if words.next() != Some("GMT") || words.next().is_some() || clock.next().is_some() {
        return None;
    }
    if !(1..=31).contains(&day) || h > 23 || m > 59 || s > 60 || year < 1970 {
        return None;
    }
    // A civil date to days since the epoch (H. Hinnant's algorithm).
    let month = i64::try_from(month).ok()? + 1;
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = u64::try_from(days * 86_400 + h * 3600 + m * 60 + s).ok()?;
    Some(std::time::UNIX_EPOCH + Duration::from_secs(secs))
}

/// A time in seconds since the epoch as `YYYY-MM-DD HH:MM:SS UTC`, for
/// what `check` says of a token's end.
pub fn utc_text(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rest = secs.rem_euclid(86_400);
    // Days since the epoch to a civil date (H. Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02} UTC",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

/// The API's clock against the Hub's (C84): when the request was sent and
/// its answer received, by the Hub's clock, and the answer's `Date`.
#[derive(Clone, Debug)]
pub struct Clock {
    pub sent: std::time::SystemTime,
    pub received: std::time::SystemTime,
    /// `None`: the answer had no `Date` that could be read.
    pub date: Option<std::time::SystemTime>,
}

/// The ways the API refuses a request. Each has its reason of §6
/// ([`Refusal::code`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// `401`: the token is not accepted.
    Unauthorized,
    /// `403`: the Hub's rights, an admission rule or the Pod Security
    /// level.
    Forbidden,
    /// `403` with "exceeded quota": the namespace has no room.
    Quota,
    /// `404`.
    NotFound,
    /// `409 AlreadyExists`.
    Exists,
    /// `409 Conflict`: a precondition did not hold (the UID of a delete).
    Conflict,
    /// `410`: a continuation or a version is too old.
    Expired,
    /// `422`: the API's own validation.
    Invalid,
    /// `413`: the object is too large.
    TooLarge,
    /// `400`, `405`, `406`, `415`: the request itself.
    BadRequest,
    /// `429`.
    Throttled,
    /// `500` and above.
    Server,
    /// Any other status.
    Other,
}

impl Refusal {
    pub const ALL: [Refusal; 13] = [
        Refusal::Unauthorized,
        Refusal::Forbidden,
        Refusal::Quota,
        Refusal::NotFound,
        Refusal::Exists,
        Refusal::Conflict,
        Refusal::Expired,
        Refusal::Invalid,
        Refusal::TooLarge,
        Refusal::BadRequest,
        Refusal::Throttled,
        Refusal::Server,
        Refusal::Other,
    ];

    /// The kind of a refusal, from the HTTP status and the `Status`
    /// object's reason and message.
    pub fn classify(status: u16, reason: &str, message: &str) -> Refusal {
        match status {
            401 => Refusal::Unauthorized,
            403 if message.contains("exceeded quota") => Refusal::Quota,
            403 => Refusal::Forbidden,
            404 => Refusal::NotFound,
            409 if reason == "AlreadyExists" => Refusal::Exists,
            409 => Refusal::Conflict,
            410 => Refusal::Expired,
            413 => Refusal::TooLarge,
            422 => Refusal::Invalid,
            400 | 405 | 406 | 415 => Refusal::BadRequest,
            429 => Refusal::Throttled,
            500.. => Refusal::Server,
            _ => Refusal::Other,
        }
    }
}

/// A call that did not give what was asked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApiError {
    /// The API answered, and refused.
    Refused {
        refusal: Refusal,
        status: u16,
        /// The `Status` object's reason (`Forbidden`, `Expired`, ...).
        reason: String,
        message: String,
    },
    /// No answer, or one that settles nothing: the connection, the time
    /// limit, the token's file, a body that is not what was asked for.
    Transport(String),
}

impl ApiError {
    /// Whether a list or a watch must start again from a new list.
    pub fn is_expired(&self) -> bool {
        matches!(
            self,
            ApiError::Refused {
                refusal: Refusal::Expired,
                ..
            }
        )
    }

    fn of_status(status: u16, body: &[u8]) -> ApiError {
        let parsed: Option<Value> = serde_json::from_slice(body).ok();
        let field = |name: &str| {
            parsed
                .as_ref()
                .and_then(|v| v.get(name))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        };
        let reason = field("reason");
        let mut message = field("message");
        if message.is_empty() {
            message = String::from_utf8_lossy(body.get(..body.len().min(300)).unwrap_or(body))
                .trim()
                .to_owned();
        }
        ApiError::Refused {
            refusal: Refusal::classify(status, &reason, &message),
            status,
            reason,
            message,
        }
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ApiError::Refused {
                status,
                reason,
                message,
                ..
            } => write!(f, "the cluster's API answered {status} {reason}: {message}"),
            ApiError::Transport(m) => write!(f, "the cluster's API does not answer: {m}"),
        }
    }
}

impl std::error::Error for ApiError {}

/// Whether a `404`'s body is the API's `Status` saying that the pod
/// `name` is not found: the reason `NotFound`, the kind `pods`, and the
/// name where the body names one.
/// A refusal as `NotFound` that is not the API's word about the pod is
/// another refusal: it says nothing of whether the pod is there.
fn not_the_pods_word(error: ApiError) -> ApiError {
    match error {
        ApiError::Refused {
            refusal: Refusal::NotFound,
            status,
            reason,
            message,
        } => ApiError::Refused {
            refusal: Refusal::Other,
            status,
            reason,
            message: format!(
                "a 404 that is not the API's word that the pod is not there: {message}"
            ),
        },
        other => other,
    }
}

fn pod_not_found(body: &[u8], name: &str) -> bool {
    let Ok(status) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    let details = &status["details"];
    status["kind"] == "Status"
        && status["reason"] == "NotFound"
        && details["kind"] == "pods"
        && details["name"].as_str().is_none_or(|named| named == name)
}

fn transport(what: &str, e: impl std::fmt::Display) -> ApiError {
    ApiError::Transport(format!("{what}: {e}"))
}

/// A list as far as it was read.
#[derive(Clone, Debug)]
pub struct Listed {
    pub items: Vec<Value>,
    /// Whether every page was read. `false`: the list is unknown, and
    /// `items` is not what the cluster holds.
    pub complete: bool,
    /// The version the list was read at: where a watch starts.
    pub version: Option<String>,
    /// How many requests it took.
    pub pages: u32,
    /// Why it is not complete.
    pub why: Option<String>,
}

/// One event of a watch.
#[derive(Clone, Debug, PartialEq)]
pub enum WatchEvent {
    Added(Value),
    Modified(Value),
    Deleted(Value),
    /// The version the watch has reached, with nothing changed.
    Bookmark(String),
    /// The second form of "too old" (C60): an `ERROR` event with `410`
    /// inside an HTTP `200`.
    TooOld(String),
}

type Sender = SendRequest<Full<Bytes>>;

/// A connection of the client: its sender, and the task that drives it.
/// The task is ended when the connection is dropped, which closes the
/// socket: a request whose future is dropped (a time-out) must not have
/// its written bytes delivered afterwards, so the connection of a request
/// that changes something does not outlive the request unless the request
/// ended and the connection was [kept](ApiClient::keep) (C89).
struct Conn {
    sender: Sender,
    task: tokio::task::JoinHandle<()>,
}

impl Conn {
    fn new(
        sender: Sender,
        connection: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> Conn {
        Conn {
            sender,
            task: tokio::spawn(connection),
        }
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The client. One per backend; it is shared.
pub struct ApiClient {
    cfg: ApiConfig,
    /// Kept connections, each with the generation of what it was opened
    /// with ([`Prepared::generation`]).
    idle: Mutex<Vec<((u64, u64), Conn)>>,
    /// The kubeconfig of [`Access::Kubeconfig`].
    kube: Option<Arc<super::kubeconfig::Live>>,
    /// The gate of `hub.lock` (C89): asked before every request that
    /// changes something. `None` in a command, which holds no lock.
    fence: Option<openseat_types::fence::Fence>,
    /// The epoch of this process, stamped on every pod made (6.4-J, C96
    /// (3)); empty until the machine has computed it.
    epoch: Arc<super::fence::EpochCell>,
    start: Mutex<Start>,
}

/// Whether the Hub is starting, and what its start found of the API.
#[derive(Clone, Debug)]
enum Start {
    /// The Hub serves, or is none: every request makes its connection.
    Over,
    Going,
    /// A connection could not be made in this start, and that took time: no
    /// request makes another before the start is over.
    Unreached(String),
}

/// Whether a request changes something in the cluster: anything but a
/// read, a review of the account's own rights or name (which makes
/// nothing) and a dry run (admitted and kept nowhere). Such a request is
/// gated by `hub.lock` and has the deadline of [`ApiConfig::mutate_timeout`]
/// (C89).
pub fn mutates(method: &Method, target: &str) -> bool {
    if matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        return false;
    }
    let path = target.split('?').next().unwrap_or(target);
    let makes_nothing = path.ends_with("/selfsubjectaccessreviews")
        || path.ends_with("/selfsubjectreviews")
        || target
            .split_once('?')
            .is_some_and(|(_, query)| query.split('&').any(|q| q == "dryRun=All"));
    !makes_nothing
}

/// What one request is sent with ([`super::kubeconfig::Prepared`]): for
/// the other ways in, the configuration's address and authority and the
/// token as its file holds it now.
type Prepared = super::kubeconfig::Prepared;

/// Percent-encodes a query value.
fn encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// A label selector for pods that carry every one of `labels`.
pub fn selector(labels: &[(&str, &str)]) -> String {
    labels
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(",")
}

/// A request that gave no answer to use.
enum Unsent {
    /// The answer's body is larger than the bound it was read under.
    TooLarge(usize),
    Failed(ApiError),
}

impl From<ApiError> for Unsent {
    fn from(e: ApiError) -> Unsent {
        Unsent::Failed(e)
    }
}

impl From<Unsent> for ApiError {
    fn from(e: Unsent) -> ApiError {
        match e {
            Unsent::TooLarge(limit) => {
                ApiError::Transport(format!("the answer is larger than {limit} bytes"))
            }
            Unsent::Failed(e) => e,
        }
    }
}

/// A client certificate's chain and its key, from PEM: the key file judged
/// as the token file is (C98).
async fn client_pair(
    cert: &super::kubeconfig::Pem,
    key: &super::kubeconfig::Pem,
) -> Result<
    (
        Vec<CertificateDer<'static>>,
        rustls::pki_types::PrivateKeyDer<'static>,
    ),
    ApiError,
> {
    let (cert, key) = (cert.clone(), key.clone());
    tokio::task::spawn_blocking(move || {
        let cert_pem = cert.read(false)?;
        let key_pem = zeroize::Zeroizing::new(key.read(true)?);
        let chain = CertificateDer::pem_slice_iter(&cert_pem)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("the client certificate cannot be read: {e}"))?;
        if chain.is_empty() {
            return Err("the client certificate holds no certificate".to_owned());
        }
        let key = rustls::pki_types::PrivateKeyDer::from_pem_slice(&key_pem)
            .map_err(|_| "the client key cannot be read as a PEM private key".to_owned())?;
        Ok((chain, key))
    })
    .await
    .map_err(|e| transport("the client certificate cannot be read", e))?
    .map_err(|why| ApiError::Transport(format!("{why}, and nothing is sent")))
}

/// The body, up to `limit` bytes. Nothing beyond the bound is kept.
async fn read_body(mut body: Incoming, limit: usize) -> Result<Bytes, Unsent> {
    let mut all = Vec::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|e| transport("the answer was cut", e))?;
        if let Some(data) = frame.data_ref() {
            if all.len() + data.len() > limit {
                return Err(Unsent::TooLarge(limit));
            }
            all.extend_from_slice(data);
        }
    }
    Ok(Bytes::from(all))
}

impl ApiClient {
    pub fn new(cfg: ApiConfig) -> ApiClient {
        let kube = match &cfg.access {
            Access::Kubeconfig { file, context } => Some(Arc::new(super::kubeconfig::Live::new(
                file.clone(),
                context.clone(),
            ))),
            _ => None,
        };
        ApiClient {
            cfg,
            idle: Mutex::new(Vec::new()),
            kube,
            fence: None,
            epoch: Arc::new(super::fence::EpochCell::default()),
            start: Mutex::new(Start::Over),
        }
    }

    /// The cell that holds this process's epoch, for the machine to fill
    /// and for the pods this client makes to carry (C96 (3)).
    pub fn epoch_cell(&self) -> Arc<super::fence::EpochCell> {
        Arc::clone(&self.epoch)
    }

    /// The Hub starts (`true`), or its start is over. While it starts, the
    /// first connection that is waited for in vain is the answer of every
    /// request after it: a start asks for many things one after another, and
    /// would wait for each. One that is refused at once is not. They fail as they would have, so nothing counts as
    /// asked or as established.
    pub fn starting(&self, starting: bool) {
        *self.start_now() = if starting { Start::Going } else { Start::Over };
    }

    fn start_now(&self) -> std::sync::MutexGuard<'_, Start> {
        self.start.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// No connection could be made, and why.
    fn unreached(&self, e: ApiError) -> ApiError {
        let mut start = self.start_now();
        if let (Start::Going, ApiError::Transport(why)) = (&*start, &e) {
            *start = Start::Unreached(why.clone());
        }
        e
    }

    /// The client, with every request that changes something asked of
    /// the gate of `hub.lock` before it is sent (C89).
    pub fn with_fence(mut self, fence: Option<openseat_types::fence::Fence>) -> ApiClient {
        self.fence = fence;
        self
    }

    /// The same with the kubeconfig's plug-ins given `timeout`: for tests.
    pub fn with_plugin_timeout(cfg: ApiConfig, timeout: Duration) -> ApiClient {
        let mut client = ApiClient::new(cfg);
        if let Access::Kubeconfig { file, context } = &client.cfg.access {
            client.kube = Some(Arc::new(
                super::kubeconfig::Live::new(file.clone(), context.clone()).with_timeout(timeout),
            ));
        }
        client
    }

    /// What `check` says of the credential of a kubeconfig (C98): its
    /// context, server, kind and end. `None` for the other ways in.
    pub async fn credential_seen(
        &self,
    ) -> Option<Result<super::kubeconfig::CredentialSeen, String>> {
        let live = self.kube.clone()?;
        Some(
            tokio::task::spawn_blocking(move || live.seen())
                .await
                .unwrap_or_else(|e| Err(e.to_string())),
        )
    }

    /// The address of the API as the kubeconfig holds it now (read again
    /// where it changed): `None` for the other ways in, `Some(None)` where
    /// the kubeconfig cannot be used.
    pub fn live_server(&self) -> Option<Option<(String, u16)>> {
        let live = self.kube.as_ref()?;
        Some(live.current().ok().map(|(_, r)| (r.host.clone(), r.port)))
    }

    pub fn config(&self) -> &ApiConfig {
        &self.cfg
    }

    fn pods_path(&self) -> String {
        format!("/api/v1/namespaces/{}/pods", encode(&self.cfg.namespace))
    }

    /// A kept connection opened with what `generation` names; the others
    /// are dropped, as of an earlier reading or credential.
    fn take_idle(&self, generation: (u64, u64)) -> Option<Conn> {
        let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
        idle.retain(|(g, _)| *g == generation);
        idle.pop().map(|(_, conn)| conn)
    }

    fn keep(&self, generation: (u64, u64), conn: Conn) {
        let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
        if idle.len() < IDLE {
            idle.push((generation, conn));
        }
    }

    /// What the next request is sent with: the kubeconfig as it is now,
    /// its plug-in run where its credential is not kept; else the
    /// configuration, with the token as its file holds it now.
    async fn prepare(&self) -> Result<Prepared, ApiError> {
        if let Start::Unreached(why) = &*self.start_now() {
            return Err(ApiError::Transport(format!(
                "{why}; nothing more is asked of it until this Hub has started"
            )));
        }
        if let Some(live) = &self.kube {
            return live
                .prepare()
                .await
                .map_err(|why| ApiError::Transport(format!("{why}, and nothing is sent")));
        }
        let (ca, bearer) = match &self.cfg.access {
            Access::Tls {
                ca_file,
                token_file,
            } => {
                let bearer = match token_file {
                    Some(file) => Some(self.read_token(file).await?),
                    None => None,
                };
                (Some(super::kubeconfig::Pem::File(ca_file.clone())), bearer)
            }
            _ => (None, None),
        };
        Ok(Prepared {
            generation: (0, 0),
            host: self.cfg.host.clone(),
            port: self.cfg.port,
            server_name: self.cfg.host.clone(),
            ca: ca.unwrap_or(super::kubeconfig::Pem::Data(Vec::new())),
            client: None,
            bearer,
            plain: matches!(self.cfg.access, Access::Plain),
        })
    }

    /// The API answered `401` to a request sent with `prepared`: a
    /// plug-in's credential is run for again (C98).
    fn unauthorized(&self, prepared: &Prepared) {
        if let Some(live) = &self.kube {
            live.unauthorized(prepared);
        }
    }

    /// A new connection. The authority's file is read each time, so a
    /// replaced authority is used from the next connection on; so are a
    /// client certificate and its key.
    ///
    /// It is made within [`ApiConfig::connect_timeout`]. Nothing of the
    /// request was sent when it was not.
    async fn connect(&self, prepared: &Prepared) -> Result<Conn, ApiError> {
        let began = tokio::time::Instant::now();
        let end = began + self.cfg.connect_timeout;
        let late = |what: &str| {
            self.unreached(ApiError::Transport(format!(
                "cannot connect: no {what} within {} s",
                self.cfg.connect_timeout.as_secs_f64().ceil()
            )))
        };
        let tcp = TcpStream::connect((prepared.host.as_str(), prepared.port));
        let tcp = tokio::time::timeout_at(end, tcp)
            .await
            .map_err(|_| late("connection"))?
            .map_err(|e| {
                let e = transport("cannot connect", e);
                if began.elapsed() < FAILED_AT_ONCE {
                    e
                } else {
                    self.unreached(e)
                }
            })?;
        let _ = tcp.set_nodelay(true);
        // Bytes that the peer does not acknowledge within the deadline of a
        // request that changes something end the connection: the kernel
        // does not go on sending them after the request gave up (C89).
        let _ = rustix::net::sockopt::set_tcp_user_timeout(
            &tcp,
            u32::try_from(self.cfg.mutate_timeout.as_millis()).unwrap_or(u32::MAX),
        );
        if prepared.plain {
            let (sender, connection) = http1::handshake(TokioIo::new(tcp))
                .await
                .map_err(|e| transport("the connection failed", e))?;
            return Ok(Conn::new(sender, async move {
                let _ = connection.await;
            }));
        }
        let pem = match &prepared.ca {
            super::kubeconfig::Pem::File(ca_file) => tokio::fs::read(ca_file)
                .await
                .map_err(|e| transport("cannot read the cluster's authority", e))?,
            super::kubeconfig::Pem::Data(pem) => pem.clone(),
        };
        let mut roots = rustls::RootCertStore::empty();
        for cert in CertificateDer::pem_slice_iter(&pem) {
            let cert = cert.map_err(|e| transport("the cluster's authority cannot be read", e))?;
            roots
                .add(cert)
                .map_err(|e| transport("the cluster's authority is not a certificate", e))?;
        }
        if roots.is_empty() {
            return Err(ApiError::Transport(
                "the cluster's authority file holds no certificate".into(),
            ));
        }
        let tls = rustls::ClientConfig::builder_with_provider(openseat_agent::pki::provider())
            .with_safe_default_protocol_versions()
            .map_err(|e| transport("TLS cannot be set up", e))?
            .with_root_certificates(roots);
        let tls = match &prepared.client {
            None => tls.with_no_client_auth(),
            Some((cert, key)) => {
                let (cert, key) = client_pair(cert, key).await?;
                tls.with_client_auth_cert(cert, key)
                    .map_err(|e| transport("the client certificate cannot be used", e))?
            }
        };
        let name = ServerName::try_from(prepared.server_name.clone())
            .map_err(|e| transport("the API's name cannot be used", e))?;
        let stream = tokio_rustls::TlsConnector::from(Arc::new(tls)).connect(name, tcp);
        let stream = tokio::time::timeout_at(end, stream)
            .await
            .map_err(|_| late("TLS handshake"))?
            .map_err(|e| transport("the API's certificate was not accepted", e))?;
        let (sender, connection) = http1::handshake(TokioIo::new(stream))
            .await
            .map_err(|e| transport("the connection failed", e))?;
        Ok(Conn::new(sender, async move {
            let _ = connection.await;
        }))
    }

    /// The token as its file holds it now. Outside a cluster the file is
    /// read and judged by [`read_token_file`], at each request (C83).
    async fn read_token(&self, file: &Path) -> Result<String, ApiError> {
        if self.cfg.outside {
            let path = file.to_owned();
            return tokio::task::spawn_blocking(move || read_token_file(&path))
                .await
                .map_err(|e| transport("cannot read the token file", e))?
                .map_err(|e| ApiError::Transport(e.text(file, ", and nothing is sent")));
        }
        let token = tokio::fs::read_to_string(file)
            .await
            .map_err(|e| transport("cannot read the service account's token", e))?;
        let token = token.trim();
        if token.is_empty() {
            return Err(ApiError::Transport(format!(
                "the token file {} is empty",
                file.display()
            )));
        }
        Ok(token.to_owned())
    }

    /// The token the next request would carry, read and checked as for a
    /// request; `None` where the configuration sends none.
    pub async fn token(&self) -> Result<Option<String>, ApiError> {
        match &self.cfg.access {
            Access::Tls {
                token_file: Some(file),
                ..
            } => Ok(Some(self.read_token(file).await?)),
            Access::Kubeconfig { .. } => Ok(self.prepare().await?.bearer),
            _ => Ok(None),
        }
    }

    /// The request, with what `prepared` holds.
    fn request(
        prepared: &Prepared,
        method: &Method,
        target: &str,
        body: Option<&[u8]>,
    ) -> Result<Request<Full<Bytes>>, ApiError> {
        let host = if prepared.host.contains(':') {
            format!("[{}]:{}", prepared.host, prepared.port)
        } else {
            format!("{}:{}", prepared.host, prepared.port)
        };
        let mut request = Request::builder()
            .method(method.clone())
            .uri(target)
            .header(HOST, host)
            .header(ACCEPT, "application/json")
            .header(USER_AGENT, "openseat-hub");
        // Only a checked connection has a token to send.
        if let Some(token) = &prepared.bearer
            && !prepared.plain
        {
            request = request.header(AUTHORIZATION, format!("Bearer {token}"));
        }
        if body.is_some() {
            // A claim and a floor are merge patches (6.4-J).
            let kind = if *method == Method::PATCH {
                "application/merge-patch+json"
            } else {
                "application/json"
            };
            request = request.header(CONTENT_TYPE, kind);
        }
        request
            .body(Full::new(Bytes::copy_from_slice(body.unwrap_or(&[]))))
            .map_err(|e| transport("the request cannot be made", e))
    }

    /// One request and its whole answer: the status and the body, read up
    /// to `limit` bytes.
    async fn send(
        &self,
        method: Method,
        target: &str,
        body: Option<&Value>,
        limit: usize,
    ) -> Result<(u16, Bytes), Unsent> {
        let (status, bytes, _) = self.send_dated(method, target, body, limit).await?;
        Ok((status, bytes))
    }

    /// [`ApiClient::send`], with the answer's `Date` header as sent.
    async fn send_dated(
        &self,
        method: Method,
        target: &str,
        body: Option<&Value>,
        limit: usize,
    ) -> Result<(u16, Bytes, Option<String>), Unsent> {
        let bytes = match body {
            Some(v) => Some(
                serde_json::to_vec(v).map_err(|e| transport("the request cannot be written", e))?,
            ),
            None => None,
        };
        // What it is sent with, a plug-in's run included. The run is no
        // change of the cluster and is not gated; it comes before the gate
        // is asked, so that its time is not taken from the window of
        // `hub.lock`, which the request must end inside (C89).
        let prepared = self.prepare().await?;
        let generation = prepared.generation;
        // A request that changes something begins only while the gate of
        // `hub.lock` is open, and ends inside its window (C89).
        let deadline = if mutates(&method, target) {
            match &self.fence {
                Some(fence) => fence.begin(self.cfg.mutate_timeout).map_err(|shut| {
                    ApiError::Transport(format!("the request was not sent: {shut}"))
                })?,
                None => self.cfg.mutate_timeout,
            }
        } else {
            self.cfg.request_timeout
        };
        // A create is sent once, on a connection of its own.
        let again = method != Method::POST;
        let work = async {
            loop {
                let (mut conn, reused) = match again.then(|| self.take_idle(generation)).flatten() {
                    Some(s) => (s, true),
                    None => (self.connect(&prepared).await?, false),
                };
                if conn.sender.ready().await.is_err() {
                    if reused {
                        continue;
                    }
                    return Err(ApiError::Transport("the connection closed".into()).into());
                }
                let request = Self::request(&prepared, &method, target, bytes.as_deref())?;
                match conn.sender.send_request(request).await {
                    // A kept connection the API has closed since: the
                    // request is sent on another. Only kept connections
                    // are tried again, and there are few of them.
                    Err(_) if reused => {}
                    Err(e) => return Err(transport("the request failed", e).into()),
                    Ok(response) => {
                        let status = response.status().as_u16();
                        if status == 401 {
                            self.unauthorized(&prepared);
                        }
                        let date = response
                            .headers()
                            .get(hyper::header::DATE)
                            .and_then(|d| d.to_str().ok())
                            .map(str::to_owned);
                        // A body that is not read to its end leaves the
                        // connection unusable: it is dropped, not kept.
                        let body = read_body(response.into_body(), limit).await?;
                        self.keep(generation, conn);
                        return Ok((status, body, date));
                    }
                }
            }
        };
        // On the time-out `work` is dropped, and with it its connection,
        // whose task is ended and whose socket closed. Bytes already in the
        // kernel's send buffer may still go out after the close, bounded by
        // the socket's TCP_USER_TIMEOUT (the change's 10 s), well inside the
        // lease. The time-out counts on the
        // runtime's clock, `CLOCK_MONOTONIC`, which stands still while the
        // machine is suspended: a request in flight when the host is
        // suspended or partitioned is closed only by fencing the host (the
        // operator's part, C97), never by this.
        match tokio::time::timeout(deadline, work).await {
            Ok(result) => result,
            Err(_) => Err(ApiError::Transport(format!(
                "no answer within {} s",
                deadline.as_secs_f64().ceil()
            ))
            .into()),
        }
    }

    /// A request whose answer is read up to `limit` bytes: any status of
    /// 300 and above is a refusal.
    async fn answer(
        &self,
        method: Method,
        target: &str,
        body: Option<&Value>,
        limit: usize,
    ) -> Result<Value, Unsent> {
        let (status, bytes) = self.send(method, target, body, limit).await?;
        if !(200..300).contains(&status) {
            return Err(ApiError::of_status(status, &bytes).into());
        }
        Ok(serde_json::from_slice(&bytes)
            .map_err(|e| transport("the answer is not an object", e))?)
    }

    /// A request whose answer is one object.
    async fn object(
        &self,
        method: Method,
        target: &str,
        body: Option<&Value>,
    ) -> Result<Value, ApiError> {
        Ok(self
            .answer(method, target, body, self.cfg.max_object)
            .await?)
    }

    /// One page of a list, of at most `*limit` items. A page larger than
    /// the bound ([`MAX_PAGE`]) is asked for again with half as many, and `*limit`
    /// stays lowered for the pages that follow.
    async fn page(&self, path: &str, query: &str, limit: &mut u32) -> Result<Value, ApiError> {
        loop {
            let target = format!("{path}?limit={limit}{query}");
            match self
                .answer(Method::GET, &target, None, self.cfg.max_page)
                .await
            {
                Ok(page) => return Ok(page),
                Err(Unsent::TooLarge(_)) if *limit > 1 => *limit /= 2,
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// One object by its path, for what the kind reads beside pods (the
    /// content namespace's own object, for `check`).
    pub async fn get_object(&self, target: &str) -> Result<Value, ApiError> {
        self.object(Method::GET, target, None).await
    }

    /// Asks the API what the account itself may do: a
    /// `SelfSubjectAccessReview`, which every authenticated account may
    /// create by default and which makes nothing. The answered object.
    pub async fn review(&self, review: &Value) -> Result<Value, ApiError> {
        self.object(
            Method::POST,
            "/apis/authorization.k8s.io/v1/selfsubjectaccessreviews",
            Some(review),
        )
        .await
    }

    /// Who the token is for: a `SelfSubjectReview` (C84), which every
    /// authenticated account may create and which makes nothing. The
    /// account's user name.
    pub async fn who_am_i(&self) -> Result<String, ApiError> {
        let review = json!({
            "apiVersion": "authentication.k8s.io/v1",
            "kind": "SelfSubjectReview",
        });
        let answered = self
            .object(
                Method::POST,
                "/apis/authentication.k8s.io/v1/selfsubjectreviews",
                Some(&review),
            )
            .await?;
        answered
            .pointer("/status/userInfo/username")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                ApiError::Transport("the review of the account named no user".to_owned())
            })
    }

    /// The API's clock against the Hub's (C84): the version is asked for,
    /// and the answer's `Date` kept with the Hub's times around the
    /// request.
    pub async fn clock(&self) -> Result<Clock, ApiError> {
        let sent = std::time::SystemTime::now();
        let (status, bytes, date) = self
            .send_dated(Method::GET, "/version", None, self.cfg.max_object)
            .await?;
        let received = std::time::SystemTime::now();
        if !(200..300).contains(&status) {
            return Err(ApiError::of_status(status, &bytes));
        }
        Ok(Clock {
            sent,
            received,
            date: date.as_deref().and_then(parse_http_date),
        })
    }

    /// Creates a pod and answers it as admitted. With `dry_run` nothing is
    /// kept: admission runs all the same (U-E6).
    pub async fn create_pod(&self, pod: &Value, dry_run: bool) -> Result<Value, ApiError> {
        let mut target = self.pods_path();
        if dry_run {
            target.push_str("?dryRun=All");
        }
        // C96 (3): the pod carries this Hub's epoch, which the chart's
        // policy compares with the floor. The object the row records is
        // the one that was planned; this annotation is no difference of
        // C28 (`compare`).
        match self.epoch.get() {
            Some(epoch) => {
                let stamped = super::fence::stamped(pod, epoch);
                self.object(Method::POST, &target, Some(&stamped)).await
            }
            None => self.object(Method::POST, &target, Some(pod)).await,
        }
    }

    /// A dry-run create of `pod` with exactly the epoch `epoch` in its
    /// annotation (none when `None`): what `check` asks of the fence at
    /// the API (6.4-J). Nothing is kept.
    pub async fn dry_run_as(&self, pod: &Value, epoch: Option<i64>) -> Result<Value, ApiError> {
        let target = format!("{}?dryRun=All", self.pods_path());
        match epoch {
            Some(epoch) => {
                let stamped = super::fence::stamped(pod, epoch);
                self.object(Method::POST, &target, Some(&stamped)).await
            }
            None => self.object(Method::POST, &target, Some(pod)).await,
        }
    }

    /// Claims the pod `name` for the epoch `epoch` (C96 (3)): a merge
    /// patch of the epoch annotation and a new claim value, made only if
    /// the pod still has the `resourceVersion` it was read with. The
    /// pod as patched, with the version a delete is conditioned on.
    pub async fn claim_pod(
        &self,
        name: &str,
        epoch: i64,
        claim: &str,
        version: &str,
    ) -> Result<Value, ApiError> {
        let target = format!("{}/{}", self.pods_path(), encode(name));
        let patch = super::fence::claim_patch(epoch, claim, version);
        self.object(Method::PATCH, &target, Some(&patch)).await
    }

    /// Deletes the pod if its UID is `uid` and its `resourceVersion` is
    /// `version`: whatever changed the pod since it was read, the delete
    /// is refused as [`Refusal::Conflict`] (C96 (3)).
    pub async fn delete_pod_at(
        &self,
        name: &str,
        uid: Option<&str>,
        version: Option<&str>,
    ) -> Result<(), ApiError> {
        let target = format!("{}/{}", self.pods_path(), encode(name));
        let mut options = json!({ "apiVersion": "v1", "kind": "DeleteOptions" });
        let mut preconditions = serde_json::Map::new();
        if let Some(uid) = uid {
            preconditions.insert("uid".to_owned(), json!(uid));
        }
        if let Some(version) = version {
            preconditions.insert("resourceVersion".to_owned(), json!(version));
        }
        if !preconditions.is_empty() {
            options["preconditions"] = Value::Object(preconditions);
        }
        let (status, bytes) = self
            .send(Method::DELETE, &target, Some(&options), self.cfg.max_object)
            .await?;
        if (200..300).contains(&status) || (status == 404 && pod_not_found(&bytes, name)) {
            return Ok(());
        }
        Err(not_the_pods_word(ApiError::of_status(status, &bytes)))
    }

    fn config_map_path(&self, name: &str) -> String {
        format!(
            "/api/v1/namespaces/{}/configmaps/{}",
            encode(&self.cfg.namespace),
            encode(name)
        )
    }

    /// The floor ConfigMap of the content namespace (C96 (3)).
    pub async fn get_floor(&self, name: &str) -> Result<Value, ApiError> {
        self.object(Method::GET, &self.config_map_path(name), None)
            .await
    }

    /// Raises the floor to `to` on the ConfigMap as it was read: refused
    /// as a conflict when it changed since.
    pub async fn raise_floor(&self, name: &str, to: i64, version: &str) -> Result<(), ApiError> {
        let patch = super::fence::floor_patch(to, version);
        self.object(Method::PATCH, &self.config_map_path(name), Some(&patch))
            .await
            .map(drop)
    }

    /// The pod of that name, or `None` when the API says there is none.
    ///
    /// "None" is positive evidence (C35, C71 (1)): only a `404` whose body
    /// is the API's own `Status` with the reason `NotFound` for the kind
    /// `pods` (and, where it names one, this pod's name). A bare `404`, as
    /// a proxy in front of the API or a wrong path gives, is no answer.
    pub async fn get_pod(&self, name: &str) -> Result<Option<Value>, ApiError> {
        let target = format!("{}/{}", self.pods_path(), encode(name));
        let (status, bytes) = self
            .send(Method::GET, &target, None, self.cfg.max_object)
            .await?;
        if (200..300).contains(&status) {
            return Ok(Some(
                serde_json::from_slice(&bytes)
                    .map_err(|e| transport("the answer is not an object", e))?,
            ));
        }
        if status == 404 && pod_not_found(&bytes, name) {
            return Ok(None);
        }
        Err(not_the_pods_word(ApiError::of_status(status, &bytes)))
    }

    /// Deletes the pod if its UID is `uid`. A pod that is not there is
    /// deleted already; one of another UID is refused as
    /// [`Refusal::Conflict`] and stays.
    pub async fn delete_pod(&self, name: &str, uid: Option<&str>) -> Result<(), ApiError> {
        let target = format!("{}/{}", self.pods_path(), encode(name));
        let mut options = json!({ "apiVersion": "v1", "kind": "DeleteOptions" });
        if let Some(uid) = uid {
            options["preconditions"] = json!({ "uid": uid });
        }
        // As for `get_pod`: only the API's own Status about this pod says
        // it is not there; another 404 (a proxy's page, a Status about
        // something else) is no answer, and the pod is not deleted.
        let (status, bytes) = self
            .send(Method::DELETE, &target, Some(&options), self.cfg.max_object)
            .await?;
        if (200..300).contains(&status) || (status == 404 && pod_not_found(&bytes, name)) {
            return Ok(());
        }
        Err(not_the_pods_word(ApiError::of_status(status, &bytes)))
    }

    /// A list, page by page. `Err` when the first page failed; a later
    /// page that fails, or a continuation refused as expired, gives a
    /// list that is not complete. Neither is an empty list.
    pub async fn list(&self, path: &str, query: &str) -> Result<Listed, ApiError> {
        self.list_pages(path, query, MAX_PAGES).await
    }

    /// The same, reading at most `max_pages` pages.
    async fn list_pages(
        &self,
        path: &str,
        query: &str,
        max_pages: u32,
    ) -> Result<Listed, ApiError> {
        let mut listed = Listed {
            items: Vec::new(),
            complete: false,
            version: None,
            pages: 0,
            why: None,
        };
        let mut next: Option<String> = None;
        let first = self.cfg.page.max(1);
        let mut limit = first;
        // The cap is on what is read, not on how it is cut: after a page
        // was halved the pages that follow are smaller, and as many more
        // of them are allowed.
        while listed.pages < max_pages.saturating_mul(first / limit.max(1)) {
            let mut rest = String::new();
            if !query.is_empty() {
                rest.push('&');
                rest.push_str(query);
            }
            if let Some(token) = &next {
                rest.push_str("&continue=");
                rest.push_str(&encode(token));
            }
            let page = match self.page(path, &rest, &mut limit).await {
                Ok(page) => page,
                Err(e) if listed.pages == 0 => return Err(e),
                Err(e) => {
                    listed.why = Some(e.to_string());
                    return Ok(listed);
                }
            };
            listed.pages += 1;
            let is_list = page
                .get("kind")
                .and_then(Value::as_str)
                .is_some_and(|k| k.ends_with("List"));
            let items = match page.get("items") {
                Some(Value::Array(items)) if is_list => items.clone(),
                Some(Value::Null) | None if is_list => Vec::new(),
                _ => {
                    let why = ApiError::Transport("the answer is not a list".into());
                    if listed.pages == 1 {
                        return Err(why);
                    }
                    listed.why = Some(why.to_string());
                    return Ok(listed);
                }
            };
            listed.items.extend(items);
            if listed.version.is_none() {
                listed.version = page
                    .pointer("/metadata/resourceVersion")
                    .and_then(Value::as_str)
                    .filter(|v| !v.is_empty())
                    .map(str::to_owned);
            }
            next = page
                .pointer("/metadata/continue")
                .and_then(Value::as_str)
                .filter(|c| !c.is_empty())
                .map(str::to_owned);
            if next.is_none() {
                listed.complete = true;
                return Ok(listed);
            }
        }
        listed.why = Some(format!(
            "the list has more than {max_pages} pages of {first} items"
        ));
        Ok(listed)
    }

    /// The pods that match a label selector.
    pub async fn list_pods(&self, selector: &str) -> Result<Listed, ApiError> {
        let query = if selector.is_empty() {
            String::new()
        } else {
            format!("labelSelector={}", encode(selector))
        };
        self.list(&self.pods_path(), &query).await
    }

    /// The events of one pod: why it did not start. At most
    /// [`EVENT_PAGES`] pages are read: the kubelet folds an event that
    /// repeats into one with a count, so a pod has few, and a list that is
    /// longer is answered as not complete, which says nothing.
    pub async fn pod_events(&self, name: &str, uid: &str) -> Result<Listed, ApiError> {
        let path = format!("/api/v1/namespaces/{}/events", encode(&self.cfg.namespace));
        let fields =
            format!("involvedObject.kind=Pod,involvedObject.name={name},involvedObject.uid={uid}");
        let query = format!("fieldSelector={}", encode(&fields));
        self.list_pages(&path, &query, EVENT_PAGES).await
    }

    /// The cluster's version, as it names itself (`v1.37.3+k3s1`).
    pub async fn version(&self) -> Result<String, ApiError> {
        let answer = self.object(Method::GET, "/version", None).await?;
        answer
            .get("gitVersion")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| ApiError::Transport("the answer names no version".into()))
    }

    /// A watch of the pods that match a selector, from a list's version,
    /// with bookmarks. An HTTP `410` is the first form of "too old"
    /// ([`ApiError::is_expired`]).
    pub async fn watch_pods(&self, selector: &str, version: &str) -> Result<WatchStream, ApiError> {
        let mut target = format!(
            "{}?watch=1&allowWatchBookmarks=true&timeoutSeconds={}&resourceVersion={}",
            self.pods_path(),
            self.cfg.watch_seconds,
            encode(version)
        );
        if !selector.is_empty() {
            target.push_str("&labelSelector=");
            target.push_str(&encode(selector));
        }
        let prepared = self.prepare().await?;
        let open = async {
            let mut conn = self.connect(&prepared).await?;
            let request = Self::request(&prepared, &Method::GET, &target, None)?;
            let response = conn
                .sender
                .send_request(request)
                .await
                .map_err(|e| transport("the watch failed", e))?;
            let status = response.status().as_u16();
            if status == 401 {
                self.unauthorized(&prepared);
            }
            if status != 200 {
                let body = read_body(response.into_body(), self.cfg.max_object).await?;
                return Err(ApiError::of_status(status, &body));
            }
            Ok(WatchStream {
                body: response.into_body(),
                buffer: Vec::new(),
                idle: Duration::from_secs(u64::from(self.cfg.watch_seconds) + 30),
                _conn: conn,
            })
        };
        match tokio::time::timeout(self.cfg.request_timeout, open).await {
            Ok(result) => result,
            Err(_) => Err(ApiError::Transport("the watch did not open in time".into())),
        }
    }
}

/// An open watch: one event after another, until the API ends it.
pub struct WatchStream {
    body: Incoming,
    buffer: Vec<u8>,
    idle: Duration,
    _conn: Conn,
}

impl WatchStream {
    /// The next event. `Ok(None)`: the API ended the watch at its time
    /// limit, and the next one starts from the last version seen.
    pub async fn next(&mut self) -> Result<Option<WatchEvent>, ApiError> {
        loop {
            if let Some(end) = self.buffer.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = self.buffer.drain(..=end).collect();
                let line = line.trim_ascii();
                if line.is_empty() {
                    continue;
                }
                return event_of(line).map(Some);
            }
            if self.buffer.len() > MAX_EVENT {
                return Err(ApiError::Transport(
                    "an event of the watch is too large".into(),
                ));
            }
            let frame = match tokio::time::timeout(self.idle, self.body.frame()).await {
                Err(_) => return Err(ApiError::Transport("the watch went silent".into())),
                Ok(None) => {
                    // The end, with or without a last line break.
                    let rest = std::mem::take(&mut self.buffer);
                    let rest = rest.trim_ascii();
                    if rest.is_empty() {
                        return Ok(None);
                    }
                    return event_of(rest).map(Some);
                }
                Ok(Some(frame)) => frame.map_err(|e| transport("the watch was cut", e))?,
            };
            if let Some(data) = frame.data_ref() {
                self.buffer.extend_from_slice(data);
            }
        }
    }
}

/// One line of a watch as its event.
fn event_of(line: &[u8]) -> Result<WatchEvent, ApiError> {
    let event: Value =
        serde_json::from_slice(line).map_err(|e| transport("an event cannot be read", e))?;
    let object = event.get("object").cloned().unwrap_or(Value::Null);
    match event.get("type").and_then(Value::as_str) {
        Some("ADDED") => Ok(WatchEvent::Added(object)),
        Some("MODIFIED") => Ok(WatchEvent::Modified(object)),
        Some("DELETED") => Ok(WatchEvent::Deleted(object)),
        Some("BOOKMARK") => object
            .pointer("/metadata/resourceVersion")
            .and_then(Value::as_str)
            .map(|v| WatchEvent::Bookmark(v.to_owned()))
            .ok_or_else(|| ApiError::Transport("a bookmark names no version".into())),
        Some("ERROR") => {
            let status = object
                .get("code")
                .and_then(Value::as_u64)
                .and_then(|c| u16::try_from(c).ok())
                .unwrap_or(500);
            let reason = object.get("reason").and_then(Value::as_str).unwrap_or("");
            let message = object.get("message").and_then(Value::as_str).unwrap_or("");
            if status == 410 || matches!(reason, "Expired" | "Gone") {
                Ok(WatchEvent::TooOld(message.to_owned()))
            } else {
                Err(ApiError::Refused {
                    refusal: Refusal::classify(status, reason, message),
                    status,
                    reason: reason.to_owned(),
                    message: message.to_owned(),
                })
            }
        }
        other => Err(ApiError::Transport(format!(
            "an event of an unknown type: {}",
            other.unwrap_or("none")
        ))),
    }
}

/// What following the pods gives, one step at a time.
#[derive(Clone, Debug)]
pub enum WatchStep {
    /// A complete list: exactly the pods the cluster holds. Only this
    /// says that a pod which is not in it is gone.
    Listed(Vec<Pod>),
    /// A pod was made or changed.
    Changed(Pod),
    /// The cluster says this pod was deleted.
    Deleted(Pod),
    /// Nothing is known now: a list was cut or failed, or the watch
    /// broke. Nothing is closed, replaced or deleted on it (C35); the next
    /// step tries again after a wait.
    Unknown(String),
}

enum Following {
    List,
    Watch {
        version: String,
        stream: Option<WatchStream>,
    },
}

/// The pods of one selector, followed: a complete list, then the changes
/// after it. When the API says the version is too old, in either form, it
/// starts again from a list, and says nothing of any pod until that list
/// is complete (C60). A watch that fails otherwise is opened again from
/// the last version seen; after [`WATCH_FAILURES`] failures in a row it
/// starts again from a list too.
pub struct PodWatch {
    client: Arc<ApiClient>,
    selector: String,
    agent_port: u16,
    state: Following,
    /// The wait before the next try, after a failure.
    wait: Option<Duration>,
    /// How many lists were asked for: the first, and one for each restart.
    lists: u32,
    /// How many times in a row the watch failed with no event between.
    failures: u32,
}

impl PodWatch {
    pub fn new(client: Arc<ApiClient>, selector: &str, agent_port: u16) -> PodWatch {
        PodWatch {
            client,
            selector: selector.to_owned(),
            agent_port,
            state: Following::List,
            wait: None,
            lists: 0,
            failures: 0,
        }
    }

    /// How many lists were asked for so far.
    pub fn lists(&self) -> u32 {
        self.lists
    }

    fn failed(&mut self) {
        let cfg = self.client.config();
        self.wait = Some(match self.wait {
            None => cfg.retry,
            Some(w) => (w * 2).min(cfg.retry_max),
        });
    }

    /// A watch failed in a way that is not "too old". It is opened again
    /// from the last version seen, and after [`WATCH_FAILURES`] in a row
    /// the pods are listed instead.
    fn watch_failed(&mut self) {
        self.failed();
        self.failures += 1;
        if self.failures >= WATCH_FAILURES {
            self.failures = 0;
            self.state = Following::List;
        } else if let Following::Watch { stream, .. } = &mut self.state {
            *stream = None;
        }
    }

    async fn pause(&mut self) {
        if let Some(wait) = self.wait {
            tokio::time::sleep(wait).await;
        }
    }

    /// The next step. It waits as long as nothing happens.
    pub async fn next(&mut self) -> WatchStep {
        loop {
            match &mut self.state {
                Following::List => {
                    self.pause().await;
                    self.lists += 1;
                    let listed = match self.client.list_pods(&self.selector).await {
                        Ok(listed) => listed,
                        Err(e) => {
                            self.failed();
                            return WatchStep::Unknown(e.to_string());
                        }
                    };
                    let pods: Option<Vec<Pod>> = listed
                        .items
                        .iter()
                        .map(|o| pod_of(o, self.agent_port))
                        .collect();
                    match (listed.complete, listed.version, pods) {
                        (true, Some(version), Some(pods)) => {
                            self.wait = None;
                            self.state = Following::Watch {
                                version,
                                stream: None,
                            };
                            return WatchStep::Listed(pods);
                        }
                        (false, _, _) => {
                            self.failed();
                            return WatchStep::Unknown(format!(
                                "the list of pods is not complete: {}",
                                listed.why.unwrap_or_default()
                            ));
                        }
                        _ => {
                            self.failed();
                            return WatchStep::Unknown(
                                "the list of pods cannot be read".to_owned(),
                            );
                        }
                    }
                }
                Following::Watch { version, stream } => {
                    if stream.is_none() {
                        let version = version.clone();
                        self.pause().await;
                        match self.client.watch_pods(&self.selector, &version).await {
                            Ok(opened) => {
                                if let Following::Watch { stream, .. } = &mut self.state {
                                    *stream = Some(opened);
                                }
                            }
                            // The first form of "too old". The list
                            // follows after the shortest wait, so that an
                            // API that answers every watch this way is
                            // not asked without pause.
                            Err(e) if e.is_expired() => {
                                self.wait = Some(self.client.config().retry);
                                self.failures = 0;
                                self.state = Following::List;
                            }
                            Err(e) => {
                                self.watch_failed();
                                return WatchStep::Unknown(e.to_string());
                            }
                        }
                        continue;
                    }
                    let Some(open) = stream.as_mut() else {
                        continue;
                    };
                    let event = open.next().await;
                    let seen = |object: &Value| {
                        object
                            .pointer("/metadata/resourceVersion")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    };
                    match event {
                        Ok(Some(WatchEvent::Bookmark(v))) => {
                            *version = v;
                            self.wait = None;
                            self.failures = 0;
                        }
                        Ok(Some(
                            WatchEvent::Added(object)
                            | WatchEvent::Modified(object)
                            | WatchEvent::Deleted(object),
                        )) if pod_of(&object, self.agent_port).is_none() => {
                            // An event that names no pod: what follows it
                            // cannot be trusted, so the list is read again.
                            self.wait = Some(self.client.config().retry);
                            self.failures = 0;
                            self.state = Following::List;
                        }
                        Ok(Some(WatchEvent::Added(object) | WatchEvent::Modified(object))) => {
                            if let Some(v) = seen(&object) {
                                *version = v;
                            }
                            self.wait = None;
                            self.failures = 0;
                            if let Some(pod) = pod_of(&object, self.agent_port) {
                                return WatchStep::Changed(pod);
                            }
                        }
                        Ok(Some(WatchEvent::Deleted(object))) => {
                            if let Some(v) = seen(&object) {
                                *version = v;
                            }
                            self.wait = None;
                            self.failures = 0;
                            if let Some(pod) = pod_of(&object, self.agent_port) {
                                return WatchStep::Deleted(pod);
                            }
                        }
                        // The second form of "too old".
                        Ok(Some(WatchEvent::TooOld(_))) => {
                            self.wait = Some(self.client.config().retry);
                            self.failures = 0;
                            self.state = Following::List;
                        }
                        // The API's own time limit: watch again from the
                        // last version, after the shortest wait.
                        Ok(None) => {
                            *stream = None;
                            self.wait = Some(self.client.config().retry);
                            // A clean end is no failure: the count of
                            // failures in a row starts over.
                            self.failures = 0;
                        }
                        // Cut, silent, or an `ERROR` that is not `410`.
                        Err(e) => {
                            self.watch_failed();
                            return WatchStep::Unknown(e.to_string());
                        }
                    }
                }
            }
        }
    }
}
