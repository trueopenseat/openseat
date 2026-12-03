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
/// let through without being counted: refusing it would let whoever fills
/// the table keep everyone else out, and what the limit protects, the
/// provider, is asked once in a few seconds however many starts there are.
const MAX_ENTRIES: usize = 10_000;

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
    /// Set when the table was found full of windows that have not
    /// passed: the time it was looked through, and the first time at
    /// which one of them will have passed. Between the two there is
    /// nothing to remove, and the table is not looked through again.
    full: Option<(Millis, Millis)>,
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
        let passed = |started: Millis| now < started || now.saturating_sub(started) >= window;
        if let Some((started, count)) = counts.by_net.get_mut(&key) {
            if passed(*started) {
                *started = now;
                *count = 1;
                return true;
            }
            if *count >= max {
                return false;
            }
            *count += 1;
            return true;
        }
        if counts.by_net.len() >= MAX_ENTRIES {
            if let Some((looked_at, until)) = counts.full
                && (looked_at..until).contains(&now)
            {
                return true;
            }
            counts.by_net.retain(|_, (started, _)| !passed(*started));
            if counts.by_net.len() >= MAX_ENTRIES {
                let first = counts.by_net.values().map(|(started, _)| *started).min();
                counts.full = first.map(|started| (now, started.saturating_add(window)));
                // Not counted, and not refused.
                return true;
            }
        }
        counts.full = None;
        counts.by_net.insert(key, (now, 1));
        true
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
        // An address that is not counted is served, more often than the
        // limit: it cannot be counted, and it is not refused for that.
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
}
