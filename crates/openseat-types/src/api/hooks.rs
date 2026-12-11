//! Webhooks of a space (design `webhooks.md`): run hooks and push hooks,
//! and the notification a space's owner sets. This file holds the types
//! and the routes of the pieces that are built (W4: the notification); the
//! routes of the others come with the pieces that build them (W2, W3), so
//! that no route is declared here that the Hub does not serve.

use super::{Method, Route, Timestamp};
use crate::id::{HookId, SpaceId};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as Json};

/// `GET /spaces/{name}/notify`. `collaborator`, scope `read`. Answers `200`
/// with [`NotifySettings`] (the host only), or `404` `notify.not_set`.
pub const NOTIFY_GET: Route = Route::new(Method::Get, "/api/v1/spaces/{name}/notify");

/// `PUT /spaces/{name}/notify`. `owner`, scope `deploy`. Takes `If-Match`
/// with the `revision` read, `0` when none is set. Body [`SetNotify`];
/// answers `200` with [`NotifySettings`] and, when the signing secret is
/// new, `secret`, once. Refused with `409` `notify.disabled`, `400`
/// `notify.address_invalid`, `notify.host_not_allowed` or
/// `notify.address_refused`, and `409` `conflict.revision`.
pub const NOTIFY_PUT: Route =
    Route::new(Method::Put, "/api/v1/spaces/{name}/notify").with_if_match();

/// `POST /spaces/{name}/notify/rotate`. `owner`, scope `deploy`. Answers
/// `200` with [`NotifySettings`] and the new `secret`, once; `404`
/// `notify.not_set`.
pub const NOTIFY_ROTATE: Route = Route::new(Method::Post, "/api/v1/spaces/{name}/notify/rotate");

/// `POST /spaces/{name}/notify/test`. `owner`, scope `deploy`. Writes one
/// delivery of the event `test`; answers `202`.
pub const NOTIFY_TEST: Route = Route::new(Method::Post, "/api/v1/spaces/{name}/notify/test");

/// `DELETE /spaces/{name}/notify`. `owner`, scope `deploy`. Answers `204`;
/// the space's waiting rows are deleted.
pub const NOTIFY_DELETE: Route = Route::new(Method::Delete, "/api/v1/spaces/{name}/notify");

/// The most run hooks a space has (C18).
pub const MAX_RUN_HOOKS: u32 = 10;

/// The prefix of the secret in a run hook's address (C28).
pub const RUN_SECRET_PREFIX: &str = "oshr_";
/// The prefix of a push hook's secret (C28).
pub const GIT_SECRET_PREFIX: &str = "oshg_";
/// The prefix of a notification's signing secret (C28).
pub const NOTIFY_SECRET_PREFIX: &str = "oshn_";

/// What a hook is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookKind {
    /// A secret address that starts a run of a job (C3).
    Run,
    /// An address that a Git service calls on a push (C7).
    Git,
    /// A value this program does not know, from a newer Hub: a client
    /// reads it instead of failing. The Hub never stores or sends it.
    #[serde(other)]
    Unknown,
}

impl HookKind {
    /// Every kind the Hub writes.
    pub const ALL: [HookKind; 2] = [HookKind::Run, HookKind::Git];

    pub const fn as_str(self) -> &'static str {
        match self {
            HookKind::Run => "run",
            HookKind::Git => "git",
            HookKind::Unknown => "unknown",
        }
    }

    /// The kind a stored text names; never `Unknown`.
    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == text)
    }
}

/// What a delivery of a push hook came to (§3), written on the hook as
/// its last outcome and answered as `{"outcome": ...}`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PushOutcome {
    /// A `ping` of the service.
    Ping,
    IgnoredEvent,
    IgnoredRepository,
    IgnoredRef,
    /// The space does not follow its source (C8).
    NotFollowed,
    /// The source was marked as asked to poll.
    PollRequested,
    /// A mark was there already.
    PollCoalesced,
    /// A `test` delivery of the owner's own making.
    Test,
    /// A value this program does not know, from a newer Hub.
    #[serde(other)]
    Unknown,
}

