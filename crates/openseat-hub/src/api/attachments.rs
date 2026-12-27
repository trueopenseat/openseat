//! Attaching integrations to spaces, the owner's approval and viewers'
//! grants (stage 2b, milestone 2b.3).

use super::route_table::VIEWERS_IN_A_GALAXY;
use super::{ApiResult, Caller, Json, changed_elsewhere, no_content, ok, owner_out, user_name};
use crate::state::App;
use axum::extract::{Path, State};
use axum::response::Response;
use openseat_deploy::approval;
use openseat_store::model::{self, Owner, Space, SpaceKind};
use openseat_store::repo::{
    AddressRepo, DeploymentRepo, EventRepo, IntegrationRepo, SpaceRepo, StoreError,
};
use openseat_types::api::Timestamp;
use openseat_types::api::addresses::AddressKind;
use openseat_types::api::hub_socket::{
    Approve, Attach, AttachedAs, Attachment, Grant, OwnerApproval, StateChange,
};
use openseat_types::api::integrations::{ConnectionState, IntegrationKind};
use openseat_types::api::meta::ContentMode;
use openseat_types::event::{Event, EventSink};
use openseat_types::id::GrantId;
use openseat_types::{Error, ErrorCode};
use serde_json::json;
use std::sync::Arc;

pub(super) async fn attachment_out(app: &App, a: &model::Attachment, name: &str) -> Attachment {
    Attachment {
        integration: name.to_owned(),
        attached_as: a.attached_as,
        attached_by: user_name(app, a.attached_by).await,
        attached_at: Timestamp::from_millis(a.attached_at),
    }
}

pub async fn grant_out(app: &App, g: &model::Grant) -> ApiResult<Grant> {
    let space = app.store.space(g.space_id).await?;
    let integration = app.store.integration(g.integration_id).await?;
    // The account's name is the connection's, while it is the account the
    // grant was given for; the id otherwise (§8).
    let account = app
        .store
        .connection(g.user_id, g.integration_id)
        .await?
        .filter(|c| c.account_id == g.account_id)
        .map_or_else(|| g.account_id.clone(), |c| c.account_name);
    Ok(Grant {
        id: g.id.to_string(),
        space: space.map(|s| s.name.to_string()).unwrap_or_default(),
        owner: owner_out(app, g.owner).await?.0,
        integration: integration.map(|i| i.name).unwrap_or_default(),
        account,
        account_id: g.account_id.clone(),
        scopes: g.granted_scopes.clone(),
        granted_at: Timestamp::from_millis(g.granted_at),
        last_used_at: g.last_used_at.map(Timestamp::from_millis),
    })
}

pub async fn list(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    let granted = caller.space(&app, &name).await?;
    let mut out = Vec::new();
    for a in app.store.attachments(granted.space.id).await? {
        let integration = app
            .store
            .integration(a.integration_id)
            .await?
            .map(|i| i.name)
            .unwrap_or_default();
        out.push(attachment_out(&app, &a, &integration).await);
    }
    Ok(ok(&out))
}

fn refused(message: impl Into<String>) -> super::ApiError {
    Error::new(ErrorCode::IntegrationAttachRefused, message).into()
}

fn kind_mismatch(message: impl Into<String>) -> super::ApiError {
    Error::new(ErrorCode::IntegrationKindMismatch, message).into()
}

/// Whether the space has a custom domain, which `host` mode requires of
/// a space attached for viewers (B12).
async fn has_domain(app: &App, space: &Space) -> ApiResult<bool> {
    Ok(app
        .store
        .addresses_of_space(space.id)
        .await?
        .iter()
        .any(|a| a.kind == AddressKind::Domain))
}

/// Why an attachment for viewers cannot be used now, if it cannot: in
/// `host` mode the space must have a custom domain (B12), and the last
/// one may have been removed since the integration was attached. Checked
/// at every token request and on the connect and consent pages.
pub async fn viewer_attachment_problem(
    app: &App,
    space: &Space,
) -> Result<Option<String>, StoreError> {
    if app.config.content.mode != ContentMode::Host {
        return Ok(None);
    }
    let addresses = app.store.addresses_of_space(space.id).await?;
    if addresses.iter().any(|a| a.kind == AddressKind::Domain) {
        return Ok(None);
    }
    Ok(Some(format!(
        "space `{}` is served on the content host, where any other space could act as its \
         viewers, so it cannot use an integration for them until it has a custom domain again",
        space.name
    )))
}

