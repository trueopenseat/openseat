//! What the tests of the proxy share: an instance that speaks HTTP and
//! WebSocket on a Unix socket, a source of slots that counts them, a
//! scripted access decider, and a real HTTP server around the service.

#![allow(dead_code)]

use openseat_dispatch::{Refusal, Request, Wait};
use openseat_proxy::framing::Guarded;
use openseat_proxy::{
    BoxIo, ConnInfo, Grant, ProxyConfig, ProxyService, Resolved, Slot, Slots, SpaceResolver,
    SpaceRoute,
};
use openseat_types::error::{Error, ErrorCode};
use openseat_types::id::{
    AddressId, ContentSessionId, InstanceId, SpaceId, SpaceName, TokenId, UserId,
};
use openseat_types::plan::SlotUnit;
use openseat_types::ports::{
    AccessDecider, AccessDecision, AuthCode, ContentSessionGrant, ContentSessionStart,
    ContentSessionValue, Credential, HostSessionGrant, OutputLocator, Place, PortFuture,
    RedirectUrl, ReturnPath, SessionScope, SignPurpose, Signer, StateValue, StaticContent,
    TokenValue, Viewer, Visitor,
};
use openseat_types::settings::Identity;
use std::collections::{HashMap, HashSet};
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UnixListener, UnixStream};

pub const DOMAIN: &str = "apps.example.com";

// ---------------------------------------------------------------------------
// The instance.

/// One request as the instance received it.
#[derive(Clone, Debug)]
pub struct Seen {
    /// The request line and headers, as sent.
    pub head: String,
    pub body: Vec<u8>,
}

impl Seen {
    pub fn header(&self, name: &str) -> Option<String> {
        let mut found = self.headers(name);
        assert!(found.len() <= 1, "{name} was sent {} times", found.len());
        found.pop()
    }

    pub fn headers(&self, name: &str) -> Vec<String> {
        self.head
            .lines()
            .skip(1)
            .filter_map(|line| line.split_once(':'))
            .filter(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.trim().to_owned())
            .collect()
    }

    pub fn request_line(&self) -> &str {
        self.head.lines().next().unwrap_or("")
    }
}

/// A fake application on a Unix socket. What it does depends on the path:
///
/// * `/slow`: answers after ten seconds.
/// * `/die-early`: closes the connection without answering.
/// * `/die-late`: promises 100 bytes, sends 10 and closes.
/// * `/stream`: sends one chunk and then keeps the response open.
/// * `/cookies`: sets cookies and headers an application should not.
/// * `/go?<location>`: redirects to that location, as it is written.
/// * a WebSocket upgrade: echoes every data frame.
/// * anything else: `200` with the body `hello from <name>`.
pub struct Upstream {
    pub name: String,
    pub socket: PathBuf,
    pub seen: Arc<Mutex<Vec<Seen>>>,
    /// Pongs the WebSocket handler received.
    pub pongs: Arc<AtomicUsize>,
    /// Connections that are open now.
    pub open: Arc<AtomicUsize>,
}

