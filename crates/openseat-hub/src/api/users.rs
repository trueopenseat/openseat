//! Users: the caller's own account, and administration.

use super::{
    ApiResult, Caller, IfMatch, Json, Query, created, no_content, not_found, ok, page, unknown_role,
};
use crate::state::App;
use axum::extract::{Path, State};
use axum::response::Response;
use openseat_auth::admin::UserChange;
use openseat_auth::galaxies::Ownerless;
use openseat_store::model::{self, ServerRole as StoredRole};
use openseat_store::repo::{GroupRepo, StoreError, UserRepo};
use openseat_types::api::galaxies::OwnerlessGalaxies;
use openseat_types::api::users::{CreateUser, HeldRole, UpdateUser, User, UserListQuery};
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

/// The name of a server role, by the roles now: `unknown` for a role this
/// Hub holds no row of.
pub fn server_name(app: &App, role: StoredRole) -> ApiResult<String> {
    let roles = app.auth.roles()?;
    Ok(role
        .key()
        .and_then(|key| roles.server(&key).map(|entry| entry.name.clone()))
        .unwrap_or_else(|| "unknown".to_owned()))
}

/// The stored role named in a body: a server role by its name. A name no
/// role has is `role.not_found`.
pub fn server_named(app: &App, name: &str) -> ApiResult<StoredRole> {
    let roles = app.auth.roles()?;
    roles
        .server_by_name(name)
        .and_then(|entry| StoredRole::parse(&entry.key))
        .ok_or_else(|| unknown_role("server"))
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
    let groups_of = app.store.list_groups_of_user(user.id).await?;
    let mut groups: Vec<String> = groups_of.iter().map(|g| g.name.clone()).collect();
    groups.sort();
    let roles = held_roles(app, &user, &groups_of).await?;
    Ok(User {
        id: user.id,
        number,
        name: user.name,
        email: user.email,
        role: server_name(app, user.role)?,
        roles,
        disabled: user.disabled,
        mail_off: user.mail_off,
        must_change_password: user.must_change_password,
        groups,
        revision: user.revision,
        created_at: Timestamp::from_millis(user.created_at),
        updated_at: Timestamp::from_millis(user.updated_at),
        one_time_password: otp,
        permissions: Vec::new(),
        ownerless: None,
    })
}

/// Every server role the account holds: its own, and those of its groups.
async fn held_roles(
    app: &App,
    user: &model::User,
    groups: &[model::Group],
) -> ApiResult<Vec<HeldRole>> {
    let roles = app.auth.roles()?;
    let mut held = vec![HeldRole {
        name: server_name(app, user.role)?,
        via: "direct".to_owned(),
    }];
    for group in groups {
        if let Some(entry) = roles
            .group_role(group.id)
            // `admin` through a group counts only while the configuration
            // lets a group give it.
            .filter(|entry| entry.key != "admin" || roles.admin_by_group())
        {
            held.push(HeldRole {
                name: entry.name.clone(),
                via: format!("group:{}", group.name),
            });
        }
    }
    Ok(held)
}

/// What an act on an account left behind, for the answer: the names of the
/// galaxies that the caller may open, and how many more there are. `None`
/// where no galaxy lost its last owner.
pub(super) fn ownerless_out(left: Ownerless) -> Option<OwnerlessGalaxies> {
    let mut named: Vec<_> = left.named.into_iter().map(|(_, name)| name).collect();
    named.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    let out = OwnerlessGalaxies {
        named,
        others: left.others as u64,
    };
    (!out.is_empty()).then_some(out)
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
            server_named(&app, &body.role)?,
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
    let mut left = None;
    if body.email.is_some() || body.role.is_some() || body.disabled.is_some() {
        let change = UserChange {
            email: body.email.clone(),
            role: body
                .role
                .as_deref()
                .map(|name| server_named(&app, name))
                .transpose()?,
            disabled: body.disabled,
        };
        let note;
        (user, note) = app
            .auth
            .update_user_and_note(&caller.p, user.id, revision, change)
            .await?;
        left = ownerless_out(note);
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
    let mut user = user_out(&app, user, otp).await?;
    user.ownerless = left;
    Ok(ok(&user))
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
    let left = app
        .auth
        .delete_user_and_note(&caller.p, user.id, user.revision)
        .await?;
    app.integrations.revoke_deleted(&connections).await;
    Ok(match ownerless_out(left) {
        Some(note) => ok(&note),
        None => no_content(),
    })
}
