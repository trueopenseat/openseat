//! A space's instance logs and its events, read or followed.

use super::follow;
use super::route_table::check::space_holding;
use super::sse::{self, Sender};
use super::{Again, ApiResult, Caller, Query, invalid, not_found, ok};
use crate::state::{App, now_ms};
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::Response;
use openseat_exec::InstanceRef;
use openseat_exec::logs::{instance_log, tail_start};
use openseat_store::repo::{SpaceRepo, UserRepo};
use openseat_types::ErrorCode;
use openseat_types::api::logs::{
    EventsQuery, HubEvent, HubEventsQuery, LogLine, LogLines, LogsQuery, SpaceEvent,
};
use openseat_types::api::{LogStream, MAX_LIMIT, Page, Timestamp, page_limit};
use openseat_types::event::Event;
use openseat_types::id::{EventId, InstanceId, SpaceId, UserId};
use openseat_types::permissions::Perm;
use openseat_types::shared::files;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

/// How often a followed space is looked at for new instances and events.
const POLL: Duration = Duration::from_secs(1);

/// The instances of a space the dispatcher knows, oldest first.
fn instances_of(app: &App, space: SpaceId) -> Vec<InstanceId> {
    let mut instances = app
        .dispatcher
        .status(space)
        .map(|status| status.instances)
        .unwrap_or_default();
    instances.sort_by_key(|i| i.started_at);
    instances.into_iter().map(|i| i.id).collect()
}

/// When an instance last wrote. Its log has no time for each line, so
/// every line read from the file carries this one.
///
/// One guarded call (C74): a data directory that does not answer gives
/// no time, and the request does not wait on it.
async fn last_written(app: &App, instance: &InstanceId) -> Option<i64> {
    let modified = files::metadata(&instance_log(&app.layout, instance))
        .await
        .and_then(|m| m.modified())
        .ok()?;
    let since_epoch = modified.duration_since(UNIX_EPOCH).ok()?;
    i64::try_from(since_epoch.as_millis()).ok()
}

/// The newest `limit` lines an instance has written, and where its log
/// ends. The log is read from its end: its size does not matter.
async fn newest(app: &App, instance: &InstanceId, limit: usize) -> (Vec<String>, u64) {
    // A backend that keeps no file has its lines in memory, from 0.
    let start = tail_start(&instance_log(&app.layout, instance), limit)
        .await
        .unwrap_or(0);
    let Ok(stream) = app
        .backends
        .logs(&InstanceRef::new(instance.clone()), start, false)
        .await
    else {
        return (Vec::new(), 0);
    };
    let lines = stream.collect().await;
    let end = lines.last().map_or(start, |line| line.next_offset);
    (lines.into_iter().map(|line| line.text).collect(), end)
}

fn line_out(instance: &InstanceId, at: i64, text: String) -> LogLine {
    LogLine {
        at: Timestamp::from_millis(at),
        instance: instance.clone(),
        // Both streams of an instance go to one file.
        stream: LogStream::Stdout,
        text,
    }
}

/// The newest `limit` lines of an instance written at or after `since`.
async fn tail(
    app: &App,
    instance: &InstanceId,
    since: Option<Timestamp>,
    limit: usize,
) -> (Vec<LogLine>, u64) {
    let (texts, end) = newest(app, instance, limit).await;
    let at = last_written(app, instance).await.unwrap_or_else(now_ms);
    if since.is_some_and(|since| at < since.as_millis()) {
        return (Vec::new(), end);
    }
    let skip = texts.len().saturating_sub(limit);
    let lines = texts
        .into_iter()
        .skip(skip)
        .map(|text| line_out(instance, at, text))
        .collect();
    (lines, end)
}

async fn follow_instance(
    app: Arc<App>,
    sender: Sender,
    instance: InstanceId,
    first: Option<(Option<Timestamp>, usize)>,
) {
    let mut offset = 0;
    // What exists when the client connects: its newest lines only.
    if let Some((since, limit)) = first {
        let (lines, end) = tail(&app, &instance, since, limit).await;
        for line in lines {
            if !sender.send(&line.to_frame()).await {
                return;
            }
        }
        offset = end;
    }
    let Ok(mut stream) = app
        .backends
        .logs(&InstanceRef::new(instance.clone()), offset, true)
        .await
    else {
        return;
    };
    while let Some(Some(line)) = sender.until_closed(stream.next()).await {
        let line = line_out(&instance, now_ms(), line.text);
        if !sender.send(&line.to_frame()).await {
            return;
        }
    }
}