impl Upstream {
    pub fn start(dir: &Path, name: &str) -> Self {
        let socket = dir.join(format!("{name}.sock"));
        let listener = UnixListener::bind(&socket).unwrap();
        let upstream = Self {
            name: name.to_owned(),
            socket,
            seen: Arc::default(),
            pongs: Arc::default(),
            open: Arc::default(),
        };
        let (seen, pongs, open) = (
            upstream.seen.clone(),
            upstream.pongs.clone(),
            upstream.open.clone(),
        );
        let name = name.to_owned();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let (seen, pongs, open, name) =
                    (seen.clone(), pongs.clone(), open.clone(), name.clone());
                tokio::spawn(async move {
                    open.fetch_add(1, Ordering::SeqCst);
                    let _ = serve_instance(stream, &name, &seen, &pongs).await;
                    open.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        upstream
    }

    pub fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    pub fn last(&self) -> Seen {
        self.seen().pop().expect("the instance received a request")
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Reads one request: its head, and its body by `Content-Length` or
/// chunked coding.
async fn read_request(stream: &mut UnixStream) -> io::Result<Option<Seen>> {
    let mut buf = Vec::new();
    let end = loop {
        if let Some(end) = find(&buf, b"\r\n\r\n") {
            break end + 4;
        }
        let mut chunk = [0u8; 4096];
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..end]).into_owned();
    let mut rest = buf[end..].to_vec();
    let seen = Seen {
        head: head.clone(),
        body: Vec::new(),
    };
    let body = if let Some(length) = seen.header("content-length") {
        let length: usize = length.parse().unwrap();
        while rest.len() < length {
            let mut chunk = [0u8; 4096];
            let n = stream.read(&mut chunk).await?;
            if n == 0 {
                break;
            }
            rest.extend_from_slice(&chunk[..n]);
        }
        rest
    } else if seen.header("transfer-encoding").is_some() {
        let mut body = Vec::new();
        loop {
            let line_end = loop {
                if let Some(at) = find(&rest, b"\r\n") {
                    break at;
                }
                let mut chunk = [0u8; 4096];
                let n = stream.read(&mut chunk).await?;
                if n == 0 {
                    return Ok(None);
                }
                rest.extend_from_slice(&chunk[..n]);
            };
            let size =
                usize::from_str_radix(std::str::from_utf8(&rest[..line_end]).unwrap().trim(), 16)
                    .unwrap();
            rest.drain(..line_end + 2);
            while rest.len() < size + 2 {
                let mut chunk = [0u8; 4096];
                let n = stream.read(&mut chunk).await?;
                if n == 0 {
                    return Ok(None);
                }
                rest.extend_from_slice(&chunk[..n]);
            }
            if size == 0 {
                break;
            }
            body.extend_from_slice(&rest[..size]);
            rest.drain(..size + 2);
        }
        body
    } else {
        Vec::new()
    };
    Ok(Some(Seen { head, body }))
}

async fn serve_instance(
    mut stream: UnixStream,
    name: &str,
    seen: &Mutex<Vec<Seen>>,
    pongs: &AtomicUsize,
) -> io::Result<()> {
    let Some(request) = read_request(&mut stream).await? else {
        return Ok(());
    };
    seen.lock().unwrap().push(request.clone());
    let path = request
        .request_line()
        .split(' ')
        .nth(1)
        .unwrap_or("/")
        .to_owned();
    if request
        .header("upgrade")
        .is_some_and(|u| u.eq_ignore_ascii_case("websocket"))
    {
        if path == "/no-ws" {
            stream
                .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 5\r\n\r\nno ws")
                .await?;
            return Ok(());
        }
        stream
            .write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\
                  Connection: Upgrade\r\nSec-WebSocket-Accept: test-accept\r\n\r\n",
            )
            .await?;
        return echo_frames(stream, pongs).await;
    }
    // `/go?<location>`: a redirect to exactly that location.
    if let Some(location) = path.strip_prefix("/go?") {
        let answer =
            format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\n\r\n");
        return stream.write_all(answer.as_bytes()).await;
    }
    match path.as_str() {
        "/slow" => {
            if closed_within(&mut stream, Duration::from_secs(10)).await {
                return Ok(());
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nlate")
                .await
        }
        "/die-early" => Ok(()),
        "/die-late" => {
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n0123456789")
                .await
        }
        "/stream" => {
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nfirst\r\n")
                .await?;
            // Keeps the response open until the proxy closes the
            // connection.
            let mut rest = [0u8; 64];
            while stream.read(&mut rest).await? > 0 {}
            Ok(())
        }
        "/slow-body" => {
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nfirst\r\n")
                .await?;
            closed_within(&mut stream, Duration::from_secs(10)).await;
            Ok(())
        }
        // What an application may answer with that reaches beyond its
        // own path on a host it shares.
        "/beyond" => {
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\
                      Set-Cookie: __Host-app=1; Path=/; Secure\r\n\
                      Set-Cookie: __host-lower=1; Path=/; Secure\r\n\
                      Set-Cookie: kept=1; Path=/\r\n\
                      Clear-Site-Data: \"cookies\", \"storage\"\r\n\
                      Content-Location: /report.json\r\n\
                      Refresh: 5; url=/next\r\n\
                      Link: </style.css>; rel=preload; as=style, <https://cdn.example/x.js>; rel=preload\r\n\
                      Link: </s/sales/app.js>; rel=preload; title=\"a <b>\"\r\n\r\nok",
                )
                .await
        }
        // `/balancer-cookies`: sets cookies named as `SERVERID`, with and
        // without a domain, and one that is not.
        "/balancer-cookies" => {
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\
                      Set-Cookie: SERVERID=evil; Path=/\r\n\
                      Set-Cookie: SERVERID=evil; Domain=apps.example.com; Path=/\r\n\
                      Set-Cookie: __Host-SERVERID=evil; Path=/; Secure\r\n\
                      Set-Cookie: SERVERIDX=kept\r\n\
                      Set-Cookie: other=kept\r\n\r\nok",
                )
                .await
        }
        "/cookies" => {
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\
                      Set-Cookie: app=1; Domain=apps.example.com; Path=/; HttpOnly\r\n\
                      Set-Cookie: plain=2\r\n\
                      Set-Cookie: __Host-openseat_content=stolen; Path=/; Secure\r\n\
                      Set-Cookie: openseat_route=stolen\r\n\
                      Set-Cookie: __Secure-openseat_route_0123=stolen; Path=/\r\n\
                      Service-Worker-Allowed: /\r\n\
                      X-OpenSeat-Request-Id: forged\r\n\
                      X-OpenSeat-User: forged\r\n\
                      Connection: close, X-Private\r\n\
                      X-Private: secret\r\n\
                      Keep-Alive: timeout=5\r\n\
                      X-App: kept\r\n\r\nok",
                )
                .await
        }
        _ => {
            let body = if request.body.is_empty() {
                format!("hello from {name}")
            } else {
                format!("{name} got {}", String::from_utf8_lossy(&request.body))
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await
        }
    }
}

/// Waits for the time to pass. Returns early, with `true`, when the proxy
/// closes the connection.
async fn closed_within(stream: &mut UnixStream, time: Duration) -> bool {
    let mut rest = [0u8; 64];
    let closed = async { while matches!(stream.read(&mut rest).await, Ok(n) if n > 0) {} };
    tokio::time::timeout(time, closed).await.is_ok()
}

/// One WebSocket frame: its opcode and its payload, unmasked.
pub async fn read_frame<R: AsyncReadExt + Unpin>(io: &mut R) -> io::Result<(u8, Vec<u8>)> {
    let mut head = [0u8; 2];
    io.read_exact(&mut head).await?;
    let length = match head[1] & 0x7f {
        126 => {
            let mut b = [0u8; 2];
            io.read_exact(&mut b).await?;
            u64::from(u16::from_be_bytes(b))
        }
        127 => {
            let mut b = [0u8; 8];
            io.read_exact(&mut b).await?;
            u64::from_be_bytes(b)
        }
        short => u64::from(short),
    };
    let mut mask = [0u8; 4];
    let masked = head[1] & 0x80 != 0;
    if masked {
        io.read_exact(&mut mask).await?;
    }
    let mut payload = vec![0u8; length as usize];
    io.read_exact(&mut payload).await?;
    if masked {
        for (i, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[i % 4];
        }
    }
    Ok((head[0] & 0x0f, payload))
}

/// A frame as bytes. A client masks its frames; a server does not.
pub fn frame(opcode: u8, payload: &[u8], masked: bool) -> Vec<u8> {
    let mask_bit = if masked { 0x80 } else { 0 };
    let mut out = vec![0x80 | opcode];
    if payload.len() < 126 {
        out.push(mask_bit | payload.len() as u8);
    } else if payload.len() < 65536 {
        out.push(mask_bit | 126);
        out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    } else {
        out.push(mask_bit | 127);
        out.extend_from_slice(&(payload.len() as u64).to_be_bytes());
    }
    if masked {
        let mask = [0x11, 0x22, 0x33, 0x44];
        out.extend_from_slice(&mask);
        out.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
    } else {
        out.extend_from_slice(payload);
    }
    out
}

async fn echo_frames(mut stream: UnixStream, pongs: &AtomicUsize) -> io::Result<()> {
    loop {
        let (opcode, payload) = read_frame(&mut stream).await?;
        match opcode {
            0x8 => {
                stream.write_all(&frame(0x8, &payload, false)).await?;
                return Ok(());
            }
            0xA => {
                pongs.fetch_add(1, Ordering::SeqCst);
            }
            opcode => stream.write_all(&frame(opcode, &payload, false)).await?,
        }
    }
}

// ---------------------------------------------------------------------------
// Slots.

/// What the stub answers to the next `acquire`.
#[derive(Clone)]
pub enum Plan {
    Grant {
        socket: PathBuf,
        /// The routing value of a session this request begins.
        routing: Option<String>,
    },
    Wait,
    Refuse(ErrorCode),
    /// Another node holds the space: its name.
    Held(String),
}

type Planner = Box<dyn FnMut(&Request) -> Plan + Send>;

/// A source of slots that counts what is held.
pub struct StubSlots {
    planner: Mutex<Planner>,
    pub held: Arc<AtomicUsize>,
    pub granted: AtomicUsize,
    pub activity: Arc<AtomicUsize>,
    pub requests: Mutex<Vec<(SpaceId, Request)>>,
}

impl StubSlots {
    pub fn new(planner: impl FnMut(&Request) -> Plan + Send + 'static) -> Arc<Self> {
        Arc::new(Self {
            planner: Mutex::new(Box::new(planner)),
            held: Arc::default(),
            granted: AtomicUsize::new(0),
            activity: Arc::default(),
            requests: Mutex::default(),
        })
    }