impl PushOutcome {
    pub const ALL: [PushOutcome; 8] = [
        PushOutcome::Ping,
        PushOutcome::IgnoredEvent,
        PushOutcome::IgnoredRepository,
        PushOutcome::IgnoredRef,
        PushOutcome::NotFollowed,
        PushOutcome::PollRequested,
        PushOutcome::PollCoalesced,
        PushOutcome::Test,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            PushOutcome::Ping => "ping",
            PushOutcome::IgnoredEvent => "ignored_event",
            PushOutcome::IgnoredRepository => "ignored_repository",
            PushOutcome::IgnoredRef => "ignored_ref",
            PushOutcome::NotFollowed => "not_followed",
            PushOutcome::PollRequested => "poll_requested",
            PushOutcome::PollCoalesced => "poll_coalesced",
            PushOutcome::Test => "test",
            PushOutcome::Unknown => "unknown",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|o| o.as_str() == text)
    }
}

/// A hook as the API shows it (§5): never a secret, and never an address
/// that holds one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hook {
    pub id: HookId,
    pub kind: HookKind,
    pub label: String,
    /// The name of the account that made it, or of the last that rotated
    /// it (C22); `None` for an account that no longer exists.
    pub created_by: Option<String>,
    pub created_at: Timestamp,
    /// A run hook's expiry; a push hook does not expire.
    pub expires_at: Option<Timestamp>,
    /// A run hook's fixed values, by name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Map<String, Json>>,
    /// A run hook's variant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    /// Whether a call would be answered now.
    pub active: bool,
    /// Why not, when it is not: a code such as `hook.inactive`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inactive_reason: Option<String>,
    pub last_called_at: Option<Timestamp>,
    /// What the last call came to: for a push hook a [`PushOutcome`], for a
    /// run hook `started` or the code that refused it.
    pub last_outcome: Option<String>,
}

/// The body of the request that makes a hook (§2, §3).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateHook {
    pub kind: HookKind,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Map<String, Json>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<Timestamp>,
}

/// A hook just made or rotated: the one answer that holds a secret.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookSecret {
    #[serde(flatten)]
    pub hook: Hook,
    /// A run hook's address, with its secret.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// A push hook's secret.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
}

/// When a notification is sent for a run or a deployment that ended (C14).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotifyOn {
    Failure,
    Always,
    /// A value this program does not know, from a newer Hub.
    #[serde(other)]
    Unknown,
}

impl NotifyOn {
    pub const ALL: [NotifyOn; 2] = [NotifyOn::Failure, NotifyOn::Always];

    pub const fn as_str(self) -> &'static str {
        match self {
            NotifyOn::Failure => "failure",
            NotifyOn::Always => "always",
            NotifyOn::Unknown => "unknown",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|on| on.as_str() == text)
    }
}

/// Why a notification is suspended (C30).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotifySuspended {
    /// The space's owner changed; the new owner sets it again or clears it.
    OwnerChanged,
    /// A value this program does not know, from a newer Hub.
    #[serde(other)]
    Unknown,
}

impl NotifySuspended {
    pub const ALL: [NotifySuspended; 1] = [NotifySuspended::OwnerChanged];

    pub const fn as_str(self) -> &'static str {
        match self {
            NotifySuspended::OwnerChanged => "owner_changed",
            NotifySuspended::Unknown => "unknown",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|why| why.as_str() == text)
    }
}

/// The cap that made the outbox drop a row (C29); named by the event
/// `notify.dropped`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotifyCap {
    Space,
    DeadSpace,
    Owner,
    Hub,
    /// A value this program does not know, from a newer Hub.
    #[serde(other)]
    Unknown,
}

impl NotifyCap {
    pub const ALL: [NotifyCap; 4] = [
        NotifyCap::Space,
        NotifyCap::DeadSpace,
        NotifyCap::Owner,
        NotifyCap::Hub,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            NotifyCap::Space => "space",
            NotifyCap::DeadSpace => "dead_space",
            NotifyCap::Owner => "owner",
            NotifyCap::Hub => "hub",
            NotifyCap::Unknown => "unknown",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|cap| cap.as_str() == text)
    }
}

/// A space's notification as the API shows it (§5): the host only, never
/// the address or the signing secret.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotifySettings {
    pub host: String,
    pub on: NotifyOn,
    /// The name of the account that set it; `None` for one that is gone.
    pub set_by: Option<String>,
    pub revision: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suspended: Option<NotifySuspended>,
    pub last_outcome: Option<String>,
    pub last_outcome_at: Option<Timestamp>,
    /// Rows given up, and rows dropped to make room (C29), since the
    /// notification was set.
    pub given_up: i64,
    pub dropped: i64,
    /// The signing secret, in the one answer that makes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
}

