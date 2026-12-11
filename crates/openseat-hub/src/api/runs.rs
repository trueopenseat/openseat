//! Runs of scripts and documents, their logs, and the outputs they
//! published.

use super::sse::{self, Sender};
use super::{
    ApiResult, Caller, Query, Role, accepted, invalid, not_found, ok, space_by_id_for, space_for,
    user_name,
};
use crate::state::App;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::Response;
use openseat_exec::runs::run_log;
use openseat_store::model;
use openseat_store::repo::{DeploymentRepo, RunRepo};
use openseat_types::api::deployments::{DeploymentLogQuery, LineEvent};
use openseat_types::api::runs::{
    CreateRun, Output, OutputsQuery, Run, RunLogEvent, RunResultEvent, RunState, RunTrigger,
};
use openseat_types::api::tokens::Needed;
use openseat_types::api::{LogStream, Page, PageQuery, Timestamp, page_limit};
use openseat_types::id::{OutputId, RunId, SpaceName};
use openseat_types::shared::files;
use openseat_types::{Error, ErrorCode};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// How often a followed log is looked at for more.
const POLL: Duration = Duration::from_millis(300);

/// The longest line sent as one event. A longer one is sent in pieces.
const MAX_LINE: usize = 64 * 1024;

/// The output a run left, by its id: an output has the id of its run.
fn output_id_of(run: RunId) -> Option<OutputId> {
    run.to_string().parse().ok()
}

pub async fn run_out(app: &App, run: model::Run, space: &SpaceName) -> ApiResult<Run> {
    // The render of a deployment that failed belongs to a version that
    // was never made.
    let version = app
        .store
        .version(run.version_id)
        .await?
        .and_then(|v| u32::try_from(v.number).ok());
    let output_id = match output_id_of(run.id) {
        Some(id) => app.store.output(id).await?.map(|output| output.id),
        None => None,
    };
    let requested_by = match run.requested_by {
        Some(user) => Some(user_name(app, user).await).filter(|name| !name.is_empty()),
        None => None,
    };
    // A run that waits because its backend refuses its runtime is shown
    // as waiting, with the refusal as its reason (C149(4)). Nothing of it
    // is stored: the reason goes when the run starts.
    let held = (run.state == RunState::Queued && run.reason.is_none())
        .then(|| app.deployer.held_by_refusal(run.id))
        .flatten();
    // So is one that waits because what an earlier start of it left on
    // its backend cannot be removed yet (C152(3)).
    let earlier = (run.state == RunState::Queued && run.reason.is_none())
        .then(|| app.deployer.held_by_earlier_try(run.id))
        .flatten();
    let (reason, message) = match (held, earlier) {
        (Some(why), _) => (
            Some(ErrorCode::BackendRuntimeRefused),
            Some(format!(
                "the run waits, queued: its backend refuses its runtime, and the run starts \
                 when the refusal has ended. {why}"
            )),
        ),
        (None, Some(why)) => (
            Some(ErrorCode::BackendRuntimeUnavailable),
            Some(format!(
                "the run waits, queued: its backend cannot yet remove what an earlier start of \
                 the run left, and the Hub asks again by itself. {why}"
            )),
        ),
        (None, None) => (run.reason, run.message),
    };
    Ok(Run {
        id: run.id,
        space: space.clone(),
        version,
        trigger: run.trigger,
        retry_of: run.retry_of,
        attempt: u32::try_from(run.attempt).unwrap_or(1),
        requested_by,
        state: run.state,
        exit_code: run.exit_code,
        reason,
        message,
        output_id,
        created_at: Timestamp::from_millis(run.created_at),
        started_at: run.started_at.map(Timestamp::from_millis),
        finished_at: run.finished_at.map(Timestamp::from_millis),
        scheduled_for: run.scheduled_for.map(Timestamp::from_millis),
        params: run.params,
        variant: (!run.variant.is_empty()).then_some(run.variant),
        hook_id: run.hook_id,
    })
}

/// The body of a request for a run: JSON, as [`super::Json`] reads it, except
/// that a `params` object that names a parameter twice is refused with
/// `params.invalid` (L4 of the review of 3d.1-B). The message names the
/// parameter, never a value.
pub struct CreateBody(CreateRun);

impl axum::extract::FromRequest<Arc<App>> for CreateBody {
    type Rejection = super::ApiError;

