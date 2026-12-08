//! The harness of stage 5.2 (piece 5.2-H): one TCP relay per node between
//! the node and the database, grown from the relay of `e2e_postgres.rs`.
//!
//! A relay passes bytes, holds them (as a network that drops packets
//! does: nothing passes, nothing is closed), delays what the node sends,
//! or refuses (as a stopped server does: connections are closed, new ones
//! are closed at once). One [`Switch`] for all relays of a cluster is
//! "the database for every node"; while it is not [`Mode::Pass`] it
//! decides, otherwise each relay's own mode does.
//!
//! The connection is encrypted where the server asks for it, so a relay
//! cannot see a statement. It delays every piece that arrives from the
//! node by the time set. A statement sent in one piece, as a simple query
//! is, is delayed by that time once.

#![allow(dead_code)]

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// What a relay does with the bytes between a node and the database.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Every byte passes at once.
    Pass,
    /// As a network that drops packets: nothing passes in either
    /// direction, nothing is closed. What arrived passes when the mode
    /// changes back.
    Hold,
    /// Every piece that arrives from the node waits this long before it
    /// goes to the server.
    Delay(Duration),
    /// As a stopped server: open connections are closed, new ones are
    /// closed at once.
    Refuse,
}

const PASS: u8 = 0;
const HOLD: u8 = 1;
const DELAY: u8 = 2;
const REFUSE: u8 = 3;

/// A mode that threads read without a lock.
struct Setting {
    kind: AtomicU8,
    delay_ms: AtomicU64,
}

impl Setting {
    fn new() -> Setting {
        Setting {
            kind: AtomicU8::new(PASS),
            delay_ms: AtomicU64::new(0),
        }
    }

    fn set(&self, mode: Mode) {
        let (kind, delay) = match mode {
            Mode::Pass => (PASS, 0),
            Mode::Hold => (HOLD, 0),
            Mode::Delay(by) => (DELAY, u64::try_from(by.as_millis()).unwrap_or(u64::MAX)),
            Mode::Refuse => (REFUSE, 0),
        };
        // The time first: a reader that sees the kind finds its time.
        self.delay_ms.store(delay, Ordering::SeqCst);
        self.kind.store(kind, Ordering::SeqCst);
    }

    fn get(&self) -> Mode {
        match self.kind.load(Ordering::SeqCst) {
            PASS => Mode::Pass,
            HOLD => Mode::Hold,
            DELAY => Mode::Delay(Duration::from_millis(self.delay_ms.load(Ordering::SeqCst))),
            _ => Mode::Refuse,
        }
    }
}

/// The one switch for all relays of a cluster.
pub struct Switch(Setting);

impl Switch {
    pub fn new() -> Arc<Switch> {
        Arc::new(Switch(Setting::new()))
    }

    pub fn set(&self, mode: Mode) {
        self.0.set(mode);
    }

    pub fn get(&self) -> Mode {
        self.0.get()
    }
}

/// What a relay has seen, in bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    /// Arrived from the node, passed on or not.
    pub from_node: u64,
    /// Passed on to the server.
    pub to_server: u64,
    /// Passed on to the node.
    pub to_node: u64,
    /// Connections the node opened.
    pub connections: u64,
}

struct Shared {
    own: Setting,
    all: Arc<Switch>,
    target: (String, u16),
    from_node: AtomicU64,
    to_server: AtomicU64,
    to_node: AtomicU64,
    connections: AtomicU64,
    closed: AtomicBool,
}

impl Shared {
    /// The switch for all relays decides while it is not `Pass`.
    fn mode(&self) -> Mode {
        match self.all.get() {
            Mode::Pass => self.own.get(),
            all => all,
        }
    }
}

/// One relay: a port on `127.0.0.1` that leads to the database.
pub struct Relay {
    port: u16,
    shared: Arc<Shared>,
}

