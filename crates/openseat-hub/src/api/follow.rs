//! What the followed streams share: a bound on how many one user holds
//! open, and the check, repeated while a stream is open, that its caller
//! may still read what it shows.
//!
//! Access is decided when a stream is opened, but a stream can stay open
//! for days. Without the repeated check, a token that was revoked or a
//! collaborator who was removed would keep reading until they hung up.

use super::route_table::{Need, check};
use super::sse::{self, Sender};
use super::{Again, ApiResult, Caller};
use crate::state::App;
use axum::response::Response;
use openseat_types::id::{SpaceId, UserId};
use openseat_types::permissions::Perm;
use openseat_types::{Error, ErrorCode};
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The most streams one user follows at once. Each holds a task, a
/// connection and, for logs, an open file.
pub const MAX_FOLLOWS_PER_USER: usize = 8;

/// The longest time between two checks of a stream, whatever
/// `access.cache_ttl` is.
const MAX_RECHECK: Duration = Duration::from_secs(30);

/// How often an open stream is checked: `access.cache_ttl`, the time
/// within which a revocation applies everywhere else, and never less often
/// than every 30 seconds.
pub fn recheck_interval(app: &App) -> Duration {
    app.config.access.cache_ttl.as_std().min(MAX_RECHECK)
}

/// How many streams each user follows.
#[derive(Debug, Default)]
pub struct Follows {
    open: Mutex<HashMap<UserId, usize>>,
}

/// One followed stream of a user. Dropping it gives the place back.
#[derive(Debug)]
pub struct FollowSlot {
    follows: Arc<Follows>,
    user: UserId,
}

impl Follows {
    /// Takes a place for one more stream of `user`, or refuses with
    /// `auth.throttled` when the user has as many as one may.
    pub fn open(self: &Arc<Self>, user: UserId) -> Result<FollowSlot, Error> {
        let mut open = self.open.lock().unwrap_or_else(|e| e.into_inner());
        let count = open.entry(user).or_insert(0);
        if *count >= MAX_FOLLOWS_PER_USER {
            return Err(Error::new(
                ErrorCode::AuthThrottled,
                format!(
                    "You are following {MAX_FOLLOWS_PER_USER} streams already, which is the \
                     most one user may. Close one (stop an `openseat logs --follow` or \
                     `openseat deploy` that still runs) and try again."
                ),
            ));
        }
        *count += 1;
        Ok(FollowSlot {
            follows: Arc::clone(self),
            user,
        })
    }

    /// How many streams `user` follows now.
    pub fn count(&self, user: UserId) -> usize {
        let open = self.open.lock().unwrap_or_else(|e| e.into_inner());
        open.get(&user).copied().unwrap_or(0)
    }
}

impl Drop for FollowSlot {
    fn drop(&mut self) {
        let mut open = self.follows.open.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = open.get_mut(&self.user) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                open.remove(&self.user);
            }
        }
    }
}

/// Completes when the token no longer authenticates, or its user no
/// longer holds the permission the stream was opened for in the space. A database that does not
/// answer ends the stream too: nothing can be vouched for, and the client
/// connects again.
async fn until_revoked(app: Arc<App>, again: Again, space: SpaceId, perm: Perm) {
    let every = recheck_interval(&app);
    loop {
        tokio::time::sleep(every).await;
        let Ok(p) = again.run(&app).await else {
            return;
        };
        let allowed = check::space_holding(&app, &p, space, perm, "space");
        if allowed.await.is_err() {
            return;
        }
    }
}

/// A followed stream about `space` for `caller`, who was found to have
/// the permission of the route's row in it. Refuses when the caller
/// follows too many streams already. The stream ends when `produce`
/// returns, when the client goes away, or when the caller's credential or
/// access no longer holds.
pub fn stream<F, Fut>(
    app: &Arc<App>,
    caller: &Caller,
    space: SpaceId,
    produce: F,
) -> ApiResult<Response>
where
    F: FnOnce(Sender) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    // The row names what the stream is for; a stream whose row is not a
    // space's is a fault of the Hub.
    let Need::Space(perm) = caller.row().need else {
        return Err(check::unchecked(
            "This stream was opened on a route that does not read a space.",
        ));
    };
    let slot = app.follows.open(caller.user_id())?;
    let stop = until_revoked(Arc::clone(app), caller.again_later(), space, perm);
    Ok(sse::stream_until(stop, slot, produce))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_user_holds_a_bounded_number_of_streams_and_gets_a_place_back_when_one_ends() {
        let follows = Arc::new(Follows::default());
        let (ada, bob) = (UserId::new(), UserId::new());
        let mut held: Vec<_> = (0..MAX_FOLLOWS_PER_USER)
            .map(|_| follows.open(ada).unwrap())
            .collect();
        let refused = follows.open(ada).unwrap_err();
        assert_eq!(refused.code, ErrorCode::AuthThrottled);
        assert!(refused.message.contains("Close one"), "{}", refused.message);
        // Another user is not held back by it.
        let bobs = follows.open(bob).unwrap();
        assert_eq!((follows.count(ada), follows.count(bob)), (8, 1));

        held.pop();
        held.push(follows.open(ada).unwrap());
        drop(held);
        drop(bobs);
        assert_eq!((follows.count(ada), follows.count(bob)), (0, 0));
        assert!(follows.open.lock().unwrap().is_empty());
    }
}
