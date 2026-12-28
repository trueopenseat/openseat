//! A space's instance logs and its events, read or followed.
//!
//! Following is a server-sent event stream: a plain HTTP response that
//! needs nothing extra in the CLI.

use super::{LogStream, Method, QueryBuilder, Route, SseFrame, Timestamp, path};
use crate::error::ErrorCode;
use crate::id::{EventId, InstanceId, SpaceName};
use serde::{Deserialize, Serialize};

/// `GET /spaces/{name}/logs`. `collaborator`, scope `read`. Query
/// [`LogsQuery`]. Without `follow`, answers `200` with [`LogLines`]. With
/// `follow`, answers `200` with an event stream: the same lines first, then
/// new ones as they are written, each an event of type [`LINE_EVENT`]
/// whose data is a [`LogLine`].
pub const LOGS: Route = Route::new(Method::Get, "/api/v1/spaces/{name}/logs");

/// `GET /spaces/{name}/events`. `collaborator`, scope `read`. Query
/// [`EventsQuery`]. Without `follow`, answers `200` with a page of
/// [`SpaceEvent`], oldest first. With `follow`, answers `200` with an event
/// stream of type [`EVENT_EVENT`] whose data is a [`SpaceEvent`] and whose
/// id is the event's id.
pub const EVENTS: Route = Route::new(Method::Get, "/api/v1/spaces/{name}/events");

/// `GET /events`. `admin`, scope `admin`. Query [`HubEventsQuery`]. Answers
/// `200` with a page of [`HubEvent`], oldest first: the events of every
/// space and the Hub's own. It cannot be followed.
pub const HUB_EVENTS: Route = Route::new(Method::Get, "/api/v1/events");

/// The event type of a followed log line.
pub const LINE_EVENT: &str = "line";

/// The event type of a followed space event.
pub const EVENT_EVENT: &str = "event";

/// The path of a space's logs.
pub fn logs_path(space: &SpaceName) -> String {
    path(&LOGS, &[space.as_str()])
}

/// The path of a space's events.
pub fn events_path(space: &SpaceName) -> String {
    path(&EVENTS, &[space.as_str()])
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogsQuery {
    /// Only this instance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<InstanceId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follow: Option<bool>,
    /// Only lines written at or after this time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<Timestamp>,
    /// The newest lines, at most this many: by default 50, at most 200.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

impl LogsQuery {
    pub fn to_query(&self) -> String {
        QueryBuilder::new()
            .opt("instance", self.instance.as_ref())
            .opt("follow", self.follow.as_ref())
            .opt("since", self.since.as_ref())
            .opt("limit", self.limit.as_ref())
            .finish()
    }
}

/// One line an instance wrote.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogLine {
    pub at: Timestamp,
    pub instance: InstanceId,
    pub stream: LogStream,
    pub text: String,
}

impl LogLine {
    pub fn to_frame(&self) -> SseFrame {
        SseFrame::json(LINE_EVENT, self)
    }

    /// Reads a frame; `Ok(None)` for another event type.
    pub fn from_frame(frame: &SseFrame) -> Result<Option<Self>, serde_json::Error> {
        if frame.event == LINE_EVENT {
            frame.parse().map(Some)
        } else {
            Ok(None)
        }
    }
}

/// The answer of `GET /spaces/{name}/logs` without `follow`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogLines {
    /// Oldest first.
    pub items: Vec<LogLine>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventsQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follow: Option<bool>,
    /// Only events at or after this time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
}

impl EventsQuery {
    pub fn to_query(&self) -> String {
        QueryBuilder::new()
            .opt("follow", self.follow.as_ref())
            .opt("since", self.since.as_ref())
            .opt("limit", self.limit.as_ref())
            .opt("after", self.after.as_ref())
            .finish()
    }
}

/// The filters of `GET /events`: those of a space's events, but for
/// `follow`, which the server-wide log does not take.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HubEventsQuery {
    /// Only events at or after this time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
}

impl HubEventsQuery {
    pub fn to_query(&self) -> String {
        QueryBuilder::new()
            .opt("since", self.since.as_ref())
            .opt("limit", self.limit.as_ref())
            .opt("after", self.after.as_ref())
            .finish()
    }
}

/// One recorded event of the Hub: a [`SpaceEvent`] with the name of the
/// space it concerns, if it concerns one that still exists.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HubEvent {
    pub id: EventId,
    pub at: Timestamp,
    pub kind: String,
    pub reason: Option<ErrorCode>,
    pub actor: Option<String>,
    /// The account that caused it has been deleted since: `actor` is then
    /// empty, as for an event of the Hub's own, and this says which.
    #[serde(default)]
    pub actor_gone: bool,
    pub space: Option<String>,
    /// The event concerns a space that has been deleted since: `space` is
    /// then empty, as for an event of the Hub's own, and this says which.
    #[serde(default)]
    pub space_gone: bool,
    pub detail: serde_json::Value,
}

/// One recorded transition of a space. The address a request came from is
/// kept in the database and not shown here.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpaceEvent {
    pub id: EventId,
    pub at: Timestamp,
    /// What happened, for example `deployment.succeeded`.
    pub kind: String,
    pub reason: Option<ErrorCode>,
    /// The name of the user who caused it, if a user did.
    pub actor: Option<String>,
    /// As [`HubEvent::actor_gone`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub actor_gone: bool,
    pub detail: serde_json::Value,
}

impl SpaceEvent {
    pub fn to_frame(&self) -> SseFrame {
        let mut frame = SseFrame::json(EVENT_EVENT, self);
        frame.id = Some(self.id.to_string());
        frame
    }

