//! The harness of stage 5.2 (piece 5.2-H): a small reverse proxy that
//! stands for the operator's load balancer, and stand-in nodes to try it
//! without a Hub.
//!
//! The balancer keeps a browser on one node by a cookie that holds the
//! node's name. It asks every node's readiness address every two seconds:
//!
//! *   an answer below 400 puts the node in;
//! *   `404` keeps the node's browsers on it and sends it no new ones;
//! *   anything else, or no answer, is a failed check. Two failed checks
//!     one after the other take the node out: its browsers go elsewhere.
//!
//! A node that has never answered a check is out. A cookie of the
//! balancer's name that the node behind it sets is passed on as it is, so
//! a node can send a browser to another node.
//!
//! One request per connection: the balancer asks the node to close, and
//! closes after the answer. An upgraded connection, such as a WebSocket,
//! is carried until one side closes, for as long as it is idle.

#![allow(dead_code)]

use crate::common::{Jar, Reply};
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio_tungstenite::tungstenite;

/// The name of the balancer's cookie, unless the options name another.
pub const COOKIE: &str = "openseat_node";

/// A Hub's readiness address.
pub const READY_PATH: &str = "/.openseat-hub/ready";

/// A node behind the balancer.
#[derive(Clone, Debug)]
pub struct Backend {
    pub name: String,
    pub port: u16,
}

#[derive(Clone, Debug)]
pub struct BalancerOptions {
    pub cookie: String,
    pub ready_path: String,
    /// The time between two rounds of checks.
    pub check_every: Duration,
}

impl Default for BalancerOptions {
    fn default() -> Self {
        BalancerOptions {
            cookie: COOKIE.to_owned(),
            ready_path: READY_PATH.to_owned(),
            check_every: Duration::from_secs(2),
        }
    }
}

/// How the balancer treats a node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Standing {
    /// It gets new browsers and keeps its own.
    In,
    /// It answered `404`: it keeps its browsers and gets no new ones.
    Kept,
    /// It gets nothing.
    Out,
}

/// What one check found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Checked {
    Ready,
    /// `404`.
    Draining,
    /// Another status, or no answer.
    Failed,
}

/// What the balancer did, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    Check {
        node: usize,
        found: Checked,
    },
    /// The node went from `from` to `to`.
    Moved {
        node: usize,
        from: Standing,
        to: Standing,
    },
}

struct NodeState {
    standing: Standing,
    failures: u32,
}

struct State {
    nodes: Vec<NodeState>,
    next: usize,
    rounds: u64,
    events: Vec<Event>,
}

struct Inner {
    backends: Vec<Backend>,
    options: BalancerOptions,
    state: Mutex<State>,
    changed: Condvar,
    closed: AtomicBool,
}

impl Inner {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// What a test may wait for.
pub struct View<'a> {
    state: &'a State,
}

impl View<'_> {
    pub fn standing(&self, node: usize) -> Standing {
        self.state.nodes[node].standing
    }

    /// Rounds of checks that are complete.
    pub fn rounds(&self) -> u64 {
        self.state.rounds
    }

    pub fn events(&self) -> &[Event] {
        &self.state.events
    }
}

pub struct Balancer {
    port: u16,
    inner: Arc<Inner>,
}