    /// Always the same instance.
    pub fn always(socket: &Path) -> Arc<Self> {
        let socket = socket.to_owned();
        Self::new(move |_| Plan::Grant {
            socket: socket.clone(),
            routing: None,
        })
    }

    pub fn held(&self) -> usize {
        self.held.load(Ordering::SeqCst)
    }

    pub fn last_request(&self) -> Request {
        self.requests.lock().unwrap().last().unwrap().1.clone()
    }
}

struct StubSlot {
    instance: InstanceId,
    socket: PathBuf,
    routing: Option<String>,
    held: Arc<AtomicUsize>,
    activity: Arc<AtomicUsize>,
}

impl Slot for StubSlot {
    fn instance_id(&self) -> &InstanceId {
        &self.instance
    }

    fn routing_value(&self) -> Option<&str> {
        self.routing.as_deref()
    }

    fn activity(&self) {
        self.activity.fetch_add(1, Ordering::SeqCst);
    }

    fn connect(&self) -> PortFuture<'_, io::Result<BoxIo>> {
        Box::pin(async move {
            let stream = UnixStream::connect(&self.socket).await?;
            Ok(Box::new(stream) as BoxIo)
        })
    }
}

impl Drop for StubSlot {
    fn drop(&mut self) {
        self.held.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Slots for StubSlots {
    fn acquire(&self, space: SpaceId, request: Request) -> PortFuture<'_, Grant> {
        Box::pin(async move {
            let plan = (self.planner.lock().unwrap())(&request);
            self.requests.lock().unwrap().push((space, request));
            match plan {
                Plan::Grant { socket, routing } => {
                    self.held.fetch_add(1, Ordering::SeqCst);
                    self.granted.fetch_add(1, Ordering::SeqCst);
                    Grant::Granted(Box::new(StubSlot {
                        instance: InstanceId::new(),
                        socket,
                        routing,
                        held: self.held.clone(),
                        activity: self.activity.clone(),
                    }))
                }
                Plan::Wait => Grant::Wait(Wait {
                    retry_after: Duration::from_secs(2),
                }),
                Plan::Held(name) => Grant::Refused(Refusal {
                    code: ErrorCode::NodeSpaceElsewhere,
                    message: format!("the space is held by the node `{name}`"),
                    holder: Some(name),
                    retry_after: Duration::from_secs(2),
                }),
                Plan::Refuse(code) => Grant::Refused(Refusal {
                    code,
                    message: "The space has no free slot. Try again shortly.".to_owned(),
                    holder: None,
                    retry_after: Duration::from_secs(10),
                }),
            }
        })
    }
}

// ---------------------------------------------------------------------------
// Access.

/// A signer whose output can be read back: `<label>:<hex of payload>`.
pub struct TestSigner;

impl Signer for TestSigner {
    fn sign(&self, purpose: SignPurpose, payload: &[u8]) -> String {
        let hex: String = payload.iter().map(|b| format!("{b:02x}")).collect();
        format!("{}:{hex}", purpose.label())
    }

