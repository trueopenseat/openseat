//! Spaces: create, list, read, change settings, delete.

use super::changes::change_out;
use super::{
    ApiResult, Caller, IfMatch, Json, Query, Role, accepted, created, forbidden, invalid,
    no_content, ok, page, space_for, user_name,
};
use crate::state::App;
use axum::extract::{Path, State};
use axum::response::Response;
use openseat_auth::access::{self, SpaceAccess, Who};
use openseat_deploy::SettingsOutcome;
use openseat_store::model;
use openseat_store::repo::{
    AccessRepo, DeploymentRepo, IntegrationRepo, SpaceRepo, StoreError, UserRepo,
};
use openseat_types::api::spaces::{
    CreateSpace, CurrentOutput, LastRun, Space, SpaceKind, SpaceListQuery, SpaceState,
    SpaceSummary, UpdateSpace,
};
use openseat_types::api::tokens::Needed;
use openseat_types::api::{Page, Timestamp};
use openseat_types::id::UserId;
use openseat_types::project::Visibility;
use openseat_types::{Error, ErrorCode};
use std::sync::Arc;

const MAX_TITLE_CHARS: usize = 200;

/// What a space is doing, and when the next probe start is due.
async fn state_of(app: &App, space: &model::Space) -> (SpaceState, Option<Timestamp>) {
    if space.active_version_id.is_none() {
        return (SpaceState::NotDeployed, None);
    }
    if app
        .deployer
        .platform_changed(space.id)
        .await
        .unwrap_or(false)
    {
        return (SpaceState::PlatformChanged, None);
    }
    match app.dispatcher.status(space.id) {
        Some(status) => (
            status.state,
            status.next_probe_at.map(Timestamp::from_millis),
        ),
        // Deployed, and the dispatcher has nothing of it: it starts on
        // the next request.
        None => (SpaceState::Idle, None),
    }
}

async fn active_version(app: &App, space: &model::Space) -> ApiResult<Option<u32>> {
    let Some(id) = space.active_version_id else {
        return Ok(None);
    };
    Ok(app
        .store
        .version(id)
        .await?
        .and_then(|v| u32::try_from(v.number).ok()))
}

/// Where the space is shown: its primary address.
async fn url_of(app: &App, space: &model::Space) -> ApiResult<String> {
    Ok(app.deployer.primary_url(space).await?)
}

fn kind_out(kind: model::SpaceKind) -> SpaceKind {
    match kind {
        model::SpaceKind::Service => SpaceKind::Service,
        model::SpaceKind::Job => SpaceKind::Job,
    }
}

/// What a script or a document is doing. `None` for a service.
async fn job_of(app: &App, space: &model::Space) -> ApiResult<Option<openseat_deploy::JobStatus>> {
    Ok(app.deployer.job_status(space).await?)
}

/// The space as `viewer` sees it: its owner also sees whether its state
/// is approved (B13).
pub async fn space_out(app: &App, space: model::Space, viewer: UserId) -> ApiResult<Space> {
    let hub = app.store.space_hub(space.id).await?;
    let owner_approval = if viewer == space.owner_id {
        Some(super::attachments::approval_out(app, &hub.approved, &space).await?)
    } else {
        None
    };
    let job = job_of(app, &space).await?;
    let (state, next_probe_at) = match &job {
        Some(job) => (job.state, None),
        None => state_of(app, &space).await,
    };
    let current_output = job
        .as_ref()
        .and_then(|job| job.current_output.as_ref())
        .map(|output| CurrentOutput {
            run_id: output.run_id,
            version: u32::try_from(output.version_number).unwrap_or(u32::MAX),
        });
    let last_run = job
        .as_ref()
        .and_then(|job| job.last_run.as_ref())
        .map(|run| LastRun {
            id: run.id,
            state: run.state,
            reason: run.reason,
        });
    Ok(Space {
        id: space.id,
        type_missing: app.registry.get(&space.content_type).is_none(),
        current_output,
        last_run,
        url: url_of(app, &space).await?,
        content_type: space.content_type.clone(),
        kind: kind_out(space.kind),
        owner: user_name(app, space.owner_id).await,
        visibility: space.visibility,
        state,
        next_probe_at,
        active_version: active_version(app, &space).await?,
        name: space.name,
        title: space.title,
        settings: space.settings,
        self_access: hub.self_access,
        owner_approval,
        revision: space.revision,
        created_at: Timestamp::from_millis(space.created_at),
        updated_at: Timestamp::from_millis(space.updated_at),
    })
}