impl Balancer {
    /// Starts the balancer on a port the system chooses. It returns after
    /// the first round of checks.
    pub fn start(backends: Vec<Backend>, options: BalancerOptions) -> Balancer {
        let listener = TcpListener::bind("127.0.0.1:0").expect("the balancer's port is bound");
        let port = listener.local_addr().unwrap().port();
        let nodes = backends
            .iter()
            .map(|_| NodeState {
                standing: Standing::Out,
                failures: 0,
            })
            .collect();
        let inner = Arc::new(Inner {
            backends,
            options,
            state: Mutex::new(State {
                nodes,
                next: 0,
                rounds: 0,
                events: Vec::new(),
            }),
            changed: Condvar::new(),
            closed: AtomicBool::new(false),
        });
        let checking = Arc::clone(&inner);
        std::thread::spawn(move || check_loop(&checking));
        let accepting = Arc::clone(&inner);
        std::thread::spawn(move || {
            for client in listener.incoming() {
                if accepting.closed.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(client) = client else { continue };
                let inner = Arc::clone(&accepting);
                std::thread::spawn(move || serve(client, &inner));
            }
        });
        let balancer = Balancer { port, inner };
        balancer.wait_for(
            "the first round of checks",
            Duration::from_secs(30),
            |view| view.rounds() >= 1,
        );
        balancer
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn url(&self) -> String {
        format!("http://{}", self.host())
    }

    /// What a browser names as `Host`.
    pub fn host(&self) -> String {
        format!("localhost:{}", self.port)
    }

    pub fn cookie(&self) -> &str {
        &self.inner.options.cookie
    }

    /// A browser with no cookie yet.
    pub fn browser(&self) -> Browser {
        Browser {
            port: self.port,
            host: self.host(),
            jar: Jar::default(),
        }
    }

    /// The node the browser's cookie names, if it has one that names a
    /// node of this balancer.
    pub fn node_of(&self, browser: &Browser) -> Option<usize> {
        let name = browser.cookie(&self.inner.options.cookie)?;
        self.inner.backends.iter().position(|b| b.name == name)
    }

    /// The nodes that get nothing.
    pub fn taken_out(&self) -> Vec<usize> {
        self.with(Standing::Out)
    }

    /// The nodes that keep their browsers and get no new ones.
    pub fn kept(&self) -> Vec<usize> {
        self.with(Standing::Kept)
    }

    fn with(&self, standing: Standing) -> Vec<usize> {
        let state = self.inner.state();
        (0..state.nodes.len())
            .filter(|&i| state.nodes[i].standing == standing)
            .collect()
    }

    pub fn events(&self) -> Vec<Event> {
        self.inner.state().events.clone()
    }

    /// Waits until `done` holds, and fails the test after `limit`. The
    /// balancer wakes the caller at every check: nothing is polled.
    pub fn wait_for(&self, what: &str, limit: Duration, done: impl Fn(&View) -> bool) {
        let deadline = Instant::now() + limit;
        let mut state = self.inner.state();
        loop {
            if done(&View { state: &state }) {
                return;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(
                !left.is_zero(),
                "the balancer: timed out waiting for {what}; its events: {:?}",
                state.events
            );
            state = self
                .inner
                .changed
                .wait_timeout(state, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    /// Waits for one more complete round of checks, begun after the call.
    pub fn next_round(&self) {
        // A round that is under way may have asked a node already.
        let from = self.inner.state().rounds + 2;
        let limit = self.inner.options.check_every * 2 + Duration::from_secs(30);
        self.wait_for("two more rounds of checks", limit, |view| {
            view.rounds() >= from
        });
    }
}

impl Drop for Balancer {
    fn drop(&mut self) {
        self.inner.closed.store(true, Ordering::SeqCst);
        self.inner.changed.notify_all();
        let _ = TcpStream::connect(("127.0.0.1", self.port));
    }
}

// ---------------------------------------------------------------------
// Checks.

fn check_loop(inner: &Inner) {
    while !inner.closed.load(Ordering::SeqCst) {
        for node in 0..inner.backends.len() {
            let found = check(inner, node);
            let mut state = inner.state();
            state.events.push(Event::Check { node, found });
            let entry = &mut state.nodes[node];
            let from = entry.standing;
            let to = match found {
                Checked::Ready => {
                    entry.failures = 0;
                    Standing::In
                }
                Checked::Draining => {
                    entry.failures = 0;
                    // A node that was out has no browsers to keep.
                    if from == Standing::Out {
                        Standing::Out
                    } else {
                        Standing::Kept
                    }
                }
                Checked::Failed => {
                    entry.failures += 1;
                    if entry.failures >= 2 {
                        Standing::Out
                    } else {
                        from
                    }
                }
            };
            entry.standing = to;
            if from != to {
                state.events.push(Event::Moved { node, from, to });
            }
            drop(state);
            inner.changed.notify_all();
        }
        let mut state = inner.state();
        state.rounds += 1;
        inner.changed.notify_all();
        // Until the next round, or until the balancer goes.
        let until = Instant::now() + inner.options.check_every;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() || inner.closed.load(Ordering::SeqCst) {
                break;
            }
            state = inner
                .changed
                .wait_timeout(state, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

fn check(inner: &Inner, node: usize) -> Checked {
    let backend = &inner.backends[node];
    let address = std::net::SocketAddr::from(([127, 0, 0, 1], backend.port));
    let Ok(mut stream) = TcpStream::connect_timeout(&address, Duration::from_secs(1)) else {
        return Checked::Failed;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
    let request = format!(
        "GET {} HTTP/1.1\r\nHost: localhost:{}\r\nConnection: close\r\n\r\n",
        inner.options.ready_path, backend.port
    );
    if stream.write_all(request.as_bytes()).is_err() {
        return Checked::Failed;
    }
    let mut answer = Vec::new();
    let mut buffer = [0u8; 1024];
    // The status line is enough.
    while !answer.contains(&b'\n') {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(n) => answer.extend_from_slice(&buffer[..n]),
        }
    }
    let status = String::from_utf8_lossy(&answer)
        .split_whitespace()
        .nth(1)
        .and_then(|status| status.parse::<u16>().ok());
    match status {
        Some(404) => Checked::Draining,
        Some(status) if status < 400 => Checked::Ready,
        _ => Checked::Failed,
    }
}

// ---------------------------------------------------------------------
// Requests.

const HEAD_LIMIT: usize = 64 * 1024;

/// Reads until the empty line that ends a head. The head with that line,
/// and what arrived after it.
fn read_head(stream: &mut TcpStream) -> Option<(Vec<u8>, Vec<u8>)> {
    let mut raw = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            let rest = raw.split_off(end + 4);
            return Some((raw, rest));
        }
        if raw.len() > HEAD_LIMIT {
            return None;
        }
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => return None,
            Ok(n) => raw.extend_from_slice(&buffer[..n]),
        }
    }
}

/// The lines of a head: the first line, then `(name, value)` pairs.
fn head_lines(head: &[u8]) -> Option<(String, Vec<(String, String)>)> {
    let text = std::str::from_utf8(head).ok()?;
    let mut lines = text.split("\r\n");
    let first = lines.next()?.to_owned();
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let (name, value) = line.split_once(':')?;
        headers.push((name.trim().to_owned(), value.trim().to_owned()));
    }
    Some((first, headers))
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn head_bytes(first: &str, headers: &[(String, String)]) -> Vec<u8> {
    let mut out = format!("{first}\r\n");
    for (name, value) in headers {
        out.push_str(&format!("{name}: {value}\r\n"));
    }
    out.push_str("\r\n");
    out.into_bytes()
}

fn answer(mut client: TcpStream, status: u16, text: &str) {
    let reason = match status {
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Bad Request",
    };
    let _ = client.write_all(
        format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{text}",
            text.len()
        )
        .as_bytes(),
    );
    let _ = client.shutdown(Shutdown::Both);
}

/// The node for a request: the one its cookie names while that node
/// keeps its browsers, else the next node that is in. Whether the node
/// was chosen now.
fn choose(inner: &Inner, named: Option<&str>) -> Option<(usize, bool)> {
    let mut state = inner.state();
    if let Some(node) = named.and_then(|name| inner.backends.iter().position(|b| b.name == name))
        && state.nodes[node].standing != Standing::Out
    {
        return Some((node, false));
    }
    let count = state.nodes.len();
    for step in 0..count {
        let node = (state.next + step) % count;
        if state.nodes[node].standing == Standing::In {
            state.next = node + 1;
            return Some((node, true));
        }
    }
    None
}

fn serve(mut client: TcpStream, inner: &Inner) {
    let _ = client.set_nodelay(true);
    let Some((head, body_start)) = read_head(&mut client) else {
        return;
    };
    let Some((first, mut headers)) = head_lines(&head) else {
        return answer(client, 400, "the balancer cannot read the request\n");
    };
    let cookie = &inner.options.cookie;
    let named = headers
        .iter()
        .filter(|(n, _)| n.eq_ignore_ascii_case("cookie"))
        .flat_map(|(_, v)| v.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(name, _)| name == cookie)
        .map(|(_, value)| value.to_owned());
    let Some((node, chosen_now)) = choose(inner, named.as_deref()) else {
        return answer(client, 503, "the balancer has no node that is in\n");
    };
    let backend = &inner.backends[node];
    let Ok(mut server) = TcpStream::connect(("127.0.0.1", backend.port)) else {
        return answer(client, 502, "the balancer cannot reach the node\n");
    };
    let _ = server.set_nodelay(true);
    let upgrade = header(&headers, "upgrade").is_some();
    if !upgrade {
        headers.retain(|(n, _)| !n.eq_ignore_ascii_case("connection"));
        headers.push(("Connection".to_owned(), "close".to_owned()));
    }
    if server.write_all(&head_bytes(&first, &headers)).is_err()
        || server.write_all(&body_start).is_err()
    {
        return answer(client, 502, "the balancer cannot reach the node\n");
    }
    // The rest of the request, and after an upgrade everything the
    // browser sends, beside the answer.
    let (Ok(mut client_up), Ok(mut server_up)) = (client.try_clone(), server.try_clone()) else {
        return;
    };
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut client_up, &mut server_up);
        let _ = server_up.shutdown(Shutdown::Write);
    });
    let Some((head, rest)) = read_head(&mut server) else {
        return answer(client, 502, "the node gave the balancer no answer\n");
    };
    let Some((first, mut headers)) = head_lines(&head) else {
        return answer(client, 502, "the balancer cannot read the node's answer\n");
    };
    let upgraded = first.split_whitespace().nth(1) == Some("101");
    if !upgraded {
        headers.retain(|(n, _)| !n.eq_ignore_ascii_case("connection"));
        headers.push(("Connection".to_owned(), "close".to_owned()));
    }
    // A cookie of the balancer's name that the node set is left alone.
    let set_by_node = headers.iter().any(|(n, v)| {
        n.eq_ignore_ascii_case("set-cookie")
            && v.split(';')
                .next()
                .and_then(|pair| pair.trim().split_once('='))
                .is_some_and(|(name, _)| name == cookie)
    });
    if chosen_now && !set_by_node {
        headers.push((
            "Set-Cookie".to_owned(),
            format!("{cookie}={}; Path=/; HttpOnly", backend.name),
        ));
    }
    if client.write_all(&head_bytes(&first, &headers)).is_ok() && client.write_all(&rest).is_ok() {
        let _ = std::io::copy(&mut server, &mut client);
    }
    let _ = client.shutdown(Shutdown::Both);
    let _ = server.shutdown(Shutdown::Both);
}

// ---------------------------------------------------------------------
// A browser.

/// A cookie jar that talks to the balancer.
pub struct Browser {
    port: u16,
    host: String,
    jar: Jar,
}

impl Browser {
    pub fn get(&mut self, path: &str) -> Reply {
        self.request("GET", path, &[], None)
    }