impl Relay {
    /// A relay to `host:port`, on a port of its own that the system
    /// chooses.
    pub fn start(host: &str, port: u16, all: Arc<Switch>) -> Relay {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a relay's port is bound");
        let own_port = listener.local_addr().unwrap().port();
        let shared = Arc::new(Shared {
            own: Setting::new(),
            all,
            target: (host.to_owned(), port),
            from_node: AtomicU64::new(0),
            to_server: AtomicU64::new(0),
            to_node: AtomicU64::new(0),
            connections: AtomicU64::new(0),
            closed: AtomicBool::new(false),
        });
        let accepting = Arc::clone(&shared);
        std::thread::spawn(move || {
            for client in listener.incoming() {
                if accepting.closed.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(client) = client else { continue };
                accepting.connections.fetch_add(1, Ordering::SeqCst);
                let shared = Arc::clone(&accepting);
                std::thread::spawn(move || connect(client, &shared));
            }
        });
        Relay {
            port: own_port,
            shared,
        }
    }

    /// The port a node's `[database]` table names.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// This relay's own mode. The switch for all relays decides while it
    /// is not `Pass`.
    pub fn set(&self, mode: Mode) {
        self.shared.own.set(mode);
    }

    /// The mode in force: the switch's, or this relay's own.
    pub fn mode(&self) -> Mode {
        self.shared.mode()
    }

    pub fn counts(&self) -> Counts {
        Counts {
            from_node: self.shared.from_node.load(Ordering::SeqCst),
            to_server: self.shared.to_server.load(Ordering::SeqCst),
            to_node: self.shared.to_node.load(Ordering::SeqCst),
            connections: self.shared.connections.load(Ordering::SeqCst),
        }
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        // The pumps end, and the thread that accepts wakes and ends.
        self.shared.closed.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
    }
}

/// How often a thread that waits looks at the mode again.
const LOOK: Duration = Duration::from_millis(20);

fn stopped(shared: &Shared) -> bool {
    shared.closed.load(Ordering::SeqCst) || shared.mode() == Mode::Refuse
}

fn connect(client: TcpStream, shared: &Arc<Shared>) {
    // A connection made while packets are dropped waits; while the
    // server is stopped it is closed.
    loop {
        if stopped(shared) {
            let _ = client.shutdown(Shutdown::Both);
            return;
        }
        if shared.mode() != Mode::Hold {
            break;
        }
        std::thread::sleep(LOOK);
    }
    let Ok(server) = TcpStream::connect((shared.target.0.as_str(), shared.target.1)) else {
        let _ = client.shutdown(Shutdown::Both);
        return;
    };
    let _ = client.set_nodelay(true);
    let _ = server.set_nodelay(true);
    for stream in [&client, &server] {
        stream
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
    }
    let (Ok(client_again), Ok(server_again)) = (client.try_clone(), server.try_clone()) else {
        return;
    };
    let up = Arc::clone(shared);
    std::thread::spawn(move || pump(client_again, server_again, &up, true));
    pump(server, client, shared, false);
}

/// Copies `from` to `to`: held while packets are dropped, delayed on the
/// way to the server while the mode says so, ended when the server stops.
fn pump(mut from: TcpStream, mut to: TcpStream, shared: &Shared, from_node: bool) {
    let mut buffer = [0u8; 16 * 1024];
    'copy: loop {
        if stopped(shared) {
            break;
        }
        let n = match from.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(_) => break,
        };
        let arrived = Instant::now();
        if from_node {
            shared.from_node.fetch_add(n as u64, Ordering::SeqCst);
        }
        loop {
            match shared.mode() {
                _ if shared.closed.load(Ordering::SeqCst) => break 'copy,
                Mode::Refuse => break 'copy,
                Mode::Hold => std::thread::sleep(LOOK),
                Mode::Delay(by) if from_node => {
                    let left = by.saturating_sub(arrived.elapsed());
                    if left.is_zero() {
                        break;
                    }
                    std::thread::sleep(left.min(LOOK));
                }
                Mode::Pass | Mode::Delay(_) => break,
            }
        }
        if to.write_all(&buffer[..n]).is_err() {
            break;
        }
        let passed = if from_node {
            &shared.to_server
        } else {
            &shared.to_node
        };
        passed.fetch_add(n as u64, Ordering::SeqCst);
    }
    let _ = from.shutdown(Shutdown::Both);
    let _ = to.shutdown(Shutdown::Both);
}