pub async fn logs(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    Query(query): Query<LogsQuery>,
) -> ApiResult<Response> {
    let granted = caller.space(&app, &name).await?;
    let space = granted.space.id;
    let known = instances_of(&app, space);
    if let Some(wanted) = &query.instance
        && !known.contains(wanted)
    {
        return Err(not_found(
            "instance with this id in the space; `openseat status` lists its instances",
        ));
    }
    let only = query.instance.clone();
    let chosen = move |all: Vec<InstanceId>| -> Vec<InstanceId> {
        match &only {
            Some(one) => all.into_iter().filter(|i| i == one).collect(),
            None => all,
        }
    };
    let limit = query.limit.unwrap_or(50).clamp(1, MAX_LIMIT) as usize;
    if !query.follow.unwrap_or(false) {
        let mut items = Vec::new();
        for instance in chosen(known) {
            items.extend(tail(&app, &instance, query.since, limit).await.0);
        }
        let skip = items.len().saturating_sub(limit);
        items.drain(..skip);
        return Ok(ok(&LogLines { items }));
    }
    let since = query.since;
    let streaming = Arc::clone(&app);
    follow::stream(
        &streaming,
        &caller,
        space,
        move |sender: Sender| async move {
            let mut followed: HashSet<InstanceId> = HashSet::new();
            let mut first = true;
            loop {
                for instance in chosen(instances_of(&app, space)) {
                    if followed.insert(instance.clone()) {
                        // An instance that starts later is followed from its
                        // first line.
                        let begin = first.then_some((since, limit));
                        tokio::spawn(follow_instance(
                            Arc::clone(&app),
                            sender.clone(),
                            instance,
                            begin,
                        ));
                    }
                }
                first = false;
                if sender
                    .until_closed(tokio::time::sleep(POLL))
                    .await
                    .is_none()
                {
                    return;
                }
            }
        },
    )
}

/// Turns stored events into what the API shows. The address a request
/// came from stays in the database.
struct EventView {
    /// The name of each account that was read; none for one that is deleted.
    names: HashMap<UserId, Option<String>>,
}

impl EventView {
    async fn out(&mut self, app: &App, event: Event) -> SpaceEvent {
        let (mut actor, mut actor_gone) = (None, false);
        if let Some(id) = event.actor_id {
            if let std::collections::hash_map::Entry::Vacant(entry) = self.names.entry(id) {
                // An account that could not be read is not said to be deleted.
                if let Ok(user) = app.store.user(id).await {
                    entry.insert(user.map(|user| user.name));
                }
            }
            let read = self.names.get(&id);
            actor = read.cloned().flatten();
            actor_gone = matches!(read, Some(None));
        }
        SpaceEvent {
            id: event.id,
            at: Timestamp::from_millis(event.created_at),
            kind: event.kind,
            reason: event.reason,
            actor,
            actor_gone,
            detail: without_addresses(event.detail),
        }
    }
}

/// Leaves out of an event of a volume which one it is and where the space has
/// it: only who reads the settings of the space sees them, as on its page.
fn without_volume(event: &mut Event) {
    if let Some(detail) = event
        .detail
        .as_object_mut()
        .filter(|_| of_a_volume(&event.kind))
    {
        detail.remove("volume");
        detail.remove("path");
    }
}

fn of_a_volume(kind: &str) -> bool {
    kind.starts_with("volume.")
}

/// Whether the caller of a stream reads the settings of the space now, or
/// `None` when that cannot be read.
async fn reads_settings_now(app: &App, again: &Again, space: SpaceId) -> Option<bool> {
    let p = again.run(app).await.ok()?;
    match space_holding(app, &p, space, Perm::SpaceSettingsRead, "space").await {
        Ok(_) => Some(true),
        Err(e) if e.0.code == ErrorCode::StorageDatabaseUnavailable => None,
        Err(_) => Some(false),
    }
}