    /// One request with the browser's cookies; the cookies of the answer
    /// are kept.
    pub fn request(
        &mut self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Reply {
        let cookies = self.jar.header();
        let mut all: Vec<(&str, &str)> = headers.to_vec();
        if !cookies.is_empty() {
            all.push(("Cookie", &cookies));
        }
        let reply = crate::common::http(self.port, method, &self.host, path, &all, body);
        self.jar.take(&reply);
        reply
    }

    /// The value of the cookie `name`.
    pub fn cookie(&self, name: &str) -> Option<String> {
        self.jar
            .header()
            .split("; ")
            .filter_map(|pair| pair.split_once('='))
            .find(|(n, _)| *n == name)
            .map(|(_, value)| value.to_owned())
    }

    /// Opens a WebSocket at `path`, with the browser's cookies.
    pub fn websocket(&self, path: &str) -> Socket {
        let stream = TcpStream::connect(("127.0.0.1", self.port)).expect("the balancer listens");
        let mut request = tungstenite::http::Request::builder()
            .uri(format!("ws://{}{path}", self.host))
            .header("Host", &self.host)
            .header("Connection", "Upgrade")
            .header("Upgrade", "websocket")
            .header("Sec-WebSocket-Version", "13")
            .header(
                "Sec-WebSocket-Key",
                tungstenite::handshake::client::generate_key(),
            );
        let cookies = self.jar.header();
        if !cookies.is_empty() {
            request = request.header("Cookie", cookies);
        }
        let (socket, _) = tungstenite::client(request.body(()).unwrap(), stream)
            .unwrap_or_else(|e| panic!("the WebSocket at {path} did not open: {e}"));
        Socket(socket)
    }
}

/// A WebSocket of a [`Browser`].
pub struct Socket(tungstenite::WebSocket<TcpStream>);

impl Socket {
    pub fn send(&mut self, text: &str) {
        self.0
            .send(tungstenite::Message::text(text))
            .expect("the WebSocket takes a message");
    }