/// The body of `PUT .../notify` (§4).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetNotify {
    pub url: String,
    #[serde(default = "default_on")]
    pub on: NotifyOn,
}

fn default_on() -> NotifyOn {
    NotifyOn::Failure
}

/// The events a notification reports (§4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum NotifyEvent {
    #[serde(rename = "run.ended")]
    RunEnded,
    #[serde(rename = "deployment.ended")]
    DeploymentEnded,
    #[serde(rename = "test")]
    Test,
    /// A value this program does not know, from a newer Hub.
    #[serde(other)]
    Unknown,
}

impl NotifyEvent {
    pub const ALL: [NotifyEvent; 3] = [
        NotifyEvent::RunEnded,
        NotifyEvent::DeploymentEnded,
        NotifyEvent::Test,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            NotifyEvent::RunEnded => "run.ended",
            NotifyEvent::DeploymentEnded => "deployment.ended",
            NotifyEvent::Test => "test",
            NotifyEvent::Unknown => "unknown",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|event| event.as_str() == text)
    }
}

/// The space in a notification's body (C13): ids and the address the Hub
/// made, never a title.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotifySpace {
    pub id: SpaceId,
    pub name: String,
    pub url: String,
}

/// The `run` of a `run.ended` body (§4): codes, ids and times only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotifyRun {
    pub id: String,
    pub state: String,
    pub reason: Option<String>,
    pub trigger: String,
    pub attempt: u32,
    pub version: Option<u32>,
    pub variant: Option<String>,
    pub started_at: Option<Timestamp>,
    pub finished_at: Option<Timestamp>,
}

/// The `deployment` of a `deployment.ended` body (§4).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotifyDeployment {
    pub id: String,
    pub state: String,
    pub error: Option<String>,
    pub trigger: String,
    pub version: Option<u32>,
    pub commit: Option<String>,
    pub finished_at: Option<Timestamp>,
}

/// The body of a notification (§4, C13). A body is made when its outbox
/// row is written and stored as text; nothing in it is free text that a
/// publisher or a program wrote.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotifyBody {
    pub event: NotifyEvent,
    pub delivery: String,
    pub occurred_at: Timestamp,
    pub hub: String,
    pub space: NotifySpace,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<NotifyRun>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment: Option<NotifyDeployment>,
}

#[cfg(test)]
mod tests {
    use super::super::testing::*;
    use super::*;
    use serde_json::json;

    #[test]
    fn the_words_round_trip_and_unknown_is_never_parsed() {
        for kind in HookKind::ALL {
            assert_eq!(HookKind::parse(kind.as_str()), Some(kind));
        }
        for outcome in PushOutcome::ALL {
            assert_eq!(PushOutcome::parse(outcome.as_str()), Some(outcome));
        }
        for on in NotifyOn::ALL {
            assert_eq!(NotifyOn::parse(on.as_str()), Some(on));
        }
        for why in NotifySuspended::ALL {
            assert_eq!(NotifySuspended::parse(why.as_str()), Some(why));
        }
        for cap in NotifyCap::ALL {
            assert_eq!(NotifyCap::parse(cap.as_str()), Some(cap));
        }
        for event in NotifyEvent::ALL {
            assert_eq!(NotifyEvent::parse(event.as_str()), Some(event));
            assert_eq!(
                serde_json::to_value(event).unwrap(),
                json!(event.as_str()),
                "the JSON word is the stored word"
            );
        }
        assert_eq!(HookKind::parse("unknown"), None);
        assert_eq!(PushOutcome::parse("unknown"), None);
        assert_eq!(NotifyOn::parse("unknown"), None);
        assert_eq!(NotifySuspended::parse("unknown"), None);
        assert_eq!(NotifyCap::parse("unknown"), None);
        assert_eq!(NotifyEvent::parse("unknown"), None);
        let newer: HookKind = serde_json::from_value(json!("calendar")).unwrap();
        assert_eq!(newer, HookKind::Unknown);
        let newer: NotifyEvent = serde_json::from_value(json!("space.moved")).unwrap();
        assert_eq!(newer, NotifyEvent::Unknown);
        let newer: NotifyCap = serde_json::from_value(json!("planet")).unwrap();
        assert_eq!(newer, NotifyCap::Unknown);
    }

