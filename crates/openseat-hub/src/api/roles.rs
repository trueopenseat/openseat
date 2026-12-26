//! The permission catalogue and the roles (design `roles.md`, section 8).
//! Anyone with an account reads them; only an administrator changes them,
//! which the route table sees to before a handler runs.

use super::{ApiResult, Caller, IfMatch, Json, Query, created, not_found, ok};
use crate::state::App;
use axum::extract::{Path, State};
use axum::response::Response;
use openseat_auth::{
    GalaxyRoleChange, NewGalaxyRole, NewRole, PlannedChange, Principal, RoleChange,
};
use openseat_store::model::{RoleRow, RoleUse};
use openseat_store::repo::RoleRepo;
use openseat_types::api::Page;
use openseat_types::api::roles::{
    CreateRole, DeleteRoleQuery, MAX_LISTED_TOKENS, Moved, PermissionOut, Role, RoleHolders,
    RoleListQuery, UpdateRole,
};
use openseat_types::error::{Error, ErrorCode};
use openseat_types::permissions::{CATALOGUE, Perm, RoleKind};
use std::collections::BTreeMap;
use std::sync::Arc;

fn kind_of(text: &str) -> ApiResult<RoleKind> {
    match text {
        "server" => Ok(RoleKind::Server),
        "space" => Ok(RoleKind::Space),
        "galaxy" => Ok(RoleKind::Galaxy),
        _ => Err(not_found("role of this kind")),
    }
}

/// The role as the API shows it. `names` maps the keys of space roles to
/// their names, for a server role's reach and every-space role and a galaxy
/// role's space role.
fn role_out(row: RoleRow, names: &BTreeMap<String, String>, held: Option<(RoleUse, u64)>) -> Role {
    let name_of = |key: String| -> String {
        if key == "*" {
            key
        } else {
            names.get(&key).cloned().unwrap_or(key)
        }
    };
    let permissions: Vec<String> = match row.permissions {
        openseat_store::model::RolePerms::All => vec!["*".to_owned()],
        openseat_store::model::RolePerms::Set(set) => {
            set.names().into_iter().map(str::to_owned).collect()
        }
    };
    Role {
        kind: row.kind.into(),
        name: row.name,
        key: row.key,
        description: row.description,
        permissions,
        reach: row.reach.map(&name_of),
        every_space: row.every_space.map(&name_of),
        space_role: row.space_role.map(&name_of),
        locked: row.locked,
        seeded: row.seeded,
        revision: row.revision,
        holders: held.map(|(h, tokens)| RoleHolders {
            users: h.users,
            groups: h.groups,
            rules: h.rules,
            spaces: h.spaces,
            tokens,
            members: h.members,
            galaxies: h.galaxies,
        }),
        followers: None,
    }
}

/// Refuses, by name, what a role of this kind does not have: a reach and an
/// every-space role are a server role's, and a space role is a galaxy role's.
/// The first of a server role's on a space role is refused by the rules of
/// the roles, in words of their own.
fn refuse_what_the_kind_has_not(
    kind: RoleKind,
    reach: bool,
    every_space: bool,
    space_role: bool,
) -> Result<(), Error> {
    let why = match kind {
        RoleKind::Server | RoleKind::Space if space_role => {
            "Only a galaxy role has a space role. Leave `space_role` out."
        }
        RoleKind::Galaxy if reach => "Only a server role has a reach. Leave `reach` out.",
        RoleKind::Galaxy if every_space => {
            "Only a server role gives a role in every space. Leave `every_space` out; what a \
             galaxy role gives in the spaces of its galaxy is `space_role`."
        }
        _ => return Ok(()),
    };
    Err(Error::new(ErrorCode::RoleInvalid, why))
}

/// A role to make, by the functions of its kind.
enum New {
    Role(NewRole),
    Galaxy(NewGalaxyRole),
}