    fn verify(&self, purpose: SignPurpose, signed: &str) -> Option<Vec<u8>> {
        let hex = signed.strip_prefix(purpose.label())?.strip_prefix(':')?;
        (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
            .collect()
    }
}

/// An access decider that follows a script.
#[derive(Default)]
pub struct Access {
    pub sessions: Mutex<HashMap<String, Viewer>>,
    pub tokens: Mutex<HashMap<String, Viewer>>,
    /// Spaces anyone may open.
    pub public: Mutex<HashSet<SpaceId>>,
    /// Who may open which space.
    pub grants: Mutex<HashSet<(UserId, SpaceId)>>,
    /// The database has been unreachable for too long.
    pub stale: AtomicBool,
    /// Flows in progress: state to (address, return path).
    pub flows: Mutex<HashMap<String, (Place, String)>>,
    /// `host` mode: a flow ends in a session of the whole content host.
    pub host_wide: AtomicBool,
    /// The user the Hub host would sign in.
    pub flow_user: Mutex<Option<(UserId, String)>>,
    /// `host` mode: the path of an address, ending in `/`. Without an
    /// entry it is taken from the flow's return path.
    pub fronts: Mutex<Vec<(Place, String)>>,
    /// Every code that was presented, with the state it came with: a
    /// real decider uses a code up when it is presented.
    pub presented: Mutex<Vec<(String, String)>>,
    /// Custom domains: in `host` mode a flow at one of them ends at the
    /// domain's own callback.
    pub domains: Mutex<Vec<Place>>,
    /// Connect keys the Hub issued (`Some(true)`), or that cannot be
    /// checked (`None`). Any other value is unknown.
    pub connect_keys: Mutex<HashMap<String, Option<bool>>>,
    /// Every value asked about as a Connect key.
    pub connect_asked: Mutex<Vec<String>>,
    counter: AtomicUsize,
}

pub const GOOD_CODE: &str = "good-code";

impl Access {
    pub fn viewer(user: UserId, name: &str, credential: Credential) -> Viewer {
        Viewer {
            user_id: user,
            name: name.to_owned(),
            groups: vec!["data-science".to_owned(), "finance".to_owned()],
            credential,
            ends_at: None,
        }
    }