    async fn from_request(request: axum::extract::Request, app: &Arc<App>) -> ApiResult<Self> {
        let bytes =
            <bytes::Bytes as axum::extract::FromRequest<Arc<App>>>::from_request(request, app)
                .await
                .map_err(|e| {
                    if e.status() == axum::http::StatusCode::PAYLOAD_TOO_LARGE {
                        invalid("The request body is larger than this request may be.")
                    } else {
                        invalid("The request body could not be read.")
                    }
                })?;
        if let Some(name) = openseat_types::api::runs::param_named_twice(&bytes) {
            return Err(openseat_types::Error::new(
                openseat_types::ErrorCode::ParamsInvalid,
                format!(
                    "`params` names `{}` twice; give each parameter once",
                    openseat_types::params::shown_name(&name)
                ),
            )
            .into());
        }
        super::parse_json(&bytes).map(CreateBody)
    }
}

pub async fn create(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    CreateBody(body): CreateBody,
) -> ApiResult<Response> {
    let granted = space_for(&app, &caller.p, &name, Role::Collaborator, Needed::Run).await?;
    // Nothing of a bundle is started on a backend that lacks a protection
    // the operator requires.
    let (backend, missing) = app.missing_protections(&granted.space, &crate::state::RUN_WORK)?;
    if !missing.is_empty() {
        let names: Vec<&str> = missing.iter().map(|p| p.as_str()).collect();
        return Err(openseat_types::Error::new(
            openseat_types::ErrorCode::IsolationProtectionMissing,
            format!(
                "This Hub cannot isolate content: the required protection(s) {} are missing. \
                 The operator runs `openseat-hub check` to see what provides them.",
                names.join(", ")
            ),
        )
        .with_detail(serde_json::json!({ "missing": names, "backend": backend }))
        .into());
    }
    let request = openseat_deploy::RunRequest {
        params: body.params.unwrap_or_default(),
        variant: body.variant,
    };
    let run = app
        .deployer
        .request_run_with(
            granted.space.id,
            Some(caller.user_id()),
            &request,
            RunTrigger::Api,
        )
        .await?;
    Ok(accepted(&run_out(&app, run, &granted.space.name).await?))
}

pub async fn list(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    Query(query): Query<PageQuery>,
) -> ApiResult<Response> {
    let granted = space_for(&app, &caller.p, &name, Role::Viewer, Needed::Read).await?;
    let full = sees_in_full(&app, &caller, &granted);
    let limit = page_limit(query.limit);
    let before = match &query.after {
        Some(after) => Some(
            after
                .parse::<RunId>()
                .map_err(|_| invalid("`after` is not the `next` of a page of this list."))?,
        ),
        None => None,
    };
    // One more than the page, to know whether another page follows.
    let mut rows = app
        .store
        .list_runs(granted.space.id, before, limit + 1)
        .await?;
    let more = rows.len() > limit as usize;
    rows.truncate(limit as usize);
    let next = if more {
        rows.last().map(|run| run.id.to_string())
    } else {
        None
    };
    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        if !full && belongs_to_a_deployment(&row) {
            continue;
        }
        let mut run = run_out(&app, row, &granted.space.name).await?;
        if !full {
            for_viewer(&mut run);
        }
        items.push(run);
    }
    Ok(ok(&Page { items, next }))
}

/// Whether the caller sees a run in full (DB-36): a collaborator or an
/// owner of the space. A viewer reads the run without the values it was
/// given, without the words about the backend or the node, and not at all
/// the runs of deployments and rollbacks, which belong to the deployments.
fn sees_in_full(app: &App, caller: &Caller, granted: &super::Granted) -> bool {
    super::acts_as_collaborator(app, &caller.p, granted)
}

/// What a viewer is not shown of a run's end.
const NEUTRAL: &str = "The run did not end as expected. A collaborator of the space can say why.";

fn viewer_message(reason: Option<ErrorCode>, message: Option<String>) -> Option<String> {
    match (reason, message) {
        (Some(code), Some(_)) if !code.as_str().starts_with("run.") => Some(NEUTRAL.to_owned()),
        (_, message) => message,
    }
}

fn belongs_to_a_deployment(run: &model::Run) -> bool {
    matches!(run.trigger, RunTrigger::Deploy | RunTrigger::Rollback)
}

/// A run as a viewer sees it.
fn for_viewer(run: &mut Run) {
    run.params = None;
    run.message = viewer_message(run.reason, run.message.take());
}

