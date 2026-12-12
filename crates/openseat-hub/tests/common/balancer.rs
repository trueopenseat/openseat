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
//! **The idle limit.** A connection on which nothing passes in either
//! direction for [`BalancerOptions::idle_limit`] is closed, as a real
//! balancer closes it: an upgraded connection, such as a WebSocket, and
//! as well a request whose answer does not come (the browser gets `504`).
//! The limit is 75 s unless the options say otherwise. Many balancers
//! close after 60 s unless the operator sets more; a test of what a Hub
//! does about that sets the limit it means.
//!
//! **The forwarded headers.** The balancer is the first proxy: it removes
//! `X-Forwarded-For`, `X-Forwarded-Proto`, `X-Forwarded-Host`, `Forwarded`
//! and `X-Real-IP` from what the browser sent, and sends the node
//! `X-Forwarded-For` with the browser's address, `X-Forwarded-Proto: http`
//! and `X-Forwarded-Host` with the host the browser asked for. A Hub
//! counts them only from a peer in `server.trusted_proxies`; the nodes of
//! a cluster with a balancer list this machine there.
//!
//! **What this balancer does not do that a real one does.** Tests behind
//! it are no evidence for these:
//!
//! *   **It keeps no connection to a node.** One request per connection:
//!     it asks the node to close, and closes after the answer. A real
//!     balancer keeps connections and sends requests down them after the
//!     node began to drain or froze.
//! *   It does not try another node when one gives no answer: the browser
//!     gets `502` until the checks have taken the node out.
//! *   One good check brings a node back, and a node with one failed
//!     check still gets new browsers.
//! *   The checks are made one node after another, each with a limit of
//!     1 s, so a node that does not answer stretches the round.
//! *   A [`Browser`] names one host, the balancer's own unless made with
//!     [`Balancer::browser_at`], and its cookies are not kept apart by
//!     host.
//! *   It speaks no TLS.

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

/// A Hub's address for a balancer that knows only up and down (C80).
pub const SERVING_PATH: &str = "/.openseat-hub/serving";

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
    /// A connection on which nothing passes for this long is closed.
    pub idle_limit: Duration,
}

/// The idle limit unless the options say otherwise.
pub const IDLE_LIMIT: Duration = Duration::from_secs(75);

impl Default for BalancerOptions {
    fn default() -> Self {
        BalancerOptions {
            cookie: COOKIE.to_owned(),
            ready_path: READY_PATH.to_owned(),
            check_every: Duration::from_secs(2),
            idle_limit: IDLE_LIMIT,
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
    /// A balancer that does not look at its cookie: a fault of an
    /// operator's, which a Hub must meet without a loop.
    ignoring_cookie: AtomicBool,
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
            ignoring_cookie: AtomicBool::new(false),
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

    pub fn idle_limit(&self) -> Duration {
        self.inner.options.idle_limit
    }

    /// From now on the balancer chooses a node for every request as if
    /// the browser had no cookie (or back).
    pub fn ignore_the_cookie(&self, ignoring: bool) {
        self.inner.ignoring_cookie.store(ignoring, Ordering::SeqCst);
    }

    /// A browser with no cookie yet, that asks for `host`: the address of
    /// a space, whose name the balancer passes on as it is.
    pub fn browser_at(&self, host: &str) -> Browser {
        Browser {
            port: self.port,
            host: host.to_owned(),
            jars: Default::default(),
        }
    }

    /// A browser with no cookie yet.
    pub fn browser(&self) -> Browser {
        Browser {
            port: self.port,
            host: self.host(),
            jars: Default::default(),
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
        504 => "Gateway Timeout",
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

/// The headers by which a proxy reports a client. What a browser sent of
/// them is not passed on.
const FORWARDING: [&str; 5] = [
    "x-forwarded-for",
    "x-forwarded-proto",
    "x-forwarded-host",
    "forwarded",
    "x-real-ip",
];

/// How often a thread that carries bytes looks at the idle limit.
const LOOK: Duration = Duration::from_millis(100);

fn waits(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    )
}

/// When something last passed on a connection, in either direction.
struct Passed(Mutex<Instant>);

impl Passed {
    fn now(&self) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
    }

    fn idle_for(&self) -> Duration {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).elapsed()
    }
}

/// Copies `from` to `to` until one side closes, or until nothing has
/// passed on the connection for `limit`. Whether the idle limit ended it.
/// `from` has a short limit for reading, so that the thread looks.
fn carry(from: &mut TcpStream, to: &mut TcpStream, passed: &Passed, limit: Duration) -> bool {
    let mut buffer = [0u8; 16 * 1024];
    loop {
        match from.read(&mut buffer) {
            Ok(0) => return false,
            Ok(n) => {
                passed.now();
                if to.write_all(&buffer[..n]).is_err() {
                    return false;
                }
            }
            Err(e) if waits(&e) => {
                if passed.idle_for() >= limit {
                    return true;
                }
            }
            Err(_) => return false,
        }
    }
}

/// The head of a node's answer, read with a short limit per read.
enum Answered {
    Head(Vec<u8>, Vec<u8>),
    Closed,
    /// Nothing passed for the idle limit.
    Idle,
}

fn read_answer(server: &mut TcpStream, passed: &Passed, limit: Duration) -> Answered {
    let mut raw = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            let rest = raw.split_off(end + 4);
            return Answered::Head(raw, rest);
        }
        if raw.len() > HEAD_LIMIT {
            return Answered::Closed;
        }
        match server.read(&mut buffer) {
            Ok(0) => return Answered::Closed,
            Ok(n) => {
                passed.now();
                raw.extend_from_slice(&buffer[..n]);
            }
            Err(e) if waits(&e) => {
                if passed.idle_for() >= limit {
                    return Answered::Idle;
                }
            }
            Err(_) => return Answered::Closed,
        }
    }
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
        .map(|(_, value)| value.to_owned())
        .filter(|_| !inner.ignoring_cookie.load(Ordering::SeqCst));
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
    // As the first proxy: what the browser said of itself is dropped, and
    // the balancer says what it saw.
    let asked_host = header(&headers, "host").map(str::to_owned);
    headers.retain(|(n, _)| !FORWARDING.iter().any(|f| n.eq_ignore_ascii_case(f)));
    if let Ok(peer) = client.peer_addr() {
        headers.push(("X-Forwarded-For".to_owned(), peer.ip().to_string()));
    }
    headers.push(("X-Forwarded-Proto".to_owned(), "http".to_owned()));
    if let Some(host) = asked_host {
        headers.push(("X-Forwarded-Host".to_owned(), host));
    }
    if server.write_all(&head_bytes(&first, &headers)).is_err()
        || server.write_all(&body_start).is_err()
    {
        return answer(client, 502, "the balancer cannot reach the node\n");
    }
    let limit = inner.options.idle_limit;
    let passed = Arc::new(Passed(Mutex::new(Instant::now())));
    for stream in [&client, &server] {
        let _ = stream.set_read_timeout(Some(LOOK));
    }
    // The rest of the request, and after an upgrade everything the
    // browser sends, beside the answer.
    let (Ok(mut client_up), Ok(mut server_up)) = (client.try_clone(), server.try_clone()) else {
        return;
    };
    let passed_up = Arc::clone(&passed);
    std::thread::spawn(move || {
        // At the idle limit the other thread closes the connection, both
        // ways, after it has said so where it can.
        if !carry(&mut client_up, &mut server_up, &passed_up, limit) {
            let _ = server_up.shutdown(Shutdown::Write);
        }
    });
    let (head, rest) = match read_answer(&mut server, &passed, limit) {
        Answered::Head(head, rest) => (head, rest),
        Answered::Closed => return answer(client, 502, "the node gave the balancer no answer\n"),
        Answered::Idle => {
            let _ = server.shutdown(Shutdown::Both);
            return answer(
                client,
                504,
                "the node gave no answer within the balancer's idle limit\n",
            );
        }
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
        passed.now();
        carry(&mut server, &mut client, &passed, limit);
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
    /// Cookies are kept for each host, as a browser keeps them.
    jars: std::collections::BTreeMap<String, Jar>,
}

impl Browser {
    /// The browser's next requests are for the space at `host`; the
    /// cookies it has are kept for each host.
    pub fn go_to(&mut self, host: &str) {
        host.clone_into(&mut self.host);
    }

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
        let cookies = self.jars.entry(self.host.clone()).or_default().header();
        let mut all: Vec<(&str, &str)> = headers.to_vec();
        if !cookies.is_empty() {
            all.push(("Cookie", &cookies));
        }
        let reply = crate::common::http(self.port, method, &self.host, path, &all, body);
        self.jars.entry(self.host.clone()).or_default().take(&reply);
        reply
    }

