//! What a node does while it drains (stage 5, milestone 5.2, piece 5.2e1,
//! §7).
//!
//! An administrator writes `draining` in the member's row
//! (`openseat admin nodes drain`); the node sees it with its next
//! heartbeat, within 5 seconds ([`crate::membership`] answers `404` on
//! `/ready` and `200` on `/serving` from then on, and
//! [`crate::membership::Membership::can_work`] is false). This task does
//! the rest:
//!
//! *   the dispatcher starts no instance and stops each instance that has
//!     no session, once the other nodes hold the minimum without it;
//! *   the deployer gives up the leases and takes none;
//! *   every second the node reports whether it is empty: no instance, no
//!     run, no build. When it is, the spaces it still holds are freed;
//! *   at the deadline, if the command gave one, what is left is stopped.
//!
//! A drain is one way (C109): the task ends the drain only when this
//! process is another member, as after a rejoin, which is `active`.

use crate::state::App;
use openseat_store::model::MemberState;
use openseat_store::repo::{MemberRepo, PlacementRepo};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How often a draining node looks at what it has left.
const LOOK_EVERY: Duration = Duration::from_secs(1);

/// Starts the task that watches the member's state and drains the node
/// when it is `draining`. Not for a command, which is no member. The
/// caller aborts the task when the Hub stops.
pub fn start(app: &Arc<App>) -> Option<tokio::task::JoinHandle<()>> {
    let member = Arc::clone(app.holding.member()?);
    let app = Arc::downgrade(app);
    Some(tokio::spawn(async move {
        let mut state = member.state();
        loop {
            if state
                .wait_for(|state| *state == MemberState::Draining)
                .await
                .is_err()
            {
                return;
            }
            let Some(app) = app.upgrade() else {
                return;
            };
            drain(&app, &member, &mut state).await;
            // Not again until the state has changed: a drain is not
            // begun twice (C109).
            drop(app);
            if state
                .wait_for(|state| *state != MemberState::Draining)
                .await
                .is_err()
            {
                return;
            }
        }
    }))
}

/// The time left until the deadline of this member's drain, by the
/// database's clock; `None` without a deadline or when the row cannot be
/// read.
async fn left_until_deadline(app: &App, id: &openseat_store::model::NodeId) -> Option<Duration> {
    let deadline = app.store.member(id).await.ok()??.drain_deadline?;
    let now = app.store.database_now().await.ok()?;
    Some(Duration::from_millis(
        u64::try_from(deadline.saturating_sub(now)).unwrap_or(0),
    ))
}

/// One drain, from the heartbeat that brought it to the end of the
/// process or to a new member.
async fn drain(
    app: &Arc<App>,
    member: &Arc<crate::membership::Membership>,
    state: &mut tokio::sync::watch::Receiver<MemberState>,
) {
    let id = member.id();
    tracing::info!(node = %member.name(), "this node drains: nothing new starts, and what is idle stops once others have replaced it");
    app.dispatcher.begin_drain();
    app.deployer.begin_drain().await;
    let started = Instant::now();
    let mut deadline = left_until_deadline(app, &id).await;
    let mut stopped_at_deadline = false;
    let mut said_empty = false;
    loop {
        if *state.borrow() != MemberState::Draining || member.is_lost() {
            break;
        }
        // The row is read again until it has been: a deadline that could
        // not be read is not a drain without one.
        if deadline.is_none() && !stopped_at_deadline && started.elapsed() < Duration::from_secs(30)
        {
            deadline = left_until_deadline(app, &id).await;
        }
        if let Some(after) = deadline
            && !stopped_at_deadline
            && started.elapsed() >= after
        {
            stopped_at_deadline = true;
            tracing::warn!(
                node = %member.name(),
                "the deadline of the drain is over: what is left on this node is stopped"
            );
            let instances = crate::startup::stop_instances(&app.dispatcher).await;
            let work = app.deployer.stop_own_work().await;
            tracing::info!(instances, work, "stopped at the deadline of the drain");
        }
        let empty = !crate::startup::runs_something(app).await;
        member.report_empty(Some(empty));
        if empty {
            if !said_empty {
                said_empty = true;
                tracing::info!(
                    node = %member.name(),
                    "this node is empty: no instance, run or build is left. Stop it; it starts \
                     again as a new member"
                );
            }
            free_held_spaces(app, &id).await;
        } else {
            said_empty = false;
        }
        tokio::select! {
            _ = tokio::time::sleep(LOOK_EVERY) => {}
            changed = state.changed() => {
                if changed.is_err() {
                    break;
                }
            }
        }
    }
    // This process is another member now, or the Hub goes: the drain of
    // the earlier member is over (C109).
    app.dispatcher.end_drain();
    app.deployer.end_drain();
    member.report_empty(None);
}

/// Frees the spaces this member still holds as the one node that may run
/// them: its last instance and run have gone (§5, C75).
async fn free_held_spaces(app: &App, id: &openseat_store::model::NodeId) {
    let Ok(held) = app.store.spaces_held_by(id).await else {
        return;
    };
    for space in held {
        if let Err(e) = app.store.free_space(space, id).await {
            tracing::warn!(%space, "a space this node held was not freed: {e}");
        }
    }
}