/// The run with this id, if the caller has the role in its space.
async fn find(
    app: &App,
    caller: &Caller,
    id: &str,
    role: Role,
    scope: Needed,
) -> ApiResult<(model::Run, super::Granted)> {
    find_for(app, caller, id, role, |_| scope).await
}

/// As [`find`], with a scope that depends on the run.
async fn find_for(
    app: &App,
    caller: &Caller,
    id: &str,
    role: Role,
    scope: impl FnOnce(&model::Run) -> Needed,
) -> ApiResult<(model::Run, super::Granted)> {
    let what = "run with this id";
    let id: RunId = id.parse().map_err(|_| not_found(what))?;
    let Some(run) = app.store.run(id).await? else {
        return Err(not_found(what));
    };
    let granted = space_by_id_for(app, &caller.p, run.space_id, role, scope(&run), what).await?;
    Ok((run, granted))
}

pub async fn get(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let (run, granted) = find(&app, &caller, &id, Role::Viewer, Needed::Read).await?;
    let full = sees_in_full(&app, &caller, &granted);
    if !full && belongs_to_a_deployment(&run) {
        return Err(not_found("run with this id"));
    }
    let mut out = run_out(&app, run, &granted.space.name).await?;
    if !full {
        for_viewer(&mut out);
    }
    Ok(ok(&out))
}

pub async fn cancel(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    // The run of a deployment or a rollback is a step of it: to end it is
    // to make the deployment fail, which takes the scope a deployment
    // takes. A token that may only start and cancel runs may not.
    let (run, granted) = find_for(&app, &caller, &id, Role::Collaborator, |run| {
        match run.trigger {
            // `Unknown` is never stored; were one met, it takes the
            // strongest scope rather than the weakest.
            RunTrigger::Deploy | RunTrigger::Rollback | RunTrigger::Unknown => Needed::Deploy,
            RunTrigger::Api
            | RunTrigger::Retry
            | RunTrigger::SelfAccess
            | RunTrigger::Schedule
            | RunTrigger::Refresh => Needed::Run,
        }
    })
    .await?;
    let run = app
        .deployer
        .cancel_run(run.id, Some(caller.user_id()))
        .await?;
    Ok(accepted(&run_out(&app, run, &granted.space.name).await?))
}

/// `GET /spaces/{name}/outputs`: the outputs the space keeps, of the
/// default and of every variant in its settings, or of the one
/// `?variant=` names (`""` for the default).
pub async fn outputs(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    Query(query): Query<OutputsQuery>,
) -> ApiResult<Response> {
    let granted = space_for(&app, &caller.p, &name, Role::Collaborator, Needed::Read).await?;
    let space = &granted.space;
    // Newest first, as the store lists them. The outputs kept for a
    // variant that left the settings are not shown (L2): they come back
    // only with the variant.
    let mut stored = app.store.list_outputs(space.id).await?;
    stored.retain(|output| {
        output.variant.is_empty()
            || super::variants::known_variant(space, &output.variant).is_some()
    });
    if let Some(only) = query.variant.as_deref() {
        if !only.is_empty() && super::variants::known_variant(space, only).is_none() {
            return Err(Error::new(
                ErrorCode::VariantsUnknown,
                format!(
                    "Space `{}` has no variant `{}`. `openseat variants {}` lists its variants.",
                    space.name,
                    openseat_types::params::shown_name(only),
                    space.name
                ),
            )
            .into());
        }
        stored.retain(|output| output.variant == only);
    }
    // What the default and each variant serve.
    let mut current: BTreeMap<String, Option<OutputId>> = BTreeMap::new();
    for output in &stored {
        if current.contains_key(&output.variant) {
            continue;
        }
        let id = app
            .store
            .current_output(space.id, &output.variant)
            .await?
            .map(|output| output.id);
        current.insert(output.variant.clone(), id);
    }
    let items: Vec<Output> = stored
        .into_iter()
        .map(|output| Output {
            id: output.id,
            run_id: output.run_id,
            version: u32::try_from(output.version_number).unwrap_or(u32::MAX),
            size: u64::try_from(output.size).unwrap_or(0),
            file_count: u64::try_from(output.file_count).unwrap_or(0),
            index_file: output.index_file,
            current: current.get(&output.variant).copied().flatten() == Some(output.id),
            created_at: Timestamp::from_millis(output.created_at),
            variant: (!output.variant.is_empty()).then_some(output.variant),
        })
        .collect();
    Ok(ok(&super::page(
        items,
        |output| output.id.to_string(),
        query.after.as_deref(),
        query.limit,
    )?))
}