async fn summary_out(app: &App, space: model::Space) -> ApiResult<SpaceSummary> {
    let state = match job_of(app, &space).await? {
        Some(job) => job.state,
        None => state_of(app, &space).await.0,
    };
    Ok(SpaceSummary {
        id: space.id,
        url: url_of(app, &space).await?,
        content_type: space.content_type.clone(),
        kind: kind_out(space.kind),
        owner: user_name(app, space.owner_id).await,
        visibility: space.visibility,
        state,
        active_version: active_version(app, &space).await?,
        name: space.name,
        title: space.title,
        updated_at: Timestamp::from_millis(space.updated_at),
    })
}

/// Refuses `public` where the backend does not separate content from the
/// Hub: what such a Hub runs is not shown to the world.
pub fn check_visibility(app: &App, visibility: Visibility) -> ApiResult<()> {
    if visibility == Visibility::Public && !app.public_spaces_allowed() {
        return Err(Error::new(
            ErrorCode::IsolationProtectionMissing,
            "This Hub runs content on the testing-only `process` backend, which does not \
             isolate it. Public spaces are not available here; use `private` or `all_users`.",
        )
        .into());
    }
    Ok(())
}

pub async fn list(
    State(app): State<Arc<App>>,
    caller: Caller,
    Query(query): Query<SpaceListQuery>,
) -> ApiResult<Response> {
    caller.p.require(Needed::Read, None)?;
    let subject = caller.p.subject();
    let owner = match &query.owner {
        Some(name) => match app.store.user_by_name(name).await? {
            Some(user) => Some(user.id),
            // Nobody of that name owns anything.
            None => return Ok(ok(&Page::<SpaceSummary>::last(Vec::new()))),
        },
        None => None,
    };
    let q = query.q.as_deref().map(str::to_lowercase);
    let mut visible = Vec::new();
    for space in app.store.list_spaces().await? {
        if query
            .content_type
            .as_ref()
            .is_some_and(|t| *t != space.content_type)
            || owner.is_some_and(|o| o != space.owner_id)
        {
            continue;
        }
        if let Some(q) = &q {
            let in_title = space
                .title
                .as_deref()
                .is_some_and(|t| t.to_lowercase().contains(q));
            if !space.name.as_str().contains(q.as_str()) && !in_title {
                continue;
            }
        }
        // A token limited to one space lists that space only.
        if !caller.p.allows(Needed::Read, Some(&space.name)) {
            continue;
        }
        let rules = app.store.list_access_rules(space.id).await?;
        if access::may_open(Who::User(&subject), &SpaceAccess::of(&space, &rules)) {
            visible.push(space);
        }
    }
    visible.sort_by(|a, b| a.name.as_str().cmp(b.name.as_str()));
    let page = page(
        visible,
        |s| s.name.to_string(),
        query.after.as_deref(),
        query.limit,
    )?;
    let mut items = Vec::with_capacity(page.items.len());
    for space in page.items {
        items.push(summary_out(&app, space).await?);
    }
    Ok(ok(&Page {
        items,
        next: page.next,
    }))
}

fn check_title(title: Option<&str>) -> ApiResult<()> {
    match title {
        Some(title)
            if title.chars().count() > MAX_TITLE_CHARS || title.chars().any(char::is_control) =>
        {
            Err(invalid(format!(
                "A title has at most {MAX_TITLE_CHARS} characters and no control characters."
            )))
        }
        _ => Ok(()),
    }
}

pub async fn create(
    State(app): State<Arc<App>>,
    caller: Caller,
    Json(body): Json<CreateSpace>,
) -> ApiResult<Response> {
    if !access::may_create_space(&caller.p.subject()) {
        return Err(forbidden(
            "Creating a space needs the server role `publisher`. Ask an administrator.",
        ));
    }
    caller.p.require(Needed::Deploy, Some(&body.name))?;
    if body.name.is_reserved() {
        return Err(invalid(format!(
            "`{}` is a reserved name; choose another name for the space.",
            body.name
        )));
    }
    check_title(body.title.as_deref())?;
    if app.registry.get(&body.content_type).is_none() {
        let known: Vec<String> = app.registry.list().into_iter().map(|t| t.name).collect();
        return Err(invalid(format!(
            "This Hub has no content type `{}`. It has: {}.",
            body.content_type,
            known.join(", ")
        )));
    }
    if let Some(visibility) = body.visibility {
        check_visibility(&app, visibility)?;
    }
    if app.store.space_by_name(body.name.as_str()).await?.is_some() {
        return Err(StoreError::NameTaken.into());
    }
    let (space, made) = app
        .deployer
        .ensure_space(
            &body.name,
            &body.content_type,
            body.title.clone(),
            body.visibility,
            caller.user_id(),
        )
        .await?;
    if !made {
        // Someone else created it between the check and the insert.
        return Err(StoreError::NameTaken.into());
    }
    app.space_changed(&space);
    Ok(created(&space_out(&app, space, caller.user_id()).await?))
}