    /// The next text message, within `limit`.
    pub fn receive(&mut self, limit: Duration) -> String {
        self.0
            .get_ref()
            .set_read_timeout(Some(limit))
            .expect("a limit for reading is set");
        loop {
            match self.0.read().expect("the WebSocket gives a message") {
                tungstenite::Message::Text(text) => return text.to_string(),
                tungstenite::Message::Close(_) => panic!("the WebSocket was closed"),
                _ => {}
            }
        }
    }
}

// ---------------------------------------------------------------------
// Stand-in nodes.

struct StandInState {
    name: String,
    cookie: String,
    ready_path: String,
    ready: AtomicU16,
    asked_ready: AtomicU64,
    requests: AtomicU64,
    closed: AtomicBool,
}

/// A stand-in node: a small server that answers as a node would, as far
/// as the balancer can tell.
///
/// *   the readiness address answers the status of [`StandIn::set_ready`];
/// *   `/who` answers the node's name;
/// *   `/move/<name>` answers the node's name and sets the balancer's
///     cookie to `<name>`;
/// *   `/ws` is a WebSocket that sends every text message back with the
///     node's name before it.
pub struct StandIn {
    port: u16,
    state: Arc<StandInState>,
}

impl StandIn {
    pub fn start(name: &str) -> StandIn {
        Self::start_with(name, &BalancerOptions::default())
    }

