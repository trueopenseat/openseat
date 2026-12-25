//! The permission catalogue and the roles (design `roles.md`, section 8).
//! Anyone with an account reads them; only an administrator changes them,
//! which the route table sees to before a handler runs.

use super::{ApiResult, Caller, IfMatch, Json, Query, created, not_found, ok};
use crate::state::App;
use axum::extract::{Path, State};
use axum::response::Response;
use openseat_auth::{NewRole, RoleChange};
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
        _ => Err(not_found("role of this kind")),
    }
}

/// The role as the API shows it. `names` maps the keys of space roles to
/// their names, for a server role's reach and every-space role.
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
        every_space: row.every_space.map(name_of),
        // GX1: B6 shows the space role of a galaxy role.
        space_role: None,
        locked: row.locked,
        seeded: row.seeded,
        revision: row.revision,
        holders: held.map(|(h, tokens)| RoleHolders {
            users: h.users,
            groups: h.groups,
            rules: h.rules,
            spaces: h.spaces,
            tokens,
        }),
        followers: None,
    }
}

/// Refuses a `space_role`, which only a galaxy role has. GX1: B6 takes it.
pub(super) fn refuse_space_role(given: bool) -> ApiResult<()> {
    if given {
        return Err(Error::new(
            ErrorCode::RoleInvalid,
            "Only a galaxy role has a space role. Leave `space_role` out.",
        )
        .into());
    }
    Ok(())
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
    let mut items = Vec::new();
    for row in app.store.list_roles().await? {
        // GX1: B6 shows the galaxy roles. The programs of today know two
        // kinds and would find `admin` twice.
        if row.kind == RoleKind::Galaxy {
            continue;
        }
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
    refuse_space_role(body.space_role.is_some())?;
    let row = app
        .auth
        .create_role(
            &caller.p,
            NewRole {
                kind: body.kind,
                name: body.name,
                description: body.description,
                permissions: body.permissions,
                reach: body.reach,
                every_space: body.every_space,
            },
        )
        .await?;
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
    refuse_space_role(body.space_role.is_some())?;
    let kind = kind_of(&kind)?;
    let row = app
        .auth
        .update_role(
            &caller.p,
            kind,
            &name,
            revision,
            RoleChange {
                name: body.name,
                description: body.description,
                permissions: body.permissions,
                reach: body.reach,
                every_space: body.every_space,
            },
        )
        .await?;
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
        revoked: moved.revoked,
        revoked_count: moved.revoked_count,
    }))
}