    /// Reads a frame; `Ok(None)` for another event type.
    pub fn from_frame(frame: &SseFrame) -> Result<Option<Self>, serde_json::Error> {
        if frame.event == EVENT_EVENT {
            frame.parse().map(Some)
        } else {
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::SseDecoder;
    use super::super::testing::*;
    use super::*;
    use serde_json::json;

    fn line() -> LogLine {
        LogLine {
            at: ts("2026-11-29T12:00:00.250Z"),
            instance: "k3v7abcd2345".parse().unwrap(),
            stream: LogStream::Stderr,
            text: "Listening on unix socket".into(),
        }
    }

    #[test]
    fn log_lines_round_trip() {
        round_trip(
            &LogLines {
                items: vec![line()],
            },
            json!({"items": [{
                "at": "2026-11-29T12:00:00.250Z", "instance": "k3v7abcd2345",
                "stream": "stderr", "text": "Listening on unix socket"
            }]}),
        );
    }

    #[test]
    fn a_followed_line_is_one_frame_whatever_the_application_printed() {
        let mut hostile = line();
        hostile.text = "x\r\n\r\nevent: line\ndata: {}\n\n".into();
        let wire = format!(
            "{}{}",
            line().to_frame().encode(),
            hostile.to_frame().encode()
        );
        assert!(wire.starts_with(
            "event: line\ndata: {\"at\":\"2026-11-29T12:00:00.250Z\",\"instance\":\"k3v7abcd2345\",\"stream\":\"stderr\",\"text\":\"Listening on unix socket\"}\n\n"
        ));
        let frames = SseDecoder::new().push(wire.as_bytes()).unwrap();
        let read: Vec<_> = frames
            .iter()
            .map(|f| LogLine::from_frame(f).unwrap().unwrap())
            .collect();
        assert_eq!(read, [line(), hostile]);
    }

    #[test]
    fn a_space_event_round_trips_and_carries_its_id_when_followed() {
        let event = SpaceEvent {
            id: "0193a5b0-0000-7000-8000-000000000070".parse().unwrap(),
            at: ts("2026-11-29T12:00:00Z"),
            kind: "instance.crashed".into(),
            reason: Some(ErrorCode::InstanceOomKilled),
            actor: None,
            actor_gone: false,
            detail: json!({"instance": "k3v7abcd2345"}),
        };
        round_trip(
            &event,
            json!({
                "id": "0193a5b0-0000-7000-8000-000000000070",
                "at": "2026-11-29T12:00:00.000Z", "kind": "instance.crashed",
                "reason": "instance.oom_killed", "actor": null,
                "detail": {"instance": "k3v7abcd2345"}
            }),
        );
        let frame = event.to_frame();
        assert_eq!(frame.event, "event");
        assert_eq!(
            frame.id.as_deref(),
            Some("0193a5b0-0000-7000-8000-000000000070")
        );
        let frames = SseDecoder::new().push(frame.encode().as_bytes()).unwrap();
        assert_eq!(SpaceEvent::from_frame(&frames[0]).unwrap().unwrap(), event);
        // A log line is not an event, and the other way round.
        assert_eq!(SpaceEvent::from_frame(&line().to_frame()).unwrap(), None);
        assert_eq!(LogLine::from_frame(&frame).unwrap(), None);
    }

    #[test]
    fn an_event_says_that_its_account_is_deleted_and_an_older_node_does_not() {
        let mut said = json!({
            "id": "0193a5b0-0000-7000-8000-000000000070", "at": "2026-11-29T12:00:00.000Z",
            "kind": "galaxy.created", "actor": null, "space": null, "detail": null,
        });
        let older: HubEvent = serde_json::from_value(said.clone()).unwrap();
        assert!(!older.actor_gone);
        said["actor_gone"] = json!(true);
        let newer: HubEvent = serde_json::from_value(said).unwrap();
        assert!(newer.actor_gone);
    }

    #[test]
    fn log_and_event_queries_name_only_what_is_set() {
        assert_eq!(LogsQuery::default().to_query(), "");
        let q = LogsQuery {
            instance: Some("k3v7abcd2345".parse().unwrap()),
            follow: Some(true),
            since: Some(ts("2026-11-29T12:00:00Z")),
            limit: Some(100),
        };
        assert_eq!(
            q.to_query(),
            "?instance=k3v7abcd2345&follow=true&since=2026-11-29T12%3A00%3A00.000Z&limit=100"
        );
        round_trip(
            &q,
            json!({"instance": "k3v7abcd2345", "follow": true,
                   "since": "2026-11-29T12:00:00.000Z", "limit": 100}),
        );
        refuses_unknown::<LogsQuery>(json!({"follow": false}));
        assert!(serde_json::from_value::<LogsQuery>(json!({"instance": "../x"})).is_err());
        assert!(serde_json::from_value::<LogsQuery>(json!({"since": "yesterday"})).is_err());

        let q = EventsQuery {
            follow: None,
            since: None,
            limit: Some(10),
            after: Some("0193".into()),
        };
        assert_eq!(q.to_query(), "?limit=10&after=0193");
        refuses_unknown::<EventsQuery>(json!({"limit": 10}));
    }

    #[test]
    fn log_paths_name_the_space() {
        let space: SpaceName = "sales".parse().unwrap();
        assert_eq!(logs_path(&space), "/api/v1/spaces/sales/logs");
        assert_eq!(events_path(&space), "/api/v1/spaces/sales/events");
    }
}