fn new_role(role: &CreateRole) -> Result<New, Error> {
    let (reach, every) = (role.reach.is_some(), role.every_space.is_some());
    refuse_what_the_kind_has_not(role.kind, reach, every, role.space_role.is_some())?;
    let role = role.clone();
    Ok(match role.kind {
        RoleKind::Galaxy => New::Galaxy(NewGalaxyRole {
            name: role.name,
            description: role.description,
            permissions: role.permissions,
            space_role: role.space_role,
        }),
        kind => New::Role(NewRole {
            kind,
            name: role.name,
            description: role.description,
            permissions: role.permissions,
            reach: role.reach,
            every_space: role.every_space,
        }),
    })
}

/// A change of a role, by the functions of its kind.
enum Change {
    Role(RoleChange),
    Galaxy(GalaxyRoleChange),
}

fn role_change(kind: RoleKind, update: &UpdateRole) -> Result<Change, Error> {
    let (reach, every) = (update.reach.is_some(), update.every_space.is_some());
    refuse_what_the_kind_has_not(kind, reach, every, update.space_role.is_some())?;
    let update = update.clone();
    Ok(match kind {
        RoleKind::Galaxy => Change::Galaxy(GalaxyRoleChange {
            name: update.name,
            description: update.description,
            permissions: update.permissions,
            space_role: update.space_role,
        }),
        _ => Change::Role(RoleChange {
            name: update.name,
            description: update.description,
            permissions: update.permissions,
            reach: update.reach,
            every_space: update.every_space,
        }),
    })
}

/// Makes the role, whatever its kind: for the route and for a review.
pub(super) async fn make(app: &App, p: &Principal, role: &CreateRole) -> Result<RoleRow, Error> {
    match new_role(role)? {
        New::Role(new) => app.auth.create_role(p, new).await,
        New::Galaxy(new) => app.auth.create_galaxy_role(p, new).await,
    }
}

/// Every refusal of [`make`], and nothing written.
pub(super) async fn check_make(
    app: &App,
    p: &Principal,
    role: &CreateRole,
) -> Result<RoleRow, Error> {
    match new_role(role)? {
        New::Role(new) => app.auth.check_role_create(p, &new).await,
        New::Galaxy(new) => app.auth.check_galaxy_role_create(p, &new).await,
    }
}

/// Changes the role at `revision`, whatever its kind; `key`, where it was
/// read too, says which role of that name it was.
pub(super) async fn change(
    app: &App,
    p: &Principal,
    (kind, name): (RoleKind, &str),
    key: Option<&str>,
    revision: i64,
    update: &UpdateRole,
) -> Result<RoleRow, Error> {
    match (role_change(kind, update)?, key) {
        (Change::Role(change), None) => app.auth.update_role(p, kind, name, revision, change).await,
        (Change::Role(change), Some(key)) => {
            app.auth
                .update_noted_role(p, kind, name, key, revision, change)
                .await
        }
        (Change::Galaxy(change), key) => {
            app.auth
                .update_galaxy_role(p, name, key, revision, change)
                .await
        }
    }
}

/// Every refusal of [`change`], and nothing written.
pub(super) async fn check_change(
    app: &App,
    p: &Principal,
    (kind, name): (RoleKind, &str),
    revision: i64,
    update: &UpdateRole,
) -> Result<PlannedChange, Error> {
    match role_change(kind, update)? {
        Change::Role(change) => {
            app.auth
                .check_role_update(p, kind, name, revision, &change)
                .await
        }
        Change::Galaxy(change) => {
            app.auth
                .check_galaxy_role_update(p, name, revision, &change)
                .await
        }
    }
}

async fn space_names(app: &App) -> ApiResult<BTreeMap<String, String>> {
    Ok(app
        .store
        .list_roles()
        .await?
        .into_iter()
        .filter(|r| r.kind == RoleKind::Space)
        .map(|r| (r.key, r.name))
        .collect())
}

