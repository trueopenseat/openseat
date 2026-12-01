//! Groups, for administrators.

use super::{
    ApiResult, Caller, IfMatch, Json, Query, created, invalid, no_content, not_found, ok, page,
};
use crate::state::App;
use axum::extract::{Path, State};
use axum::response::Response;
use openseat_store::model;
use openseat_store::repo::{GroupRepo, UserRepo};
use openseat_types::api::groups::{Group, GroupBody};
use openseat_types::api::{Page, PageQuery, Timestamp};
use openseat_types::id::UserId;
use std::sync::Arc;

async fn group_out(app: &App, group: model::Group) -> ApiResult<Group> {
    let mut members: Vec<String> = app
        .store
        .list_group_members(group.id)
        .await?
        .into_iter()
        .map(|u| u.name)
        .collect();
    members.sort();
    Ok(Group {
        id: group.id,
        name: group.name,
        members,
        revision: group.revision,
        created_at: Timestamp::from_millis(group.created_at),
        updated_at: Timestamp::from_millis(group.updated_at),
    })
}

async fn by_name(app: &App, name: &str) -> ApiResult<model::Group> {
    app.store
        .group_by_name(name)
        .await?
        .ok_or_else(|| not_found("group with this name"))
}

async fn member_ids(app: &App, names: &[String]) -> ApiResult<Vec<UserId>> {
    let mut ids = Vec::with_capacity(names.len());
    for name in names {
        let Some(user) = app.store.user_by_name(name).await? else {
            return Err(invalid(format!(
                "There is no user `{name}`; a group's members are existing users."
            )));
        };
        if !ids.contains(&user.id) {
            ids.push(user.id);
        }
    }
    Ok(ids)
}

pub async fn list(
    State(app): State<Arc<App>>,
    caller: Caller,
    Query(query): Query<PageQuery>,
) -> ApiResult<Response> {
    caller.require_admin()?;
    let mut groups = app.store.list_groups().await?;
    groups.sort_by(|a, b| a.name.cmp(&b.name));
    let page = page(
        groups,
        |g| g.name.clone(),
        query.after.as_deref(),
        query.limit,
    )?;
    let mut items = Vec::with_capacity(page.items.len());
    for group in page.items {
        items.push(group_out(&app, group).await?);
    }
    Ok(ok(&Page {
        items,
        next: page.next,
    }))
}

pub async fn create(
    State(app): State<Arc<App>>,
    caller: Caller,
    Json(body): Json<GroupBody>,
) -> ApiResult<Response> {
    caller.require_admin()?;
    let members = member_ids(&app, &body.members).await?;
    let group = app
        .auth
        .create_group(&caller.p, &body.name, &members)
        .await?;
    Ok(created(&group_out(&app, group).await?))
}

pub async fn get(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    caller.require_admin()?;
    Ok(ok(&group_out(&app, by_name(&app, &name).await?).await?))
}

pub async fn put(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    IfMatch(revision): IfMatch,
    Json(body): Json<GroupBody>,
) -> ApiResult<Response> {
    caller.require_admin()?;
    let group = by_name(&app, &name).await?;
    let members = member_ids(&app, &body.members).await?;
    let group = app
        .auth
        .update_group(&caller.p, group.id, revision, &body.name, &members)
        .await?;
    Ok(ok(&group_out(&app, group).await?))
}

pub async fn delete(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    caller.require_admin()?;
    let group = by_name(&app, &name).await?;
    app.auth
        .delete_group(&caller.p, group.id, group.revision)
        .await?;
    Ok(no_content())
}
