//! Routing sessions of session-unit services: the signed routing value,
//! the provisional state, idle expiry and the per-user limit.

use crate::api::{Request, WantedSpec};
use crate::space::SpaceCore;
use openseat_types::api::instances::InstanceState;
use openseat_types::id::{ContentSessionId, InstanceId, SpaceId, UserId};
use openseat_types::ports::{SignPurpose, Signer};
use serde::{Deserialize, Serialize};
use std::fmt;
use uuid::Uuid;

/// The longest routing value that is looked at. A real one is about 300
/// characters.
const MAX_ROUTING_LEN: usize = 1024;

/// The id of a routing session. Random, so that ids from before a Hub
/// restart never collide with new ones.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct RoutingSessionId(Uuid);

impl RoutingSessionId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl fmt::Display for RoutingSessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.as_simple().fmt(f)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SessionState {
    /// Holds a slot, but nothing has shown yet that a browser is behind
    /// it.
    Provisional,
    Active,
}

pub(crate) struct Session {
    pub instance: InstanceId,
    pub user: Option<UserId>,
    pub state: SessionState,
    pub created: u64,
    pub last_activity: u64,
    /// Leases of this session that are out: requests in flight and open
    /// WebSockets.
    pub open: u32,
    /// The session was counted again after an adoption.
    pub restored: bool,
}

/// What the routing cookie holds: the space, the instance and the routing
/// session, and the content session it was issued to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RoutingValue {
    #[serde(rename = "s")]
    pub space: SpaceId,
    #[serde(rename = "i")]
    pub instance: InstanceId,
    #[serde(rename = "r")]
    pub session: RoutingSessionId,
    #[serde(rename = "c")]
    pub content_session: Option<ContentSessionId>,
    /// When it was issued, in milliseconds since the Unix epoch.
    #[serde(rename = "t")]
    pub issued_at: i64,
}

impl RoutingValue {
    pub fn sign(&self, signer: &dyn Signer) -> String {
        let payload = serde_json::to_vec(self).expect("a routing value serialises");
        signer.sign(SignPurpose::Routing, &payload)
    }

    /// The value, if `signed` carries the Hub's signature for routing.
    pub fn verify(signer: &dyn Signer, signed: &str) -> Option<Self> {
        if signed.len() > MAX_ROUTING_LEN {
            return None;
        }
        let payload = signer.verify(SignPurpose::Routing, signed)?;
        serde_json::from_slice(&payload).ok()
    }
}

/// Why a session closes. Only for reading the code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Closed {
    Unconfirmed,
    Idle,
    Ended,
}

impl SpaceCore {
    /// The routing value of the request, if it is one of ours for this
    /// space, presented with the content session it was issued to. A
    /// forged value, one of another space or one presented by somebody
    /// else is ignored.
    fn routing_of(&self, request: &Request) -> Option<RoutingValue> {
        let value = RoutingValue::verify(self.ctx.signer.as_ref(), request.routing.as_deref()?)?;
        (value.space == self.space && value.content_session == request.content_session)
            .then_some(value)
    }

    /// Finds the session a request belongs to and counts the request on
    /// it. Returns the instance to forward to. `None` when the request
    /// carries no valid routing value, or one for a session that has
    /// closed or an instance that no longer serves: the request is then
    /// treated as a new session.
    pub(crate) fn resume_session(
        &mut self,
        request: &Request,
        now: u64,
    ) -> Option<(InstanceId, RoutingSessionId)> {
        let value = self.routing_of(request)?;
        let instance = self.instances.get_mut(&value.instance)?;
        // An instance of one user serves nobody else, whatever the
        // routing value says.
        if instance.user.is_some() && instance.user != request.user {
            return None;
        }
        if !matches!(
            instance.state,
            InstanceState::Ready | InstanceState::Draining
        ) {
            return None;
        }
        if let Some(session) = self.sessions.get_mut(&value.session) {
            if session.instance != value.instance {
                return None;
            }
            // A second request with the cookie shows a client that keeps
            // cookies; a WebSocket shows a page that runs.
            session.state = SessionState::Active;
            session.last_activity = now;
            session.open += 1;
            return Some((value.instance, value.session));
        }
        // After a Hub restart the sessions are not known. One that
        // returns to an adopted instance with a value from before the
        // adoption is counted again, even beyond the instance's slots.
        let from_before = instance
            .adopted_wall
            .is_some_and(|adopted| value.issued_at < adopted);
        if !from_before || instance.forgotten.contains(&value.session) {
            return None;
        }
        instance.in_use += 1;
        instance.idle_since = None;
        self.sessions.insert(
            value.session,
            Session {
                instance: value.instance.clone(),
                user: request.user,
                state: SessionState::Active,
                created: now,
                last_activity: now,
                open: 1,
                restored: true,
            },
        );
        Some((value.instance, value.session))
    }

