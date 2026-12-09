//! Events: the append-only record of transitions and of who changed what.

use crate::error::ErrorCode;
use crate::id::{EventId, SpaceId, UserId};
use serde::{Deserialize, Serialize};
use std::net::IpAddr;
use std::pin::Pin;

/// One entry of the event log.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub id: EventId,
    /// Milliseconds since the Unix epoch, UTC.
    pub created_at: i64,
    /// The space concerned, if any.
    pub space_id: Option<SpaceId>,
    /// The user who caused it. `None` when the Hub acted by itself.
    pub actor_id: Option<UserId>,
    /// What happened, as `<object>.<verb>`, for example `instance.crashed`.
    pub kind: String,
    /// Why, for transitions that have a reason code.
    pub reason: Option<ErrorCode>,
    /// Detail whose shape depends on the kind.
    pub detail: serde_json::Value,
    /// The address the request came from, for events caused by a request.
    pub source_addr: Option<IpAddr>,
}

impl Event {
    /// An event caused by the Hub itself, at `now` milliseconds.
    pub fn new(kind: impl Into<String>, now: i64) -> Self {
        Self {
            id: EventId::new(),
            created_at: now,
            space_id: None,
            actor_id: None,
            kind: kind.into(),
            reason: None,
            detail: serde_json::Value::Null,
            source_addr: None,
        }
    }

    #[must_use]
    pub fn space(mut self, space_id: SpaceId) -> Self {
        self.space_id = Some(space_id);
        self
    }

    #[must_use]
    pub fn actor(mut self, user_id: UserId, source_addr: Option<IpAddr>) -> Self {
        self.actor_id = Some(user_id);
        self.source_addr = source_addr;
        self
    }

    #[must_use]
    pub fn reason(mut self, reason: ErrorCode) -> Self {
        self.reason = Some(reason);
        self
    }

    #[must_use]
    pub fn detail(mut self, detail: serde_json::Value) -> Self {
        self.detail = detail;
        self
    }
}

/// Where events go. Implemented by the store.
pub trait EventSink: Send + Sync {
    /// Records an event. Never blocks the caller: an implementation queues
    /// the event and writes it elsewhere.
    fn record(&self, event: Event);

    /// Waits until every event recorded before this call is written or
    /// dropped, and says which: `true` when none was dropped since the
    /// flush before this one, `false` when one was, or when the sink
    /// cannot say (stage 5, C127(2)). Who must not lose an event asks,
    /// and does not go on after `false`. A sink that writes as it
    /// records has nothing to wait for and answers `true`; a sink that
    /// wraps another one passes the other's answer on.
    fn flush(&self) -> Pin<Box<dyn Future<Output = bool> + Send + '_>> {
        Box::pin(async { true })
    }

    /// Takes a copy of an event that the caller has stored in the event
    /// log itself (stage 5, C130(4)). A sink that only passes events on
    /// to that log has nothing to do, and does not count the copy as
    /// dropped when it has no room for it; that is what the store's
    /// queue does. Any other sink records it as every event.
    fn record_stored(&self, event: Event) {
        self.record(event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_event_is_built_in_steps() {
        let space = SpaceId::new();
        let e = Event::new("instance.crashed", 1_700_000_000_000)
            .space(space)
            .reason(ErrorCode::InstanceOomKilled)
            .detail(serde_json::json!({"instance": "abcdefghijkl"}));
        assert_eq!(e.space_id, Some(space));
        assert_eq!(e.actor_id, None);
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!(v["reason"], "instance.oom_killed");
        assert_eq!(serde_json::from_value::<Event>(v).unwrap(), e);
    }
}