    /// Makes a user who may open the space and has a content session for
    /// it. Returns the user and the session's cookie value.
    pub fn signed_in(&self, name: &str, space: SpaceId) -> (UserId, String) {
        let user = UserId::new();
        self.grants.lock().unwrap().insert((user, space));
        (user, self.session_for(user, name, space))
    }

    /// A content session at the address made from the space's name.
    pub fn session_for(&self, user: UserId, name: &str, space: SpaceId) -> String {
        self.session_with(user, name, SessionScope::Address(generated(space)))
    }

    /// A content session of the whole content host, as `host` mode has.
    pub fn host_session(&self, user: UserId, name: &str) -> String {
        self.session_with(user, name, SessionScope::Host)
    }

    pub fn session_with(&self, user: UserId, name: &str, scope: SessionScope) -> String {
        let value = format!("sess-{}", self.counter.fetch_add(1, Ordering::SeqCst));
        let credential = Credential::ContentSession {
            id: ContentSessionId::new(),
            scope,
        };
        self.sessions
            .lock()
            .unwrap()
            .insert(value.clone(), Self::viewer(user, name, credential));
        value
    }

    /// Sets when the content session or token with this value ends.
    pub fn set_end(&self, value: &str, ends_at: i64) {
        for table in [&self.sessions, &self.tokens] {
            if let Some(viewer) = table.lock().unwrap().get_mut(value) {
                viewer.ends_at = Some(ends_at);
            }
        }
    }

    pub fn token_for(&self, user: UserId, name: &str) -> String {
        let value = format!("ost_{}", self.counter.fetch_add(1, Ordering::SeqCst));
        let credential = Credential::Token { id: TokenId::new() };
        self.tokens
            .lock()
            .unwrap()
            .insert(value.clone(), Self::viewer(user, name, credential));
        value
    }
}

impl AccessDecider for Access {
    fn session<'a>(&'a self, value: &'a ContentSessionValue) -> PortFuture<'a, Option<Viewer>> {
        Box::pin(async move { self.sessions.lock().unwrap().get(value.expose()).cloned() })
    }

    fn token<'a>(&'a self, value: &'a TokenValue) -> PortFuture<'a, Option<Viewer>> {
        Box::pin(async move { self.tokens.lock().unwrap().get(value.expose()).cloned() })
    }

    fn may_open<'a>(&'a self, visitor: Visitor<'a>, at: Place) -> PortFuture<'a, AccessDecision> {
        Box::pin(async move {
            let space_id = at.space_id;
            if self.public.lock().unwrap().contains(&space_id) {
                return AccessDecision::Allow;
            }
            if self.stale.load(Ordering::SeqCst) {
                return AccessDecision::Unavailable;
            }
            let Visitor::Viewer(viewer) = visitor else {
                return AccessDecision::Deny;
            };
            if let Credential::ContentSession {
                scope: SessionScope::Address(issued_for),
                ..
            } = viewer.credential
                && issued_for != at
            {
                return AccessDecision::Deny;
            }
            if self
                .grants
                .lock()
                .unwrap()
                .contains(&(viewer.user_id, space_id))
            {
                AccessDecision::Allow
            } else {
                AccessDecision::Deny
            }
        })
    }

    fn begin_content_session<'a>(
        &'a self,
        at: Place,
        return_path: &'a ReturnPath,
    ) -> PortFuture<'a, ContentSessionStart> {
        Box::pin(async move {
            let space_id = at.space_id;
            let state = format!("state-{}", self.counter.fetch_add(1, Ordering::SeqCst));
            self.flows
                .lock()
                .unwrap()
                .insert(state.clone(), (at, return_path.as_str().to_owned()));
            ContentSessionStart {
                redirect: RedirectUrl::new(format!(
                    "https://hub.example.com/auth/authorize?space={space_id}&state={state}"
                )),
                state: StateValue::new(state),
            }
        })
    }