pub async fn attach(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path((name, integration_name)): Path<(String, String)>,
    Json(body): Json<Attach>,
) -> ApiResult<Response> {
    attach_noting(app, caller, name, integration_name, body, None).await
}

/// The integration `name` stands for, which must be the one with id
/// `noted` when a review noted it: the integration that is checked is the
/// one the handler goes on with, so the check and the write are one step
/// (DB-31 (5)).
pub(crate) async fn integration_noted(
    app: &App,
    name: &str,
    noted: Option<&str>,
) -> ApiResult<model::Integration> {
    let integration = super::integrations::by_name(app, name).await?;
    if noted.is_some_and(|id| integration.id.to_string() != id) {
        return Err(Error::new(
            ErrorCode::ReviewObjectChanged,
            "a name of this review stands for another integration than it did",
        )
        .into());
    }
    Ok(integration)
}

/// [`attach`] for a review, with the id of the integration the review noted.
pub async fn attach_noting(
    app: Arc<App>,
    caller: Caller,
    name: String,
    integration_name: String,
    body: Attach,
    noted: Option<&str>,
) -> ApiResult<Response> {
    const FOR_A_PERSON: &str = "attach an integration for its viewers or its owner";
    let granted = caller.space(&app, &name).await?;
    let in_a_galaxy = matches!(granted.space.owner, Owner::Galaxy(_));
    match body.attached_as {
        AttachedAs::Service => {}
        // Whoever deploys to a galaxy's space controls the code that asks
        // for the viewers' tokens, and the consent page says so.
        AttachedAs::Viewer if in_a_galaxy => {
            caller.case(Some(&granted), VIEWERS_IN_A_GALAXY, FOR_A_PERSON)?;
        }
        AttachedAs::Viewer | AttachedAs::Owner => {
            granted.owned_by_an_account("attach an integration as its owner")?;
        }
    }
    let space = granted.space.clone();
    let now = app.now();
    let integration = integration_noted(&app, &integration_name, noted).await?;
    match body.attached_as {
        AttachedAs::Service => {
            caller.case(Some(&granted), "service", "")?;
            if integration.kind != IntegrationKind::Service {
                return Err(kind_mismatch(format!(
                    "`{}` is not a service integration; attach it `--as viewer` or `--as owner`.",
                    integration.name
                )));
            }
        }
        AttachedAs::Viewer | AttachedAs::Owner => {
            if !in_a_galaxy {
                caller.owner_person(&granted, FOR_A_PERSON)?;
            }
            if integration.kind != IntegrationKind::User {
                return Err(kind_mismatch(format!(
                    "`{}` is a service integration; it can only be attached `--as service`.",
                    integration.name
                )));
            }
        }
    }
    caller.p.require_recent_sign_in(now)?;
    match body.attached_as {
        AttachedAs::Viewer => {
            if app.config.content.mode == ContentMode::Host && !has_domain(&app, &space).await? {
                return Err(refused(format!(
                    "In `host` mode an integration can be attached for viewers only to a space \
                     with a custom domain; space `{}` has none. Add one with `openseat addresses \
                     add {} <name> --domain`.",
                    space.name, space.name
                )));
            }
        }
        AttachedAs::Owner => {
            crate::api::spaces::refuse_without_type(&space)?;
            if space.kind != SpaceKind::Job {
                return Err(refused(format!(
                    "Space `{}` is a service; only a job can use its owner's token.",
                    space.name
                )));
            }
            let Some(owner) = space.owner.user() else {
                return Err(changed_elsewhere(&space).into());
            };
            let connected = app
                .store
                .connection(owner, integration.id)
                .await?
                .is_some_and(|c| c.state == ConnectionState::Ok);
            if !connected {
                return Err(refused(format!(
                    "You have no working connection to {}; connect with `openseat integrations \
                     connect {}` first.",
                    integration.display_name, integration.name
                )));
            }
        }
        AttachedAs::Service => {}
    }
    // The owner attaches their token to the state they saw, as they
    // approve one (M1 of the second review). Attaching approves that state
    // only while the space has no complete approval by its current owner
    // (the owner's own changes approve only the parts they changed): once
    // it has one, the space's approval is changed only by the owner's own
    // changes and by `approve`, whichever integration is attached,
    // detached or attached again.
    let mut approves = false;
    if body.attached_as == AttachedAs::Owner {
        let Some(state) = body.state.as_deref() else {
            return Err(Error::new(
                ErrorCode::RequestInvalid,
                "Attaching an integration as the owner's carries `state`: the `current_state` of `owner_approval` in `GET /api/v1/spaces/{name}`, the state you saw.",
            )
            .into());
        };
        let hub = app.store.space_hub(space.id).await?;
        let seen = approval_out(&app, &hub.approved, &space).await?;
        if state != seen.current_state {
            return Err(stale_state(&space, &seen));
        }
        approves = !approval::has_complete_approval(&hub.approved, &space);
    }
    let attachment = model::Attachment {
        space_id: space.id,
        integration_id: integration.id,
        attached_as: body.attached_as,
        attached_by: caller.user_id(),
        attached_at: now,
    };
    if body.attached_as == AttachedAs::Owner
        && app
            .store
            .source(space.id)
            .await?
            .is_some_and(|source| source.follow)
    {
        return Err(super::sources::follow_owner_integration(&space.name));
    }
    match app.store.put_attachment(&attachment, space.owner).await {
        Ok(()) => {}
        // The space has another owner, or following was turned on meanwhile.
        Err(StoreError::Conflict) => {
            let as_owner = body.attached_as == AttachedAs::Owner;
            if let Some(moved) = moved_meanwhile(&app, &caller, &space, as_owner).await? {
                return Err(moved);
            }
            return Err(super::sources::follow_owner_integration(&space.name));
        }
        Err(e) => return Err(e.into()),
    }
    if approves {
        // Not the backend: only `approve` approves it (C56).
        let previous = app.store.space_hub(space.id).await?.approved;
        let everything =
            approval::everything_but_the_backend(&previous, &space, caller.user_id(), now);
        app.store.set_approved(space.id, &everything, now).await?;
        app.events.record(
            Event::new("space.owner_approved", now)
                .space(space.id)
                .actor(caller.user_id(), Some(caller.ctx.client))
                .detail(
                    json!({ "state": approval::view(&everything, &space, false).current_state }),
                ),
        );
    }
    app.events.record(
        Event::new("integration.attached", now)
            .space(space.id)
            .actor(caller.user_id(), Some(caller.ctx.client))
            .detail(json!({
                "integration": integration.name,
                "as": body.attached_as.as_str(),
            })),
    );
    Ok(ok(
        &attachment_out(&app, &attachment, &integration.name).await
    ))
}

