//! The harness of stage 5.2 (piece 5.2-H): one TCP relay per node between
//! the node and the database, grown from the relay of `e2e_postgres.rs`.
//!
//! A relay passes bytes, holds them (as a network that drops packets
//! does: nothing passes, nothing is closed), delays what the node sends,
//! or refuses (as a stopped server does: connections are closed, new ones
//! are closed at once). One [`Switch`] for all relays of a cluster is
//! "the database as a whole".
//!
//! **One fault at a time.** A relay's own mode and the switch are never
//! both in force. While the database as a whole is slowed or stopped, a
//! change of one relay's own mode is refused with a reason
//! ([`Relay::try_set`]); while a relay is cut or slowed, the database as a
//! whole is not slowed or stopped (`cluster_db.rs` refuses). Nothing is
//! done silently that has no effect.
//!
//! **What "slow" is.** The connection is encrypted where the server asks
//! for it, so a relay cannot see a statement. [`Mode::DelayPieces`] delays
//! every *piece* that arrives from the node by the time set: every read
//! of up to 16 KiB from the node's connection. The pieces of one
//! connection wait one after another. So:
//!
//! *   a statement sent in one piece on an open connection waits once: a
//!     simple query, or a prepared statement after its first use on that
//!     connection;
//! *   the first use of a prepared statement on a connection waits twice
//!     (it is prepared, then run);
//! *   a new connection waits once for each piece of its handshake, about
//!     six times with TLS and a password (`Database::new_connection`
//!     measures it);
//! *   a statement longer than 16 KiB waits once for every piece of it.
//!
//! **A change is exact.** When a call that changes a relay's mode or the
//! switch returns, no piece passes any more under the mode that was in
//! force before: a piece is passed and counted while the change waits. So
//! the counts a test reads after a cut do not move until the cut ends.
//!
//! [`Counts::pieces_from_node`] counts the pieces, so a test can state a
//! bound from what was really delayed.
//!
//! **Where a relay is not the network it stands for.** A connection to a
//! relay is always accepted, and then held or closed: the node never sees
//! a refused connection or a connect that times out. The machine goes on
//! acknowledging what the node sends, so TCP keep-alive never notices a
//! cut. While a relay holds, it also holds the end of a connection: the
//! server does not learn that the node closed, and the node does not learn
//! that the server did, until the relay passes again.

#![allow(dead_code)]

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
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
    /// Every piece that arrives from the node (a read of up to 16 KiB)
    /// waits this long before it goes to the server, one piece after
    /// another. Not a delay per statement: see the head of this file.
    DelayPieces(Duration),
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
            Mode::DelayPieces(by) => (DELAY, u64::try_from(by.as_millis()).unwrap_or(u64::MAX)),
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
            DELAY => Mode::DelayPieces(Duration::from_millis(self.delay_ms.load(Ordering::SeqCst))),
            _ => Mode::Refuse,
        }
    }
}

/// The database as a whole, as the nodes of a cluster find it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Whole {
    Up,
    /// Every piece that any node sends waits this long.
    Slowed(Duration),
    /// Stopped. A slowdown that was set before comes back with the start.
    Stopped,
}

/// The one switch for all relays of a cluster: the database as a whole.
pub struct Switch {
    stopped: AtomicBool,
    /// Whether the relays close connections while stopped: for a server
    /// that somebody else runs. A server of the harness's own closes them
    /// itself.
    relays_close: AtomicBool,
    delay_ms: AtomicU64,
    /// Held for reading by a relay while it passes and counts one piece,
    /// and for writing by a change of any mode of the cluster.
    gate: RwLock<()>,
}

/// How long a change of a mode waits for the pieces that are being
/// passed.
const CHANGE_LIMIT: Duration = Duration::from_secs(20);

impl Switch {
    pub fn new() -> Arc<Switch> {
        Arc::new(Switch {
            stopped: AtomicBool::new(false),
            relays_close: AtomicBool::new(false),
            delay_ms: AtomicU64::new(0),
            gate: RwLock::new(()),
        })
    }

