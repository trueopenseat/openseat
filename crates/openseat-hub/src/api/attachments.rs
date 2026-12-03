//! Attaching integrations to spaces, the owner's approval and viewers'
//! grants (stage 2b, milestone 2b.3).

use super::{ApiResult, Caller, Json, Role, forbidden, no_content, ok, space_for, user_name};
use crate::state::App;
use axum::extract::{Path, State};
use axum::response::Response;
use openseat_deploy::approval;
use openseat_store::model::{self, Space, SpaceKind};
use openseat_store::repo::{AddressRepo, IntegrationRepo, SpaceRepo, StoreError};
use openseat_types::api::Timestamp;
use openseat_types::api::addresses::AddressKind;
use openseat_types::api::hub_socket::{Attach, AttachedAs, Attachment, Grant};
use openseat_types::api::integrations::{ConnectionState, IntegrationKind};
use openseat_types::api::meta::ContentMode;
use openseat_types::api::tokens::Needed;
use openseat_types::event::{Event, EventSink};
use openseat_types::id::GrantId;
use openseat_types::{Error, ErrorCode};
use serde_json::json;
use std::sync::Arc;

async fn attachment_out(app: &App, a: &model::Attachment, name: &str) -> Attachment {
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
    Ok(Grant {
        id: g.id.to_string(),
        space: space.map(|s| s.name.to_string()).unwrap_or_default(),
        owner: user_name(app, g.owner_id).await,
        integration: integration.map(|i| i.name).unwrap_or_default(),
        account: g.account_id.clone(),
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
    let granted = space_for(&app, &caller.p, &name, Role::Collaborator, Needed::Read).await?;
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

fn only_the_owner(space: &Space, what: &str) -> super::ApiError {
    forbidden(format!(
        "Only the owner of space `{}` can {what}.",
        space.name
    ))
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
    let granted = space_for(&app, &caller.p, &name, Role::Viewer, Needed::Deploy).await?;
    let space = granted.space;
    let now = app.now();
    let integration = super::integrations::by_name(&app, &integration_name).await?;
    match body.attached_as {
        AttachedAs::Service => {
            caller.require_admin()?;
            if integration.kind != IntegrationKind::Service {
                return Err(kind_mismatch(format!(
                    "`{}` is not a service integration; attach it `--as viewer` or `--as owner`.",
                    integration.name
                )));
            }
        }
        AttachedAs::Viewer | AttachedAs::Owner => {
            if caller.user_id() != space.owner_id {
                return Err(only_the_owner(
                    &space,
                    "attach an integration for its viewers or its owner",
                ));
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
            if space.kind != SpaceKind::Job {
                return Err(refused(format!(
                    "Space `{}` is a service; only a job can use its owner's token.",
                    space.name
                )));
            }
            let connected = app
                .store
                .connection(space.owner_id, integration.id)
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
    let attachment = model::Attachment {
        space_id: space.id,
        integration_id: integration.id,
        attached_as: body.attached_as,
        attached_by: caller.user_id(),
        attached_at: now,
    };
    app.store.put_attachment(&attachment).await?;
    if body.attached_as == AttachedAs::Owner {
        // The owner attaching their own token puts the state as it is in
        // place.
        let everything = approval::everything(&space, caller.user_id(), now);
        app.store.set_approved(space.id, &everything, now).await?;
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

pub async fn detach(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path((name, integration_name)): Path<(String, String)>,
) -> ApiResult<Response> {
    let granted = space_for(&app, &caller.p, &name, Role::Viewer, Needed::Deploy).await?;
    let space = granted.space;
    let now = app.now();
    let integration = super::integrations::by_name(&app, &integration_name).await?;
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
    if attachment.attached_as == AttachedAs::Service {
        caller.require_admin()?;
    } else if caller.user_id() != space.owner_id {
        return Err(only_the_owner(&space, "detach this integration"));
    }
    caller.p.require_recent_sign_in(now)?;
    app.store
        .delete_attachment(space.id, integration.id)
        .await?;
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

pub async fn approve(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    let granted = space_for(&app, &caller.p, &name, Role::Viewer, Needed::Deploy).await?;
    let space = granted.space;
    if caller.user_id() != space.owner_id {
        return Err(only_the_owner(&space, "approve its state"));
    }
    let now = app.now();
    caller.p.require_recent_sign_in(now)?;
    let everything = approval::everything(&space, caller.user_id(), now);
    app.store.set_approved(space.id, &everything, now).await?;
    let view = approval::view(&everything, &space);
    app.events.record(
        Event::new("space.owner_approved", now)
            .space(space.id)
            .actor(caller.user_id(), Some(caller.ctx.client))
            .detail(json!({ "state": view.current_state })),
    );
    Ok(ok(&view))
}

/// Switches the space's access to its own state; for `PATCH
/// /spaces/{name}`. Only the owner, with a recent sign-in (B14).
pub async fn set_self_access(app: &App, caller: &Caller, space: &Space, on: bool) -> ApiResult<()> {
    if caller.user_id() != space.owner_id {
        return Err(only_the_owner(space, "switch its access to its own state"));
    }
    let now = app.now();
    caller.p.require_recent_sign_in(now)?;
    app.store.set_self_access(space.id, on, now).await?;
    app.events.record(
        Event::new("space.self_access_changed", now)
            .space(space.id)
            .actor(caller.user_id(), Some(caller.ctx.client))
            .detail(json!({ "self_access": on })),
    );
    Ok(())
}

pub async fn my_grants(State(app): State<Arc<App>>, caller: Caller) -> ApiResult<Response> {
    caller.p.require(Needed::Read, None)?;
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
    caller.p.require(Needed::Deploy, None)?;
    match withdraw(&app, &caller, &id).await? {
        Some(_) => Ok(no_content()),
        None => Err(StoreError::NotFound.into()),
    }
}