pub async fn permissions(State(_app): State<Arc<App>>, _caller: Caller) -> ApiResult<Response> {
    let items = CATALOGUE
        .iter()
        .map(|entry| PermissionOut {
            name: entry.name.to_owned(),
            kind: entry.kind.into(),
            class: entry.class,
            description: entry.description.to_owned(),
        })
        .collect();
    Ok(ok(&Page::last(items)))
}

pub async fn list(
    State(app): State<Arc<App>>,
    caller: Caller,
    Query(query): Query<RoleListQuery>,
) -> ApiResult<Response> {
    let names = space_names(&app).await?;
    let with_holders = caller.holds(Perm::ServerUsersRead);
    let mut rows = app.store.list_roles().await?;
    // The galaxy roles last: a program that knows no such kind and takes the
    // first role of a name finds the one it always found.
    rows.sort_by_key(|row| match row.kind {
        RoleKind::Server => 0,
        RoleKind::Space => 1,
        RoleKind::Galaxy => 2,
    });
    let mut items = Vec::new();
    for row in rows {
        if query.kind.is_some_and(|kind| kind != row.kind) {
            continue;
        }
        let held = if with_holders {
            let (_, tokens) = app
                .store
                .tokens_of_role(row.kind, &row.key, app.now(), 0)
                .await?;
            Some((app.store.role_use(row.kind, &row.key).await?, tokens))
        } else {
            None
        };
        items.push(role_out(row, &names, held));
    }
    Ok(ok(&Page::last(items)))
}

pub async fn get(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path((kind, name)): Path<(String, String)>,
) -> ApiResult<Response> {
    let kind = kind_of(&kind)?;
    let row = app
        .store
        .role_by_name(kind, &name)
        .await?
        .ok_or_else(|| not_found("role with this name"))?;
    let with_holders = caller.holds(Perm::ServerUsersRead);
    let with_followers = caller.holds(Perm::ServerTokensManage);
    let (tokens, count) = if with_holders || with_followers {
        app.store
            .tokens_of_role(kind, &row.key, app.now(), MAX_LISTED_TOKENS as u32)
            .await?
    } else {
        (Vec::new(), 0)
    };
    let held = if with_holders {
        Some((app.store.role_use(kind, &row.key).await?, count))
    } else {
        None
    };
    let names = space_names(&app).await?;
    let mut role = role_out(row, &names, held);
    if with_followers {
        role.followers = Some(app.auth.role_followers(&tokens).await);
    }
    Ok(ok(&role))
}

pub async fn create(
    State(app): State<Arc<App>>,
    caller: Caller,
    Json(body): Json<CreateRole>,
) -> ApiResult<Response> {
    let row = make(&app, &caller.p, &body).await?;
    let names = space_names(&app).await?;
    Ok(created(&role_out(row, &names, None)))
}

pub async fn update(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path((kind, name)): Path<(String, String)>,
    IfMatch(revision): IfMatch,
    Json(body): Json<UpdateRole>,
) -> ApiResult<Response> {
    let kind = kind_of(&kind)?;
    let row = change(&app, &caller.p, (kind, &name), None, revision, &body).await?;
    let names = space_names(&app).await?;
    Ok(ok(&role_out(row, &names, None)))
}

pub async fn delete(
    State(app): State<Arc<App>>,
    caller: Caller,
    Path((kind, name)): Path<(String, String)>,
    Query(query): Query<DeleteRoleQuery>,
) -> ApiResult<Response> {
    let kind = kind_of(&kind)?;
    let mut moved = app
        .auth
        .delete_role(&caller.p, kind, &name, None, query.replace_with.as_deref())
        .await?;
    // Whose tokens they were is for who manages tokens; the count is for
    // whoever deletes.
    if !caller.holds(Perm::ServerTokensManage) {
        moved.revoked.clear();
    }
    Ok(ok(&Moved {
        users: moved.users,
        groups: moved.groups,
        rules: moved.rules,
        members: moved.members,
        revoked: moved.revoked,
        revoked_count: moved.revoked_count,
    }))
}