    /// Makes `change` while no relay passes a piece. Fails the test when
    /// a piece is still being written after 20 s: its reader takes
    /// nothing, as a frozen node does, and the change cannot be exact.
    fn change(&self, change: impl FnOnce()) {
        let deadline = Instant::now() + CHANGE_LIMIT;
        loop {
            match self.gate.try_write() {
                Ok(_no_piece_passes) => return change(),
                Err(std::sync::TryLockError::Poisoned(poisoned)) => {
                    let _no_piece_passes = poisoned.into_inner();
                    return change();
                }
                Err(std::sync::TryLockError::WouldBlock) => {
                    assert!(
                        Instant::now() < deadline,
                        "a relay's mode was not changed: a piece has been on its way through \
                         a relay for {CHANGE_LIMIT:?} and its reader takes nothing, so the \
                         change cannot be made between two pieces"
                    );
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }
    }

    /// The database is stopped. With `relays_close` the relays stand for
    /// the stopped server: they close every connection and every new one.
    pub fn stop(&self, relays_close: bool) {
        self.change(|| {
            self.relays_close.store(relays_close, Ordering::SeqCst);
            self.stopped.store(true, Ordering::SeqCst);
        });
    }

    /// Undoes [`Switch::stop`], and nothing else: a slowdown stays.
    pub fn start(&self) {
        self.change(|| self.stopped.store(false, Ordering::SeqCst));
    }

    /// Every piece of every node waits `by`; zero ends it.
    pub fn slow(&self, by: Duration) {
        let by = u64::try_from(by.as_millis()).unwrap_or(u64::MAX);
        self.change(|| self.delay_ms.store(by, Ordering::SeqCst));
    }

    pub fn whole(&self) -> Whole {
        let delay = self.delay_ms.load(Ordering::SeqCst);
        if self.stopped.load(Ordering::SeqCst) {
            Whole::Stopped
        } else if delay > 0 {
            Whole::Slowed(Duration::from_millis(delay))
        } else {
            Whole::Up
        }
    }

    /// What the switch makes every relay do.
    pub fn mode(&self) -> Mode {
        match self.whole() {
            Whole::Up => Mode::Pass,
            Whole::Slowed(by) => Mode::DelayPieces(by),
            Whole::Stopped if self.relays_close.load(Ordering::SeqCst) => Mode::Refuse,
            // The server itself is stopped; the relays have nothing to add.
            Whole::Stopped => Mode::Pass,
        }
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
    /// Pieces that arrived from the node: reads of up to 16 KiB. Each is
    /// what [`Mode::DelayPieces`] delays once.
    pub pieces_from_node: u64,
}

struct Shared {
    own: Setting,
    all: Arc<Switch>,
    target_host: String,
    /// The server's port: changed by [`Relay::retarget`] when a standby
    /// takes over.
    target_port: AtomicU16,
    from_node: AtomicU64,
    to_server: AtomicU64,
    to_node: AtomicU64,
    connections: AtomicU64,
    pieces_from_node: AtomicU64,
    closed: AtomicBool,
}

impl Shared {
    /// The switch's mode while the database as a whole is slowed or
    /// stopped, else this relay's own. Both are never set together: see
    /// the head of this file.
    fn mode(&self) -> Mode {
        match self.all.mode() {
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
            target_host: host.to_owned(),
            target_port: AtomicU16::new(port),
            from_node: AtomicU64::new(0),
            to_server: AtomicU64::new(0),
            to_node: AtomicU64::new(0),
            connections: AtomicU64::new(0),
            pieces_from_node: AtomicU64::new(0),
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

    /// Leads new connections to the server at `port` of the same host:
    /// a standby that was promoted. Connections that are open stay as
    /// they are; a server that ended closed its own.
    pub fn retarget(&self, port: u16) {
        self.shared.target_port.store(port, Ordering::SeqCst);
    }

    /// Sets this relay's own mode, or says why it cannot act: while the
    /// database as a whole is slowed or stopped the switch decides what
    /// every relay does, and a change of one relay would have no effect.
    pub fn try_set(&self, mode: Mode) -> Result<(), String> {
        let end = "end that first (`Database::slow_pieces(Duration::ZERO)`, `Database::start`)";
        match self.shared.all.whole() {
            Whole::Up => {
                self.shared.all.change(|| self.shared.own.set(mode));
                Ok(())
            }
            Whole::Slowed(by) => Err(format!(
                "the database as a whole is slowed by {by:?} for each piece, so {mode:?} for one \
                 node alone would have no effect; {end}"
            )),
            Whole::Stopped => Err(format!(
                "the database as a whole is stopped, so {mode:?} for one node alone would have \
                 no effect; {end}"
            )),
        }
    }

    /// This relay's own mode. Fails the test where [`Relay::try_set`]
    /// refuses.
    pub fn set(&self, mode: Mode) {
        self.try_set(mode)
            .unwrap_or_else(|why| panic!("a relay's mode was not changed: {why}"));
    }

    /// This relay's own mode, whatever the switch says.
    pub fn own_mode(&self) -> Mode {
        self.shared.own.get()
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
            pieces_from_node: self.shared.pieces_from_node.load(Ordering::SeqCst),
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
    let Ok(server) = TcpStream::connect((
        shared.target_host.as_str(),
        shared.target_port.load(Ordering::SeqCst),
    )) else {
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

/// Copies `from` to `to`: held while packets are dropped, each piece
/// delayed on the way to the server while the mode says so, ended when the
/// server stops.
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
            shared.pieces_from_node.fetch_add(1, Ordering::SeqCst);
        }
        loop {
            if shared.closed.load(Ordering::SeqCst) {
                break 'copy;
            }
            // The mode is read, and the piece passed and counted, while
            // no mode changes: see "A change is exact" at the head.
            let no_change = shared.all.gate.read().unwrap_or_else(|e| e.into_inner());
            let wait = match shared.mode() {
                Mode::Refuse => break 'copy,
                Mode::Hold => LOOK,
                Mode::DelayPieces(by) if from_node => {
                    by.saturating_sub(arrived.elapsed()).min(LOOK)
                }
                Mode::Pass | Mode::DelayPieces(_) => Duration::ZERO,
            };
            if !wait.is_zero() {
                drop(no_change);
                std::thread::sleep(wait);
                continue;
            }
            if to.write_all(&buffer[..n]).is_err() {
                break 'copy;
            }
            let passed = if from_node {
                &shared.to_server
            } else {
                &shared.to_node
            };
            passed.fetch_add(n as u64, Ordering::SeqCst);
            break;
        }
    }
    // A cut holds the end of a connection too: neither side learns that
    // the other closed while nothing passes.
    while !shared.closed.load(Ordering::SeqCst) && shared.mode() == Mode::Hold {
        std::thread::sleep(LOOK);
    }
    let _ = from.shutdown(Shutdown::Both);
    let _ = to.shutdown(Shutdown::Both);
}