    fn finish_content_session<'a>(
        &'a self,
        at: Place,
        code: &'a AuthCode,
        state: &'a StateValue,
    ) -> PortFuture<'a, openseat_types::error::Result<ContentSessionGrant>> {
        Box::pin(async move {
            let refused = || {
                Error::new(
                    ErrorCode::AuthForbidden,
                    "The sign-in for this space has expired. Open the space again.",
                )
            };
            self.presented
                .lock()
                .unwrap()
                .push((code.expose().to_owned(), state.expose().to_owned()));
            // On the content host a session comes from the posted form only.
            if self.host_wide.load(Ordering::SeqCst) && !self.domains.lock().unwrap().contains(&at)
            {
                return Err(refused());
            }
            let flow = self.flows.lock().unwrap().remove(state.expose());
            let (begun_at, path) = flow.ok_or_else(refused)?;
            if begun_at != at || code.expose() != GOOD_CODE {
                return Err(refused());
            }
            let (user, name) = self.flow_user.lock().unwrap().clone().ok_or_else(refused)?;
            let session = self.session_with(user, &name, SessionScope::Address(at));
            Ok(ContentSessionGrant {
                session: ContentSessionValue::new(session),
                return_path: ReturnPath::or_root(&path),
            })
        })
    }

    fn finish_host_session<'a>(
        &'a self,
        code: &'a AuthCode,
        state: &'a StateValue,
    ) -> PortFuture<'a, openseat_types::error::Result<HostSessionGrant>> {
        Box::pin(async move {
            let refused = || {
                Error::new(
                    ErrorCode::AuthForbidden,
                    "The sign-in for this space has expired. Open the space again.",
                )
            };
            self.presented
                .lock()
                .unwrap()
                .push((code.expose().to_owned(), state.expose().to_owned()));
            if !self.host_wide.load(Ordering::SeqCst) {
                return Err(refused());
            }
            let flow = self.flows.lock().unwrap().remove(state.expose());
            let (begun_at, path) = flow.ok_or_else(refused)?;
            if code.expose() != GOOD_CODE {
                return Err(refused());
            }
            let (user, name) = self.flow_user.lock().unwrap().clone().ok_or_else(refused)?;
            // The address's own path: `/s/<name>/` or `/<alias>/`, as the
            // flow's return path begins.
            let known = self
                .fronts
                .lock()
                .unwrap()
                .iter()
                .find(|(place, _)| *place == begun_at)
                .map(|(_, front)| front.clone());
            let front = known.unwrap_or_else(|| {
                let mut segments = path.split(['/', '?']).skip(1);
                match segments.next() {
                    Some("s") => format!("/s/{}/", segments.next().unwrap_or_default()),
                    Some(alias) => format!("/{alias}/"),
                    None => "/".to_owned(),
                }
            });
            Ok(HostSessionGrant {
                session: ContentSessionValue::new(self.host_session(user, &name)),
                front,
                return_path: ReturnPath::or_root(&path),
            })
        })
    }

    fn user_may_open<'a>(
        &'a self,
        user: UserId,
        space_id: SpaceId,
    ) -> PortFuture<'a, Option<bool>> {
        Box::pin(async move {
            (!self.stale.load(Ordering::SeqCst))
                .then(|| self.grants.lock().unwrap().contains(&(user, space_id)))
        })
    }

    fn connect_key_known<'a>(&'a self, value: &'a str) -> PortFuture<'a, Option<bool>> {
        Box::pin(async move {
            self.connect_asked.lock().unwrap().push(value.to_owned());
            self.connect_keys
                .lock()
                .unwrap()
                .get(value)
                .copied()
                .unwrap_or(Some(false))
        })
    }
}

/// The space at the address made from its name. In these tests that
/// address has the id of the space, so that a test needs to keep one id.
pub fn generated(space: SpaceId) -> Place {
    Place {
        space_id: space,
        address_id: space.to_string().parse().unwrap(),
    }
}

// ---------------------------------------------------------------------------
// Spaces.

#[derive(Default)]
pub struct Resolver {
    pub routes: Mutex<HashMap<String, SpaceRoute>>,
    pub down: AtomicBool,
}

impl Resolver {
    pub fn add(&self, name: &str) -> SpaceId {
        let route = route(name);
        let id = route.space_id;
        self.routes.lock().unwrap().insert(name.to_owned(), route);
        id
    }

    /// Gives a space a second address. Returns the address.
    pub fn alias(&self, of: &str, alias: &str) -> Place {
        let mut routes = self.routes.lock().unwrap();
        let mut route = routes.get(of).unwrap().clone();
        route.address_id = AddressId::new();
        route.alias = true;
        let at = route.place();
        routes.insert(alias.to_owned(), route);
        at
    }

    /// Attaches a custom domain to a space. Returns the address.
    pub fn domain(&self, of: &str, domain: &str) -> Place {
        let mut routes = self.routes.lock().unwrap();
        let mut route = routes.get(of).unwrap().clone();
        route.address_id = AddressId::new();
        route.domain = true;
        route.has_domain = true;
        let at = route.place();
        for other in routes.values_mut() {
            if other.space_id == route.space_id {
                other.has_domain = true;
            }
        }
        routes.insert(domain.to_owned(), route);
        at
    }