/// Why nothing was written to a space that has another owner than `read`,
/// which the request was allowed under; none if the owner is the same.
/// Whoever may not open the space now is told what is told of a space that is
/// not there. `as_owner` is the act of an account that owns the space.
async fn moved_meanwhile(
    app: &App,
    caller: &Caller,
    read: &Space,
    as_owner: bool,
) -> ApiResult<Option<super::ApiError>> {
    let opens = app
        .auth
        .cache()
        .user_may_open(caller.user_id(), read.id)
        .await;
    let now = app.store.space(read.id).await?;
    let Some(now) = now.filter(|_| opens == Some(true)) else {
        return Err(super::not_found("space with this name"));
    };
    if now.owner == read.owner {
        return Ok(None);
    }
    if as_owner && matches!(now.owner, Owner::Galaxy(_)) {
        return Ok(Some(changed_elsewhere(&now).into()));
    }
    Ok(Some(another_owner(&now)))
}

fn another_owner(space: &Space) -> super::ApiError {
    Error::new(
        ErrorCode::ConflictRevision,
        format!(
            "Space `{}` has another owner since this request began, and nothing was changed. \
             Look at the space again.",
            space.name
        ),
    )
    .into()
}

pub async fn detach(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path((name, integration_name)): Path<(String, String)>,
) -> ApiResult<Response> {
    detach_noting(app, caller, name, integration_name, None).await
}