    #[test]
    fn a_hook_has_no_secret_and_a_made_one_has_its_address_once() {
        let id = HookId::new();
        let hook = Hook {
            id,
            kind: HookKind::Run,
            label: "signup-form".to_owned(),
            created_by: Some("ada".to_owned()),
            created_at: ts("2026-12-11T07:00:00Z"),
            expires_at: Some(ts("2027-12-11T07:00:00Z")),
            params: Some(json!({"source": "form"}).as_object().unwrap().clone()),
            variant: None,
            active: true,
            inactive_reason: None,
            last_called_at: None,
            last_outcome: None,
        };
        let shown = serde_json::to_value(&hook).unwrap();
        assert!(shown.get("url").is_none() && shown.get("secret").is_none());
        round_trip(
            &hook,
            json!({
                "id": id.to_string(), "kind": "run", "label": "signup-form",
                "created_by": "ada", "created_at": "2026-12-11T07:00:00.000Z",
                "expires_at": "2027-12-11T07:00:00.000Z",
                "params": {"source": "form"}, "active": true,
                "last_called_at": null, "last_outcome": null
            }),
        );
        let made = HookSecret {
            hook,
            url: Some("https://hub.example.com/hooks/run/oshr_x".to_owned()),
            secret: None,
        };
        let shown = serde_json::to_value(&made).unwrap();
        assert_eq!(shown["url"], "https://hub.example.com/hooks/run/oshr_x");
        assert_eq!(shown["kind"], "run");
        refuses_unknown::<CreateHook>(json!({"kind": "run", "label": "x"}));
    }

    #[test]
    fn a_notification_body_has_the_fields_of_the_design_and_no_more() {
        let space = SpaceId::new();
        let body = NotifyBody {
            event: NotifyEvent::RunEnded,
            delivery: "0193c2d0-0000-7000-8000-000000000001".to_owned(),
            occurred_at: ts("2026-12-11T07:02:05Z"),
            hub: "hub.example.com".to_owned(),
            space: NotifySpace {
                id: space,
                name: "nightly-load".to_owned(),
                url: "https://nightly-load.apps.example.com/".to_owned(),
            },
            run: Some(NotifyRun {
                id: "r1".to_owned(),
                state: "failed".to_owned(),
                reason: Some("run.failed".to_owned()),
                trigger: "schedule".to_owned(),
                attempt: 1,
                version: Some(4),
                variant: None,
                started_at: Some(ts("2026-12-11T07:00:00Z")),
                finished_at: Some(ts("2026-12-11T07:02:05Z")),
            }),
            deployment: None,
        };
        let value = serde_json::to_value(&body).unwrap();
        assert_eq!(value["event"], "run.ended");
        assert!(value.get("deployment").is_none());
        let keys: Vec<&str> = value["run"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            [
                "attempt",
                "finished_at",
                "id",
                "reason",
                "started_at",
                "state",
                "trigger",
                "variant",
                "version"
            ]
        );
        assert_eq!(serde_json::from_value::<NotifyBody>(value).unwrap(), body);
    }

    #[test]
    fn settings_show_a_host_and_never_the_address() {
        let settings = NotifySettings {
            host: "alerts.example.com".to_owned(),
            on: NotifyOn::Failure,
            set_by: Some("ada".to_owned()),
            revision: 2,
            suspended: Some(NotifySuspended::OwnerChanged),
            last_outcome: None,
            last_outcome_at: None,
            given_up: 0,
            dropped: 3,
            secret: None,
        };
        let value = serde_json::to_value(&settings).unwrap();
        assert!(value.get("url").is_none() && value.get("secret").is_none());
        assert_eq!(value["suspended"], "owner_changed");
        refuses_unknown::<SetNotify>(json!({"url": "https://a.example.com/x", "on": "always"}));
        let set: SetNotify =
            serde_json::from_value(json!({"url": "https://a.example.com/x"})).unwrap();
        assert_eq!(set.on, NotifyOn::Failure);
    }
}
