//! Users: the caller's own account, and administration.

use super::{
    ApiResult, Caller, IfMatch, Json, Query, created, no_content, not_found, ok, page, unknown_role,
};
use crate::state::App;
use axum::extract::{Path, State};
use axum::response::Response;
use openseat_auth::admin::UserChange;
use openseat_store::model::{self, ServerRole as StoredRole};
use openseat_store::repo::{GroupRepo, StoreError, UserRepo};
use openseat_types::api::users::{CreateUser, UpdateUser, User, UserListQuery};
use openseat_types::api::{ServerRole, Timestamp};
use std::sync::Arc;

pub fn role_out(role: StoredRole) -> ServerRole {
    match role {
        StoredRole::Admin => ServerRole::Admin,
        StoredRole::Publisher => ServerRole::Publisher,
        StoredRole::Viewer => ServerRole::Viewer,
        StoredRole::Unknown | StoredRole::Custom(_) => ServerRole::Unknown,
    }
}

/// The stored role of a role in a body. A role this Hub does not know is
/// refused.
pub fn role_in(role: ServerRole) -> ApiResult<StoredRole> {
    match role {
        ServerRole::Admin => Ok(StoredRole::Admin),
        ServerRole::Publisher => Ok(StoredRole::Publisher),
        ServerRole::Viewer => Ok(StoredRole::Viewer),
        ServerRole::Unknown => Err(unknown_role("server")),
    }
}

/// A user as the API shows it. The password hash never leaves the store.
pub async fn user_out(app: &App, user: model::User, otp: Option<String>) -> ApiResult<User> {
    let number = app.store.user_number(user.id).await?;
    numbered_user_out(app, user, number, otp).await
}

/// A user as the API shows it, with the number already read.
async fn numbered_user_out(
    app: &App,
    user: model::User,
    number: Option<i64>,
    otp: Option<String>,
) -> ApiResult<User> {
    let groups = app.store.list_groups_of_user(user.id).await?;
    let mut groups: Vec<String> = groups.into_iter().map(|g| g.name).collect();
    groups.sort();
    Ok(User {
        id: user.id,
        number,
        name: user.name,
        email: user.email,
        role: role_out(user.role),
        disabled: user.disabled,
        mail_off: user.mail_off,
        must_change_password: user.must_change_password,
        groups,
        revision: user.revision,
        created_at: Timestamp::from_millis(user.created_at),
        updated_at: Timestamp::from_millis(user.updated_at),
        one_time_password: otp,
        permissions: Vec::new(),
    })
}

async fn by_name(app: &App, name: &str) -> ApiResult<model::User> {
    app.store
        .user_by_name(name)
        .await?
        .ok_or_else(|| not_found("user with this name"))
}

pub async fn me(State(app): State<Arc<App>>, caller: Caller) -> ApiResult<Response> {
    let mut me = user_out(&app, caller.p.user.clone(), None).await?;
    // What the account holds by its roles, not narrowed by the credential.
    let held = openseat_auth::access::server_permissions(&caller.p.subject());
    let mut names: Vec<String> = held.names().into_iter().map(str::to_owned).collect();
    names.sort();
    me.permissions = names;
    Ok(ok(&me))
}

pub async fn list(
    State(app): State<Arc<App>>,
    _caller: Caller,
    Query(query): Query<UserListQuery>,
) -> ApiResult<Response> {
    let mut users = app.store.list_users_numbered().await?;
    if let Some(q) = query.q.as_deref().map(str::to_lowercase) {
        users.retain(|(u, _)| {
            u.name.to_lowercase().contains(&q)
                || u.email
                    .as_deref()
                    .is_some_and(|e| e.to_lowercase().contains(&q))
        });
    }
    users.sort_by(|(a, _), (b, _)| a.name.cmp(&b.name));
    let page = page(
        users,
        |(u, _)| u.name.clone(),
        query.after.as_deref(),
        query.limit,
    )?;
    let mut items = Vec::with_capacity(page.items.len());
    for (user, number) in page.items {
        items.push(numbered_user_out(&app, user, number, None).await?);
    }
    Ok(ok(&openseat_types::api::Page {
        items,
        next: page.next,
    }))
}

pub async fn create(
    State(app): State<Arc<App>>,
    caller: Caller,
    Json(body): Json<CreateUser>,
) -> ApiResult<Response> {
    let made = app
        .auth
        .create_user(
            &caller.p,
            &body.name,
            body.email.as_deref(),
            role_in(body.role)?,
        )
        .await?;
    Ok(created(
        &user_out(&app, made.user, Some(made.password)).await?,
    ))
}

pub async fn get(
    State(app): State<Arc<App>>,
    _caller: Caller,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    Ok(ok(&user_out(&app, by_name(&app, &name).await?, None).await?))
}

pub async fn update(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
    IfMatch(revision): IfMatch,
    Json(body): Json<UpdateUser>,
) -> ApiResult<Response> {
    let mut user = by_name(&app, &name).await?;
    if user.revision != revision {
        return Err(StoreError::Conflict.into());
    }
    if body.email.is_some() || body.role.is_some() || body.disabled.is_some() {
        let change = UserChange {
            email: body.email.clone(),
            role: body.role.map(role_in).transpose()?,
            disabled: body.disabled,
        };
        user = app
            .auth
            .update_user(&caller.p, user.id, revision, change)
            .await?;
    }
    let mut otp = None;
    if body.reset_password {
        let reset = app
            .auth
            .reset_password(&caller.p, user.id, user.revision)
            .await?;
        user = reset.user;
        otp = Some(reset.password);
    }
    Ok(ok(&user_out(&app, user, otp).await?))
}

pub async fn delete(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    let user = by_name(&app, &name).await?;
    // The deletion removes the user's connections; the services are then
    // asked to revoke their tokens.
    let connections = {
        use openseat_store::repo::IntegrationRepo;
        app.store.list_connections_of_user(user.id).await?
    };
    app.auth
        .delete_user(&caller.p, user.id, user.revision)
        .await?;
    app.integrations.revoke_deleted(&connections).await;
    Ok(no_content())
}