/// [`detach`] for a review, with the id of the integration the review noted.
pub async fn detach_noting(
    app: Arc<App>,
    caller: Caller,
    name: String,
    integration_name: String,
    noted: Option<&str>,
) -> ApiResult<Response> {
    let granted = caller.space(&app, &name).await?;
    let space = granted.space.clone();
    let now = app.now();
    let integration = integration_noted(&app, &integration_name, noted).await?;
    let Some(attachment) = app.store.attachment(space.id, integration.id).await? else {
        return Err(Error::new(
            ErrorCode::RequestNotFound,
            format!(
                "`{}` is not attached to space `{}`.",
                integration.name, space.name
            ),
        )
        .into());
    };
    // The owner may detach whatever is attached to their space (§6); an
    // administrator, who attaches a service integration, may detach it.
    // What serves the viewers of a galaxy's space is detached by who may
    // attach it.
    let case = match (attachment.attached_as, space.owner) {
        (AttachedAs::Service, _) => "service",
        (AttachedAs::Viewer, Owner::Galaxy(_)) => VIEWERS_IN_A_GALAXY,
        (AttachedAs::Viewer | AttachedAs::Owner, _) => "personal",
    };
    caller.case(Some(&granted), case, "detach this integration")?;
    caller.p.require_recent_sign_in(now)?;
    match app
        .store
        .delete_attachment(space.id, integration.id, space.owner)
        .await
    {
        Ok(_) => {}
        Err(StoreError::Conflict) => {
            let moved = moved_meanwhile(&app, &caller, &space, false).await?;
            return Err(moved.unwrap_or_else(|| another_owner(&space)));
        }
        Err(e) => return Err(e.into()),
    }
    app.events.record(
        Event::new("integration.detached", now)
            .space(space.id)
            .actor(caller.user_id(), Some(caller.ctx.client))
            .detail(json!({
                "integration": integration.name,
                "as": attachment.attached_as.as_str(),
            })),
    );
    Ok(no_content())
}

/// Which part of the state an event of the space's log changed.
fn part_changed_by(event: &openseat_types::event::Event) -> Option<approval::Part> {
    match event.kind.as_str() {
        "version.activated" => Some(approval::Part::Version),
        // A move to another backend (stage 4).
        "space.moved" => Some(approval::Part::Backend),
        "space.settings_changed" => Some(approval::Part::Settings),
        "change.started" => match event.detail.get("kind").and_then(|k| k.as_str()) {
            Some("secrets") => Some(approval::Part::Secrets),
            Some("settings") => Some(approval::Part::Settings),
            Some("rollback") => Some(approval::Part::Version),
            _ => None,
        },
        _ => None,
    }
}

/// The owner's approval as the API shows it: whether the state is
/// approved, and what differs, with who changed it last according to the
/// space's event log (M2 of the review).
pub async fn approval_out(
    app: &App,
    approved: &model::Approved,
    space: &Space,
) -> ApiResult<OwnerApproval> {
    let mut view = approval::view(approved, space, backend_unprotected(app, space));
    let differing = approval::differing(approved, space);
    if differing.is_empty() {
        return Ok(view);
    }
    let events = app.store.list_events(Some(space.id), None, 500).await?;
    for part in differing {
        // Since this part's own approval: a later approval of another part
        // does not hide who changed this one (M1 of the fourth review).
        let since = approval::approved_at(approved, space, part).unwrap_or(0);
        let changes: Vec<&Event> = events
            .iter()
            .filter(|e| e.created_at > since && part_changed_by(e) == Some(part))
            .collect();
        let last = changes.iter().max_by_key(|e| e.created_at);
        let by = match last.and_then(|e| e.actor_id) {
            Some(id) => Some(user_name(app, id).await),
            None => None,
        };
        // What changed, where the Hub knows it (L4 of the second review):
        // the version's number, and the names, never the values, of the
        // settings and secrets the changes named.
        let version = match (part, space.active_version_id) {
            (approval::Part::Version, Some(id)) => app.store.version(id).await?.map(|v| v.number),
            _ => None,
        };
        let mut names: Vec<String> =
            if matches!(part, approval::Part::Version | approval::Part::Backend) {
                Vec::new()
            } else {
                changes
                    .iter()
                    .filter_map(|e| e.detail.get("names").and_then(|n| n.as_array()))
                    .flatten()
                    .filter_map(|n| n.as_str().map(str::to_owned))
                    .collect()
            };
        names.sort();
        names.dedup();
        view.changed.push(StateChange {
            part: part.as_str().to_owned(),
            by,
            at: last.map(|e| Timestamp::from_millis(e.created_at)),
            version,
            names,
            // What the owner approved, only if it was this owner.
            approved_backend: match part {
                approval::Part::Backend
                    if approved.by.is_some_and(|by| space.owner.is_user(by)) =>
                {
                    approved.backend.clone()
                }
                _ => None,
            },
        });
    }
    Ok(view)
}