    pub fn start_with(name: &str, options: &BalancerOptions) -> StandIn {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a stand-in's port is bound");
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(StandInState {
            name: name.to_owned(),
            cookie: options.cookie.clone(),
            ready_path: options.ready_path.clone(),
            ready: AtomicU16::new(200),
            asked_ready: AtomicU64::new(0),
            requests: AtomicU64::new(0),
            closed: AtomicBool::new(false),
        });
        let accepting = Arc::clone(&state);
        std::thread::spawn(move || {
            for client in listener.incoming() {
                if accepting.closed.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(client) = client else { continue };
                let state = Arc::clone(&accepting);
                std::thread::spawn(move || stand_in_serve(client, &state));
            }
        });
        StandIn { port, state }
    }

    pub fn backend(&self) -> Backend {
        Backend {
            name: self.state.name.clone(),
            port: self.port,
        }
    }

    pub fn name(&self) -> &str {
        &self.state.name
    }

    /// The status the readiness address answers from now on.
    pub fn set_ready(&self, status: u16) {
        self.state.ready.store(status, Ordering::SeqCst);
    }

    /// How often the readiness address was asked.
    pub fn asked_ready(&self) -> u64 {
        self.state.asked_ready.load(Ordering::SeqCst)
    }

    /// Requests other than those to the readiness address.
    pub fn requests(&self) -> u64 {
        self.state.requests.load(Ordering::SeqCst)
    }
}

impl Drop for StandIn {
    fn drop(&mut self) {
        self.state.closed.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
    }
}

fn stand_in_serve(mut client: TcpStream, state: &StandInState) {
    let Some((head, _)) = read_head(&mut client) else {
        return;
    };
    let Some((first, headers)) = head_lines(&head) else {
        return;
    };
    let path = first.split_whitespace().nth(1).unwrap_or("/").to_owned();
    let name = &state.name;
    let plain = |status: u16, more: &str, body: &str| {
        format!(
            "HTTP/1.1 {status} Stand-In\r\nContent-Type: text/plain\r\n{more}\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    };
    let text = if path == state.ready_path {
        state.asked_ready.fetch_add(1, Ordering::SeqCst);
        plain(state.ready.load(Ordering::SeqCst), "", "")
    } else {
        state.requests.fetch_add(1, Ordering::SeqCst);
        if path == "/who" {
            plain(200, "", name)
        } else if let Some(to) = path.strip_prefix("/move/") {
            let cookie = format!("Set-Cookie: {}={to}; Path=/\r\n", state.cookie);
            plain(200, &cookie, name)
        } else if path == "/ws" {
            return stand_in_socket(client, &headers, name);
        } else {
            plain(404, "", "the stand-in has no such address\n")
        }
    };
    let _ = client.write_all(text.as_bytes());
    let _ = client.shutdown(Shutdown::Both);
}

fn stand_in_socket(mut client: TcpStream, headers: &[(String, String)], name: &str) {
    let Some(key) = header(headers, "sec-websocket-key") else {
        return;
    };
    let accept = tungstenite::handshake::derive_accept_key(key.as_bytes());
    let head = format!(
        "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
         Sec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    if client.write_all(head.as_bytes()).is_err() {
        return;
    }
    let mut socket =
        tungstenite::WebSocket::from_raw_socket(client, tungstenite::protocol::Role::Server, None);
    while let Ok(message) = socket.read() {
        if let tungstenite::Message::Text(text) = message
            && socket
                .send(tungstenite::Message::text(format!("{name}: {text}")))
                .is_err()
        {
            break;
        }
    }
}