/// A detail with every member whose value is a client address (an IP
/// address, with or without a port) taken out: the address a request came
/// from stays in the database, whatever name a kind of event gave it.
fn without_addresses(detail: serde_json::Value) -> serde_json::Value {
    use serde_json::Value;
    let is_address = |v: &Value| {
        v.as_str().is_some_and(|s| {
            s.parse::<std::net::IpAddr>().is_ok() || s.parse::<std::net::SocketAddr>().is_ok()
        })
    };
    match detail {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .filter(|(_, v)| !is_address(v))
                .map(|(k, v)| (k, without_addresses(v)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .filter(|v| !is_address(v))
                .map(without_addresses)
                .collect(),
        ),
        other => other,
    }
}

/// The event a page of the server-wide log goes on after.
pub(super) fn after_of(query: &HubEventsQuery) -> ApiResult<Option<EventId>> {
    query
        .after
        .as_deref()
        .map(|id| {
            id.parse::<EventId>()
                .map_err(|_| invalid("`after` is not the id of an event of this list."))
        })
        .transpose()
}

/// Events as the server-wide log shows them: with the name of the space of
/// each.
pub(super) async fn hub_event_items(app: &App, rows: Vec<Event>) -> ApiResult<Vec<HubEvent>> {
    let mut view = EventView {
        names: HashMap::new(),
    };
    let mut spaces: HashMap<SpaceId, Option<String>> = HashMap::new();
    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        let space = match row.space_id {
            Some(id) => {
                if let std::collections::hash_map::Entry::Vacant(e) = spaces.entry(id) {
                    let name = app.store.space(id).await?.map(|s| s.name.to_string());
                    e.insert(name);
                }
                spaces.get(&id).cloned().flatten()
            }
            None => None,
        };
        let space_gone = row.space_id.is_some() && space.is_none();
        let event = view.out(app, row).await;
        items.push(HubEvent {
            id: event.id,
            at: event.at,
            kind: event.kind,
            reason: event.reason,
            actor: event.actor,
            actor_gone: event.actor_gone,
            space,
            space_gone,
            detail: event.detail,
        });
    }
    Ok(items)
}

/// `GET /events`: the events of every space and the Hub's own, for an
/// administrator, with the filters of a space's events but `follow`.
pub async fn hub_events(
    State(app): State<Arc<App>>,
    _caller: Caller,
    Query(query): Query<HubEventsQuery>,
) -> ApiResult<Response> {
    let after = after_of(&query)?;
    let since = query.since.map(Timestamp::as_millis);
    let limit = page_limit(query.limit);
    // Events on their way to the database are written first.
    app.events.flush().await;
    let mut rows = app
        .store
        .list_all_events_after(after, since, limit + 1)
        .await?;
    let more = rows.len() > limit as usize;
    rows.truncate(limit as usize);
    let next = if more {
        rows.last().map(|e| e.id.to_string())
    } else {
        None
    };
    let items = hub_event_items(&app, rows).await?;
    Ok(ok(&Page { items, next }))
}

pub async fn events(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    Query(query): Query<EventsQuery>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let granted = caller.space(&app, &name).await?;
    let space = granted.space.id;
    let since = query.since.map(Timestamp::as_millis);
    let parse = |id: &str| {
        id.parse::<EventId>()
            .map_err(|_| invalid("`after` is not the id of an event of this list."))
    };
    let mut view = EventView {
        names: HashMap::new(),
    };
    if !query.follow.unwrap_or(false) {
        let after = query.after.as_deref().map(parse).transpose()?;
        let limit = page_limit(query.limit);
        // Events on their way to the database are written first.
        app.events.flush().await;
        let mut rows = app
            .store
            .list_events_after(space, after, since, limit + 1)
            .await?;
        let more = rows.len() > limit as usize;
        rows.truncate(limit as usize);
        let next = if more {
            rows.last().map(|e| e.id.to_string())
        } else {
            None
        };
        let mut items = Vec::with_capacity(rows.len());
        let settings = caller.holds_in(&app, &granted, Perm::SpaceSettingsRead);
        for mut row in rows {
            if !settings {
                without_volume(&mut row);
            }
            items.push(view.out(&app, row).await);
        }
        return Ok(ok(&Page { items, next }));
    }
    // A client that reconnects goes on after the last event it has.
    let mut after = match sse::last_event_id(&headers).or(query.after.as_deref()) {
        Some(id) => Some(parse(id)?),
        None => None,
    };
    let again = caller.again_later();
    let streaming = Arc::clone(&app);
    follow::stream(
        &streaming,
        &caller,
        space,
        move |sender: Sender| async move {
            loop {
                let Ok(rows) = app
                    .store
                    .list_events_after(space, after, since, MAX_LIMIT)
                    .await
                else {
                    // The database is away; the client connects again.
                    return;
                };
                let full = rows.len() == MAX_LIMIT as usize;
                // Asked again for each: a stream stays open for long.
                let settings = if rows.iter().any(|row| of_a_volume(&row.kind)) {
                    match reads_settings_now(&app, &again, space).await {
                        Some(reads) => reads,
                        // The client connects again.
                        None => return,
                    }
                } else {
                    false
                };
                for mut row in rows {
                    after = Some(row.id);
                    if !settings {
                        without_volume(&mut row);
                    }
                    let event = view.out(&app, row).await;
                    if !sender.send(&event.to_frame()).await {
                        return;
                    }
                }
                if !full
                    && sender
                        .until_closed(tokio::time::sleep(POLL))
                        .await
                        .is_none()
                {
                    return;
                }
            }
        },
    )
}