/// Whether the Hub finds the space's backend unprotected (C50) now, by
/// what it established, shown with the owner's approval. It approves
/// nothing and withholds nothing by itself: the safeguards do
/// (`App::safeguards_apply`).
fn backend_unprotected(app: &App, space: &Space) -> bool {
    app.backend_unprotected(&app.backend_of(space))
}

/// The refusal of a state the owner saw that is no longer the space's.
pub(super) fn stale_state(space: &Space, seen: &OwnerApproval) -> super::ApiError {
    let changed: Vec<String> = seen
        .changed
        .iter()
        .map(|c| match &c.by {
            Some(by) => format!("{} (by {by})", c.part),
            None => c.part.clone(),
        })
        .collect();
    Error::new(
        ErrorCode::ConflictRevision,
        format!(
            "The state of space `{}` is no longer the one you saw; it is {}, and differs from \
             what you approved in: {}. Look at it again.",
            space.name,
            seen.current_state,
            if changed.is_empty() {
                "nothing".to_owned()
            } else {
                changed.join(", ")
            }
        ),
    )
    .into()
}

pub async fn approve(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    Json(body): Json<Approve>,
) -> ApiResult<Response> {
    let granted = caller.space(&app, &name).await?;
    caller.owner_person(&granted, "approve its state")?;
    let space = granted.space;
    let now = app.now();
    caller.p.require_recent_sign_in(now)?;
    // The owner approves the state they saw, not whatever it is by now.
    let hub = app.store.space_hub(space.id).await?;
    let seen = approval_out(&app, &hub.approved, &space).await?;
    if body.state != seen.current_state {
        return Err(stale_state(&space, &seen));
    }
    // The whole state the owner saw, its backend included (C56).
    let everything = approval::everything(&space, caller.user_id(), now);
    app.store.set_approved(space.id, &everything, now).await?;
    let view = approval::view(&everything, &space, backend_unprotected(&app, &space));
    app.events.record(
        Event::new("space.owner_approved", now)
            .space(space.id)
            .actor(caller.user_id(), Some(caller.ctx.client))
            .detail(json!({ "state": view.current_state })),
    );
    Ok(ok(&view))
}

/// Records that the owner switched the space's self-access, once it is
/// stored.
pub fn self_access_changed(app: &App, caller: &Caller, space: &Space, on: bool) {
    let now = app.now();
    app.events.record(
        Event::new("space.self_access_changed", now)
            .space(space.id)
            .actor(caller.user_id(), Some(caller.ctx.client))
            .detail(json!({ "self_access": on })),
    );
}

pub async fn my_grants(State(app): State<Arc<App>>, caller: Caller) -> ApiResult<Response> {
    let mut out = Vec::new();
    for g in app.store.grants_of_user(caller.user_id()).await? {
        out.push(grant_out(&app, &g).await?);
    }
    Ok(ok(&out))
}

/// Withdraws one of the caller's grants. Tokens already handed out stay
/// valid at the service (B15).
pub async fn withdraw(app: &App, caller: &Caller, id: &str) -> ApiResult<Option<model::Grant>> {
    let Ok(id) = id.parse::<GrantId>() else {
        return Ok(None);
    };
    match app.store.grant_by_id(id).await? {
        Some(g) if g.user_id == caller.user_id() => {}
        _ => return Ok(None),
    }
    let removed = app.store.delete_grant(id).await?;
    if let Some(g) = &removed {
        app.events.record(
            Event::new("grant.withdrawn", app.now())
                .space(g.space_id)
                .actor(caller.user_id(), Some(caller.ctx.client))
                .detail(json!({ "grant": g.id.to_string() })),
        );
    }
    Ok(removed)
}

pub async fn withdraw_grant(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    match withdraw(&app, &caller, &id).await? {
        Some(_) => Ok(no_content()),
        None => Err(StoreError::NotFound.into()),
    }
}
