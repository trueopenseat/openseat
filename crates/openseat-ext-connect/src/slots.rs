//! Bounds on what one user does at once: uploads in progress, tasks polled.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

/// How many of one kind of request each user has in progress.
#[derive(Debug)]
pub struct PerUser {
    open: Mutex<HashMap<String, usize>>,
    max: usize,
    /// Told when a place is given back.
    freed: Notify,
}

/// One request in progress. Dropping it gives the place back.
#[derive(Debug)]
pub struct Slot {
    of: Arc<PerUser>,
    user: String,
}

impl PerUser {
    /// At most `max` at once for each user.
    pub fn new(max: usize) -> Self {
        Self {
            open: Mutex::new(HashMap::new()),
            max,
            freed: Notify::new(),
        }
    }

    /// The most each user has at once.
    pub fn max(&self) -> usize {
        self.max
    }

    /// A place for one more of `user`'s, if they have fewer than the most.
    pub fn open(self: &Arc<Self>, user: &str) -> Option<Slot> {
        let mut open = self.open.lock().unwrap_or_else(|e| e.into_inner());
        if open.get(user).copied().unwrap_or(0) >= self.max {
            return None;
        }
        *open.entry(user.to_owned()).or_insert(0) += 1;
        Some(Slot {
            of: Arc::clone(self),
            user: user.to_owned(),
        })
    }

    /// [`PerUser::open`], waiting until `deadline` for a place of `user`'s
    /// to be given back.
    pub async fn open_by(
        self: &Arc<Self>,
        user: &str,
        deadline: tokio::time::Instant,
    ) -> Option<Slot> {
        loop {
            // Asked before the count is read, so that a place given back
            // in between is not missed.
            let freed = self.freed.notified();
            tokio::pin!(freed);
            freed.as_mut().enable();
            if let Some(slot) = self.open(user) {
                return Some(slot);
            }
            if tokio::time::timeout_at(deadline, freed).await.is_err() {
                return None;
            }
        }
    }

    /// How many `user` has now.
    pub fn count(&self, user: &str) -> usize {
        let open = self.open.lock().unwrap_or_else(|e| e.into_inner());
        open.get(user).copied().unwrap_or(0)
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut open = self.of.open.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = open.get_mut(&self.user) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                open.remove(&self.user);
            }
        }
        drop(open);
        self.of.freed.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_user_has_at_most_the_most_at_once() {
        let slots = Arc::new(PerUser::new(2));
        let a = slots.open("u").unwrap();
        let _b = slots.open("u").unwrap();
        assert!(slots.open("u").is_none());
        assert!(slots.open("v").is_some());
        drop(a);
        assert_eq!(slots.count("u"), 1);
        assert!(slots.open("u").is_some());
        assert_eq!(slots.count("v"), 0);
    }

    #[tokio::test]
    async fn a_place_given_back_is_taken_by_one_who_waits_for_it() {
        let slots = Arc::new(PerUser::new(1));
        let held = slots.open("u").unwrap();
        let soon = tokio::time::Instant::now() + std::time::Duration::from_millis(100);
        assert!(
            slots.open_by("u", soon).await.is_none(),
            "none is given back"
        );
        let waiting = {
            let slots = Arc::clone(&slots);
            tokio::spawn(async move {
                let later = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
                slots.open_by("u", later).await.is_some()
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        drop(held);
        assert!(waiting.await.unwrap());
        assert_eq!(slots.count("u"), 0);
    }
}
