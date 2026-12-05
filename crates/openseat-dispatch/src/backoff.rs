//! Crash counting and the back-off of a space whose instances keep
//! crashing (`space.crash_loop`).

use std::collections::VecDeque;

/// The crash history of one space. Times are clock milliseconds.
#[derive(Debug)]
pub(crate) struct Backoff {
    threshold: u32,
    window: u64,
    initial: u64,
    max: u64,
    crashes: VecDeque<u64>,
    active: Option<Active>,
}

#[derive(Debug)]
struct Active {
    interval: u64,
    next_probe: u64,
    probing: bool,
}

impl Backoff {
    pub fn new(threshold: u32, window: u64, initial: u64, max: u64) -> Self {
        Self {
            threshold: threshold.max(1),
            window,
            initial,
            max: max.max(initial),
            crashes: VecDeque::new(),
            active: None,
        }
    }

    /// Counts a crash. Returns true when this crash starts the back-off.
    pub fn record_crash(&mut self, now: u64) -> bool {
        if self.active.is_some() {
            return false;
        }
        self.crashes.push_back(now);
        while self
            .crashes
            .front()
            .is_some_and(|at| now.saturating_sub(*at) > self.window)
        {
            self.crashes.pop_front();
        }
        if self.crashes.len() < self.threshold as usize {
            return false;
        }
        self.crashes.clear();
        self.active = Some(Active {
            interval: self.initial,
            next_probe: now.saturating_add(self.initial),
            probing: false,
        });
        true
    }

    pub fn is_active(&self) -> bool {
        self.active.is_some()
    }

    /// Whether the one probe start of this interval may be made now.
    pub fn probe_due(&self, now: u64) -> bool {
        self.active
            .as_ref()
            .is_some_and(|a| !a.probing && now >= a.next_probe)
    }

    /// When the next probe start is due, while no probe is running.
    pub fn next_probe(&self) -> Option<u64> {
        self.active
            .as_ref()
            .filter(|a| !a.probing)
            .map(|a| a.next_probe)
    }

    /// The current interval, while the back-off lasts.
    pub fn interval(&self) -> Option<u64> {
        self.active.as_ref().map(|a| a.interval)
    }

    pub fn probe_started(&mut self) {
        if let Some(active) = &mut self.active {
            active.probing = true;
        }
    }

    /// The probe did not become ready: the interval doubles, up to the
    /// maximum.
    pub fn probe_failed(&mut self, now: u64) {
        if let Some(active) = &mut self.active {
            active.interval = active.interval.saturating_mul(2).min(self.max);
            active.next_probe = now.saturating_add(active.interval);
            active.probing = false;
        }
    }

    /// The probe was refused before it started (its backend is stopped,
    /// say): it says nothing of the application. The interval stays, and
    /// another probe may start once one is asked for.
    pub fn probe_refused(&mut self) {
        if let Some(active) = &mut self.active {
            active.probing = false;
        }
    }

    /// Whether nothing would be lost by forgetting this history: no crash
    /// within the window, and no back-off, or one whose probe has been due
    /// for longer than the longest interval and was never asked for.
    pub fn is_stale(&self, now: u64) -> bool {
        match &self.active {
            None => self
                .crashes
                .back()
                .is_none_or(|at| now.saturating_sub(*at) > self.window),
            Some(active) => !active.probing && now.saturating_sub(active.next_probe) > self.max,
        }
    }

    /// Ends the back-off and forgets earlier crashes. Returns true when a
    /// back-off was in effect.
    pub fn clear(&mut self) -> bool {
        self.crashes.clear();
        self.active.take().is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn backoff() -> Backoff {
        Backoff::new(3, 300_000, 30_000, 600_000)
    }

    #[test]
    fn the_threshold_within_the_window_starts_the_back_off() {
        let mut b = backoff();
        assert!(!b.record_crash(0));
        assert!(!b.record_crash(1_000));
        assert!(b.record_crash(2_000));
        assert!(b.is_active());
        assert_eq!(b.next_probe(), Some(32_000));
        assert!(!b.probe_due(31_999));
        assert!(b.probe_due(32_000));
    }

    #[test]
    fn crashes_spread_wider_than_the_window_do_not_count_together() {
        let mut b = backoff();
        assert!(!b.record_crash(0));
        assert!(!b.record_crash(200_000));
        // The first crash is older than the window by now.
        assert!(!b.record_crash(300_001));
        assert!(b.record_crash(300_002));
    }

    #[test]
    fn the_interval_doubles_up_to_the_maximum() {
        let mut b = backoff();
        for at in 0..3 {
            b.record_crash(at);
        }
        let mut now = 0;
        let mut seen = Vec::new();
        for _ in 0..7 {
            b.probe_started();
            assert!(!b.probe_due(u64::MAX), "one probe at a time");
            assert_eq!(b.next_probe(), None);
            b.probe_failed(now);
            seen.push(b.interval().unwrap());
            now = b.next_probe().unwrap();
        }
        assert_eq!(
            seen,
            vec![60_000, 120_000, 240_000, 480_000, 600_000, 600_000, 600_000]
        );
    }

    #[test]
    fn clearing_ends_it_and_forgets_the_history() {
        let mut b = backoff();
        b.record_crash(0);
        b.record_crash(1);
        assert!(!b.clear());
        assert!(!b.record_crash(2), "earlier crashes were forgotten");
        b.record_crash(3);
        assert!(b.record_crash(4));
        assert!(
            !b.record_crash(5),
            "crashes during a back-off are not counted"
        );
        assert!(b.clear());
        assert!(!b.is_active());
        assert_eq!(b.interval(), None);
    }
}