    pub fn change(&self, name: &str, change: impl FnOnce(&mut SpaceRoute)) {
        change(self.routes.lock().unwrap().get_mut(name).unwrap());
    }
}

pub fn route(name: &str) -> SpaceRoute {
    let space_id = SpaceId::new();
    SpaceRoute {
        space_id,
        address_id: generated(space_id).address_id,
        alias: false,
        domain: false,
        has_domain: false,
        own_origins: Vec::new(),
        strip_prefix: true,
        base_path_header: None,
        name: name.parse::<SpaceName>().unwrap(),
        slot_unit: SlotUnit::Request,
        identity: Identity::Header,
        request_timeout: Duration::from_secs(5),
        allowed_origins: Vec::new(),
        pass_authorization: false,
        connect_identity: false,
        elsewhere: false,
    }
}

impl SpaceResolver for Resolver {
    fn resolve<'a>(&'a self, name: &'a str) -> PortFuture<'a, Resolved> {
        Box::pin(async move {
            if self.down.load(Ordering::SeqCst) {
                return Resolved::Unavailable;
            }
            match self.routes.lock().unwrap().get(name) {
                Some(route) => Resolved::Found(route.clone()),
                None => Resolved::NotFound,
            }
        })
    }
}

// ---------------------------------------------------------------------------
// The outputs of job-kind spaces.

/// What each space serves instead of an application. A space that is not
/// listed is a service.
#[derive(Default)]
pub struct Outputs {
    pub by_space: Mutex<HashMap<SpaceId, StaticContent>>,
    /// What each variant of a job serves; a job's variant that is not
    /// here is not in its settings.
    pub variants: Mutex<HashMap<(SpaceId, String), StaticContent>>,
    /// Every variant name the proxy asked for.
    pub asked: Mutex<Vec<String>>,
}

impl Outputs {
    pub fn set(&self, space: SpaceId, content: StaticContent) {
        self.by_space.lock().unwrap().insert(space, content);
    }

    pub fn set_variant(&self, space: SpaceId, variant: &str, content: StaticContent) {
        self.variants
            .lock()
            .unwrap()
            .insert((space, variant.to_owned()), content);
    }
}

impl OutputLocator for Outputs {
    fn current(&self, space: SpaceId, variant: &str) -> StaticContent {
        let default = self
            .by_space
            .lock()
            .unwrap()
            .get(&space)
            .cloned()
            .unwrap_or(StaticContent::NotAJob);
        if variant.is_empty() {
            return default;
        }
        self.asked.lock().unwrap().push(variant.to_owned());
        if default == StaticContent::NotAJob {
            return StaticContent::NotAJob;
        }
        self.variants
            .lock()
            .unwrap()
            .get(&(space, variant.to_owned()))
            .cloned()
            .unwrap_or(StaticContent::NoSuchVariant)
    }
}

// ---------------------------------------------------------------------------
// The proxy behind a real HTTP server.

pub struct Hub {
    pub proxy: ProxyService,
    pub outputs: Arc<Outputs>,
    pub addr: SocketAddr,
    pub access: Arc<Access>,
    pub resolver: Arc<Resolver>,
    pub slots: Arc<StubSlots>,
    pub dir: tempfile::TempDir,
}

/// Starts the proxy on a loopback port. `tls` is what the listener would
/// say about its connections; the test speaks plain TCP either way.
pub async fn serve(
    slots: Arc<StubSlots>,
    config: ProxyConfig,
    tls: bool,
    dir: tempfile::TempDir,
) -> Hub {
    let access = Arc::new(Access::default());
    let resolver = Arc::new(Resolver::default());
    let service = ProxyService::with_slots(
        slots.clone(),
        access.clone(),
        Arc::new(TestSigner),
        resolver.clone(),
        config,
        None,
    );
    let outputs = Arc::new(Outputs::default());
    service.serve_outputs(outputs.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let proxy = service.clone();
    tokio::spawn(async move {
        loop {
            let Ok((stream, peer)) = listener.accept().await else {
                return;
            };
            let service = service.clone();
            tokio::spawn(async move {
                let (guarded, watch) = Guarded::new(stream);
                let conn = ConnInfo::new(peer, tls).framing(watch);
                let handler = hyper::service::service_fn(move |request| {
                    let (service, conn) = (service.clone(), conn.clone());
                    async move { Ok::<_, std::convert::Infallible>(service.handle(request, conn).await) }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(guarded), handler)
                    .with_upgrades()
                    .await;
            });
        }
    });
    Hub {
        proxy,
        outputs,
        addr,
        access,
        resolver,
        slots,
        dir,
    }
}

/// The usual set-up: one instance `a`, HTTPS, the default settings.
pub async fn hub() -> (Hub, Upstream) {
    let dir = tempfile::tempdir().unwrap();
    let upstream = Upstream::start(dir.path(), "a");
    let slots = StubSlots::always(&upstream.socket);
    let hub = serve(slots, ProxyConfig::new(DOMAIN), true, dir).await;
    (hub, upstream)
}

// ---------------------------------------------------------------------------
// The client.

#[derive(Debug)]
pub struct Reply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// Whether the response ended as its framing said it would.
    pub complete: bool,
}

impl Reply {
    pub fn header(&self, name: &str) -> Option<&str> {
        let found = self.headers(name);
        assert!(
            found.len() <= 1,
            "{name} came {} times: {found:?}",
            found.len()
        );
        found.first().copied()
    }

    pub fn headers(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
            .collect()
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| panic!("{e}: {}", self.text()))
    }

    /// The value of a cookie the response sets, with its attributes.
    pub fn set_cookie(&self, name: &str) -> Option<&str> {
        self.headers("set-cookie")
            .into_iter()
            .find(|c| c.split('=').next() == Some(name))
    }
}