pub async fn get(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    let granted = space_for(&app, &caller.p, &name, Role::Viewer, Needed::Read).await?;
    Ok(ok(&space_out(&app, granted.space, caller.user_id()).await?))
}

pub async fn update(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    IfMatch(revision): IfMatch,
    Json(body): Json<UpdateSpace>,
) -> ApiResult<Response> {
    let granted = space_for(&app, &caller.p, &name, Role::Collaborator, Needed::Deploy).await?;
    let mut space = granted.space;
    if space.revision != revision {
        return Err(StoreError::Conflict.into());
    }
    // Everything is checked before anything is stored.
    let settings = body.apply(&space.settings)?;
    if let Some(title) = &body.title {
        check_title(title.as_deref())?;
    }
    if body.self_access.is_some() {
        super::attachments::may_set_self_access(&app, &caller, &space)?;
    }
    // All or nothing (L3 of the second review, L5 of the third): the
    // settings go first, with the revision the caller read, because the
    // deployer can still refuse them (`plan.limit_exceeded`,
    // `conflict.revision`, ...). The title and the self-access are then
    // stored together, on the revision the settings left, so that nothing
    // the caller did not see is overwritten. Settings that need a change
    // replacing the instances, which can still fail after the answer
    // `202`, are not taken together with a title or a self-access.
    let title = body.title.clone().filter(|title| *title != space.title);
    let others = title.is_some() || body.self_access.is_some();
    let mut outcome = None;
    if settings != space.settings {
        if others
            && app
                .deployer
                .settings_need_change(space.id, &settings)
                .await?
        {
            return Err(mixed_with_a_change(&space.name));
        }
        let changed = app
            .deployer
            .change_settings(
                space.id,
                caller.user_id(),
                settings,
                Some(space.revision),
                false,
            )
            .await?;
        match &changed {
            SettingsOutcome::Applied(stored) => space = (**stored).clone(),
            // A deployment in between made the settings need a change: it
            // goes on, and the rest of the request is not stored.
            SettingsOutcome::Change(change) if others => {
                app.space_changed(&space);
                return Err(Error::new(
                    ErrorCode::ConflictRevision,
                    format!(
                        "The settings of space `{}` now need a change that restarts its \
                         instances, started as change {}; the title and the self-access were \
                         not stored. Send them in a request of their own.",
                        space.name, change.id
                    ),
                )
                .into());
            }
            SettingsOutcome::Change(_) => {}
        }
        app.space_changed(&space);
        outcome = Some(changed);
    }
    if others {
        let mut next = space.clone();
        if let Some(title) = title {
            next.title = title;
        }
        next.updated_at = app.now();
        space = app
            .store
            .update_title_and_self_access(&next, body.self_access)
            .await?;
        app.space_changed(&space);
        if let Some(on) = body.self_access {
            super::attachments::self_access_changed(&app, &caller, &space, on);
        }
    }
    match outcome {
        Some(SettingsOutcome::Change(change)) => {
            Ok(accepted(&change_out(&app, change, &space.name)))
        }
        _ => Ok(ok(&space_out(&app, space, caller.user_id()).await?)),
    }
}

/// The refusal of a request that sets a title or the self-access together
/// with settings that restart the space's instances.
fn mixed_with_a_change(name: &openseat_types::id::SpaceName) -> super::ApiError {
    Error::new(
        ErrorCode::RequestInvalid,
        format!(
            "These settings of space `{name}` restart its instances, which can still fail after \
             the request is answered; change them in a request without a title or \
             `self_access`, and those in a request of their own."
        ),
    )
    .into()
}

pub async fn delete(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    let granted = space_for(&app, &caller.p, &name, Role::Owner, Needed::Deploy).await?;
    app.deployer
        .delete_space(granted.space.id, Some(caller.user_id()))
        .await?;
    app.space_changed(&granted.space);
    Ok(no_content())
}
