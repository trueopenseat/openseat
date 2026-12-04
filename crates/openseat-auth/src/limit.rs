//! A limit on how often one client address may start something that
//! costs the Hub a request to someone else. The count is kept in memory:
//! it is only as good as one process, and that is enough for its purpose,
//! which is that one address cannot keep the Hub busy.

use openseat_store::model::Millis;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;

/// The most addresses counted at one time. When that many are counted and
/// none of their windows has passed, an address that is not among them is
/// counted with its wider network instead (see [`client_prefix`]), under
/// [`PREFIX_FACTOR`] times the limit of one address. Refusing it outright
/// would let whoever fills the table keep everyone else out.
const MAX_ENTRIES: usize = 10_000;

/// How many times the starts of one address a wider network may make
/// while the table of addresses is full.
const PREFIX_FACTOR: u32 = 10;

/// The most wider networks counted at one time. When the table of those
/// is full too, a newcomer is let through without being counted: what
/// the limit protects, the provider, is asked once in a few seconds
/// however many starts there are.
const MAX_PREFIXES: usize = 10_000;

/// A full table is looked through for windows that have passed at most
/// this many times within one window, so that a table kept full costs one
/// pass over it now and then, not one at every start.
const SWEEPS_PER_WINDOW: Millis = 20;

/// What an address is counted as: an IPv4 address by itself, an IPv6
/// address by its first 64 bits, because one machine commonly has all the
/// addresses that share them.
pub fn client_net(addr: IpAddr) -> String {
    match addr {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => v4.to_string(),
            None => {
                let s = v6.segments();
                format!("{:x}:{:x}:{:x}:{:x}::/64", s[0], s[1], s[2], s[3])
            }
        },
    }
}

/// The wider network of an address: its /24 network for IPv4, its /48
/// network for IPv6. One customer of a provider is commonly given all of
/// it, so a cap on what a client may hold is counted here too: a cap per
/// [`client_net`] alone gives a /48 65,536 shares.
pub fn client_prefix(addr: IpAddr) -> String {
    match addr {
        IpAddr::V4(v4) => prefix_v4(v4),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => prefix_v4(v4),
            None => {
                let s = v6.segments();
                format!("{:x}:{:x}:{:x}::/48", s[0], s[1], s[2])
            }
        },
    }
}

fn prefix_v4(v4: std::net::Ipv4Addr) -> String {
    let [a, b, c, _] = v4.octets();
    format!("{a}.{b}.{c}.0/24")
}

/// The address that failed attempts of `addr` are counted under: the
/// address itself for IPv4, the first address of its /64 network for
/// IPv6. Somebody with one such network has 2^64 addresses, and a count
/// per address would give each of them its free attempts.
pub fn counted_addr(addr: IpAddr) -> IpAddr {
    match addr {
        IpAddr::V4(_) => addr,
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => {
                let s = v6.segments();
                IpAddr::V6(std::net::Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
            }
        },
    }
}

/// Counts per address within a window that starts at the address's first
/// use.
#[derive(Default)]
pub(crate) struct StartLimiter {
    counts: Mutex<Counts>,
}

#[derive(Default)]
struct Counts {
    by_net: HashMap<String, (Millis, u32)>,
    /// The newcomers counted while `by_net` was full, by wider network.
    by_prefix: HashMap<String, (Millis, u32)>,
    /// Set when the tables were last looked through: the time, and the
    /// earliest time at which they are looked through again. That is when
    /// the first window counted will have passed, and not sooner than a
    /// [`SWEEPS_PER_WINDOW`]th of a window later.
    swept: Option<(Millis, Millis)>,
    /// How often the tables were looked through.
    sweeps: u64,
}

/// Counts one start under `key` in `table` at `now`. `false` when the
/// key has made `max` starts within `window` already.
fn count(
    table: &mut HashMap<String, (Millis, u32)>,
    key: String,
    now: Millis,
    window: Millis,
    max: u32,
) -> bool {
    let passed = |started: Millis| now < started || now.saturating_sub(started) >= window;
    match table.get_mut(&key) {
        Some((started, count)) if passed(*started) => {
            *started = now;
            *count = 1;
            true
        }
        Some((_, count)) if *count >= max => false,
        Some((_, count)) => {
            *count += 1;
            true
        }
        None => {
            table.insert(key, (now, 1));
            true
        }
    }
}