/// Parses everything a server sent on a connection as one response.
pub fn parse_reply(raw: &[u8]) -> Reply {
    let end = find(raw, b"\r\n\r\n")
        .unwrap_or_else(|| panic!("no response head in {:?}", String::from_utf8_lossy(raw)));
    let head = String::from_utf8_lossy(&raw[..end]).into_owned();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|l| l.split(' ').nth(1))
        .and_then(|s| s.parse().ok())
        .expect("a status line");
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(n, v)| (n.trim().to_owned(), v.trim().to_owned()))
        .collect();
    let get = |name: &str| {
        headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
    };
    let rest = &raw[end + 4..];
    let (body, complete) = if get("transfer-encoding").is_some() {
        let mut body = Vec::new();
        let mut at = 0;
        let mut complete = false;
        while let Some(line) = find(&rest[at..], b"\r\n") {
            let size = usize::from_str_radix(
                std::str::from_utf8(&rest[at..at + line]).unwrap().trim(),
                16,
            )
            .unwrap();
            at += line + 2;
            if size == 0 {
                complete = true;
                break;
            }
            if rest.len() < at + size {
                body.extend_from_slice(&rest[at..]);
                break;
            }
            body.extend_from_slice(&rest[at..at + size]);
            at += size + 2;
        }
        (body, complete)
    } else if let Some(length) = get("content-length") {
        let length: usize = length.parse().unwrap();
        (rest.to_vec(), rest.len() >= length)
    } else {
        (rest.to_vec(), true)
    };
    Reply {
        status,
        headers,
        body,
        complete,
    }
}

/// Sends raw bytes and reads until the server closes the connection.
pub async fn send_raw(addr: SocketAddr, request: &[u8]) -> Vec<u8> {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(request).await.unwrap();
    let mut raw = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(20), stream.read_to_end(&mut raw)).await;
    raw
}

/// A request to build and send.
pub struct Call {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Option<Vec<u8>>,
}

pub fn get(host: &str, target: &str) -> Call {
    call("GET", host, target)
}

pub fn call(method: &str, host: &str, target: &str) -> Call {
    Call {
        method: method.to_owned(),
        target: target.to_owned(),
        headers: vec![("Host".to_owned(), host.to_owned())],
        body: None,
    }
}

pub const BROWSER: &str = "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8";

impl Call {
    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }

    /// As a browser asking for a page.
    pub fn browser(self) -> Self {
        self.header("Accept", BROWSER)
    }

    pub fn cookie(self, value: &str) -> Self {
        self.header("Cookie", value)
    }

    pub fn body(mut self, body: &[u8]) -> Self {
        self.body = Some(body.to_vec());
        self
    }

    pub fn bytes(&self) -> Vec<u8> {
        let mut out = format!("{} {} HTTP/1.1\r\n", self.method, self.target);
        for (name, value) in &self.headers {
            out.push_str(&format!("{name}: {value}\r\n"));
        }
        if let Some(body) = &self.body {
            out.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
        out.push_str("Connection: close\r\n\r\n");
        let mut out = out.into_bytes();
        if let Some(body) = &self.body {
            out.extend_from_slice(body);
        }
        out
    }

    pub async fn send(self, addr: SocketAddr) -> Reply {
        parse_reply(&send_raw(addr, &self.bytes()).await)
    }
}

/// Waits until a condition holds, for up to five seconds.
pub async fn eventually(what: &str, condition: impl Fn() -> bool) {
    for _ in 0..500 {
        if condition() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("did not happen within five seconds: {what}");
}
