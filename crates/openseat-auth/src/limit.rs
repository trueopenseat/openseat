//! A limit on how often one client address may start something that
//! costs the Hub a request to someone else. The count is kept in memory:
//! it is only as good as one process, and that is enough for its purpose,
//! which is that one address cannot keep the Hub busy.

use openseat_store::model::Millis;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;

/// The most addresses counted at one time. When that many are counted, an
/// address that is not among them is refused until a window has passed.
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

/// Counts per address within a window that starts at the address's first
/// use.
#[derive(Default)]
pub(crate) struct StartLimiter {
    counts: Mutex<HashMap<String, (Millis, u32)>>,
}

impl StartLimiter {
    /// Counts one start from `addr` at `now`. `false` when the address
    /// has made `max` starts within `window` already.
    pub(crate) fn allow(&self, addr: IpAddr, now: Millis, window: Millis, max: u32) -> bool {
        let key = client_net(addr);
        let mut counts = self
            .counts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let passed = |started: Millis| now < started || now.saturating_sub(started) >= window;
        if let Some((started, count)) = counts.get_mut(&key) {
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
        if counts.len() >= MAX_ENTRIES {
            counts.retain(|_, (started, _)| !passed(*started));
            if counts.len() >= MAX_ENTRIES {
                return false;
            }
        }
        counts.insert(key, (now, 1));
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
        assert!(!limiter.allow(late, 1, 60_000, 3));
        // Those already counted are served.
        assert!(limiter.allow(IpAddr::V4(5.into()), 1, 60_000, 3));
        // After the window the table is emptied of what has passed.
        assert!(limiter.allow(late, 60_000, 60_000, 3));
        assert!(limiter.counts.lock().unwrap().len() <= 2);
    }
}
