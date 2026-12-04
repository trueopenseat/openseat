//! Bounds on what one user does at once: uploads in progress, tasks polled.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// How many of one kind of request each user has in progress.
#[derive(Debug)]
pub struct PerUser {
    open: Mutex<HashMap<String, usize>>,
    max: usize,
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
        }
    }

    /// The most each user has at once.
    pub fn max(&self) -> usize {
        self.max
    }

    /// A place for one more of `user`'s, if they have fewer than the most.
    pub fn open(self: &Arc<Self>, user: &str) -> Option<Slot> {
        let mut open = self.open.lock().unwrap_or_else(|e| e.into_inner());
        let count = open.entry(user.to_owned()).or_insert(0);
        if *count >= self.max {
            return None;
        }
        *count += 1;
        Some(Slot {
            of: Arc::clone(self),
            user: user.to_owned(),
        })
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
}