impl Counts {
    /// Removes the windows that have passed, unless the tables were looked
    /// through a moment ago. The clock may have been set back: a window
    /// that starts in the future has passed, and a sweep from the future
    /// does not hold up the next.
    fn sweep(&mut self, now: Millis, window: Millis) {
        if let Some((at, next)) = self.swept
            && at <= now
            && now < next
        {
            return;
        }
        let passed = |started: Millis| now < started || now.saturating_sub(started) >= window;
        self.by_net.retain(|_, (started, _)| !passed(*started));
        self.by_prefix.retain(|_, (started, _)| !passed(*started));
        self.sweeps += 1;
        let first = self
            .by_net
            .values()
            .chain(self.by_prefix.values())
            .map(|(started, _)| started.saturating_add(window))
            .min()
            .unwrap_or(now);
        let soonest = now.saturating_add((window / SWEEPS_PER_WINDOW).max(1));
        self.swept = Some((now, first.max(soonest)));
    }
}

impl StartLimiter {
    /// Counts one start from `addr` at `now`. `false` when the address
    /// has made `max` starts within `window` already. An address that
    /// cannot be counted because the table is full is not refused.
    pub(crate) fn allow(&self, addr: IpAddr, now: Millis, window: Millis, max: u32) -> bool {
        let key = client_net(addr);
        let mut guard = self
            .counts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let counts = &mut *guard;
        if counts.by_net.contains_key(&key) {
            return count(&mut counts.by_net, key, now, window, max);
        }
        if counts.by_net.len() >= MAX_ENTRIES {
            counts.sweep(now, window);
        }
        if counts.by_net.len() < MAX_ENTRIES {
            return count(&mut counts.by_net, key, now, window, max);
        }
        // The table of addresses is full: counted with its wider network.
        let prefix = client_prefix(addr);
        if counts.by_prefix.len() >= MAX_PREFIXES && !counts.by_prefix.contains_key(&prefix) {
            // Not counted, and not refused.
            return true;
        }
        count(
            &mut counts.by_prefix,
            prefix,
            now,
            window,
            max.saturating_mul(PREFIX_FACTOR),
        )
    }

    /// Whether `addr` has used its `max` within `window` at `now`, as
    /// [`StartLimiter::allow`] would refuse it, without counting anything.
    pub(crate) fn spent(&self, addr: IpAddr, now: Millis, window: Millis, max: u32) -> bool {
        let counts = self
            .counts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let live = |entry: Option<&(Millis, u32)>, max: u32| {
            entry.is_some_and(|(started, count)| {
                now >= *started && now.saturating_sub(*started) < window && *count >= max
            })
        };
        let key = client_net(addr);
        if counts.by_net.contains_key(&key) {
            return live(counts.by_net.get(&key), max);
        }
        live(
            counts.by_prefix.get(&client_prefix(addr)),
            max.saturating_mul(PREFIX_FACTOR),
        )
    }
}

/// Caps the events of refused responses of each provider: at most `max`
/// in a window; the others are counted, and the count is given once the
/// window has passed, to be recorded as one event (stage 3c, §1.5). Kept
/// per provider id, of which there are only the configured ones.
#[derive(Default)]
pub(crate) struct EventCap {
    /// By provider: when its window started, the events let through in
    /// it, and the ones held back.
    by_provider: Mutex<HashMap<String, (Millis, u32, u64)>>,
}

/// What to record for one refusal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Allowed {
    /// Whether to record the refusal's own event.
    pub record: bool,
    /// The count of a window that passed, to record first.
    pub held_back: Option<u64>,
}

impl EventCap {
    /// Counts one refusal of `provider` at `now`.
    pub(crate) fn note(&self, provider: &str, now: Millis, window: Millis, max: u32) -> Allowed {
        let mut table = self
            .by_provider
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = table.entry(provider.to_owned()).or_insert((now, 0, 0));
        let mut held_back = None;
        if now < entry.0 || now.saturating_sub(entry.0) >= window {
            held_back = (entry.2 > 0).then_some(entry.2);
            *entry = (now, 0, 0);
        }
        let record = entry.1 < max;
        if record {
            entry.1 += 1;
        } else {
            entry.2 += 1;
        }
        Allowed { record, held_back }
    }