    /// Begins a session on an instance that has a free slot. Returns its
    /// id and the routing value for the cookie.
    pub(crate) fn begin_session(
        &mut self,
        request: &Request,
        instance: &InstanceId,
        now: u64,
    ) -> (RoutingSessionId, String) {
        let id = RoutingSessionId::new();
        let value = RoutingValue {
            space: self.space,
            instance: instance.clone(),
            session: id,
            content_session: request.content_session,
            issued_at: self.ctx.clock.wall_ms(),
        };
        self.sessions.insert(
            id,
            Session {
                instance: instance.clone(),
                user: request.user,
                state: if request.websocket {
                    SessionState::Active
                } else {
                    SessionState::Provisional
                },
                created: now,
                last_activity: now,
                open: 1,
                restored: false,
            },
        );
        if let Some(instance) = self.instances.get_mut(instance) {
            instance.in_use += 1;
            instance.idle_since = None;
        }
        (id, value.sign(self.ctx.signer.as_ref()))
    }

    /// Whether the user may begin another session on this space.
    pub(crate) fn user_may_begin(&self, request: &Request, spec: &WantedSpec) -> bool {
        let Some(user) = request.user else {
            return true;
        };
        let held = self
            .sessions
            .values()
            .filter(|s| s.user == Some(user))
            .count();
        held < spec.settings.max_sessions_per_user as usize
    }

    /// Closes a session and frees its slot.
    pub(crate) fn close_session(&mut self, id: RoutingSessionId, _why: Closed, now: u64) {
        let Some(session) = self.sessions.remove(&id) else {
            return;
        };
        self.leases.retain(|_, l| l.session != Some(id));
        if let Some(instance) = self.instances.get_mut(&session.instance) {
            instance.in_use = instance.in_use.saturating_sub(1);
            if instance.in_use == 0 {
                instance.idle_since = Some(now);
            }
            if session.restored {
                instance.forgotten.insert(id);
            }
        }
    }

    /// Closes provisional sessions that were not confirmed in time and
    /// sessions without activity.
    pub(crate) fn expire_sessions(&mut self, now: u64) {
        let Some(spec) = &self.current else {
            return;
        };
        let confirm = spec.settings.session_confirm_timeout.as_millis();
        let idle = spec.settings.session_idle_timeout.as_millis();
        let expired: Vec<_> = self
            .sessions
            .iter()
            .filter_map(|(id, s)| match s.state {
                SessionState::Provisional if now.saturating_sub(s.created) >= confirm => {
                    Some((*id, Closed::Unconfirmed))
                }
                SessionState::Active
                    if s.open == 0 && now.saturating_sub(s.last_activity) >= idle =>
                {
                    Some((*id, Closed::Idle))
                }
                _ => None,
            })
            .collect();
        for (id, why) in expired {
            self.close_session(id, why, now);
        }
    }

    /// Ends the session a routing value names. Returns whether there was
    /// one.
    pub(crate) fn end_session(&mut self, routing: &str, now: u64) -> bool {
        let Some(value) = RoutingValue::verify(self.ctx.signer.as_ref(), routing) else {
            return false;
        };
        if value.space != self.space || !self.sessions.contains_key(&value.session) {
            return false;
        }
        self.close_session(value.session, Closed::Ended, now);
        true
    }
}