/// Reads a run's log file from a byte offset, a line at a time.
struct LogReader {
    path: PathBuf,
    offset: u64,
    partial: Vec<u8>,
}

impl LogReader {
    /// Sends what the file holds beyond what was sent. With `whole`, a
    /// last line without its line break is sent too: nothing more will
    /// come. `false` when the client has gone.
    async fn drain(&mut self, sender: &Sender, whole: bool) -> bool {
        // A log that is not there yet, or cannot be read, has no lines.
        // The file is opened again for each look, and each step is one
        // guarded call (C72, C74): a run of another node is read as far
        // as that node has synced it, and a data directory that does
        // not answer holds no request.
        if let Ok(file) = files::open(&self.path).await {
            loop {
                let chunk = match file.read_at(self.offset, 64 * 1024).await {
                    Ok(chunk) if !chunk.is_empty() => chunk,
                    Ok(_) | Err(_) => break,
                };
                self.offset += chunk.len() as u64;
                self.partial.extend_from_slice(&chunk);
                if !self.send_lines(sender, false).await {
                    return false;
                }
            }
        }
        self.send_lines(sender, whole).await
    }

    async fn send_lines(&mut self, sender: &Sender, whole: bool) -> bool {
        loop {
            let end = self.partial.iter().position(|b| *b == b'\n');
            let (line, consumed) = match end {
                Some(end) => (&self.partial[..end], end + 1),
                None if self.partial.len() >= MAX_LINE => (&self.partial[..MAX_LINE], MAX_LINE),
                None if whole && !self.partial.is_empty() => {
                    (&self.partial[..], self.partial.len())
                }
                None => return true,
            };
            let text = String::from_utf8_lossy(line);
            let mut frame = RunLogEvent::Line(LineEvent {
                // Both streams of a run go to one file.
                stream: LogStream::Stdout,
                text: text.trim_end_matches('\r').to_owned(),
            })
            .to_frame();
            // Where the next line starts: a client that reconnects with
            // this id gets the lines after it.
            let next = self.offset - (self.partial.len() - consumed) as u64;
            frame.id = Some(next.to_string());
            self.partial.drain(..consumed);
            if !sender.send(&frame).await {
                return false;
            }
        }
    }
}

fn result_of(run: &model::Run, full: bool) -> RunLogEvent {
    RunLogEvent::Result(RunResultEvent {
        state: run.state,
        reason: run.reason,
        exit_code: run.exit_code,
        message: if full {
            run.message.clone()
        } else {
            viewer_message(run.reason, run.message.clone())
        },
    })
}

pub async fn log(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(id): Path<String>,
    Query(query): Query<DeploymentLogQuery>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let (run, granted) = find(&app, &caller, &id, Role::Viewer, Needed::Read).await?;
    let full = sees_in_full(&app, &caller, &granted);
    if !full && belongs_to_a_deployment(&run) {
        return Err(not_found("run with this id"));
    }
    // A client that reconnects says where it was; the stream goes on
    // from there.
    let offset = sse::last_event_id(&headers)
        .and_then(|id| id.parse::<u64>().ok())
        .unwrap_or(0);
    let mut reader = LogReader {
        path: run_log(&app.layout, run.id),
        offset,
        partial: Vec::new(),
    };
    let id = run.id;
    let space = run.space_id;
    if !query.follow.unwrap_or(false) {
        // What there is now. The result is sent only if the run is over.
        return Ok(sse::stream(move |sender: Sender| async move {
            let over = run.state.is_terminal();
            if reader.drain(&sender, over).await && over {
                let _ = sender.send(&result_of(&run, full).to_frame()).await;
            }
        }));
    }
    let producer = Arc::clone(&app);
    super::follow::stream(
        &app,
        &caller,
        space,
        Role::Viewer,
        move |sender: Sender| async move {
            let app = producer;
            loop {
                // The state is read before the file: what a run wrote before
                // it ended is then in the file when its end is seen.
                let now = match app.store.run(id).await {
                    Ok(Some(run)) => run,
                    // Its record is gone, or the database does not answer:
                    // the client connects again.
                    _ => return,
                };
                let over = now.state.is_terminal();
                if !reader.drain(&sender, over).await {
                    return;
                }
                if over {
                    let _ = sender.send(&result_of(&now, full).to_frame()).await;
                    return;
                }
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