    /// The counts of the windows that have passed by `now`, which are
    /// forgotten.
    pub(crate) fn passed(&self, now: Millis, window: Millis) -> Vec<(String, u64)> {
        let mut table = self
            .by_provider
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut out = Vec::new();
        table.retain(|provider, (started, _, held)| {
            let over = now < *started || now.saturating_sub(*started) >= window;
            if over && *held > 0 {
                out.push((provider.clone(), *held));
            }
            !over
        });
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn an_ipv6_address_is_counted_with_its_64_bit_network() {
        assert_eq!(client_net(addr("192.0.2.7")), "192.0.2.7");
        assert_eq!(client_net(addr("::ffff:192.0.2.7")), "192.0.2.7");
        assert_eq!(
            client_net(addr("2001:db8:1:2:3:4:5:6")),
            "2001:db8:1:2::/64"
        );
        assert_eq!(
            client_net(addr("2001:db8:1:2::1")),
            client_net(addr("2001:db8:1:2:ffff:ffff:ffff:ffff"))
        );
        assert_ne!(
            client_net(addr("2001:db8:1:2::1")),
            client_net(addr("2001:db8:1:3::1"))
        );
    }

    #[test]
    fn the_wider_network_is_the_24_bit_network_of_ipv4_and_the_48_bit_network_of_ipv6() {
        assert_eq!(client_prefix(addr("192.0.2.7")), "192.0.2.0/24");
        assert_eq!(client_prefix(addr("::ffff:192.0.2.7")), "192.0.2.0/24");
        assert_eq!(
            client_prefix(addr("192.0.2.7")),
            client_prefix(addr("192.0.2.200"))
        );
        assert_ne!(
            client_prefix(addr("192.0.2.7")),
            client_prefix(addr("192.0.3.7"))
        );
        assert_eq!(
            client_prefix(addr("2001:db8:1:2:3:4:5:6")),
            "2001:db8:1::/48"
        );
        assert_eq!(
            client_prefix(addr("2001:db8:1::1")),
            client_prefix(addr("2001:db8:1:ffff::1"))
        );
        assert_ne!(
            client_prefix(addr("2001:db8:1::1")),
            client_prefix(addr("2001:db8:2::1"))
        );
    }

    #[test]
    fn failed_attempts_of_an_ipv6_address_are_counted_under_its_64_bit_network() {
        assert_eq!(counted_addr(addr("192.0.2.7")), addr("192.0.2.7"));
        assert_eq!(counted_addr(addr("::ffff:192.0.2.7")), addr("192.0.2.7"));
        assert_eq!(
            counted_addr(addr("2001:db8:1:2:3:4:5:6")),
            addr("2001:db8:1:2::")
        );
        assert_ne!(
            counted_addr(addr("2001:db8:1:2::1")),
            counted_addr(addr("2001:db8:1:3::1"))
        );
    }

    #[test]
    fn an_address_is_refused_after_its_starts_until_the_window_has_passed() {
        let limiter = StartLimiter::default();
        let a = addr("2001:db8::1");
        for _ in 0..3 {
            assert!(limiter.allow(a, 1000, 60_000, 3));
        }
        assert!(!limiter.allow(a, 1000, 60_000, 3));
        // Another address of the same network is the same client.
        assert!(!limiter.allow(addr("2001:db8::2"), 2000, 60_000, 3));
        // Another client is not held up.
        assert!(limiter.allow(addr("192.0.2.1"), 2000, 60_000, 3));
        assert!(!limiter.allow(a, 60_999, 60_000, 3));
        assert!(limiter.allow(a, 61_000, 60_000, 3));
    }

    #[test]
    fn whether_an_address_has_spent_its_starts_is_read_without_counting() {
        let limiter = StartLimiter::default();
        let a = addr("2001:db8::1");
        assert!(!limiter.spent(a, 1000, 60_000, 2));
        assert!(limiter.allow(a, 1000, 60_000, 2));
        // Reading counts nothing.
        for _ in 0..5 {
            assert!(!limiter.spent(a, 1000, 60_000, 2));
        }
        assert!(limiter.allow(a, 1000, 60_000, 2));
        assert!(limiter.spent(a, 1000, 60_000, 2));
        assert!(limiter.spent(addr("2001:db8::2"), 2000, 60_000, 2));
        assert!(!limiter.spent(addr("192.0.2.1"), 2000, 60_000, 2));
        // Once the window has passed, the address has its starts again.
        assert!(!limiter.spent(a, 61_000, 60_000, 2));
    }

    #[test]
    fn the_table_does_not_grow_without_end() {
        let limiter = StartLimiter::default();
        for n in 0..MAX_ENTRIES as u32 {
            assert!(limiter.allow(IpAddr::V4(n.into()), 0, 60_000, 3));
        }
        let late = addr("203.0.113.9");
        for _ in 0..10 {
            assert!(limiter.allow(late, 1, 60_000, 3));
        }
        assert_eq!(limiter.counts.lock().unwrap().by_net.len(), MAX_ENTRIES);
        // After the window the table is emptied of what has passed.
        assert!(limiter.allow(late, 60_000, 60_000, 3));
        assert_eq!(limiter.counts.lock().unwrap().by_net.len(), 1);
    }

    #[test]
    fn a_full_table_does_not_keep_new_addresses_out() {
        let limiter = StartLimiter::default();
        for n in 0..MAX_ENTRIES as u32 {
            // Half of them a little later, so that they pass later.
            let at = if n % 2 == 0 { 0 } else { 30_000 };
            assert!(limiter.allow(IpAddr::V4(n.into()), at, 60_000, 3));
        }
        // An address that finds no place is served, more often than its
        // own limit: it is counted only with its wider network.
        let late = addr("203.0.113.9");
        for _ in 0..5 {
            assert!(limiter.allow(late, 30_001, 60_000, 3));
        }
        // Those that are counted keep their limit.
        let counted = IpAddr::V4(5.into());
        assert!(limiter.allow(counted, 30_002, 60_000, 3));
        assert!(limiter.allow(counted, 30_002, 60_000, 3));
        assert!(!limiter.allow(counted, 30_002, 60_000, 3));
        // When the first windows have passed there is room, and the new
        // address is counted and limited like any other.
        for _ in 0..3 {
            assert!(limiter.allow(late, 60_000, 60_000, 3));
        }
        assert!(!limiter.allow(late, 60_001, 60_000, 3));
        assert_eq!(
            limiter.counts.lock().unwrap().by_net.len(),
            MAX_ENTRIES / 2 + 1
        );
    }

    #[test]
    fn a_full_table_is_looked_through_again_when_the_clock_was_set_back() {
        let limiter = StartLimiter::default();
        for n in 0..MAX_ENTRIES as u32 {
            assert!(limiter.allow(IpAddr::V4(n.into()), 100_000, 60_000, 3));
        }
        let late = addr("203.0.113.9");
        assert!(limiter.allow(late, 100_001, 60_000, 3));
        // A count from a time that is now in the future has passed.
        assert!(limiter.allow(late, 50_000, 60_000, 3));
        assert_eq!(limiter.counts.lock().unwrap().by_net.len(), 1);
    }

    #[test]
    fn a_newcomer_to_a_full_table_is_counted_with_its_wider_network() {
        let limiter = StartLimiter::default();
        for n in 0..MAX_ENTRIES as u32 {
            assert!(limiter.allow(IpAddr::V4(n.into()), 0, 60_000, 3));
        }
        // The addresses of one /24 share ten times the limit of one.
        for n in 0..3 * PREFIX_FACTOR {
            let host = addr(&format!("203.0.113.{}", n % 7));
            assert!(limiter.allow(host, 1, 60_000, 3), "start {n}");
        }
        assert!(!limiter.allow(addr("203.0.113.200"), 2, 60_000, 3));
        // Another wider network is another client.
        assert!(limiter.allow(addr("203.0.114.1"), 2, 60_000, 3));
        // So is it for a /48 of IPv6.
        for n in 0..3 * PREFIX_FACTOR {
            let host = addr(&format!("2001:db8:5:{n:x}::1"));
            assert!(limiter.allow(host, 3, 60_000, 3), "start {n}");
        }
        assert!(!limiter.allow(addr("2001:db8:5:ffff::1"), 3, 60_000, 3));
        assert!(limiter.allow(addr("2001:db8:6::1"), 3, 60_000, 3));
        // Those that hold a place are counted by themselves as before:
        // this one made its first start above.
        let counted = IpAddr::V4(7.into());
        for _ in 0..2 {
            assert!(limiter.allow(counted, 4, 60_000, 3));
        }
        assert!(!limiter.allow(counted, 4, 60_000, 3));
        // Once the window has passed, the /24 is served again.
        assert!(limiter.allow(addr("203.0.113.200"), 60_001, 60_000, 3));
    }

    #[test]
    fn a_table_kept_full_is_looked_through_now_and_then_not_at_every_start() {
        let limiter = StartLimiter::default();
        // Windows that pass one after the other, a millisecond apart.
        for n in 0..MAX_ENTRIES as u32 {
            assert!(limiter.allow(IpAddr::V4(n.into()), Millis::from(n), 60_000, 3));
        }
        // From the moment the first has passed, a newcomer every
        // millisecond takes the place of one that has passed.
        let newcomers = 3_000_u32;
        for n in 0..newcomers {
            let newcomer = IpAddr::V6(std::net::Ipv6Addr::new(
                0x2001,
                0xdb8,
                0x9,
                u16::try_from(n).unwrap(),
                0,
                0,
                0,
                1,
            ));
            limiter.allow(newcomer, 60_000 + Millis::from(n), 60_000, 3);
        }
        let counts = limiter.counts.lock().unwrap();
        // One pass every 3 seconds of a window of a minute.
        assert!(counts.sweeps <= 2, "{} passes", counts.sweeps);
        assert!(counts.by_net.len() <= MAX_ENTRIES);
        assert!(counts.by_prefix.len() <= MAX_PREFIXES);
    }

    #[test]
    fn the_table_of_wider_networks_does_not_grow_without_end() {
        let limiter = StartLimiter::default();
        for n in 0..MAX_ENTRIES as u32 {
            assert!(limiter.allow(IpAddr::V4(n.into()), 0, 60_000, 3));
        }
        for n in 0..MAX_PREFIXES as u16 {
            let prefix = IpAddr::V6(std::net::Ipv6Addr::new(0x2001, 0xdb8, n, 0, 0, 0, 0, 1));
            assert!(limiter.allow(prefix, 1, 60_000, 3));
        }
        // Neither table has room: the newcomer is let through, uncounted.
        let late = addr("2001:db8:ffff::1");
        for _ in 0..100 {
            assert!(limiter.allow(late, 2, 60_000, 3));
        }
        let counts = limiter.counts.lock().unwrap();
        assert_eq!(counts.by_net.len(), MAX_ENTRIES);
        assert_eq!(counts.by_prefix.len(), MAX_PREFIXES);
    }

    #[test]
    fn refusal_events_are_capped_and_the_rest_counted() {
        let cap = EventCap::default();
        let (window, max) = (60_000, 10);
        let mut recorded = 0;
        for n in 0..50 {
            let allowed = cap.note("corp", 1_000 + n, window, max);
            assert_eq!(allowed.held_back, None);
            recorded += u32::from(allowed.record);
        }
        assert_eq!(recorded, 10);
        // Another provider has a cap of its own.
        assert!(cap.note("other", 1_000, window, max).record);
        // Within the window nothing is given; after it, the count once.
        assert!(cap.passed(1_000 + window - 1, window).is_empty());
        let next = cap.note("corp", 1_000 + window, window, max);
        assert_eq!(
            next,
            Allowed {
                record: true,
                held_back: Some(40)
            }
        );
        assert!(cap.passed(1_000 + window, window).is_empty());
        // The clean-up gives a count that no later refusal collected.
        for n in 0..12 {
            cap.note("corp", 1_000 + window + n, window, max);
        }
        assert_eq!(
            cap.passed(1_000 + 2 * window, window),
            [("corp".to_owned(), 3)]
        );
        assert!(cap.passed(1_000 + 3 * window, window).is_empty());
    }
}