    /// The value of the cookie `name`.
    pub fn cookie(&self, name: &str) -> Option<String> {
        self.jars
            .get(&self.host)
            .map(Jar::header)
            .unwrap_or_default()
            .split("; ")
            .filter_map(|pair| pair.split_once('='))
            .find(|(n, _)| *n == name)
            .map(|(_, value)| value.to_owned())
    }

    /// Opens a WebSocket at `path`, with the browser's cookies.
    pub fn websocket(&self, path: &str) -> Socket {
        self.websocket_with(path, &[])
    }

    /// As [`Browser::websocket`], with more headers on the request: a
    /// token of a space that is not public.
    pub fn websocket_with(&self, path: &str, headers: &[(&str, &str)]) -> Socket {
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
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let cookies = self
            .jars
            .get(&self.host)
            .map(Jar::header)
            .unwrap_or_default();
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

    /// As [`Socket::send`], and the reason when it fails.
    pub fn try_send(&mut self, text: &str) -> Result<(), String> {
        self.0
            .send(tungstenite::Message::text(text))
            .map_err(|e| e.to_string())
    }

    /// As [`Socket::receive`], and the reason when no text message comes:
    /// the WebSocket was closed, or nothing came within `limit`.
    pub fn try_receive(&mut self, limit: Duration) -> Result<String, String> {
        self.0
            .get_ref()
            .set_read_timeout(Some(limit))
            .map_err(|e| e.to_string())?;
        loop {
            match self.0.read().map_err(|e| e.to_string())? {
                tungstenite::Message::Text(text) => return Ok(text.to_string()),
                tungstenite::Message::Close(_) => return Err("the WebSocket was closed".into()),
                _ => {}
            }
        }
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

    /// Whether the WebSocket is closed within `limit`, in order or cut:
    /// `false` when it is still open then. Messages that arrive are read
    /// and dropped.
    pub fn closed_within(&mut self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            self.0
                .get_ref()
                .set_read_timeout(Some(left))
                .expect("a limit for reading is set");
            match self.0.read() {
                Ok(tungstenite::Message::Close(_)) => return true,
                Ok(_) => {}
                Err(tungstenite::Error::Io(e)) if waits(&e) => return false,
                Err(_) => return true,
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
/// *   `/head` answers the head of the request as it arrived, line by
///     line;
/// *   `/late/<milliseconds>` answers the node's name after that time;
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
        } else if path == "/head" {
            plain(200, "", &String::from_utf8_lossy(&head))
        } else if let Some(wait) = path.strip_prefix("/late/") {
            std::thread::sleep(Duration::from_millis(wait.parse().unwrap_or(0)));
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
